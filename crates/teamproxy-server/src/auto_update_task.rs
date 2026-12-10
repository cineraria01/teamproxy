//! Headless background self-update inside a pool server (v2.0.21, machine-wide single flight).
//!
//! Every pool server of a machine runs this loop, but only one of them talks to GitHub per
//! window: the shared state file (`teamproxy-auto-update.json`, under its config lock) is claimed
//! by writing `lastCheckAtMs` *before* the network call, so the other servers see a fresh check
//! and stay quiet. Failures back off exponentially (`backoffUntilMs`, at most 6 h).

use std::future::Future;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use teamproxy_core::auto_update::{
    auto_update_disabled_by_env, auto_update_prefs_path, auto_update_state_path, load_auto_update_enabled_at,
};
use teamproxy_core::config::{acquire_config_lock, redact_log_line, PoolKind};
use teamproxy_core::updater::{
    is_newer_version, perform_self_update, ReleaseSourceConfig, SelfUpdateOutcome, UpdateEvent, UpdateResult,
    CURRENT_VERSION,
};
use teamproxy_platform::SelfUpdateTarget;

use crate::lifecycle::{switch_idle_servers_after_update_except, ServerLaunch};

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
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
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
    teamproxy_platform::write_atomic_file(path, format!("{text}\n").as_bytes(), false)
}

fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Whether the headless loop runs at all: setting on, not disabled by the environment, and an
/// install the updater may replace (dev builds / temp folders / quarantine never start it).
pub fn should_start(enabled: bool, disabled_by_env: bool, target: &SelfUpdateTarget) -> bool {
    enabled && !disabled_by_env && !matches!(target, SelfUpdateTarget::Unsupported(_))
}

/// Wait before the next retry after `failures` consecutive failures (15 min, 30 min, … ≤ 6 h).
pub fn backoff_after(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    AUTO_UPDATE_BACKOFF_BASE.saturating_mul(1 << doublings).min(AUTO_UPDATE_BACKOFF_MAX)
}

/// Is a check due on this machine at `now_ms` for a process running `current_version`?
pub fn check_due(state: &AutoUpdateState, now_ms: i64, current_version: &str) -> bool {
    // This process still runs an older binary than the one already installed: it waits for its
    // own drain/restart instead of installing the same release again.
    if state.last_applied_version.as_deref().is_some_and(|v| is_newer_version(current_version, v)) {
        return false;
    }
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

/// Under the state lock: when a check is due, record `lastCheckAtMs = now` (so concurrent pool
/// servers stand down) and return `true`. `Err` = lock held elsewhere or I/O failure → skip.
fn claim_check(state_path: &Path, now_ms: i64, current_version: &str) -> Result<bool> {
    let _lock = acquire_config_lock(state_path, STATE_CLAIM_LOCK_TIMEOUT)?;
    let mut state = read_auto_update_state_at(state_path);
    if !check_due(&state, now_ms, current_version) {
        return Ok(false);
    }
    state.last_check_at_ms = now_ms;
    write_state(state_path, &state)?;
    Ok(true)
}

/// What one tick of the loop did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckRun {
    /// `autoUpdate` is off on disk (GUI switch or `self-update --auto off`).
    Disabled,
    /// Checked recently (by any pool server), backing off, or waiting for this process's drain.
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

/// One tick: re-read the setting, claim the machine-wide check, run `perform` (the real
/// [`perform_self_update`] in production, a fake in tests) and record the result.
pub async fn check_once<F, Fut>(prefs_path: &Path, state_path: &Path, current_version: &str, perform: F) -> CheckRun
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = UpdateResult<SelfUpdateOutcome>>,
{
    if !load_auto_update_enabled_at(prefs_path) {
        return CheckRun::Disabled;
    }
    let (path, current) = (state_path.to_path_buf(), current_version.to_string());
    match tokio::task::spawn_blocking(move || claim_check(&path, now_ms(), &current)).await {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => return CheckRun::NotDue,
        _ => return CheckRun::LockBusy,
    }
    let run = match perform().await {
        Ok(SelfUpdateOutcome::UpToDate { .. }) => CheckRun::UpToDate,
        Ok(SelfUpdateOutcome::Applied { from, to, .. }) => CheckRun::Applied { from, to },
        Err(e) => CheckRun::Failed { error: redact_log_line(&e.message) },
    };
    let (path, recorded) = (state_path.to_path_buf(), run.clone());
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

/// Start the periodic headless self-update check for this pool server, or `None` when it must
/// not run (auto-update off, `TEAMPROXY_DISABLE_AUTO_UPDATE`, unsupported/dev install).
pub fn spawn_headless_auto_update(pool: PoolKind) -> Option<tokio::task::JoinHandle<()>> {
    let prefs_path = auto_update_prefs_path();
    let target = teamproxy_platform::inspect_self_update_target();
    if !should_start(load_auto_update_enabled_at(&prefs_path), auto_update_disabled_by_env(), &target) {
        return None;
    }
    // Resolved before any swap: afterwards the running image's path may name the replaced file.
    let launch_exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let state_path = auto_update_state_path();
    Some(tokio::spawn(async move {
        let mut wait = jitter();
        loop {
            tokio::time::sleep(wait).await;
            wait = AUTO_UPDATE_POLL_INTERVAL + jitter();
            let config = ReleaseSourceConfig::resolve();
            let cancel = Arc::new(AtomicBool::new(false));
            let run = check_once(&prefs_path, &state_path, CURRENT_VERSION, || {
                perform_self_update(&config, CURRENT_VERSION, &target, false, &ignore_event, cancel)
            })
            .await;
            match run {
                CheckRun::Applied { from, to } => {
                    tracing::info!("자동 업데이트: v{from} → v{to} 설치 완료, 유휴 풀 서버를 새 버전으로 전환합니다");
                    let launch = ServerLaunch::new(launch_exe.clone());
                    for switch in switch_idle_servers_after_update_except(&launch, pool).await {
                        tracing::info!("{}", redact_log_line(&format!("자동 업데이트 서버 전환: {switch:?}")));
                    }
                    // This process now runs a replaced binary; it switches through its own idle
                    // drain and the new binary's servers take over the checks.
                    return;
                }
                CheckRun::Failed { error } => tracing::warn!("자동 업데이트 실패(백오프 후 재시도): {error}"),
                _ => {}
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    //! Temp files, fake `perform` closures and one loopback release server only: no GitHub, no
    //! real install, no pool port.
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use teamproxy_core::updater::RELEASE_REPO;
    use teamproxy_platform::{SelfUpdateError, UnsupportedInstallReason, UpdateFailureKind};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn supported() -> SelfUpdateTarget {
        SelfUpdateTarget::UnixCliBinary { bin_path: "/opt/tp/teamproxy".into(), arch: "arm64".into() }
    }

    fn up_to_date() -> UpdateResult<SelfUpdateOutcome> {
        Ok(SelfUpdateOutcome::UpToDate { current: "2.0.21".into(), latest: "2.0.21".into() })
    }

    fn paths() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let prefs = dir.path().join("teamproxy-gui.json");
        let state = dir.path().join("teamproxy-auto-update.json");
        (dir, prefs, state)
    }

    #[test]
    fn auto_update_task_starts_only_when_on_not_env_disabled_and_supported() {
        assert!(should_start(true, false, &supported()));
        assert!(!should_start(false, false, &supported()), "setting off");
        assert!(!should_start(true, true, &supported()), "TEAMPROXY_DISABLE_AUTO_UPDATE");
        assert!(!should_start(true, false, &SelfUpdateTarget::Unsupported(UnsupportedInstallReason::DevBuild)));
    }

    #[tokio::test]
    async fn auto_update_task_never_spawns_from_a_test_binary() {
        // The test binary is a dev build (Unsupported): no task, no network.
        assert!(spawn_headless_auto_update(PoolKind::Agy).is_none());
    }

    #[tokio::test]
    async fn auto_update_task_off_setting_skips_without_claiming() {
        let (_dir, prefs, state) = paths();
        teamproxy_core::auto_update::set_auto_update_enabled_at(&prefs, false).unwrap();
        let calls = AtomicUsize::new(0);
        let run = check_once(&prefs, &state, "2.0.21", || async {
            calls.fetch_add(1, Ordering::SeqCst);
            up_to_date()
        })
        .await;
        assert_eq!(run, CheckRun::Disabled);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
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
    fn auto_update_task_due_rules_cover_interval_backoff_clock_skew_and_stale_binary() {
        let now = 10 * ms(AUTO_UPDATE_CHECK_INTERVAL);
        let fresh = AutoUpdateState::default();
        assert!(check_due(&fresh, now, "2.0.21"), "never checked");
        let recent = AutoUpdateState { last_check_at_ms: now - 1000, ..fresh.clone() };
        assert!(!check_due(&recent, now, "2.0.21"), "checked a second ago");
        let old = AutoUpdateState { last_check_at_ms: now - ms(AUTO_UPDATE_CHECK_INTERVAL), ..fresh.clone() };
        assert!(check_due(&old, now, "2.0.21"), "a whole interval ago");
        let backing_off = AutoUpdateState { backoff_until_ms: now + 1, consecutive_failures: 1, ..fresh.clone() };
        assert!(!check_due(&backing_off, now, "2.0.21"));
        let retry = AutoUpdateState {
            last_check_at_ms: now - ms(backoff_after(1)),
            backoff_until_ms: now - 1,
            consecutive_failures: 1,
            ..fresh.clone()
        };
        assert!(check_due(&retry, now, "2.0.21"), "backoff over: retry before the 6 h interval");
        let skewed = AutoUpdateState {
            last_check_at_ms: now + 2 * ms(AUTO_UPDATE_CHECK_INTERVAL),
            backoff_until_ms: now + 2 * ms(AUTO_UPDATE_BACKOFF_MAX),
            ..fresh.clone()
        };
        assert!(check_due(&skewed, now, "2.0.21"), "timestamps from a clock that went back are ignored");
        let installed_newer = AutoUpdateState { last_applied_version: Some("2.0.22".into()), ..fresh.clone() };
        assert!(!check_due(&installed_newer, now, "2.0.21"), "an old process waits for its drain");
        assert!(check_due(&installed_newer, now, "2.0.22"), "the new binary checks normally");
    }

    #[test]
    fn auto_update_task_two_pools_at_once_check_exactly_once() {
        let (_dir, prefs, state) = paths();
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(5));
        let handles: Vec<_> = (0..5)
            .map(|_| {
                let (prefs, state, calls, barrier) = (prefs.clone(), state.clone(), calls.clone(), barrier.clone());
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                    barrier.wait();
                    rt.block_on(check_once(&prefs, &state, "2.0.21", || async {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        up_to_date()
                    }))
                })
            })
            .collect();
        let runs: Vec<CheckRun> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{runs:?}");
        assert_eq!(runs.iter().filter(|r| **r == CheckRun::UpToDate).count(), 1, "{runs:?}");
        assert!(runs.iter().all(|r| matches!(r, CheckRun::UpToDate | CheckRun::NotDue | CheckRun::LockBusy)));
        let saved = read_auto_update_state_at(&state);
        assert!(saved.last_check_at_ms > 0 && saved.consecutive_failures == 0 && saved.last_error.is_none());
    }

    #[tokio::test]
    async fn auto_update_task_failure_backs_off_redacts_and_keeps_unknown_fields() {
        let (_dir, prefs, state) = paths();
        std::fs::write(&state, r#"{"futureField":7}"#).unwrap();
        let fail = || async {
            Err(SelfUpdateError::new(UpdateFailureKind::Network, "HTTP 502 Authorization: Bearer abcdefghijklmnop"))
        };
        let before = now_ms();
        let run = check_once(&prefs, &state, "2.0.21", fail).await;
        let CheckRun::Failed { error } = run else { panic!("{run:?}") };
        assert!(!error.contains("abcdefghijklmnop"), "{error}");
        let saved = read_auto_update_state_at(&state);
        assert_eq!(saved.consecutive_failures, 1);
        assert!(saved.backoff_until_ms >= before + ms(backoff_after(1)));
        assert_eq!(saved.last_error.as_deref(), Some(error.as_str()));
        assert_eq!(saved.extra.get("futureField"), Some(&serde_json::json!(7)));

        // Right after a failure: backing off, `perform` is not called.
        let run = check_once(&prefs, &state, "2.0.21", || async { panic!("must not run") }).await;
        assert_eq!(run, CheckRun::NotDue);

        // Backoff elapsed: the retry runs and the next failure waits twice as long.
        let past = AutoUpdateState { last_check_at_ms: 1, backoff_until_ms: 1, ..saved };
        write_state(&state, &past).unwrap();
        let before = now_ms();
        assert!(matches!(check_once(&prefs, &state, "2.0.21", fail).await, CheckRun::Failed { .. }));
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
        let (_dir, prefs, state) = paths();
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
        let run = check_once(&prefs, &state, CURRENT_VERSION, || {
            perform_self_update(&config, CURRENT_VERSION, &target, false, &ignore_event, cancel.clone())
        })
        .await;
        assert_eq!(run, CheckRun::UpToDate);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "one release lookup, nothing downloaded");
        let saved = read_auto_update_state_at(&state);
        assert!(saved.last_check_at_ms > 0 && saved.consecutive_failures == 0);

        // Within the interval the next tick (any pool) does not ask again.
        let run = check_once(&prefs, &state, CURRENT_VERSION, || {
            perform_self_update(&config, CURRENT_VERSION, &target, false, &ignore_event, cancel.clone())
        })
        .await;
        assert_eq!(run, CheckRun::NotDue);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server.abort();
    }
}
