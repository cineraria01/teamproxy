//! Graceful drain-and-restart after a binary update (v2.0.21): a running server notices the
//! swapped binary, waits until it is idle, drains and hands over to the new binary.
//!
//! Detection (checked every [`UPGRADE_POLL_INTERVAL`] once [`UPGRADE_MIN_UPTIME`] has passed) has
//! one ground, whoever swapped the file (our updater, Suya Apps, a package manager, a hand copy):
//! the binary this process was started from has a different [`FileFingerprint`] than at start and
//! itself reports a newer `--version`. It is asked only once two checks in a row saw the same
//! fingerprint, so a copy or bundle swap still under way is left alone. The applied marker
//! (`self-update-applied.json`) is only a hint: naming a version newer than this build, it says
//! our updater's swap is over, and that one wait is skipped.
//!
//! The answer is remembered per fingerprint. A file that says the same version (a rebuild), an
//! older one or nothing usable is ignored and not asked again — unless a newer marker appears
//! that was not there when it was asked — so nothing can restart in a loop. A file that gave no
//! answer (it could not be started, failed, or ran out of time on a busy machine) is asked again
//! for as long as it is there, waiting twice as long each time up to [`UPGRADE_PROBE_RETRY_MAX`].
//!
//! Once detected, `pendingUpgrade` is shown (and withdrawn when the file this process runs is
//! back, or one that says it is no newer) and the server waits for [`UPGRADE_IDLE_STABLE`] of
//! continuous idleness, then the caller drains and hands over per [`plan_handover`]. Who would
//! bring the server back is read from explicit evidence only ([`supervision_from_env`]: never
//! `HC_TERMINAL_ID`); without it the server holds and shows `pendingUpgrade`. This watcher is
//! the only hand-over path: the headless auto-update task restarts no server itself.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use teamproxy_core::auto_update::{applied_marker_path, read_applied_marker_at};
use teamproxy_core::config::{PoolKind, ServerSupervision};
use teamproxy_core::updater::is_newer_version;
use teamproxy_platform::{file_fingerprint, FileFingerprint, SelfUpdateTarget, ServiceConfig};
use tokio::time::Instant;

/// How often the binary on disk is checked.
pub const UPGRADE_POLL_INTERVAL: Duration = Duration::from_secs(15);
/// The longest wait before a changed file that gave no answer to `--version` is asked again (the
/// first is two checks, and each next one twice the last).
pub const UPGRADE_PROBE_RETRY_MAX: Duration = Duration::from_secs(15 * 60);
/// No upgrade is acted on before the server has run this long (a fresh restart settles first).
pub const UPGRADE_MIN_UPTIME: Duration = Duration::from_secs(15);
/// The server must stay idle (`active == 0`) this long before it drains.
pub const UPGRADE_IDLE_STABLE: Duration = Duration::from_millis(1500);
/// Drain budget handed to `ProxyHandle::shutdown` for an upgrade hand-over.
pub const UPGRADE_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// Set by the lifecycle on every background daemon child it spawns.
pub const DAEMON_CHILD_ENV: &str = "TEAMPROXY_DAEMON_CHILD";
/// Set by any external supervisor that restarts the server after a clean exit.
pub const SUPERVISED_ENV: &str = "TEAMPROXY_SUPERVISED";
/// `<new binary> --version` must answer within this.
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Where this server's process came from, for the hand-over after a drain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Supervision {
    /// Restarted by its supervisor after `exit(0)`; names the evidence (the env key).
    Supervisor(&'static str),
    /// Running inside an installed OS scheduled service whose runner script predates
    /// `TEAMPROXY_SUPERVISED` (an older one-shot Windows `{label}-server.cmd`).
    ScheduledService(String),
    /// A background daemon the lifecycle spawned (`TEAMPROXY_DAEMON_CHILD=1`).
    DaemonChild,
    /// Nobody would bring it back (a foreground terminal run).
    Unsupervised,
}

impl Supervision {
    /// Classify into the persisted `.server.json` / `/teamproxy/status` supervision value.
    pub fn to_server_supervision(&self) -> ServerSupervision {
        match self {
            Supervision::Supervisor(_) | Supervision::ScheduledService(_) => {
                ServerSupervision::Supervisor
            }
            Supervision::DaemonChild => ServerSupervision::DaemonChild,
            Supervision::Unsupervised => ServerSupervision::Unsupervised,
        }
    }
}

/// All OS service labels that belong to `pool` (legacy + current default).
pub fn pool_service_labels(pool: PoolKind) -> Vec<String> {
    let mut labels = teamproxy_platform::legacy_service_labels(pool.pool_key());
    labels.push(ServiceConfig::default_label(pool.pool_key()));
    labels
}

/// Measured supervision of the current server process from its own environment, falling back to
/// OS scheduled-service ancestry when no explicit env marker is present (e.g. an already-installed
/// Windows Scheduled Task still running an older one-shot `{label}-server.cmd`).
pub fn current_process_supervision(pool: PoolKind) -> Supervision {
    use std::io::IsTerminal as _;
    let labels = pool_service_labels(pool);
    let env_sup = supervision_from_env(
        |k| std::env::var(k).ok(),
        std::io::stdin().is_terminal(),
        &labels,
    );
    if env_sup != Supervision::Unsupervised {
        return env_sup;
    }
    classify_supervision(
        |_| None,
        true,
        &labels,
        teamproxy_platform::detect_current_scheduled_service(pool.pool_key()),
    )
}

/// Environment keys inspected when reading another running process's supervision fallback
/// (for older binaries whose `.server.json` lacks `supervision`).
pub const PROCESS_SUPERVISION_ENV_KEYS: &[&str] = &[SUPERVISED_ENV, DAEMON_CHILD_ENV, "XPC_SERVICE_NAME"];

/// Classify supervision from another process's environment pairs (`process_env_values`) using
/// the same [`supervision_from_env`] rule. Returns `None` when none of the recognized markers
/// are present (so an unmeasured environment stays `None` rather than claiming `Unsupervised`).
pub fn supervision_from_process_env(pool: PoolKind, env: &[(String, String)]) -> Option<ServerSupervision> {
    if env.is_empty() {
        return None;
    }
    let labels = pool_service_labels(pool);
    // `stdin_is_terminal = true`: `INVOCATION_ID` alone is not trusted without knowing whether
    // stdin is a terminal; explicit `TEAMPROXY_SUPERVISED`, `TEAMPROXY_DAEMON_CHILD`, and
    // matching `XPC_SERVICE_NAME` are unambiguous.
    match supervision_from_env(
        |k| env.iter().rev().find(|(ek, _)| ek == k).map(|(_, v)| v.clone()),
        true,
        &labels,
    ) {
        Supervision::Supervisor(_) | Supervision::ScheduledService(_) => {
            Some(ServerSupervision::Supervisor)
        }
        Supervision::DaemonChild => Some(ServerSupervision::DaemonChild),
        Supervision::Unsupervised => None,
    }
}

/// [`Supervision`] from the environment. The only evidence: `TEAMPROXY_SUPERVISED` (set by any
/// wrapper that restarts the server, e.g. an hc-terminal script — which must pass it through an
/// `env -i`), the daemon marker, `XPC_SERVICE_NAME` equal to one of `service_labels` (this pool's
/// OS service labels; Terminal/iTerm shells carry other values) and `INVOCATION_ID` without a
/// terminal (shells of a terminal app that itself runs as a systemd user service inherit it).
/// `HC_TERMINAL_ID` is not evidence: every hc terminal has it, and nothing restarts a server
/// run by hand in one. The daemon marker wins over everything inherited except the explicit
/// `TEAMPROXY_SUPERVISED`, since a daemon started from any of those environments carries them.
pub fn supervision_from_env(
    get: impl Fn(&str) -> Option<String>,
    stdin_is_terminal: bool,
    service_labels: &[String],
) -> Supervision {
    let set = |k: &str| get(k).is_some_and(|v| !v.trim().is_empty() && v.trim() != "0");
    if set(SUPERVISED_ENV) {
        return Supervision::Supervisor(SUPERVISED_ENV);
    }
    if get(DAEMON_CHILD_ENV).as_deref() == Some("1") {
        return Supervision::DaemonChild;
    }
    if get("XPC_SERVICE_NAME").is_some_and(|v| service_labels.contains(&v)) {
        return Supervision::Supervisor("XPC_SERVICE_NAME");
    }
    if !stdin_is_terminal && set("INVOCATION_ID") {
        return Supervision::Supervisor("INVOCATION_ID");
    }
    Supervision::Unsupervised
}

/// [`Supervision`] combining environment markers with OS scheduled-service ancestry fallback:
/// explicit environment markers (`TEAMPROXY_SUPERVISED`, `TEAMPROXY_DAEMON_CHILD=1`, matching
/// `XPC_SERVICE_NAME`, terminal-less `INVOCATION_ID`) always win; only when none is set does an
/// active OS scheduled service (`scheduled_service`) classify the process as
/// [`Supervision::ScheduledService`].
pub fn classify_supervision(
    get: impl Fn(&str) -> Option<String>,
    stdin_is_terminal: bool,
    service_labels: &[String],
    scheduled_service: Option<String>,
) -> Supervision {
    match supervision_from_env(get, stdin_is_terminal, service_labels) {
        Supervision::Unsupervised => scheduled_service
            .map(Supervision::ScheduledService)
            .unwrap_or(Supervision::Unsupervised),
        explicit => explicit,
    }
}

/// What the server does once drained for an upgrade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandOver {
    /// Exit 0; the supervisor starts the new binary.
    ExitForSupervisor,
    /// Spawn a detached helper that rewrites the service wrapper to the supervised loop form and
    /// restarts the OS scheduled service (`schtasks /End` → `schtasks /Run`), then exit 0.
    RestartService(String),
    /// Start a new background daemon from the new binary (same pool, config and overrides), then exit.
    RespawnDaemon,
}

/// The hand-over this process may take, or why it must keep running (detection and
/// `pendingUpgrade` still happen then). `TEAMPROXY_DISABLE_AUTO_UPDATE` and dev/unsupported
/// installs never restart themselves; the GUI/CLI `autoUpdate` switch is not consulted because
/// it governs checking and downloading — a binary already swapped should be the one running.
pub fn plan_handover(
    supervision: &Supervision,
    auto_update_disabled_by_env: bool,
    target: &SelfUpdateTarget,
) -> Result<HandOver, String> {
    if auto_update_disabled_by_env {
        return Err(format!("{} 설정으로 자동 재기동을 하지 않습니다", teamproxy_core::auto_update::DISABLE_AUTO_UPDATE_ENV));
    }
    if matches!(target, SelfUpdateTarget::Unsupported(_)) {
        return Err("개발 빌드·지원하지 않는 설치라 자동 재기동을 하지 않습니다".into());
    }
    match supervision {
        Supervision::Supervisor(_) => Ok(HandOver::ExitForSupervisor),
        Supervision::ScheduledService(label) => Ok(HandOver::RestartService(label.clone())),
        Supervision::DaemonChild => Ok(HandOver::RespawnDaemon),
        Supervision::Unsupervised => {
            Err("감독자 없이 실행 중이라 자동 재기동을 하지 않습니다(직접 다시 실행하세요)".into())
        }
    }
}

/// The server a watcher drains: its in-flight count and where `pendingUpgrade` is shown.
pub trait UpgradeHost: Send + Sync {
    fn active(&self) -> usize;
    fn set_pending_upgrade(&self, _version: Option<String>) {}
    /// Atomically arm draining only while `active() == 0`; if a request raced in, roll back
    /// draining and return `false` so the watcher resumes idle waiting.
    fn try_begin_upgrade_drain(&self) -> bool {
        self.active() == 0
    }
    /// Disarm draining if the caller decides not to shut down (e.g. pre-shutdown binary probe
    /// failed) so the server continues handling requests normally.
    fn cancel_upgrade_drain(&self) {}
}

impl UpgradeHost for crate::ProxyHandle {
    /// A handed-over task counts as well: it ends with this process, and is quiet for minutes.
    fn active(&self) -> usize {
        self.active_requests() + self.tasks_at_work()
    }
    fn set_pending_upgrade(&self, version: Option<String>) {
        crate::ProxyHandle::set_pending_upgrade(self, version);
    }
    fn try_begin_upgrade_drain(&self) -> bool {
        crate::ProxyHandle::try_begin_upgrade_drain(self)
    }
    fn cancel_upgrade_drain(&self) {
        crate::ProxyHandle::cancel_upgrade_drain(self);
    }
}

/// A remote relay: its open client connections (the relay has no status of its own to mark).
impl UpgradeHost for AtomicUsize {
    fn active(&self) -> usize {
        self.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone)]
pub struct UpgradeWatcherConfig {
    pub poll_interval: Duration,
    pub min_uptime: Duration,
    pub idle_stable: Duration,
    pub current_version: String,
    /// The canonical binary this process was started from.
    pub launch_exe: PathBuf,
    pub marker_path: PathBuf,
    /// Why this process must not restart itself (see [`plan_handover`]); detection still runs.
    pub hold: Option<String>,
}

impl UpgradeWatcherConfig {
    pub fn new(launch_exe: PathBuf, current_version: &str) -> Self {
        Self {
            poll_interval: UPGRADE_POLL_INTERVAL,
            min_uptime: UPGRADE_MIN_UPTIME,
            idle_stable: UPGRADE_IDLE_STABLE,
            current_version: current_version.to_string(),
            launch_exe,
            marker_path: applied_marker_path(),
            hold: None,
        }
    }
}

/// `<binary> --version` → the version it reports (`None` = not a usable teamproxy binary).
pub type VersionProbe = Arc<dyn Fn(&Path) -> Option<String> + Send + Sync>;

/// What `<binary> --version` came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeAnswer {
    /// The version it reported.
    Version(String),
    /// It ran to its end and said nothing a teamproxy binary says.
    Unusable,
    /// It did not answer: it could not be started, failed, or ran out of time (a busy machine).
    NoAnswer,
}

impl ProbeAnswer {
    pub fn version(&self) -> Option<&str> {
        match self {
            Self::Version(v) => Some(v),
            Self::Unusable | Self::NoAnswer => None,
        }
    }
}

impl From<Option<String>> for ProbeAnswer {
    fn from(version: Option<String>) -> Self {
        version.map_or(Self::Unusable, Self::Version)
    }
}

/// What a changed file said when it was asked for its version.
struct Answer {
    said: ProbeAnswer,
    /// The newer version the applied marker named at that moment.
    marker: Option<String>,
    /// When a file that gave no answer is asked again, and the wait that led there.
    retry: Option<(Instant, Duration)>,
}

/// What one check found at the launch path.
enum OnDisk {
    /// A changed file that reports this newer version: the only ground for a hand-over.
    Newer(String),
    /// The file this process was started from, or one that reports no newer version.
    NotNewer,
    /// Missing, still changing, unusable, or too early to tell.
    Unknown,
}

pub struct BinaryUpgradeWatcher {
    cfg: UpgradeWatcherConfig,
    initial: Option<FileFingerprint>,
    started: Instant,
    probe: Arc<dyn Fn(&Path) -> ProbeAnswer + Send + Sync>,
    /// Fingerprint at the previous check.
    last_seen: Option<FileFingerprint>,
    answers: HashMap<FileFingerprint, Answer>,
    announced_version: Option<String>,
}

impl BinaryUpgradeWatcher {
    /// Captures the launch binary's fingerprint now (call at server start).
    pub fn new(cfg: UpgradeWatcherConfig) -> Self {
        Self {
            initial: file_fingerprint(&cfg.launch_exe),
            cfg,
            started: Instant::now(),
            probe: Arc::new(ask_binary_version),
            last_seen: None,
            answers: HashMap::new(),
            announced_version: None,
        }
    }

    pub fn current_version(&self) -> &str {
        &self.cfg.current_version
    }

    pub fn with_version_probe<A: Into<ProbeAnswer> + 'static>(
        mut self,
        probe: Arc<dyn Fn(&Path) -> A + Send + Sync>,
    ) -> Self {
        self.probe = Arc::new(move |exe| probe(exe).into());
        self
    }

    /// The file that was last reported as an upgrade failed its pre-shutdown probe with `said`:
    /// the server stays up with `pendingUpgrade` intact. A file that answered is not asked again
    /// (a later replacement still is); one that did not answer is, like any other.
    pub fn reject_current_verified(&mut self, said: ProbeAnswer) {
        let said = match said {
            ProbeAnswer::NoAnswer => ProbeAnswer::NoAnswer,
            ProbeAnswer::Version(_) | ProbeAnswer::Unusable => ProbeAnswer::Unusable,
        };
        if let Some(fp) = self.last_seen {
            let marker = self.answers.get(&fp).and_then(|a| a.marker.clone());
            self.remember(fp, said, marker);
        }
    }

    fn remember(&mut self, fp: FileFingerprint, said: ProbeAnswer, marker: Option<String>) {
        let retry = (said == ProbeAnswer::NoAnswer).then(|| {
            let last = self.answers.get(&fp).and_then(|a| a.retry).map_or(self.cfg.poll_interval, |(_, wait)| wait);
            let wait = (last * 2).min(UPGRADE_PROBE_RETRY_MAX);
            (Instant::now() + wait, wait)
        });
        self.answers.insert(fp, Answer { said, marker, retry });
    }

    /// One detection pass: the newer version a verified swapped binary reports, if any.
    pub async fn check(&mut self) -> Option<String> {
        match self.inspect().await {
            OnDisk::Newer(version) => Some(version),
            OnDisk::NotNewer | OnDisk::Unknown => None,
        }
    }

    fn is_newer(&self, version: &str) -> bool {
        is_newer_version(&self.cfg.current_version, version)
    }

    async fn inspect(&mut self) -> OnDisk {
        if self.started.elapsed() < self.cfg.min_uptime {
            return OnDisk::Unknown;
        }
        let seen = file_fingerprint(&self.cfg.launch_exe);
        let settled = std::mem::replace(&mut self.last_seen, seen) == seen;
        let Some(fp) = seen else {
            return OnDisk::Unknown;
        };
        if seen == self.initial {
            return OnDisk::NotNewer;
        }
        let marker = read_applied_marker_at(&self.cfg.marker_path).map(|m| m.to).filter(|to| self.is_newer(to));
        let ask = match self.answers.get(&fp) {
            None => settled || marker.is_some(),
            Some(answer) => {
                !answer.said.version().is_some_and(|v| self.is_newer(v))
                    && (marker.is_some() && marker != answer.marker
                        || answer.retry.is_some_and(|(at, _)| Instant::now() >= at))
            }
        };
        if ask {
            let (probe, exe) = (self.probe.clone(), self.cfg.launch_exe.clone());
            let said = tokio::task::spawn_blocking(move || probe(&exe)).await.unwrap_or(ProbeAnswer::NoAnswer);
            if !said.version().is_some_and(|v| self.is_newer(v)) {
                let what = match said {
                    ProbeAnswer::NoAnswer => "이 --version에 답하지 않아 나중에 다시 묻습니다",
                    _ => "이 새 판으로 확인되지 않아 이 파일로는 재기동하지 않습니다",
                };
                tracing::warn!("[upgrade] 새 실행 파일({}){what}", self.cfg.launch_exe.display());
            }
            self.remember(fp, said, marker);
        }
        match self.answers.get(&fp).and_then(|a| a.said.version()) {
            Some(v) if self.is_newer(v) => OnDisk::Newer(v.to_string()),
            Some(_) => OnDisk::NotNewer,
            None => OnDisk::Unknown,
        }
    }

    /// Resolves with the new version once an upgrade is detected and `host` has stayed idle for
    /// `idle_stable`, **without** arming draining yet. Callers that run a pre-shutdown binary
    /// probe should call this first, verify the binary while the server keeps accepting requests,
    /// and only then call `host.try_begin_upgrade_drain()` (looping back here if a request raced
    /// in). While `hold` is set, never resolves but keeps checking so subsequent binary swaps
    /// refresh `pendingUpgrade` (logging once per version change).
    pub async fn wait_until_idle_ready(&mut self, host: &dyn UpgradeHost) -> String {
        let sample = (self.cfg.idle_stable / 4).clamp(Duration::from_millis(10), Duration::from_millis(250));
        let mut detected: Option<String> = None;
        let mut last_check: Option<Instant> = None;
        let mut idle_since: Option<Instant> = None;
        loop {
            let should_check = detected.is_none()
                || last_check.is_none_or(|t| t.elapsed() >= self.cfg.poll_interval);
            if should_check {
                last_check = Some(Instant::now());
                let on_disk = self.inspect().await;
                if matches!(on_disk, OnDisk::NotNewer) && self.announced_version.take().is_some() {
                    host.set_pending_upgrade(None);
                    tracing::info!("[upgrade] 실행 파일이 새 판이 아닌 것으로 돌아와 대기 중인 전환을 거둡니다");
                }
                detected = None;
                if let OnDisk::Newer(version) = on_disk {
                    if self.announced_version.as_deref() != Some(version.as_str()) {
                        host.set_pending_upgrade(Some(version.clone()));
                        if let Some(reason) = self.cfg.hold.as_deref() {
                            tracing::warn!("[upgrade] 새 판 {version}이 설치되었습니다 — {reason}");
                        } else {
                            tracing::info!(
                                "[upgrade] 새 판 {version} 감지 — 진행 중인 요청이 끝나면 전환합니다"
                            );
                        }
                        self.announced_version = Some(version.clone());
                    }
                    detected = Some(version);
                }
            }

            if self.cfg.hold.is_some() {
                tokio::time::sleep(self.cfg.poll_interval).await;
                continue;
            }

            if let Some(ref version) = detected {
                if host.active() == 0 {
                    if idle_since.get_or_insert_with(Instant::now).elapsed() >= self.cfg.idle_stable {
                        return version.clone();
                    }
                } else {
                    idle_since = None;
                }
                tokio::time::sleep(sample).await;
            } else {
                idle_since = None;
                tokio::time::sleep(self.cfg.poll_interval).await;
            }
        }
    }

    /// Resolves with the new version once an upgrade is detected, `host` has stayed idle for
    /// `idle_stable`, and `host.try_begin_upgrade_drain()` atomically arms draining with zero
    /// in-flight requests. While `hold` is set, never resolves but keeps polling `check()`.
    pub async fn wait_until_idle_upgrade(&mut self, host: &dyn UpgradeHost) -> String {
        loop {
            let version = self.wait_until_idle_ready(host).await;
            if host.try_begin_upgrade_drain() {
                return version;
            }
        }
    }
}

/// The watcher and hand-over for this process (`launch_exe` = its canonical binary).
pub fn watcher_for_this_process(
    pool: PoolKind,
    launch_exe: PathBuf,
) -> (BinaryUpgradeWatcher, Option<HandOver>) {
    let supervision = current_process_supervision(pool);
    let plan = plan_handover(
        &supervision,
        teamproxy_core::auto_update::auto_update_disabled_by_env(),
        &teamproxy_platform::inspect_self_update_target(),
    );
    let mut cfg = UpgradeWatcherConfig::new(launch_exe, crate::TEAMPROXY_VERSION);
    cfg.hold = plan.clone().err();
    (BinaryUpgradeWatcher::new(cfg), plan.ok())
}

/// `teamproxy 2.0.21` → `2.0.21`.
fn parse_version_output(out: &str) -> Option<String> {
    let v = out.trim().strip_prefix("teamproxy ")?.trim();
    (!v.is_empty() && !v.contains(char::is_whitespace)).then(|| v.to_string())
}

/// Run `<exe> --version` (bounded by [`VERSION_PROBE_TIMEOUT`]) and parse its answer.
pub fn probe_binary_version(exe: &Path) -> Option<String> {
    match ask_binary_version(exe) {
        ProbeAnswer::Version(v) => Some(v),
        ProbeAnswer::Unusable | ProbeAnswer::NoAnswer => None,
    }
}

/// [`probe_binary_version`], telling a file that did not answer from one whose answer is no use.
pub fn ask_binary_version(exe: &Path) -> ProbeAnswer {
    let mut cmd = std::process::Command::new(exe);
    teamproxy_platform::configure_hidden_command(&mut cmd);
    let spawned = cmd
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn();
    let Ok(mut child) = spawned else {
        return ProbeAnswer::NoAnswer;
    };
    let deadline = std::time::Instant::now() + VERSION_PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return ProbeAnswer::NoAnswer;
            }
        }
    }
    let mut out = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        // Not text: an answer, but nothing a teamproxy binary says.
        let _ = stdout.read_to_string(&mut out);
    }
    parse_version_output(&out).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use teamproxy_core::auto_update::{write_applied_marker_at, SelfUpdateAppliedMarker};
    use teamproxy_testkit::{never_finishes, wait_until, within};

    const CURRENT: &str = "2.0.21";

    struct FakeHost {
        active: AtomicUsize,
        pending: Mutex<Option<String>>,
        pending_updates: AtomicUsize,
        draining: std::sync::atomic::AtomicBool,
        drain_attempts: AtomicUsize,
        fail_drain_attempts: AtomicUsize,
    }

    impl FakeHost {
        fn new(active: usize) -> Arc<Self> {
            Arc::new(Self {
                active: AtomicUsize::new(active),
                pending: Mutex::new(None),
                pending_updates: AtomicUsize::new(0),
                draining: std::sync::atomic::AtomicBool::new(false),
                drain_attempts: AtomicUsize::new(0),
                fail_drain_attempts: AtomicUsize::new(0),
            })
        }
    }

    impl UpgradeHost for FakeHost {
        fn active(&self) -> usize {
            self.active.load(Ordering::Acquire)
        }
        fn set_pending_upgrade(&self, version: Option<String>) {
            *self.pending.lock().unwrap() = version;
            self.pending_updates.fetch_add(1, Ordering::SeqCst);
        }
        fn try_begin_upgrade_drain(&self) -> bool {
            self.drain_attempts.fetch_add(1, Ordering::SeqCst);
            self.draining.store(true, Ordering::SeqCst);
            let fail_left = self.fail_drain_attempts.load(Ordering::SeqCst);
            if fail_left > 0
                && self
                    .fail_drain_attempts
                    .compare_exchange(fail_left, fail_left - 1, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                self.draining.store(false, Ordering::SeqCst);
                return false;
            }
            if self.active.load(Ordering::SeqCst) == 0 {
                true
            } else {
                self.draining.store(false, Ordering::SeqCst);
                false
            }
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
        exe: PathBuf,
        marker: PathBuf,
        probes: Arc<AtomicUsize>,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let exe = dir.path().join("teamproxy");
            std::fs::write(&exe, b"old build").unwrap();
            let marker = dir.path().join("self-update-applied.json");
            Self { dir, exe, marker, probes: Arc::new(AtomicUsize::new(0)) }
        }

        fn cfg(&self, min_uptime: Duration) -> UpgradeWatcherConfig {
            UpgradeWatcherConfig {
                poll_interval: Duration::from_millis(10),
                min_uptime,
                idle_stable: Duration::from_millis(60),
                current_version: CURRENT.into(),
                launch_exe: self.exe.clone(),
                marker_path: self.marker.clone(),
                hold: None,
            }
        }

        /// A watcher whose fake `--version` probe reports `reports` (and counts its calls).
        fn watcher(&self, cfg: UpgradeWatcherConfig, reports: Option<&str>) -> BinaryUpgradeWatcher {
            let (count, reports) = (self.probes.clone(), reports.map(str::to_string));
            BinaryUpgradeWatcher::new(cfg).with_version_probe(Arc::new(move |_| {
                count.fetch_add(1, Ordering::SeqCst);
                reports.clone()
            }))
        }

        /// A watcher whose fake `--version` probe answers what the file itself contains.
        fn answering_watcher(&self, cfg: UpgradeWatcherConfig) -> BinaryUpgradeWatcher {
            let count = self.probes.clone();
            BinaryUpgradeWatcher::new(cfg).with_version_probe(Arc::new(move |exe| {
                count.fetch_add(1, Ordering::SeqCst);
                let said = std::fs::read_to_string(exe).ok()?;
                said.starts_with(|c: char| c.is_ascii_digit()).then(|| said.trim().to_string())
            }))
        }

        fn mark(&self, to: &str) {
            let m = SelfUpdateAppliedMarker { from: CURRENT.into(), to: to.into(), applied_at_ms: 1, replaced: vec![] };
            write_applied_marker_at(&self.marker, &m).unwrap();
        }

        /// Rename-swap like the updater: a new file (new inode, new length) at the same path.
        fn swap_binary(&self, content: &[u8]) {
            let staged = self.dir.path().join("staged");
            std::fs::write(&staged, content).unwrap();
            std::fs::rename(&staged, &self.exe).unwrap();
        }
    }

    /// Paused clock (no socket here): the waits below are virtual time the watcher's own idle
    /// sampling runs through tick by tick, so a 20 ms idle blip stays shorter than the 60 ms
    /// stable window however busy the machine is.
    #[tokio::test(start_paused = true)]
    async fn busy_then_idle_drains_exactly_once_and_shows_pending_upgrade() {
        let fx = Fixture::new();
        let mut w = fx.watcher(fx.cfg(Duration::ZERO), Some("2.0.22"));
        fx.mark("2.0.22");
        fx.swap_binary(b"new build 2.0.22");
        let host = FakeHost::new(2);
        let drains = Arc::new(AtomicUsize::new(0));
        let (h, d) = (host.clone(), drains.clone());
        let task = tokio::spawn(async move {
            let v = w.wait_until_idle_upgrade(h.as_ref()).await;
            d.fetch_add(1, Ordering::SeqCst);
            v
        });
        wait_until("the pending upgrade", || host.pending.lock().unwrap().is_some()).await;
        assert_eq!(host.pending.lock().unwrap().as_deref(), Some("2.0.22"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(drains.load(Ordering::SeqCst), 0, "no drain while requests are in flight");
        // A brief idle blip shorter than the stable window does not drain either.
        host.active.store(0, Ordering::Release);
        tokio::time::sleep(Duration::from_millis(20)).await;
        host.active.store(1, Ordering::Release);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(drains.load(Ordering::SeqCst), 0);
        host.active.store(0, Ordering::Release);
        let v = within("the drain once idle", task).await.unwrap();
        assert_eq!(v, "2.0.22");
        assert_eq!(drains.load(Ordering::SeqCst), 1);
        assert_eq!(fx.probes.load(Ordering::SeqCst), 1, "the new binary is probed once, then cached");
    }

    #[tokio::test]
    async fn nothing_before_the_minimum_uptime() {
        let fx = Fixture::new();
        let mut w = fx.watcher(fx.cfg(Duration::from_secs(3600)), Some("2.0.22"));
        fx.mark("2.0.22");
        fx.swap_binary(b"new build");
        assert_eq!(w.check().await, None);
        assert_eq!(fx.probes.load(Ordering::SeqCst), 0);
    }

    /// 2026-12-23: Suya Apps swapped the app bundle to 2.0.45 while the marker still named 2.0.44,
    /// the version already running, and no server ever noticed. The marker is not a condition.
    #[tokio::test(start_paused = true)]
    async fn a_swap_nobody_marked_is_detected_and_handed_over() {
        for stale_marker in [None, Some("2.0.20"), Some(CURRENT), Some("garbage")] {
            let fx = Fixture::new();
            if let Some(to) = stale_marker {
                fx.mark(to);
            }
            let mut w = fx.answering_watcher(fx.cfg(Duration::ZERO));
            fx.swap_binary(b"2.0.22");
            let host = FakeHost::new(0);
            let v = within("the unmarked upgrade", w.wait_until_idle_upgrade(host.as_ref())).await;
            assert_eq!(v, "2.0.22", "{stale_marker:?}");
            assert_eq!(host.pending.lock().unwrap().as_deref(), Some("2.0.22"));
            assert_eq!(fx.probes.load(Ordering::SeqCst), 1, "{stale_marker:?}: asked once, then cached");
        }
    }

    #[tokio::test]
    async fn an_unmarked_swap_waits_for_two_equal_checks_and_a_marked_one_does_not() {
        let fx = Fixture::new();
        let mut w = fx.answering_watcher(fx.cfg(Duration::ZERO));
        assert_eq!(w.check().await, None, "untouched");
        fx.swap_binary(b"2.0.22");
        assert_eq!(w.check().await, None, "seen once: it may still be changing");
        assert_eq!(fx.probes.load(Ordering::SeqCst), 0);
        for _ in 0..3 {
            assert_eq!(w.check().await.as_deref(), Some("2.0.22"));
        }
        assert_eq!(fx.probes.load(Ordering::SeqCst), 1);

        let fx = Fixture::new();
        let mut w = fx.answering_watcher(fx.cfg(Duration::ZERO));
        fx.mark("2.0.22");
        fx.swap_binary(b"2.0.22");
        assert_eq!(w.check().await.as_deref(), Some("2.0.22"), "the marker says the swap is over");
        assert_eq!(fx.probes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_file_still_being_replaced_is_not_asked() {
        let fx = Fixture::new();
        let mut w = fx.answering_watcher(fx.cfg(Duration::ZERO));
        // An in-place copy grows between checks, with a moment where the path is gone.
        for content in [b"2".as_slice(), b"2.", b"2.0", b"2.0.2"] {
            std::fs::write(&fx.exe, content).unwrap();
            assert_eq!(w.check().await, None);
        }
        let aside = fx.dir.path().join("aside");
        std::fs::rename(&fx.exe, &aside).unwrap();
        for _ in 0..2 {
            assert_eq!(w.check().await, None, "no file to ask");
        }
        std::fs::rename(&aside, &fx.exe).unwrap();
        assert_eq!(w.check().await, None, "back, but seen only once since");
        std::fs::write(&fx.exe, b"2.0.22").unwrap();
        assert_eq!(w.check().await, None);
        assert_eq!(fx.probes.load(Ordering::SeqCst), 0, "never asked while it kept changing");
        assert_eq!(w.check().await.as_deref(), Some("2.0.22"));
        assert_eq!(fx.probes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_unmarked_rebuild_older_or_unusable_file_is_asked_once_and_ignored() {
        for content in [CURRENT, "2.0.20", "garbage"] {
            let fx = Fixture::new();
            let mut w = fx.answering_watcher(fx.cfg(Duration::ZERO));
            fx.swap_binary(content.as_bytes());
            for _ in 0..5 {
                assert_eq!(w.check().await, None, "{content}");
            }
            assert_eq!(fx.probes.load(Ordering::SeqCst), 1, "{content}: never asked again");
            // The next file at the path is a new question.
            fx.swap_binary(b"2.0.22 ");
            assert_eq!(w.check().await, None, "{content}");
            assert_eq!(w.check().await.as_deref(), Some("2.0.22"), "{content}");
            assert_eq!(fx.probes.load(Ordering::SeqCst), 2, "{content}");
        }
    }

    /// A busy machine, or a file that becomes runnable a moment later: a file that gave no answer
    /// is asked again, ever less often but never given up on, and only its answer hands over.
    #[tokio::test(start_paused = true)]
    async fn a_file_that_gave_no_answer_is_asked_again_at_growing_intervals() {
        let fx = Fixture::new();
        let answers = Arc::new(Mutex::new(None::<String>));
        let (count, says) = (fx.probes.clone(), answers.clone());
        let mut cfg = fx.cfg(Duration::ZERO);
        cfg.poll_interval = UPGRADE_POLL_INTERVAL;
        let mut w = BinaryUpgradeWatcher::new(cfg).with_version_probe(Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            match says.lock().unwrap().clone() {
                Some(v) => ProbeAnswer::Version(v),
                None => ProbeAnswer::NoAnswer,
            }
        }));
        fx.swap_binary(b"new build on a busy machine");
        let start = Instant::now();
        let mut asked_at = Vec::new();
        while start.elapsed() < Duration::from_secs(3 * 3600) {
            let before = fx.probes.load(Ordering::SeqCst);
            assert_eq!(w.check().await, None, "no answer is no ground");
            if fx.probes.load(Ordering::SeqCst) > before {
                asked_at.push(start.elapsed());
            }
            tokio::time::advance(UPGRADE_POLL_INTERVAL).await;
        }
        let gaps: Vec<Duration> = asked_at.windows(2).map(|p| p[1] - p[0]).collect();
        assert!(gaps.len() >= 8, "{gaps:?}");
        assert!(gaps.windows(2).all(|g| g[0] <= g[1]), "{gaps:?}");
        assert!(gaps[0] <= Duration::from_secs(60), "{gaps:?}");
        assert_eq!(*gaps.last().unwrap(), UPGRADE_PROBE_RETRY_MAX, "still asked, at the longest interval");

        *answers.lock().unwrap() = Some("2.0.22".into());
        let mut found = None;
        for _ in 0..=(UPGRADE_PROBE_RETRY_MAX.as_secs() / UPGRADE_POLL_INTERVAL.as_secs()) {
            tokio::time::advance(UPGRADE_POLL_INTERVAL).await;
            found = w.check().await;
            if found.is_some() {
                break;
            }
        }
        assert_eq!(found.as_deref(), Some("2.0.22"));
        let asked = fx.probes.load(Ordering::SeqCst);
        assert_eq!(w.check().await.as_deref(), Some("2.0.22"));
        assert_eq!(fx.probes.load(Ordering::SeqCst), asked, "an answer is remembered");
    }

    /// The real probe tells a file that answered from one that did not.
    #[test]
    fn a_file_that_cannot_be_run_gives_no_answer() {
        let fx = Fixture::new();
        assert_eq!(ask_binary_version(&fx.exe), ProbeAnswer::NoAnswer);
        assert_eq!(ask_binary_version(&fx.dir.path().join("missing")), ProbeAnswer::NoAnswer);
        // This test program knows `--list`, not `--version`: it ends with a failure.
        assert_eq!(ask_binary_version(&std::env::current_exe().unwrap()), ProbeAnswer::NoAnswer);
    }

    /// The real probe on a file that cannot be run: our updater's marker, saying a swap to a newer
    /// version finished there, is one more question at once, ahead of the next retry.
    #[tokio::test]
    async fn an_unrunnable_file_is_asked_at_once_when_a_newer_marker_appears() {
        let fx = Fixture::new();
        let count = fx.probes.clone();
        let mut w = BinaryUpgradeWatcher::new(fx.cfg(Duration::ZERO)).with_version_probe(Arc::new(move |exe| {
            count.fetch_add(1, Ordering::SeqCst);
            probe_binary_version(exe)
        }));
        fx.swap_binary(b"not a program");
        for _ in 0..5 {
            assert_eq!(w.check().await, None);
        }
        assert_eq!(fx.probes.load(Ordering::SeqCst), 1);
        fx.mark("2.0.22");
        for _ in 0..3 {
            assert_eq!(w.check().await, None);
        }
        assert_eq!(fx.probes.load(Ordering::SeqCst), 2);
        std::fs::remove_file(&fx.marker).unwrap();
        assert_eq!(w.check().await, None);
        assert_eq!(fx.probes.load(Ordering::SeqCst), 2, "a marker going away is no new evidence");
    }

    /// `pendingUpgrade` says what waits on disk: it goes away when the old file is moved back and
    /// when an older build is installed over the new one, and returns with the new file.
    #[tokio::test]
    async fn pending_upgrade_is_withdrawn_when_the_old_version_is_back() {
        let fx = Fixture::new();
        let mut cfg = fx.cfg(Duration::ZERO);
        cfg.hold = Some("test".into());
        let mut w = fx.answering_watcher(cfg);
        let (old, new) = (fx.dir.path().join("old"), fx.dir.path().join("new"));
        std::fs::rename(&fx.exe, &old).unwrap();
        fx.swap_binary(b"2.0.22");
        let host = FakeHost::new(0);
        let h = host.clone();
        let task = tokio::spawn(async move { w.wait_until_idle_upgrade(h.as_ref()).await });
        let shows = |want: Option<&'static str>| {
            let host = host.clone();
            move || host.pending.lock().unwrap().as_deref() == want
        };
        wait_until("the pending upgrade", shows(Some("2.0.22"))).await;

        std::fs::rename(&fx.exe, &new).unwrap();
        std::fs::rename(&old, &fx.exe).unwrap();
        wait_until("nothing pending once the old file is back", shows(None)).await;
        assert_eq!(fx.probes.load(Ordering::SeqCst), 1, "the file it runs is never asked");

        std::fs::rename(&fx.exe, &old).unwrap();
        std::fs::rename(&new, &fx.exe).unwrap();
        wait_until("pending again with the same new file", shows(Some("2.0.22"))).await;
        assert_eq!(fx.probes.load(Ordering::SeqCst), 1, "its answer is remembered");

        fx.swap_binary(b"2.0.20");
        wait_until("nothing pending after a downgrade", shows(None)).await;
        assert_eq!(fx.probes.load(Ordering::SeqCst), 2);
        assert_eq!(host.pending_updates.load(Ordering::SeqCst), 4, "one update per change");
        never_finishes("a held restart", task).await;
    }

    /// The verified file is replaced again before the server goes idle: it must not hand over to
    /// whatever is there now on the strength of the earlier answer.
    #[tokio::test(start_paused = true)]
    async fn a_file_replaced_after_verification_is_not_handed_over_to() {
        let fx = Fixture::new();
        let mut w = fx.answering_watcher(fx.cfg(Duration::ZERO));
        fx.swap_binary(b"2.0.22");
        let host = FakeHost::new(1);
        let h = host.clone();
        let task = tokio::spawn(async move { w.wait_until_idle_upgrade(h.as_ref()).await });
        wait_until("the pending upgrade", || host.pending.lock().unwrap().is_some()).await;
        fx.swap_binary(b"half of the next build");
        host.active.store(0, Ordering::Release);
        never_finishes("a hand-over to an unusable file", task).await;
        assert_eq!(host.drain_attempts.load(Ordering::SeqCst), 0);
        assert_eq!(host.pending.lock().unwrap().as_deref(), Some("2.0.22"), "an unusable file keeps the notice");
    }

    #[tokio::test]
    async fn newer_marker_for_an_untouched_binary_does_not_restart() {
        // Another install (e.g. the app bundle) was updated; this server's binary is the same.
        let fx = Fixture::new();
        let mut w = fx.watcher(fx.cfg(Duration::ZERO), Some("2.0.22"));
        fx.mark("2.0.22");
        assert_eq!(w.check().await, None);
        assert_eq!(fx.probes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_binary_that_fails_verification_is_never_retried_with_the_same_fingerprint() {
        let fx = Fixture::new();
        // The swapped file answers with the old version (or not at all): not a valid upgrade.
        let mut w = fx.watcher(fx.cfg(Duration::ZERO), Some(CURRENT));
        fx.mark("2.0.22");
        fx.swap_binary(b"broken");
        for _ in 0..3 {
            assert_eq!(w.check().await, None);
        }
        assert_eq!(fx.probes.load(Ordering::SeqCst), 1, "rejected once, never probed again");
        // A different file at the path is a new candidate.
        fx.swap_binary(b"another try, longer");
        assert_eq!(w.check().await, None);
        assert_eq!(fx.probes.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_held_restart_marks_pending_but_never_drains() {
        let fx = Fixture::new();
        let mut cfg = fx.cfg(Duration::ZERO);
        cfg.hold = Some("test".into());
        let mut w = fx.watcher(cfg, Some("2.0.22"));
        fx.mark("2.0.22");
        fx.swap_binary(b"new");
        let host = FakeHost::new(0);
        let watch = w.wait_until_idle_upgrade(host.as_ref());
        tokio::pin!(watch);
        tokio::select! {
            v = &mut watch => panic!("a held restart resolved: {v}"),
            _ = wait_until("the pending upgrade", || host.pending.lock().unwrap().is_some()) => {}
        }
        assert_eq!(host.pending.lock().unwrap().as_deref(), Some("2.0.22"));
        never_finishes("a held restart", watch).await;
    }

    /// #184: hold servers keep polling so a 2nd swap refreshes `pendingUpgrade` (and only updates
    /// when the detected version actually changes).
    #[tokio::test]
    async fn held_restart_updates_pending_upgrade_on_subsequent_swaps() {
        let fx = Fixture::new();
        let mut cfg = fx.cfg(Duration::ZERO);
        cfg.hold = Some("test".into());
        let reported = Arc::new(Mutex::new(Some("2.0.22".to_string())));
        let reported_probe = reported.clone();
        let probes = fx.probes.clone();
        let mut w = BinaryUpgradeWatcher::new(cfg).with_version_probe(Arc::new(move |_| {
            probes.fetch_add(1, Ordering::SeqCst);
            reported_probe.lock().unwrap().clone()
        }));
        fx.mark("2.0.22");
        fx.swap_binary(b"new 2.0.22");
        let host = FakeHost::new(0);
        let h = host.clone();
        let task = tokio::spawn(async move { w.wait_until_idle_upgrade(h.as_ref()).await });

        wait_until("first pending upgrade 2.0.22", || {
            host.pending.lock().unwrap().as_deref() == Some("2.0.22")
        })
        .await;
        assert_eq!(host.pending_updates.load(Ordering::SeqCst), 1);

        // 2nd swap while held: must detect 2.0.23 and update pendingUpgrade once.
        *reported.lock().unwrap() = Some("2.0.23".to_string());
        fx.mark("2.0.23");
        fx.swap_binary(b"newer build 2.0.23");
        wait_until("second pending upgrade 2.0.23", || {
            host.pending.lock().unwrap().as_deref() == Some("2.0.23")
        })
        .await;
        assert_eq!(host.pending_updates.load(Ordering::SeqCst), 2);
        assert_eq!(fx.probes.load(Ordering::SeqCst), 2, "each distinct swap probed once");
        assert!(!host.draining.load(Ordering::SeqCst), "hold server must never arm draining");
        never_finishes("held restart after 2nd swap", task).await;
    }

    /// #185: if a request races in at the exact idle→drain hand-off, `try_begin_upgrade_drain`
    /// rolls back draining and returns `false`; the watcher resets its idle timer and retries
    /// until draining is armed atomically with zero in-flight requests.
    #[tokio::test]
    async fn upgrade_drain_race_rolls_back_and_retries_until_atomic_drain_succeeds() {
        let fx = Fixture::new();
        let mut w = fx.watcher(fx.cfg(Duration::ZERO), Some("2.0.22"));
        fx.mark("2.0.22");
        fx.swap_binary(b"new build 2.0.22");
        let host = FakeHost::new(0);
        host.fail_drain_attempts.store(2, Ordering::SeqCst);

        let v = within("atomic upgrade drain after 2 raced retries", w.wait_until_idle_upgrade(host.as_ref())).await;
        assert_eq!(v, "2.0.22");
        assert_eq!(host.drain_attempts.load(Ordering::SeqCst), 3, "2 raced attempts rolled back + 3rd succeeded");
        assert!(host.draining.load(Ordering::SeqCst), "draining must be armed upon returning");
    }

    /// #185: capturing the watcher before startup (before `start_proxy_server`) catches a binary
    /// swap that happens during startup itself.
    #[tokio::test]
    async fn watcher_captured_before_startup_detects_swap_during_startup() {
        let fx = Fixture::new();
        let mut w = fx.watcher(fx.cfg(Duration::ZERO), Some("2.0.22"));
        // Simulate a swap occurring during server startup before the select loop begins.
        fx.mark("2.0.22");
        fx.swap_binary(b"swapped during startup");
        assert_eq!(w.check().await.as_deref(), Some("2.0.22"));
    }

    /// #185 + audit #4: `ProxyHandle::try_begin_upgrade_drain`:
    /// (a) returns `false` and rolls back draining while a request is in flight (so concurrent
    ///     requests keep getting 200 instead of 503), and
    /// (b) returns `true` when idle (returning 503 to new requests), then `cancel_upgrade_drain`
    ///     restores normal 200 request handling.
    #[tokio::test]
    async fn proxy_handle_try_begin_upgrade_drain_is_atomic_with_active_requests() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = upstream.local_addr().unwrap().port();
        let held_entered = Arc::new(tokio::sync::Notify::new());
        let release_held = Arc::new(tokio::sync::Notify::new());
        let entered_srv = held_entered.clone();
        let release_srv = release_held.clone();
        let upstream_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = upstream.accept().await {
                let entered = entered_srv.clone();
                let release = release_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    if req.contains("x-hold: 1") {
                        entered.notify_one();
                        release.notified().await;
                    }
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
                        )
                        .await;
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = teamproxy_core::config::TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.shared_byok_config = Some(tmp.path().join("teamproxy-byok.json").to_string_lossy().to_string());
        cfg.proxy.port = 0;
        cfg.proxy.host = Some("127.0.0.1".to_string());
        cfg.proxy.api_key = Some("tc-upgrade-drain-test-key-123456".to_string());
        cfg.upstream = Some(format!("http://127.0.0.1:{up_port}"));
        cfg.active_warmup = Some(false);
        cfg.continuity_mode = Some(false);
        cfg.accounts = vec![teamproxy_core::config::AccountConfig {
            name: "acct-1".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("anthropic".to_string()),
            account_uuid: Some("uuid-1".to_string()),
            access_token: Some("token-1".to_string()),
            refresh_token: Some("rt-1".to_string()),
            priority: Some(1),
            max_concurrent: Some(4),
            ..Default::default()
        }];
        let proxy_key = cfg.proxy.api_key.clone().unwrap();
        let handle = crate::start_proxy_server(cfg, None, false).await.unwrap();
        let client = teamproxy_core::tls::build_http_client(Some(teamproxy_testkit::HANG_GUARD), false).unwrap();
        let url = format!("{}/v1/messages", handle.base_url());
        let body = r#"{"model":"claude-sonnet-4-6","max_tokens":1,"messages":[]}"#;

        // (a) Active request in flight: try_begin_upgrade_drain must return false and roll back
        // draining so another concurrent request succeeds with 200 (not 503).
        let c1 = client.clone();
        let u1 = url.clone();
        let k1 = proxy_key.clone();
        let held_req = tokio::spawn(async move {
            c1.post(&u1)
                .header("x-api-key", &k1)
                .header("x-hold", "1")
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .unwrap()
        });
        within("upstream receives held request", held_entered.notified()).await;
        wait_until("active_requests > 0", || handle.active_requests() > 0).await;

        assert!(
            !handle.try_begin_upgrade_drain(),
            "try_begin_upgrade_drain must return false while a request is in flight"
        );
        let concurrent_resp = within(
            "concurrent request succeeds after drain rollback",
            client
                .post(&url)
                .header("x-api-key", &proxy_key)
                .header("content-type", "application/json")
                .body(body)
                .send(),
        )
        .await
        .unwrap();
        assert_eq!(
            concurrent_resp.status(),
            http::StatusCode::OK,
            "rolled-back drain must not return 503 to concurrent requests"
        );

        release_held.notify_waiters();
        let held_resp = within("held request completes", held_req).await.unwrap();
        assert_eq!(held_resp.status(), http::StatusCode::OK);
        wait_until("active_requests returns to 0", || handle.active_requests() == 0).await;

        // (b) Idle server: try_begin_upgrade_drain arms draining (503), and cancel_upgrade_drain
        // disarms it so requests succeed again (200).
        assert!(handle.try_begin_upgrade_drain());
        let drained_resp = within(
            "draining server rejects with 503",
            client
                .post(&url)
                .header("x-api-key", &proxy_key)
                .header("content-type", "application/json")
                .body(body)
                .send(),
        )
        .await
        .unwrap();
        assert_eq!(drained_resp.status(), http::StatusCode::SERVICE_UNAVAILABLE);

        handle.cancel_upgrade_drain();
        let recovered_resp = within(
            "request succeeds after cancel_upgrade_drain",
            client
                .post(&url)
                .header("x-api-key", &proxy_key)
                .header("content-type", "application/json")
                .body(body)
                .send(),
        )
        .await
        .unwrap();
        assert_eq!(
            recovered_resp.status(),
            http::StatusCode::OK,
            "cancel_upgrade_drain must restore normal non-503 request handling"
        );

        handle.shutdown(Duration::from_secs(1)).await;
        upstream_task.abort();
    }

    #[test]
    fn supervision_table() {
        let labels = vec!["com.hyeongsu.teamclaude".to_string(), "teamproxy.claude".to_string()];
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(key, _)| *key == k).map(|(_, v)| v.to_string())
        };
        type Env = &'static [(&'static str, &'static str)];
        let cases: &[(Env, bool, Supervision)] = &[
            (&[], true, Supervision::Unsupervised),
            (&[], false, Supervision::Unsupervised),
            (&[(SUPERVISED_ENV, "1")], true, Supervision::Supervisor(SUPERVISED_ENV)),
            (&[(SUPERVISED_ENV, "0")], false, Supervision::Unsupervised),
            (&[(DAEMON_CHILD_ENV, "1")], false, Supervision::DaemonChild),
            // A daemon started from an hc terminal / under a systemd-run terminal inherits those.
            (&[(DAEMON_CHILD_ENV, "1"), ("HC_TERMINAL_ID", "t1"), ("INVOCATION_ID", "abc")], false, Supervision::DaemonChild),
            // Every hc terminal (agent sessions, a hand-run `hc run -- teamagy server`) has it:
            // nobody restarts those after exit(0).
            (&[("HC_TERMINAL_ID", "t1")], true, Supervision::Unsupervised),
            (&[("HC_TERMINAL_ID", "t1")], false, Supervision::Unsupervised),
            (&[("XPC_SERVICE_NAME", "teamproxy.claude")], false, Supervision::Supervisor("XPC_SERVICE_NAME")),
            (&[("XPC_SERVICE_NAME", "com.hyeongsu.teamclaude")], false, Supervision::Supervisor("XPC_SERVICE_NAME")),
            // Terminal.app (`0`), iTerm and the GUI's own launch agent are not this pool's service.
            (&[("XPC_SERVICE_NAME", "0")], true, Supervision::Unsupervised),
            (&[("XPC_SERVICE_NAME", "application.com.googlecode.iterm2.1")], true, Supervision::Unsupervised),
            (&[("XPC_SERVICE_NAME", "com.teamproxy.gui")], false, Supervision::Unsupervised),
            (&[("INVOCATION_ID", "abc")], false, Supervision::Supervisor("INVOCATION_ID")),
            (&[("INVOCATION_ID", "abc")], true, Supervision::Unsupervised),
        ];
        for (pairs, tty, want) in cases {
            assert_eq!(&supervision_from_env(env(pairs), *tty, &labels), want, "{pairs:?} tty={tty}");
        }
    }

    #[test]
    fn supervision_of_a_server_started_through_env_i_by_an_hc_server_script() {
        // `/usr/bin/env -i HOME=… PATH=… … teamclaude server` inside an hc terminal (stdin is its
        // TTY): only the listed variables survive, so the script itself must pass the marker.
        let base = [
            ("HOME", "/Users/u"),
            ("PATH", "/usr/bin:/bin"),
            ("USER", "u"),
            ("LOGNAME", "u"),
            ("SHELL", "/bin/zsh"),
            ("TMPDIR", "/tmp/"),
            ("TERM", "xterm-256color"),
            ("LANG", "en_US.UTF-8"),
        ];
        let labels = vec!["com.hyeongsu.teamclaude".to_string(), "teamproxy.claude".to_string()];
        let lookup = |vars: Vec<(&'static str, &'static str)>| {
            move |k: &str| vars.iter().find(|(key, _)| *key == k).map(|(_, v)| v.to_string())
        };
        assert_eq!(supervision_from_env(lookup(base.to_vec()), true, &labels), Supervision::Unsupervised);
        let mut marked = base.to_vec();
        marked.push((SUPERVISED_ENV, "1"));
        assert_eq!(supervision_from_env(lookup(marked), true, &labels), Supervision::Supervisor(SUPERVISED_ENV));
    }

    #[test]
    fn handover_plan_table() {
        let supported = SelfUpdateTarget::LinuxStaticCli {
            bin_path: PathBuf::from("/x/teamproxy"),
            arch: "x64".into(),
        };
        let dev = SelfUpdateTarget::Unsupported(teamproxy_platform::UnsupportedInstallReason::DevBuild);
        let sup = Supervision::Supervisor("INVOCATION_ID");
        assert_eq!(plan_handover(&sup, false, &supported), Ok(HandOver::ExitForSupervisor));
        assert_eq!(plan_handover(&Supervision::DaemonChild, false, &supported), Ok(HandOver::RespawnDaemon));
        assert!(plan_handover(&Supervision::Unsupervised, false, &supported).is_err());
        assert!(plan_handover(&sup, true, &supported).is_err(), "TEAMPROXY_DISABLE_AUTO_UPDATE");
        assert!(plan_handover(&Supervision::DaemonChild, false, &dev).is_err(), "dev builds");
    }

    #[test]
    fn version_output_parsing() {
        assert_eq!(parse_version_output("teamproxy 2.0.22\n").as_deref(), Some("2.0.22"));
        assert_eq!(parse_version_output("something else"), None);
        assert_eq!(parse_version_output("teamproxy \n"), None);
    }

    #[tokio::test]
    async fn relay_idle_is_its_open_connection_count() {
        let (port, shut, open) = crate::remote::start_remote_relay_tracked(
            0,
            "http://127.0.0.1:9".into(),
            "remote-token-upgrade-watcher-123456".into(),
            crate::remote::RelayTimeouts::default(),
        )
        .await
        .unwrap();
        assert_eq!(UpgradeHost::active(&*open), 0);
        let conn = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        wait_until("one open connection", || open.active() == 1).await;
        drop(conn);
        wait_until("no open connection", || open.active() == 0).await;
        let _ = shut.send(true);
    }

    #[tokio::test]
    async fn status_json_exposes_pending_upgrade_and_auto_update() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = teamproxy_core::config::TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.shared_byok_config = Some(tmp.path().join("teamproxy-byok.json").to_string_lossy().to_string());
        cfg.proxy.port = 0;
        cfg.proxy.host = Some("127.0.0.1".to_string());
        cfg.proxy.allow_no_accounts = Some(true);
        cfg.upstream = Some("http://127.0.0.1:9".to_string());
        cfg.active_warmup = Some(false);
        let key = cfg.proxy.api_key.clone().unwrap_or_default();
        let handle = crate::start_proxy_server(cfg, None, false).await.unwrap();
        let url = format!("{}/teamproxy/status", handle.base_url());
        let client = teamproxy_core::tls::build_http_client(Some(teamproxy_testkit::HANG_GUARD), false).unwrap();
        let status = || async { client.get(&url).header("x-api-key", &key).send().await.unwrap().json::<serde_json::Value>().await.unwrap() };
        let before = status().await;
        assert!(before["pendingUpgrade"].is_null(), "{before}");
        assert!(before["autoUpdate"].is_boolean(), "{before}");
        assert!(before["supervision"].is_string(), "{before}");
        UpgradeHost::set_pending_upgrade(&handle, Some("2.0.22".into()));
        let after = status().await;
        assert_eq!(after["pendingUpgrade"], "2.0.22");
        handle.shutdown(Duration::from_secs(1)).await;
    }

    #[test]
    fn supervision_from_process_env_matches_shared_env_rules() {
        assert_eq!(supervision_from_process_env(PoolKind::Anthropic, &[]), None);
        assert_eq!(
            supervision_from_process_env(
                PoolKind::Anthropic,
                &[("TEAMPROXY_SUPERVISED".into(), "1".into())]
            ),
            Some(ServerSupervision::Supervisor)
        );
        assert_eq!(
            supervision_from_process_env(
                PoolKind::Anthropic,
                &[("TEAMPROXY_DAEMON_CHILD".into(), "1".into())]
            ),
            Some(ServerSupervision::DaemonChild)
        );
        assert_eq!(
            supervision_from_process_env(
                PoolKind::Anthropic,
                &[("XPC_SERVICE_NAME".into(), "com.hyeongsu.teamclaude".into())]
            ),
            Some(ServerSupervision::Supervisor)
        );
        assert_eq!(
            supervision_from_process_env(
                PoolKind::Anthropic,
                &[("XPC_SERVICE_NAME".into(), "com.teamproxy.gui".into())]
            ),
            None
        );
    }

    #[test]
    fn windows_scheduled_service_supervision_and_handover_plan() {
        let win_target = SelfUpdateTarget::WindowsDesktop {
            install_dir: PathBuf::from(r"C:\Users\u\AppData\Local\Programs\TeamProxy"),
            has_gui: true,
            has_cli: true,
            arch: "x64".into(),
        };
        let labels = vec!["teamgateway".to_string()];
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(key, _)| *key == k).map(|(_, v)| v.to_string())
        };

        // 1. New supervised loop `.cmd`: sets `TEAMPROXY_SUPERVISED=1` → ExitForSupervisor.
        let new_cmd_sup = classify_supervision(
            env(&[(SUPERVISED_ENV, "1")]),
            false,
            &labels,
            Some("teamgateway".into()),
        );
        assert_eq!(new_cmd_sup, Supervision::Supervisor(SUPERVISED_ENV));
        assert_eq!(new_cmd_sup.to_server_supervision(), ServerSupervision::Supervisor);
        assert_eq!(
            plan_handover(&new_cmd_sup, false, &win_target),
            Ok(HandOver::ExitForSupervisor)
        );

        // 2. Legacy one-shot `.cmd` under Task Scheduler: no env marker, but scheduled_service
        // ancestry proves Task Scheduler owns this process → ScheduledService + RestartService.
        let legacy_cmd_sup = classify_supervision(
            env(&[]),
            false,
            &labels,
            Some("teamgateway".into()),
        );
        assert_eq!(
            legacy_cmd_sup,
            Supervision::ScheduledService("teamgateway".into())
        );
        assert_eq!(
            legacy_cmd_sup.to_server_supervision(),
            ServerSupervision::Supervisor
        );
        assert_eq!(
            plan_handover(&legacy_cmd_sup, false, &win_target),
            Ok(HandOver::RestartService("teamgateway".into()))
        );
        assert!(
            plan_handover(&legacy_cmd_sup, true, &win_target).is_err(),
            "TEAMPROXY_DISABLE_AUTO_UPDATE still holds RestartService"
        );

        // 3. A daemon child spawned with `TEAMPROXY_DAEMON_CHILD=1` stays DaemonChild.
        let daemon_sup = classify_supervision(
            env(&[(DAEMON_CHILD_ENV, "1")]),
            false,
            &labels,
            Some("teamgateway".into()),
        );
        assert_eq!(daemon_sup, Supervision::DaemonChild);
        assert_eq!(
            plan_handover(&daemon_sup, false, &win_target),
            Ok(HandOver::RespawnDaemon)
        );

        // 4. Foreground manual server on Windows (no env marker, no scheduled task ancestry).
        let fg_sup = classify_supervision(env(&[]), true, &labels, None);
        assert_eq!(fg_sup, Supervision::Unsupervised);
        assert_eq!(fg_sup.to_server_supervision(), ServerSupervision::Unsupervised);
        assert!(plan_handover(&fg_sup, false, &win_target).is_err());
    }
}
