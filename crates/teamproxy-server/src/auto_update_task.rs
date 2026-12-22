//! Headless background self-update inside a pool server (v2.0.21, machine-wide single flight).
//!
//! Every pool server of a machine runs this loop, but only one of them talks to GitHub per
//! window: the shared state file (`teamproxy-auto-update.json`, under its config lock) is claimed
//! by writing `lastCheckAtMs` *before* the network call, so the other servers see a fresh check
//! and stay quiet. Failures back off exponentially (`backoffUntilMs`, at most 6 h).
//!
//! The loop exists on every install the updater can replace, whatever the setting is: each tick
//! asks the shared `AutoUpdateGate` first and a closed one costs nothing (no network, no claim, no
//! backoff), so switching auto-update on or off counts within one poll (15–25 min) without a
//! restart. Running loops announce themselves in the same state file (`checkers`), which is how
//! `self-update --auto status` knows whether anything on this machine checks at all.
//!
//! The loop keeps checking after a swap (`Applied`) so unsupervised servers that stay on an older
//! binary still pick up subsequent releases. To avoid reinstalling an already-installed version,
//! each claimed check computes its comparison baseline as the highest of the running build, the
//! binary currently on disk (`--version` probe, falling back to our `self-update-applied.json`
//! marker only when probing returns `None`), and what this loop already installed.
//!
//! After a swap this task stops or restarts no server, not even the other pools: every server
//! (this one included) notices the swap itself through its `BinaryUpgradeWatcher` (fingerprint +
//! the new file's own `--version`) and hands over the way its own supervision allows, or holds
//! with `pendingUpgrade`. Restarting other pools from here would turn supervised ones (an hc
//! terminal, a launch agent) into unsupervised daemons.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use teamproxy_core::auto_update::{
    applied_marker_path, auto_update_state_path, read_applied_marker_at, AutoUpdateDecision, AutoUpdateGate,
};
use teamproxy_core::config::{acquire_config_lock, redact_log_line, PoolKind};
use teamproxy_core::updater::{
    is_newer_version, perform_self_update_in, ReleaseSourceConfig, SelfUpdateOutcome,
    UpdateEvent, UpdateResult, CURRENT_VERSION,
};
use teamproxy_platform::SelfUpdateTarget;

use crate::upgrade_watcher::{probe_binary_version, VersionProbe};

/// The gate one server's auto-update loop asks and the files it reads and writes (temp paths in
/// tests).
#[derive(Debug, Clone)]
pub struct AutoUpdatePaths {
    /// Setting file + environment + install kind, asked again before every check.
    pub gate: AutoUpdateGate,
    /// `teamproxy-auto-update.json` (machine-wide single flight).
    pub state: PathBuf,
    /// `self-update-applied.json`, written by whichever path (GUI, CLI, headless) swapped binaries.
    pub marker: PathBuf,
    /// The canonical binary this process was started from.
    pub launch_exe: PathBuf,
}

impl AutoUpdatePaths {
    pub fn for_this_machine(launch_exe: PathBuf) -> Self {
        Self {
            gate: AutoUpdateGate::for_this_process(teamproxy_platform::inspect_self_update_target()),
            state: auto_update_state_path(),
            marker: applied_marker_path(),
            launch_exe,
        }
    }
}

/// A successful (or up-to-date) check is not repeated on this machine for this long.
pub const AUTO_UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// How often each server looks at the shared state to see whether a check is due.
pub const AUTO_UPDATE_POLL_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// Random delay added to every wait (including the first after start), spreading machines and
/// pools that started together.
pub const AUTO_UPDATE_JITTER_MAX: Duration = Duration::from_secs(10 * 60);
/// First retry delay after a failed check; doubles per consecutive failure.
pub const AUTO_UPDATE_BACKOFF_BASE: Duration = Duration::from_secs(15 * 60);
pub const AUTO_UPDATE_BACKOFF_MAX: Duration = Duration::from_secs(6 * 60 * 60);
/// Claiming a check never waits long: a held lock means another server is claiming right now.
const STATE_CLAIM_LOCK_TIMEOUT: Duration = Duration::from_millis(500);
const STATE_RECORD_LOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// `teamproxy-auto-update.json` (camelCase; fields this build does not know are kept).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoUpdateState {
    #[serde(default)]
    pub last_check_at_ms: i64,
    #[serde(default)]
    pub backoff_until_ms: i64,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_applied_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Processes that announced they check by themselves (see [`live_checkers_at`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checkers: Vec<UpdateChecker>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// [`UpdateChecker::name`] of the desktop app (servers use their pool key).
pub const APP_CHECKER: &str = "app";

/// A process that keeps an update schedule: while the setting is on, it checks and installs by
/// itself. `pid` + `start_token` identify it, so an entry left by an ended process never counts.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateChecker {
    pub name: String,
    pub pid: u32,
    pub start_token: String,
}

impl UpdateChecker {
    fn is_live(&self, started_as: impl Fn(u32, &str) -> Option<bool>) -> bool {
        started_as(self.pid, &self.start_token) == Some(true)
    }
}

/// The state at `path` (missing or unreadable → empty, i.e. a check is due).
pub fn read_auto_update_state_at(path: &Path) -> AutoUpdateState {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_state(path: &Path, state: &AutoUpdateState) -> Result<()> {
    let text = serde_json::to_string_pretty(state)?;
    teamproxy_platform::write_atomic_file(path, format!("{text}\n").as_bytes(), true)
}

fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The announced checkers still running (`started_as`: [`teamproxy_platform::process_started_as`],
/// a fake in tests).
pub fn live_checkers_at(
    state_path: &Path,
    started_as: impl Fn(u32, &str) -> Option<bool>,
) -> Vec<UpdateChecker> {
    let mut checkers = read_auto_update_state_at(state_path).checkers;
    checkers.retain(|c| c.is_live(&started_as));
    checkers
}

/// Announce process `pid` (`own_token`: its start token) as a checker called `name` and drop the
/// entries of ended processes.
/// A process whose gate can never open (environment switch, install without a release archive)
/// is not announced: turning the setting on would not make it check.
pub fn announce_checker_at(
    state_path: &Path,
    gate: &AutoUpdateGate,
    name: &str,
    pid: u32,
    own_token: impl FnOnce() -> Option<String>,
    started_as: impl Fn(u32, &str) -> Option<bool>,
) -> Result<bool> {
    if gate.disabled_by_env || !gate.install_supported() {
        return Ok(false);
    }
    let start_token = own_token().context("프로세스 시작 시각을 읽지 못했습니다")?;
    // The OS lookups can be slow: done before the lock, which other servers claim checks under.
    let mut ended = read_auto_update_state_at(state_path).checkers;
    ended.retain(|c| !c.is_live(&started_as));
    let _lock = acquire_config_lock(state_path, STATE_RECORD_LOCK_TIMEOUT)?;
    let mut state = read_auto_update_state_at(state_path);
    state.checkers.retain(|c| c.pid != pid && !ended.contains(c));
    state.checkers.push(UpdateChecker { name: name.to_string(), pid, start_token });
    write_state(state_path, &state)?;
    Ok(true)
}

/// [`announce_checker_at`] for this process and machine (blocking file and OS access). A failure
/// only makes `self-update --auto status` miss this process.
pub fn announce_this_process(state_path: &Path, gate: &AutoUpdateGate, name: &str) {
    let pid = std::process::id();
    let own_token = || teamproxy_platform::process_start_token(pid);
    if let Err(e) = announce_checker_at(state_path, gate, name, pid, own_token, teamproxy_platform::process_started_as) {
        tracing::warn!("{}", redact_log_line(&format!("자동 업데이트 확인 프로세스 기록 실패: {e:#}")));
    }
}

/// Wait before the next retry after `failures` consecutive failures (15 min, 30 min, … ≤ 6 h).
pub fn backoff_after(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    AUTO_UPDATE_BACKOFF_BASE.saturating_mul(1 << doublings).min(AUTO_UPDATE_BACKOFF_MAX)
}

/// Is a check due on this machine at `now_ms`?
pub fn check_due(state: &AutoUpdateState, now_ms: i64) -> bool {
    // A timestamp further ahead than any window means the clock went back: ignore it.
    let backoff_until = state.backoff_until_ms;
    if backoff_until > now_ms && backoff_until <= now_ms.saturating_add(ms(AUTO_UPDATE_BACKOFF_MAX)) {
        return false;
    }
    let gap = if state.consecutive_failures == 0 {
        AUTO_UPDATE_CHECK_INTERVAL
    } else {
        backoff_after(state.consecutive_failures)
    };
    let last = state.last_check_at_ms;
    last > now_ms.saturating_add(ms(AUTO_UPDATE_CHECK_INTERVAL)) || now_ms >= last.saturating_add(ms(gap))
}

/// CLI binary inside `target` whose `--version` reports the version currently on disk.
pub fn target_version_probe_binary(target: &SelfUpdateTarget) -> Option<PathBuf> {
    match target {
        SelfUpdateTarget::MacosAppBundle { app_bundle, .. } => {
            Some(app_bundle.join("Contents").join("MacOS").join("teamproxy"))
        }
        SelfUpdateTarget::LinuxDesktop { install_dir, .. } => Some(install_dir.join("teamproxy")),
        SelfUpdateTarget::WindowsDesktop { install_dir, has_cli: true, .. } => {
            Some(install_dir.join("teamproxy.exe"))
        }
        SelfUpdateTarget::UnixCliBinary { bin_path, .. }
        | SelfUpdateTarget::LinuxStaticCli { bin_path, .. } => Some(bin_path.clone()),
        SelfUpdateTarget::WindowsDesktop { has_cli: false, .. }
        | SelfUpdateTarget::Unsupported(_) => None,
    }
}

/// Install path matched against `self-update-applied.json`'s `replaced` entries when `--version`
/// probing returns `None` (e.g. a GUI-only Windows install or an unprobeable binary).
pub fn target_marker_match_path(target: &SelfUpdateTarget) -> Option<PathBuf> {
    target_version_probe_binary(target).or_else(|| match target {
        SelfUpdateTarget::WindowsDesktop { install_dir, has_gui: true, .. } => {
            Some(install_dir.join("teamproxy-gui.exe"))
        }
        _ => None,
    })
}

/// Version recorded in `marker_path` when it belongs to `match_path` (`replaced` empty or
/// containing a prefix of `match_path`).
fn marker_installed_version_at(marker_path: &Path, match_path: Option<&Path>) -> Option<String> {
    let match_path = match_path?;
    read_applied_marker_at(marker_path)
        .filter(|m| {
            m.replaced.is_empty()
                || m.replaced
                    .iter()
                    .any(|r| teamproxy_platform::normalized_path_starts_with(match_path, Path::new(r)))
        })
        .map(|m| m.to)
}

/// Shared disk-baseline rule used by both headless servers (`auto_update_task`) and the GUI:
/// the highest of `current_version`, the binary currently on disk (`probe`, falling back to
/// `self-update-applied.json` only when probing returns `None`), and any `applied_version`
/// already installed by this process. When `probe` returns `Some(v)`, disk is trusted over any
/// stale marker.
pub fn effective_installed_version_for(
    probe_bin: Option<&Path>,
    marker_match_path: Option<&Path>,
    marker_path: &Path,
    current_version: &str,
    applied_version: Option<&str>,
    probe: impl Fn(&Path) -> Option<String>,
) -> String {
    let mut baseline = current_version.to_string();
    let on_disk = probe_bin
        .and_then(probe)
        .or_else(|| marker_installed_version_at(marker_path, marker_match_path));
    if let Some(v) = on_disk.as_deref() {
        if is_newer_version(&baseline, v) {
            baseline = v.to_string();
        }
    }
    if let Some(v) = applied_version {
        if is_newer_version(&baseline, v) {
            baseline = v.to_string();
        }
    }
    baseline
}

/// [`effective_installed_version_for`] for a [`SelfUpdateTarget`] (GUI / CLI target installs).
pub fn effective_target_installed_version(
    target: &SelfUpdateTarget,
    marker_path: &Path,
    current_version: &str,
    applied_version: Option<&str>,
    probe: impl Fn(&Path) -> Option<String>,
) -> String {
    let probe_bin = target_version_probe_binary(target);
    let marker_match = target_marker_match_path(target);
    effective_installed_version_for(
        probe_bin.as_deref(),
        marker_match.as_deref(),
        marker_path,
        current_version,
        applied_version,
        probe,
    )
}

/// Comparison baseline for the next release check: the highest of `current_version`, the binary on
/// disk (`probe`, falling back to our applied marker only when probing returns `None`), and any
/// version this loop already applied. When `probe` returns `Some(v)`, disk is trusted over any
/// stale marker.
fn effective_installed_version(
    paths: &AutoUpdatePaths,
    current_version: &str,
    applied_version: Option<&str>,
    probe: impl Fn(&Path) -> Option<String>,
) -> String {
    effective_installed_version_for(
        Some(&paths.launch_exe),
        Some(&paths.launch_exe),
        &paths.marker,
        current_version,
        applied_version,
        probe,
    )
}

/// Under the state lock: when a check is due, record `lastCheckAtMs = now` (so concurrent pool
/// servers stand down) and return `true`. `Err` = lock held elsewhere or I/O failure → skip.
fn claim_check(paths: &AutoUpdatePaths, now_ms: i64) -> Result<bool> {
    let _lock = acquire_config_lock(&paths.state, STATE_CLAIM_LOCK_TIMEOUT)?;
    let mut state = read_auto_update_state_at(&paths.state);
    if !check_due(&state, now_ms) {
        return Ok(false);
    }
    state.last_check_at_ms = now_ms;
    write_state(&paths.state, &state)?;
    Ok(true)
}

/// What one tick of the loop did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckRun {
    /// The gate is closed (`autoUpdate` off on disk, or the environment switch): nothing was
    /// claimed or recorded, so the first tick after it opens checks at once when a check is due.
    Disabled,
    /// Checked recently (by any pool server) or backing off.
    NotDue,
    /// Another server holds the state lock right now.
    LockBusy,
    UpToDate,
    Applied { from: String, to: String },
    /// Redacted error message.
    Failed { error: String },
}

fn record_run(state_path: &Path, run: &CheckRun, now_ms: i64) -> Result<()> {
    let _lock = acquire_config_lock(state_path, STATE_RECORD_LOCK_TIMEOUT)?;
    let mut state = read_auto_update_state_at(state_path);
    match run {
        CheckRun::UpToDate | CheckRun::Applied { .. } => {
            state.consecutive_failures = 0;
            state.backoff_until_ms = 0;
            state.last_error = None;
            if let CheckRun::Applied { to, .. } = run {
                state.last_applied_version = Some(to.clone());
            }
        }
        CheckRun::Failed { error } => {
            state.consecutive_failures = state.consecutive_failures.saturating_add(1);
            state.backoff_until_ms = now_ms.saturating_add(ms(backoff_after(state.consecutive_failures)));
            state.last_error = Some(error.clone());
        }
        CheckRun::Disabled | CheckRun::NotDue | CheckRun::LockBusy => return Ok(()),
    }
    write_state(state_path, &state)
}

/// One tick: ask the gate (re-reads the setting), claim the machine-wide check, resolve the installed baseline
/// version, run `perform` (the real [`perform_self_update_in`] in production, a fake in tests)
/// and record the result.
pub async fn check_once<F, Fut>(paths: &AutoUpdatePaths, current_version: &str, perform: F) -> CheckRun
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = UpdateResult<SelfUpdateOutcome>>,
{
    check_once_with_probe(paths, current_version, None, Arc::new(probe_binary_version), perform).await
}

enum ClaimOutcome {
    Baseline(String),
    NotDue,
    LockBusy,
}

/// [`check_once`] with an explicit previously-applied version and binary `--version` probe.
/// The disk probe only runs inside `spawn_blocking` after [`claim_check`] succeeds, so skipped
/// ticks (`Disabled`, `NotDue`, `LockBusy`) never spawn an external process.
pub async fn check_once_with_probe<F, Fut>(
    paths: &AutoUpdatePaths,
    current_version: &str,
    applied_version: Option<&str>,
    probe: VersionProbe,
    perform: F,
) -> CheckRun
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = UpdateResult<SelfUpdateOutcome>>,
{
    if paths.gate.decide() != AutoUpdateDecision::Run {
        return CheckRun::Disabled;
    }
    let (claim, current, applied) = (paths.clone(), current_version.to_string(), applied_version.map(str::to_string));
    let baseline = match tokio::task::spawn_blocking(move || match claim_check(&claim, now_ms()) {
        Ok(true) => ClaimOutcome::Baseline(effective_installed_version(
            &claim,
            &current,
            applied.as_deref(),
            |p| probe(p),
        )),
        Ok(false) => ClaimOutcome::NotDue,
        Err(_) => ClaimOutcome::LockBusy,
    })
    .await
    {
        Ok(ClaimOutcome::Baseline(v)) => v,
        Ok(ClaimOutcome::NotDue) => return CheckRun::NotDue,
        Ok(ClaimOutcome::LockBusy) | Err(_) => return CheckRun::LockBusy,
    };
    let run = match perform(baseline).await {
        Ok(SelfUpdateOutcome::UpToDate { .. }) => CheckRun::UpToDate,
        Ok(SelfUpdateOutcome::Applied { from, to, .. }) => CheckRun::Applied { from, to },
        Err(e) => CheckRun::Failed { error: redact_log_line(&e.message) },
    };
    let (path, recorded) = (paths.state.clone(), run.clone());
    match tokio::task::spawn_blocking(move || record_run(&path, &recorded, now_ms())).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!("{}", redact_log_line(&format!("자동 업데이트 상태 기록 실패: {e}"))),
        Err(e) => tracing::warn!("자동 업데이트 상태 기록 작업 실패: {e}"),
    }
    run
}

fn jitter() -> Duration {
    Duration::from_millis(rand::random_range(0..=AUTO_UPDATE_JITTER_MAX.as_millis() as u64))
}

fn ignore_event(_: UpdateEvent) {}

/// Start the periodic headless self-update check for this pool server, or `None` for an install
/// that can never be replaced (dev build, temp folder, macOS standalone CLI, …). A setting that is off does not prevent
/// the loop: every tick asks the gate, so `--auto on` counts at the next one.
pub fn spawn_headless_auto_update(pool: PoolKind) -> Option<tokio::task::JoinHandle<()>> {
    // Resolved before any swap: afterwards the running image's path may name the replaced file.
    let launch_exe = teamproxy_platform::resolve_current_exe().ok()?;
    spawn_headless_auto_update_with(pool, AutoUpdatePaths::for_this_machine(launch_exe))
}

/// [`spawn_headless_auto_update`] for the given gate and files.
pub fn spawn_headless_auto_update_with(
    pool: PoolKind,
    paths: AutoUpdatePaths,
) -> Option<tokio::task::JoinHandle<()>> {
    if !paths.gate.install_supported() {
        return None;
    }
    let target = paths.gate.target.clone();
    let work_root = teamproxy_platform::private_temp_root();
    let marker = paths.marker.clone();
    let perform = move |baseline: String| {
        let (config, target, work_root, marker) =
            (ReleaseSourceConfig::resolve(), target.clone(), work_root.clone(), marker.clone());
        async move {
            let cancel = Arc::new(AtomicBool::new(false));
            perform_self_update_in(&config, &baseline, &target, false, &ignore_event, cancel, &work_root, &marker)
                .await
        }
    };
    Some(tokio::spawn(async move {
        let (state, gate) = (paths.state.clone(), paths.gate.clone());
        let announce = move || announce_this_process(&state, &gate, pool.pool_key());
        if let Err(e) = tokio::task::spawn_blocking(announce).await {
            tracing::warn!("자동 업데이트 확인 프로세스 기록 작업 실패: {e}");
        }
        let mut first = true;
        let next_wait = move || {
            if std::mem::take(&mut first) {
                jitter()
            } else {
                AUTO_UPDATE_POLL_INTERVAL + jitter()
            }
        };
        run_auto_update_loop(
            pool,
            &paths,
            CURRENT_VERSION,
            next_wait,
            Arc::new(probe_binary_version),
            perform,
            |_| true,
        )
        .await;
    }))
}

/// The periodic loop: continues checking after `Applied` (tracking the highest applied version)
/// so unsupervised servers keep disk up to date without reinstalling the same release. Never stops
/// or restarts any server (see the module docs); `on_tick` returns `false` to stop the loop (tests).
async fn run_auto_update_loop<F, Fut>(
    pool: PoolKind,
    paths: &AutoUpdatePaths,
    current_version: &str,
    mut next_wait: impl FnMut() -> Duration,
    probe: VersionProbe,
    mut perform: F,
    mut on_tick: impl FnMut(&CheckRun) -> bool,
) where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = UpdateResult<SelfUpdateOutcome>>,
{
    let mut applied_version: Option<String> = None;
    loop {
        tokio::time::sleep(next_wait()).await;
        let run =
            check_once_with_probe(paths, current_version, applied_version.as_deref(), probe.clone(), &mut perform)
                .await;
        match &run {
            CheckRun::Applied { from, to } => {
                tracing::info!(
                    "[{}] 자동 업데이트: v{from} → v{to} 설치 완료 — 각 서버가 유휴일 때 스스로 전환합니다",
                    pool.pool_key()
                );
                if applied_version.as_deref().is_none_or(|prev| is_newer_version(prev, to)) {
                    applied_version = Some(to.clone());
                }
            }
            CheckRun::Failed { error } => {
                tracing::warn!("[{}] 자동 업데이트 실패(백오프 후 재시도): {error}", pool.pool_key())
            }
            _ => {}
        }
        if !on_tick(&run) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    //! Temp files, fake `perform` closures and loopback release servers only: no GitHub, no
    //! real install, no pool port.
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use teamproxy_core::updater::RELEASE_REPO;
    use teamproxy_platform::{SelfUpdateError, UnsupportedInstallReason, UpdateFailureKind};
    use teamproxy_testkit::{wait_until, within};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn supported() -> SelfUpdateTarget {
        SelfUpdateTarget::LinuxStaticCli { bin_path: "/opt/tp/teamproxy".into(), arch: "x64".into() }
    }

    /// A macOS CLI outside any `.app`: no release archive exists for it.
    fn no_release_archive() -> SelfUpdateTarget {
        SelfUpdateTarget::UnixCliBinary { bin_path: "/opt/tp/teamproxy".into(), arch: "arm64".into() }
    }

    fn up_to_date() -> UpdateResult<SelfUpdateOutcome> {
        Ok(SelfUpdateOutcome::UpToDate { current: "2.0.21".into(), latest: "2.0.21".into() })
    }

    fn probe_returning(version: Option<&str>, calls: Arc<AtomicUsize>) -> VersionProbe {
        let reported = version.map(str::to_string);
        Arc::new(move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            reported.clone()
        })
    }

    /// Move `lastCheckAtMs` back by one full check interval so the next tick is due immediately.
    fn expire_check_interval(state_path: &Path) {
        let mut state = read_auto_update_state_at(state_path);
        state.last_check_at_ms = now_ms() - ms(AUTO_UPDATE_CHECK_INTERVAL);
        write_state(state_path, &state).unwrap();
    }

    /// Every file under one temp dir; the launch binary is `<dir>/bin/teamproxy`.
    fn paths() -> (tempfile::TempDir, AutoUpdatePaths) {
        let dir = tempfile::tempdir().unwrap();
        let p = AutoUpdatePaths {
            gate: AutoUpdateGate {
                prefs: dir.path().join("teamproxy-gui.json"),
                disabled_by_env: false,
                target: supported(),
            },
            state: dir.path().join("teamproxy-auto-update.json"),
            marker: dir.path().join("self-update-applied.json"),
            launch_exe: dir.path().join("bin").join("teamproxy"),
        };
        (dir, p)
    }

    fn mark_applied(p: &AutoUpdatePaths, to: &str, replaced: Vec<String>) {
        let m = teamproxy_core::auto_update::SelfUpdateAppliedMarker {
            from: "2.0.21".into(),
            to: to.into(),
            applied_at_ms: 1,
            replaced,
        };
        teamproxy_core::auto_update::write_applied_marker_at(&p.marker, &m).unwrap();
    }

    /// One tick against a release source that must not be asked when `p`'s gate is closed.
    async fn tick(p: &AutoUpdatePaths) -> (CheckRun, usize) {
        let asked = AtomicUsize::new(0);
        let probe = probe_returning(Some("2.0.21"), Arc::new(AtomicUsize::new(0)));
        let run = check_once_with_probe(p, "2.0.21", None, probe, |_| async {
            asked.fetch_add(1, Ordering::SeqCst);
            up_to_date()
        })
        .await;
        (run, asked.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn auto_update_task_checks_only_when_on_not_env_disabled_and_supported() {
        let set = |p: &AutoUpdatePaths, on| {
            teamproxy_core::auto_update::set_auto_update_enabled_at(&p.gate.prefs, on).unwrap();
        };
        let (_dir, p) = paths();
        set(&p, true);
        assert_eq!(tick(&p).await, (CheckRun::UpToDate, 1));

        let (_dir, off) = paths();
        set(&off, false);
        let (_dir, mut env) = paths();
        env.gate.disabled_by_env = true;
        let (_dir, mut dev) = paths();
        dev.gate.target = SelfUpdateTarget::Unsupported(UnsupportedInstallReason::DevBuild);
        for (p, why) in [(off, "setting off"), (env, "TEAMPROXY_DISABLE_AUTO_UPDATE"), (dev, "dev build")] {
            assert_eq!(tick(&p).await, (CheckRun::Disabled, 0), "{why}");
            assert!(!p.state.exists(), "{why}: no attempt recorded");
        }
    }

    /// A server started with auto-update off: `--auto on` (a file write by another process) makes
    /// the very next tick ask the release server; the skipped ticks delayed nothing.
    #[tokio::test]
    async fn auto_update_task_started_off_checks_on_the_first_tick_after_it_is_switched_on() {
        let (dir, p) = paths();
        let prefs = p.gate.prefs.clone();
        teamproxy_core::auto_update::set_auto_update_enabled_at(&prefs, false).unwrap();
        let (base, hits, server) = release_api(format!("v{CURRENT_VERSION}")).await;
        let config = ReleaseSourceConfig {
            repo: RELEASE_REPO.to_string(),
            api_base: base.clone(),
            web_base: base,
            public_keys: Vec::new(),
            allow_loopback_for_test: true,
        };
        let work_root = dir.path().join("work");
        let perform = |baseline: String| {
            let (config, work_root, marker) = (config.clone(), work_root.clone(), p.marker.clone());
            async move {
                let cancel = Arc::new(AtomicBool::new(false));
                let target = supported();
                perform_self_update_in(&config, &baseline, &target, false, &ignore_event, cancel, &work_root, &marker)
                    .await
            }
        };
        let runs = Mutex::new(Vec::new());
        let on_tick = |run: &CheckRun| {
            let mut runs = runs.lock().unwrap();
            runs.push(run.clone());
            match runs.len() {
                1 => true,
                2 => {
                    assert_eq!(hits.load(Ordering::SeqCst), 0, "off: no request");
                    assert!(!p.state.exists(), "off: no attempt recorded, no backoff");
                    teamproxy_core::auto_update::set_auto_update_enabled_at(&prefs, true).unwrap();
                    true
                }
                _ => false,
            }
        };
        within(
            "the loop noticing the switch",
            run_auto_update_loop(
                PoolKind::Agy,
                &p,
                CURRENT_VERSION,
                || Duration::ZERO,
                probe_returning(None, Arc::new(AtomicUsize::new(0))),
                perform,
                on_tick,
            ),
        )
        .await;
        assert_eq!(*runs.lock().unwrap(), [CheckRun::Disabled, CheckRun::Disabled, CheckRun::UpToDate]);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn a_server_started_off_is_announced_as_a_checker() {
        let (_dir, mut p) = paths();
        // Off: whatever the clock does, no tick of this loop reaches the network.
        teamproxy_core::auto_update::set_auto_update_enabled_at(&p.gate.prefs, false).unwrap();
        p.gate.target = SelfUpdateTarget::LinuxStaticCli { bin_path: "/opt/tp/teamproxy".into(), arch: "x64".into() };
        let state = p.state.clone();
        let task = spawn_headless_auto_update_with(PoolKind::Agy, p).expect("supported install");
        let live = || live_checkers_at(&state, teamproxy_platform::process_started_as);
        wait_until("the loop's entry", || !live().is_empty()).await;
        task.abort();
        let entry = &live()[0];
        assert_eq!((entry.name.as_str(), entry.pid), (PoolKind::Agy.pool_key(), std::process::id()));
        assert_eq!(read_auto_update_state_at(&state).last_check_at_ms, 0, "announcing is not an attempt");
    }

    #[test]
    fn announced_checkers_count_only_while_their_process_runs() {
        let (_dir, p) = paths();
        std::fs::write(&p.state, r#"{"lastCheckAtMs":5,"futureField":7}"#).unwrap();
        let installed = SelfUpdateTarget::LinuxStaticCli { bin_path: "/opt/tp/teamproxy".into(), arch: "x64".into() };
        let gate = AutoUpdateGate { target: installed, ..p.gate.clone() };
        let running = |pid: u32| (pid < 100).then(|| format!("start-{pid}"));
        let names = |alive: &dyn Fn(u32) -> Option<String>| -> Vec<String> {
            let started_as = |pid: u32, recorded: &str| alive(pid).map(|live| live == recorded);
            live_checkers_at(&p.state, started_as).into_iter().map(|c| c.name).collect()
        };
        let announce = |gate: &AutoUpdateGate, name: &str, pid: u32, alive: &dyn Fn(u32) -> Option<String>| {
            let started_as = |pid: u32, recorded: &str| alive(pid).map(|live| live == recorded);
            announce_checker_at(&p.state, gate, name, pid, || alive(pid), started_as).unwrap()
        };

        assert!(announce(&gate, "claude", 10, &running));
        assert!(announce(&gate, APP_CHECKER, 11, &running));
        assert_eq!(names(&running), ["claude", "app"]);
        // Ended, or the pid now belongs to another process.
        assert_eq!(names(&|pid| (pid == 11).then(|| "start-11".to_string())), ["app"]);
        assert!(names(&|_| Some("another process".to_string())).is_empty());

        // The next process drops what ended; everything else in the file stays.
        let only_12 = |pid: u32| (pid == 12).then(|| "start-12".to_string());
        assert!(announce(&gate, "agy", 12, &only_12));
        let saved = read_auto_update_state_at(&p.state);
        assert_eq!(saved.checkers.iter().map(|c| c.pid).collect::<Vec<_>>(), [12]);
        assert_eq!((saved.last_check_at_ms, saved.extra.get("futureField")), (5, Some(&serde_json::json!(7))));
        record_run(&p.state, &CheckRun::UpToDate, 6).unwrap();
        assert_eq!(names(&only_12), ["agy"], "recording a check keeps the list");

        // A process that would not check even with the setting on is not a checker.
        let env = AutoUpdateGate { disabled_by_env: true, ..gate.clone() };
        let no_archive = AutoUpdateGate { target: no_release_archive(), ..gate };
        for never in [env, no_archive] {
            assert!(!announce(&never, "grok", 13, &running));
        }
        assert_eq!(read_auto_update_state_at(&p.state).checkers.len(), 1);
    }

    #[tokio::test]
    async fn auto_update_task_never_spawns_from_a_test_binary() {
        // The test binary is a dev build (Unsupported): no task, no network — with the setting
        // on (a missing prefs file), so the user's own `autoUpdate` cannot make this pass.
        let (_dir, mut p) = paths();
        assert!(teamproxy_core::auto_update::load_auto_update_enabled_at(&p.gate.prefs));
        let target = teamproxy_platform::inspect_self_update_target();
        assert!(matches!(target, SelfUpdateTarget::Unsupported(_)), "{target:?}");
        p.gate.target = target;
        assert!(spawn_headless_auto_update_with(PoolKind::Agy, p).is_none());
    }

    /// Its checks could only fail, and their backoff would hold up the `.app` of the same machine.
    #[tokio::test]
    async fn auto_update_task_never_runs_for_an_install_without_a_release_archive() {
        let (_dir, mut p) = paths();
        p.gate.target = no_release_archive();
        assert_eq!(tick(&p).await, (CheckRun::Disabled, 0));
        assert!(!p.state.exists(), "the machine's shared schedule is untouched");
        assert!(spawn_headless_auto_update_with(PoolKind::Agy, p).is_none());
    }

    /// The loop re-reads the setting every tick, so a server started with it off must still have
    /// the loop: `self-update --auto on` then works without a restart.
    #[tokio::test(start_paused = true)]
    async fn auto_update_task_runs_on_a_supported_install_even_when_started_off() {
        let (_dir, p) = paths();
        teamproxy_core::auto_update::set_auto_update_enabled_at(&p.gate.prefs, false).unwrap();
        let task = spawn_headless_auto_update_with(PoolKind::Agy, p);
        assert!(task.is_some(), "started off: a later `--auto on` would never be seen");
        // Aborted before its first (paused-clock) wait ends: no release request leaves the test.
        task.unwrap().abort();
    }

    #[tokio::test]
    async fn auto_update_task_off_setting_skips_without_claiming() {
        let (_dir, p) = paths();
        let (prefs, state) = (&p.gate.prefs, &p.state);
        teamproxy_core::auto_update::set_auto_update_enabled_at(prefs, false).unwrap();
        let calls = AtomicUsize::new(0);
        let probes = Arc::new(AtomicUsize::new(0));
        let run = check_once_with_probe(&p, "2.0.21", None, probe_returning(Some("2.0.21"), probes.clone()), |_| async {
            calls.fetch_add(1, Ordering::SeqCst);
            up_to_date()
        })
        .await;
        assert_eq!(run, CheckRun::Disabled);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(probes.load(Ordering::SeqCst), 0, "disabled ticks never probe disk");
        assert!(!state.exists(), "an off setting leaves no state behind");
    }

    #[test]
    fn auto_update_task_backoff_doubles_and_caps_at_six_hours() {
        let min = |m: u64| Duration::from_secs(m * 60);
        assert_eq!(backoff_after(1), min(15));
        assert_eq!(backoff_after(2), min(30));
        assert_eq!(backoff_after(3), min(60));
        assert_eq!(backoff_after(5), min(240));
        assert_eq!(backoff_after(6), AUTO_UPDATE_BACKOFF_MAX);
        assert_eq!(backoff_after(u32::MAX), AUTO_UPDATE_BACKOFF_MAX);
    }

    #[test]
    fn auto_update_task_due_rules_cover_interval_backoff_clock_skew_and_applied_history() {
        let now = 10 * ms(AUTO_UPDATE_CHECK_INTERVAL);
        let fresh = AutoUpdateState::default();
        assert!(check_due(&fresh, now), "never checked");
        let recent = AutoUpdateState { last_check_at_ms: now - 1000, ..fresh.clone() };
        assert!(!check_due(&recent, now), "checked a second ago");
        let old = AutoUpdateState { last_check_at_ms: now - ms(AUTO_UPDATE_CHECK_INTERVAL), ..fresh.clone() };
        assert!(check_due(&old, now), "a whole interval ago");
        let backing_off = AutoUpdateState { backoff_until_ms: now + 1, consecutive_failures: 1, ..fresh.clone() };
        assert!(!check_due(&backing_off, now));
        let retry = AutoUpdateState {
            last_check_at_ms: now - ms(backoff_after(1)),
            backoff_until_ms: now - 1,
            consecutive_failures: 1,
            ..fresh.clone()
        };
        assert!(check_due(&retry, now), "backoff over: retry before the 6 h interval");
        let skewed = AutoUpdateState {
            last_check_at_ms: now + 2 * ms(AUTO_UPDATE_CHECK_INTERVAL),
            backoff_until_ms: now + 2 * ms(AUTO_UPDATE_BACKOFF_MAX),
            ..fresh.clone()
        };
        assert!(check_due(&skewed, now), "timestamps from a clock that went back are ignored");
        let applied_recent = AutoUpdateState {
            last_check_at_ms: now - 1000,
            last_applied_version: Some("2.0.22".into()),
            ..fresh.clone()
        };
        assert!(!check_due(&applied_recent, now), "applied recently still obeys the 6 h interval");
        let applied_due = AutoUpdateState {
            last_check_at_ms: now - ms(AUTO_UPDATE_CHECK_INTERVAL),
            last_applied_version: Some("2.0.22".into()),
            ..fresh
        };
        assert!(check_due(&applied_due, now), "higher lastAppliedVersion does not stop future checks");
    }

    #[test]
    fn auto_update_task_two_pools_at_once_check_exactly_once() {
        let (_dir, p) = paths();
        let calls = Arc::new(AtomicUsize::new(0));
        let finished = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(5));
        let handles: Vec<_> = (0..5)
            .map(|_| {
                let (p, calls, finished, barrier) = (p.clone(), calls.clone(), finished.clone(), barrier.clone());
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                    barrier.wait();
                    let run = rt.block_on(check_once(&p, "2.0.21", |_| async {
                        calls.fetch_add(1, Ordering::SeqCst);
                        // The one check that runs stays in flight until the other four are done.
                        wait_until("the other four checks", || finished.load(Ordering::SeqCst) == 4).await;
                        up_to_date()
                    }));
                    finished.fetch_add(1, Ordering::SeqCst);
                    run
                })
            })
            .collect();
        let runs: Vec<CheckRun> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{runs:?}");
        assert_eq!(runs.iter().filter(|r| **r == CheckRun::UpToDate).count(), 1, "{runs:?}");
        assert!(runs.iter().all(|r| matches!(r, CheckRun::UpToDate | CheckRun::NotDue | CheckRun::LockBusy)));
        let saved = read_auto_update_state_at(&p.state);
        assert!(saved.last_check_at_ms > 0 && saved.consecutive_failures == 0 && saved.last_error.is_none());
    }

    #[tokio::test]
    async fn auto_update_task_failure_backs_off_redacts_and_keeps_unknown_fields() {
        let (_dir, p) = paths();
        let state = p.state.clone();
        std::fs::write(&state, r#"{"futureField":7}"#).unwrap();
        let fail = |_| async {
            Err(SelfUpdateError::new(UpdateFailureKind::Network, "HTTP 502 Authorization: Bearer abcdefghijklmnop"))
        };
        let before = now_ms();
        let run = check_once(&p, "2.0.21", fail).await;
        let CheckRun::Failed { error } = run else { panic!("{run:?}") };
        assert!(!error.contains("abcdefghijklmnop"), "{error}");
        let saved = read_auto_update_state_at(&state);
        assert_eq!(saved.consecutive_failures, 1);
        assert!(saved.backoff_until_ms >= before + ms(backoff_after(1)));
        assert_eq!(saved.last_error.as_deref(), Some(error.as_str()));
        assert_eq!(saved.extra.get("futureField"), Some(&serde_json::json!(7)));

        // Right after a failure: backing off, `perform` is not called.
        let run = check_once(&p, "2.0.21", |_| async { panic!("must not run") }).await;
        assert_eq!(run, CheckRun::NotDue);

        // Backoff elapsed: the retry runs and the next failure waits twice as long.
        let past = AutoUpdateState { last_check_at_ms: 1, backoff_until_ms: 1, ..saved };
        write_state(&state, &past).unwrap();
        let before = now_ms();
        assert!(matches!(check_once(&p, "2.0.21", fail).await, CheckRun::Failed { .. }));
        let saved = read_auto_update_state_at(&state);
        assert_eq!(saved.consecutive_failures, 2);
        assert!(saved.backoff_until_ms >= before + ms(backoff_after(2)));

        // Many failures: capped at 6 h. Success clears the failure trail.
        let mut capped = read_auto_update_state_at(&state);
        capped.consecutive_failures = 40;
        write_state(&state, &capped).unwrap();
        record_run(&state, &CheckRun::Failed { error: "x".into() }, 0).unwrap();
        assert_eq!(read_auto_update_state_at(&state).backoff_until_ms, ms(AUTO_UPDATE_BACKOFF_MAX));
        record_run(&state, &CheckRun::Applied { from: "2.0.21".into(), to: "2.0.22".into() }, 5).unwrap();
        let saved = read_auto_update_state_at(&state);
        assert_eq!((saved.consecutive_failures, saved.backoff_until_ms, saved.last_error), (0, 0, None));
        assert_eq!(saved.last_applied_version.as_deref(), Some("2.0.22"));
        assert_eq!(saved.extra.get("futureField"), Some(&serde_json::json!(7)));
    }

    /// GitHub-shaped loopback API that reports `tag` as the latest release; counts requests.
    async fn release_api(tag: String) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                counter.fetch_add(1, Ordering::SeqCst);
                let (status, body) = if req.starts_with(&format!("GET /repos/{RELEASE_REPO}/releases/latest ")) {
                    ("200 OK", serde_json::json!({ "tag_name": tag, "assets": [] }).to_string())
                } else {
                    ("404 Not Found", String::new())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (base, hits, task)
    }

    #[tokio::test]
    async fn auto_update_task_up_to_date_against_a_loopback_release_server() {
        let (dir, p) = paths();
        let work_root = dir.path().join("work");
        let (base, hits, server) = release_api(format!("v{CURRENT_VERSION}")).await;
        let config = ReleaseSourceConfig {
            repo: RELEASE_REPO.to_string(),
            api_base: base.clone(),
            web_base: base,
            public_keys: Vec::new(),
            allow_loopback_for_test: true,
        };
        let target = supported();
        let cancel = Arc::new(AtomicBool::new(false));
        let perform = |baseline: String| {
            let (config, target, cancel, work_root, marker) =
                (config.clone(), target.clone(), cancel.clone(), work_root.clone(), p.marker.clone());
            async move {
                perform_self_update_in(&config, &baseline, &target, false, &ignore_event, cancel, &work_root, &marker)
                    .await
            }
        };
        let run = check_once(&p, CURRENT_VERSION, perform).await;
        assert_eq!(run, CheckRun::UpToDate);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "one release lookup, nothing downloaded");
        let saved = read_auto_update_state_at(&p.state);
        assert!(saved.last_check_at_ms > 0 && saved.consecutive_failures == 0);
        assert!(!p.marker.exists() && !work_root.exists(), "nothing staged or announced");

        // Within the interval the next tick (any pool) does not ask again.
        let run = check_once(&p, CURRENT_VERSION, perform).await;
        assert_eq!(run, CheckRun::NotDue);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn auto_update_task_loopback_release_server_respects_disk_probe_baseline() {
        let (dir, p) = paths();
        let work_root = dir.path().join("work");
        let (base, hits, server) = release_api("v2.0.22".into()).await;
        let config = ReleaseSourceConfig {
            repo: RELEASE_REPO.to_string(),
            api_base: base.clone(),
            web_base: base,
            public_keys: Vec::new(),
            allow_loopback_for_test: true,
        };
        let target = supported();
        let cancel = Arc::new(AtomicBool::new(false));
        let probes = Arc::new(AtomicUsize::new(0));
        // Running build is 2.0.21, but disk already holds 2.0.22 (reported by the binary probe):
        // one release lookup sees 2.0.22 == 2.0.22 → UpToDate with zero downloads.
        let run = check_once_with_probe(
            &p,
            "2.0.21",
            None,
            probe_returning(Some("2.0.22"), probes.clone()),
            |baseline| {
                let (config, target, cancel, work_root, marker) =
                    (config.clone(), target.clone(), cancel.clone(), work_root.clone(), p.marker.clone());
                async move {
                    assert_eq!(baseline, "2.0.22");
                    perform_self_update_in(
                        &config,
                        &baseline,
                        &target,
                        false,
                        &ignore_event,
                        cancel,
                        &work_root,
                        &marker,
                    )
                    .await
                }
            },
        )
        .await;
        assert_eq!(run, CheckRun::UpToDate);
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "one release lookup, nothing downloaded");
        assert!(!p.marker.exists() && !work_root.exists(), "nothing staged or announced");

        // Next tick within the 6 h window skips without probing disk or hitting the server.
        let run = check_once_with_probe(
            &p,
            "2.0.21",
            None,
            probe_returning(Some("2.0.22"), probes.clone()),
            |_| async { panic!("must not run") },
        )
        .await;
        assert_eq!(run, CheckRun::NotDue);
        assert_eq!(probes.load(Ordering::SeqCst), 1, "NotDue ticks never probe disk");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn auto_update_task_installed_newer_by_gui_or_cli_is_not_reinstalled() {
        let (_dir, p) = paths();
        let fake_release = |latest: &'static str, seen: Arc<Mutex<Vec<String>>>| {
            move |baseline: String| {
                let seen = seen.clone();
                async move {
                    seen.lock().unwrap().push(baseline.clone());
                    if is_newer_version(&baseline, latest) {
                        Ok(SelfUpdateOutcome::Applied { from: baseline, to: latest.into(), replaced: vec![] })
                    } else {
                        Ok(SelfUpdateOutcome::UpToDate { current: baseline, latest: latest.into() })
                    }
                }
            }
        };

        // 1) Another pool / GUI / CLI updated disk to 2.0.22 (reported by the disk probe):
        //    latest == 2.0.22 → UpToDate (zero reinstalls); latest == 2.0.23 → Applied from 2.0.22.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let probes = Arc::new(AtomicUsize::new(0));
        let run = check_once_with_probe(
            &p,
            "2.0.21",
            None,
            probe_returning(Some("2.0.22"), probes.clone()),
            fake_release("2.0.22", seen.clone()),
        )
        .await;
        assert_eq!(run, CheckRun::UpToDate);
        assert_eq!(seen.lock().unwrap().as_slice(), &["2.0.22"]);
        assert_eq!(probes.load(Ordering::SeqCst), 1);

        // Immediately afterwards: NotDue, probe is not called.
        let run = check_once_with_probe(
            &p,
            "2.0.21",
            None,
            probe_returning(Some("2.0.22"), probes.clone()),
            |_| async { panic!("must not run") },
        )
        .await;
        assert_eq!(run, CheckRun::NotDue);
        assert_eq!(probes.load(Ordering::SeqCst), 1);

        // 6 h later with 2.0.23 published: upgrades from 2.0.22 → 2.0.23.
        expire_check_interval(&p.state);
        let run = check_once_with_probe(
            &p,
            "2.0.21",
            None,
            probe_returning(Some("2.0.22"), probes.clone()),
            fake_release("2.0.23", seen.clone()),
        )
        .await;
        assert_eq!(run, CheckRun::Applied { from: "2.0.22".into(), to: "2.0.23".into() });
        assert_eq!(seen.lock().unwrap().as_slice(), &["2.0.22", "2.0.22"]);

        // 2) Disk probe returns None: fall back to our applied marker for matching `replaced` entries.
        let bin_dir = p.launch_exe.parent().unwrap().to_string_lossy().to_string();
        for replaced in [vec![p.launch_exe.to_string_lossy().to_string()], vec![bin_dir], vec![]] {
            let _ = std::fs::remove_file(&p.state);
            mark_applied(&p, "2.0.22", replaced.clone());
            let case_seen = Arc::new(Mutex::new(Vec::new()));
            let run = check_once_with_probe(
                &p,
                "2.0.21",
                None,
                probe_returning(None, probes.clone()),
                fake_release("2.0.22", case_seen.clone()),
            )
            .await;
            assert_eq!(run, CheckRun::UpToDate, "marker fallback avoids reinstall for {replaced:?}");
            assert_eq!(case_seen.lock().unwrap().as_slice(), &["2.0.22"], "{replaced:?}");

            expire_check_interval(&p.state);
            let run = check_once_with_probe(
                &p,
                "2.0.21",
                None,
                probe_returning(None, probes.clone()),
                fake_release("2.0.23", case_seen.clone()),
            )
            .await;
            assert_eq!(run, CheckRun::Applied { from: "2.0.22".into(), to: "2.0.23".into() }, "{replaced:?}");
            assert_eq!(case_seen.lock().unwrap().as_slice(), &["2.0.22", "2.0.22"], "{replaced:?}");
        }

        // 3) Marker naming only another install does not raise the baseline.
        let _ = std::fs::remove_file(&p.state);
        mark_applied(&p, "2.0.22", vec!["/elsewhere/teamproxy".into()]);
        let other_seen = Arc::new(Mutex::new(Vec::new()));
        let run = check_once_with_probe(
            &p,
            "2.0.21",
            None,
            probe_returning(None, probes.clone()),
            fake_release("2.0.22", other_seen.clone()),
        )
        .await;
        assert_eq!(run, CheckRun::Applied { from: "2.0.21".into(), to: "2.0.22".into() });
        assert_eq!(other_seen.lock().unwrap().as_slice(), &["2.0.21"]);

        // 4) Disk probe returning Some("2.0.21") wins over a stale 2.0.22 marker.
        let _ = std::fs::remove_file(&p.state);
        mark_applied(&p, "2.0.22", vec![]);
        let disk_wins_seen = Arc::new(Mutex::new(Vec::new()));
        let run = check_once_with_probe(
            &p,
            "2.0.21",
            None,
            probe_returning(Some("2.0.21"), probes),
            fake_release("2.0.22", disk_wins_seen.clone()),
        )
        .await;
        assert_eq!(run, CheckRun::Applied { from: "2.0.21".into(), to: "2.0.22".into() });
        assert_eq!(disk_wins_seen.lock().unwrap().as_slice(), &["2.0.21"]);
    }

    /// How long the fake swap below takes (download + verify + replace on a busy machine): longer
    /// than any short guard. The clock is paused, so this costs no real time.
    const SLOW_SWAP: Duration = Duration::from_secs(6);

    #[tokio::test(start_paused = true)]
    async fn auto_update_task_keeps_checking_after_applied_and_only_installs_newer() {
        let (_dir, p) = paths();
        let latest = Arc::new(Mutex::new("2.0.22".to_string()));
        let baselines = Arc::new(Mutex::new(Vec::<String>::new()));
        let installs = Arc::new(AtomicUsize::new(0));
        let probes = Arc::new(AtomicUsize::new(0));
        let runs = Arc::new(Mutex::new(Vec::<CheckRun>::new()));

        let perform = {
            let (latest, baselines, installs) = (latest.clone(), baselines.clone(), installs.clone());
            move |baseline: String| {
                let (latest, baselines, installs) = (latest.clone(), baselines.clone(), installs.clone());
                async move {
                    baselines.lock().unwrap().push(baseline.clone());
                    let target_ver = latest.lock().unwrap().clone();
                    if is_newer_version(&baseline, &target_ver) {
                        tokio::time::sleep(SLOW_SWAP).await;
                        installs.fetch_add(1, Ordering::SeqCst);
                        Ok(SelfUpdateOutcome::Applied { from: baseline, to: target_ver, replaced: vec![] })
                    } else {
                        Ok(SelfUpdateOutcome::UpToDate { current: baseline, latest: target_ver })
                    }
                }
            }
        };

        let mut tick = 0usize;
        let state_path = p.state.clone();
        let on_tick = {
            let (latest, runs) = (latest.clone(), runs.clone());
            move |run: &CheckRun| {
                tick += 1;
                runs.lock().unwrap().push(run.clone());
                match tick {
                    // Tick 1: 2.0.21 → 2.0.22 Applied; loop must keep running.
                    1 => true,
                    // Tick 2: right after (< 6 h) → NotDue; advance past 6 h with latest still 2.0.22.
                    2 => {
                        expire_check_interval(&state_path);
                        true
                    }
                    // Tick 3: 6 h later, still 2.0.22 → UpToDate; advance 6 h and publish 2.0.23.
                    3 => {
                        expire_check_interval(&state_path);
                        *latest.lock().unwrap() = "2.0.23".into();
                        true
                    }
                    // Tick 4: 6 h later, 2.0.23 published → Applied; advance 6 h with latest still 2.0.23.
                    4 => {
                        expire_check_interval(&state_path);
                        true
                    }
                    // Tick 5: 6 h later, still 2.0.23 → UpToDate; stop the test loop.
                    _ => false,
                }
            }
        };

        within(
            "the loop continuing through two releases without reinstalling",
            run_auto_update_loop(
                PoolKind::Agy,
                &p,
                "2.0.21",
                || Duration::ZERO,
                probe_returning(None, probes.clone()),
                perform,
                on_tick,
            ),
        )
        .await;

        assert_eq!(
            runs.lock().unwrap().as_slice(),
            &[
                CheckRun::Applied { from: "2.0.21".into(), to: "2.0.22".into() },
                CheckRun::NotDue,
                CheckRun::UpToDate,
                CheckRun::Applied { from: "2.0.22".into(), to: "2.0.23".into() },
                CheckRun::UpToDate,
            ]
        );
        assert_eq!(baselines.lock().unwrap().as_slice(), &["2.0.21", "2.0.22", "2.0.22", "2.0.23"]);
        assert_eq!(installs.load(Ordering::SeqCst), 2, "each new release installed once");
        assert_eq!(probes.load(Ordering::SeqCst), 4, "NotDue tick never probes disk");
        assert_eq!(read_auto_update_state_at(&p.state).last_applied_version.as_deref(), Some("2.0.23"));
    }

    #[test]
    fn effective_target_installed_version_probes_disk_and_falls_back_to_matching_marker() {
        let (_dir, p) = paths();
        let app = p.launch_exe.parent().unwrap().join("TeamProxy.app");
        let target = SelfUpdateTarget::MacosAppBundle { app_bundle: app.clone(), arch: "arm64".into() };
        assert_eq!(
            target_version_probe_binary(&target),
            Some(app.join("Contents").join("MacOS").join("teamproxy"))
        );

        // Disk binary reports 2.0.40 while running GUI is 2.0.37 → baseline is 2.0.40.
        let seen = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
        let seen2 = seen.clone();
        let v = effective_target_installed_version(&target, &p.marker, "2.0.37", None, move |bin| {
            seen2.lock().unwrap().push(bin.to_path_buf());
            Some("2.0.40".into())
        });
        assert_eq!(v, "2.0.40");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[app.join("Contents").join("MacOS").join("teamproxy")]
        );

        // When disk probe returns None, matching applied marker supplies the baseline.
        mark_applied(&p, "2.0.39", vec![app.display().to_string()]);
        assert_eq!(
            effective_target_installed_version(&target, &p.marker, "2.0.37", None, |_| None),
            "2.0.39"
        );
        // When disk probe succeeds (2.0.38), disk is trusted over stale marker (2.0.39).
        assert_eq!(
            effective_target_installed_version(&target, &p.marker, "2.0.37", None, |_| Some("2.0.38".into())),
            "2.0.38"
        );
        // GUI-only Windows install (no CLI binary) still matches its applied marker.
        let win_dir = p.launch_exe.parent().unwrap().join("win");
        let win_gui_only = SelfUpdateTarget::WindowsDesktop {
            install_dir: win_dir.clone(),
            has_gui: true,
            has_cli: false,
            arch: "x64".into(),
        };
        assert_eq!(target_version_probe_binary(&win_gui_only), None);
        mark_applied(&p, "2.0.41", vec![win_dir.join("teamproxy-gui.exe").display().to_string()]);
        assert_eq!(
            effective_target_installed_version(&win_gui_only, &p.marker, "2.0.37", None, |_| {
                panic!("no cli binary to probe")
            }),
            "2.0.41"
        );
    }

    #[test]
    fn auto_update_state_file_is_written_with_private_0600_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("teamproxy-auto-update.json");
        write_state(&path, &AutoUpdateState::default()).unwrap();
        if let Some(mode) = teamproxy_platform::file_mode_bits(&path) {
            assert_eq!(mode, 0o600, "auto-update state file must be 0600");
        }
    }

    #[test]
    fn marker_installed_version_matches_windows_verbatim_and_case_differences() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("self-update-applied.json");
        teamproxy_core::auto_update::write_applied_marker_at(
            &marker,
            &teamproxy_core::auto_update::SelfUpdateAppliedMarker {
                from: "2.0.39".into(),
                to: "2.0.40".into(),
                applied_at_ms: 1,
                replaced: vec![r"C:\Users\Alice\AppData\Local\teamproxy".into()],
            },
        )
        .unwrap();
        let verbatim_exe = Path::new(r"\\?\c:\users\alice\appdata\local\teamproxy\teamproxy.exe");
        assert_eq!(
            marker_installed_version_at(&marker, Some(verbatim_exe)),
            Some("2.0.40".to_string()),
            "Windows verbatim launch_exe must still match non-verbatim marker replaced prefix"
        );
    }
}
