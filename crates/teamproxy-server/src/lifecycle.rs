//! Local pool-server lifecycle shared by the CLI and the GUI: is a local server running, stop
//! it, restart it, and tell it about a config change.
//!
//! Liveness comes from the OS — the verified `.server.json` process and the local TCP port —
//! never from `/teamproxy/*` HTTP alone: a remote-client relay forwards those to the remote, so
//! a down remote (502) would look like "no local server". The decisions are the pure rules in
//! [`teamproxy_core::lifecycle`]; every OS action goes through [`LifecycleOps`], whose
//! [`SystemOps`] implementation only calls `teamproxy-platform` (tests inject a fake).

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use teamproxy_core::config::{
    atomic_config_update, clear_server_state, get_quota_cache_path, get_server_state_path, load_config, load_config_readonly,
    pool_config_path, read_server_state, PoolKind, ServerStateFile, ServerSupervision, TeamProxyConfig,
};
use teamproxy_core::lifecycle::{
    external_supervisor_owns_server, owned_legacy, owned_server_running, plan_launch, plan_restart, plan_stop_legacy,
    plan_stop_service, legacy_owns_server, server_process_identity, service_install_conflict, service_owns_config,
    service_owns_server, LaunchIntent, OwnershipFacts, RestartPlan, SyncOutcome,
};
use teamproxy_platform::{LegacyService, ProcessIdentity, ServiceConfig, ServiceDefinition, ServiceStatus};

use crate::upgrade_watcher::{
    supervision_from_process_env, PROCESS_SUPERVISION_ENV_KEYS, UPGRADE_DRAIN_TIMEOUT,
};

/// How long a TCP connect to the local port may take before the port counts as closed.
const PORT_CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
/// Poll interval while waiting for a server to go down or come up.
const POLL_INTERVAL: Duration = Duration::from_millis(150);
/// The synchronous `POST /teamclaude/accounts/sync` call.
const HTTP_SYNC_TIMEOUT: Duration = Duration::from_secs(3);

/// How long a stopped server gets before it may be killed, whoever stops it: its request drain
/// plus the time [`crate::ProxyHandle::shutdown`] takes to bring rotated tokens to disk. A kill
/// inside this window can log accounts out. Every Unix stop teamproxy itself times uses this one
/// value: `stop`, `restart` (daemon, OS service or supervised), a daemon that never became ready,
/// and the `ExitTimeOut` of the launchd plist (systemd's default of 90s is longer). A server that
/// ends sooner is never waited for. Where launchd does the stopping it follows the loaded plist
/// instead (20s without `ExitTimeOut`): a legacy `com.hyeongsu.team*` agent, and `stop` of a
/// service whose plist predates that key.
pub const SERVER_STOP_GRACE: Duration =
    UPGRADE_DRAIN_TIMEOUT.saturating_add(crate::proxy::TOKEN_SAVE_SHUTDOWN_WAIT);

// ── Errors ───────────────────────────────────────────────────────────────

/// Why a lifecycle action failed. `Display` is the Korean message shown to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleError {
    /// Nothing we own was stopped, yet the port still accepts connections: a server without a
    /// (verifiable) `.server.json`, or another program, holds it.
    UnownedPortHeld { port: u16 },
    /// The server was told to stop but the port / process is still up after the wait.
    StillRunning { port: u16, waited: Duration },
    /// A (re)started server did not come up in time.
    NotReady { port: u16, waited: Duration, log: Option<PathBuf> },
    /// The spawned server exited right after starting.
    ExitedEarly { status: String, log: Option<PathBuf> },
    /// The config file could not be read.
    Config(String),
    /// The config an OS service needs could not be created.
    ConfigCreate(String),
    /// An OS service / legacy service / process action failed.
    Os(String),
    /// `--port` / `--host` was given for a restart, but the OS service or legacy service that owns
    /// the server ([`plan_launch`]) always comes back on the address in its own definition.
    OverrideNeedsDaemon { owner: RestartPlan },
    /// `--port` / `--host` was given to start a server, but this config's verified server
    /// already runs on another port.
    AlreadyRunningElsewhere { port: u16, pid: u32, wanted: u16 },
}

fn log_suffix(log: &Option<PathBuf>) -> String {
    log.as_ref().map(|p| format!(" 로그: {}", p.display())).unwrap_or_default()
}

impl fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnownedPortHeld { port } => write!(
                f,
                "포트 {port}에 서버가 떠 있지만 상태 파일(.server.json)로 확인할 수 없어 안전하게 중지할 수 없습니다. 해당 프로세스를 직접 종료하세요."
            ),
            Self::StillRunning { port, waited } => write!(
                f,
                "포트 {port}의 서버가 {}초 안에 종료되지 않았습니다.",
                waited.as_secs_f32()
            ),
            Self::NotReady { port, waited, log } => write!(
                f,
                "서버가 포트 {port}에서 {}초 안에 응답하지 않았습니다.{}",
                waited.as_secs_f32(),
                log_suffix(log)
            ),
            Self::ExitedEarly { status, log } => {
                write!(f, "서버가 시작 직후 종료되었습니다 ({status}).{}", log_suffix(log))
            }
            Self::Config(e) => write!(f, "설정을 읽지 못했습니다: {e}"),
            Self::Os(e) | Self::ConfigCreate(e) => f.write_str(e),
            Self::OverrideNeedsDaemon { owner } => {
                let who = match owner {
                    RestartPlan::Service(label) => format!("OS 서비스 {label}"),
                    RestartPlan::Legacy => "옛 서비스".to_string(),
                    RestartPlan::Supervisor => "외부 감독자".to_string(),
                    RestartPlan::Daemon => "백그라운드 서버".to_string(),
                };
                write!(
                    f,
                    "이 풀 서버는 {who}가 관리해 설정 파일의 포트·주소로만 다시 뜹니다. --port/--host 덮어쓰기로는 재시작할 수 없습니다 — 덮어쓰기 없이 `restart` 하거나, 설정의 proxy.port/host를 바꾼 뒤 `restart` 하세요."
                )
            }
            Self::AlreadyRunningElsewhere { port, pid, wanted } => write!(
                f,
                "이 설정의 서버가 이미 포트 {port}(pid {pid})에서 실행 중이라 포트 {wanted}에 또 띄우지 않습니다. 옮기려면 `stop` 한 뒤 다시 시작하세요."
            ),
        }
    }
}

impl std::error::Error for LifecycleError {}

fn os_err(context: &str, e: impl fmt::Display) -> LifecycleError {
    LifecycleError::Os(format!("{context}: {e}"))
}

// ── OS seam ──────────────────────────────────────────────────────────────

/// What starting a server needs beyond the pool and config: the multicall binary and the
/// optional `--port` / `--host` the new server must bind (the CLI's `restart --port`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerLaunch {
    pub cli_bin: PathBuf,
    pub port_override: Option<u16>,
    pub host_override: Option<String>,
}

impl ServerLaunch {
    pub fn new(cli_bin: impl Into<PathBuf>) -> Self {
        Self { cli_bin: cli_bin.into(), port_override: None, host_override: None }
    }

    /// argv after the binary: `<pool> server --config <cfg> [--port P] [--host H]`.
    pub fn server_args(&self, pool: PoolKind, config_path: &Path) -> Vec<String> {
        let mut out = vec![
            pool.pool_key().to_string(),
            "server".to_string(),
            "--config".to_string(),
            config_path.to_string_lossy().to_string(),
        ];
        if let Some(p) = self.port_override {
            out.extend(["--port".to_string(), p.to_string()]);
        }
        if let Some(ref h) = self.host_override {
            out.extend(["--host".to_string(), h.clone()]);
        }
        out
    }

    /// `--port` or `--host` overrides the config ([`plan_launch`] then needs a daemon).
    pub fn has_override(&self) -> bool {
        self.port_override.is_some() || self.host_override.is_some()
    }
}

/// A server process started by [`LifecycleOps::spawn_server`].
pub trait SpawnedServer: Send {
    /// `Some(description)` once the process has exited.
    fn exit_status(&mut self) -> Option<String>;
    /// Where its output goes, for error messages.
    fn log_path(&self) -> Option<PathBuf>;
    /// PID of the spawned child process, when known.
    fn pid(&self) -> Option<u32>;
    /// Let it run on after this call (the exit is still reaped).
    fn detach(self: Box<Self>);
    /// Stop it if it is still alive ([`SERVER_STOP_GRACE`] like any other server), and reap it;
    /// `Some(pid)` when it was stopped. Only this handle's own unreaped child is touched, so the
    /// pid can never name a reused process. Blocks until it is gone.
    fn terminate(&mut self) -> Option<u32>;
}

/// Undoes one finished service install: the new registration goes and what it replaced comes back.
/// The labels put back, or what could not be.
pub type InstallUndo = Box<dyn FnOnce(&dyn LifecycleOps) -> anyhow::Result<Vec<String>> + Send>;

/// Every OS action the lifecycle takes. [`SystemOps`] forwards to `teamproxy-platform`; tests
/// substitute a fake so no real service or process is touched.
pub trait LifecycleOps: Send + Sync {
    /// Alive and matching `id` (start token + command line), without signalling.
    fn identity_matches(&self, id: &ProcessIdentity) -> bool;
    /// Terminate a process after re-checking `id`, with the full [`SERVER_STOP_GRACE`];
    /// `Ok(false)` when it was already gone.
    fn terminate_verified(&self, id: &ProcessIdentity) -> anyhow::Result<bool>;
    /// Terminate a process after re-checking `id`, waiting up to `grace` after SIGTERM before
    /// escalating to SIGKILL; `Ok(false)` when it was already gone.
    fn terminate_verified_graceful(
        &self,
        id: &ProcessIdentity,
        _grace: Duration,
    ) -> anyhow::Result<bool> {
        self.terminate_verified(id)
    }
    /// SIGHUP; `Ok(false)` where the OS has no SIGHUP (Windows) or the process is gone.
    fn send_sighup(&self, pid: u32) -> anyhow::Result<bool>;
    fn service_label(&self, pool: PoolKind) -> String;
    fn service_status(&self, label: &str) -> anyhow::Result<ServiceStatus>;
    /// Which config the definition the service manager holds for `label` runs.
    fn service_definition(&self, label: &str) -> ServiceDefinition;
    /// The pool config an OS service is installed with by default.
    fn default_config_path(&self, pool: PoolKind) -> PathBuf;
    /// Register (or replace) and start the OS service of `config`, retiring legacy services of
    /// its pool in the same step.
    fn service_install(&self, config: &ServiceConfig) -> anyhow::Result<ServiceStatus>;
    /// [`Self::service_install`], with what puts the machine back as it was before it. The default
    /// knows of nothing that was replaced: it only takes the new registration away.
    fn service_install_with_undo(&self, config: &ServiceConfig) -> anyhow::Result<(ServiceStatus, InstallUndo)> {
        let label = config.label.clone();
        let remove: InstallUndo = Box::new(move |ops| ops.service_uninstall(&label).map(|()| Vec::new()));
        Ok((self.service_install(config)?, remove))
    }
    fn service_stop(&self, label: &str) -> anyhow::Result<()>;
    /// Stop, disable and remove the OS service `label`.
    fn service_uninstall(&self, label: &str) -> anyhow::Result<()>;
    /// Restart the OS service `label`; Windows rewrites an older or broken `.cmd` from the
    /// [`service_config_for`] of `pool`/`config_path`/`launch.cli_bin`.
    fn service_restart(
        &self,
        pool: PoolKind,
        label: &str,
        config_path: &Path,
        launch: &ServerLaunch,
    ) -> anyhow::Result<()>;
    /// Hand over a drained server running under an older one-shot OS scheduled-service wrapper:
    /// rewrites the wrapper to the supervised-loop layout and restarts the OS service from a
    /// detached helper so the drained server can exit cleanly.
    fn hand_over_service_restart(
        &self,
        pool: PoolKind,
        label: &str,
        config_path: &Path,
        launch: &ServerLaunch,
    ) -> anyhow::Result<()> {
        self.service_restart(pool, label, config_path, launch)
    }
    fn detect_legacy(&self, pool: PoolKind) -> Vec<LegacyService>;
    fn stop_legacy(&self, pool: PoolKind) -> anyhow::Result<Vec<LegacyService>>;
    fn restart_legacy(&self, pool: PoolKind) -> anyhow::Result<Vec<LegacyService>>;
    fn spawn_server(
        &self,
        pool: PoolKind,
        config_path: &Path,
        launch: &ServerLaunch,
    ) -> anyhow::Result<Box<dyn SpawnedServer>>;
    /// Fallback supervision read from a live process's environment (for older binaries whose
    /// `.server.json` predates the `supervision` field).
    fn process_supervision(&self, _pool: PoolKind, _pid: u32) -> Option<ServerSupervision> {
        None
    }
    /// Whether process `pid` runs under the OS service `label`, where the service manager reports
    /// no pid to compare with (Windows tasks); `None` when that cannot be told.
    fn service_runs_process(&self, _label: &str, _pid: u32) -> Option<bool> {
        None
    }
    /// `true` when `child_pid` descends from `ancestor_pid` in the OS process tree.
    fn is_descendant_of(&self, _child_pid: u32, _ancestor_pid: u32) -> bool {
        false
    }
}

pub type SharedOps = Arc<dyn LifecycleOps>;

/// The real OS, through `teamproxy-platform`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemOps;

pub fn system_ops() -> SharedOps {
    Arc::new(SystemOps)
}

struct SystemChild {
    child: std::process::Child,
    log: PathBuf,
}

impl SpawnedServer for SystemChild {
    fn exit_status(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.to_string()),
            Ok(None) => None,
            Err(e) => Some(e.to_string()),
        }
    }

    fn log_path(&self) -> Option<PathBuf> {
        Some(self.log.clone())
    }

    fn pid(&self) -> Option<u32> {
        Some(self.child.id())
    }

    fn detach(self: Box<Self>) {
        let mut child = self.child;
        let _ = std::thread::Builder::new()
            .name("teamproxy-server-reaper".to_string())
            .spawn(move || {
                let _ = child.wait();
            });
    }

    fn terminate(&mut self) -> Option<u32> {
        // `try_wait` = alive check; the unreaped handle = identity (its pid is still ours).
        if !matches!(self.child.try_wait(), Ok(None)) {
            return None;
        }
        let id = ProcessIdentity { pid: self.child.id(), start_token: None, command_contains: None };
        // A server that came up without being recognised as ready may be refreshing tokens.
        let stopped = teamproxy_platform::terminate_verified_process_with_grace(&id, SERVER_STOP_GRACE).is_ok()
            || self.child.kill().is_ok();
        let _ = self.child.wait();
        stopped.then_some(id.pid)
    }
}

impl LifecycleOps for SystemOps {
    fn identity_matches(&self, id: &ProcessIdentity) -> bool {
        teamproxy_platform::process_identity_matches(id)
    }
    fn terminate_verified(&self, id: &ProcessIdentity) -> anyhow::Result<bool> {
        self.terminate_verified_graceful(id, SERVER_STOP_GRACE)
    }
    fn terminate_verified_graceful(
        &self,
        id: &ProcessIdentity,
        grace: Duration,
    ) -> anyhow::Result<bool> {
        teamproxy_platform::terminate_verified_process_with_grace(id, grace)
    }
    fn send_sighup(&self, pid: u32) -> anyhow::Result<bool> {
        teamproxy_platform::send_sighup(pid)
    }
    fn service_label(&self, pool: PoolKind) -> String {
        ServiceConfig::default_label(pool.pool_key())
    }
    fn service_status(&self, label: &str) -> anyhow::Result<ServiceStatus> {
        teamproxy_platform::service_status(label)
    }
    fn service_definition(&self, label: &str) -> ServiceDefinition {
        teamproxy_platform::service_definition(label)
    }
    fn default_config_path(&self, pool: PoolKind) -> PathBuf {
        pool_config_path(&teamproxy_platform::default_config_dir(), pool)
    }
    fn service_install(&self, config: &ServiceConfig) -> anyhow::Result<ServiceStatus> {
        teamproxy_platform::service_install(config)
    }
    fn service_install_with_undo(&self, config: &ServiceConfig) -> anyhow::Result<(ServiceStatus, InstallUndo)> {
        let (status, undo) = teamproxy_platform::service_install_with_undo(config)?;
        Ok((status, Box::new(move |_| undo.undo())))
    }
    fn service_stop(&self, label: &str) -> anyhow::Result<()> {
        teamproxy_platform::service_stop(label)
    }
    fn service_uninstall(&self, label: &str) -> anyhow::Result<()> {
        teamproxy_platform::service_uninstall(label)
    }
    fn service_restart(
        &self,
        pool: PoolKind,
        label: &str,
        config_path: &Path,
        launch: &ServerLaunch,
    ) -> anyhow::Result<()> {
        let config = service_config_for(pool, label.to_string(), launch.cli_bin.clone(), config_path);
        teamproxy_platform::service_restart(&config)
    }
    fn hand_over_service_restart(
        &self,
        pool: PoolKind,
        label: &str,
        config_path: &Path,
        launch: &ServerLaunch,
    ) -> anyhow::Result<()> {
        let fallback = service_config_for(pool, label.to_string(), launch.cli_bin.clone(), config_path);
        teamproxy_platform::hand_over_service_restart(&fallback)
    }
    fn detect_legacy(&self, pool: PoolKind) -> Vec<LegacyService> {
        teamproxy_platform::detect_legacy_services(pool.pool_key())
    }
    fn stop_legacy(&self, pool: PoolKind) -> anyhow::Result<Vec<LegacyService>> {
        teamproxy_platform::stop_legacy_services(pool.pool_key())
    }
    fn restart_legacy(&self, pool: PoolKind) -> anyhow::Result<Vec<LegacyService>> {
        teamproxy_platform::restart_legacy_services(pool.pool_key())
    }
    fn spawn_server(
        &self,
        pool: PoolKind,
        config_path: &Path,
        launch: &ServerLaunch,
    ) -> anyhow::Result<Box<dyn SpawnedServer>> {
        // Daemon logs may carry account e-mails: private dir (0700) + private file (0600).
        let log = server_log_path(pool);
        let out = teamproxy_platform::open_private_log_file(&log)?;
        let err = out.try_clone()?;
        let mut cmd = Command::new(&launch.cli_bin);
        teamproxy_platform::configure_hidden_command(&mut cmd);
        // The env pins pool and config too, so a TEAMCLAUDE_* left in the caller's environment
        // can never point the child at another config.
        let child = cmd
            .args(launch.server_args(pool, config_path))
            .env("TEAMCLAUDE_PROVIDER", pool.as_provider_str())
            .env("TEAMCLAUDE_CONFIG", config_path)
            // Lets the child's upgrade watcher respawn itself as a daemon after a binary swap.
            .env(crate::upgrade_watcher::DAEMON_CHILD_ENV, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .spawn()?;
        Ok(Box::new(SystemChild { child, log }))
    }
    fn process_supervision(&self, pool: PoolKind, pid: u32) -> Option<ServerSupervision> {
        let env = teamproxy_platform::process_env_values(pid, PROCESS_SUPERVISION_ENV_KEYS);
        supervision_from_process_env(pool, &env)
    }
    fn service_runs_process(&self, label: &str, pid: u32) -> Option<bool> {
        teamproxy_platform::service_runs_process(label, pid)
    }
    fn is_descendant_of(&self, child_pid: u32, ancestor_pid: u32) -> bool {
        teamproxy_platform::process_is_descendant_of(child_pid, ancestor_pid)
    }
}

/// Run a (possibly blocking) OS action off the async runtime.
async fn blocking<T, F>(ops: &SharedOps, f: F) -> Result<T, LifecycleError>
where
    T: Send + 'static,
    F: FnOnce(&dyn LifecycleOps) -> T + Send + 'static,
{
    let ops = Arc::clone(ops);
    tokio::task::spawn_blocking(move || f(ops.as_ref()))
        .await
        .map_err(|e| os_err("수명주기 작업 오류", e))
}

/// The log file a pool's local server writes to — the one path the background daemon, the OS
/// service definition and the CLI/GUI share (`<log dir>/<pool>.log`).
pub fn server_log_path(pool: PoolKind) -> PathBuf {
    teamproxy_platform::default_log_dir().join(format!("{}.log", pool.pool_key()))
}

/// Canonical [`ServiceConfig`] shared by CLI `install --service`, GUI service installation, and
/// Windows scheduled-task upgrade hand-over fallback so arguments, environment variables, and log
/// paths never drift across callers.
pub fn service_config_for(
    pool: PoolKind,
    label: String,
    program: PathBuf,
    config_path: &Path,
) -> ServiceConfig {
    // The service manager starts the server without this shell's environment: a moved config folder
    // (auto-update setting and marker, shared BYOK file, …) must be named for it.
    let moved = std::env::var("XDG_CONFIG_HOME").is_ok_and(|v| !v.trim().is_empty());
    let config_home = moved.then(teamproxy_platform::default_config_dir);
    service_config_in(pool, label, program, config_path, config_home.as_deref())
}

/// [`service_config_for`] with the `XDG_CONFIG_HOME` in effect, if any.
fn service_config_in(
    pool: PoolKind,
    label: String,
    program: PathBuf,
    config_path: &Path,
    config_home: Option<&Path>,
) -> ServiceConfig {
    let mut env = vec![
        ("TEAMCLAUDE_CONFIG".to_string(), config_path.to_string_lossy().to_string()),
        ("TEAMCLAUDE_PROVIDER".to_string(), pool.as_provider_str().to_string()),
    ];
    if let Some(dir) = config_home {
        // The server runs in another working directory.
        let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
        env.push(("XDG_CONFIG_HOME".to_string(), dir.to_string_lossy().to_string()));
    }
    ServiceConfig {
        pool: pool.pool_key().to_string(),
        label,
        program,
        args: teamproxy_core::lifecycle::service_program_args(pool, config_path),
        env,
        log_path: server_log_path(pool),
        stop_grace: SERVER_STOP_GRACE,
    }
}

// ── Probe ────────────────────────────────────────────────────────────────

/// `127.0.0.1:<port>` accepts a TCP connection (a pool server and a relay both listen there).
pub async fn port_accepts_tcp(port: u16) -> bool {
    match tokio::time::timeout(PORT_CONNECT_TIMEOUT, tokio::net::TcpStream::connect(("127.0.0.1", port))).await {
        Ok(Ok(stream)) => reached_a_listener(&stream),
        _ => false,
    }
}

/// `false` for a socket connected to itself: the OS may pick the very port being asked about as the
/// connection's own local port, and TCP then "connects" though nothing listens there.
fn reached_a_listener(stream: &tokio::net::TcpStream) -> bool {
    stream.local_addr().ok() != stream.peer_addr().ok()
}

/// What the OS says about the local server of a config.
#[derive(Debug, Clone)]
pub struct LocalServerProbe {
    /// `.server.json` whose process passed the identity check (start token + multicall command).
    pub verified_state: Option<ServerStateFile>,
    /// The local port accepts TCP connections.
    pub port_open: bool,
}

impl LocalServerProbe {
    /// A local server (pool or relay) is up — or something else holds its port.
    pub fn running(&self) -> bool {
        self.verified_state.is_some() || self.port_open
    }

    pub fn verified_pid(&self) -> Option<u32> {
        self.verified_state.as_ref().map(|s| s.pid)
    }

    /// The process a SIGHUP may go to: only the verified `.server.json` process, and only while
    /// its port is up (one still starting or already draining is not signalled).
    pub fn sighup_target(&self) -> Option<u32> {
        if self.port_open {
            self.verified_pid()
        } else {
            None
        }
    }
}

/// The identity `state` must prove, `None` when it names no pool or no pid.
fn state_identity(state: &ServerStateFile) -> Option<ProcessIdentity> {
    let pool = PoolKind::from_str_loose(&state.provider)?;
    server_process_identity(pool, state.pid, state.identity_token())
}

async fn verified_server_state(ops: &SharedOps, config_path: &Path) -> Option<ServerStateFile> {
    let state = read_server_state(config_path)?;
    let id = state_identity(&state)?;
    blocking(ops, move |o| o.identity_matches(&id))
        .await
        .unwrap_or(false)
        .then_some(state)
}

/// The `.server.json` of `config_path` when its process passes the identity check (start token
/// + multicall command line) — the only local server a request carrying the proxy key may go to.
pub async fn verified_local_server(config_path: &Path) -> Option<ServerStateFile> {
    verified_server_state(&system_ops(), config_path).await
}

/// Is a local server running for `config_path` on `port`? (verified PID + TCP connect)
pub async fn probe_local_server(config_path: &Path, port: u16) -> LocalServerProbe {
    probe_local_server_with(&system_ops(), config_path, port).await
}

pub async fn probe_local_server_with(ops: &SharedOps, config_path: &Path, port: u16) -> LocalServerProbe {
    LocalServerProbe {
        verified_state: verified_server_state(ops, config_path).await,
        port_open: port_accepts_tcp(port).await,
    }
}

/// The port the local server of `config_path` is bound to: the verified `.server.json` port
/// (it may differ from the config after `server --port`), else the configured port.
pub async fn local_server_port(config_path: &Path, cfg: &TeamProxyConfig) -> u16 {
    local_server_port_with(&system_ops(), config_path, cfg).await
}

pub async fn local_server_port_with(ops: &SharedOps, config_path: &Path, cfg: &TeamProxyConfig) -> u16 {
    match verified_server_state(ops, config_path).await {
        Some(st) if st.port > 0 => st.port,
        _ => cfg.effective_port(),
    }
}

// ── Waiting ──────────────────────────────────────────────────────────────

/// Wait until no local server is left: neither a verified `.server.json` process nor an open
/// port. A draining (503) or key-mismatched (401) server still counts as running.
pub async fn wait_until_server_down(config_path: &Path, port: u16, timeout: Duration) -> Result<(), LifecycleError> {
    wait_until_server_down_with(&system_ops(), config_path, port, timeout).await
}

pub async fn wait_until_server_down_with(
    ops: &SharedOps,
    config_path: &Path,
    port: u16,
    timeout: Duration,
) -> Result<(), LifecycleError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if !probe_local_server_with(ops, config_path, port).await.running() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(LifecycleError::StillRunning { port, waited: timeout });
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Wait until the server is up: its port accepts connections and — for a local pool server —
/// its `.server.json` names a verified process. A remote-client relay is ready once its port is
/// open (its `/teamproxy/*` answers only while the remote is up).
pub async fn wait_until_server_ready(
    config_path: &Path,
    port: u16,
    is_remote_client: bool,
    timeout: Duration,
) -> Result<(), LifecycleError> {
    wait_ready(&system_ops(), config_path, port, Readiness::of(is_remote_client), timeout, None).await.map(drop)
}

pub async fn wait_until_server_ready_with(
    ops: &SharedOps,
    config_path: &Path,
    port: u16,
    is_remote_client: bool,
    timeout: Duration,
) -> Result<(), LifecycleError> {
    wait_ready(ops, config_path, port, Readiness::of(is_remote_client), timeout, None).await.map(drop)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Readiness {
    /// The port accepts connections (relays, and legacy services that may predate `.server.json`).
    PortOpen,
    /// The port accepts connections and `.server.json` names a verified process.
    VerifiedServer,
}

impl Readiness {
    fn of(is_remote_client: bool) -> Self {
        if is_remote_client {
            Readiness::PortOpen
        } else {
            Readiness::VerifiedServer
        }
    }
}

async fn wait_ready(
    ops: &SharedOps,
    config_path: &Path,
    port: u16,
    readiness: Readiness,
    timeout: Duration,
    mut child: Option<&mut Box<dyn SpawnedServer>>,
) -> Result<u16, LifecycleError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let up = match readiness {
            Readiness::PortOpen => port_accepts_tcp(port).await.then_some(port),
            Readiness::VerifiedServer => {
                let expected_pid = child.as_deref().and_then(|c| c.pid());
                let named = verified_server_state(ops, config_path)
                    .await
                    .filter(|s| expected_pid.is_none_or(|p| s.pid == p));
                // `--port 0`: the OS picked the port; the child's own verified record names the
                // one it got. Any other port is the one the server must bind (probed every time).
                let at = if port == 0 { named.as_ref().map_or(0, |s| s.port) } else { port };
                let open = at > 0 && port_accepts_tcp(at).await;
                (open && named.is_some()).then_some(at)
            }
        };
        if let Some(at) = up {
            return Ok(at);
        }
        if let Some(ch) = child.as_deref_mut() {
            if let Some(status) = ch.exit_status() {
                return Err(LifecycleError::ExitedEarly { status, log: ch.log_path() });
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(LifecycleError::NotReady {
                port,
                waited: timeout,
                log: child.as_deref().and_then(|c| c.log_path()),
            });
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn wait_ready_replacement(
    ops: &SharedOps,
    config_path: &Path,
    port: u16,
    old_pid: u32,
    old_start_token: Option<&str>,
    readiness: Readiness,
    timeout: Duration,
) -> Result<u16, LifecycleError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let named = verified_server_state(ops, config_path).await;
        let replaced = named.as_ref().is_some_and(|s| {
            s.pid != old_pid || s.start_token.as_deref() != old_start_token
        });
        let up = match readiness {
            Readiness::VerifiedServer => {
                let at = if port == 0 { named.as_ref().map_or(0, |s| s.port) } else { port };
                let open = at > 0 && port_accepts_tcp(at).await;
                (open && replaced).then_some(at)
            }
            Readiness::PortOpen => {
                let old_still_there = named.as_ref().is_some_and(|s| {
                    s.pid == old_pid && s.start_token.as_deref() == old_start_token
                });
                (!old_still_there && port > 0 && port_accepts_tcp(port).await).then_some(port)
            }
        };
        if let Some(at) = up {
            return Ok(at);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(LifecycleError::NotReady { port, waited: timeout, log: None });
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

// ── Stop ─────────────────────────────────────────────────────────────────

/// What stopping a pool server did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StopReport {
    /// A server actually went down (false: nothing of ours was running).
    pub stopped: bool,
    /// The OS service label when the service manager stopped it.
    pub service: Option<String>,
    /// The `.server.json` pid, when one was recorded.
    pub pid: Option<u32>,
    /// The verified `.server.json` process was terminated.
    pub pid_terminated: bool,
    /// Legacy services stopped for this session (definitions kept: they start again at login).
    pub legacy_stopped: Vec<LegacyService>,
}

/// Facts about who owns a pool's server, gathered once per action.
struct Ownership {
    label: String,
    owns_config: bool,
    service: Option<ServiceStatus>,
    legacy: Vec<LegacyService>,
    server_supervision: Option<ServerSupervision>,
    server_descends_from_service: Option<bool>,
    server_descends_from_legacy: bool,
}

impl Ownership {
    fn facts(&self, server_pid: Option<u32>) -> OwnershipFacts<'_> {
        OwnershipFacts {
            owns_config: self.owns_config,
            service: self.service.as_ref(),
            legacy: &self.legacy,
            server_pid,
            server_supervision: self.server_supervision,
            server_descends_from_service: self.server_descends_from_service,
            server_descends_from_legacy: self.server_descends_from_legacy,
        }
    }
}

async fn ownership(
    ops: &SharedOps,
    pool: PoolKind,
    config_path: &Path,
    verified_state: Option<&ServerStateFile>,
) -> Result<Ownership, LifecycleError> {
    let cfg = config_path.to_path_buf();
    let verified_pid = verified_state.map(|s| s.pid);
    let recorded_supervision = verified_state.and_then(|s| s.supervision);
    blocking(ops, move |o| {
        let label = o.service_label(pool);
        let default_config = o.default_config_path(pool);
        let owns = |label: &str| service_owns_config(&o.service_definition(label), pool, &default_config, &cfg);
        let owns_config = owns(&label);
        let service = o.service_status(&label).ok();
        // Legacy services run the default pool config only: a foreign config never asks.
        let legacy = if owns_config { owned_legacy(o.detect_legacy(pool), owns) } else { Vec::new() };
        let server_supervision = recorded_supervision
            .or_else(|| verified_pid.and_then(|pid| o.process_supervision(pool, pid)));
        let descends_from = |running: bool, pid: Option<u32>| match (pid.filter(|_| running), verified_pid) {
            (Some(parent), Some(server)) => parent != server && o.is_descendant_of(server, parent),
            _ => false,
        };
        let server_descends_from_service = match (service.as_ref().filter(|s| s.installed), verified_pid) {
            (Some(s), Some(server)) => match s.pid.filter(|_| s.running) {
                Some(pid) => Some(pid == server || o.is_descendant_of(server, pid)),
                None => o.service_runs_process(&label, server),
            },
            _ => None,
        };
        let server_descends_from_legacy = legacy.iter().any(|l| descends_from(l.running, l.pid));
        Ownership {
            label,
            owns_config,
            service,
            legacy,
            server_supervision,
            server_descends_from_service,
            server_descends_from_legacy,
        }
    })
    .await
}

/// Whether the running local server `probe` saw is provably this config's to restart
/// ([`owned_server_running`]): the verified `.server.json` process, or the OS service that runs
/// this config is up. `false` for an unverifiable holder of the port.
pub async fn local_server_owned(pool: PoolKind, config_path: &Path, probe: &LocalServerProbe) -> Result<bool, LifecycleError> {
    local_server_owned_with(&system_ops(), pool, config_path, probe).await
}

pub async fn local_server_owned_with(
    ops: &SharedOps,
    pool: PoolKind,
    config_path: &Path,
    probe: &LocalServerProbe,
) -> Result<bool, LifecycleError> {
    let own = ownership(ops, pool, config_path, probe.verified_state.as_ref()).await?;
    Ok(owned_server_running(probe.verified_pid(), own.service.as_ref(), own.owns_config))
}

/// Stop whatever serves `config_path` locally: the OS service when [`plan_stop_service`] says it
/// owns the server or would bring one back, loaded legacy services when [`plan_stop_legacy`]
/// confirms legacy ownership (session only), then the verified `.server.json` process. When none of that stopped anything but `port` still accepts
/// connections, the holder is not ours to stop: [`LifecycleError::UnownedPortHeld`].
pub async fn stop_local_server(pool: PoolKind, config_path: &Path, port: u16) -> Result<StopReport, LifecycleError> {
    stop_local_server_with(&system_ops(), pool, config_path, port).await
}

pub async fn stop_local_server_with(
    ops: &SharedOps,
    pool: PoolKind,
    config_path: &Path,
    port: u16,
) -> Result<StopReport, LifecycleError> {
    let timeouts = load_config(config_path)
        .ok()
        .flatten()
        .map_or_else(LifecycleTimeouts::default, |cfg| LifecycleTimeouts::for_config(&cfg));
    stop_server(ops, pool, config_path, port, timeouts).await
}

async fn stop_server(
    ops: &SharedOps,
    pool: PoolKind,
    config_path: &Path,
    port: u16,
    timeouts: LifecycleTimeouts,
) -> Result<StopReport, LifecycleError> {
    // Read before anything stops: a server that ends in order removes its own record.
    let state = read_server_state(config_path);
    let verified_state = verified_server_state(ops, config_path).await;
    let own = ownership(ops, pool, config_path, verified_state.as_ref()).await?;
    let facts = own.facts(verified_state.as_ref().map(|s| s.pid));

    // 1. The OS service manager owns the server or would start one on the freed port: a
    //    signalled pid alone would just be respawned.
    let service_running = own.service.as_ref().is_some_and(|s| s.running) || service_owns_server(&facts);
    let mut idle_service_error = None;
    if plan_stop_service(&facts) {
        let label = own.label.clone();
        match blocking(ops, move |o| o.service_stop(&label)).await? {
            // The service had no process: whether that matters shows once the server is down.
            Err(e) if !service_running => idle_service_error = Some(e),
            res => res.map_err(|e| os_err("OS 서비스 중지 실패", e))?,
        }
    }

    // 2. Everything the service manager does not run.
    let mut report = stop_outside_service(ops, pool, config_path, state, &facts, timeouts).await?;
    if let Some(e) = idle_service_error {
        let label = own.label.clone();
        if blocking(ops, move |o| o.service_status(&label)).await?.is_ok_and(|s| s.running) {
            return Err(os_err("OS 서비스 중지 실패", e));
        }
    } else if service_running && plan_stop_service(&facts) {
        report.service = Some(own.label.clone());
        report.stopped = true;
        clear_server_state(config_path);
    }
    if !report.stopped && port_accepts_tcp(port).await {
        return Err(LifecycleError::UnownedPortHeld { port });
    }
    Ok(report)
}

/// Stop what serves `config_path` without the OS service: the legacy services that own the server,
/// then the process `state` records.
async fn stop_outside_service(
    ops: &SharedOps,
    pool: PoolKind,
    config_path: &Path,
    state: Option<ServerStateFile>,
    facts: &OwnershipFacts<'_>,
    timeouts: LifecycleTimeouts,
) -> Result<StopReport, LifecycleError> {
    let mut report = StopReport { pid: state.as_ref().map(|s| s.pid), ..StopReport::default() };

    // Loaded legacy services are booted out for this session only when the same
    // `legacy_owns_server` rule confirms they own this pool (never for an unrelated daemon).
    let legacy_running_before = facts.legacy.iter().any(|l| l.running);
    if plan_stop_legacy(facts) {
        report.legacy_stopped = blocking(ops, move |o| o.stop_legacy(pool))
            .await?
            .map_err(|e| os_err("레거시 서비스 중지 실패", e))?;
    }

    // The recorded process, only after it proves its identity (a reused pid never matches).
    if let Some(state) = &state {
        report.pid_terminated = terminate_recorded_server(ops, state, timeouts)
            .await?
            .map_err(|e| os_err("서버 프로세스 중지 실패", e))?;
    }

    report.stopped = (!report.legacy_stopped.is_empty() && legacy_running_before) || report.pid_terminated;
    // Stopped or already gone: the record is stale. While its port is still served, an identity
    // that did not verify may yet be that server's: without the record nothing could stop it later.
    if let Some(state) = state {
        if report.stopped || !port_accepts_tcp(state.port).await {
            clear_server_state(config_path);
        }
    }
    Ok(report)
}

/// What [`purge_pool`] left behind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PurgeReport {
    /// The config was a link: only the link is gone, and this file, which holds the accounts and
    /// their tokens, is still there.
    pub kept_target: Option<PathBuf>,
}

impl PurgeReport {
    /// What the user is told about [`PurgeReport::kept_target`] (CLI and GUI).
    pub fn kept_note(&self, config_path: &Path) -> Option<String> {
        let target = self.kept_target.as_ref()?;
        Some(format!(
            "{}은(는) 링크라 링크만 지웠고, 계정 토큰이 든 원본 {}은(는) 남아 있습니다",
            config_path.display(),
            target.display()
        ))
    }
}

/// `uninstall --purge` of one pool: stop its local server, then delete its config, `.server.json`
/// and quota cache. A server that cannot be stopped — or that an external supervisor would bring
/// back — keeps every file: it would write its accounts into a deleted config. A config that is a
/// link loses only the link ([`PurgeReport::kept_target`]).
pub async fn purge_pool(pool: PoolKind, config_path: &Path) -> Result<PurgeReport, LifecycleError> {
    purge_pool_with(&system_ops(), pool, config_path).await
}

pub async fn purge_pool_with(
    ops: &SharedOps,
    pool: PoolKind,
    config_path: &Path,
) -> Result<PurgeReport, LifecycleError> {
    let files = [get_server_state_path(config_path), get_quota_cache_path(config_path), config_path.to_path_buf()];
    if !files.iter().any(|f| f.symlink_metadata().is_ok()) {
        return Ok(PurgeReport::default());
    }
    // An unreadable config is still purged: its server, if any, is the one `.server.json` records.
    let cfg = load_config_readonly(config_path).ok().flatten().unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let port = local_server_port_with(ops, config_path, &cfg).await;
    let verified_state = verified_server_state(ops, config_path).await;
    let own = ownership(ops, pool, config_path, verified_state.as_ref()).await?;
    let facts = own.facts(verified_state.as_ref().map(|s| s.pid));
    if external_supervisor_owns_server(&facts) {
        return Err(LifecycleError::Os(
            "외부 감독 프로세스가 이 풀 서버를 다시 띄우므로 끌 수 없습니다. 감독 프로세스를 먼저 멈추세요.".to_string(),
        ));
    }
    stop_local_server_with(ops, pool, config_path, port).await?;
    let linked = config_path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink());
    let kept_target = if linked { config_path.canonicalize().ok() } else { None };
    for file in &files {
        match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(os_err(&format!("{} 삭제 실패", file.display()), e));
            }
            _ => {}
        }
    }
    Ok(PurgeReport { kept_target })
}

/// Signal the process `state` records — only after it proves its identity (a reused pid never
/// matches) — and wait for it to end within [`LifecycleTimeouts::supervisor_drain_grace`]; `true`
/// when it was stopped. The one way a server process is ended, whether nothing or a supervisor
/// brings it back.
async fn terminate_recorded_server(
    ops: &SharedOps,
    state: &ServerStateFile,
    timeouts: LifecycleTimeouts,
) -> Result<anyhow::Result<bool>, LifecycleError> {
    let Some(id) = state_identity(state) else {
        return Ok(Ok(false));
    };
    let grace = timeouts.supervisor_drain_grace();
    blocking(ops, move |o| {
        if o.identity_matches(&id) {
            o.terminate_verified_graceful(&id, grace)
        } else {
            Ok(false)
        }
    })
    .await
}

// ── Restart ──────────────────────────────────────────────────────────────

/// Wait limits for restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LifecycleTimeouts {
    /// For the port to be released once the old server process has ended (its end itself is
    /// waited for in [`LifecycleTimeouts::supervisor_drain_grace`]).
    pub stop: Duration,
    /// For the new server to come up.
    pub ready: Duration,
}

impl Default for LifecycleTimeouts {
    fn default() -> Self {
        // A cold start on a loaded machine (first exec, page cache, TLS roots) can take several
        // seconds; a start that fails early is reported at once ([`LifecycleError::ExitedEarly`]),
        // so the ready wait only bounds a server that never answers.
        Self { stop: Duration::from_secs(6), ready: Duration::from_secs(15) }
    }
}

impl LifecycleTimeouts {
    /// The wait limits `cfg` asks for: its `lifecycleWaitMs` test hook bounds both waits, and a
    /// config without it (every real one) gets [`LifecycleTimeouts::default`].
    pub fn for_config(cfg: &TeamProxyConfig) -> Self {
        match cfg.lifecycle_wait_ms {
            Some(ms) => Self { stop: Duration::from_millis(ms), ready: Duration::from_millis(ms) },
            None => Self::default(),
        }
    }

    /// How long a signalled server process gets before SIGKILL, on a plain stop as on a restart:
    /// [`SERVER_STOP_GRACE`], or a shorter test-hook limit (`lifecycleWaitMs` below the default
    /// stop wait) as-is.
    pub fn supervisor_drain_grace(&self) -> Duration {
        if self.stop < Self::default().stop {
            self.stop
        } else {
            SERVER_STOP_GRACE
        }
    }

    /// Replacement-PID ready budget for Phase 2 of a [`RestartPlan::Supervisor`] restart.
    ///
    /// Production waits sum `self.ready` and the OS supervisor's restart backoff
    /// ([`teamproxy_platform::SUPERVISOR_RESTART_INTERVAL`]) so a throttled supervisor respawn
    /// does not trip a false `NotReady`; a shorter test-hook limit (`lifecycleWaitMs` below the
    /// default ready wait) is honoured as-is so failure-path tests finish immediately.
    pub fn supervisor_ready_timeout(&self) -> Duration {
        if self.ready < Self::default().ready {
            self.ready
        } else {
            self.ready
                .saturating_add(teamproxy_platform::SUPERVISOR_RESTART_INTERVAL)
        }
    }
}

/// What restart did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartReport {
    pub plan: RestartPlan,
    /// The port the restarted server listens on.
    pub port: u16,
    /// The stop step before the new server: a [`RestartPlan::Daemon`] or [`RestartPlan::Supervisor`]
    /// restart, or a [`RestartPlan::Service`] one that found a server the service did not start.
    pub stopped: Option<StopReport>,
    /// Legacy services kickstarted by a [`RestartPlan::Legacy`] restart.
    pub legacy_restarted: Vec<LegacyService>,
}

/// Restart the local server of `config_path` (currently on `port`) through the one
/// [`plan_restart`] rule: the OS service of this config (a server it did not start is stopped
/// first), else the owning legacy service, else stop + background daemon started from `cli_bin`.
pub async fn restart_local_server(
    pool: PoolKind,
    config_path: &Path,
    port: u16,
    cli_bin: &Path,
) -> Result<RestartReport, LifecycleError> {
    restart_local_server_opt(pool, config_path, port, Some(cli_bin)).await
}

/// Same as [`restart_local_server`], but only requires `cli_bin` when the chosen plan actually
/// needs to spawn a background daemon (OS service, legacy service, and external supervisor plans
/// succeed without a CLI binary on PATH).
pub async fn restart_local_server_opt(
    pool: PoolKind,
    config_path: &Path,
    port: u16,
    cli_bin: Option<&Path>,
) -> Result<RestartReport, LifecycleError> {
    let launch = ServerLaunch::new(cli_bin.unwrap_or_else(|| Path::new("")));
    restart_local_server_with(
        &system_ops(),
        pool,
        config_path,
        port,
        &launch,
        LifecycleTimeouts::default(),
    )
    .await
}

/// A `--port` / `--host` override with a service/legacy owner is refused at once
/// ([`LifecycleError::OverrideNeedsDaemon`]) instead of waiting for a port the owner never binds.
pub async fn restart_local_server_with(
    ops: &SharedOps,
    pool: PoolKind,
    config_path: &Path,
    port: u16,
    launch: &ServerLaunch,
    timeouts: LifecycleTimeouts,
) -> Result<RestartReport, LifecycleError> {
    launch_local_server(ops, pool, config_path, port, launch, timeouts, LaunchIntent::Restart).await
}

/// Bring up the local server of `config_path` when none runs yet (`server --daemon`), through
/// the same [`plan_restart`] rule as a restart — except that a `--port` / `--host` override
/// always runs a background daemon on the override ([`plan_launch`]): an OS service would come
/// up on its configured port instead.
pub async fn start_local_server_with(
    ops: &SharedOps,
    pool: PoolKind,
    config_path: &Path,
    port: u16,
    launch: &ServerLaunch,
    timeouts: LifecycleTimeouts,
) -> Result<RestartReport, LifecycleError> {
    launch_local_server(ops, pool, config_path, port, launch, timeouts, LaunchIntent::Start).await
}

/// Spawn a background daemon on `launch` directly — never consulting or bootstrapping OS/legacy
/// services. Used by `HandOver::RespawnDaemon` so a daemon child stays a daemon even when a
/// legacy plist exists on disk (no launchd↔daemon ping-pong).
pub async fn respawn_daemon_local_server_with(
    ops: &SharedOps,
    pool: PoolKind,
    config_path: &Path,
    launch: &ServerLaunch,
    timeouts: LifecycleTimeouts,
) -> Result<RestartReport, LifecycleError> {
    let cfg = load_config(config_path)
        .map_err(|e| LifecycleError::Config(e.to_string()))?
        .unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let new_port = launch.port_override.unwrap_or_else(|| cfg.effective_port());
    let bound = spawn_and_wait_daemon(ops, pool, config_path, new_port, launch, timeouts.ready).await?;
    Ok(RestartReport {
        plan: RestartPlan::Daemon,
        port: bound,
        stopped: None,
        legacy_restarted: Vec::new(),
    })
}

/// After the daemon on `old_port` was stopped for an OS service that then could not be started:
/// serve the pool again as before. The note for the error message.
async fn bring_daemon_back(
    ops: &SharedOps,
    pool: PoolKind,
    config_path: &Path,
    old_port: u16,
    cli_bin: &Path,
    timeouts: LifecycleTimeouts,
) -> String {
    let configured = load_config(config_path).ok().flatten().map(|c| c.effective_port());
    let launch = ServerLaunch {
        port_override: (configured != Some(old_port)).then_some(old_port),
        ..ServerLaunch::new(cli_bin)
    };
    match respawn_daemon_local_server_with(ops, pool, config_path, &launch, timeouts).await {
        Ok(r) => format!(" — 멈췄던 서버는 백그라운드로 다시 띄웠습니다 (포트 {})", r.port),
        Err(e) => format!(" — 멈췄던 서버도 다시 띄우지 못했습니다: {e}"),
    }
}

async fn spawn_and_wait_daemon(
    ops: &SharedOps,
    pool: PoolKind,
    config_path: &Path,
    new_port: u16,
    launch: &ServerLaunch,
    ready_timeout: Duration,
) -> Result<u16, LifecycleError> {
    if launch.cli_bin.as_os_str().is_empty() {
        return Err(LifecycleError::Os(
            "teamproxy CLI 바이너리를 찾을 수 없습니다. 같은 폴더나 PATH에 배치하세요.".to_string(),
        ));
    }
    let context = format!("프록시 서버 실행 실패({})", launch.cli_bin.display());
    let (cfg_path, launch) = (config_path.to_path_buf(), launch.clone());
    let mut child = blocking(ops, move |o| o.spawn_server(pool, &cfg_path, &launch))
        .await?
        .map_err(|e| os_err(&context, e))?;
    // The daemon is this very binary, which records `.server.json` as a pool server and as
    // a relay alike: ready only once that record names the verified child — an open port
    // alone (a relay binds before it writes the record) would hand back an unrecorded pid.
    let ready = wait_ready(
        ops,
        config_path,
        new_port,
        Readiness::VerifiedServer,
        ready_timeout,
        Some(&mut child),
    )
    .await;
    if let Err(e @ LifecycleError::NotReady { .. }) = ready {
        // A daemon that never came up must not linger as an orphan holding the port
        // (or coming up later behind a reported failure): stop the child we spawned.
        if let Some(pid) = blocking(ops, move |_| child.terminate()).await? {
            if read_server_state(config_path).is_some_and(|s| s.pid == pid) {
                clear_server_state(config_path);
            }
        }
        return Err(e);
    }
    // The daemon outlives this call; its exit is reaped off-thread.
    child.detach();
    ready
}

async fn launch_local_server(
    ops: &SharedOps,
    pool: PoolKind,
    config_path: &Path,
    port: u16,
    launch: &ServerLaunch,
    timeouts: LifecycleTimeouts,
    intent: LaunchIntent,
) -> Result<RestartReport, LifecycleError> {
    let cfg = load_config(config_path)
        .map_err(|e| LifecycleError::Config(e.to_string()))?
        .unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let is_remote_client = cfg.client.is_some();
    let new_port = launch.port_override.unwrap_or_else(|| cfg.effective_port());

    let verified_state = probe_local_server_with(ops, config_path, port).await.verified_state;
    let server_pid = verified_state.as_ref().map(|s| s.pid);
    let own = ownership(ops, pool, config_path, verified_state.as_ref()).await?;
    let facts = own.facts(server_pid);
    let owner = plan_restart(&facts);
    let owner_running = match &owner {
        RestartPlan::Service(_) => own.service.as_ref().is_some_and(|s| s.installed && s.running),
        RestartPlan::Legacy => own.owns_config && own.legacy.iter().any(|l| l.running),
        RestartPlan::Supervisor => true,
        RestartPlan::Daemon => false,
    };
    let plan = plan_launch(owner, launch.has_override(), intent, owner_running)
        .map_err(|owner| LifecycleError::OverrideNeedsDaemon { owner })?;
    let mut report = RestartReport { plan: plan.clone(), port: new_port, stopped: None, legacy_restarted: Vec::new() };

    match plan {
        RestartPlan::Service(label) => {
            // A daemon started beside the service would keep its port: the service could never come up.
            if intent == LaunchIntent::Restart && server_pid.is_some() && !service_owns_server(&facts) {
                let state = verified_state.clone();
                report.stopped = Some(stop_outside_service(ops, pool, config_path, state, &facts, timeouts).await?);
            }
            let (cfg_path, launch_owned) = (config_path.to_path_buf(), launch.clone());
            if let Err(e) =
                blocking(ops, move |o| o.service_restart(pool, &label, &cfg_path, &launch_owned)).await?
            {
                let note = match report.stopped {
                    Some(_) => bring_daemon_back(ops, pool, config_path, port, &launch.cli_bin, timeouts).await,
                    None => String::new(),
                };
                return Err(os_err("OS 서비스 재시작 실패", format!("{e}{note}")));
            }
            report.port = match (intent, verified_state) {
                (LaunchIntent::Restart, Some(old_state)) => {
                    wait_ready_replacement(
                        ops,
                        config_path,
                        new_port,
                        old_state.pid,
                        old_state.start_token.as_deref(),
                        Readiness::of(is_remote_client),
                        timeouts.ready,
                    )
                    .await?
                }
                _ => {
                    wait_ready(
                        ops,
                        config_path,
                        new_port,
                        Readiness::of(is_remote_client),
                        timeouts.ready,
                        None,
                    )
                    .await?
                }
            };
        }
        RestartPlan::Legacy => {
            let restarted = blocking(ops, move |o| o.restart_legacy(pool))
                .await?
                .map_err(|e| os_err("레거시 서비스 재시작 실패", e))?;
            if restarted.is_empty() {
                return Err(LifecycleError::Os("레거시 서비스를 다시 띄우지 못했습니다.".to_string()));
            }
            report.legacy_restarted = restarted;
            // A legacy service may run a build that predates `.server.json` identity records.
            wait_ready(ops, config_path, new_port, Readiness::PortOpen, timeouts.ready, None).await?;
        }
        RestartPlan::Supervisor => {
            if intent == LaunchIntent::Restart {
                if let Some(old_state) = verified_state {
                    // Phase 1: signal the old process and let it complete its graceful drain.
                    let old_pid = old_state.pid;
                    let old_token = old_state.start_token.clone();
                    let terminated = terminate_recorded_server(ops, &old_state, timeouts)
                        .await?
                        .map_err(|e| os_err("감독 중인 서버 종료 요청 실패", e))?;
                    // Drop the old record only if the supervisor has not already replaced it.
                    if read_server_state(config_path).is_some_and(|s| {
                        s.pid == old_pid && s.start_token == old_token
                    }) {
                        clear_server_state(config_path);
                    }
                    report.stopped = Some(StopReport {
                        stopped: terminated,
                        service: None,
                        pid: Some(old_pid),
                        pid_terminated: terminated,
                        legacy_stopped: Vec::new(),
                    });
                    // Phase 2: wait for the supervisor's restart backoff plus replacement PID readiness.
                    report.port = wait_ready_replacement(
                        ops,
                        config_path,
                        new_port,
                        old_pid,
                        old_token.as_deref(),
                        Readiness::of(is_remote_client),
                        timeouts.supervisor_ready_timeout(),
                    )
                    .await?;
                }
            } else {
                report.port = wait_ready(
                    ops,
                    config_path,
                    new_port,
                    Readiness::of(is_remote_client),
                    timeouts.ready,
                    None,
                )
                .await?;
            }
        }
        RestartPlan::Daemon => {
            if intent == LaunchIntent::Restart {
                report.stopped = Some(stop_server(ops, pool, config_path, port, timeouts).await?);
                wait_until_server_down_with(ops, config_path, port, timeouts.stop).await?;
            }
            report.port = spawn_and_wait_daemon(ops, pool, config_path, new_port, launch, timeouts.ready).await?;
        }
    }
    Ok(report)
}

// ── Service install ──────────────────────────────────────────────────────

/// What [`install_pool_service`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceInstallReport {
    pub status: ServiceStatus,
    /// The server that was stopped to hand its port over to the service.
    pub stopped_pid: Option<u32>,
    /// Legacy services the install retired.
    pub retired_legacy: Vec<String>,
}

/// Register `config_path`'s OS service, running `program` — the one path of CLI
/// `install --service` and the GUI. Refused before anything changes when the service (or a legacy
/// one it would replace) runs another config, when an external supervisor keeps this config's
/// server up, or when something unverifiable holds its port. A missing config is created. The
/// verified server the service did not start is stopped first: the new service could never take
/// its port. When that server cannot be stopped nothing is registered, and when the registration
/// fails, or the service's server does not come up in its place, it is started again — in the
/// latter case the registration is undone too: what it replaced (an earlier one, macOS legacy
/// agents) is back, or named in the error.
pub async fn install_pool_service(
    pool: PoolKind,
    program: &Path,
    config_path: &Path,
) -> Result<ServiceInstallReport, LifecycleError> {
    install_pool_service_with(&system_ops(), pool, program, config_path).await
}

pub async fn install_pool_service_with(
    ops: &SharedOps,
    pool: PoolKind,
    program: &Path,
    config_path: &Path,
) -> Result<ServiceInstallReport, LifecycleError> {
    let verified_state = verified_server_state(ops, config_path).await;
    let own = ownership(ops, pool, config_path, verified_state.as_ref()).await?;
    let facts = own.facts(verified_state.as_ref().map(|s| s.pid));

    let (label, cfg_path) = (own.label.clone(), config_path.to_path_buf());
    let (retired_legacy, conflict) = blocking(ops, move |o| {
        let legacy: Vec<String> = o.detect_legacy(pool).into_iter().map(|l| l.label).collect();
        let labels = legacy.iter().map(String::as_str);
        let conflict = service_install_conflict(&label, labels, pool, &cfg_path, |l| o.service_definition(l));
        (legacy, conflict)
    })
    .await?;
    if let Some(why) = conflict {
        return Err(LifecycleError::Os(why));
    }
    if external_supervisor_owns_server(&facts) {
        return Err(LifecycleError::Os(
            "외부 감독 프로세스가 이 풀 서버를 돌리고 있어, 서비스를 등록하면 같은 포트를 두고 부딪칩니다. 등록하지 않았습니다 — 감독 프로세스를 먼저 멈추세요."
                .to_string(),
        ));
    }
    let cfg = load_config_readonly(config_path).ok().flatten().unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let port = cfg.effective_port();
    let replaced_with_the_service = facts.service.is_some_and(|s| s.running) || facts.legacy.iter().any(|l| l.running);
    if !replaced_with_the_service
        && verified_state.as_ref().is_none_or(|s| s.port != port)
        && port_accepts_tcp(port).await
    {
        return Err(LifecycleError::UnownedPortHeld { port });
    }

    // Only a registered server needs a config before login (`allowNoAccounts`).
    if !config_path.exists() {
        atomic_config_update(config_path, pool, |c| {
            if c.accounts.is_empty() && c.client.is_none() {
                c.proxy.allow_no_accounts = Some(true);
            }
            Ok(())
        })
        .map_err(|e| LifecycleError::ConfigCreate(format!("설정 생성 실패({}): {e}", config_path.display())))?;
    }

    // A server of the service itself or of a legacy one is replaced by `service_install`.
    let timeouts = LifecycleTimeouts::for_config(&cfg);
    let handed_over = verified_state.filter(|_| !service_owns_server(&facts) && !legacy_owns_server(&facts));
    if let Some(server) = handed_over.clone() {
        stop_outside_service(ops, pool, config_path, Some(server), &facts, timeouts).await?;
    }
    let config = service_config_for(pool, own.label.clone(), program.to_path_buf(), config_path);
    let (status, undo) = match blocking(ops, move |o| o.service_install_with_undo(&config)).await? {
        Ok(installed) => installed,
        Err(e) => {
            let note = match handed_over {
                Some(s) => bring_daemon_back(ops, pool, config_path, s.port, program, timeouts).await,
                None => String::new(),
            };
            return Err(LifecycleError::Os(format!("{e}{note}")));
        }
    };
    if let Some(old) = &handed_over {
        let readiness = Readiness::of(cfg.client.is_some());
        let timeout = timeouts.supervisor_ready_timeout();
        let up =
            wait_ready_replacement(ops, config_path, port, old.pid, old.start_token.as_deref(), readiness, timeout).await;
        if let Err(e) = up {
            // The daemon first: a registration that comes back may start a service that was trying
            // for the same port beside it before, too.
            let label = own.label.clone();
            let not_stopped = match blocking(ops, move |o| o.service_stop(&label)).await? {
                Ok(()) => String::new(),
                Err(e) => format!(" — 새 서비스를 멈추지 못했습니다({e:#})"),
            };
            let daemon = bring_daemon_back(ops, pool, config_path, old.port, program, timeouts).await;
            let undone = match blocking(ops, move |o| undo(o)).await? {
                Ok(put_back) if put_back.is_empty() => "새 등록은 지웠습니다".to_string(),
                Ok(put_back) => format!("새 등록은 지우고 전에 있던 등록({})을 되살렸습니다", put_back.join(", ")),
                Err(e) => format!("등록을 설치 전으로 다 되돌리지는 못했습니다: {e:#}"),
            };
            return Err(LifecycleError::Os(format!(
                "서비스를 등록했지만 서버가 뜨지 않아 되돌립니다: {e}{not_stopped}{daemon} — {undone}"
            )));
        }
    }
    Ok(ServiceInstallReport { status, stopped_pid: handed_over.map(|s| s.pid), retired_legacy })
}

// ── Sync ─────────────────────────────────────────────────────────────────

/// How the HTTP sync call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpSync {
    /// 2xx: the server re-read its config synchronously.
    Synced,
    /// The server answered with this status.
    Status(u16),
    /// No HTTP answer (connect / timeout / protocol error).
    Unreachable,
}

/// Whether a failed HTTP sync may fall back to SIGHUP: the server would not take the call
/// (`401`/`403` key mismatch after a key change, `404`/`405` older build, `503` busy) or did not
/// answer. Any other status (e.g. `500`: the reload itself failed) is not retried by signal —
/// the same reload would fail again.
pub fn sighup_fallback_allowed(http: HttpSync) -> bool {
    match http {
        HttpSync::Synced => false,
        HttpSync::Unreachable => true,
        HttpSync::Status(code) => matches!(code, 401 | 403 | 404 | 405 | 503),
    }
}

fn loopback_client(timeout: Duration) -> Option<reqwest::Client> {
    // Never through an HTTP(S)_PROXY from the environment: the request carries the proxy key.
    reqwest::Client::builder()
        .use_preconfigured_tls(teamproxy_core::tls::build_rustls_client_config(&[b"http/1.1"]))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .ok()
}

async fn http_sync(port: u16, api_key: Option<&str>) -> HttpSync {
    let Some(client) = loopback_client(HTTP_SYNC_TIMEOUT) else {
        return HttpSync::Unreachable;
    };
    let mut req = client.post(format!("http://127.0.0.1:{port}/teamclaude/accounts/sync"));
    if let Some(k) = api_key.filter(|k| !k.is_empty()) {
        req = req.header("x-api-key", k);
    }
    match req.send().await {
        Ok(resp) if resp.status().is_success() => HttpSync::Synced,
        Ok(resp) => HttpSync::Status(resp.status().as_u16()),
        Err(_) => HttpSync::Unreachable,
    }
}

/// Tell the local server of `config_path` (on `port`) to re-read its config. Only the verified
/// `.server.json` process whose port is up is contacted: the synchronous HTTP sync first; when
/// the server will not take it ([`sighup_fallback_allowed`]), SIGHUP to that process. A
/// remote-client relay reads its config only at startup, a port holder that cannot be verified
/// is never contacted, and Windows has no SIGHUP: those report [`SyncOutcome::RestartRequired`].
pub async fn notify_running_server_sync(pool: PoolKind, config_path: &Path, port: u16) -> SyncOutcome {
    notify_running_server_sync_with(&system_ops(), pool, config_path, port).await
}

pub async fn notify_running_server_sync_with(
    ops: &SharedOps,
    pool: PoolKind,
    config_path: &Path,
    port: u16,
) -> SyncOutcome {
    let probe = probe_local_server_with(ops, config_path, port).await;
    if !probe.running() {
        return SyncOutcome::NotRunning;
    }
    let cfg = load_config(config_path).ok().flatten().unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    if cfg.client.is_some() {
        // The relay would forward the sync to the remote pool, which is not what changed.
        return SyncOutcome::RestartRequired;
    }
    // The call carries the proxy key: only to the verified server while its port is up — never
    // to whatever else holds the port, and not to a server still starting or draining.
    let Some(pid) = probe.sighup_target() else {
        return SyncOutcome::RestartRequired;
    };
    let http = http_sync(port, cfg.proxy.api_key.as_deref()).await;
    if http == HttpSync::Synced {
        return SyncOutcome::LiveReloaded;
    }
    if !sighup_fallback_allowed(http) {
        return SyncOutcome::RestartRequired;
    }
    match blocking(ops, move |o| o.send_sighup(pid)).await {
        Ok(Ok(true)) => SyncOutcome::LiveReloaded,
        _ => SyncOutcome::RestartRequired,
    }
}

#[cfg(test)]
mod tests {
    //! Loopback TCP and temp dirs only: the fake [`LifecycleOps`] never touches a real service
    //! or process, and no test binds a real pool port (3456–3461).
    use super::*;
    use std::collections::HashMap;
    use std::net::TcpListener;
    use std::sync::Mutex;
    use teamproxy_core::config::write_server_state;
    use teamproxy_testkit::{closed_port, never_finishes, within, ReservedPort, HANG_GUARD, NEVER_HAPPENS};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A launch that comes up: it ends on the ready signal; the deadlines only stop a hang.
    const PATIENT: LifecycleTimeouts = LifecycleTimeouts { stop: HANG_GUARD, ready: HANG_GUARD };

    /// A launch whose new server never comes up: the ready deadline firing is the outcome.
    const NEVER_READY: LifecycleTimeouts = LifecycleTimeouts { stop: HANG_GUARD, ready: NEVER_HAPPENS };

    /// How many times the lifecycle finds a late-recording child's port open before the child
    /// records `.server.json`: more ready polls than a sub-second ready wait allows.
    const LATE_RECORD_PROBES: usize = 8;

    /// A port nobody listens on is closed even when the probe's own socket got that very port.
    #[tokio::test]
    async fn a_socket_connected_to_itself_is_not_an_open_port() {
        let own = tokio::net::TcpSocket::new_v4().unwrap();
        own.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = own.local_addr().unwrap();
        // An OS that refuses such a connection outright has nothing to tell apart.
        if let Ok(stream) = within("the connection to itself", own.connect(addr)).await {
            assert_eq!(stream.peer_addr().unwrap(), addr);
            assert!(!reached_a_listener(&stream));
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        assert!(port_accepts_tcp(listener.local_addr().unwrap().port()).await);
    }

    /// Ports held for [`listen`]: nobody else can take one between the test learning its number
    /// and the fake OS's server listening on it.
    static RESERVED: Mutex<Vec<ReservedPort>> = Mutex::new(Vec::new());

    /// A fresh port only [`listen`] opens (a probe sees it closed until then).
    fn reserved_port() -> u16 {
        let reserved = ReservedPort::new();
        let port = reserved.port();
        RESERVED.lock().unwrap_or_else(|e| e.into_inner()).push(reserved);
        port
    }

    /// Listen on a [`reserved_port`] with the very socket that held it. Each port opens once: a
    /// closed listener's port is free again, so a server that must come up again takes a new one.
    fn listen(port: u16) -> TcpListener {
        let mut reserved = RESERVED.lock().unwrap_or_else(|e| e.into_inner());
        let at = reserved
            .iter()
            .position(|r| r.port() == port)
            .unwrap_or_else(|| panic!("port {port} is not reserved, or was listened on already"));
        reserved.swap_remove(at).listen()
    }

    /// A temp config for `pool` on `port`, optionally a remote client.
    fn write_config(dir: &Path, port: u16, remote_client: bool) -> PathBuf {
        let path = dir.join("teamclaude.json");
        let mut cfg = serde_json::json!({
            "provider": "anthropic",
            "proxy": { "port": port, "apiKey": "key-123" },
            "accounts": []
        });
        if remote_client {
            cfg["client"] = serde_json::json!({ "url": "http://127.0.0.1:9", "token": "t" });
        }
        std::fs::write(&path, cfg.to_string()).unwrap();
        path
    }

    fn record_state(cfg: &Path, pid: u32, port: u16) {
        record_state_with(cfg, pid, port, None);
    }

    fn record_state_with(cfg: &Path, pid: u32, port: u16, supervision: Option<ServerSupervision>) {
        write_server_state(
            cfg,
            &ServerStateFile {
                pid,
                port,
                provider: "anthropic".into(),
                started_at: "2026-12-10T00:00:00.000Z".into(),
                start_token: Some(format!("tok-{pid}")),
                start_token_utc: None,
                lifecycle_id: None,
                config_path: Some(cfg.to_string_lossy().to_string()),
                supervision,
                identity_proof: None,
            },
        )
        .unwrap();
    }

    /// Simulated OS: `servers` are the pids that pass the identity check, each holding its port.
    #[derive(Default)]
    struct Fake {
        servers: Mutex<HashMap<u32, Option<TcpListener>>>,
        service: Mutex<Option<ServiceStatus>>,
        service_config: Option<PathBuf>,
        /// What the service manager holds per label; `service_config` answers for the others.
        definitions: Vec<(String, ServiceDefinition)>,
        default_config: PathBuf,
        legacy: Vec<LegacyService>,
        legacy_restart_result: Vec<LegacyService>,
        sighup_works: bool,
        /// What starting a server (service restart, legacy kickstart, spawn, or supervisor respawn) brings up.
        start_as: Mutex<Option<(PathBuf, u32, u16)>>,
        /// Simulated `process_supervision` fallback per PID (for old binaries without `.server.json` supervision).
        supervisions: Mutex<HashMap<u32, ServerSupervision>>,
        /// Simulated `(child_pid, ancestor_pid)` process-tree pairs.
        descendants: Mutex<Vec<(u32, u32)>>,
        /// What the OS says about the server running under the service's scripts (Windows tasks).
        in_service_tree: Option<bool>,
        /// When true, `terminate_verified*` simulates an external supervisor respawning `start_as`.
        respawn_on_terminate: bool,
        /// Optional signal fired when `terminate_verified` or `terminate_verified_graceful` runs.
        notify_on_terminate: Option<Arc<tokio::sync::Notify>>,
        /// `(pid, grace)` pairs recorded by `terminate_verified_graceful`.
        graceful_terminates: Mutex<Vec<(u32, Duration)>>,
        /// The service manager refuses `service_stop` (no user manager to ask).
        service_stop_fails: bool,
        /// Registering or restarting the service fails.
        service_start_fails: bool,
        /// The service is registered, but the server it starts never comes up.
        service_server_dies: bool,
        /// Signalled processes do not end.
        terminate_fails: bool,
        spawn_exits: bool,
        /// A spawned child that neither comes up nor exits: it only records `.server.json`
        /// (`start_as`) without passing the identity check or opening its port.
        spawn_hangs: bool,
        /// With `spawn_hangs`: right after the child's record, another process with this pid
        /// records itself for the same config — a record written while the lifecycle waits.
        record_overwritten_by: Option<u32>,
        /// A spawned child that opens its port at once but records `.server.json` only after the
        /// lifecycle has found the port open [`LATE_RECORD_PROBES`] times — what a relay does
        /// (bind, then write the record), here slower than any short ready wait.
        spawn_records_late: bool,
        /// Pids of spawned children the lifecycle killed.
        killed: Arc<Mutex<Vec<u32>>>,
        /// What undoing the install answers: the labels it put back, or why it could not.
        put_back: Vec<String>,
        undo_fails: Option<&'static str>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl Fake {
        fn log(&self, s: impl Into<String>) {
            self.calls.lock().unwrap().push(s.into());
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        fn add_server(&self, pid: u32, listener: Option<TcpListener>) {
            self.servers.lock().unwrap().insert(pid, listener);
        }
        fn start_server(&self) {
            if let Some((cfg, pid, port)) = self.start_as.lock().unwrap().clone() {
                self.add_server(pid, Some(listen(port)));
                record_state(&cfg, pid, port);
            }
        }
    }

    struct FakeChild {
        exits: bool,
        pid: u32,
        killed: Arc<Mutex<Vec<u32>>>,
    }

    impl SpawnedServer for FakeChild {
        fn exit_status(&mut self) -> Option<String> {
            self.exits.then(|| "exit status: 1".to_string())
        }
        fn log_path(&self) -> Option<PathBuf> {
            Some(PathBuf::from("/tmp/fake-claude.log"))
        }
        fn pid(&self) -> Option<u32> {
            (self.pid != 0).then_some(self.pid)
        }
        fn detach(self: Box<Self>) {}
        fn terminate(&mut self) -> Option<u32> {
            if self.exits {
                return None;
            }
            self.exits = true;
            self.killed.lock().unwrap().push(self.pid);
            Some(self.pid)
        }
    }

    impl LifecycleOps for Fake {
        fn identity_matches(&self, id: &ProcessIdentity) -> bool {
            assert_eq!(id.command_contains.as_deref(), Some("team"));
            assert_eq!(id.start_token, Some(format!("tok-{}", id.pid)));
            self.servers.lock().unwrap().contains_key(&id.pid)
        }
        fn terminate_verified(&self, id: &ProcessIdentity) -> anyhow::Result<bool> {
            self.log(format!("terminate {}", id.pid));
            let removed = self.servers.lock().unwrap().remove(&id.pid).is_some();
            if let Some(ref notify) = self.notify_on_terminate {
                notify.notify_one();
            }
            if removed && self.respawn_on_terminate {
                self.start_server();
            }
            Ok(removed)
        }
        fn terminate_verified_graceful(
            &self,
            id: &ProcessIdentity,
            grace: Duration,
        ) -> anyhow::Result<bool> {
            self.log(format!("terminate_graceful {}", id.pid));
            if self.terminate_fails {
                anyhow::bail!("process {} did not exit", id.pid);
            }
            self.graceful_terminates.lock().unwrap().push((id.pid, grace));
            let removed = self.servers.lock().unwrap().remove(&id.pid).is_some();
            if let Some(ref notify) = self.notify_on_terminate {
                notify.notify_one();
            }
            if removed && self.respawn_on_terminate {
                self.start_server();
            }
            Ok(removed)
        }
        fn send_sighup(&self, pid: u32) -> anyhow::Result<bool> {
            self.log(format!("sighup {pid}"));
            Ok(self.sighup_works)
        }
        fn service_label(&self, pool: PoolKind) -> String {
            format!("teamproxy.{}", pool.pool_key())
        }
        fn service_status(&self, label: &str) -> anyhow::Result<ServiceStatus> {
            self.service
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| anyhow::anyhow!("no service {label}"))
        }
        fn service_definition(&self, label: &str) -> ServiceDefinition {
            if let Some((_, def)) = self.definitions.iter().find(|(l, _)| l == label) {
                return def.clone();
            }
            self.service_config.clone().map_or(ServiceDefinition::Absent, ServiceDefinition::Config)
        }
        fn default_config_path(&self, _pool: PoolKind) -> PathBuf {
            self.default_config.clone()
        }
        fn service_uninstall(&self, label: &str) -> anyhow::Result<()> {
            self.log(format!("service_uninstall {label}"));
            Ok(())
        }
        fn service_install(&self, config: &ServiceConfig) -> anyhow::Result<ServiceStatus> {
            self.log(format!("service_install {}", config.label));
            if self.service_start_fails {
                anyhow::bail!("Unit not found");
            }
            if !self.service_server_dies {
                self.start_server();
            }
            Ok(service_status(true, true, true, None))
        }
        fn service_install_with_undo(&self, config: &ServiceConfig) -> anyhow::Result<(ServiceStatus, InstallUndo)> {
            let status = self.service_install(config)?;
            let (calls, put_back, fails) = (self.calls.clone(), self.put_back.clone(), self.undo_fails);
            let undo = move |_: &dyn LifecycleOps| {
                calls.lock().unwrap().push("undo_install".into());
                fails.map_or(Ok(put_back), |why| Err(anyhow::anyhow!(why)))
            };
            Ok((status, Box::new(undo)))
        }
        fn service_stop(&self, label: &str) -> anyhow::Result<()> {
            self.log(format!("service_stop {label}"));
            if self.service_stop_fails {
                anyhow::bail!("Failed to connect to bus");
            }
            let pid = self.service.lock().unwrap().as_ref().and_then(|s| s.pid);
            if let Some(pid) = pid {
                self.servers.lock().unwrap().remove(&pid);
            }
            Ok(())
        }
        fn service_restart(
            &self,
            _pool: PoolKind,
            label: &str,
            _config_path: &Path,
            _launch: &ServerLaunch,
        ) -> anyhow::Result<()> {
            self.log(format!("service_restart {label}"));
            if self.service_start_fails {
                anyhow::bail!("Unit not found");
            }
            self.start_server();
            Ok(())
        }
        fn detect_legacy(&self, _pool: PoolKind) -> Vec<LegacyService> {
            self.log("detect_legacy");
            self.legacy.clone()
        }
        fn stop_legacy(&self, _pool: PoolKind) -> anyhow::Result<Vec<LegacyService>> {
            self.log("stop_legacy");
            for l in &self.legacy {
                if let Some(pid) = l.pid {
                    self.servers.lock().unwrap().remove(&pid);
                }
            }
            Ok(self.legacy.clone())
        }
        fn restart_legacy(&self, _pool: PoolKind) -> anyhow::Result<Vec<LegacyService>> {
            self.log("restart_legacy");
            if !self.legacy_restart_result.is_empty() {
                self.start_server();
            }
            Ok(self.legacy_restart_result.clone())
        }
        fn spawn_server(
            &self,
            pool: PoolKind,
            config_path: &Path,
            launch: &ServerLaunch,
        ) -> anyhow::Result<Box<dyn SpawnedServer>> {
            self.log(format!("spawn {}", launch.server_args(pool, config_path).join(" ")));
            let start = self.start_as.lock().unwrap().clone();
            let pid = start.as_ref().map_or(0, |(_, pid, _)| *pid);
            if self.spawn_hangs {
                if let Some((cfg, pid, port)) = start {
                    record_state(&cfg, pid, port);
                    if let Some(other) = self.record_overwritten_by {
                        record_state(&cfg, other, port);
                    }
                }
            } else if self.spawn_records_late {
                if let Some((cfg, pid, port)) = start {
                    let listener = listen(port);
                    let prober = listener.try_clone().unwrap();
                    self.add_server(pid, Some(listener));
                    // The record follows the lifecycle's own probes, not a clock: every probe
                    // connects, and only after the last one does the child write `.server.json`.
                    std::thread::spawn(move || {
                        for _ in 0..LATE_RECORD_PROBES {
                            let _ = prober.accept();
                        }
                        record_state(&cfg, pid, port);
                    });
                }
            } else if !self.spawn_exits {
                self.start_server();
            }
            Ok(Box::new(FakeChild { exits: self.spawn_exits, pid, killed: self.killed.clone() }))
        }
        fn process_supervision(&self, _pool: PoolKind, pid: u32) -> Option<ServerSupervision> {
            self.supervisions.lock().unwrap().get(&pid).copied()
        }
        fn service_runs_process(&self, _label: &str, _pid: u32) -> Option<bool> {
            self.in_service_tree
        }
        fn is_descendant_of(&self, child_pid: u32, ancestor_pid: u32) -> bool {
            self.descendants.lock().unwrap().contains(&(child_pid, ancestor_pid))
        }
    }

    fn fake_ops(fake: Fake) -> (Arc<Fake>, SharedOps) {
        let fake = Arc::new(fake);
        let shared: SharedOps = fake.clone();
        (fake, shared)
    }

    fn service_status(installed: bool, enabled: bool, running: bool, pid: Option<u32>) -> ServiceStatus {
        ServiceStatus {
            label: "teamproxy.claude".into(),
            installed,
            enabled,
            running,
            pid,
            detail: None,
            legacy: Vec::new(),
        }
    }

    fn legacy(loaded: bool, running: bool, pid: Option<u32>) -> LegacyService {
        LegacyService {
            label: "com.hyeongsu.teamclaude".into(),
            path: Some(PathBuf::from("/x/com.hyeongsu.teamclaude.plist")),
            loaded,
            running,
            pid,
        }
    }

    #[test]
    fn server_launch_args_pin_pool_config_and_overrides() {
        let mut l = ServerLaunch::new("/bin/teamproxy");
        assert_eq!(
            l.server_args(PoolKind::Codex, Path::new("/c/teamcodex.json")),
            ["codex", "server", "--config", "/c/teamcodex.json"]
        );
        l.port_override = Some(4000);
        l.host_override = Some("0.0.0.0".into());
        assert_eq!(
            l.server_args(PoolKind::Codex, Path::new("/c.json")).join(" "),
            "codex server --config /c.json --port 4000 --host 0.0.0.0"
        );
    }

    #[test]
    fn sighup_fallback_only_for_refused_or_unanswered_sync() {
        for code in [401, 403, 404, 405, 503] {
            assert!(sighup_fallback_allowed(HttpSync::Status(code)), "{code}");
        }
        assert!(sighup_fallback_allowed(HttpSync::Unreachable));
        assert!(!sighup_fallback_allowed(HttpSync::Status(500)));
        assert!(!sighup_fallback_allowed(HttpSync::Status(400)));
        assert!(!sighup_fallback_allowed(HttpSync::Synced));
    }

    #[tokio::test]
    async fn lifecycle_probe_separates_verified_process_from_open_port() {
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake::default());

        let p = probe_local_server_with(&ops, &cfg, port).await;
        assert!(!p.running() && p.verified_state.is_none() && !p.port_open);

        // Open port, no state file: running (something holds it) but nothing to signal.
        let l = listen(port);
        let p = probe_local_server_with(&ops, &cfg, port).await;
        assert!(p.running() && p.port_open && p.sighup_target().is_none());

        // A state file whose pid fails the identity check (reused pid) is not verified.
        record_state(&cfg, 4242, port);
        assert!(probe_local_server_with(&ops, &cfg, port).await.verified_state.is_none());

        fake.add_server(4242, None);
        let p = probe_local_server_with(&ops, &cfg, port).await;
        assert_eq!(p.verified_pid(), Some(4242));
        assert_eq!(p.sighup_target(), Some(4242));
        // Verified but its port is down (starting / draining): never signalled.
        let p = probe_local_server_with(&ops, &cfg, closed_port()).await;
        assert!(p.running() && p.sighup_target().is_none());
        drop(l);

        let mut c = TeamProxyConfig::create_default(PoolKind::Anthropic);
        c.proxy.port = 1;
        assert_eq!(local_server_port_with(&ops, &cfg, &c).await, port);
        fake.servers.lock().unwrap().clear();
        assert_eq!(local_server_port_with(&ops, &cfg, &c).await, 1);
    }

    #[tokio::test]
    async fn lifecycle_wait_down_and_ready() {
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake::default());

        // The holder never lets go here: the deadline firing is the outcome.
        let held = listen(port);
        let err = wait_until_server_down_with(&ops, &cfg, port, NEVER_HAPPENS).await;
        assert!(matches!(err, Err(LifecycleError::StillRunning { port: p, .. }) if p == port));
        // Then it lets go once the next wait has found it running (that wait's probe connects),
        // not after a clock: the probes of the wait above are drained first.
        held.set_nonblocking(true).unwrap();
        while held.accept().is_ok() {}
        held.set_nonblocking(false).unwrap();
        let release = std::thread::spawn(move || {
            let _ = held.accept();
            drop(held);
        });
        wait_until_server_down_with(&ops, &cfg, port, HANG_GUARD).await.unwrap();
        release.join().unwrap();

        // Relay: an open port is enough. Local pool: the port plus a verified `.server.json`.
        // (A port that went down is free again: the server coming up takes a fresh one.)
        let port = reserved_port();
        let l = listen(port);
        wait_until_server_ready_with(&ops, &cfg, port, true, HANG_GUARD).await.unwrap();
        // No `.server.json` yet: the deadline firing is the outcome.
        let err = wait_until_server_ready_with(&ops, &cfg, port, false, NEVER_HAPPENS).await;
        assert!(matches!(err, Err(LifecycleError::NotReady { .. })), "{err:?}");
        record_state(&cfg, 7, port);
        fake.add_server(7, None);
        wait_until_server_ready_with(&ops, &cfg, port, false, HANG_GUARD).await.unwrap();
        drop(l);
    }

    #[tokio::test]
    async fn lifecycle_stop_nothing_running_and_unowned_port() {
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake { default_config: cfg.clone(), ..Fake::default() });

        let r = stop_local_server_with(&ops, PoolKind::Anthropic, &cfg, port).await.unwrap();
        assert!(!r.stopped && r.pid.is_none() && r.service.is_none());

        // Port held by something without a verifiable state file: refuse, signal nothing.
        let held = listen(port);
        record_state(&cfg, 99, port); // pid 99 fails the identity check
        let err = stop_local_server_with(&ops, PoolKind::Anthropic, &cfg, port).await.unwrap_err();
        assert_eq!(err, LifecycleError::UnownedPortHeld { port });
        assert!(err.to_string().contains(&port.to_string()));
        assert!(!fake.calls().iter().any(|c| c.starts_with("terminate")), "{:?}", fake.calls());
        // Its port is served, so the record may be of that very server: kept for a later try.
        assert_eq!(read_server_state(&cfg).map(|s| s.pid), Some(99));
        drop(held);
        // Nobody serves it any more (another test may take the freed port, so the record names one
        // nothing can listen on): the record is stale and dropped.
        let gone = closed_port();
        record_state(&cfg, 99, gone);
        let r = stop_local_server_with(&ops, PoolKind::Anthropic, &cfg, gone).await.unwrap();
        assert!(!r.stopped && read_server_state(&cfg).is_none());
    }

    /// The identity of a live server can fail to verify for a while (an old macOS record read in
    /// another time zone, `ps` failing). The stop that met it must leave the record, or no later
    /// stop or restart can ever find the server again.
    #[tokio::test]
    async fn lifecycle_stop_works_once_the_server_can_be_verified_again() {
        let dir = tempfile::tempdir().unwrap();
        // The server was started on another port than the config's.
        let (config_port, port) = (closed_port(), reserved_port());
        let cfg = write_config(dir.path(), config_port, false);
        let (fake, ops) = fake_ops(Fake { default_config: cfg.clone(), ..Fake::default() });
        let listener = listen(port);
        record_state(&cfg, 41, port);
        let r = stop_local_server_with(&ops, PoolKind::Anthropic, &cfg, config_port).await.unwrap();
        assert!(!r.stopped);

        fake.add_server(41, Some(listener));
        let r = stop_local_server_with(&ops, PoolKind::Anthropic, &cfg, port).await.unwrap();
        assert!(r.pid_terminated);
        assert!(read_server_state(&cfg).is_none());
    }

    #[tokio::test]
    async fn lifecycle_stop_terminates_only_the_verified_pid() {
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake { default_config: cfg.clone(), ..Fake::default() });
        fake.add_server(31, Some(listen(port)));
        record_state(&cfg, 31, port);

        let r = stop_local_server_with(&ops, PoolKind::Anthropic, &cfg, port).await.unwrap();
        assert!(r.stopped && r.pid_terminated && r.service.is_none());
        assert_eq!(r.pid, Some(31));
        assert_eq!(fake.calls(), ["detect_legacy", "terminate_graceful 31"]);
        assert!(read_server_state(&cfg).is_none());
        // Its listener is closed (a probe of the freed port could meet another test's server).
        assert!(!fake.servers.lock().unwrap().contains_key(&31));
    }

    /// A plain daemon's stop gives it the same time to drain and save rotated tokens as a
    /// supervised restart does, never the bare 2-second cutoff.
    #[tokio::test]
    async fn lifecycle_stop_gives_a_daemon_the_token_save_grace() {
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake { default_config: cfg.clone(), ..Fake::default() });
        fake.add_server(32, Some(listen(port)));
        record_state(&cfg, 32, port);

        assert!(stop_local_server_with(&ops, PoolKind::Anthropic, &cfg, port).await.unwrap().pid_terminated);
        let grace = UPGRADE_DRAIN_TIMEOUT.saturating_add(crate::proxy::TOKEN_SAVE_SHUTDOWN_WAIT);
        assert_eq!(*fake.graceful_terminates.lock().unwrap(), vec![(32, grace)]);
    }

    /// A daemon restart and the installed service definition carry the same grace as a stop; a
    /// config with a short `lifecycleWaitMs` (test hook) bounds the stop too.
    #[tokio::test]
    async fn lifecycle_every_stop_uses_the_one_grace() {
        let dir = tempfile::tempdir().unwrap();
        let old_port = reserved_port();
        let new_port = reserved_port();
        let cfg = write_config(dir.path(), new_port, false);
        let (fake, ops) = fake_ops(Fake { default_config: dir.path().join("default.json"), ..Fake::default() });
        fake.add_server(33, Some(listen(old_port)));
        record_state(&cfg, 33, old_port);
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 34, new_port));
        let launch = ServerLaunch::new("/bin/tp");
        restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, old_port, &launch, PATIENT).await.unwrap();
        assert_eq!(*fake.graceful_terminates.lock().unwrap(), vec![(33, SERVER_STOP_GRACE)]);
        let service = service_config_for(PoolKind::Anthropic, "l".into(), launch.cli_bin.clone(), &cfg);
        assert_eq!(service.stop_grace, SERVER_STOP_GRACE);

        let mut hooked = load_config(&cfg).unwrap().unwrap();
        hooked.lifecycle_wait_ms = Some(NEVER_HAPPENS.as_millis() as u64);
        std::fs::write(&cfg, serde_json::to_string(&hooked).unwrap()).unwrap();
        assert!(stop_local_server_with(&ops, PoolKind::Anthropic, &cfg, new_port).await.unwrap().pid_terminated);
        assert_eq!(fake.graceful_terminates.lock().unwrap().last(), Some(&(34, NEVER_HAPPENS)));
    }

    #[tokio::test]
    async fn lifecycle_stop_goes_through_owning_service_or_owning_legacy() {
        // 1. Managed OS service owns pid 55: stops the OS service and does NOT boot out a
        //    non-owning idle legacy agent (symmetry with `legacy_owns_server`).
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake {
            default_config: cfg.clone(),
            legacy: vec![legacy(true, false, None)],
            ..Fake::default()
        });
        *fake.service.lock().unwrap() = Some(service_status(true, true, true, Some(55)));
        fake.add_server(55, Some(listen(port)));
        record_state(&cfg, 55, port);

        let r = stop_local_server_with(&ops, PoolKind::Anthropic, &cfg, port).await.unwrap();
        assert_eq!(r.service.as_deref(), Some("teamproxy.claude"));
        assert!(r.stopped && !r.pid_terminated);
        assert!(r.legacy_stopped.is_empty(), "non-owning idle legacy must not be booted out");
        assert_eq!(fake.calls(), ["detect_legacy", "service_stop teamproxy.claude"]);
        assert!(read_server_state(&cfg).is_none());

        // 2. Running legacy wrapper (pid 100 != server pid 200, TEAMPROXY_SUPERVISED) owns the
        //    pool: explicit `stop` boots out legacy for this session AND stops pid 200.
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake {
            default_config: cfg.clone(),
            legacy: vec![legacy(true, true, Some(100))],
            ..Fake::default()
        });
        fake.add_server(200, Some(listen(port)));
        record_state_with(&cfg, 200, port, Some(ServerSupervision::Supervisor));

        let r = stop_local_server_with(&ops, PoolKind::Anthropic, &cfg, port).await.unwrap();
        assert!(r.stopped && r.pid_terminated && r.service.is_none());
        assert_eq!(r.legacy_stopped.len(), 1);
        assert_eq!(fake.calls(), ["detect_legacy", "stop_legacy", "terminate_graceful 200"]);
        assert!(read_server_state(&cfg).is_none());
    }

    #[tokio::test]
    async fn lifecycle_stop_never_boots_out_non_owning_legacy() {
        // Running daemon child while a legacy agent is loaded (idle) or holds a different PID:
        // `legacy_owns_server` is false, so `stop` never boots out legacy.
        for leg in [legacy(true, false, None), legacy(true, true, Some(100))] {
            let dir = tempfile::tempdir().unwrap();
            let port = reserved_port();
            let cfg = write_config(dir.path(), port, false);
            let (fake, ops) = fake_ops(Fake {
                default_config: cfg.clone(),
                legacy: vec![leg],
                ..Fake::default()
            });
            fake.add_server(200, Some(listen(port)));
            record_state_with(&cfg, 200, port, Some(ServerSupervision::DaemonChild));

            let r = stop_local_server_with(&ops, PoolKind::Anthropic, &cfg, port).await.unwrap();
            assert!(r.stopped && r.pid_terminated && r.legacy_stopped.is_empty());
            assert_eq!(fake.calls(), ["detect_legacy", "terminate_graceful 200"]);
        }
    }

    /// Only `HOME` differs (2026-12-23): this home's default config has the real services' labels,
    /// but the definitions the service manager holds run the real home's config, or cannot be told.
    #[tokio::test]
    async fn lifecycle_under_another_home_never_touches_the_real_services() {
        let real_home = ServiceDefinition::DefaultsIn(PathBuf::from("/real/.config"));
        for theirs in [real_home, ServiceDefinition::Config("/real/c.json".into()), ServiceDefinition::Unknown] {
            for label in ["teamproxy.claude", "com.hyeongsu.teamclaude"] {
                let dir = tempfile::tempdir().unwrap();
                let port = reserved_port();
                let cfg = write_config(dir.path(), port, false);
                let (fake, ops) = fake_ops(Fake {
                    default_config: cfg.clone(),
                    definitions: vec![(label.to_string(), theirs.clone())],
                    legacy: vec![legacy(true, true, Some(8))],
                    ..Fake::default()
                });
                // Even where the OS reports no pid to compare, the service is not this config's.
                *fake.service.lock().unwrap() = Some(service_status(label == "teamproxy.claude", true, true, None));

                assert!(!stop_local_server_with(&ops, PoolKind::Anthropic, &cfg, port).await.unwrap().stopped);
                *fake.start_as.lock().unwrap() = Some((cfg.clone(), 77, port));
                let launch = ServerLaunch::new("/bin/teamproxy");
                let r = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, port, &launch, LifecycleTimeouts::default());
                assert_eq!(r.await.unwrap().plan, RestartPlan::Daemon, "{label} {theirs:?}");
                purge_pool_with(&ops, PoolKind::Anthropic, &cfg).await.unwrap();
                assert!(!cfg.exists());
                let touched = |c: &String| c.contains("service_") || c.ends_with("_legacy") && c != "detect_legacy";
                assert!(!fake.calls().iter().any(touched), "{label} {theirs:?}: {:?}", fake.calls());
            }
        }
    }

    /// The hand-written systemd units on the Linux machines name no config (only `ExecStart=`):
    /// they run their user's default config, so stop and restart go through that service — also
    /// for `teambuild`, whose config may still have its old file name.
    #[tokio::test]
    async fn lifecycle_treats_a_unit_without_a_config_as_the_default_configs_own_service() {
        for (pool, file) in [
            (PoolKind::Anthropic, "teamclaude.json"),
            (PoolKind::Cursor, "teambuild.json"),
            (PoolKind::Cursor, "teamcursor.json"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let port = reserved_port();
            let cfg = dir.path().join(file);
            std::fs::rename(write_config(dir.path(), port, false), &cfg).unwrap();
            let label = format!("teamproxy.{}", pool.pool_key());
            let (fake, ops) = fake_ops(Fake {
                default_config: cfg.clone(),
                definitions: vec![(label.clone(), ServiceDefinition::DefaultsIn(dir.path().to_path_buf()))],
                ..Fake::default()
            });
            let running = ServiceStatus { label: label.clone(), ..service_status(true, true, true, Some(55)) };
            *fake.service.lock().unwrap() = Some(running);
            fake.add_server(55, None);
            record_state(&cfg, 55, port);

            *fake.start_as.lock().unwrap() = Some((cfg.clone(), 56, port));
            let launch = ServerLaunch::new("/bin/teamproxy");
            let r = restart_local_server_with(&ops, pool, &cfg, port, &launch, PATIENT).await.unwrap();
            assert_eq!(r.plan, RestartPlan::Service(label.clone()), "{file}");

            fake.service.lock().unwrap().as_mut().unwrap().pid = Some(56);
            let r = stop_local_server_with(&ops, pool, &cfg, port).await.unwrap();
            assert_eq!(r.service.as_deref(), Some(label.as_str()), "{file}");
            assert!(!fake.calls().iter().any(|c| c.starts_with("spawn")), "{file}: {:?}", fake.calls());
        }
    }

    #[tokio::test]
    async fn purge_stops_the_running_server_before_deleting_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake { default_config: cfg.clone(), ..Fake::default() });
        fake.add_server(31, Some(listen(port)));
        record_state(&cfg, 31, port);
        std::fs::write(get_quota_cache_path(&cfg), "{}").unwrap();

        purge_pool_with(&ops, PoolKind::Anthropic, &cfg).await.unwrap();
        assert!(fake.servers.lock().unwrap().is_empty(), "the server was stopped");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "config, state and quota cache are gone");
        // Nothing left: a second purge is a no-op that asks the OS nothing.
        let calls = fake.calls().len();
        purge_pool_with(&ops, PoolKind::Anthropic, &cfg).await.unwrap();
        assert_eq!(fake.calls().len(), calls);
    }

    /// Only the link of a linked config is deleted; the report names the file that stays.
    #[tokio::test]
    async fn purge_says_that_the_file_behind_a_linked_config_stays() {
        if std::env::consts::FAMILY != "unix" {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let real = home.join("dotfiles").join("claude.json");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::rename(write_config(&home, closed_port(), false), &real).unwrap();
        let before = std::fs::read(&real).unwrap();
        let cfg = home.join("teamclaude.json");
        let link = |target: &str| {
            assert!(Command::new("ln").args(["-s", target]).arg(&cfg).status().unwrap().success());
        };
        let (fake, ops) = fake_ops(Fake { default_config: cfg.clone(), ..Fake::default() });

        link("dotfiles/claude.json");
        let report = purge_pool_with(&ops, PoolKind::Anthropic, &cfg).await.unwrap();
        assert_eq!(report.kept_target.as_deref(), Some(real.as_path()));
        let note = report.kept_note(&cfg).unwrap();
        assert!(note.contains(&real.display().to_string()) && note.contains("남아"), "{note}");
        assert!(cfg.symlink_metadata().is_err(), "the link is gone");
        assert_eq!(std::fs::read(&real).unwrap(), before, "the file behind it is untouched");

        // Nothing stays behind a plain config, nor behind a link that leads nowhere.
        write_config(&home, closed_port(), false);
        assert_eq!(purge_pool_with(&ops, PoolKind::Anthropic, &cfg).await.unwrap(), PurgeReport::default());
        link("dotfiles/none.json");
        // Such a link names no port; the recorded server does, so the pool's default port — where
        // this machine's real server may run — is not looked at.
        fake.add_server(31, None);
        record_state(&cfg, 31, closed_port());
        assert_eq!(purge_pool_with(&ops, PoolKind::Anthropic, &cfg).await.unwrap(), PurgeReport::default());
        assert!(cfg.symlink_metadata().is_err());
    }

    #[tokio::test]
    async fn purge_keeps_the_config_of_a_server_it_cannot_stop() {
        // An unverifiable holder of the port.
        let dir = tempfile::tempdir().unwrap();
        let holder = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = holder.local_addr().unwrap().port();
        let cfg = write_config(dir.path(), port, false);
        let (_, ops) = fake_ops(Fake { default_config: cfg.clone(), ..Fake::default() });
        let err = purge_pool_with(&ops, PoolKind::Anthropic, &cfg).await.unwrap_err();
        assert_eq!(err, LifecycleError::UnownedPortHeld { port });
        assert!(cfg.exists());

        // A server an external supervisor would start again is not even signalled.
        let (fake, ops) = fake_ops(Fake { default_config: cfg.clone(), ..Fake::default() });
        fake.add_server(200, None);
        record_state_with(&cfg, 200, port, Some(ServerSupervision::Supervisor));
        let err = purge_pool_with(&ops, PoolKind::Anthropic, &cfg).await.unwrap_err();
        assert!(err.to_string().contains("감독"), "{err}");
        assert!(cfg.exists() && fake.servers.lock().unwrap().contains_key(&200));
    }

    #[tokio::test]
    async fn lifecycle_stop_leaves_services_alone_for_a_foreign_config() {
        let dir = tempfile::tempdir().unwrap();
        let port = closed_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake {
            default_config: dir.path().join("default.json"),
            legacy: vec![legacy(true, true, Some(8))],
            ..Fake::default()
        });
        // A service with an unknown pid runs the default config, not this one.
        *fake.service.lock().unwrap() = Some(service_status(true, true, true, None));
        let r = stop_local_server_with(&ops, PoolKind::Anthropic, &cfg, port).await.unwrap();
        assert!(!r.stopped);
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }

    #[tokio::test]
    async fn lifecycle_restart_service_plan() {
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake { default_config: cfg.clone(), ..Fake::default() });
        *fake.service.lock().unwrap() = Some(service_status(true, true, false, None));
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 61, port));

        let r = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, port, &ServerLaunch::new("/bin/tp"), PATIENT)
            .await
            .unwrap();
        assert_eq!(r.plan, RestartPlan::Service("teamproxy.claude".into()));
        assert_eq!(r.port, port);
        assert_eq!(fake.calls(), ["detect_legacy", "service_restart teamproxy.claude"]);
    }

    /// What the service manager says about `cfg`'s service while daemon 31 serves `cfg`: no
    /// process (stopped, or between two retries), one of its own that keeps failing on the taken
    /// port, or (a Windows task) a running service without a pid.
    const BESIDE_A_DAEMON: [(bool, Option<u32>); 3] = [(false, None), (true, Some(500)), (true, None)];

    fn daemon_beside_service(cfg: &Path, port: u16, (running, pid): (bool, Option<u32>)) -> Fake {
        record_state_with(cfg, 31, port, Some(ServerSupervision::DaemonChild));
        Fake {
            default_config: cfg.to_path_buf(),
            service: Some(service_status(true, true, running, pid)).into(),
            servers: HashMap::from([(31, None)]).into(),
            ..Fake::default()
        }
    }

    /// A daemon the service did not start would keep the service from ever coming up: a restart
    /// ends that daemon first, then brings the service up.
    #[tokio::test]
    async fn lifecycle_restart_hands_a_daemon_beside_the_service_over_to_it() {
        for scene in BESIDE_A_DAEMON {
            let dir = tempfile::tempdir().unwrap();
            let (old_port, port) = (closed_port(), reserved_port());
            let cfg = write_config(dir.path(), port, false);
            let (fake, ops) = fake_ops(daemon_beside_service(&cfg, old_port, scene));
            *fake.start_as.lock().unwrap() = Some((cfg.clone(), 62, port));

            let r = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, old_port, &ServerLaunch::new("/bin/tp"), PATIENT)
                .await
                .unwrap();
            assert_eq!(r.plan, RestartPlan::Service("teamproxy.claude".into()), "scene {scene:?}");
            assert_eq!(
                fake.calls(),
                ["detect_legacy", "terminate_graceful 31", "service_restart teamproxy.claude"],
                "scene {scene:?}"
            );
            assert_eq!(r.stopped.and_then(|s| s.pid), Some(31), "scene {scene:?}");
            assert_eq!(read_server_state(&cfg).map(|s| s.pid), Some(62), "scene {scene:?}");
        }
    }

    /// Stopping only the daemon would hand its port to the service at the next retry: the pool
    /// would be up again right after "stopped".
    #[tokio::test]
    async fn lifecycle_stop_takes_down_both_the_service_and_a_daemon_beside_it() {
        for scene in BESIDE_A_DAEMON {
            let dir = tempfile::tempdir().unwrap();
            let port = closed_port();
            let cfg = write_config(dir.path(), port, false);
            let (fake, ops) = fake_ops(daemon_beside_service(&cfg, port, scene));

            let r = stop_local_server_with(&ops, PoolKind::Anthropic, &cfg, port).await.unwrap();
            assert!(r.stopped && r.pid_terminated, "scene {scene:?}: {r:?}");
            assert_eq!(
                fake.calls(),
                ["detect_legacy", "service_stop teamproxy.claude", "terminate_graceful 31"],
                "scene {scene:?}"
            );
        }
    }

    /// Without a user manager (WSL without systemd) the unit file is still there: the refusal to
    /// stop a service that has no process must not keep the daemon up.
    #[tokio::test]
    async fn lifecycle_stop_ends_the_daemon_though_an_idle_service_cannot_be_asked() {
        for ((running, pid), stops) in BESIDE_A_DAEMON.into_iter().zip([true, false, false]) {
            let dir = tempfile::tempdir().unwrap();
            let port = closed_port();
            let cfg = write_config(dir.path(), port, false);
            let (fake, ops) =
                fake_ops(Fake { service_stop_fails: true, ..daemon_beside_service(&cfg, port, (running, pid)) });
            let r = stop_local_server_with(&ops, PoolKind::Anthropic, &cfg, port).await;
            assert_eq!(r.is_ok_and(|r| r.pid_terminated && r.service.is_none()), stops, "running={running}");
            assert_eq!(fake.servers.lock().unwrap().is_empty(), stops, "running={running}");
        }
    }

    /// A supervisor outside teamproxy runs the server next to a registered service: only the
    /// server is replaced, by that supervisor. A service that starts its server through a shell
    /// wrapper is still that server's owner.
    #[tokio::test]
    async fn lifecycle_restart_beside_a_service_follows_who_really_started_the_server() {
        for wrapped_by_service in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (old_port, port) = (closed_port(), reserved_port());
            let cfg = write_config(dir.path(), port, false);
            let (fake, ops) = fake_ops(Fake {
                respawn_on_terminate: true,
                descendants: if wrapped_by_service { vec![(31, 500)] } else { Vec::new() }.into(),
                ..daemon_beside_service(&cfg, old_port, (true, Some(500)))
            });
            record_state_with(&cfg, 31, old_port, Some(ServerSupervision::Supervisor));
            *fake.start_as.lock().unwrap() = Some((cfg.clone(), 62, port));
            let r = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, old_port, &ServerLaunch::new("/bin/tp"), PATIENT)
                .await
                .unwrap();
            let (plan, call) = if wrapped_by_service {
                (RestartPlan::Service("teamproxy.claude".into()), "service_restart teamproxy.claude")
            } else {
                (RestartPlan::Supervisor, "terminate_graceful 31")
            };
            assert_eq!(r.plan, plan);
            assert_eq!(fake.calls(), ["detect_legacy", call]);
        }
    }

    /// The daemon went down for a service that then did not start: the pool is served again.
    #[tokio::test]
    async fn lifecycle_restart_brings_the_daemon_back_when_the_service_does_not_start() {
        let dir = tempfile::tempdir().unwrap();
        let (cfg_port, old_port) = (closed_port(), reserved_port());
        let cfg = write_config(dir.path(), cfg_port, false);
        let (fake, ops) =
            fake_ops(Fake { service_start_fails: true, ..daemon_beside_service(&cfg, old_port, (false, None)) });
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 32, old_port));
        let err = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, old_port, &ServerLaunch::new("/bin/tp"), PATIENT)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Unit not found") && err.to_string().contains("다시 띄웠습니다"), "{err}");
        assert_eq!(read_server_state(&cfg).map(|s| (s.pid, s.port)), Some((32, old_port)));
    }

    async fn install(ops: &SharedOps, cfg: &Path) -> Result<ServiceInstallReport, LifecycleError> {
        install_pool_service_with(ops, PoolKind::Anthropic, Path::new("/bin/tp"), cfg).await
    }

    const INSTALL_CALL: &str = "service_install teamproxy.claude";

    /// `server --daemon`, then `install --service`: the daemon ends before the service that needs
    /// its port is registered — also when the config is not the default one, and when an
    /// earlier registration is still retrying beside the daemon.
    #[tokio::test]
    async fn service_install_takes_over_from_a_running_daemon() {
        for beside in [None, Some((false, None)), Some((true, Some(500)))] {
            let dir = tempfile::tempdir().unwrap();
            let port = reserved_port();
            let cfg = write_config(dir.path(), port, false);
            let fake = Fake { service_config: beside.map(|_| cfg.clone()), ..daemon_beside_service(&cfg, port, beside.unwrap_or_default()) };
            let (fake, ops) = fake_ops(if beside.is_some() {
                fake
            } else {
                Fake { service: None.into(), default_config: dir.path().join("default.json"), ..fake }
            });
            *fake.start_as.lock().unwrap() = Some((cfg.clone(), 32, port));
            let r = install(&ops, &cfg).await.unwrap();
            assert_eq!(r.stopped_pid, Some(31), "{beside:?}");
            let calls: Vec<String> = fake.calls().into_iter().filter(|c| c != "detect_legacy").collect();
            assert_eq!(calls, ["terminate_graceful 31", INSTALL_CALL], "{beside:?}");
        }
    }

    #[tokio::test]
    async fn service_install_registers_nothing_while_the_daemon_stays_and_restores_it_on_failure() {
        // It does not end: no service that would fail on its port for ever.
        let dir = tempfile::tempdir().unwrap();
        let port = closed_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) =
            fake_ops(Fake { terminate_fails: true, ..daemon_beside_service(&cfg, port, (false, None)) });
        let err = install(&ops, &cfg).await.unwrap_err();
        assert!(err.to_string().contains("중지 실패"), "{err}");
        assert!(!fake.calls().contains(&INSTALL_CALL.to_string()), "{:?}", fake.calls());

        // The registration fails: the pool that was served before is served again.
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) =
            fake_ops(Fake { service_start_fails: true, ..daemon_beside_service(&cfg, port, (false, None)) });
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 32, port));
        let err = install(&ops, &cfg).await.unwrap_err();
        assert!(err.to_string().contains("Unit not found") && err.to_string().contains("다시 띄웠습니다"), "{err}");
        assert_eq!(read_server_state(&cfg).map(|s| s.pid), Some(32));
    }

    /// Registered is not serving: a service whose server dies at once leaves the pool as it was. The
    /// daemon has its port again before the registrations that were there come back, since one of
    /// them may have been trying for that port all along; the error says what became of them.
    #[tokio::test]
    async fn service_install_leaves_everything_as_it_was_when_the_services_server_never_comes_up() {
        let own_and_legacy = || vec!["teamproxy.claude".to_string(), "com.hyeongsu.teamclaude".to_string()];
        for (put_back, undo_fails, says) in [
            (Vec::new(), None, "새 등록은 지웠습니다"),
            (own_and_legacy(), None, "전에 있던 등록(teamproxy.claude, com.hyeongsu.teamclaude)을 되살렸습니다"),
            (Vec::new(), Some("x: 실패 (백업: x → /bak/x)"), "다 되돌리지는 못했습니다: x: 실패 (백업: x → /bak/x)"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let port = reserved_port();
            let path = write_config(dir.path(), port, false);
            let mut hooked = load_config(&path).unwrap().unwrap();
            hooked.lifecycle_wait_ms = Some(NEVER_HAPPENS.as_millis() as u64);
            std::fs::write(&path, serde_json::to_string(&hooked).unwrap()).unwrap();
            let beside = daemon_beside_service(&path, port, (false, None));
            let (fake, ops) = fake_ops(Fake { service_server_dies: true, put_back, undo_fails, ..beside });
            *fake.start_as.lock().unwrap() = Some((path.clone(), 32, port));
            let err = install(&ops, &path).await.unwrap_err().to_string();
            assert!(err.contains("서버가 뜨지 않아") && err.contains("다시 띄웠습니다"), "{err}");
            assert!(err.contains(says), "{err}");
            let calls: Vec<String> = fake.calls().into_iter().filter(|c| c != "detect_legacy").collect();
            assert_eq!(calls[..3], ["terminate_graceful 31", INSTALL_CALL, "service_stop teamproxy.claude"]);
            assert!(calls[3].starts_with("spawn "), "{calls:?}");
            assert_eq!(calls[4..], ["undo_install"], "{calls:?}");
            assert_eq!(read_server_state(&path).map(|s| s.pid), Some(32));
        }
    }

    /// The server is the service's own, or a legacy service's (which the install retires): the
    /// platform install replaces it, nothing is signalled from here.
    #[tokio::test]
    async fn service_install_leaves_a_server_it_replaces_itself_alone() {
        for legacy_owned in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let port = closed_port();
            let cfg = write_config(dir.path(), port, false);
            let service = if legacy_owned { (false, None) } else { (true, Some(31)) };
            let (fake, ops) = fake_ops(Fake {
                legacy: if legacy_owned { vec![legacy(true, true, Some(31))] } else { Vec::new() },
                ..daemon_beside_service(&cfg, port, service)
            });
            record_state_with(&cfg, 31, port, Some(ServerSupervision::Supervisor));
            let r = install(&ops, &cfg).await.unwrap();
            assert_eq!((r.stopped_pid, r.retired_legacy.len()), (None, usize::from(legacy_owned)));
            let calls: Vec<String> = fake.calls().into_iter().filter(|c| c != "detect_legacy").collect();
            assert_eq!(calls, [INSTALL_CALL], "legacy={legacy_owned}");
        }
    }

    /// A Windows task that was ended reads "not running" while its script loop keeps the server up
    /// (recorded as supervised, like an external supervisor's): it is the service's own, so
    /// install, restart, stop and purge all go through the service.
    #[tokio::test]
    async fn a_server_of_the_ended_task_is_the_services_own() {
        let scene = |cfg: &Path, port: u16| {
            let fake =
                Fake { in_service_tree: Some(true), ..daemon_beside_service(cfg, port, (false, None)) };
            record_state_with(cfg, 31, port, Some(ServerSupervision::Supervisor));
            fake_ops(fake)
        };
        let calls = |fake: &Fake| -> Vec<String> {
            fake.calls().into_iter().filter(|c| c != "detect_legacy").collect()
        };
        let dir = tempfile::tempdir().unwrap();
        let port = closed_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = scene(&cfg, port);
        assert_eq!(install(&ops, &cfg).await.unwrap().stopped_pid, None);
        assert_eq!(calls(&fake), [INSTALL_CALL]);

        let new_port = reserved_port();
        let cfg = write_config(dir.path(), new_port, false);
        let (fake, ops) = scene(&cfg, port);
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 32, new_port));
        let launch = ServerLaunch::new("/bin/tp");
        let r = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, port, &launch, PATIENT).await.unwrap();
        assert_eq!(r.plan, RestartPlan::Service("teamproxy.claude".into()));
        assert_eq!(calls(&fake), ["service_restart teamproxy.claude"]);

        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = scene(&cfg, port);
        let r = stop_local_server_with(&ops, PoolKind::Anthropic, &cfg, port).await.unwrap();
        assert!(r.stopped);
        assert_eq!(r.service.as_deref(), Some("teamproxy.claude"));
        assert_eq!(calls(&fake)[0], "service_stop teamproxy.claude");

        let (fake, ops) = scene(&cfg, port);
        purge_pool_with(&ops, PoolKind::Anthropic, &cfg).await.unwrap();
        assert_eq!(calls(&fake)[0], "service_stop teamproxy.claude");
        assert!(!cfg.exists());
    }

    /// A server started from a terminal beside a running Windows task (which reports no pid) is
    /// not the task's: install and restart end it before the service needs its port.
    #[tokio::test]
    async fn a_terminal_server_beside_a_running_task_is_ended_before_the_service_starts() {
        let dir = tempfile::tempdir().unwrap();
        for restart in [false, true] {
            let (old_port, port) = (closed_port(), reserved_port());
            let cfg = write_config(dir.path(), port, false);
            let fake =
                Fake { in_service_tree: Some(false), ..daemon_beside_service(&cfg, old_port, (true, None)) };
            record_state(&cfg, 31, old_port);
            let (fake, ops) = fake_ops(fake);
            *fake.start_as.lock().unwrap() = Some((cfg.clone(), 32, port));
            let launch = ServerLaunch::new("/bin/tp");
            let started = if restart {
                restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, old_port, &launch, PATIENT).await.unwrap();
                "service_restart teamproxy.claude"
            } else {
                assert_eq!(install(&ops, &cfg).await.unwrap().stopped_pid, Some(31));
                INSTALL_CALL
            };
            let calls: Vec<String> = fake.calls().into_iter().filter(|c| c != "detect_legacy").collect();
            assert_eq!(calls, ["terminate_graceful 31", started]);
        }
    }

    #[tokio::test]
    async fn service_install_is_refused_before_anything_changes() {
        let refused = |fake: Fake, cfg: PathBuf, why: &'static str| async move {
            let existed = cfg.exists();
            let (fake, ops) = fake_ops(fake);
            let err = install(&ops, &cfg).await.unwrap_err();
            assert!(err.to_string().contains(why), "{err}");
            assert!(fake.calls().iter().all(|c| c == "detect_legacy"), "{why}: {:?}", fake.calls());
            assert_eq!(cfg.exists(), existed, "{why}: no config left behind");
        };
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("teamclaude.json");
        // Another home's service has the label.
        let theirs = vec![("teamproxy.claude".to_string(), ServiceDefinition::DefaultsIn("/real/.config".into()))];
        let fake = Fake { definitions: theirs, default_config: missing.clone(), ..Fake::default() };
        refused(fake, missing, "다른 설정").await;

        // An external supervisor would bring the stopped server right back: beside no service, a
        // stopped one, one that keeps retrying, and tasks (idle or running) whose scripts did not
        // start it.
        let port = closed_port();
        let cfg = write_config(dir.path(), port, false);
        for (service, in_service_tree) in [
            (None, None),
            (Some((false, None)), None),
            (Some((true, Some(500))), None),
            (Some((false, None)), Some(false)),
            (Some((true, None)), Some(false)),
        ] {
            let fake = Fake { in_service_tree, ..daemon_beside_service(&cfg, port, service.unwrap_or_default()) };
            if service.is_none() {
                *fake.service.lock().unwrap() = None;
            }
            record_state_with(&cfg, 31, port, Some(ServerSupervision::Supervisor));
            refused(fake, cfg.clone(), "감독").await;
        }

        // Something that cannot be verified, so not stopped either, holds the port.
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let _held = listen(port);
        let cfg = write_config(dir.path(), port, false);
        refused(Fake { default_config: cfg.clone(), ..Fake::default() }, cfg, "확인할 수 없어").await;
    }

    #[tokio::test]
    async fn service_install_creates_the_missing_config_of_a_registered_pool() {
        let dir = tempfile::tempdir().unwrap();
        // Its default port may be in use on the machine running this: the service's own server.
        let cfg = dir.path().join("teamclaude.json");
        let (_, ops) = fake_ops(Fake {
            default_config: cfg.clone(),
            service: Some(service_status(true, true, true, Some(500))).into(),
            ..Fake::default()
        });
        install(&ops, &cfg).await.unwrap();
        assert_eq!(load_config(&cfg).unwrap().unwrap().proxy.allow_no_accounts, Some(true));
    }

    #[tokio::test]
    async fn lifecycle_restart_legacy_plan() {
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake {
            default_config: cfg.clone(),
            legacy: vec![legacy(true, false, None)],
            legacy_restart_result: vec![legacy(true, true, Some(71))],
            ..Fake::default()
        });
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 71, port));
        let r = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, port, &ServerLaunch::new("/bin/tp"), PATIENT)
            .await
            .unwrap();
        assert_eq!(r.plan, RestartPlan::Legacy);
        assert_eq!(r.legacy_restarted.len(), 1);
        assert_eq!(fake.calls(), ["detect_legacy", "restart_legacy"]);

        // Nothing came back: an error, never a silent success.
        let (_, ops) = ops_with_legacy_only(&cfg);
        let err = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, port, &ServerLaunch::new("/bin/tp"), PATIENT)
            .await
            .unwrap_err();
        assert!(matches!(err, LifecycleError::Os(_)), "{err:?}");
    }

    fn ops_with_legacy_only(cfg: &Path) -> (Arc<Fake>, SharedOps) {
        fake_ops(Fake {
            default_config: cfg.to_path_buf(),
            legacy: vec![legacy(true, false, None)],
            ..Fake::default()
        })
    }

    #[tokio::test]
    async fn lifecycle_restart_daemon_plan_stops_then_spawns() {
        let dir = tempfile::tempdir().unwrap();
        let old_port = reserved_port();
        let new_port = reserved_port();
        let cfg = write_config(dir.path(), new_port, false);
        let (fake, ops) = fake_ops(Fake { default_config: dir.path().join("default.json"), ..Fake::default() });
        fake.add_server(81, Some(listen(old_port)));
        record_state(&cfg, 81, old_port);
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 82, new_port));

        let r = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, old_port, &ServerLaunch::new("/bin/tp"), PATIENT)
            .await
            .unwrap();
        assert_eq!(r.plan, RestartPlan::Daemon);
        assert_eq!(r.port, new_port, "the new server binds the configured port");
        assert!(r.stopped.as_ref().is_some_and(|s| s.pid_terminated));
        let spawn = format!("spawn claude server --config {}", cfg.display());
        assert_eq!(fake.calls(), ["terminate_graceful 81", spawn.as_str()]);
        // The old listener is closed (the restart waited for its port to go down).
        assert!(!fake.servers.lock().unwrap().contains_key(&81));
        assert_eq!(read_server_state(&cfg).map(|s| s.pid), Some(82));
    }

    #[tokio::test]
    async fn lifecycle_restart_daemon_reports_early_exit() {
        let dir = tempfile::tempdir().unwrap();
        let port = closed_port();
        let cfg = write_config(dir.path(), port, false);
        let (_, ops) = fake_ops(Fake {
            default_config: dir.path().join("default.json"),
            spawn_exits: true,
            ..Fake::default()
        });
        let err = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, port, &ServerLaunch::new("/bin/tp"), PATIENT)
            .await
            .unwrap_err();
        assert!(matches!(err, LifecycleError::ExitedEarly { .. }), "{err:?}");
        assert!(err.to_string().contains("/tmp/fake-claude.log"));
    }

    #[tokio::test]
    async fn lifecycle_daemon_not_ready_kills_the_spawned_child_and_its_record() {
        let dir = tempfile::tempdir().unwrap();
        let port = closed_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake {
            default_config: dir.path().join("default.json"),
            spawn_hangs: true,
            ..Fake::default()
        });
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 83, port));
        let err = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, port, &ServerLaunch::new("/bin/tp"), NEVER_READY)
            .await
            .unwrap_err();
        assert!(matches!(err, LifecycleError::NotReady { port: p, .. } if p == port), "{err:?}");
        // The child that never came up is killed (no orphan daemon), and its record goes with it.
        assert_eq!(*fake.killed.lock().unwrap(), [83]);
        assert!(read_server_state(&cfg).is_none());

        // A record some other process wrote meanwhile is left alone.
        let (fake, ops) = fake_ops(Fake {
            default_config: dir.path().join("default.json"),
            spawn_hangs: true,
            record_overwritten_by: Some(99),
            ..Fake::default()
        });
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 84, port));
        let launch = ServerLaunch::new("/bin/tp");
        let err = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, port, &launch, NEVER_READY).await.unwrap_err();
        assert!(matches!(err, LifecycleError::NotReady { .. }), "{err:?}");
        assert_eq!(*fake.killed.lock().unwrap(), [84]);
        assert_eq!(read_server_state(&cfg).map(|s| s.pid), Some(99));
    }

    #[tokio::test]
    async fn lifecycle_relay_daemon_is_ready_only_once_its_record_names_the_child() {
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, true);
        let (fake, ops) = fake_ops(Fake {
            default_config: dir.path().join("default.json"),
            spawn_records_late: true,
            ..Fake::default()
        });
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 85, port));
        let report = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, port, &ServerLaunch::new("/bin/tp"), PATIENT)
            .await
            .unwrap();
        assert_eq!(report.plan, RestartPlan::Daemon);
        // The relay's port opened before its `.server.json`: the start is reported only once the
        // record names the child, so the caller (and a later `stop`) can always find its pid.
        assert_eq!(read_server_state(&cfg).map(|s| s.pid), Some(85));
        assert!(fake.killed.lock().unwrap().is_empty());
    }

    fn override_launch(port: u16) -> ServerLaunch {
        ServerLaunch { port_override: Some(port), ..ServerLaunch::new("/bin/tp") }
    }

    /// `--port 0`: the child binds a port the OS picks (played by `got`) and records it; the
    /// lifecycle is ready once that record names the child, and reports the port it got — on a
    /// start and on a restart. A named port is still waited on as before (the tests above).
    #[tokio::test]
    async fn lifecycle_port_zero_reports_the_port_the_child_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_port = closed_port();
        let cfg = write_config(dir.path(), cfg_port, false);
        let got = reserved_port();
        let (fake, ops) = fake_ops(Fake { default_config: cfg.clone(), ..Fake::default() });
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 91, got));

        let r = start_local_server_with(&ops, PoolKind::Anthropic, &cfg, 0, &override_launch(0), PATIENT)
            .await
            .unwrap();
        assert_eq!(r.plan, RestartPlan::Daemon);
        assert_eq!(r.port, got, "the port the child recorded, not 0 nor the config port");
        let spawn = format!("spawn claude server --config {} --port 0", cfg.display());
        assert!(fake.calls().contains(&spawn), "{:?}", fake.calls());

        // Restart with `--port 0`: the running child (on `got`) is stopped, a new one records its
        // own port.
        let again = reserved_port();
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 92, again));
        let r = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, got, &override_launch(0), PATIENT)
            .await
            .unwrap();
        assert_eq!(r.port, again);
        assert_eq!(read_server_state(&cfg).map(|s| (s.pid, s.port)), Some((92, again)));
    }

    #[tokio::test]
    async fn lifecycle_start_with_port_override_runs_a_daemon_beside_an_installed_service() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_port = reserved_port();
        let want = reserved_port();
        let cfg = write_config(dir.path(), cfg_port, false);
        // The installed, enabled (not running) OS service runs this config on `cfg_port`.
        let (fake, ops) = fake_ops(Fake { default_config: cfg.clone(), ..Fake::default() });
        *fake.service.lock().unwrap() = Some(service_status(true, true, false, None));
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 86, want));

        let t0 = std::time::Instant::now();
        let r = start_local_server_with(&ops, PoolKind::Anthropic, &cfg, want, &override_launch(want), PATIENT)
            .await
            .unwrap();
        assert!(t0.elapsed() < PATIENT.ready, "no wait for a port the service never binds");
        assert_eq!(r.plan, RestartPlan::Daemon);
        assert_eq!(r.port, want);
        let spawn = format!("spawn claude server --config {} --port {want}", cfg.display());
        // Start never invokes the stop path: it leaves the stopped service untouched and spawns.
        assert_eq!(fake.calls(), ["detect_legacy", spawn.as_str()], "never stops or restarts the service");
        assert_eq!(report_stopped(&r), None);
        assert_eq!(read_server_state(&cfg).map(|s| (s.pid, s.port)), Some((86, want)));

        // A loaded-but-stopped legacy LaunchAgent is likewise never booted out on Start + override.
        let dir = tempfile::tempdir().unwrap();
        let cfg = write_config(dir.path(), cfg_port, false);
        let want2 = reserved_port();
        let (fake, ops) = fake_ops(Fake {
            default_config: cfg.clone(),
            legacy: vec![legacy(true, false, None)],
            ..Fake::default()
        });
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 88, want2));
        let r = start_local_server_with(&ops, PoolKind::Anthropic, &cfg, want2, &override_launch(want2), PATIENT)
            .await
            .unwrap();
        assert_eq!(r.plan, RestartPlan::Daemon);
        assert_eq!(r.port, want2);
        assert!(!fake.calls().iter().any(|c| c == "stop_legacy"), "loaded legacy must not be stopped");

        // Without an override, starting goes through the owning service as before.
        let dir = tempfile::tempdir().unwrap();
        let cfg = write_config(dir.path(), cfg_port, false);
        let (fake, ops) = fake_ops(Fake { default_config: cfg.clone(), ..Fake::default() });
        *fake.service.lock().unwrap() = Some(service_status(true, true, false, None));
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 87, cfg_port));
        let r = start_local_server_with(&ops, PoolKind::Anthropic, &cfg, cfg_port, &ServerLaunch::new("/bin/tp"), PATIENT)
            .await
            .unwrap();
        assert_eq!(r.plan, RestartPlan::Service("teamproxy.claude".into()));
        assert_eq!(fake.calls(), ["detect_legacy", "service_restart teamproxy.claude"]);
    }

    fn report_stopped(r: &RestartReport) -> Option<&StopReport> {
        r.stopped.as_ref()
    }

    #[tokio::test]
    async fn lifecycle_start_with_port_override_never_stops_a_running_service_or_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_port = closed_port();
        let cfg = write_config(dir.path(), cfg_port, false);

        // Running OS service with NO `.server.json` (unverified): refused, never stopped.
        let (fake, ops) = fake_ops(Fake { default_config: cfg.clone(), ..Fake::default() });
        *fake.service.lock().unwrap() = Some(service_status(true, true, true, Some(91)));
        let err = start_local_server_with(&ops, PoolKind::Anthropic, &cfg, closed_port(), &override_launch(closed_port()), PATIENT)
            .await
            .unwrap_err();
        assert_eq!(err, LifecycleError::OverrideNeedsDaemon { owner: RestartPlan::Service("teamproxy.claude".into()) });
        assert_eq!(fake.calls(), ["detect_legacy"], "must not stop or spawn");

        // Running legacy service with NO `.server.json` (old build): refused, never stopped.
        let (fake, ops) = fake_ops(Fake {
            default_config: cfg.clone(),
            legacy: vec![legacy(true, true, Some(92))],
            ..Fake::default()
        });
        let err = start_local_server_with(&ops, PoolKind::Anthropic, &cfg, closed_port(), &override_launch(closed_port()), PATIENT)
            .await
            .unwrap_err();
        assert_eq!(err, LifecycleError::OverrideNeedsDaemon { owner: RestartPlan::Legacy });
        assert_eq!(fake.calls(), ["detect_legacy"], "must not stop_legacy or spawn");
    }

    #[test]
    fn lifecycle_timeouts_for_config_keep_the_default_unless_the_test_hook_is_set() {
        // A real config (no hook) keeps the product waits, and writing it adds no key.
        let cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        assert_eq!(LifecycleTimeouts::for_config(&cfg), LifecycleTimeouts::default());
        assert_eq!(
            LifecycleTimeouts::default(),
            LifecycleTimeouts { stop: Duration::from_secs(6), ready: Duration::from_secs(15) }
        );
        assert!(serde_json::to_value(&cfg).unwrap().get("lifecycleWaitMs").is_none());
        // `lifecycleWaitMs` bounds both waits.
        let mut hooked = cfg;
        hooked.lifecycle_wait_ms = Some(60_000);
        let waits = LifecycleTimeouts::for_config(&hooked);
        assert_eq!(waits, LifecycleTimeouts { stop: Duration::from_secs(60), ready: Duration::from_secs(60) });
        assert_eq!(serde_json::to_value(&hooked).unwrap()["lifecycleWaitMs"], 60_000);
    }

    #[tokio::test]
    async fn lifecycle_daemon_ready_requires_record_to_name_the_spawned_child_pid() {
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake {
            default_config: dir.path().join("default.json"),
            spawn_hangs: true,
            ..Fake::default()
        });
        // Another verified process (pid 99) already holds the port and `.server.json`;
        // our spawned child (pid 98) never writes its own record, so wait_ready must not
        // mistake pid 99's record for child 98's readiness.
        fake.add_server(99, Some(listen(port)));
        record_state(&cfg, 99, port);
        *fake.start_as.lock().unwrap() = Some((dir.path().join("ignored.json"), 98, port));
        let err = start_local_server_with(&ops, PoolKind::Anthropic, &cfg, port, &ServerLaunch::new("/bin/tp"), NEVER_READY)
            .await
            .unwrap_err();
        assert!(matches!(err, LifecycleError::NotReady { .. }), "{err:?}");
        assert_eq!(*fake.killed.lock().unwrap(), [98]);
        assert_eq!(read_server_state(&cfg).map(|s| s.pid), Some(99), "other daemon's record preserved");
    }

    #[tokio::test]
    async fn lifecycle_restart_with_port_override_refuses_a_service_owner_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_port = reserved_port();
        let cfg = write_config(dir.path(), cfg_port, false);
        let (fake, ops) = fake_ops(Fake { default_config: cfg.clone(), ..Fake::default() });
        *fake.service.lock().unwrap() = Some(service_status(true, true, true, Some(88)));
        fake.add_server(88, Some(listen(cfg_port)));
        record_state(&cfg, 88, cfg_port);

        let t0 = std::time::Instant::now();
        let err = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, cfg_port, &override_launch(closed_port()), PATIENT)
            .await
            .unwrap_err();
        assert!(t0.elapsed() < PATIENT.ready, "refused at once, not after the ready wait");
        assert_eq!(err, LifecycleError::OverrideNeedsDaemon { owner: RestartPlan::Service("teamproxy.claude".into()) });
        assert!(err.to_string().contains("teamproxy.claude") && err.to_string().contains("--port"), "{err}");
        // Nothing was stopped, restarted or spawned: the service keeps serving.
        assert_eq!(fake.calls(), ["detect_legacy"]);
        assert!(port_accepts_tcp(cfg_port).await);

        // A legacy owner is refused the same way.
        let (fake, ops) = ops_with_legacy_only(&cfg);
        fake.servers.lock().unwrap().clear();
        let err = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, cfg_port, &override_launch(closed_port()), PATIENT)
            .await
            .unwrap_err();
        assert_eq!(err, LifecycleError::OverrideNeedsDaemon { owner: RestartPlan::Legacy });
        assert!(!fake.calls().iter().any(|c| c.starts_with("restart_legacy") || c.starts_with("spawn")));
    }

    #[tokio::test]
    async fn lifecycle_local_server_owned_only_for_verified_pid_or_owning_service() {
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, false);
        let _held = listen(port);

        // An unverifiable holder of the port: not ours to restart.
        let (_, ops) = fake_ops(Fake { default_config: dir.path().join("default.json"), ..Fake::default() });
        let probe = probe_local_server_with(&ops, &cfg, port).await;
        assert!(probe.running());
        assert!(!local_server_owned_with(&ops, PoolKind::Anthropic, &cfg, &probe).await.unwrap());

        // The OS service that runs this config is up: ours.
        let (fake, ops) = fake_ops(Fake { default_config: cfg.clone(), ..Fake::default() });
        *fake.service.lock().unwrap() = Some(service_status(true, true, true, None));
        assert!(local_server_owned_with(&ops, PoolKind::Anthropic, &cfg, &probe).await.unwrap());

        // The verified `.server.json` process: ours.
        let (fake, ops) = fake_ops(Fake { default_config: dir.path().join("default.json"), ..Fake::default() });
        fake.add_server(89, None);
        record_state(&cfg, 89, port);
        let probe = probe_local_server_with(&ops, &cfg, port).await;
        assert!(local_server_owned_with(&ops, PoolKind::Anthropic, &cfg, &probe).await.unwrap());
    }

    /// Loopback HTTP stub answering every request with `status`; records request heads.
    async fn http_stub(status: u16) -> (u16, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                // Liveness probes connect and close without a request: only real requests count.
                if !buf.is_empty() {
                    seen2.lock().unwrap().push(String::from_utf8_lossy(&buf).to_string());
                }
                let resp = format!("HTTP/1.1 {status} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (port, seen, task)
    }

    #[tokio::test]
    async fn lifecycle_sync_http_first_and_never_sighup_on_success() {
        let dir = tempfile::tempdir().unwrap();
        let (port, seen, task) = http_stub(200).await;
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake { sighup_works: true, ..Fake::default() });
        fake.add_server(91, None);
        record_state(&cfg, 91, port);

        let out = notify_running_server_sync_with(&ops, PoolKind::Anthropic, &cfg, port).await;
        assert_eq!(out, SyncOutcome::LiveReloaded);
        assert!(fake.calls().is_empty(), "no SIGHUP after a successful HTTP sync");
        let req = seen.lock().unwrap()[0].to_ascii_lowercase();
        assert!(req.starts_with("post /teamclaude/accounts/sync "), "{req}");
        assert!(req.contains("x-api-key: key-123"), "{req}");
        task.abort();
    }

    #[tokio::test]
    async fn lifecycle_sync_falls_back_to_verified_sighup() {
        let dir = tempfile::tempdir().unwrap();
        let (port, seen, task) = http_stub(401).await;
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake { sighup_works: true, ..Fake::default() });

        // Something without a verified `.server.json` holds the port: it gets neither the
        // proxy key nor a signal.
        assert_eq!(
            notify_running_server_sync_with(&ops, PoolKind::Anthropic, &cfg, port).await,
            SyncOutcome::RestartRequired
        );
        assert!(fake.calls().is_empty());
        assert!(seen.lock().unwrap().is_empty(), "no HTTP request to an unverified holder");

        fake.add_server(92, None);
        record_state(&cfg, 92, port);
        assert_eq!(
            notify_running_server_sync_with(&ops, PoolKind::Anthropic, &cfg, port).await,
            SyncOutcome::LiveReloaded
        );
        assert_eq!(fake.calls(), ["sighup 92"]);

        // Windows: no SIGHUP — a restart is required.
        let (fake, ops) = fake_ops(Fake { sighup_works: false, ..Fake::default() });
        fake.add_server(92, None);
        assert_eq!(
            notify_running_server_sync_with(&ops, PoolKind::Anthropic, &cfg, port).await,
            SyncOutcome::RestartRequired
        );
        assert_eq!(fake.calls(), ["sighup 92"]);
        task.abort();
    }

    #[tokio::test]
    async fn lifecycle_sync_failed_reload_and_relay_and_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let (port, seen, task) = http_stub(500).await;
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake { sighup_works: true, ..Fake::default() });
        fake.add_server(93, None);
        record_state(&cfg, 93, port);
        // The reload itself failed: SIGHUP would run the same failing reload.
        assert_eq!(
            notify_running_server_sync_with(&ops, PoolKind::Anthropic, &cfg, port).await,
            SyncOutcome::RestartRequired
        );
        assert!(fake.calls().is_empty());

        // A relay never forwards the sync to the remote pool.
        let relay_dir = tempfile::tempdir().unwrap();
        let relay_cfg = write_config(relay_dir.path(), port, true);
        let before = seen.lock().unwrap().len();
        assert_eq!(
            notify_running_server_sync_with(&ops, PoolKind::Anthropic, &relay_cfg, port).await,
            SyncOutcome::RestartRequired
        );
        assert_eq!(seen.lock().unwrap().len(), before);
        task.abort();

        let down = closed_port();
        let idle_dir = tempfile::tempdir().unwrap();
        let idle_cfg = write_config(idle_dir.path(), down, false);
        assert_eq!(
            notify_running_server_sync_with(&ops, PoolKind::Anthropic, &idle_cfg, down).await,
            SyncOutcome::NotRunning
        );
    }

    #[tokio::test]
    async fn lifecycle_restart_supervised_wrapper_preserves_supervisor_with_zero_bootout() {
        // Scene 1: launchd wrapper (pid 100) != hc server (pid 200), `.server.json` records Supervisor.
        // Scene 2: older binary (`.server.json` has `supervision: None`), live env fallback reports Supervisor.
        // Scene 3: direct shell wrapper (`is_descendant_of(200, 100) == true`).
        // Scene 4: standalone hc supervisor (no legacy launchd entry at all), `.server.json` records Supervisor.
        for scene in 0..4 {
            let dir = tempfile::tempdir().unwrap();
            let old_port = reserved_port();
            let new_port = reserved_port();
            let cfg = write_config(dir.path(), new_port, false);
            let legacy_list = if scene == 3 { vec![] } else { vec![legacy(true, true, Some(100))] };
            let (fake, ops) = fake_ops(Fake {
                default_config: cfg.clone(),
                legacy: legacy_list,
                respawn_on_terminate: true,
                ..Fake::default()
            });
            fake.add_server(200, Some(listen(old_port)));
            match scene {
                0 | 3 => record_state_with(&cfg, 200, old_port, Some(ServerSupervision::Supervisor)),
                1 => {
                    record_state(&cfg, 200, old_port);
                    fake.supervisions.lock().unwrap().insert(200, ServerSupervision::Supervisor);
                }
                2 => {
                    record_state(&cfg, 200, old_port);
                    fake.descendants.lock().unwrap().push((200, 100));
                }
                _ => unreachable!(),
            }
            *fake.start_as.lock().unwrap() = Some((cfg.clone(), 201, new_port));

            let r = restart_local_server_with(&ops, PoolKind::Anthropic, &cfg, old_port, &ServerLaunch::new("/bin/tp"), PATIENT)
                .await
                .unwrap();
            assert_eq!(r.plan, RestartPlan::Supervisor, "scene {scene}");
            assert_eq!(r.port, new_port, "scene {scene}");
            assert_eq!(r.stopped.as_ref().and_then(|s| s.pid), Some(200), "scene {scene}");
            assert!(r.stopped.as_ref().is_some_and(|s| s.legacy_stopped.is_empty()), "scene {scene}");
            assert_eq!(read_server_state(&cfg).map(|s| s.pid), Some(201), "scene {scene}");
            let calls = fake.calls();
            assert!(!calls.iter().any(|c| c == "stop_legacy"), "bootout must be 0 in scene {scene}: {calls:?}");
            assert!(!calls.iter().any(|c| c == "restart_legacy"), "kickstart must be 0 in scene {scene}: {calls:?}");
            assert!(!calls.iter().any(|c| c.starts_with("spawn ")), "daemon spawn must be 0 in scene {scene}: {calls:?}");
            assert!(
                calls.iter().any(|c| c == "terminate_graceful 200"),
                "server must be signalled gracefully in scene {scene}: {calls:?}"
            );
            assert!(
                !calls.iter().any(|c| c == "terminate 200"),
                "must not use 2s terminate_verified in scene {scene}: {calls:?}"
            );
        }
    }

    #[tokio::test]
    async fn lifecycle_restart_with_port_override_refuses_supervised_owner_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_port = reserved_port();
        let cfg = write_config(dir.path(), cfg_port, false);
        let (fake, ops) = fake_ops(Fake {
            default_config: cfg.clone(),
            legacy: vec![legacy(true, true, Some(100))],
            ..Fake::default()
        });
        fake.add_server(200, Some(listen(cfg_port)));
        record_state_with(&cfg, 200, cfg_port, Some(ServerSupervision::Supervisor));

        let err = restart_local_server_with(
            &ops,
            PoolKind::Anthropic,
            &cfg,
            cfg_port,
            &override_launch(closed_port()),
            PATIENT,
        )
        .await
        .unwrap_err();
        assert_eq!(err, LifecycleError::OverrideNeedsDaemon { owner: RestartPlan::Supervisor });
        assert!(err.to_string().contains("외부 감독자") && err.to_string().contains("--port"), "{err}");
        assert_eq!(fake.calls(), ["detect_legacy"], "must not terminate, bootout, or spawn");
    }

    #[tokio::test]
    async fn lifecycle_respawn_daemon_ignores_legacy_plist_with_zero_bootstrap() {
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, false);
        // Legacy plist exists on disk (unloaded, as after a manual stop) while a daemon child
        // drains for a binary upgrade: `respawn_daemon_local_server_with` must spawn a daemon
        // directly and never bootstrap the legacy plist.
        let (fake, ops) = fake_ops(Fake {
            default_config: cfg.clone(),
            legacy: vec![legacy(false, false, None)],
            legacy_restart_result: vec![legacy(true, true, Some(71))],
            ..Fake::default()
        });
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 92, port));

        let r = respawn_daemon_local_server_with(
            &ops,
            PoolKind::Anthropic,
            &cfg,
            &ServerLaunch::new("/new/teamproxy"),
            PATIENT,
        )
        .await
        .unwrap();
        assert_eq!(r.plan, RestartPlan::Daemon);
        assert_eq!(r.port, port);
        assert!(r.legacy_restarted.is_empty());
        assert_eq!(read_server_state(&cfg).map(|s| s.pid), Some(92));
        let spawn = format!("spawn claude server --config {}", cfg.display());
        assert_eq!(fake.calls(), [spawn.as_str()], "zero detect_legacy/stop_legacy/restart_legacy calls");
    }

    #[tokio::test]
    async fn service_restart_succeeds_without_cli_bin_while_daemon_requires_it() {
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, false);

        // 1. OS service plan: succeeds with an empty cli_bin (no spawn needed).
        let svc_label = ServiceConfig::default_label(PoolKind::Anthropic.pool_key());
        let (fake, ops) = fake_ops(Fake {
            default_config: cfg.clone(),
            service: Some(ServiceStatus {
                label: svc_label.clone(),
                installed: true,
                enabled: true,
                running: false,
                pid: None,
                detail: None,
                legacy: Vec::new(),
            })
            .into(),
            service_config: Some(cfg.clone()),
            ..Fake::default()
        });
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 55, port));
        let r = restart_local_server_with(
            &ops,
            PoolKind::Anthropic,
            &cfg,
            port,
            &ServerLaunch::new(""),
            PATIENT,
        )
        .await
        .unwrap();
        assert_eq!(r.plan, RestartPlan::Service(svc_label));

        // 2. Daemon plan: empty cli_bin is rejected cleanly before calling `spawn_server`.
        let dir2 = tempfile::tempdir().unwrap();
        let port2 = reserved_port();
        let cfg2 = write_config(dir2.path(), port2, false);
        let (fake2, ops2) = fake_ops(Fake { default_config: cfg2.clone(), ..Fake::default() });
        let err = restart_local_server_with(
            &ops2,
            PoolKind::Anthropic,
            &cfg2,
            port2,
            &ServerLaunch::new(""),
            PATIENT,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, LifecycleError::Os(ref m) if m.contains("CLI 바이너리")),
            "expected missing CLI binary error, got: {err:?}"
        );
        assert!(
            !fake2.calls().iter().any(|c| c.starts_with("spawn ")),
            "must not spawn when cli_bin is empty: {:?}",
            fake2.calls()
        );
    }

    #[tokio::test]
    async fn service_restart_waits_for_replacement_pid_instead_of_old_lingering_process() {
        let dir = tempfile::tempdir().unwrap();
        let port = reserved_port();
        let cfg = write_config(dir.path(), port, false);
        let (fake, ops) = fake_ops(Fake { default_config: cfg.clone(), ..Fake::default() });
        *fake.service.lock().unwrap() = Some(service_status(true, true, true, Some(60)));
        fake.add_server(60, Some(listen(port)));
        record_state(&cfg, 60, port);
        // Leave `fake.start_as = None` so `service_restart` returns while the old PID 60 is
        // still lingering on the port and in `.server.json`.

        let ops_in = ops.clone();
        let cfg_in = cfg.clone();
        let mut task = tokio::spawn(async move {
            restart_local_server_with(
                &ops_in,
                PoolKind::Anthropic,
                &cfg_in,
                port,
                &ServerLaunch::new("/bin/tp"),
                PATIENT,
            )
            .await
        });

        never_finishes("service restart must not declare ready on lingering old pid", &mut task).await;

        // Now the OS service brings up the replacement process (PID 61) on the same port.
        let listener = fake.servers.lock().unwrap().remove(&60).flatten();
        fake.add_server(61, listener);
        record_state(&cfg, 61, port);

        let r = within("service restart completes once replacement pid is up", task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.plan, RestartPlan::Service("teamproxy.claude".into()));
        assert_eq!(r.port, port);
        assert_eq!(read_server_state(&cfg).map(|s| s.pid), Some(61));
    }

    #[tokio::test(start_paused = true)]
    async fn lifecycle_restart_supervisor_uses_graceful_drain_and_survives_supervisor_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let old_port = reserved_port();
        let new_port = reserved_port();
        let cfg = write_config(dir.path(), new_port, false);
        let terminated = Arc::new(tokio::sync::Notify::new());
        let (fake, ops) = fake_ops(Fake {
            default_config: cfg.clone(),
            legacy: vec![legacy(true, true, Some(100))],
            respawn_on_terminate: false,
            notify_on_terminate: Some(terminated.clone()),
            ..Fake::default()
        });
        fake.add_server(200, Some(listen(old_port)));
        record_state_with(&cfg, 200, old_port, Some(ServerSupervision::Supervisor));
        *fake.start_as.lock().unwrap() = Some((cfg.clone(), 201, new_port));

        let ops_in = ops.clone();
        let cfg_in = cfg.clone();
        let restart_task = tokio::spawn(async move {
            restart_local_server_with(
                &ops_in,
                PoolKind::Anthropic,
                &cfg_in,
                old_port,
                &ServerLaunch::new("/bin/tp"),
                LifecycleTimeouts::default(),
            )
            .await
        });

        // Wait for Phase 1 termination signal and old `.server.json` cleanup without advancing virtual time.
        within("phase 1 terminate signal", terminated.notified()).await;
        let wait_start = std::time::Instant::now();
        while read_server_state(&cfg).is_some() {
            assert!(
                wait_start.elapsed() < HANG_GUARD,
                "timed out waiting for phase 1 to clear old .server.json"
            );
            tokio::task::yield_now().await;
        }

        // Phase 1 must use graceful drain termination (UPGRADE_DRAIN_TIMEOUT + TOKEN_SAVE_SHUTDOWN_WAIT), never the 2s cutoff.
        let expected_drain =
            UPGRADE_DRAIN_TIMEOUT.saturating_add(crate::proxy::TOKEN_SAVE_SHUTDOWN_WAIT);
        assert_eq!(
            *fake.graceful_terminates.lock().unwrap(),
            vec![(200, expected_drain)],
            "supervisor restart must invoke terminate_verified_graceful with UPGRADE_DRAIN_TIMEOUT + TOKEN_SAVE_SHUTDOWN_WAIT"
        );
        assert!(
            !fake.calls().iter().any(|c| c == "terminate 200"),
            "supervisor restart must not fall back to 2s terminate_verified: {:?}",
            fake.calls()
        );

        // Advance past the old single 15s ready window while staying inside 15s + SUPERVISOR_RESTART_INTERVAL.
        let past_old_single_window = LifecycleTimeouts::default().ready + Duration::from_secs(1);
        tokio::time::advance(past_old_single_window).await;
        tokio::time::advance(PORT_CONNECT_TIMEOUT + POLL_INTERVAL).await;
        tokio::task::yield_now().await;
        assert!(
            !restart_task.is_finished(),
            "phase 2 must still be waiting past old 15s window during supervisor backoff"
        );

        // Supervisor finishes backoff and spawns replacement PID 201.
        fake.start_server();

        let report = within("supervisor replacement completes", restart_task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.plan, RestartPlan::Supervisor);
        assert_eq!(report.port, new_port);
        assert_eq!(report.stopped.as_ref().and_then(|s| s.pid), Some(200));
        assert!(report.stopped.as_ref().is_some_and(|s| s.pid_terminated));
        assert_eq!(read_server_state(&cfg).map(|s| s.pid), Some(201));
    }

    #[tokio::test(start_paused = true)]
    async fn lifecycle_restart_supervisor_times_out_at_composite_ready_budget_and_respects_short_test_timeouts() {
        // 1. Production default: never-respawning supervisor fails with NotReady at ready + SUPERVISOR_RESTART_INTERVAL.
        let dir = tempfile::tempdir().unwrap();
        let old_port = reserved_port();
        let new_port = closed_port();
        let cfg = write_config(dir.path(), new_port, false);
        let terminated = Arc::new(tokio::sync::Notify::new());
        let (fake, ops) = fake_ops(Fake {
            default_config: cfg.clone(),
            legacy: vec![legacy(true, true, Some(100))],
            respawn_on_terminate: false,
            notify_on_terminate: Some(terminated.clone()),
            ..Fake::default()
        });
        fake.add_server(300, Some(listen(old_port)));
        record_state_with(&cfg, 300, old_port, Some(ServerSupervision::Supervisor));

        let ops_in = ops.clone();
        let cfg_in = cfg.clone();
        let restart_task = tokio::spawn(async move {
            restart_local_server_with(
                &ops_in,
                PoolKind::Anthropic,
                &cfg_in,
                old_port,
                &ServerLaunch::new("/bin/tp"),
                LifecycleTimeouts::default(),
            )
            .await
        });

        within("phase 1 terminate signal", terminated.notified()).await;
        let wait_start = std::time::Instant::now();
        while read_server_state(&cfg).is_some() {
            assert!(wait_start.elapsed() < HANG_GUARD);
            tokio::task::yield_now().await;
        }

        let expected_budget = LifecycleTimeouts::default().ready + teamproxy_platform::SUPERVISOR_RESTART_INTERVAL;
        tokio::time::advance(expected_budget + PORT_CONNECT_TIMEOUT + POLL_INTERVAL).await;
        let err = within("composite budget NotReady", restart_task)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(
            err,
            LifecycleError::NotReady { port: new_port, waited: expected_budget, log: None }
        );

        // 2. Short test-hook timeout (`lifecycleWaitMs = 300`): both drain grace and ready wait stay short.
        let mut short_cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        short_cfg.lifecycle_wait_ms = Some(NEVER_HAPPENS.as_millis() as u64);
        let short_timeouts = LifecycleTimeouts::for_config(&short_cfg);
        assert_eq!(short_timeouts.supervisor_drain_grace(), NEVER_HAPPENS);
        assert_eq!(short_timeouts.supervisor_ready_timeout(), NEVER_HAPPENS);

        let dir2 = tempfile::tempdir().unwrap();
        let old_port2 = reserved_port();
        let new_port2 = closed_port();
        let cfg2 = write_config(dir2.path(), new_port2, false);
        let (fake2, ops2) = fake_ops(Fake {
            default_config: cfg2.clone(),
            legacy: vec![legacy(true, true, Some(100))],
            respawn_on_terminate: false,
            ..Fake::default()
        });
        fake2.add_server(301, Some(listen(old_port2)));
        record_state_with(&cfg2, 301, old_port2, Some(ServerSupervision::Supervisor));

        let err2 = within(
            "short test timeout NotReady",
            restart_local_server_with(
                &ops2,
                PoolKind::Anthropic,
                &cfg2,
                old_port2,
                &ServerLaunch::new("/bin/tp"),
                short_timeouts,
            ),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err2,
            LifecycleError::NotReady { port: new_port2, waited: NEVER_HAPPENS, log: None }
        );
        assert_eq!(*fake2.graceful_terminates.lock().unwrap(), vec![(301, NEVER_HAPPENS)]);
    }

    #[test]
    fn supervisor_drain_grace_includes_token_save_wait_and_respects_short_hook() {
        let expected = UPGRADE_DRAIN_TIMEOUT.saturating_add(crate::proxy::TOKEN_SAVE_SHUTDOWN_WAIT);
        assert_eq!(LifecycleTimeouts::default().supervisor_drain_grace(), expected);

        let mut short_cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        short_cfg.lifecycle_wait_ms = Some(NEVER_HAPPENS.as_millis() as u64);
        let short_timeouts = LifecycleTimeouts::for_config(&short_cfg);
        assert_eq!(short_timeouts.supervisor_drain_grace(), NEVER_HAPPENS);
    }

    #[test]
    fn service_config_for_populates_canonical_args_env_and_log_path() {
        let cfg_path = Path::new("/tmp/teamgateway.json");
        let exe = PathBuf::from("/usr/local/bin/teamproxy");
        let svc = service_config_in(
            PoolKind::Gateway,
            "teamgateway".to_string(),
            exe.clone(),
            cfg_path,
            None,
        );
        assert_eq!(svc.pool, "gateway");
        assert_eq!(svc.label, "teamgateway");
        assert_eq!(svc.program, exe);
        assert_eq!(
            svc.args,
            teamproxy_core::lifecycle::service_program_args(PoolKind::Gateway, cfg_path)
        );
        assert_eq!(
            svc.env,
            vec![
                ("TEAMCLAUDE_CONFIG".to_string(), "/tmp/teamgateway.json".to_string()),
                ("TEAMCLAUDE_PROVIDER".to_string(), "gateway".to_string()),
            ]
        );
        assert_eq!(svc.log_path, server_log_path(PoolKind::Gateway));

        // `XDG_CONFIG_HOME` of the installing shell goes along, so the service server reads the
        // same auto-update setting and marker as the CLI.
        let moved = std::env::temp_dir().join("xdg");
        let svc = service_config_in(PoolKind::Gateway, "teamgateway".into(), exe, cfg_path, Some(&moved));
        assert_eq!(svc.env.len(), 3);
        assert_eq!(svc.env[2], ("XDG_CONFIG_HOME".to_string(), moved.to_string_lossy().to_string()));
        let relative = service_config_in(PoolKind::Gateway, "l".into(), "/p".into(), cfg_path, Some(Path::new("xdg")));
        assert!(Path::new(&relative.env[2].1).is_absolute(), "{:?}", relative.env[2]);
    }
}
