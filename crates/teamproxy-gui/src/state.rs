//! Elm-architecture application state, messages, pure transitions, and unit tests for TeamProxy GUI.

use crate::backend::{
    self, AccountCardVm, AlwaysOnOutcome, ByokActionOutcome, CliInstallResultVm,
    DashboardSnapshot, EgoCheckOutcome, ExternalCliScan, ExternalCliStatusVm,
    GeminiAccountsScanOutcome, GeminiMcpRegistration, GeminiMcpStatusVm, GeminiScanSetupOutcome,
    GeminiUsageRefreshOutcome, InstallViewState, LoginStreamEvent, PoolDetailSnapshot,
    PoolOverview, SelfUpdatePhase, SelfUpdateProgress, SharedByokViewState, APP_VERSION,
};
use crate::theme::AppThemeMode;
use crate::tray::{self, SystemTrayHandle, TrayCommand};
use iced::task::Handle as TaskHandle;
use iced::{window, Task};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use teamproxy_core::auto_update::{AutoUpdateDecision, AutoUpdateGate};
use teamproxy_core::config::{now_ms, redact_log_line, PoolKind};
use teamproxy_core::gemini_mcp::{AccountPublicView, RelaySessionState, RelayStatus};
use teamproxy_core::providers::gateway::GatewayPreset;
use teamproxy_core::updater::{
    failure_is_final, is_newer_version, unsupported_reason_message, SelfUpdateError, SelfUpdateOutcome,
    SelfUpdateTarget, UnsupportedInstallReason, UpdateInfo, UpdateStage,
};
use teamproxy_platform::open_browser;
use tokio::sync::oneshot;

/// The instant offline preview of `pool`: this machine's pool config and the shared BYOK file
/// its server checks (read, never created).
#[cfg(not(test))]
fn offline_detail(pool: PoolKind) -> PoolDetailSnapshot {
    let shared = backend::shared_byok_for_pool_readonly_in(&backend::gui_pool_configs(), pool);
    let cfg_path = backend::get_config_path(Some(pool));
    backend::build_instant_offline_detail_with(pool, &cfg_path, shared)
}

/// Unit tests build the preview from no config and no shared BYOK file, so they never read this
/// machine's pool configs or the shared BYOK file those name.
#[cfg(test)]
fn offline_detail(pool: PoolKind) -> PoolDetailSnapshot {
    let no_config = std::env::temp_dir()
        .join("teamproxy-gui-test-no-config")
        .join("absent.json");
    backend::build_instant_offline_detail_with(pool, &no_config, None)
}

pub const ACCOUNT_FORM_SCROLL: iced::widget::Id = iced::widget::Id::new("account-form-scroll");
pub const ACCOUNT_FIRST_FIELD: iced::widget::Id = iced::widget::Id::new("add-account-first-field");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavTab {
    Dashboard,
    Usage,
    Byok,
    Remote,
    Install,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddAccountTab {
    Browser,
    Import,
    ApiKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginFlowState {
    Idle,
    Waiting {
        auth_url: Option<String>,
        user_code: Option<String>,
        supports_manual_code: bool,
        status_text: String,
    },
    Error(String),
}

#[derive(Debug, Clone)]
pub struct AddAccountModalState {
    pub pool: PoolKind,
    pub tab: AddAccountTab,
    pub account_name: String,
    pub device_auth: bool,
    pub import_file: String,
    pub api_key: String,
    pub show_api_key: bool,
    pub manual_code_input: String,
    pub gateway_preset: GatewayPreset,
    pub gateway_url: String,
    pub gateway_model: String,
    pub flow: LoginFlowState,
    pub is_reauth: bool,
    /// "CLI 없이 계정만 먼저 등록하기": the user dismissed the recommended CLI preflight.
    pub cli_preflight_skipped: bool,
    /// Identity of the current modal attempt (open, login start, submit). Results carrying an
    /// older value belong to a closed/replaced modal and are ignored.
    pub seq: u64,
}

/// Default gateway preset a new Gateway modal starts with.
pub const DEFAULT_GATEWAY_PRESET: GatewayPreset = GatewayPreset::OpenRouter;

impl AddAccountModalState {
    /// `suggested_name` is the first unused name for the pool (for Gateway: for the default
    /// preset, see [`DEFAULT_GATEWAY_PRESET`]).
    pub fn new(pool: PoolKind, suggested_name: String, seq: u64) -> Self {
        let default_preset = DEFAULT_GATEWAY_PRESET;
        Self {
            pool,
            tab: AddAccountTab::Browser,
            account_name: suggested_name,
            device_auth: false,
            import_file: String::new(),
            api_key: String::new(),
            show_api_key: false,
            manual_code_input: String::new(),
            gateway_preset: default_preset,
            gateway_url: default_preset.default_base_url().to_string(),
            gateway_model: String::new(),
            flow: LoginFlowState::Idle,
            is_reauth: false,
            cli_preflight_skipped: false,
            seq,
        }
    }

    pub fn for_reauth(pool: PoolKind, existing_name: String, seq: u64) -> Self {
        let default_preset = DEFAULT_GATEWAY_PRESET;
        Self {
            pool,
            tab: AddAccountTab::Browser,
            account_name: existing_name,
            device_auth: false,
            import_file: String::new(),
            api_key: String::new(),
            show_api_key: false,
            manual_code_input: String::new(),
            gateway_preset: default_preset,
            gateway_url: default_preset.default_base_url().to_string(),
            gateway_model: String::new(),
            flow: LoginFlowState::Idle,
            is_reauth: true,
            cli_preflight_skipped: false,
            seq,
        }
    }

    /// The ③ API-key tab exists only for adding a new Claude account: other pools have no
    /// API-key accounts, and a re-authentication must replace an OAuth credential.
    pub fn api_key_tab_available(&self) -> bool {
        self.pool == PoolKind::Anthropic && !self.is_reauth
    }

    /// Re-authentication target (the locked account name), if this modal is a reauth.
    pub fn reauth_target(&self) -> Option<String> {
        self.is_reauth.then(|| self.account_name.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameAccountState {
    pub pool: PoolKind,
    pub account_id: String,
    pub original_name: String,
    pub draft: String,
    pub error: Option<String>,
    pub input_id: iced::widget::Id,
}

impl RenameAccountState {
    pub fn matches_card(&self, pool: PoolKind, acct: &AccountCardVm) -> bool {
        if self.pool != pool {
            return false;
        }
        if !self.account_id.is_empty() && !acct.id.is_empty() {
            self.account_id == acct.id
        } else {
            self.original_name == acct.name
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmAction {
    RemoveAccount {
        pool: PoolKind,
        n: usize,
        name: String,
    },
    RotateByokKey {
        pool: PoolKind,
    },
    RotateSharedByokKey,
    RotateRemoteToken {
        pool: PoolKind,
    },
    UninstallAll {
        purge: bool,
    },
}

/// One-click install progress of one pool's external CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliInstallProgress {
    Idle,
    /// `logs`: redacted lines copied from the install's shared buffer on each tick.
    Running { logs: Vec<String>, started_at_ms: u64 },
    Succeeded {
        bin_path: Option<String>,
        version: Option<String>,
        path_hint: Option<String>,
    },
    /// `error` and `logs` are redacted.
    Failed { error: String, logs: Vec<String> },
}

impl CliInstallProgress {
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }
}

/// Worst-case installer cancellation budget in `teamproxy-platform`: `INSTALLER_KILL_GRACE` (2 s)
/// + `INSTALLER_DRAIN_DEADLINE` (2 s).
const INSTALLER_STOP_BUDGET: std::time::Duration = std::time::Duration::from_secs(2 + 2);
/// Extra cleanup margin for scratch-dir removal after cancellation.
const QUIT_CLEANUP_HEADROOM: std::time::Duration = std::time::Duration::from_secs(1);

/// How long an exit waits for cancelled installs to stop and clean up:
/// runner SIGTERM→SIGKILL (2 s) + pipe drain (2 s) + post-cancel version probe (2 s) + margin (1 s).
pub const QUIT_INSTALL_GRACE: std::time::Duration = std::time::Duration::from_secs(
    INSTALLER_STOP_BUDGET.as_secs()
        + teamproxy_core::cli_tools::VERSION_PROBE_TIMEOUT.as_secs()
        + QUIT_CLEANUP_HEADROOM.as_secs(),
);

/// How long an exit waits for the running action (`busy_action`): the longest one server restart
/// takes — the old server's stop grace, its port, the replacement — plus the cleanup margin.
fn quit_action_grace() -> Duration {
    let waits = teamproxy_server::lifecycle::LifecycleTimeouts::default();
    waits.supervisor_drain_grace() + waits.stop + waits.supervisor_ready_timeout() + QUIT_CLEANUP_HEADROOM
}

/// Lines of install log a dashboard / modal preview shows.
pub const CLI_LOG_PREVIEW_LINES: usize = 4;
/// Lines of install log the Install tab's log viewer shows.
pub const CLI_LOG_VIEWER_LINES: usize = 25;

/// Name of the per-user GUI single-instance lock (shared by `main` and the update relaunch).
pub const GUI_INSTANCE_NAME: &str = "teamproxy-gui";
/// First automatic update check after start.
pub const UPDATE_FIRST_CHECK_DELAY: Duration = Duration::from_secs(5);
/// Automatic update checks repeat this long after the previous check.
pub const UPDATE_CHECK_INTERVAL_MS: i64 = 6 * 60 * 60 * 1000;
/// How often the schedule asks "is a check due?" while auto-update is on (no network unless due;
/// wall-clock based, so a check missed during sleep runs soon after wake-up).
pub const UPDATE_SCHEDULE_TICK: Duration = Duration::from_secs(10 * 60);
/// Progress poll while an update downloads / verifies / applies.
pub const UPDATE_PROGRESS_TICK: Duration = Duration::from_millis(250);

/// What a finished update check leads to (pure decision, see [`SelfUpdateUi::decide_after_check`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckDecision {
    UpToDate,
    /// A newer release exists but this install cannot take it in place.
    Unsupported,
    /// The newer release is the one that was refused for good before (signature, checksum,
    /// unsupported install): wait for a manual check or a newer release.
    Held,
    /// An automatic check finished after auto-update was turned off: show availability only,
    /// never start an automatic download or install.
    AutoDisabled,
    /// Download and apply it; `release_hold` clears a stored held version.
    Install { release_hold: bool },
}

/// The GUI side of TeamProxy's own updater (the engine lives in `teamproxy_core::updater`).
#[derive(Debug)]
pub struct SelfUpdateUi {
    /// `GuiPreferences::auto_update` as last read or written (see [`Self::follow_gate`]).
    pub auto_update: bool,
    /// The decision shared with the headless servers (setting file + environment + install);
    /// `None` until boot, so a bare state never reads this machine's settings.
    pub gate: Option<AutoUpdateGate>,
    /// `TEAMPROXY_DISABLE_AUTO_UPDATE` keeps this process from checking although the setting is on.
    pub env_blocked: bool,
    /// Only one writer at a time. OFF takes effect immediately, ON only after the write.
    pub pending_auto_update: Option<bool>,
    pub auto_update_error: Option<String>,
    /// `GuiPreferences::held_update_version`.
    pub held_version: Option<String>,
    /// Version already staged/applied on disk, preserved across later checks/downloads/errors
    /// until replaced by an even newer applied release.
    pub ready_version: Option<String>,
    pub stage: UpdateStage,
    /// "나중에": hide the ready banner for this session.
    pub deferred: bool,
    /// Install shape of the running copy (`None` until inspected at boot: no checks then).
    pub target: Option<SelfUpdateTarget>,
    /// Wall-clock start of the last check (automatic or manual).
    pub last_check_ms: Option<i64>,
    /// Id of the check / install whose result is awaited (older results are ignored).
    pub seq: u64,
    /// The running check was started by the automatic schedule (turning auto-update off
    /// invalidates its `seq` so a late check result can never trigger an automatic install).
    pub check_is_auto: bool,
    /// The running install was started by the automatic schedule (turning auto-update off
    /// cancels it; a manual one keeps going).
    pub install_is_auto: bool,
    pub progress: Arc<SelfUpdateProgress>,
    pub cancel: Option<Arc<AtomicBool>>,
    /// "지금 재시작하여 적용" is running (no second restart, no new checks).
    pub restarting: bool,
}

impl Default for SelfUpdateUi {
    fn default() -> Self {
        Self {
            auto_update: true,
            gate: None,
            env_blocked: false,
            pending_auto_update: None,
            auto_update_error: None,
            held_version: None,
            ready_version: None,
            stage: UpdateStage::Idle,
            deferred: false,
            target: None,
            last_check_ms: None,
            seq: 0,
            check_is_auto: false,
            install_is_auto: false,
            progress: Arc::new(SelfUpdateProgress::default()),
            cancel: None,
            restarting: false,
        }
    }
}

impl SelfUpdateUi {
    /// Downloading, verifying or applying.
    pub fn is_installing(&self) -> bool {
        matches!(
            self.stage,
            UpdateStage::Downloading { .. } | UpdateStage::Verifying { .. } | UpdateStage::Applying { .. }
        )
    }

    /// A check or an install is in flight.
    pub fn is_busy(&self) -> bool {
        matches!(self.stage, UpdateStage::Checking) || self.is_installing()
    }

    pub fn ready_version(&self) -> Option<&str> {
        match &self.stage {
            UpdateStage::Ready { version } => Some(version),
            _ => self.ready_version.as_deref(),
        }
    }

    /// Version for the top "새 버전이 준비되었습니다" banner (hidden after "나중에" or while a
    /// newer release is being downloaded / verified / applied on disk).
    pub fn banner_version(&self) -> Option<&str> {
        if self.deferred || self.is_installing() {
            None
        } else {
            self.ready_version()
        }
    }

    /// Version used as the comparison baseline for update checks and installs: the already-ready
    /// version on disk when newer than the running copy, otherwise `APP_VERSION`.
    pub fn effective_version(&self) -> &str {
        effective_version_for(APP_VERSION, self.ready_version())
    }

    /// Record a disk-installed version that is newer than the running build (and any previously
    /// recorded ready version) so UI transitions treat it as ready to apply on restart.
    fn record_ready_on_disk(&mut self, version: &str) {
        if is_newer_version(APP_VERSION, version)
            && self
                .ready_version
                .as_deref()
                .is_none_or(|ready| is_newer_version(ready, version))
        {
            self.ready_version = Some(version.to_string());
            self.deferred = false;
        }
    }

    fn target_supported(&self) -> bool {
        self.target
            .as_ref()
            .is_some_and(|t| !matches!(t, SelfUpdateTarget::Unsupported(_)))
    }

    /// Take over what the gate says right now: the switch follows a setting another process
    /// changed (CLI, a server), and switching off stops automatic work under way. Returns whether
    /// the setting was just switched on. Our own write in flight wins until it is saved, so a
    /// switch the user just pressed never jumps back.
    ///
    /// Reads one small local file on the spot: the answer must be the current one at the moment
    /// a check or a download starts, not that of an earlier background read.
    pub fn follow_gate(&mut self) -> bool {
        if self.pending_auto_update.is_some() {
            return false;
        }
        let Some(decision) = self.gate.as_ref().map(AutoUpdateGate::decide) else {
            return false;
        };
        self.env_blocked = decision == AutoUpdateDecision::DisabledByEnv;
        let on = decision != AutoUpdateDecision::Off;
        if on == self.auto_update {
            return false;
        }
        self.auto_update = on;
        self.auto_update_error = None;
        if !on {
            self.stop_automatic_work();
        }
        on
    }

    /// Off means no automatic update work at all; a check or an install the user started keeps
    /// going.
    fn stop_automatic_work(&mut self) {
        if matches!(self.stage, UpdateStage::Checking) && self.check_is_auto {
            // Invalidate an in-flight automatic check so its late result can never
            // trigger an automatic download or install.
            self.seq = self.seq.saturating_add(1);
            self.check_is_auto = false;
            self.stage = match self.ready_version.clone() {
                Some(version) => UpdateStage::Ready { version },
                None => UpdateStage::Idle,
            };
        }
        if self.install_is_auto {
            if let Some(flag) = &self.cancel {
                flag.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Setting on and not blocked by the environment, as of the last [`Self::follow_gate`].
    fn automatic_allowed(&self) -> bool {
        self.auto_update && !self.env_blocked
    }

    /// Is an automatic check due at `now_ms`? Never with auto-update off (zero automatic network
    /// requests), for an install that cannot update in place, or while busy / restarting; otherwise
    /// the first check, then one every 6 hours (including while an earlier update is already ready,
    /// so a newer release is still discovered).
    pub fn auto_check_due(&self, now_ms: i64) -> bool {
        self.automatic_allowed()
            && self.target_supported()
            && !self.is_busy()
            && !self.restarting
            && self
                .last_check_ms
                .is_none_or(|last| now_ms.saturating_sub(last) >= UPDATE_CHECK_INTERVAL_MS)
    }

    /// Hold rule: a version refused for good is not retried automatically; a manual check or a
    /// newer release releases the hold. Automatic checks never install when auto-update is off.
    /// Already-ready versions (and anything older) are never downloaded again.
    pub fn decide_after_check(&self, info: &UpdateInfo, manual: bool) -> UpdateCheckDecision {
        if !info.update_available {
            return UpdateCheckDecision::UpToDate;
        }
        if self.ready_version().is_some_and(|ready| !is_newer_version(ready, &info.latest)) {
            return UpdateCheckDecision::UpToDate;
        }
        if !info.supported {
            return UpdateCheckDecision::Unsupported;
        }
        if !manual && !self.automatic_allowed() {
            return UpdateCheckDecision::AutoDisabled;
        }
        let held = self.held_version.as_deref();
        if !manual && held.is_some_and(|h| same_version(h, &info.latest)) {
            return UpdateCheckDecision::Held;
        }
        UpdateCheckDecision::Install { release_hold: held.is_some() }
    }

    /// Copy the engine's shared progress into the stage.
    pub fn poll_progress(&mut self) {
        let version = match &self.stage {
            UpdateStage::Downloading { version, .. }
            | UpdateStage::Verifying { version }
            | UpdateStage::Applying { version } => version.clone(),
            _ => return,
        };
        let (phase, received, total) = self.progress.snapshot();
        self.stage = match phase {
            SelfUpdatePhase::Downloading => UpdateStage::Downloading { version, received, total },
            SelfUpdatePhase::Verifying => UpdateStage::Verifying { version },
            SelfUpdatePhase::Applying => UpdateStage::Applying { version },
        };
    }

    /// One-line status for the sidebar / install-tab cards.
    pub fn status_line(&self) -> String {
        match &self.stage {
            UpdateStage::Idle => "확인 전".to_string(),
            UpdateStage::Checking => "확인 중...".to_string(),
            UpdateStage::UpToDate { .. } => "최신 버전".to_string(),
            UpdateStage::Available { version } => {
                if self.held_version.as_deref().is_some_and(|h| same_version(h, version)) {
                    format!("v{} 자동 설치 보류 · [확인]으로 다시 시도", plain_version(version))
                } else {
                    format!("v{} 사용 가능", plain_version(version))
                }
            }
            UpdateStage::Downloading { version, received, total } => {
                let v = plain_version(version);
                match total {
                    Some(t) if *t > 0 => {
                        format!("v{v} 다운로드 {}%", received.saturating_mul(100) / t)
                    }
                    _ => format!("v{v} 다운로드 {:.1} MB", *received as f64 / 1_048_576.0),
                }
            }
            UpdateStage::Verifying { version } => format!("v{} 검증 중...", plain_version(version)),
            UpdateStage::Applying { version } => format!("v{} 적용 중...", plain_version(version)),
            UpdateStage::Ready { version } => format!("v{} 준비됨", plain_version(version)),
            UpdateStage::Failed { message, .. } => format!("실패: {message}"),
            UpdateStage::Unsupported { message, .. } => message.clone(),
        }
    }
}

/// Save one preference change in the background (read → change → save); a failure is a toast.
fn persist_prefs(change: impl FnOnce(&mut backend::GuiPreferences) + Send + 'static) -> Task<Message> {
    Task::perform(backend::persist_gui_preferences(change), Message::UpdatePrefsSaved)
}

/// Higher of the running version and an already-ready version on disk.
pub fn effective_version_for<'a>(current: &'a str, ready: Option<&'a str>) -> &'a str {
    match ready {
        Some(ready) if is_newer_version(current, ready) => ready,
        _ => current,
    }
}

/// `2.0.20` from `v2.0.20` / `2.0.20`.
pub fn plain_version(version: &str) -> &str {
    let v = version.trim();
    v.strip_prefix('v').unwrap_or(v)
}

fn same_version(a: &str, b: &str) -> bool {
    plain_version(a) == plain_version(b)
}

/// Notice shown on a running pool's sidebar card and dashboard header when `/teamproxy/status`
/// reports a newer binary waiting on disk (`pendingUpgrade`). Hidden when stopped or absent.
pub fn pending_upgrade_notice(running: bool, pending_upgrade: Option<&str>) -> Option<String> {
    if !running {
        return None;
    }
    let ver = pending_upgrade.map(plain_version).filter(|v| !v.is_empty())?;
    Some(format!("새 판 v{ver} 대기 · 재시작 필요"))
}

/// The one-time notice after "지금 재시작하여 적용": shown when the stored previous version
/// differs from the running one.
pub fn update_completed_notice(previous: Option<&str>, current: &str) -> Option<String> {
    let previous = previous.map(plain_version).filter(|p| !p.is_empty())?;
    let current = plain_version(current);
    if previous == current {
        return None;
    }
    Some(format!("TeamProxy가 v{current}로 업데이트되었습니다 (이전 v{previous})"))
}

/// Release the single-instance lock so the relaunched GUI becomes the primary instance. Only the
/// last `Arc` really drops the guard; if another holder exists the slot is restored and `false`
/// returned (relaunching then would only re-activate this process).
pub fn release_instance_guard<T>(slot: &mut Option<Arc<T>>) -> bool {
    match slot.take() {
        None => true,
        Some(guard) => match Arc::try_unwrap(guard) {
            Ok(guard) => {
                drop(guard);
                true
            }
            Err(shared) => {
                *slot = Some(shared);
                false
            }
        },
    }
}

/// What the add-account modal shows (and allows) about the pool's external CLI before login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginPreflight {
    /// Gateway, CLI already installed, or not detected yet: no preflight card.
    NotNeeded,
    /// Install first is suggested; logging in without the CLI is allowed.
    Recommended { can_skip: bool },
    /// The user chose "CLI 없이 계정만 먼저 등록하기" (a recommended CLI only).
    Skipped,
    /// The browser / CLI login cannot start without the CLI (Agy without a custom OAuth client,
    /// Codex); importing an existing login still works.
    Required,
    /// The CLI is being installed; `blocks_login` while a required CLI is still missing.
    Installing { blocks_login: bool },
    /// Installed from this app just now; login can proceed.
    JustInstalled { version: Option<String> },
}

impl LoginPreflight {
    /// Whether the OAuth / browser login may start.
    pub fn login_allowed(&self) -> bool {
        !matches!(self, Self::Required | Self::Installing { blocks_login: true })
    }
}

/// The dashboard shows the "CLI not installed" onboarding card for the selected pool only when it
/// has an external CLI that was detected as missing (never for Gateway, an installed CLI, or
/// before the first detection finished).
pub fn should_show_onboarding_banner(
    pool: PoolKind,
    vm: Option<&ExternalCliStatusVm>,
    _progress: &CliInstallProgress,
) -> bool {
    pool != PoolKind::Gateway && vm.is_some_and(|v| v.pool == pool && !v.installed)
}

/// The login modal's preflight state for `pool`.
/// `agy_custom_oauth`: the Agy config carries its own OAuth client, so its login does not need
/// the binary (recommended instead of required).
pub fn login_preflight(
    pool: PoolKind,
    vm: Option<&ExternalCliStatusVm>,
    progress: &CliInstallProgress,
    skipped: bool,
    agy_custom_oauth: bool,
) -> LoginPreflight {
    let Some(vm) = vm.filter(|v| pool != PoolKind::Gateway && v.pool == pool) else {
        return LoginPreflight::NotNeeded;
    };
    if vm.installed {
        return match progress {
            CliInstallProgress::Succeeded { version, .. } => LoginPreflight::JustInstalled {
                version: version.clone().or_else(|| vm.version.clone()),
            },
            _ => LoginPreflight::NotNeeded,
        };
    }
    // The same rule the CLI `login` preflight uses (Agy without a custom OAuth client, Codex whose
    // login is `codex login` itself); credential import never needs the binary.
    let required =
        teamproxy_core::cli_tools::oauth_login_blocked_without_cli(pool, agy_custom_oauth).is_some();
    if progress.is_running() {
        return LoginPreflight::Installing {
            blocks_login: required,
        };
    }
    if required {
        LoginPreflight::Required
    } else if skipped {
        LoginPreflight::Skipped
    } else {
        LoginPreflight::Recommended { can_skip: true }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub message: String,
    pub is_error: bool,
    pub created_at_ms: i64,
}

/// "EGO 연결 확인" on the Google screen's Gemini web MCP card (separate from registration).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum EgoCheckState {
    #[default]
    NotChecked,
    Checking,
    Done(EgoCheckOutcome),
}

/// The card's running 등록 / 해제.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeminiRegAction {
    Register,
    Unregister,
}

/// The card's running 중계 설치 / 중계 해제.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeminiRelayAction {
    Install,
    Uninstall,
}

/// "EGO에서 계정 찾기" scan state on the Gemini web MCP card.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum GeminiAccountsScanState {
    #[default]
    Idle,
    Scanning,
    Done {
        ready: usize,
        needs_login: usize,
        failed: usize,
        setup: Option<GeminiScanSetupOutcome>,
    },
    Unavailable(String),
    Failed(String),
}

/// "사용량 새로고침" state on the Gemini web MCP card.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum GeminiUsageRefreshState {
    #[default]
    Idle,
    Refreshing,
    Done {
        total: usize,
        updated: usize,
        failed: usize,
    },
    Unavailable(String),
    Failed(String),
}

/// Google screen "Gemini 웹 MCP" card. Selecting the Google pool only reads the registration,
/// saved accounts registry, EGO install lookup, and relay status (never writes, never starts EGO);
/// writes, EGO check, account scan, and relay install/uninstall run only from buttons.
#[derive(Debug, Clone, Default)]
pub struct GeminiMcpUi {
    /// `None` until the first read finishes.
    pub registration: Option<GeminiMcpRegistration>,
    /// `None` until a read, check, or scan said whether EGO is installed.
    pub ego_installed: Option<bool>,
    pub ego: EgoCheckState,
    pub reading: bool,
    pub action: Option<GeminiRegAction>,
    /// Id of the latest registration read/write issued (also bumped when a scan, account edit,
    /// or relay action supersedes an in-flight read); an older result is dropped.
    pub seq: u64,
    /// `None` until the first read or scan finishes.
    pub accounts: Option<Result<Vec<AccountPublicView>, String>>,
    pub accounts_scan: GeminiAccountsScanState,
    pub usage_refresh: GeminiUsageRefreshState,
    /// Account enable/priority edit in flight (prevents stacked clicks).
    pub account_busy: bool,
    /// `None` until the first read or relay action finishes.
    pub relay: Option<RelayStatus>,
    pub relay_action: Option<GeminiRelayAction>,
    /// `None` until the first read or always-relay toggle finishes.
    pub relay_default: Option<RelaySessionState>,
    /// Global always-relay toggle write in flight (prevents stacked clicks).
    pub relay_default_busy: bool,
    /// Monotonic generation bumped on every local always-relay write start/finish so a
    /// periodic read started before a write cannot overwrite the newer written value.
    pub relay_default_gen: u64,
    /// Periodic `gemini-relay-default.json` read currently in flight (prevents stacked reads
    /// and lets tests observe TickRefresh scheduling directly).
    pub relay_default_sync_in_flight: bool,
}

impl GeminiMcpUi {
    /// Starts a read unless one or a write is running; returns its id.
    pub fn begin_read(&mut self) -> Option<u64> {
        if self.reading || self.action.is_some() {
            return None;
        }
        self.reading = true;
        self.seq += 1;
        Some(self.seq)
    }

    fn is_usage_refreshing(&self) -> bool {
        matches!(self.usage_refresh, GeminiUsageRefreshState::Refreshing)
    }

    /// Clears stale "EGO unavailable" states once any status lookup, check, scan, or usage
    /// refresh confirms that EGO is installed.
    fn clear_ego_unavailable(&mut self) {
        if matches!(self.ego, EgoCheckState::Done(EgoCheckOutcome::Unavailable(_))) {
            self.ego = EgoCheckState::NotChecked;
        }
        if matches!(self.accounts_scan, GeminiAccountsScanState::Unavailable(_)) {
            self.accounts_scan = GeminiAccountsScanState::Idle;
        }
        if matches!(self.usage_refresh, GeminiUsageRefreshState::Unavailable(_)) {
            self.usage_refresh = GeminiUsageRefreshState::Idle;
        }
    }

    pub fn apply_status(&mut self, seq: u64, status: GeminiMcpStatusVm) {
        if seq != self.seq {
            return;
        }
        self.reading = false;
        let scanning = matches!(self.accounts_scan, GeminiAccountsScanState::Scanning);
        let refreshing = self.is_usage_refreshing();
        if !scanning {
            self.registration = Some(status.registration);
        }
        // A positive path lookup confirms EGO is installed and clears stale unavailable states;
        // otherwise a finished check, scan, or usage refresh knows better than a negative lookup
        // until the next check/scan/refresh.
        if status.ego_installed {
            self.ego_installed = Some(true);
            self.clear_ego_unavailable();
        } else if !matches!(self.ego, EgoCheckState::Done(_))
            && !matches!(
                self.accounts_scan,
                GeminiAccountsScanState::Done { .. } | GeminiAccountsScanState::Unavailable(_)
            )
            && !matches!(
                self.usage_refresh,
                GeminiUsageRefreshState::Done { .. } | GeminiUsageRefreshState::Unavailable(_)
            )
        {
            self.ego_installed = Some(false);
        }
        if !self.account_busy && !scanning && !refreshing {
            self.accounts = Some(status.accounts);
        }
        if self.relay_action.is_none() && !scanning {
            self.relay = Some(status.relay);
        }
        if !self.relay_default_busy {
            self.relay_default = Some(status.relay_default);
        }
    }

    /// Starts 등록/해제 unless one or an EGO account scan runs (a running read is superseded);
    /// returns its id.
    pub fn begin_action(&mut self, action: GeminiRegAction) -> Option<u64> {
        if self.action.is_some()
            || matches!(self.accounts_scan, GeminiAccountsScanState::Scanning)
        {
            return None;
        }
        self.reading = false;
        self.action = Some(action);
        self.seq += 1;
        Some(self.seq)
    }

    /// Applies a write's result: `Ok` = the state read back after the write, `Err` = nothing
    /// changed (shown as a toast, the last read stays). Returns the action it finished.
    pub fn apply_action(&mut self, seq: u64, result: &GeminiMcpRegistration) -> Option<GeminiRegAction> {
        if seq != self.seq {
            return None;
        }
        let action = self.action.take();
        if result.is_ok() {
            self.registration = Some(result.clone());
        }
        action
    }

    /// Starts the EGO check unless it, an account scan, or a usage refresh runs (only the button
    /// calls this).
    pub fn begin_check(&mut self) -> bool {
        if self.ego == EgoCheckState::Checking
            || matches!(self.accounts_scan, GeminiAccountsScanState::Scanning)
            || self.is_usage_refreshing()
        {
            return false;
        }
        self.ego = EgoCheckState::Checking;
        true
    }

    pub fn apply_check(&mut self, outcome: EgoCheckOutcome) {
        let installed = !matches!(outcome, EgoCheckOutcome::Unavailable(_));
        self.ego_installed = Some(installed);
        if installed {
            self.clear_ego_unavailable();
        }
        self.ego = EgoCheckState::Done(outcome);
    }

    /// Supersedes an in-flight status read so its older snapshot cannot overwrite a newer
    /// scan, account edit, or relay result. Only advances `seq` while `self.reading` is true
    /// (which guarantees `self.action.is_none()`), so an in-flight registration write is never
    /// invalidated.
    fn invalidate_pending_read(&mut self) {
        if self.reading {
            self.reading = false;
            self.seq += 1;
        }
    }

    /// True when either `registration` or `relay` has not yet been populated (e.g. an initial
    /// status read was superseded by a user action before returning), so the card should
    /// retrigger `gemini_mcp_read_task()` once the action finishes.
    pub fn needs_status_read(&self) -> bool {
        self.registration.is_none() || self.relay.is_none()
    }

    /// Starts an EGO multi-profile scan unless a scan, usage refresh, EGO check, account edit,
    /// MCP registration write, or relay install/uninstall runs (only the button calls this).
    /// Supersedes any in-flight status read.
    pub fn begin_scan(&mut self) -> bool {
        if matches!(self.accounts_scan, GeminiAccountsScanState::Scanning)
            || self.ego == EgoCheckState::Checking
            || self.is_usage_refreshing()
            || self.account_busy
            || self.action.is_some()
            || self.relay_action.is_some()
        {
            return false;
        }
        self.invalidate_pending_read();
        self.accounts_scan = GeminiAccountsScanState::Scanning;
        true
    }

    pub fn apply_scan(&mut self, outcome: GeminiAccountsScanOutcome) {
        self.invalidate_pending_read();
        match outcome {
            GeminiAccountsScanOutcome::Done {
                accounts,
                ready,
                needs_login,
                failed,
                registration,
                relay,
                setup,
            } => {
                self.ego_installed = Some(true);
                self.clear_ego_unavailable();
                self.accounts = Some(Ok(accounts));
                self.accounts_scan = GeminiAccountsScanState::Done {
                    ready,
                    needs_login,
                    failed,
                    setup,
                };
                if let Some(reg) = registration {
                    if self.action.is_none() {
                        self.registration = Some(reg);
                    }
                }
                if let Some(st) = relay {
                    if self.relay_action.is_none() {
                        self.relay = Some(*st);
                    }
                }
            }
            GeminiAccountsScanOutcome::Unavailable(msg) => {
                self.ego_installed = Some(false);
                self.accounts_scan = GeminiAccountsScanState::Unavailable(msg);
            }
            GeminiAccountsScanOutcome::Failed(msg) => {
                self.accounts_scan = GeminiAccountsScanState::Failed(msg);
            }
        }
    }

    /// Starts a live usage refresh unless one, an EGO check, an account scan, an account edit,
    /// or an MCP registration write runs (only the button calls this). Supersedes any in-flight
    /// status read.
    pub fn begin_usage_refresh(&mut self) -> bool {
        if self.is_usage_refreshing()
            || self.ego == EgoCheckState::Checking
            || matches!(self.accounts_scan, GeminiAccountsScanState::Scanning)
            || self.account_busy
            || self.action.is_some()
        {
            return false;
        }
        self.invalidate_pending_read();
        self.usage_refresh = GeminiUsageRefreshState::Refreshing;
        true
    }

    pub fn apply_usage_refresh(&mut self, outcome: GeminiUsageRefreshOutcome) {
        self.invalidate_pending_read();
        match outcome {
            GeminiUsageRefreshOutcome::Done {
                accounts,
                total,
                updated,
                failed,
            } => {
                self.ego_installed = Some(true);
                self.clear_ego_unavailable();
                self.accounts = Some(Ok(accounts));
                self.usage_refresh = GeminiUsageRefreshState::Done {
                    total,
                    updated,
                    failed,
                };
            }
            GeminiUsageRefreshOutcome::Unavailable(msg) => {
                self.ego_installed = Some(false);
                self.usage_refresh = GeminiUsageRefreshState::Unavailable(msg);
            }
            GeminiUsageRefreshOutcome::Failed(msg) => {
                self.usage_refresh = GeminiUsageRefreshState::Failed(msg);
            }
        }
    }

    /// Starts an account enable/priority edit unless one, a scan, or a usage refresh is already
    /// running. Supersedes any in-flight status read.
    pub fn begin_account_edit(&mut self) -> bool {
        if self.account_busy
            || matches!(self.accounts_scan, GeminiAccountsScanState::Scanning)
            || self.is_usage_refreshing()
        {
            return false;
        }
        self.invalidate_pending_read();
        self.account_busy = true;
        true
    }

    /// Applies an account edit result: `Ok` updates `accounts`, `Err` keeps the last known list.
    /// Supersedes any in-flight status read so an older snapshot cannot overwrite the result.
    pub fn apply_account_edit(&mut self, result: &Result<Vec<AccountPublicView>, String>) {
        self.account_busy = false;
        self.invalidate_pending_read();
        if let Ok(accounts) = result {
            self.accounts = Some(Ok(accounts.clone()));
        }
    }

    /// Starts 중계 설치 / 중계 해제 unless one or an EGO account scan is already running.
    /// Supersedes any in-flight status read.
    pub fn begin_relay_action(&mut self, action: GeminiRelayAction) -> bool {
        if self.relay_action.is_some()
            || matches!(self.accounts_scan, GeminiAccountsScanState::Scanning)
        {
            return false;
        }
        self.invalidate_pending_read();
        self.relay_action = Some(action);
        true
    }

    /// Applies a relay install/uninstall result: `Ok` updates `relay`, `Err` keeps the last known
    /// state. Returns the action it finished. Supersedes any in-flight status read.
    pub fn apply_relay_action(
        &mut self,
        result: &Result<RelayStatus, String>,
    ) -> Option<GeminiRelayAction> {
        let action = self.relay_action.take()?;
        self.invalidate_pending_read();
        if let Ok(status) = result {
            self.relay = Some(status.clone());
        }
        Some(action)
    }

    /// Starts a global always-relay toggle unless one is already running.
    /// Supersedes any in-flight status read and bumps `relay_default_gen` so any earlier
    /// periodic read is ignored when it arrives.
    pub fn begin_relay_default_edit(&mut self) -> bool {
        if self.relay_default_busy {
            return false;
        }
        self.invalidate_pending_read();
        self.relay_default_busy = true;
        self.relay_default_gen += 1;
        true
    }

    /// Applies a global always-relay toggle result: `Ok` updates `relay_default`, `Err` keeps the
    /// last known state. Supersedes any in-flight status read and bumps `relay_default_gen` so an
    /// older periodic read cannot overwrite the result.
    pub fn apply_relay_default_edit(&mut self, result: &Result<RelaySessionState, String>) {
        self.relay_default_busy = false;
        self.relay_default_gen += 1;
        self.invalidate_pending_read();
        if let Ok(state) = result {
            self.relay_default = Some(state.clone());
        }
    }

    /// Starts a periodic `gemini-relay-default.json` sync unless a local write or another sync
    /// is already running; returns the generation token to check on arrival.
    pub fn begin_relay_default_sync(&mut self) -> Option<u64> {
        if self.relay_default_busy || self.relay_default_sync_in_flight {
            return None;
        }
        self.relay_default_sync_in_flight = true;
        Some(self.relay_default_gen)
    }

    /// Applies a periodic `gemini-relay-default.json` read if no local write started or finished
    /// since `gen` was issued and no write is currently in flight.
    pub fn apply_relay_default_sync(&mut self, gen: u64, state: RelaySessionState) -> bool {
        self.relay_default_sync_in_flight = false;
        if self.relay_default_busy || gen != self.relay_default_gen {
            return false;
        }
        self.relay_default = Some(state);
        true
    }
}

/// UI state of the Codex screen's "ChatGPT Dot 연동" card and system tray check item.
#[derive(Debug, Clone)]
pub struct CodexDotUi {
    pub status: Option<teamproxy_server::dot_adapter::DotStatusSnapshot>,
    pub cached_enabled: bool,
    pub reading: bool,
    pub saving: bool,
    pub probing_ego: bool,
    pub show_advanced_tunnel: bool,
    pub transport_input: teamproxy_core::dot_bridge::DotTransportMode,
    pub seq: u64,
    pub sync_in_flight: bool,
    pub tunnel_id_input: String,
    pub tunnel_id_dirty: bool,
    pub org_id_input: String,
    pub org_id_dirty: bool,
    pub api_key_input: String,
    pub model_input: String,
    pub model_dirty: bool,
    pub effort_input: String,
    pub effort_dirty: bool,
}

impl Default for CodexDotUi {
    fn default() -> Self {
        Self {
            status: None,
            cached_enabled: false,
            reading: false,
            saving: false,
            probing_ego: false,
            show_advanced_tunnel: false,
            transport_input: teamproxy_core::dot_bridge::DotTransportMode::Ego,
            seq: 0,
            sync_in_flight: false,
            tunnel_id_input: String::new(),
            tunnel_id_dirty: false,
            org_id_input: String::new(),
            org_id_dirty: false,
            api_key_input: String::new(),
            model_input: teamproxy_core::dot_bridge::DEFAULT_DOT_MODEL.to_string(),
            model_dirty: false,
            effort_input: teamproxy_core::dot_bridge::DEFAULT_DOT_EFFORT.to_string(),
            effort_dirty: false,
        }
    }
}

impl CodexDotUi {
    pub fn is_enabled(&self) -> bool {
        self.status
            .as_ref()
            .map_or(self.cached_enabled, |s| s.enabled)
    }

    pub fn selected_transport(&self) -> teamproxy_core::dot_bridge::DotTransportMode {
        self.transport_input
    }

    pub fn selected_model(&self) -> &str {
        if self.model_input.is_empty() {
            teamproxy_core::dot_bridge::DEFAULT_DOT_MODEL
        } else {
            self.model_input.as_str()
        }
    }

    pub fn selected_effort(&self) -> &str {
        if self.effort_input.is_empty() {
            teamproxy_core::dot_bridge::DEFAULT_DOT_EFFORT
        } else {
            self.effort_input.as_str()
        }
    }

    pub fn begin_read(&mut self) -> Option<u64> {
        if self.reading || self.saving || self.probing_ego {
            return None;
        }
        self.seq = self.seq.saturating_add(1);
        self.reading = true;
        Some(self.seq)
    }

    pub fn apply_status(&mut self, seq: u64, snap: teamproxy_server::dot_adapter::DotStatusSnapshot) {
        if seq != self.seq {
            return;
        }
        self.reading = false;
        self.install_snapshot(snap, false);
    }

    pub fn install_snapshot(
        &mut self,
        snap: teamproxy_server::dot_adapter::DotStatusSnapshot,
        clear_clean_edits: bool,
    ) {
        self.cached_enabled = snap.enabled;
        self.transport_input = snap.transport;
        if snap.transport == teamproxy_core::dot_bridge::DotTransportMode::Tunnel {
            self.show_advanced_tunnel = true;
        }
        if clear_clean_edits || !self.tunnel_id_dirty {
            self.tunnel_id_input = snap.tunnel_id.clone().unwrap_or_default();
            self.tunnel_id_dirty = false;
        }
        if clear_clean_edits || !self.org_id_dirty {
            self.org_id_input = snap.organization_id.clone().unwrap_or_default();
            self.org_id_dirty = false;
        }
        if clear_clean_edits || !self.model_dirty {
            self.model_input = snap.default_dot_model.clone();
            self.model_dirty = false;
        }
        if clear_clean_edits || !self.effort_dirty {
            self.effort_input = snap.default_dot_effort_clamped();
            self.effort_dirty = false;
        }
        if clear_clean_edits {
            self.api_key_input.clear();
        }
        self.status = Some(snap);
    }
}

trait DotSnapshotEffortExt {
    fn default_dot_effort_clamped(&self) -> String;
}

impl DotSnapshotEffortExt for teamproxy_server::dot_adapter::DotStatusSnapshot {
    fn default_dot_effort_clamped(&self) -> String {
        teamproxy_core::dot_bridge::clamp_dot_effort(
            &self.default_dot_model,
            Some(&self.default_effort),
            teamproxy_core::dot_bridge::DEFAULT_DOT_EFFORT,
        )
    }
}

#[derive(Debug, Clone)]
pub enum Message {
    // Lifecycle & polling & tray
    TickRefresh,
    /// Full 6-pool snapshot; `seq` orders it against other fetches so a slow, older response
    /// never overwrites newer data.
    SnapshotLoaded {
        seq: u64,
        snap: Box<DashboardSnapshot>,
    },
    SelectedPoolLoaded {
        seq: u64,
        overview: Box<PoolOverview>,
        detail: Box<PoolDetailSnapshot>,
    },
    RefreshInstallStatus,
    InstallStatusLoaded(u64, Result<Box<InstallViewState>, String>),
    FontLoaded(Result<(), iced::font::Error>),
    WindowOpened(window::Id),
    WindowCloseRequested(window::Id),
    TrayEvent(TrayCommand),
    QuitApp,
    /// Quit was requested while installs ran: their cancel grace is over, exit now.
    ExitAfterInstallCancel,
    ToggleAlwaysOn(bool),
    AlwaysOnFinished(bool, Result<AlwaysOnOutcome, String>),

    // Gateway add modal controls
    SelectGatewayPreset(GatewayPreset),
    GatewayUrlChanged(String),
    GatewayModelChanged(String),
    SubmitGatewayAccount,

    // Navigation & appearance
    SelectPool(PoolKind),
    SelectNav(NavTab),
    ToggleTheme,

    // Server lifecycle
    StartServer,
    StopServer,
    RestartServer,
    ReloadPool,

    // Account controls
    UseAccount(usize, String),
    UseAuto,
    ToggleAccountEnabled(usize, String, bool),
    MovePriorityUp(usize, String),
    MovePriorityDown(usize, String),
    ClearPriority(usize, String),
    RequestRemoveAccount(usize, String),
    OpenReauthModal(String),
    StartRenameAccount {
        account_id: String,
        current_name: String,
    },
    RenameAccountDraftChanged(String),
    CommitRenameAccount,
    CancelRenameAccount,

    // Add account / login modal
    OpenAddAccountModal,
    CloseAddAccountModal,
    SetAddAccountTab(AddAccountTab),
    AddModalNameChanged(String),
    AddModalDeviceAuthToggled(bool),
    AddModalImportFileChanged(String),
    AddModalApiKeyChanged(String),
    AddModalToggleShowApiKey,
    AddModalManualCodeChanged(String),
    StartBrowserLogin,
    SubmitManualAuthCode,
    /// Login/import/API-key/gateway progress for the modal attempt `seq` (see
    /// [`AddAccountModalState::seq`]).
    LoginEvent(u64, LoginStreamEvent),
    SubmitImportAccount,
    SubmitApiKeyAccount,

    // BYOK controls
    ByokEnableAuto,
    ByokEnableFinished(PoolKind, Result<ByokActionOutcome, String>),
    ByokDisable,
    RequestByokRotate,
    ToggleShowByokKey,
    ToggleByokAllowLocal(bool),
    ToggleShowSharedByokKey,
    RequestSharedByokRotate,
    SharedByokUserChanged(String),
    SharedByokPasswordChanged(String),
    SubmitSharedByokAuth,
    ClearSharedByokAuth,
    /// This computer's shared BYOK switch (`teamproxy-byok.json` `enabled`).
    ToggleSharedByokEnabled(bool),
    /// Only an auth save/clear owns the draft, at the revision it submitted.
    SharedByokActionFinished(Option<u64>, String, Result<SharedByokViewState, String>),

    // Remote controls
    ToggleRemoteEnabled(bool),
    RequestRemoteRotateToken,
    ToggleShowRemoteToken,
    RemoteAllowLoginChanged(String),
    SubmitRemoteAllowLogin,
    /// Result of [`Message::SubmitRemoteAllowLogin`] for `pool`: only a saved login clears the
    /// field, and only while that pool is still selected.
    RemoteAllowLoginFinished(PoolKind, u64, Result<String, String>),
    RemoveRemoteAllowLogin(String),
    RemoteClientUrlChanged(String),
    RemoteClientTokenChanged(String),
    SubmitRemoteClientConnect,
    /// Result of [`Message::SubmitRemoteClientConnect`] for `pool`: only a successful connect
    /// clears the typed token, and only while that pool is still selected.
    RemoteClientConnectFinished(PoolKind, u64, Result<String, String>),
    DisconnectRemoteClient,

    // Google screen "Gemini 웹 MCP" card
    /// Read `seq` of the registration + EGO install lookup + saved accounts + relay status finished.
    GeminiMcpStatusLoaded(u64, Box<GeminiMcpStatusVm>),
    /// "등록 새로고침": read the registration/accounts/relay again (read only).
    GeminiMcpRecheck,
    GeminiMcpRegister,
    GeminiMcpUnregister,
    GeminiMcpActionFinished(u64, GeminiMcpRegistration),
    GeminiEgoCheck,
    GeminiEgoCheckFinished(EgoCheckOutcome),
    GeminiOpenEgoInstall,
    GeminiAccountsScan,
    GeminiAccountsScanFinished(GeminiAccountsScanOutcome),
    GeminiUsageRefresh,
    GeminiUsageRefreshFinished(GeminiUsageRefreshOutcome),
    GeminiAccountToggle(String, bool),
    GeminiAccountMove(String, usize),
    GeminiAccountEditFinished(Result<Vec<AccountPublicView>, String>),
    GeminiRelayInstall,
    GeminiRelayUninstall,
    GeminiRelayActionFinished(Result<RelayStatus, String>),
    GeminiRelayDefaultToggle(bool),
    GeminiRelayDefaultFinished(Result<RelaySessionState, String>),
    /// Lightweight periodic sync of `gemini-relay-default.json` into both card & tray checkmark;
    /// carries the `relay_default_gen` active when the read began so stale reads are dropped.
    GeminiRelayDefaultSynced(u64, RelaySessionState),
    /// Tray menu "Gemini 웹 중계" toggle finished with saved default state and latest plugin status.
    TrayGeminiRelayToggleFinished(Result<RelaySessionState, String>, RelayStatus),

    // Install / CLI controls
    ToggleInstallWithService(bool),
    RunInstall,
    RequestUninstall(bool),

    // External AI CLI (claude · codex · agy · grok · cursor-agent) one-click install
    /// Re-detect the five CLIs ("상태 새로고침").
    RefreshExternalClis,
    /// Detection pass `seq` finished (see [`AppState::external_cli_seq`]).
    ExternalClisLoaded(u64, Box<ExternalCliScan>),
    /// One-click install (or reinstall/update) of a pool's CLI; ignored while one runs for it.
    StartCliInstall(PoolKind),
    CancelCliInstall(PoolKind),
    /// Copy every running install's shared log buffer into its progress (short tick, only while
    /// an install runs).
    CliInstallLogTick,
    CliInstallFinished(PoolKind, Result<Box<CliInstallResultVm>, String>),
    /// Login modal: "CLI 없이 계정만 먼저 등록하기".
    SetCliPreflightSkipped(bool),

    // TeamProxy self-update
    /// Automatic schedule: run a check when one is due (see [`SelfUpdateUi::auto_check_due`]).
    UpdateScheduleTick,
    /// "[확인]" / "[업데이트 확인]": check now (also releases a held version).
    CheckForUpdate,
    UpdateCheckFinished {
        seq: u64,
        manual: bool,
        result: Result<Box<UpdateInfo>, SelfUpdateError>,
    },
    UpdateProgressTick,
    CancelUpdate,
    UpdateInstallFinished {
        seq: u64,
        version: String,
        result: Result<Box<SelfUpdateOutcome>, SelfUpdateError>,
    },
    ToggleAutoUpdate(bool),
    AutoUpdateSaved(Result<(), String>),
    /// "[나중에]": hide the ready banner for this session.
    DeferUpdate,
    /// "[지금 재시작하여 적용]".
    RestartForUpdate,
    /// The restart's "previous version" was saved so the relaunched GUI can show the one-time
    /// update notice.
    UpdateRestartPrepared {
        saved: Result<(), String>,
    },
    UpdatePrefsSaved(Result<(), String>),

    // Modals, keyboard navigation, clipboard, browser, toasts
    /// `Esc`: when `captured` (from a focused `text_input`), only cancels inline rename; when
    /// uncaptured, closes the topmost modal, cancels inline rename, or clears keyboard focus.
    EscapePressed { captured: bool },
    FocusNextWidget,
    FocusPrevWidget,
    /// `F2` (`require_focus: false`) or `Enter`/`Space` (`require_focus: true`) to open inline
    /// rename using only the keyboard.
    ActivateRenameShortcut { require_focus: bool },
    ConfirmModalProceed,
    ConfirmModalCancel,
    CopyText(String, String),
    OpenUrl(String),
    ActionFinished(Result<String, String>),
    /// Result of the background `--minimized` pool autostart; does not own `busy_action`.
    AutostartPoolsFinished(Result<String, String>),
    DismissToast,

    // Codex ChatGPT Dot bridge controls
    CodexDotRefresh,
    CodexDotStatusLoaded(u64, Box<teamproxy_server::dot_adapter::DotStatusSnapshot>),
    CodexDotEnabledSynced(bool),
    CodexDotToggle(bool),
    CodexDotProbeEgo,
    CodexDotProbeFinished(Result<teamproxy_server::dot_adapter::DotStatusSnapshot, String>),
    CodexDotToggleAdvanced,
    CodexDotTransportSelected(teamproxy_core::dot_bridge::DotTransportMode),
    CodexDotTunnelIdChanged(String),
    CodexDotOrgIdChanged(String),
    CodexDotApiKeyChanged(String),
    CodexDotModelSelected(String),
    CodexDotEffortSelected(String),
    CodexDotSaveConfig,
    CodexDotClearApiKey,
    CodexDotRestartTunnel,
    CodexDotResetOwner,
    CodexDotWriteFinished(Result<teamproxy_server::dot_adapter::DotStatusSnapshot, String>, &'static str),
}

pub struct AppState {
    pub theme_mode: AppThemeMode,
    pub selected_pool: PoolKind,
    pub nav_tab: NavTab,
    pub overviews: Vec<PoolOverview>,
    pub detail: PoolDetailSnapshot,
    pub detail_cache: HashMap<PoolKind, PoolDetailSnapshot>,
    /// Monotonic id of the most recently issued snapshot fetch (fast or full).
    pub selected_seq: u64,
    /// Per pool: fetch id of the data currently shown (overview + detail/cache). Older
    /// responses for that pool are dropped.
    pub pool_data_seq: HashMap<PoolKind, u64>,
    /// Fetch id that last set `shared_byok` (snapshots issued before an action are ignored).
    pub shared_byok_seq: u64,
    pub refresh_in_flight: bool,
    /// Fetch id of the periodic refresh currently in flight.
    pub refresh_seq: u64,
    pub install: InstallViewState,
    install_seq: u64,
    pub install_loading: bool,
    pub install_error: Option<String>,
    pub busy_action: Option<String>,
    pub toast: Option<Toast>,
    pub show_byok_key: bool,
    pub shared_byok: SharedByokViewState,
    pub show_shared_byok_key: bool,
    pub shared_auth_user_input: String,
    /// The user is editing the Basic Auth username; periodic snapshots must not overwrite it
    /// (not even when the field was cleared to retype it).
    pub shared_auth_user_dirty: bool,
    pub shared_auth_pass_input: String,
    shared_auth_revision: u64,
    pub show_remote_token: bool,
    /// Tailscale login being typed for the remote-sharing allow list.
    pub remote_allow_login_input: String,
    remote_login_revision: u64,
    pub remote_client_url_input: String,
    pub remote_client_token_input: String,
    remote_token_revision: u64,
    pub install_with_service: bool,
    pub always_on: bool,
    pub start_minimized: bool,
    pub window_id: Option<window::Id>,
    pub window_hidden: bool,
    pub tray: Option<SystemTrayHandle>,
    pub tray_initialized: bool,
    pub instance_guard: Option<Arc<teamproxy_platform::SingleInstanceGuard>>,
    pub add_modal: Option<AddAccountModalState>,
    /// Last issued modal attempt id (see [`AddAccountModalState::seq`]).
    pub modal_seq: u64,
    /// `busy_action` was set by an add-account modal submission (so only that modal's close or
    /// result may clear it, never another running action's indicator).
    pub modal_busy_owned: bool,
    pub confirm_modal: Option<ConfirmAction>,
    /// Inline account-rename editor (`Option` structurally limits editing to one card at a time).
    pub rename_edit: Option<RenameAccountState>,
    /// Keyboard-focused account key (`id` if non-empty, else `name`) for `Tab` + `Enter`/`F2` rename.
    pub rename_focus_key: Option<String>,
    pub active_login_handle: Option<TaskHandle>,
    pub manual_code_tx: Option<Arc<Mutex<Option<oneshot::Sender<String>>>>>,
    /// Detected external CLIs per pool (empty until the first detection finishes).
    pub external_clis: HashMap<PoolKind, ExternalCliStatusVm>,
    /// A detection pass is running (the refresh button is disabled meanwhile).
    pub external_cli_scan_in_flight: bool,
    /// The TeamAgy config carries its own OAuth client (Agy login then only recommends the CLI).
    pub agy_custom_oauth: bool,
    /// One-click install progress per pool (absent = idle).
    pub cli_install: HashMap<PoolKind, CliInstallProgress>,
    /// Cancel flag of the running install per pool.
    pub cli_install_cancel: HashMap<PoolKind, Arc<AtomicBool>>,
    /// Log buffer the running install of a pool appends to (copied into the progress on a tick).
    pub cli_install_logs: HashMap<PoolKind, Arc<Mutex<Vec<String>>>>,
    /// Last issued external-CLI status update id (detection pass or install result).
    pub external_cli_seq: u64,
    /// Per pool: id of the status update shown; an older detection pass never overwrites it.
    pub external_cli_pool_seq: HashMap<PoolKind, u64>,
    /// First normal start on this machine: the next CLI detection installs the missing
    /// Claude Code / Codex / agy CLIs once.
    pub cli_auto_install_pending: bool,
    /// Remaining first-start auto-install pools waiting their turn on the shared install lock.
    pub cli_auto_install_queue: std::collections::VecDeque<PoolKind>,
    /// The app is exiting and waits for cancelled installs to clean up (no new install starts).
    pub quitting: bool,
    /// The runtime was told to exit.
    pub exit_sent: bool,
    /// The login autostart of the pools (`--minimized`) is still starting them.
    pub autostart_running: bool,
    /// TeamProxy's own updater (banner, sidebar card, install-tab card).
    pub self_update: SelfUpdateUi,
    /// Google screen "Gemini 웹 MCP" card.
    pub gemini_mcp: GeminiMcpUi,
    /// Codex screen "ChatGPT Dot 연동" card.
    pub codex_dot: CodexDotUi,
}

impl AppState {
    pub fn initial() -> Self {
        let selected_pool = PoolKind::Anthropic;
        let overviews = PoolKind::ALL
            .iter()
            .map(|&pool| PoolOverview {
                pool,
                port: pool.default_port(),
                running: false,
                usable: 0,
                total: 0,
                active_account: None,
                manual_account: None,
                pending_upgrade: None,
                config_error: None,
                usage: Default::default(),
            })
            .collect();
        Self {
            theme_mode: AppThemeMode::Dark,
            selected_pool,
            nav_tab: NavTab::Dashboard,
            overviews,
            detail: PoolDetailSnapshot::empty(selected_pool),
            detail_cache: HashMap::new(),
            selected_seq: 0,
            pool_data_seq: HashMap::new(),
            shared_byok_seq: 0,
            refresh_in_flight: false,
            refresh_seq: 0,
            install: InstallViewState::default(),
            install_seq: 0,
            install_loading: false,
            install_error: None,
            busy_action: None,
            toast: None,
            show_byok_key: false,
            shared_byok: SharedByokViewState::default(),
            show_shared_byok_key: false,
            shared_auth_user_input: String::new(),
            shared_auth_user_dirty: false,
            shared_auth_pass_input: String::new(),
            shared_auth_revision: 0,
            show_remote_token: false,
            remote_allow_login_input: String::new(),
            remote_login_revision: 0,
            remote_client_url_input: String::new(),
            remote_client_token_input: String::new(),
            remote_token_revision: 0,
            install_with_service: true,
            always_on: false,
            start_minimized: false,
            window_id: None,
            window_hidden: false,
            tray: None,
            tray_initialized: false,
            instance_guard: None,
            add_modal: None,
            modal_seq: 0,
            modal_busy_owned: false,
            confirm_modal: None,
            rename_edit: None,
            rename_focus_key: None,
            active_login_handle: None,
            manual_code_tx: None,
            external_clis: HashMap::new(),
            external_cli_scan_in_flight: false,
            agy_custom_oauth: false,
            cli_install: HashMap::new(),
            cli_install_cancel: HashMap::new(),
            cli_install_logs: HashMap::new(),
            external_cli_seq: 0,
            external_cli_pool_seq: HashMap::new(),
            cli_auto_install_pending: false,
            cli_auto_install_queue: std::collections::VecDeque::new(),
            quitting: false,
            exit_sent: false,
            autostart_running: false,
            self_update: SelfUpdateUi::default(),
            gemini_mcp: GeminiMcpUi::default(),
            codex_dot: CodexDotUi::default(),
        }
    }

    pub fn boot(
        cjk_font_bytes: Option<Vec<u8>>,
        start_minimized: bool,
        instance_guard: Option<Arc<teamproxy_platform::SingleInstanceGuard>>,
    ) -> (Self, Task<Message>) {
        let mut state = Self::initial();
        // Checked before anything below can write the prefs file or a pool config.
        let first_launch = backend::is_first_gui_launch();
        let prefs = backend::load_gui_preferences();
        // The OS autostart registration (synced into `prefs`) is the truth for Always-On.
        state.always_on = prefs.always_on;
        state.start_minimized = start_minimized;
        state.instance_guard = instance_guard;
        let pool = state.selected_pool;
        state.detail = offline_detail(pool);
        state.shared_byok = backend::load_shared_byok_view_state();
        state.sync_shared_auth_user_input();
        // Fast-path selected pool arrives in ~2–45ms; full 6-pool overview & OS install status
        // run independently in parallel without blocking the active dashboard view.
        let fast_task = state.fast_snapshot_task();
        let fetch_task = state.periodic_snapshot_task();
        let install_task = state.install_status_task();
        // External CLIs are detected once here (then after an install / a manual refresh only).
        let cli_task = state.external_cli_scan_task();
        let mut tasks = vec![fast_task, fetch_task, install_task, cli_task];
        if let Some(bytes) = cjk_font_bytes {
            tasks.push(iced::font::load(bytes).map(Message::FontLoaded));
        }
        if start_minimized {
            state.autostart_running = true;
            tasks.push(Task::perform(
                backend::autostart_active_pool_servers(),
                Message::AutostartPoolsFinished,
            ));
        }
        let target = teamproxy_platform::inspect_self_update_target();
        let gate = AutoUpdateGate::for_this_process(target.clone());
        state.self_update.gate = Some(gate.clone());
        tasks.push(Task::future(backend::announce_update_checker(gate)).discard());
        tasks.push(state.boot_self_update(&prefs, target));
        tasks.push(state.arm_cli_auto_install(first_launch));
        (state, Task::batch(tasks))
    }

    /// First normal (not `--minimized` autostart) start: install the missing CLIs once the
    /// detection at start reports them.
    fn arm_cli_auto_install(&mut self, first_launch: bool) -> Task<Message> {
        if self.start_minimized || !first_launch {
            return Task::none();
        }
        self.cli_auto_install_pending = true;
        // Creating the prefs file makes every later start (even after a crash) not "first".
        persist_prefs(|_| {})
    }

    /// After a detection: if armed, queue the one-time install of each missing Claude Code /
    /// Codex / agy CLI sequentially (so they never contend on the shared inter-process install
    /// lock; one failing never stops the others). Never logs in.
    fn start_pending_cli_auto_install(&mut self) -> Task<Message> {
        if !std::mem::take(&mut self.cli_auto_install_pending) {
            return Task::none();
        }
        let pools: Vec<PoolKind> = teamproxy_core::cli_tools::AUTO_INSTALL_POOLS
            .into_iter()
            .filter(|pool| {
                self.external_clis.get(pool).is_some_and(|vm| {
                    teamproxy_core::cli_tools::wants_auto_install(*pool, vm.bin_path.is_some())
                })
            })
            .collect();
        if pools.is_empty() {
            return Task::none();
        }
        self.push_toast(
            "Claude Code·Codex·agy 중 없는 CLI를 공식 설치기로 설치합니다. 로그인은 설치 뒤 직접 해 주세요.",
            false,
        );
        self.cli_auto_install_queue.extend(pools);
        self.start_next_queued_cli_install()
    }

    fn start_next_queued_cli_install(&mut self) -> Task<Message> {
        if self.quitting || self.self_update.restarting || self.any_cli_install_running() {
            return Task::none();
        }
        while let Some(pool) = self.cli_auto_install_queue.pop_front() {
            if !self.cli_progress(pool).is_running() {
                let task = self.start_cli_install(pool);
                if self.cli_progress(pool).is_running() {
                    return task;
                }
            }
        }
        Task::none()
    }

    /// Self-update part of the start: clean leftovers of the last swap, show the one-time
    /// "업데이트되었습니다" notice, and (auto-update on only) schedule the first check.
    fn boot_self_update(&mut self, prefs: &backend::GuiPreferences, target: SelfUpdateTarget) -> Task<Message> {
        self.self_update.auto_update = prefs.auto_update;
        self.self_update.held_version = prefs.held_update_version.clone();
        if let SelfUpdateTarget::Unsupported(reason) = &target {
            self.self_update.stage = UpdateStage::Unsupported {
                reason: *reason,
                message: unsupported_reason_message(*reason).to_string(),
            };
        }
        self.self_update.target = Some(target);
        let mut tasks = vec![Task::future(backend::cleanup_self_update_leftovers()).discard()];
        if prefs.pending_updated_from.is_some() {
            if let Some(notice) = update_completed_notice(
                prefs.pending_updated_from.as_deref(),
                APP_VERSION,
            ) {
                self.push_toast(notice, false);
            }
            tasks.push(persist_prefs(|p| {
                p.pending_updated_from = None;
            }));
        }
        if self.self_update.auto_update {
            tasks.push(Task::perform(
                async { tokio::time::sleep(UPDATE_FIRST_CHECK_DELAY).await },
                |_| Message::UpdateScheduleTick,
            ));
        }
        Task::batch(tasks)
    }

    /// The only start of an automatic check: asks the shared gate first, then the 6-hour schedule.
    fn start_automatic_check(&mut self) -> Task<Message> {
        self.self_update.follow_gate();
        if self.self_update.auto_check_due(now_ms()) {
            self.start_update_check(false)
        } else {
            Task::none()
        }
    }

    /// Start an update check (`manual`: the user pressed a check button).
    fn start_update_check(&mut self, manual: bool) -> Task<Message> {
        let su = &mut self.self_update;
        if self.quitting || su.restarting || su.is_busy() {
            return Task::none();
        }
        if let UpdateStage::Ready { version } = &su.stage {
            su.ready_version = Some(version.clone());
        }
        if manual && su.ready_version().is_some() {
            su.deferred = false;
        }
        let Some(target) = su.target.clone() else {
            return Task::none();
        };
        let baseline = su.effective_version().to_string();
        su.seq = su.seq.saturating_add(1);
        su.check_is_auto = !manual;
        su.last_check_ms = Some(now_ms());
        su.stage = UpdateStage::Checking;
        let seq = su.seq;
        Task::perform(backend::check_self_update(target, baseline), move |res| {
            Message::UpdateCheckFinished {
                seq,
                manual,
                result: res.map(Box::new),
            }
        })
    }

    /// Apply a check result: up to date, unsupported, held, or start the install.
    pub fn apply_update_check(
        &mut self,
        seq: u64,
        manual: bool,
        result: Result<Box<UpdateInfo>, SelfUpdateError>,
    ) -> Task<Message> {
        if self.quitting || self.self_update.restarting
            || seq != self.self_update.seq
            || !matches!(self.self_update.stage, UpdateStage::Checking)
        {
            return Task::none();
        }
        self.self_update.check_is_auto = false;
        let info = match result {
            Ok(info) => info,
            Err(err) => {
                if manual {
                    self.push_toast(format!("업데이트 확인 실패: {}", err.message), true);
                    self.self_update.stage = UpdateStage::Failed {
                        version: None,
                        kind: err.kind,
                        message: redact_log_line(&err.message),
                    };
                } else if let Some(ready) = self.self_update.ready_version.clone() {
                    self.self_update.stage = UpdateStage::Ready { version: ready };
                } else {
                    self.self_update.stage = UpdateStage::Failed {
                        version: None,
                        kind: err.kind,
                        message: redact_log_line(&err.message),
                    };
                }
                return Task::none();
            }
        };
        self.self_update.record_ready_on_disk(&info.current);
        if !manual {
            // Right before an automatic download: the setting may have changed during the check.
            self.self_update.follow_gate();
        }
        let decision = self.self_update.decide_after_check(&info, manual);
        let su = &mut self.self_update;
        match decision {
            UpdateCheckDecision::UpToDate => {
                if let Some(ready) = su.ready_version.clone() {
                    let ready_plain = plain_version(&ready).to_string();
                    su.stage = UpdateStage::Ready { version: ready };
                    if manual {
                        self.push_toast(
                            format!(
                                "이미 최신 버전 v{ready_plain}가 준비되어 있습니다 (재시작하면 적용됩니다)."
                            ),
                            false,
                        );
                    }
                } else {
                    su.stage = UpdateStage::UpToDate { latest: info.latest.clone() };
                    if manual {
                        self.push_toast(format!("최신 버전입니다 (v{}).", plain_version(APP_VERSION)), false);
                    }
                }
                Task::none()
            }
            UpdateCheckDecision::Unsupported => {
                let message = info
                    .reason
                    .clone()
                    .unwrap_or_else(|| "이 설치 위치는 자동 업데이트를 지원하지 않습니다.".to_string());
                let reason = match su.target {
                    Some(SelfUpdateTarget::Unsupported(reason)) => reason,
                    _ => UnsupportedInstallReason::Unknown,
                };
                su.stage = UpdateStage::Unsupported { reason, message: message.clone() };
                if manual {
                    self.push_toast(
                        format!("새 버전 v{}이 있지만 {message}", plain_version(&info.latest)),
                        true,
                    );
                }
                Task::none()
            }
            UpdateCheckDecision::Held | UpdateCheckDecision::AutoDisabled => {
                su.stage = UpdateStage::Available { version: info.latest.clone() };
                Task::none()
            }
            UpdateCheckDecision::Install { release_hold } => {
                let persist = if release_hold {
                    su.held_version = None;
                    persist_prefs(|p| p.held_update_version = None)
                } else {
                    Task::none()
                };
                let Some(target) = su.target.clone() else {
                    return persist;
                };
                let baseline = su.effective_version().to_string();
                let version = info.latest.clone();
                su.seq = su.seq.saturating_add(1);
                su.install_is_auto = !manual;
                su.progress = Arc::new(SelfUpdateProgress::default());
                let cancel = Arc::new(AtomicBool::new(false));
                su.cancel = Some(cancel.clone());
                su.stage = UpdateStage::Downloading { version: version.clone(), received: 0, total: None };
                let seq = su.seq;
                let install = Task::perform(
                    backend::install_self_update(target, baseline, su.progress.clone(), cancel),
                    move |res| Message::UpdateInstallFinished {
                        seq,
                        version: version.clone(),
                        result: res.map(Box::new),
                    },
                );
                Task::batch([persist, install])
            }
        }
    }

    /// Apply an install result: `Ready` on success. A version refused for good is held; any other
    /// failure is tried again at the next automatic check (a cancel is not a failure: the version
    /// stays available and is not held).
    pub fn apply_update_install(
        &mut self,
        seq: u64,
        version: String,
        result: Result<Box<SelfUpdateOutcome>, SelfUpdateError>,
    ) -> Task<Message> {
        if seq != self.self_update.seq || !self.self_update.is_installing() {
            return Task::none();
        }
        let su = &mut self.self_update;
        su.install_is_auto = false;
        let cancelled = su.cancel.take().is_some_and(|c| c.load(Ordering::SeqCst));
        match result {
            Ok(outcome) => match *outcome {
                SelfUpdateOutcome::Applied { to, .. } => {
                    su.ready_version = Some(to.clone());
                    su.stage = UpdateStage::Ready { version: to };
                    su.deferred = false;
                    if su.held_version.take().is_some() {
                        return persist_prefs(|p| p.held_update_version = None);
                    }
                    Task::none()
                }
                SelfUpdateOutcome::UpToDate { current, latest } => {
                    su.record_ready_on_disk(&current);
                    su.stage = match su.ready_version.clone() {
                        Some(ready) => UpdateStage::Ready { version: ready },
                        None => UpdateStage::UpToDate { latest },
                    };
                    Task::none()
                }
            },
            Err(_) if cancelled => {
                su.stage = UpdateStage::Available { version };
                self.push_toast("업데이트 다운로드를 취소했습니다.", false);
                Task::none()
            }
            Err(err) => {
                let message = redact_log_line(&err.message);
                su.stage = UpdateStage::Failed {
                    version: Some(version.clone()),
                    kind: err.kind,
                    message: message.clone(),
                };
                let hold = failure_is_final(err.kind);
                if hold {
                    su.held_version = Some(version.clone());
                }
                self.push_toast(
                    format!("v{} 업데이트 실패: {message}", plain_version(&version)),
                    true,
                );
                if hold {
                    persist_prefs(move |p| p.held_update_version = Some(version))
                } else {
                    Task::none()
                }
            }
        }
    }

    /// "지금 재시작하여 적용": cancel any running CLI installs and record the previous version for
    /// the one-time notice; pool servers hand over on their own via `BinaryUpgradeWatcher`.
    /// Relaunch and exit run in [`Self::finish_restart_for_update`] once the preference write ends.
    fn start_restart_for_update(&mut self) -> Task<Message> {
        if !self.can_restart_for_update()
            || self.self_update.is_installing()
            || self.self_update.ready_version().is_none()
        {
            return Task::none();
        }
        if let (UpdateStage::Checking, Some(version)) =
            (&self.self_update.stage, self.self_update.ready_version.clone())
        {
            self.self_update.seq = self.self_update.seq.saturating_add(1);
            self.self_update.check_is_auto = false;
            self.self_update.stage = UpdateStage::Ready { version };
        }
        self.self_update.restarting = true;
        self.busy_action = Some("업데이트 적용을 위해 재시작하는 중...".to_string());
        // No new install starts and every running one is cancelled before the exit.
        self.quitting = true;
        self.cli_auto_install_queue.clear();
        for flag in self.cli_install_cancel.values() {
            flag.store(true, Ordering::SeqCst);
        }
        Task::perform(
            backend::persist_gui_preferences(|p| {
                p.pending_updated_from = Some(APP_VERSION.to_string());
            }),
            |saved| Message::UpdateRestartPrepared { saved },
        )
    }

    /// Release the single-instance lock, start the new GUI, then exit. A failed relaunch keeps
    /// this GUI running (lock re-acquired) and shows why.
    fn finish_restart_for_update(&mut self, saved: Result<(), String>) -> Task<Message> {
        if let Err(e) = saved {
            tracing::warn!("업데이트 전 버전 기록 실패: {e}");
        }
        let target = self.self_update.target.clone();
        let failure = if !release_instance_guard(&mut self.instance_guard) {
            Some("단일 실행 잠금을 해제하지 못했습니다".to_string())
        } else {
            match target.as_ref().map(teamproxy_platform::relaunch_self_app) {
                Some(Ok(())) => None,
                Some(Err(e)) => Some(format!("새 버전을 실행하지 못했습니다: {e}")),
                None => Some("설치 위치를 확인하지 못했습니다".to_string()),
            }
        };
        self.self_update.restarting = false;
        let Some(reason) = failure else {
            return self.finish_quit_after_relaunch();
        };
        self.quitting = false;
        self.busy_action = None;
        self.push_toast(
            format!("{reason} — 앱을 직접 다시 실행하면 새 버전이 적용됩니다"),
            true,
        );
        if self.instance_guard.is_some() {
            return Task::none();
        }
        self.reacquire_instance_guard()
    }

    /// After a failed relaunch: take the single-instance lock back (so a later launch still
    /// activates this window instead of starting a second GUI) with its own activation channel.
    fn reacquire_instance_guard(&mut self) -> Task<Message> {
        let Ok(teamproxy_platform::SingleInstanceAcquisition::Primary(guard)) =
            teamproxy_platform::acquire_gui_single_instance(GUI_INSTANCE_NAME, false)
        else {
            return Task::none();
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<TrayCommand>();
        guard.set_activation_handler(Arc::new(move || {
            let _ = tx.send(TrayCommand::OpenDashboard);
        }));
        self.instance_guard = Some(Arc::new(guard));
        let stream = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|cmd| (cmd, rx))
        });
        Task::run(stream, Message::TrayEvent)
    }

    /// Show a toast. Error text often embeds provider/CLI output, so it is passed through the
    /// shared secret redaction first (tokens, keys, credential fields never reach the screen).
    pub fn push_toast(&mut self, message: impl Into<String>, is_error: bool) {
        let message = message.into();
        self.toast = Some(Toast {
            message: if is_error { redact_log_line(&message) } else { message },
            is_error,
            created_at_ms: now_ms(),
        });
    }

    /// Run an add-account submission (import / API key / gateway) as an abortable task owned by
    /// the modal: closing or replacing the modal aborts it, like a browser login.
    fn run_modal_submission<F>(&mut self, seq: u64, fut: F) -> Task<Message>
    where
        F: Future<Output = Result<String, String>> + Send + 'static,
    {
        self.cancel_active_login();
        let (task, handle) = Task::perform(fut, move |res| {
            Message::LoginEvent(seq, LoginStreamEvent::Finished(res))
        })
        .abortable();
        self.active_login_handle = Some(handle);
        task
    }

    /// A post-install read supersedes any slower boot or tab-open read.
    fn install_status_task(&mut self) -> Task<Message> {
        self.install_seq = self.install_seq.saturating_add(1);
        self.install_loading = true;
        self.install_error = None;
        let seq = self.install_seq;
        Task::perform(backend::fetch_install_status(), move |result| {
            Message::InstallStatusLoaded(seq, result.map(Box::new))
        })
    }

    /// Refresh everything an action may have changed (selected pool fast, all pools, and the
    /// install status when that tab is shown).
    fn refresh_after_action(&mut self) -> Task<Message> {
        let fast_task = self.fast_snapshot_task();
        let full_task = self.full_snapshot_task();
        if self.nav_tab == NavTab::Install {
            let install_task = self.install_status_task();
            Task::batch([fast_task, full_task, install_task])
        } else {
            Task::batch([fast_task, full_task])
        }
    }

    /// Next snapshot fetch id (shared by fast and full fetches so their results are comparable).
    fn next_fetch_seq(&mut self) -> u64 {
        self.selected_seq = self.selected_seq.saturating_add(1);
        self.selected_seq
    }

    fn pool_seq(&self, pool: PoolKind) -> u64 {
        self.pool_data_seq.get(&pool).copied().unwrap_or(0)
    }

    /// Read-only registration read for the Gemini web MCP card while the Google pool is
    /// selected (never writes, never starts EGO).
    fn gemini_mcp_read_task(&mut self) -> Task<Message> {
        if self.selected_pool != PoolKind::Agy {
            return Task::none();
        }
        let Some(seq) = self.gemini_mcp.begin_read() else {
            return Task::none();
        };
        Task::perform(backend::gemini_mcp_status(), move |status| {
            Message::GeminiMcpStatusLoaded(seq, Box::new(status))
        })
    }

    /// Read-only status fetch for the Codex screen's "ChatGPT Dot 연동" card.
    fn codex_dot_read_task(&mut self) -> Task<Message> {
        if self.selected_pool != PoolKind::Codex {
            return Task::none();
        }
        let Some(seq) = self.codex_dot.begin_read() else {
            return Task::none();
        };
        Task::perform(backend::codex_dot_status(), move |snap| {
            Message::CodexDotStatusLoaded(seq, Box::new(snap))
        })
    }

    fn codex_dot_enabled_sync_task(&mut self) -> Task<Message> {
        if self.codex_dot.sync_in_flight || self.codex_dot.saving {
            return Task::none();
        }
        self.codex_dot.sync_in_flight = true;
        Task::perform(backend::codex_dot_read_enabled(), Message::CodexDotEnabledSynced)
    }

    fn sync_tray_codex_dot(&self) {
        if let Some(tray) = &self.tray {
            tray.set_codex_dot_checked(self.codex_dot.is_enabled());
        }
    }

    /// Fast path: only the selected pool (2–45ms).
    fn fast_snapshot_task(&mut self) -> Task<Message> {
        let pool = self.selected_pool;
        let seq = self.next_fetch_seq();
        Task::perform(backend::fetch_selected_pool_snapshot(pool), move |(ov, det)| {
            Message::SelectedPoolLoaded {
                seq,
                overview: Box::new(ov),
                detail: Box::new(det),
            }
        })
    }

    /// Full 6-pool snapshot (after actions; does not touch the periodic-refresh guard).
    fn full_snapshot_task(&mut self) -> Task<Message> {
        let pool = self.selected_pool;
        let seq = self.next_fetch_seq();
        Task::perform(backend::fetch_dashboard_snapshot(pool), move |s| {
            Message::SnapshotLoaded {
                seq,
                snap: Box::new(s),
            }
        })
    }

    /// Full snapshot that owns the periodic-refresh slot (at most one in flight).
    fn periodic_snapshot_task(&mut self) -> Task<Message> {
        let task = self.full_snapshot_task();
        self.refresh_in_flight = true;
        self.refresh_seq = self.selected_seq;
        task
    }

    /// Keep the Basic Auth username field in step with the saved value unless the user is
    /// editing it.
    fn sync_shared_auth_user_input(&mut self) {
        if !self.shared_auth_user_dirty {
            self.shared_auth_user_input = self.shared_byok.username.clone();
        }
    }

    pub fn is_remote_client(&self) -> bool {
        self.detail
            .remote
            .client_url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty())
    }

    fn bump_modal_seq(&mut self) -> u64 {
        self.modal_seq = self.modal_seq.saturating_add(1);
        self.modal_seq
    }

    fn set_modal_busy(&mut self, label: &str) {
        self.busy_action = Some(label.to_string());
        self.modal_busy_owned = true;
    }

    fn release_modal_busy(&mut self) {
        if self.modal_busy_owned {
            self.busy_action = None;
            self.modal_busy_owned = false;
        }
    }

    /// Close the add-account modal: stop its login task and invalidate every result still in
    /// flight for it (those carry an older modal seq).
    fn close_add_modal(&mut self) {
        self.cancel_active_login();
        self.add_modal = None;
        self.bump_modal_seq();
        self.release_modal_busy();
    }

    /// Every way the app exits goes through here: cancel all running CLI installs first (the
    /// installer runner stops the script — SIGTERM, then SIGKILL after 2 s — and removes its
    /// scratch dir), so no installer is orphaned. The exit then waits until they all report back, at
    /// most [`QUIT_INSTALL_GRACE`], and until the running action ends, at most
    /// [`quit_action_grace`] — a server restart cut in half leaves its pool off. With neither it
    /// exits at once; [`AppState::update`] sends the exit once the last of them is done.
    pub fn quit_app(&mut self) -> Task<Message> {
        // The prepared handler must release the lock and relaunch before any exit path runs.
        if self.self_update.restarting {
            return Task::none();
        }
        self.quitting = true;
        self.cli_auto_install_queue.clear();
        for flag in self.cli_install_cancel.values() {
            flag.store(true, Ordering::SeqCst);
        }
        // A login or an add-account submission belongs to its modal and ends with it.
        self.close_add_modal();
        if self.exit_is_clear() {
            return self.exit_now();
        }
        let (hide, limit) = match self.busy_action.clone() {
            // This can take a while: the window stays, saying what the exit waits for.
            Some(action) => {
                self.push_toast(
                    format!("「{}」 작업이 끝나면 앱을 종료합니다.", action.trim_end_matches('.')),
                    false,
                );
                (Task::none(), quit_action_grace())
            }
            None => {
                self.window_hidden = true;
                let hide = self.window_id.map(|id| window::set_mode(id, window::Mode::Hidden));
                (hide.unwrap_or_else(Task::none), QUIT_INSTALL_GRACE)
            }
        };
        Task::batch([
            hide,
            // The timer is created inside the future, on the runtime that polls it.
            Task::perform(
                async move { tokio::time::sleep(limit).await },
                |_| Message::ExitAfterInstallCancel,
            ),
        ])
    }

    /// Whether 「지금 재시작하여 적용」 may end this process now. Not in the middle of an action or
    /// of the login autostart: what they had left to start would never be started.
    pub fn can_restart_for_update(&self) -> bool {
        !self.quitting
            && !self.self_update.restarting
            && self.self_update.pending_auto_update.is_none()
            && self.busy_action.is_none()
            && !self.autostart_running
    }

    /// The new GUI runs: the "restarting" text is no action to wait for.
    fn finish_quit_after_relaunch(&mut self) -> Task<Message> {
        self.busy_action = None;
        self.quit_app()
    }

    /// Nothing is left that an exit waits for.
    fn exit_is_clear(&self) -> bool {
        self.busy_action.is_none() && !self.any_cli_install_running()
    }

    fn exit_now(&mut self) -> Task<Message> {
        self.exit_sent = true;
        iced::exit()
    }

    fn next_external_cli_seq(&mut self) -> u64 {
        self.external_cli_seq = self.external_cli_seq.saturating_add(1);
        self.external_cli_seq
    }

    /// Detect the five CLIs (at most one pass in flight).
    fn external_cli_scan_task(&mut self) -> Task<Message> {
        if self.external_cli_scan_in_flight {
            return Task::none();
        }
        self.external_cli_scan_in_flight = true;
        let seq = self.next_external_cli_seq();
        Task::perform(backend::detect_external_clis(), move |scan| {
            Message::ExternalClisLoaded(seq, Box::new(scan))
        })
    }

    /// Apply detection pass `seq`. A pool whose status was set by a later update (an install
    /// that finished while this pass ran) keeps that newer status.
    pub fn apply_external_cli_scan(&mut self, seq: u64, scan: ExternalCliScan) {
        self.external_cli_scan_in_flight = false;
        self.agy_custom_oauth = scan.agy_custom_oauth;
        for vm in scan.clis {
            let shown = self.external_cli_pool_seq.get(&vm.pool).copied().unwrap_or(0);
            if seq > shown {
                self.external_cli_pool_seq.insert(vm.pool, seq);
                // Installed now (e.g. by hand after a failed one-click install): an old failure or
                // "설치 완료" badge no longer describes it.
                if vm.installed && !self.cli_progress(vm.pool).is_running() {
                    self.cli_install.remove(&vm.pool);
                }
                self.external_clis.insert(vm.pool, vm);
            }
        }
    }

    /// Install progress of a pool (`Idle` when none ran).
    pub fn cli_progress(&self, pool: PoolKind) -> &CliInstallProgress {
        static IDLE: CliInstallProgress = CliInstallProgress::Idle;
        self.cli_install.get(&pool).unwrap_or(&IDLE)
    }

    pub fn any_cli_install_running(&self) -> bool {
        self.cli_install.values().any(CliInstallProgress::is_running)
    }

    /// Preflight of the open add-account modal (`None` when no modal is open).
    pub fn modal_login_preflight(&self) -> Option<LoginPreflight> {
        let modal = self.add_modal.as_ref()?;
        Some(login_preflight(
            modal.pool,
            self.external_clis.get(&modal.pool),
            self.cli_progress(modal.pool),
            modal.cli_preflight_skipped,
            self.agy_custom_oauth,
        ))
    }

    /// Start a one-click install of `pool`'s CLI. Gateway (no CLI) and a pool whose install is
    /// already running are ignored, so a double click never starts two installers.
    fn start_cli_install(&mut self, pool: PoolKind) -> Task<Message> {
        if self.quitting
            || teamproxy_core::cli_tools::external_cli_for_pool(pool).is_none()
            || self.cli_progress(pool).is_running()
        {
            return Task::none();
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let logs = Arc::new(Mutex::new(Vec::new()));
        self.cli_install_cancel.insert(pool, cancel.clone());
        self.cli_install_logs.insert(pool, logs.clone());
        self.cli_install.insert(
            pool,
            CliInstallProgress::Running {
                logs: Vec::new(),
                started_at_ms: u64::try_from(now_ms()).unwrap_or(0),
            },
        );
        Task::perform(backend::install_external_cli(pool, cancel, logs), move |res| {
            Message::CliInstallFinished(pool, res.map(Box::new))
        })
    }

    /// Copy each running install's shared log buffer into its progress.
    pub fn copy_cli_install_logs(&mut self) {
        for (pool, progress) in self.cli_install.iter_mut() {
            if let CliInstallProgress::Running { logs, .. } = progress {
                if let Some(buf) = self.cli_install_logs.get(pool) {
                    if let Ok(buf) = buf.lock() {
                        if *logs != *buf {
                            logs.clone_from(&buf);
                        }
                    }
                }
            }
        }
    }

    /// Apply an install result: the post-install detection becomes the pool's status (so the
    /// dashboard card disappears and an open login modal's preflight passes at once), and the
    /// progress becomes `Succeeded` / `Failed` (redacted error and logs).
    pub fn apply_cli_install_finished(
        &mut self,
        pool: PoolKind,
        res: Result<Box<CliInstallResultVm>, String>,
    ) {
        self.cli_install_cancel.remove(&pool);
        let buffered = self
            .cli_install_logs
            .remove(&pool)
            .and_then(|buf| buf.lock().ok().map(|b| b.clone()))
            .unwrap_or_default();
        let name = teamproxy_core::cli_tools::external_cli_for_pool(pool)
            .map(|s| s.display_name)
            .unwrap_or("CLI");
        match res {
            Ok(r) => {
                let r = *r;
                let seq = self.next_external_cli_seq();
                self.external_cli_pool_seq.insert(pool, seq);
                let status = r.status;
                // Same cap as the live buffer (the core keeps more lines than the GUI shows).
                let logs: Vec<String> = backend::log_tail(&r.logs, backend::CLI_INSTALL_LOG_CAP)
                    .iter()
                    .map(|l| redact_log_line(l))
                    .collect();
                if r.ok {
                    let version = status.version.clone();
                    let mut msg = match version {
                        Some(ref v) => format!("{name} 설치 완료 ({v})"),
                        None => format!("{name} 설치 완료"),
                    };
                    if let Some(ref hint) = r.path_hint {
                        msg.push_str(&format!(" · {hint}"));
                    }
                    self.cli_install.insert(
                        pool,
                        CliInstallProgress::Succeeded {
                            bin_path: status.bin_path.clone(),
                            version,
                            path_hint: r.path_hint.clone(),
                        },
                    );
                    self.push_toast(msg, false);
                } else {
                    let error = if r.cancelled {
                        "설치를 취소했습니다.".to_string()
                    } else if r.timed_out {
                        "설치 시간이 초과되어 중단했습니다.".to_string()
                    } else {
                        r.error
                            .as_deref()
                            .map(redact_log_line)
                            .unwrap_or_else(|| "설치가 끝났지만 CLI를 찾지 못했습니다.".to_string())
                    };
                    self.push_toast(format!("{name} 설치 실패: {error}"), !r.cancelled);
                    self.cli_install.insert(
                        pool,
                        CliInstallProgress::Failed {
                            error,
                            logs: if logs.is_empty() { buffered } else { logs },
                        },
                    );
                }
                self.external_clis.insert(pool, status);
            }
            Err(err) => {
                let error = redact_log_line(&err);
                self.push_toast(format!("{name} 설치 실패: {error}"), true);
                self.cli_install.insert(
                    pool,
                    CliInstallProgress::Failed {
                        error,
                        logs: buffered,
                    },
                );
            }
        }
    }

    fn prune_stale_rename_edit(&mut self) {
        let keep = !self.is_remote_client()
            && self.rename_edit.as_ref().is_some_and(|edit| {
                edit.pool == self.detail.pool
                    && self
                        .detail
                        .accounts
                        .iter()
                        .any(|a| edit.matches_card(self.detail.pool, a))
            });
        if !keep {
            self.rename_edit = None;
        }
        let keep_focus = !self.is_remote_client()
            && self.rename_focus_key.as_deref().is_some_and(|key| {
                self.detail
                    .accounts
                    .iter()
                    .any(|a| Self::card_focus_key(a) == key)
            });
        if !keep_focus {
            self.rename_focus_key = None;
        }
    }

    fn card_focus_key(acct: &AccountCardVm) -> &str {
        if !acct.id.is_empty() {
            acct.id.as_str()
        } else {
            acct.name.as_str()
        }
    }

    fn dashboard_ordered_accounts(&self) -> Vec<&AccountCardVm> {
        self.detail
            .accounts
            .iter()
            .filter(|a| a.usable)
            .chain(self.detail.accounts.iter().filter(|a| !a.usable))
            .collect()
    }

    fn can_keyboard_navigate_cards(&self) -> bool {
        self.nav_tab == NavTab::Dashboard
            && self.confirm_modal.is_none()
            && self.add_modal.is_none()
            && self.rename_edit.is_none()
            && self.busy_action.is_none()
            && !self.is_remote_client()
            && !self.detail.accounts.is_empty()
    }

    fn cycle_dashboard_rename_focus(&mut self, forward: bool) -> bool {
        if !self.can_keyboard_navigate_cards() {
            return false;
        }
        let ordered = self.dashboard_ordered_accounts();
        let keys: Vec<String> = ordered
            .iter()
            .map(|a| Self::card_focus_key(a).to_string())
            .collect();
        let next_idx = match self
            .rename_focus_key
            .as_deref()
            .and_then(|k| keys.iter().position(|x| x == k))
        {
            Some(cur) if forward => (cur + 1) % keys.len(),
            Some(cur) => (cur + keys.len() - 1) % keys.len(),
            None if forward => 0,
            None => keys.len() - 1,
        };
        self.rename_focus_key = Some(keys[next_idx].clone());
        true
    }

    fn activate_keyboard_rename(&mut self, require_focus: bool) -> Task<Message> {
        if !self.can_keyboard_navigate_cards() {
            return Task::none();
        }
        let ordered = self.dashboard_ordered_accounts();
        let target = if let Some(ref key) = self.rename_focus_key {
            ordered.iter().copied().find(|a| Self::card_focus_key(a) == key)
        } else if require_focus {
            None
        } else {
            ordered
                .iter()
                .copied()
                .find(|a| a.is_active || a.is_manual)
                .or_else(|| ordered.first().copied())
        };
        let Some(acct) = target else {
            return Task::none();
        };
        let account_id = acct.id.clone();
        let current_name = acct.name.clone();
        self.rename_focus_key = Some(Self::card_focus_key(acct).to_string());
        self.update(Message::StartRenameAccount {
            account_id,
            current_name,
        })
    }

    pub fn apply_snapshot(&mut self, seq: u64, snap: DashboardSnapshot) {
        if self.refresh_in_flight && seq == self.refresh_seq {
            self.refresh_in_flight = false;
        }
        let detail_fresh = seq > self.pool_seq(snap.detail.pool);
        let mut fresh_pools = Vec::new();
        for ov in snap.overviews {
            if seq > self.pool_seq(ov.pool) {
                fresh_pools.push(ov.pool);
                if let Some(slot) = self.overviews.iter_mut().find(|o| o.pool == ov.pool) {
                    *slot = ov;
                }
            }
        }
        if detail_fresh {
            let detail = snap.detail;
            if detail.pool == self.selected_pool {
                self.detail = detail.clone();
                self.prune_stale_rename_edit();
            }
            fresh_pools.push(detail.pool);
            self.detail_cache.insert(detail.pool, detail);
        }
        for pool in fresh_pools {
            self.pool_data_seq.insert(pool, seq);
        }
        if seq > self.shared_byok_seq {
            self.shared_byok_seq = seq;
            self.shared_byok = snap.shared_byok;
            self.sync_shared_auth_user_input();
        }
        if let Some(ref t) = self.toast {
            if now_ms() - t.created_at_ms > 7_000 {
                self.toast = None;
            }
        }
    }

    pub fn apply_selected_pool_update(
        &mut self,
        seq: u64,
        overview: PoolOverview,
        detail: PoolDetailSnapshot,
    ) {
        let pool = detail.pool;
        if seq <= self.pool_seq(pool) {
            return;
        }
        self.pool_data_seq.insert(pool, seq);
        if let Some(slot) = self.overviews.iter_mut().find(|o| o.pool == overview.pool) {
            *slot = overview;
        }
        if pool == self.selected_pool {
            self.detail = detail.clone();
            self.prune_stale_rename_edit();
        }
        self.detail_cache.insert(pool, detail);
    }

    pub fn cancel_active_login(&mut self) {
        if let Some(handle) = self.active_login_handle.take() {
            handle.abort();
        }
        self.manual_code_tx = None;
    }

    pub fn submit_manual_code_now(&mut self) -> Result<(), String> {
        let raw = self
            .add_modal
            .as_ref()
            .map(|m| m.manual_code_input.trim().to_string())
            .unwrap_or_default();
        if raw.is_empty() {
            return Err("인증 코드를 붙여넣은 뒤 제출을 눌러주세요.".to_string());
        }
        let sender = self
            .manual_code_tx
            .as_ref()
            .and_then(|arc| arc.lock().ok().and_then(|mut g| g.take()));
        if let Some(tx) = sender {
            // A browser callback can win the race and drop this receiver while login proceeds.
            tx.send(raw).map_err(|_| {
                "수동 코드를 전달하지 못했습니다. 로그인 결과를 기다리는 중입니다.".to_string()
            })?;
            if let Some(ref mut modal) = self.add_modal {
                modal.manual_code_input.clear();
                if let LoginFlowState::Waiting {
                    ref mut status_text,
                    ref mut supports_manual_code,
                    ..
                } = modal.flow
                {
                    *supports_manual_code = false;
                    *status_text = "입력한 인증 코드로 토큰을 교환하는 중...".to_string();
                }
            }
            Ok(())
        } else {
            Err("현재 수동 코드 입력을 대기 중인 로그인이 없습니다.".to_string())
        }
    }

    pub fn apply_login_event(&mut self, seq: u64, ev: LoginStreamEvent) -> bool {
        // A result for a modal that was closed or replaced (or an earlier attempt in it) is
        // stale: it must neither reopen/close the current modal nor clear another busy state.
        if self.add_modal.as_ref().map(|m| m.seq) != Some(seq) {
            return false;
        }
        let mut need_refresh = false;
        match ev {
            LoginStreamEvent::AuthUrl {
                url,
                user_code,
                supports_manual_code,
            } => {
                if let Some(ref mut modal) = self.add_modal {
                    let status_text = if user_code.is_some() {
                        "브라우저에서 아래 인증 코드를 입력해 로그인을 완료하세요.".to_string()
                    } else {
                        "브라우저에서 로그인 완료를 기다리는 중...".to_string()
                    };
                    modal.flow = LoginFlowState::Waiting {
                        auth_url: Some(url),
                        user_code,
                        supports_manual_code,
                        status_text,
                    };
                }
            }
            LoginStreamEvent::Status(msg) => {
                if let Some(ref mut modal) = self.add_modal {
                    match modal.flow {
                        LoginFlowState::Waiting {
                            ref mut status_text,
                            ..
                        } => *status_text = msg,
                        _ => {
                            modal.flow = LoginFlowState::Waiting {
                                auth_url: None,
                                user_code: None,
                                supports_manual_code: modal.pool == PoolKind::Anthropic,
                                status_text: msg,
                            };
                        }
                    }
                }
            }
            LoginStreamEvent::Finished(Ok(ok_msg)) => {
                self.active_login_handle = None;
                self.manual_code_tx = None;
                self.add_modal = None;
                self.bump_modal_seq();
                self.release_modal_busy();
                self.push_toast(ok_msg, false);
                need_refresh = true;
            }
            LoginStreamEvent::Finished(Err(err_msg)) => {
                self.active_login_handle = None;
                self.manual_code_tx = None;
                self.release_modal_busy();
                if let Some(ref mut modal) = self.add_modal {
                    // Provider/CLI output can carry tokens: the modal shows the redacted text,
                    // the same as the toast.
                    modal.manual_code_input.clear();
                    modal.flow = LoginFlowState::Error(redact_log_line(&err_msg));
                }
                self.push_toast(err_msg, true);
            }
        }
        need_refresh
    }

    pub fn gemini_relay_default_on(&self) -> bool {
        self.gemini_mcp
            .relay_default
            .as_ref()
            .is_some_and(|s| s.enabled)
    }

    fn sync_tray_gemini_relay(&self) {
        if let Some(tray) = &self.tray {
            tray.set_gemini_relay_checked(self.gemini_relay_default_on());
        }
    }

    fn relay_default_sync_task(&mut self) -> Task<Message> {
        let Some(gen) = self.gemini_mcp.begin_relay_default_sync() else {
            return Task::none();
        };
        Task::perform(backend::gemini_relay_read_default(), move |st| {
            Message::GeminiRelayDefaultSynced(gen, st)
        })
    }

    fn reveal_window_task(&mut self) -> Task<Message> {
        self.window_hidden = false;
        teamproxy_platform::activate_current_app();
        let restore = |id: window::Id| {
            window::set_mode(id, window::Mode::Windowed)
                .chain(window::minimize(id, false))
                .chain(window::gain_focus(id))
        };
        if let Some(id) = self.window_id {
            restore(id)
        } else {
            window::oldest().then(move |opt| match opt {
                Some(id) => restore(id),
                None => Task::none(),
            })
        }
    }

    fn restore_dashboard_window_task(&mut self) -> Task<Message> {
        let win_task = self.reveal_window_task();
        let fast_task = self.fast_snapshot_task();
        let full_task = if !self.refresh_in_flight {
            self.periodic_snapshot_task()
        } else {
            Task::none()
        };
        Task::batch([win_task, fast_task, full_task])
    }

    /// Shows the same always-relay toast guidance for both the card switch and the system tray
    /// check item. Returns `true` when always-relay was turned ON while the relay plugin is
    /// missing, disabled, or `agy` is unavailable.
    fn apply_relay_default_result_toast(
        &mut self,
        result: Result<RelaySessionState, String>,
    ) -> bool {
        match result {
            Ok(state) => {
                let relay_ready = self
                    .gemini_mcp
                    .relay
                    .as_ref()
                    .is_some_and(|r| r.agy_available && r.installed && r.enabled);
                let needs_install = state.enabled && !relay_ready;
                let msg = if state.enabled && relay_ready {
                    "항상 중계를 켰습니다. 이제 모든 새 Antigravity 대화(자동 실행 포함)가 Gemini 웹으로 중계됩니다 (/gemini-web-off로 그 대화만 끄기 · 자동 실행은 TEAMPROXY_GEMINI_RELAY=off로 끄기)."
                } else if needs_install {
                    "항상 중계를 저장했습니다. 중계 플러그인이 설치되지 않아 아직 동작하지 않습니다 — 먼저 「중계 설치」를 누르세요."
                } else {
                    "항상 중계를 껐습니다. 이제 /gemini-web으로 켠 대화만 중계됩니다."
                };
                self.push_toast(msg, false);
                needs_install
            }
            Err(e) => {
                self.push_toast(e, true);
                false
            }
        }
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        // While an update restart is being prepared, its own handler decides about the exit.
        let exit_waits = self.quitting && !self.self_update.restarting;
        let task = self.apply(message);
        if exit_waits && !self.exit_sent && self.exit_is_clear() {
            return self.exit_now();
        }
        task
    }

    fn apply(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::FontLoaded(_) => Task::none(),
            Message::WindowOpened(id) => {
                self.window_id = Some(id);
                let mut tasks = Vec::new();
                if !self.tray_initialized {
                    self.tray_initialized = true;
                    let (handle, rx) = tray::init_system_tray(
                        self.always_on,
                        self.gemini_relay_default_on(),
                        self.codex_dot.is_enabled(),
                        self.instance_guard.as_deref(),
                    );
                    self.tray = handle;
                    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                        rx.recv().await.map(|cmd| (cmd, rx))
                    });
                    tasks.push(Task::run(stream, Message::TrayEvent));
                    tasks.push(self.relay_default_sync_task());
                    tasks.push(self.codex_dot_enabled_sync_task());
                }
                if self.start_minimized {
                    self.start_minimized = false;
                    // Starting hidden is only safe when a tray icon exists to bring it back.
                    if window_can_hide(self.tray.is_some()) {
                        self.window_hidden = true;
                        tasks.push(window::set_mode(id, window::Mode::Hidden));
                    }
                }
                Task::batch(tasks)
            }
            Message::WindowCloseRequested(id) => {
                self.window_id = Some(id);
                // Stay resident in the system tray on close (like Suya Apps). Without a tray
                // icon (not created yet, or unavailable) a hidden window could never be restored,
                // so closing exits — regardless of Always-On or `--minimized`.
                if window_can_hide(self.tray.is_some()) {
                    self.window_hidden = true;
                    window::set_mode(id, window::Mode::Hidden)
                } else {
                    self.quit_app()
                }
            }
            Message::TrayEvent(cmd) => match cmd {
                TrayCommand::OpenDashboard => self.restore_dashboard_window_task(),
                TrayCommand::ToggleGeminiRelay => {
                    let target = self.gemini_mcp.relay_default.as_ref().map(|s| !s.enabled);
                    if !self.gemini_mcp.begin_relay_default_edit() {
                        self.sync_tray_gemini_relay();
                        return Task::none();
                    }
                    Task::perform(
                        backend::gemini_relay_toggle_default_from_tray(target),
                        |(res, relay)| Message::TrayGeminiRelayToggleFinished(res, relay),
                    )
                }
                TrayCommand::ToggleCodexDot => {
                    if self.codex_dot.saving {
                        self.sync_tray_codex_dot();
                        return Task::none();
                    }
                    let target = !self.codex_dot.is_enabled();
                    self.codex_dot.saving = true;
                    self.codex_dot.seq = self.codex_dot.seq.saturating_add(1);
                    let notice = if target {
                        "ChatGPT Dot 연동을 켰습니다 (일반 Codex 계정·API는 사용하지 않습니다)."
                    } else {
                        "ChatGPT Dot 연동을 껐습니다 (기존 Codex 계정 풀로 복귀)."
                    };
                    Task::perform(backend::codex_dot_set_enabled(target), move |res| {
                        Message::CodexDotWriteFinished(res, notice)
                    })
                }
                TrayCommand::QuitApp => self.quit_app(),
            },
            Message::QuitApp => self.quit_app(),
            Message::ExitAfterInstallCancel => self.exit_now(),
            Message::ToggleAlwaysOn(enable) => {
                self.busy_action = Some(if enable {
                    "항상 켜두기 설정 및 활성 풀 시작 중...".to_string()
                } else {
                    "항상 켜두기 해제 중...".to_string()
                });
                if enable {
                    Task::perform(backend::enable_always_on_mode(), move |res| {
                        Message::AlwaysOnFinished(true, res)
                    })
                } else {
                    Task::perform(backend::disable_always_on_mode(), move |res| {
                        Message::AlwaysOnFinished(false, res)
                    })
                }
            }
            Message::AlwaysOnFinished(target_enabled, res) => {
                self.busy_action = None;
                match res {
                    Ok(out) => {
                        // The mode itself changed; a failed follow-up step (CLI install, a pool
                        // start) is still shown as an error, never as a success toast.
                        self.always_on = target_enabled;
                        if let Some(ref t) = self.tray {
                            t.set_always_on_status(target_enabled);
                        }
                        self.push_toast(out.message, out.partial_failure);
                    }
                    Err(err) => {
                        self.push_toast(err, true);
                    }
                }
                self.refresh_after_action()
            }
            Message::SelectGatewayPreset(preset) => {
                let accounts = &self.detail.accounts;
                if let Some(ref mut modal) = self.add_modal {
                    modal.gateway_preset = preset;
                    modal.gateway_url = preset.default_base_url().to_string();
                    // Replace only an auto-suggested name, with the first unused one for the
                    // new preset (`openrouter-2` when `openrouter-1` exists).
                    if is_auto_gateway_name(&modal.account_name) {
                        modal.account_name =
                            backend::suggest_account_name_with_prefix(preset.id(), accounts);
                    }
                }
                Task::none()
            }
            Message::GatewayUrlChanged(val) => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.gateway_url = val;
                }
                Task::none()
            }
            Message::GatewayModelChanged(val) => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.gateway_model = val;
                }
                Task::none()
            }
            Message::SubmitGatewayAccount => {
                let seq = self.bump_modal_seq();
                let Some(ref mut modal) = self.add_modal else {
                    return Task::none();
                };
                modal.seq = seq;
                let preset = modal.gateway_preset;
                let name = modal.account_name.clone();
                let api_key = modal.api_key.clone();
                let url = modal.gateway_url.clone();
                let model = modal.gateway_model.clone();
                self.set_modal_busy("게이트웨이 키 추가 중...");
                self.run_modal_submission(
                    seq,
                    backend::add_gateway_account(preset, name, api_key, url, model),
                )
            }
            Message::TickRefresh => {
                let mut tasks = vec![
                    self.relay_default_sync_task(),
                    self.codex_dot_enabled_sync_task(),
                ];
                if self.self_update.follow_gate() {
                    tasks.push(self.start_automatic_check());
                }
                if !self.window_hidden && !self.refresh_in_flight {
                    tasks.push(self.periodic_snapshot_task());
                    if self.selected_pool == PoolKind::Codex {
                        tasks.push(self.codex_dot_read_task());
                    }
                }
                Task::batch(tasks)
            }
            Message::SnapshotLoaded { seq, snap } => {
                self.apply_snapshot(seq, *snap);
                Task::none()
            }
            Message::SelectedPoolLoaded {
                seq,
                overview,
                detail,
            } => {
                self.apply_selected_pool_update(seq, *overview, *detail);
                Task::none()
            }
            Message::RefreshInstallStatus => self.install_status_task(),
            Message::InstallStatusLoaded(seq, result) => {
                if seq == self.install_seq && self.install_loading {
                    self.install_loading = false;
                    match result {
                        Ok(install) => self.install = *install,
                        Err(err) => self.install_error = Some(redact_log_line(&err)),
                    }
                }
                Task::none()
            }
            Message::SelectPool(pool) => {
                self.rename_edit = None;
                self.rename_focus_key = None;
                if self.selected_pool != pool {
                    self.selected_pool = pool;
                    self.show_byok_key = false;
                    self.show_remote_token = false;
                    // Remote URL/token typed for one pool must never be submitted for another.
                    self.remote_client_url_input.clear();
                    self.remote_client_token_input.clear();
                    self.remote_allow_login_input.clear();
                    // Never wipe to an empty screen: show cached snapshot (0ms) or instant offline preview.
                    self.detail = self
                        .detail_cache
                        .get(&pool)
                        .cloned()
                        .unwrap_or_else(|| offline_detail(pool));
                }
                let snapshot = self.fast_snapshot_task();
                Task::batch([
                    snapshot,
                    self.gemini_mcp_read_task(),
                    self.codex_dot_read_task(),
                ])
            }
            Message::GeminiMcpStatusLoaded(seq, status) => {
                self.gemini_mcp.apply_status(seq, *status);
                self.sync_tray_gemini_relay();
                Task::none()
            }
            Message::GeminiMcpRecheck => self.gemini_mcp_read_task(),
            Message::GeminiMcpRegister | Message::GeminiMcpUnregister => {
                let register = matches!(message, Message::GeminiMcpRegister);
                let action = if register {
                    GeminiRegAction::Register
                } else {
                    GeminiRegAction::Unregister
                };
                let Some(seq) = self.gemini_mcp.begin_action(action) else {
                    return Task::none();
                };
                Task::perform(backend::gemini_mcp_set_registered(register), move |res| {
                    Message::GeminiMcpActionFinished(seq, res)
                })
            }
            Message::GeminiMcpActionFinished(seq, result) => {
                let Some(action) = self.gemini_mcp.apply_action(seq, &result) else {
                    return Task::none();
                };
                match result {
                    Ok(_) => {
                        let done = match action {
                            GeminiRegAction::Register => "Gemini 웹 MCP를 Antigravity에 등록했습니다.",
                            GeminiRegAction::Unregister => "Gemini 웹 MCP 등록을 해제했습니다.",
                        };
                        self.push_toast(done, false);
                        if self.gemini_mcp.needs_status_read() {
                            self.gemini_mcp_read_task()
                        } else {
                            Task::none()
                        }
                    }
                    Err(e) => {
                        self.push_toast(e, true);
                        // Show what the file holds now (read only).
                        self.gemini_mcp_read_task()
                    }
                }
            }
            Message::GeminiEgoCheck => {
                if !self.gemini_mcp.begin_check() {
                    return Task::none();
                }
                Task::perform(backend::gemini_ego_check(), Message::GeminiEgoCheckFinished)
            }
            Message::GeminiEgoCheckFinished(outcome) => {
                self.gemini_mcp.apply_check(outcome);
                Task::none()
            }
            Message::GeminiOpenEgoInstall => {
                if let Err(e) = open_browser(teamproxy_core::gemini_mcp::EGO_INSTALL_URL) {
                    self.push_toast(format!("브라우저 열기 실패: {e}"), true);
                } else {
                    self.push_toast("브라우저에서 EGO 설치 페이지를 열었습니다.", false);
                }
                Task::none()
            }
            Message::GeminiAccountsScan => {
                if !self.gemini_mcp.begin_scan() {
                    return Task::none();
                }
                Task::perform(
                    backend::gemini_accounts_scan(),
                    Message::GeminiAccountsScanFinished,
                )
            }
            Message::GeminiAccountsScanFinished(outcome) => {
                let (toast_msg, is_error) = match &outcome {
                    GeminiAccountsScanOutcome::Done {
                        ready,
                        needs_login,
                        failed,
                        setup,
                        ..
                    } => backend::format_gemini_scan_summary(
                        *ready,
                        *needs_login,
                        *failed,
                        setup.as_ref(),
                    ),
                    GeminiAccountsScanOutcome::Unavailable(msg)
                    | GeminiAccountsScanOutcome::Failed(msg) => (msg.clone(), true),
                };
                self.gemini_mcp.apply_scan(outcome);
                self.push_toast(toast_msg, is_error);
                if self.gemini_mcp.needs_status_read() {
                    self.gemini_mcp_read_task()
                } else {
                    Task::none()
                }
            }
            Message::GeminiUsageRefresh => {
                if !self.gemini_mcp.begin_usage_refresh() {
                    return Task::none();
                }
                Task::perform(
                    backend::gemini_usage_refresh(),
                    Message::GeminiUsageRefreshFinished,
                )
            }
            Message::GeminiUsageRefreshFinished(outcome) => {
                let (toast_msg, is_error) = match &outcome {
                    GeminiUsageRefreshOutcome::Done {
                        total,
                        updated,
                        failed,
                        ..
                    } => backend::format_gemini_usage_refresh_summary(*total, *updated, *failed),
                    GeminiUsageRefreshOutcome::Unavailable(msg)
                    | GeminiUsageRefreshOutcome::Failed(msg) => (msg.clone(), true),
                };
                self.gemini_mcp.apply_usage_refresh(outcome);
                self.push_toast(toast_msg, is_error);
                Task::none()
            }
            Message::GeminiAccountToggle(profile_id, enabled) => {
                if !self.gemini_mcp.begin_account_edit() {
                    return Task::none();
                }
                Task::perform(
                    backend::gemini_account_set_enabled(profile_id, enabled),
                    Message::GeminiAccountEditFinished,
                )
            }
            Message::GeminiAccountMove(profile_id, priority) => {
                if !self.gemini_mcp.begin_account_edit() {
                    return Task::none();
                }
                Task::perform(
                    backend::gemini_account_set_priority(profile_id, priority),
                    Message::GeminiAccountEditFinished,
                )
            }
            Message::GeminiAccountEditFinished(result) => {
                self.gemini_mcp.apply_account_edit(&result);
                match result {
                    Ok(_) => self.push_toast("Gemini 웹 계정 설정을 저장했습니다.", false),
                    Err(e) => self.push_toast(e, true),
                }
                if self.gemini_mcp.needs_status_read() {
                    self.gemini_mcp_read_task()
                } else {
                    Task::none()
                }
            }
            Message::GeminiRelayInstall | Message::GeminiRelayUninstall => {
                let install = matches!(message, Message::GeminiRelayInstall);
                let action = if install {
                    GeminiRelayAction::Install
                } else {
                    GeminiRelayAction::Uninstall
                };
                if !self.gemini_mcp.begin_relay_action(action) {
                    return Task::none();
                }
                Task::perform(
                    backend::gemini_relay_set_installed(install),
                    Message::GeminiRelayActionFinished,
                )
            }
            Message::GeminiRelayActionFinished(result) => {
                let Some(action) = self.gemini_mcp.apply_relay_action(&result) else {
                    return Task::none();
                };
                match result {
                    Ok(st) => {
                        let done = match action {
                            GeminiRelayAction::Install => {
                                let missing_english = self
                                    .gemini_mcp
                                    .accounts
                                    .as_ref()
                                    .and_then(|res| res.as_ref().ok())
                                    .is_some_and(|list| {
                                        let enabled_models: Vec<_> = list
                                            .iter()
                                            .filter(|a| a.enabled)
                                            .flat_map(|a| a.models.iter().cloned())
                                            .collect();
                                        teamproxy_core::gemini_mcp::relay::has_models_missing_english_title(
                                            &enabled_models,
                                        )
                                    });
                                let english_note = if missing_english && !st.model_commands.is_empty() {
                                    " 일부 모델은 영어 이름이 없어 등급 이름으로 생성되었습니다 — 「EGO에서 계정 찾기」로 갱신하세요."
                                } else {
                                    ""
                                };
                                if st.model_commands.is_empty() {
                                    "Antigravity 중계 모드 플러그인을 설치했습니다 (/gemini-web · /gemini-web-off · /gemini-web-effort).".to_string()
                                } else {
                                    format!(
                                        "Antigravity 중계 모드 플러그인을 설치했습니다 (/gemini-web · /gemini-web-off · /gemini-web-effort · 모델 바로가기 {}개).{english_note}",
                                        st.model_commands.len()
                                    )
                                }
                            }
                            GeminiRelayAction::Uninstall => {
                                "Antigravity 중계 모드 플러그인을 해제했습니다.".to_string()
                            }
                        };
                        self.push_toast(done, false);
                        if self.gemini_mcp.needs_status_read() {
                            self.gemini_mcp_read_task()
                        } else {
                            Task::none()
                        }
                    }
                    Err(e) => {
                        self.push_toast(e, true);
                        self.gemini_mcp_read_task()
                    }
                }
            }
            Message::GeminiRelayDefaultToggle(enabled) => {
                if !self.gemini_mcp.begin_relay_default_edit() {
                    return Task::none();
                }
                Task::perform(
                    backend::gemini_relay_set_default_enabled(enabled),
                    Message::GeminiRelayDefaultFinished,
                )
            }
            Message::GeminiRelayDefaultFinished(result) => {
                self.gemini_mcp.apply_relay_default_edit(&result);
                self.sync_tray_gemini_relay();
                let _ = self.apply_relay_default_result_toast(result);
                Task::none()
            }
            Message::GeminiRelayDefaultSynced(gen, state) => {
                if self.gemini_mcp.apply_relay_default_sync(gen, state) {
                    self.sync_tray_gemini_relay();
                }
                Task::none()
            }
            Message::TrayGeminiRelayToggleFinished(result, relay) => {
                if self.gemini_mcp.relay_action.is_none() {
                    self.gemini_mcp.relay = Some(relay);
                }
                self.gemini_mcp.apply_relay_default_edit(&result);
                self.sync_tray_gemini_relay();
                let needs_install = self.apply_relay_default_result_toast(result);
                if needs_install && self.window_hidden {
                    self.nav_tab = NavTab::Dashboard;
                    let select_task = self.update(Message::SelectPool(PoolKind::Agy));
                    let win_task = self.reveal_window_task();
                    let full_task = if !self.refresh_in_flight {
                        self.periodic_snapshot_task()
                    } else {
                        Task::none()
                    };
                    return Task::batch([select_task, win_task, full_task]);
                }
                Task::none()
            }
            Message::SelectNav(tab) => {
                let returning = tab == NavTab::Dashboard && self.nav_tab != NavTab::Dashboard;
                self.nav_tab = tab;
                if tab != NavTab::Dashboard {
                    self.rename_focus_key = None;
                }
                if tab == NavTab::Install {
                    self.install_status_task()
                } else if returning {
                    // The CLI may have been installed or the MCP config changed meanwhile.
                    self.gemini_mcp_read_task()
                } else {
                    Task::none()
                }
            }
            Message::ToggleTheme => {
                self.theme_mode = self.theme_mode.toggle();
                Task::none()
            }
            Message::StartServer => {
                let pool = self.selected_pool;
                self.busy_action = Some("서버 시작 중...".to_string());
                Task::perform(backend::server_start(pool), Message::ActionFinished)
            }
            Message::StopServer => {
                let pool = self.selected_pool;
                self.busy_action = Some("서버 중지 중...".to_string());
                Task::perform(backend::server_stop(pool), Message::ActionFinished)
            }
            Message::RestartServer => {
                let pool = self.selected_pool;
                self.busy_action = Some("서버 재시작 중...".to_string());
                Task::perform(backend::server_restart(pool), Message::ActionFinished)
            }
            Message::ReloadPool => {
                let pool = self.selected_pool;
                self.busy_action = Some("사용량 새로고침 중...".to_string());
                Task::perform(backend::reload_pool(pool), Message::ActionFinished)
            }
            Message::UseAccount(n, name) => {
                let pool = self.selected_pool;
                self.busy_action = Some(format!("계정 \"{name}\" 전환 중..."));
                Task::perform(backend::account_use(pool, n, name), Message::ActionFinished)
            }
            Message::UseAuto => {
                let pool = self.selected_pool;
                self.busy_action = Some("자동 선택 복귀 중...".to_string());
                Task::perform(backend::account_use_auto(pool), Message::ActionFinished)
            }
            Message::ToggleAccountEnabled(n, name, enable) => {
                let pool = self.selected_pool;
                self.busy_action = Some(format!(
                    "계정 \"{name}\" {} 중...",
                    if enable { "켜기" } else { "끄기" }
                ));
                Task::perform(
                    backend::account_set_enabled(pool, n, name, enable),
                    Message::ActionFinished,
                )
            }
            Message::MovePriorityUp(n, name) => {
                let pool = self.selected_pool;
                // `None`: nothing to move (already #1 or unknown) — never send "auto" by accident.
                let Some(target) = compute_move_priority(&self.detail.accounts, &name, true) else {
                    return Task::none();
                };
                self.busy_action = Some(format!("계정 \"{name}\" 우선순위 올리는 중..."));
                Task::perform(
                    backend::account_set_priority(pool, n, name, Some(target)),
                    Message::ActionFinished,
                )
            }
            Message::MovePriorityDown(n, name) => {
                let pool = self.selected_pool;
                let Some(target) = compute_move_priority(&self.detail.accounts, &name, false) else {
                    return Task::none();
                };
                self.busy_action = Some(format!("계정 \"{name}\" 우선순위 내리는 중..."));
                Task::perform(
                    backend::account_set_priority(pool, n, name, Some(target)),
                    Message::ActionFinished,
                )
            }
            Message::ClearPriority(n, name) => {
                let pool = self.selected_pool;
                self.busy_action = Some(format!("계정 \"{name}\" 우선순위 해제 중..."));
                Task::perform(
                    backend::account_set_priority(pool, n, name, None),
                    Message::ActionFinished,
                )
            }
            Message::RequestRemoveAccount(n, name) => {
                self.confirm_modal = Some(ConfirmAction::RemoveAccount {
                    pool: self.selected_pool,
                    n,
                    name,
                });
                Task::none()
            }
            Message::OpenReauthModal(name) => {
                if self.is_remote_client() {
                    self.push_toast(
                        "원격 풀에 연결된 동안에는 이 PC에서 계정을 재인증할 수 없습니다 (원격 서버에서 진행하세요).",
                        true,
                    );
                    return Task::none();
                }
                let reauthable = self
                    .detail
                    .accounts
                    .iter()
                    .any(|a| a.name == name && a.can_reauth);
                if !reauthable {
                    self.push_toast(format!("계정 \"{name}\"은 재인증할 수 없습니다."), true);
                    return Task::none();
                }
                self.close_add_modal();
                let seq = self.bump_modal_seq();
                self.add_modal = Some(AddAccountModalState::for_reauth(self.selected_pool, name, seq));
                Task::none()
            }
            Message::StartRenameAccount {
                account_id,
                current_name,
            } => {
                if self.busy_action.is_some() || self.is_remote_client() {
                    return Task::none();
                }
                let input_id = iced::widget::Id::new("account-rename-input");
                self.rename_edit = Some(RenameAccountState {
                    pool: self.selected_pool,
                    account_id,
                    original_name: current_name.clone(),
                    draft: current_name,
                    error: None,
                    input_id: input_id.clone(),
                });
                Task::batch([
                    iced::widget::operation::focus(input_id.clone()),
                    iced::widget::operation::select_all(input_id),
                ])
            }
            Message::RenameAccountDraftChanged(val) => {
                if let Some(ref mut edit) = self.rename_edit {
                    edit.draft = val;
                    edit.error = None;
                }
                Task::none()
            }
            Message::CommitRenameAccount => {
                if self.busy_action.is_some() {
                    return Task::none();
                }
                let (pool, account_id, original_name, validated) = {
                    let Some(edit) = self.rename_edit.as_ref() else {
                        return Task::none();
                    };
                    let peers = self
                        .detail
                        .accounts
                        .iter()
                        .filter(|a| !edit.matches_card(self.detail.pool, a))
                        .map(|a| a.name.as_str());
                    let validated =
                        teamproxy_core::config::validate_account_name_against(&edit.draft, peers);
                    (
                        edit.pool,
                        edit.account_id.clone(),
                        edit.original_name.clone(),
                        validated,
                    )
                };
                match validated {
                    Err(msg) => {
                        let focus_id = if let Some(ref mut edit) = self.rename_edit {
                            edit.error = Some(msg);
                            Some(edit.input_id.clone())
                        } else {
                            None
                        };
                        focus_id
                            .map(iced::widget::operation::focus)
                            .unwrap_or_else(Task::none)
                    }
                    Ok(validated) => {
                        self.rename_edit = None;
                        if validated == original_name {
                            return Task::none();
                        }
                        self.busy_action = Some("계정 이름을 변경하는 중...".to_string());
                        Task::perform(
                            backend::account_rename(pool, account_id, original_name, validated),
                            Message::ActionFinished,
                        )
                    }
                }
            }
            Message::CancelRenameAccount => {
                self.rename_edit = None;
                Task::none()
            }
            Message::OpenAddAccountModal => {
                if self.is_remote_client() {
                    self.push_toast(
                        "원격 풀에 연결된 동안에는 이 PC에 계정을 추가할 수 없습니다 (원격 서버에서 추가하거나 연결을 해제하세요).",
                        true,
                    );
                    return Task::none();
                }
                self.close_add_modal();
                let suggested = if self.selected_pool == PoolKind::Gateway {
                    backend::suggest_account_name_with_prefix(
                        DEFAULT_GATEWAY_PRESET.id(),
                        &self.detail.accounts,
                    )
                } else {
                    backend::suggest_next_account_name(self.selected_pool, &self.detail.accounts)
                };
                let seq = self.bump_modal_seq();
                self.add_modal = Some(AddAccountModalState::new(self.selected_pool, suggested, seq));
                iced::widget::operation::focus(ACCOUNT_FIRST_FIELD)
            }
            Message::CloseAddAccountModal => {
                self.close_add_modal();
                Task::none()
            }
            Message::SetAddAccountTab(tab) => {
                if let Some(ref mut modal) = self.add_modal {
                    if tab == AddAccountTab::ApiKey && !modal.api_key_tab_available() {
                        return Task::none();
                    }
                    modal.tab = tab;
                    if matches!(modal.flow, LoginFlowState::Error(_)) {
                        modal.flow = LoginFlowState::Idle;
                    }
                }
                Task::none()
            }
            Message::AddModalNameChanged(val) => {
                if let Some(ref mut modal) = self.add_modal {
                    // A reauth is bound to its target account; its name is locked.
                    if !modal.is_reauth {
                        modal.account_name = val;
                    }
                }
                Task::none()
            }
            Message::AddModalDeviceAuthToggled(val) => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.device_auth = val;
                }
                Task::none()
            }
            Message::AddModalImportFileChanged(val) => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.import_file = val;
                }
                Task::none()
            }
            Message::AddModalApiKeyChanged(val) => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.api_key = val;
                }
                Task::none()
            }
            Message::AddModalToggleShowApiKey => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.show_api_key = !modal.show_api_key;
                }
                Task::none()
            }
            Message::AddModalManualCodeChanged(val) => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.manual_code_input = val;
                }
                Task::none()
            }
            Message::StartBrowserLogin => {
                if self.busy_action.is_some()
                    || self
                        .add_modal
                        .as_ref()
                        .is_none_or(|m| matches!(m.flow, LoginFlowState::Waiting { .. }))
                {
                    return Task::none();
                }
                // A login that needs the CLI (Agy without a custom OAuth client) cannot start
                // until it is installed; the modal's button is disabled, Enter lands here.
                if self
                    .modal_login_preflight()
                    .is_some_and(|pf| !pf.login_allowed())
                {
                    return Task::none();
                }
                self.cancel_active_login();
                let seq = self.bump_modal_seq();
                let Some(ref mut modal) = self.add_modal else {
                    return Task::none();
                };
                modal.seq = seq;
                let pool = modal.pool;
                let preferred_name = Some(modal.account_name.clone());
                let reauth_target = modal.reauth_target();
                let device_auth = modal.device_auth;
                modal.manual_code_input.clear();
                modal.flow = LoginFlowState::Waiting {
                    auth_url: None,
                    user_code: None,
                    supports_manual_code: pool == PoolKind::Anthropic,
                    status_text: "브라우저 로그인을 시작하는 중...".to_string(),
                };
                let (tx, rx) = oneshot::channel::<String>();
                self.manual_code_tx = Some(Arc::new(Mutex::new(Some(tx))));
                let stream = backend::start_browser_login_stream(
                    pool,
                    preferred_name,
                    device_auth,
                    reauth_target,
                    rx,
                );
                let (task, handle) =
                    Task::run(stream, move |ev| Message::LoginEvent(seq, ev)).abortable();
                self.active_login_handle = Some(handle);
                task
            }
            Message::SubmitManualAuthCode => {
                if !matches!(
                    self.add_modal.as_ref().map(|m| &m.flow),
                    Some(LoginFlowState::Waiting { supports_manual_code: true, .. })
                ) {
                    return Task::none();
                }
                if let Err(err) = self.submit_manual_code_now() {
                    if let Some(AddAccountModalState {
                        flow: LoginFlowState::Waiting { status_text, supports_manual_code, .. },
                        manual_code_input, ..
                    }) = &mut self.add_modal {
                        *supports_manual_code = manual_code_input.trim().is_empty();
                        *status_text = err;
                    }
                }
                Task::none()
            }
            Message::LoginEvent(seq, ev) => {
                let show_error = matches!(ev, LoginStreamEvent::Finished(Err(_)))
                    && self.add_modal.as_ref().is_some_and(|m| m.seq == seq);
                if self.apply_login_event(seq, ev) {
                    self.full_snapshot_task()
                } else if show_error {
                    iced::widget::operation::snap_to_end(ACCOUNT_FORM_SCROLL)
                } else {
                    Task::none()
                }
            }
            Message::SubmitImportAccount => {
                let seq = self.bump_modal_seq();
                let Some(ref mut modal) = self.add_modal else {
                    return Task::none();
                };
                modal.seq = seq;
                let pool = modal.pool;
                let name = Some(modal.account_name.clone());
                let file = Some(modal.import_file.clone());
                let reauth_target = modal.reauth_target();
                self.set_modal_busy("기존 CLI 로그인 가져오는 중...");
                self.run_modal_submission(
                    seq,
                    backend::import_existing_cli_account(pool, name, file, reauth_target),
                )
            }
            Message::SubmitApiKeyAccount => {
                let seq = self.bump_modal_seq();
                let Some(ref mut modal) = self.add_modal else {
                    return Task::none();
                };
                if !modal.api_key_tab_available() {
                    return Task::none();
                }
                modal.seq = seq;
                let pool = modal.pool;
                let name = modal.account_name.clone();
                let api_key = modal.api_key.clone();
                self.set_modal_busy("API 키 계정 추가 중...");
                self.run_modal_submission(seq, backend::add_api_key_account(pool, name, api_key))
            }
            Message::ByokEnableAuto => {
                let pool = self.selected_pool;
                self.busy_action = Some("BYOK 켜고 고정키 준비 중...".to_string());
                Task::perform(backend::byok_enable_auto(pool), move |res| {
                    Message::ByokEnableFinished(pool, res)
                })
            }
            Message::ByokEnableFinished(pool, res) => {
                self.busy_action = None;
                match res {
                    Ok(out) => {
                        // Apply to the pool the action ran for; the user may have switched pools.
                        let target = if self.detail.pool == pool {
                            Some(&mut self.detail)
                        } else {
                            self.detail_cache.get_mut(&pool)
                        };
                        if let Some(detail) = target {
                            detail.byok.enabled = out.enabled;
                            // A remote host leaves its key out of the answer: keep the known
                            // key state rather than showing "no key".
                            if !out.api_key.is_empty() {
                                detail.byok.has_key = true;
                                detail.byok.api_key = out.api_key;
                            }
                            detail.byok.base_url = out.base_url;
                        }
                        if self.detail.pool == pool {
                            self.detail_cache.insert(pool, self.detail.clone());
                        }
                        // Snapshots issued before this action carry the old BYOK state.
                        self.pool_data_seq.insert(pool, self.selected_seq);
                        if out.generated && self.selected_pool == pool {
                            self.show_byok_key = true;
                        }
                        self.push_toast(out.message, false);
                    }
                    Err(err) => {
                        self.push_toast(err, true);
                    }
                }
                self.full_snapshot_task()
            }
            Message::ByokDisable => {
                let pool = self.selected_pool;
                self.busy_action = Some("BYOK 끄는 중...".to_string());
                Task::perform(backend::byok_disable_keep_key(pool), Message::ActionFinished)
            }
            Message::RequestByokRotate => {
                self.confirm_modal = Some(ConfirmAction::RotateByokKey {
                    pool: self.selected_pool,
                });
                Task::none()
            }
            Message::ToggleShowByokKey => {
                self.show_byok_key = !self.show_byok_key;
                Task::none()
            }
            Message::ToggleByokAllowLocal(allow) => {
                let pool = self.selected_pool;
                self.busy_action = Some("BYOK 로컬 설정 변경 중...".to_string());
                Task::perform(
                    backend::byok_set_allow_local(pool, allow),
                    Message::ActionFinished,
                )
            }
            Message::ToggleShowSharedByokKey => {
                self.show_shared_byok_key = !self.show_shared_byok_key;
                Task::none()
            }
            Message::RequestSharedByokRotate => {
                self.confirm_modal = Some(ConfirmAction::RotateSharedByokKey);
                Task::none()
            }
            Message::SharedByokUserChanged(val) => {
                self.shared_auth_revision = self.shared_auth_revision.saturating_add(1);
                self.shared_auth_user_input = val;
                self.shared_auth_user_dirty = true;
                Task::none()
            }
            Message::SharedByokPasswordChanged(val) => {
                self.shared_auth_revision = self.shared_auth_revision.saturating_add(1);
                self.shared_auth_pass_input = val;
                Task::none()
            }
            Message::SubmitSharedByokAuth => {
                let user = self.shared_auth_user_input.clone();
                let pass = self.shared_auth_pass_input.clone();
                self.busy_action = Some("전 풀 공통 Basic Auth 저장 중...".to_string());
                let revision = self.shared_auth_revision;
                Task::perform(backend::shared_byok_set_auth(user, pass), move |res| {
                    Message::SharedByokActionFinished(
                        Some(revision),
                        "전 풀 공통 Basic Auth 인증을 저장했습니다 (6개 풀 즉시 반영).".to_string(),
                        res,
                    )
                })
            }
            Message::ClearSharedByokAuth => {
                self.busy_action = Some("전 풀 공통 Basic Auth 해제 중...".to_string());
                let revision = self.shared_auth_revision;
                Task::perform(backend::shared_byok_clear_auth(), move |res| {
                    Message::SharedByokActionFinished(
                        Some(revision),
                        "전 풀 공통 Basic Auth 인증을 해제했습니다 (6개 풀 즉시 반영).".to_string(),
                        res,
                    )
                })
            }
            Message::ToggleSharedByokEnabled(enabled) => {
                self.busy_action = Some(if enabled {
                    "이 컴퓨터 공용 BYOK 켜는 중...".to_string()
                } else {
                    "이 컴퓨터 공용 BYOK 끄는 중...".to_string()
                });
                let ok_msg = shared_byok_toggle_toast(enabled);
                Task::perform(backend::shared_byok_set_enabled(enabled), move |res| {
                    Message::SharedByokActionFinished(None, ok_msg.to_string(), res)
                })
            }
            Message::SharedByokActionFinished(auth_revision, ok_msg, res) => {
                self.busy_action = None;
                match res {
                    Ok(shared) => {
                        self.shared_byok = shared;
                        // Snapshots issued before this action carry the old shared config.
                        self.shared_byok_seq = self.selected_seq;
                        if auth_revision == Some(self.shared_auth_revision) {
                            self.shared_auth_pass_input.clear();
                            self.shared_auth_user_dirty = false;
                        }
                        self.sync_shared_auth_user_input();
                        self.push_toast(ok_msg, false);
                    }
                    Err(err) => {
                        self.push_toast(err, true);
                    }
                }
                self.full_snapshot_task()
            }
            Message::ToggleRemoteEnabled(enable) => {
                let pool = self.selected_pool;
                self.busy_action = Some(if enable {
                    "Tailscale 원격 접속 켜는 중...".to_string()
                } else {
                    "Tailscale 원격 접속 끄는 중...".to_string()
                });
                Task::perform(
                    backend::remote_set_enabled(pool, enable),
                    Message::ActionFinished,
                )
            }
            Message::RequestRemoteRotateToken => {
                self.confirm_modal = Some(ConfirmAction::RotateRemoteToken {
                    pool: self.selected_pool,
                });
                Task::none()
            }
            Message::ToggleShowRemoteToken => {
                self.show_remote_token = !self.show_remote_token;
                Task::none()
            }
            Message::RemoteAllowLoginChanged(val) => {
                self.remote_login_revision = self.remote_login_revision.saturating_add(1);
                self.remote_allow_login_input = val;
                Task::none()
            }
            Message::SubmitRemoteAllowLogin => {
                let login = match backend::normalize_allow_login(&self.remote_allow_login_input) {
                    Ok(l) => l,
                    Err(e) => {
                        self.push_toast(e, true);
                        return Task::none();
                    }
                };
                let pool = self.selected_pool;
                self.busy_action = Some(format!("허용 로그인 {login} 추가 중..."));
                let revision = self.remote_login_revision;
                Task::perform(backend::remote_add_allow_login(pool, login), move |res| {
                    Message::RemoteAllowLoginFinished(pool, revision, res)
                })
            }
            Message::RemoteAllowLoginFinished(pool, revision, res) => {
                // Only a saved login clears the field, and only on the pool it was typed for: a
                // failure keeps the text to fix, and another pool's typing is never wiped.
                if res.is_ok() && self.selected_pool == pool && revision == self.remote_login_revision {
                    self.remote_allow_login_input.clear();
                }
                self.update(Message::ActionFinished(res))
            }
            Message::RemoveRemoteAllowLogin(login) => {
                let pool = self.selected_pool;
                self.busy_action = Some(format!("허용 로그인 {login} 삭제 중..."));
                Task::perform(
                    backend::remote_remove_allow_login(pool, login),
                    Message::ActionFinished,
                )
            }
            Message::RemoteClientUrlChanged(val) => {
                self.remote_client_url_input = val;
                Task::none()
            }
            Message::RemoteClientTokenChanged(val) => {
                self.remote_token_revision = self.remote_token_revision.saturating_add(1);
                self.remote_client_token_input = val;
                Task::none()
            }
            Message::SubmitRemoteClientConnect => {
                let pool = self.selected_pool;
                let url = self.remote_client_url_input.clone();
                let token = self.remote_client_token_input.clone();
                self.busy_action = Some("원격 풀 연결 확인 중...".to_string());
                let revision = self.remote_token_revision;
                Task::perform(backend::remote_connect_client(pool, url, token), move |res| {
                    Message::RemoteClientConnectFinished(pool, revision, res)
                })
            }
            Message::RemoteClientConnectFinished(pool, revision, res) => {
                // A failed connect keeps the typed token so the user can fix the URL and retry;
                // a late result for a pool no longer selected never clears the token being typed
                // for the current one.
                if res.is_ok() && self.selected_pool == pool && revision == self.remote_token_revision {
                    self.remote_client_token_input.clear();
                }
                self.update(Message::ActionFinished(res))
            }
            Message::DisconnectRemoteClient => {
                let pool = self.selected_pool;
                self.busy_action = Some("원격 풀 연결 해제 중...".to_string());
                Task::perform(
                    backend::remote_disconnect_client(pool),
                    Message::ActionFinished,
                )
            }
            Message::ToggleInstallWithService(val) => {
                self.install_with_service = val;
                Task::none()
            }
            Message::RunInstall => {
                let with_svc = self.install_with_service;
                self.busy_action = Some("CLI 명령 및 서비스 설치 중...".to_string());
                Task::perform(
                    backend::install_cli_and_services(with_svc),
                    Message::ActionFinished,
                )
            }
            Message::RequestUninstall(purge) => {
                self.confirm_modal = Some(ConfirmAction::UninstallAll { purge });
                Task::none()
            }
            Message::RefreshExternalClis => self.external_cli_scan_task(),
            Message::ExternalClisLoaded(seq, scan) => {
                self.apply_external_cli_scan(seq, *scan);
                self.start_pending_cli_auto_install()
            }
            Message::StartCliInstall(pool) => self.start_cli_install(pool),
            Message::CancelCliInstall(pool) => {
                if let Some(flag) = self.cli_install_cancel.get(&pool) {
                    flag.store(true, Ordering::SeqCst);
                }
                Task::none()
            }
            Message::UpdateScheduleTick => self.start_automatic_check(),
            Message::CheckForUpdate => self.start_update_check(true),
            Message::UpdateCheckFinished { seq, manual, result } => {
                self.apply_update_check(seq, manual, result)
            }
            Message::UpdateProgressTick => {
                self.self_update.poll_progress();
                Task::none()
            }
            Message::CancelUpdate => {
                if let Some(flag) = &self.self_update.cancel {
                    flag.store(true, Ordering::SeqCst);
                }
                Task::none()
            }
            Message::UpdateInstallFinished { seq, version, result } => {
                self.apply_update_install(seq, version, result)
            }
            Message::ToggleAutoUpdate(enable) => {
                let su = &mut self.self_update;
                if self.quitting || su.pending_auto_update.is_some() || su.auto_update == enable {
                    return Task::none();
                }
                su.pending_auto_update = Some(enable);
                su.auto_update_error = None;
                if !enable {
                    su.auto_update = false;
                    su.stop_automatic_work();
                }
                Task::perform(
                    backend::persist_gui_preferences(move |p| p.auto_update = enable),
                    Message::AutoUpdateSaved,
                )
            }
            Message::AutoUpdateSaved(result) => {
                let su = &mut self.self_update;
                let Some(enable) = su.pending_auto_update.take() else {
                    return Task::none();
                };
                if let Err(err) = result {
                    su.auto_update = !enable;
                    let error = format!("자동 업데이트 설정을 저장하지 못했습니다. {}", redact_log_line(&err));
                    su.auto_update_error = Some(error.clone());
                    self.push_toast(error, true);
                    return Task::none();
                }
                su.auto_update = enable;
                self.start_automatic_check()
            }
            Message::DeferUpdate => {
                self.self_update.deferred = true;
                Task::none()
            }
            Message::RestartForUpdate => self.start_restart_for_update(),
            Message::UpdateRestartPrepared { saved } => {
                if !self.self_update.restarting {
                    return Task::none();
                }
                self.finish_restart_for_update(saved)
            }
            Message::UpdatePrefsSaved(res) => {
                if let Err(e) = res {
                    self.push_toast(e, true);
                }
                Task::none()
            }
            Message::CliInstallLogTick => {
                self.copy_cli_install_logs();
                Task::none()
            }
            Message::CliInstallFinished(pool, res) => {
                self.apply_cli_install_finished(pool, res);
                self.start_next_queued_cli_install()
            }
            Message::SetCliPreflightSkipped(skipped) => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.cli_preflight_skipped = skipped;
                }
                Task::none()
            }
            Message::ConfirmModalCancel => {
                self.confirm_modal = None;
                Task::none()
            }
            Message::EscapePressed { captured } => {
                if captured {
                    if self.confirm_modal.is_none()
                        && self.add_modal.is_none()
                        && self.rename_edit.is_some()
                    {
                        self.rename_edit = None;
                    }
                } else if self.confirm_modal.is_some() {
                    self.confirm_modal = None;
                } else if self.add_modal.is_some() {
                    self.close_add_modal();
                } else if self.rename_edit.is_some() {
                    self.rename_edit = None;
                } else if self.rename_focus_key.is_some() {
                    self.rename_focus_key = None;
                }
                Task::none()
            }
            Message::FocusNextWidget => {
                if self.cycle_dashboard_rename_focus(true) {
                    Task::none()
                } else {
                    iced::widget::operation::focus_next()
                }
            }
            Message::FocusPrevWidget => {
                if self.cycle_dashboard_rename_focus(false) {
                    Task::none()
                } else {
                    iced::widget::operation::focus_previous()
                }
            }
            Message::ActivateRenameShortcut { require_focus } => {
                self.activate_keyboard_rename(require_focus)
            }
            Message::ConfirmModalProceed => {
                let Some(action) = self.confirm_modal.take() else {
                    return Task::none();
                };
                match action {
                    ConfirmAction::RemoveAccount { pool, n, name } => {
                        self.busy_action = Some(format!("계정 \"{name}\" 제거 중..."));
                        Task::perform(backend::account_remove(pool, n, name), Message::ActionFinished)
                    }
                    ConfirmAction::RotateByokKey { pool } => {
                        self.show_byok_key = true;
                        self.busy_action = Some("BYOK 고정키 재발급 중...".to_string());
                        Task::perform(backend::byok_rotate(pool), Message::ActionFinished)
                    }
                    ConfirmAction::RotateSharedByokKey => {
                        self.show_shared_byok_key = true;
                        self.busy_action = Some("전 풀 공통 BYOK 마스터 키 재발급 중...".to_string());
                        Task::perform(backend::shared_byok_rotate(), |res| {
                            Message::SharedByokActionFinished(
                                None,
                                "전 풀 공통 BYOK 마스터 키를 재발급했습니다 (6개 풀 즉시 반영)."
                                    .to_string(),
                                res,
                            )
                        })
                    }
                    ConfirmAction::RotateRemoteToken { pool } => {
                        self.show_remote_token = true;
                        self.busy_action = Some("원격 토큰 재발급 중...".to_string());
                        Task::perform(backend::remote_rotate_token(pool), Message::ActionFinished)
                    }
                    ConfirmAction::UninstallAll { purge } => {
                        self.busy_action = Some("CLI 및 서비스 제거 중...".to_string());
                        Task::perform(
                            backend::uninstall_cli_and_services(purge),
                            Message::ActionFinished,
                        )
                    }
                }
            }
            Message::CopyText(value, label) => {
                self.push_toast(format!("{label} 클립보드에 복사했습니다."), false);
                iced::clipboard::write(value)
            }
            Message::OpenUrl(url) => {
                if let Err(e) = open_browser(&url) {
                    self.push_toast(format!("브라우저 열기 실패: {e}"), true);
                } else {
                    self.push_toast("브라우저에서 로그인 페이지를 열었습니다.", false);
                }
                Task::none()
            }
            Message::ActionFinished(res) => {
                // The busy indicator is cleared, so no modal owns it any more.
                self.busy_action = None;
                self.modal_busy_owned = false;
                match res {
                    Ok(msg) => self.push_toast(msg, false),
                    Err(err) => self.push_toast(err, true),
                }
                self.refresh_after_action()
            }
            Message::AutostartPoolsFinished(res) => {
                self.autostart_running = false;
                // Background boot autostart never sets `busy_action` or `modal_busy_owned`,
                // so completing it must not prematurely clear an active user action.
                match res {
                    Ok(msg) => self.push_toast(msg, false),
                    Err(err) => self.push_toast(err, true),
                }
                self.refresh_after_action()
            }
            Message::DismissToast => {
                self.toast = None;
                Task::none()
            }
            Message::CodexDotRefresh => self.codex_dot_read_task(),
            Message::CodexDotStatusLoaded(seq, snap) => {
                self.codex_dot.apply_status(seq, *snap);
                self.sync_tray_codex_dot();
                Task::none()
            }
            Message::CodexDotEnabledSynced(enabled) => {
                self.codex_dot.sync_in_flight = false;
                if !self.codex_dot.saving {
                    self.codex_dot.cached_enabled = enabled;
                    if let Some(ref mut st) = self.codex_dot.status {
                        st.enabled = enabled;
                    }
                    self.sync_tray_codex_dot();
                }
                Task::none()
            }
            Message::CodexDotToggle(enable) => {
                if self.codex_dot.saving {
                    return Task::none();
                }
                self.codex_dot.saving = true;
                self.codex_dot.reading = false;
                self.codex_dot.seq = self.codex_dot.seq.saturating_add(1);
                let notice = if enable {
                    "ChatGPT Dot 연동을 켰습니다 (일반 Codex 계정·API는 사용하지 않습니다)."
                } else {
                    "ChatGPT Dot 연동을 껐습니다 (기존 Codex 계정 풀로 복귀)."
                };
                Task::perform(backend::codex_dot_set_enabled(enable), move |res| {
                    Message::CodexDotWriteFinished(res, notice)
                })
            }
            Message::CodexDotProbeEgo => {
                if self.codex_dot.probing_ego || self.codex_dot.saving {
                    return Task::none();
                }
                self.codex_dot.probing_ego = true;
                self.codex_dot.reading = false;
                self.codex_dot.seq = self.codex_dot.seq.saturating_add(1);
                Task::perform(backend::codex_dot_probe_ego(), Message::CodexDotProbeFinished)
            }
            Message::CodexDotProbeFinished(result) => {
                self.codex_dot.probing_ego = false;
                match result {
                    Ok(snap) => {
                        let summary = format!(
                            "EGO ChatGPT Dot 연결 확인 완료 ({} · {})",
                            snap.ego_status
                                .masked_email
                                .as_deref()
                                .unwrap_or("로그인 확인됨"),
                            snap.ego_status.plan.as_deref().unwrap_or("활성"),
                        );
                        self.codex_dot.install_snapshot(snap, false);
                        self.push_toast(summary, false);
                    }
                    Err(err) => {
                        self.push_toast(err, true);
                    }
                }
                Task::none()
            }
            Message::CodexDotToggleAdvanced => {
                self.codex_dot.show_advanced_tunnel = !self.codex_dot.show_advanced_tunnel;
                Task::none()
            }
            Message::CodexDotTransportSelected(mode) => {
                self.codex_dot.transport_input = mode;
                if mode == teamproxy_core::dot_bridge::DotTransportMode::Tunnel {
                    self.codex_dot.show_advanced_tunnel = true;
                }
                if self.codex_dot.saving {
                    return Task::none();
                }
                self.codex_dot.saving = true;
                self.codex_dot.reading = false;
                self.codex_dot.seq = self.codex_dot.seq.saturating_add(1);
                let patch = teamproxy_server::dot_adapter::DotConfigPatch {
                    transport: Some(mode),
                    ..Default::default()
                };
                let notice = match mode {
                    teamproxy_core::dot_bridge::DotTransportMode::Ego => {
                        "EGO 브라우저 직결(무설정) 모드로 전환했습니다."
                    }
                    teamproxy_core::dot_bridge::DotTransportMode::Tunnel => {
                        "순수 Rust 내장 터널(서버용) 모드로 전환했습니다."
                    }
                };
                Task::perform(backend::codex_dot_save_config(patch), move |res| {
                    Message::CodexDotWriteFinished(res, notice)
                })
            }
            Message::CodexDotTunnelIdChanged(val) => {
                self.codex_dot.tunnel_id_input = val;
                self.codex_dot.tunnel_id_dirty = true;
                Task::none()
            }
            Message::CodexDotOrgIdChanged(val) => {
                self.codex_dot.org_id_input = val;
                self.codex_dot.org_id_dirty = true;
                Task::none()
            }
            Message::CodexDotApiKeyChanged(val) => {
                self.codex_dot.api_key_input = val;
                Task::none()
            }
            Message::CodexDotModelSelected(model) => {
                let clamped = teamproxy_core::dot_bridge::clamp_dot_effort(
                    &model,
                    Some(&self.codex_dot.effort_input),
                    teamproxy_core::dot_bridge::DEFAULT_DOT_EFFORT,
                );
                self.codex_dot.model_input = model.clone();
                self.codex_dot.model_dirty = true;
                self.codex_dot.effort_input = clamped.clone();
                self.codex_dot.effort_dirty = true;
                if self.codex_dot.status.is_none() || self.codex_dot.saving {
                    return Task::none();
                }
                self.codex_dot.saving = true;
                self.codex_dot.reading = false;
                self.codex_dot.seq = self.codex_dot.seq.saturating_add(1);
                let patch = teamproxy_server::dot_adapter::DotConfigPatch {
                    default_dot_model: Some(model),
                    default_effort: Some(clamped),
                    ..Default::default()
                };
                Task::perform(backend::codex_dot_save_config(patch), |res| {
                    Message::CodexDotWriteFinished(res, "기본 서브레인 모델을 변경했습니다.")
                })
            }
            Message::CodexDotEffortSelected(eff) => {
                self.codex_dot.effort_input = eff.clone();
                self.codex_dot.effort_dirty = true;
                if self.codex_dot.status.is_none() || self.codex_dot.saving {
                    return Task::none();
                }
                self.codex_dot.saving = true;
                self.codex_dot.reading = false;
                self.codex_dot.seq = self.codex_dot.seq.saturating_add(1);
                let patch = teamproxy_server::dot_adapter::DotConfigPatch {
                    default_dot_model: Some(self.codex_dot.selected_model().to_string()),
                    default_effort: Some(eff),
                    ..Default::default()
                };
                Task::perform(backend::codex_dot_save_config(patch), |res| {
                    Message::CodexDotWriteFinished(res, "기본 추론 강도를 변경했습니다.")
                })
            }
            Message::CodexDotSaveConfig => {
                if self.codex_dot.saving {
                    return Task::none();
                }
                self.codex_dot.saving = true;
                self.codex_dot.reading = false;
                self.codex_dot.seq = self.codex_dot.seq.saturating_add(1);
                let patch = teamproxy_server::dot_adapter::DotConfigPatch {
                    enabled: None,
                    transport: Some(self.codex_dot.selected_transport()),
                    ego_profile_id: None,
                    tunnel_id: Some(self.codex_dot.tunnel_id_input.clone()),
                    organization_id: Some(self.codex_dot.org_id_input.clone()),
                    api_key: (!self.codex_dot.api_key_input.trim().is_empty())
                        .then(|| self.codex_dot.api_key_input.clone()),
                    clear_api_key: false,
                    default_dot_model: Some(self.codex_dot.selected_model().to_string()),
                    default_effort: Some(self.codex_dot.selected_effort().to_string()),
                    auto_start_tunnel: None,
                    tunnel_health_port: None,
                    turn_timeout_secs: None,
                };
                Task::perform(backend::codex_dot_save_config(patch), |res| {
                    Message::CodexDotWriteFinished(res, "ChatGPT Dot 연동 설정을 저장했습니다.")
                })
            }
            Message::CodexDotClearApiKey => {
                if self.codex_dot.saving {
                    return Task::none();
                }
                self.codex_dot.saving = true;
                self.codex_dot.reading = false;
                self.codex_dot.seq = self.codex_dot.seq.saturating_add(1);
                let patch = teamproxy_server::dot_adapter::DotConfigPatch {
                    clear_api_key: true,
                    ..Default::default()
                };
                Task::perform(backend::codex_dot_save_config(patch), |res| {
                    Message::CodexDotWriteFinished(res, "저장된 런타임 API 키를 삭제했습니다.")
                })
            }
            Message::CodexDotRestartTunnel => {
                if self.codex_dot.saving {
                    return Task::none();
                }
                self.codex_dot.saving = true;
                self.codex_dot.reading = false;
                self.codex_dot.seq = self.codex_dot.seq.saturating_add(1);
                Task::perform(backend::codex_dot_restart_tunnel(), |res| {
                    Message::CodexDotWriteFinished(res, "순수 Rust 내장 터널 재연결을 요청했습니다.")
                })
            }
            Message::CodexDotResetOwner => {
                if self.codex_dot.saving {
                    return Task::none();
                }
                self.codex_dot.saving = true;
                self.codex_dot.reading = false;
                self.codex_dot.seq = self.codex_dot.seq.saturating_add(1);
                Task::perform(backend::codex_dot_reset_owner(), |res| {
                    Message::CodexDotWriteFinished(res, "ChatGPT 소유자 핀을 초기화했습니다.")
                })
            }
            Message::CodexDotWriteFinished(result, ok_notice) => {
                self.codex_dot.saving = false;
                match result {
                    Ok(snap) => {
                        let warn_not_ready = snap.enabled && !snap.ready;
                        let msg = match (warn_not_ready, snap.not_ready_reason_ko.as_deref()) {
                            (true, Some(reason)) => format!("{ok_notice} ({reason})"),
                            _ => ok_notice.to_string(),
                        };
                        self.codex_dot.install_snapshot(snap, true);
                        self.sync_tray_codex_dot();
                        self.push_toast(msg, false);
                    }
                    Err(err) => {
                        self.sync_tray_codex_dot();
                        self.push_toast(err, true);
                    }
                }
                Task::none()
            }
        }
    }
}

pub(crate) fn shared_byok_toggle_toast(enabled: bool) -> &'static str {
    if enabled {
        "이 컴퓨터 공용 BYOK를 켰습니다 (개별 설정이 없는 풀에 즉시 반영)."
    } else {
        "이 컴퓨터 공용 BYOK를 껐습니다 (자체 고정 API 키가 있는 개별 풀만 유지되며, 키가 없는 풀은 비활성화됩니다)."
    }
}

/// Target priority when clicking ▲ (up) or ▼ (down) on an account card; `None` means there is
/// nothing to do (unknown account, or ▲ on an account already at the top `#1`/below). ▲ always
/// lowers the number and ▼ always raises it, so a click never moves a card the wrong way.
pub fn compute_move_priority(
    accounts: &[AccountCardVm],
    name: &str,
    move_up: bool,
) -> Option<i64> {
    let current = accounts.iter().find(|a| a.name == name)?;
    let max_prio = accounts
        .iter()
        .filter_map(|a| a.priority)
        .max()
        .unwrap_or(0);
    if move_up {
        match current.priority {
            Some(p) if p <= 1 => None,
            Some(p) => Some(p - 1),
            None => Some(1),
        }
    } else {
        match current.priority {
            Some(p) => Some(p.saturating_add(1)),
            None => Some(max_prio.saturating_add(1).max(2)),
        }
    }
}

/// Hiding the window (close-to-tray, `--minimized` start) is only allowed while a tray icon
/// exists to restore it; otherwise the app would keep running with no way back to the window.
pub fn window_can_hide(tray_available: bool) -> bool {
    tray_available
}

/// Six-pool usage totals, summed only from each pool's own overview summary (one entry per
/// pool, never the detail caches), so refreshes and pool selection cannot inflate them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AllPoolUsage {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Pools whose summary carries numbers (live or saved).
    pub pools_reported: usize,
    /// Pools with numbers for only some of their accounts.
    pub pools_partial: usize,
    /// Pools with registered accounts but no usable numbers (old server, offline, no snapshot).
    pub pools_unknown: usize,
    /// Pools whose numbers come from a stopped pool's saved snapshot.
    pub pools_saved: usize,
    pub accounts_tokens_unreported: usize,
}

impl AllPoolUsage {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

pub fn all_pool_usage(overviews: &[PoolOverview]) -> AllPoolUsage {
    let mut out = AllPoolUsage::default();
    let mut seen = Vec::with_capacity(overviews.len());
    for ov in overviews {
        if seen.contains(&ov.pool) {
            continue;
        }
        seen.push(ov.pool);
        let u = &ov.usage;
        if u.has_data() {
            out.pools_reported += 1;
            out.pools_partial += usize::from(u.is_partial());
            out.pools_saved += usize::from(u.source == backend::UsageSource::Saved);
            out.requests = out.requests.saturating_add(u.requests);
            out.input_tokens = out.input_tokens.saturating_add(u.input_tokens);
            out.output_tokens = out.output_tokens.saturating_add(u.output_tokens);
            out.accounts_tokens_unreported += u.accounts_tokens_unreported;
        } else if ov.total > 0
            || u.accounts_total > 0
            // A remote-client pool that cannot be reached has accounts we cannot see.
            || u.source == backend::UsageSource::RemoteOffline
        {
            out.pools_unknown += 1;
        }
    }
    out
}

/// The error banner offers one-click "지금 재인증" when a re-login fixes the account's error and
/// the credential lives on this computer (a remote-client pool's accounts are on the remote).
pub fn shows_inline_reauth(is_remote_client: bool, acct: &AccountCardVm) -> bool {
    !is_remote_client && acct.needs_reauth && acct.can_reauth
}

/// Removing an account writes the local config, which a remote-client pool does not own.
pub fn shows_remove_button(is_remote_client: bool) -> bool {
    !is_remote_client
}

/// Whether a Gateway account name is an auto-suggestion (`<preset>-<n>`, legacy `gateway-<n>`,
/// or empty) that a preset switch may replace, as opposed to a name the user typed.
fn is_auto_gateway_name(name: &str) -> bool {
    let name = name.trim();
    name.is_empty()
        || GatewayPreset::ALL
            .iter()
            .map(|p| p.id())
            .chain(["gateway"])
            .any(|prefix| {
                name.strip_prefix(prefix)
                    .and_then(|rest| rest.strip_prefix('-'))
                    .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
            })
}

pub fn mask_secret(raw: &str) -> String {
    if raw.is_empty() {
        return "(없음)".to_string();
    }
    let chars: Vec<char> = raw.chars().collect();
    if chars.len() <= 10 {
        return "*".repeat(chars.len());
    }
    let head: String = chars[..8].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}••••••••••••••••{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{ByokViewState, GaugeVm, HostSummary, RemoteViewState};

    fn sample_account(n: usize, name: &str, priority: Option<i64>, order: Option<usize>) -> AccountCardVm {
        AccountCardVm {
            n,
            id: format!("acc_{n}"),
            name: name.to_string(),
            plan: "max".to_string(),
            email_masked: "u***@example.com".to_string(),
            status_code: "active".to_string(),
            status_label: "활성".to_string(),
            order,
            priority,
            enabled: true,
            usable: true,
            is_active: order == Some(1),
            is_manual: false,
            active_requests: 0,
            error_message: None,
            needs_reauth: false,
            quota_stale: false,
            subscription_end: None,
            gauges: vec![GaugeVm {
                label: "5시간(Ses)".to_string(),
                percent: Some(35.0),
                reset_text: "2시간 10분 후 초기화".to_string(),
                note: None,
            }],
            weekly_reset_ms: None,
            session_reset_ms: None,
            reset_credits: None,
            gateway_preset: None,
            base_url: None,
            default_model: None,
            can_reauth: true,
            usage: None,
        }
    }

    fn sample_snapshot(pool: PoolKind) -> DashboardSnapshot {
        let accounts = vec![
            sample_account(1, "claude-1", Some(1), Some(1)),
            sample_account(2, "claude-2", Some(2), Some(2)),
            sample_account(3, "claude-3", None, Some(3)),
        ];
        DashboardSnapshot {
            overviews: PoolKind::ALL
                .iter()
                .map(|&p| PoolOverview {
                    pool: p,
                    port: p.default_port(),
                    running: p == pool,
                    usable: if p == pool { 3 } else { 0 },
                    total: if p == pool { 3 } else { 0 },
                    active_account: if p == pool { Some("claude-1".to_string()) } else { None },
                    manual_account: None,
                    pending_upgrade: None,
                    config_error: None,
                    usage: Default::default(),
                })
                .collect(),
            detail: PoolDetailSnapshot {
                pool,
                port: pool.default_port(),
                running: true,
                local_running: true,
                pid: Some(4242),
                config_path: "/tmp/teamclaude.json".to_string(),
                log_path: "/tmp/logs/claude.log".to_string(),
                active_account: Some("claude-1".to_string()),
                manual_account: None,
                pending_upgrade: None,
                config_error: None,
                usable: 3,
                total: 3,
                total_active_requests: 1,
                accounts,
                byok: ByokViewState::default(),
                remote: RemoteViewState::default(),
                host: HostSummary {
                    cpu_percent: Some(18.5),
                    mem_used_pct: Some(52.0),
                    mem_text: "16.0 / 32.0 GB".to_string(),
                },
                last_updated_ms: now_ms(),
            },
            shared_byok: SharedByokViewState::default(),
        }
    }

    /// A `SnapshotLoaded` for a freshly issued fetch (newer than anything applied so far).
    fn fresh_snapshot(st: &mut AppState, snap: DashboardSnapshot) -> Message {
        st.selected_seq += 1;
        Message::SnapshotLoaded {
            seq: st.selected_seq,
            snap: Box::new(snap),
        }
    }

    #[test]
    fn instant_cached_pool_switch_stale_seq_rejection_and_inflight_guard() {
        let mut st = AppState::initial();
        let claude_snap = sample_snapshot(PoolKind::Anthropic);
        let agy_snap = sample_snapshot(PoolKind::Agy);

        // Seed cache for both Claude and AGY
        let msg = fresh_snapshot(&mut st, claude_snap);
        let _ = st.update(msg);
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        let agy_seq = st.selected_seq;
        let _ = st.update(Message::SelectedPoolLoaded {
            seq: agy_seq,
            overview: Box::new(agy_snap.overviews[2].clone()),
            detail: Box::new(agy_snap.detail.clone()),
        });
        assert_eq!(st.detail.pool, PoolKind::Agy);
        assert_eq!(st.detail.accounts.len(), 3);

        // Switching back to Claude immediately renders cached Claude data (0ms, no blank wipe!)
        let _ = st.update(Message::SelectPool(PoolKind::Anthropic));
        assert_eq!(st.detail.pool, PoolKind::Anthropic);
        assert_eq!(st.detail.accounts.len(), 3);
        assert!(st.detail.running);

        // Stale AGY response from earlier sequence cannot overwrite current Claude detail
        let _ = st.update(Message::SelectedPoolLoaded {
            seq: agy_seq,
            overview: Box::new(agy_snap.overviews[2].clone()),
            detail: Box::new(agy_snap.detail.clone()),
        });
        assert_eq!(st.detail.pool, PoolKind::Anthropic);

        // TickRefresh sets refresh_in_flight and skips overlapping ticks; hidden window skips ticks
        assert!(!st.refresh_in_flight);
        let _ = st.update(Message::TickRefresh);
        assert!(st.refresh_in_flight);
        let seq = st.refresh_seq;
        let _ = st.update(Message::SnapshotLoaded {
            seq,
            snap: Box::new(sample_snapshot(PoolKind::Anthropic)),
        });
        assert!(!st.refresh_in_flight);
        st.window_hidden = true;
        let _ = st.update(Message::TickRefresh);
        assert!(!st.refresh_in_flight);
    }

    #[test]
    fn pool_switching_nav_and_theme_toggle() {
        let mut st = AppState::initial();
        assert_eq!(st.selected_pool, PoolKind::Anthropic);
        assert_eq!(st.theme_mode, AppThemeMode::Dark);
        assert_eq!(st.nav_tab, NavTab::Dashboard);

        st.show_byok_key = true;
        st.show_remote_token = true;
        let _ = st.update(Message::SelectPool(PoolKind::Codex));
        assert_eq!(st.selected_pool, PoolKind::Codex);
        assert!(!st.show_byok_key);
        assert!(!st.show_remote_token);

        let _ = st.update(Message::SelectNav(NavTab::Byok));
        assert_eq!(st.nav_tab, NavTab::Byok);

        let _ = st.update(Message::ToggleTheme);
        assert_eq!(st.theme_mode, AppThemeMode::Light);
        let _ = st.update(Message::ToggleTheme);
        assert_eq!(st.theme_mode, AppThemeMode::Dark);
    }

    #[test]
    fn snapshot_sync_and_priority_moves() {
        let mut st = AppState::initial();
        let snap = sample_snapshot(PoolKind::Anthropic);
        let msg = fresh_snapshot(&mut st, snap);
        let _ = st.update(msg);

        assert!(st.detail.running);
        assert_eq!(st.detail.accounts.len(), 3);
        assert_eq!(st.detail.active_account.as_deref(), Some("claude-1"));

        // Priority calculations: #2 up -> #1, #1 up -> no action (already top), auto up -> #1
        assert_eq!(compute_move_priority(&st.detail.accounts, "claude-2", true), Some(1));
        assert_eq!(compute_move_priority(&st.detail.accounts, "claude-1", true), None);
        assert_eq!(compute_move_priority(&st.detail.accounts, "claude-3", true), Some(1));
        // #1 down -> #2, #2 down -> #3, auto down -> max(2)+1 = #3
        assert_eq!(compute_move_priority(&st.detail.accounts, "claude-1", false), Some(2));
        assert_eq!(compute_move_priority(&st.detail.accounts, "claude-2", false), Some(3));
        assert_eq!(compute_move_priority(&st.detail.accounts, "claude-3", false), Some(3));
    }

    #[test]
    fn delete_and_byok_rotate_confirmation_modals() {
        let mut st = AppState::initial();
        let _ = st.update(Message::RequestRemoveAccount(2, "claude-2".to_string()));
        assert_eq!(
            st.confirm_modal,
            Some(ConfirmAction::RemoveAccount {
                pool: PoolKind::Anthropic,
                n: 2,
                name: "claude-2".to_string(),
            })
        );
        let _ = st.update(Message::ConfirmModalCancel);
        assert!(st.confirm_modal.is_none());

        let _ = st.update(Message::RequestByokRotate);
        assert_eq!(
            st.confirm_modal,
            Some(ConfirmAction::RotateByokKey {
                pool: PoolKind::Anthropic,
            })
        );
    }

    #[test]
    fn byok_auto_key_enable_reveals_generated_key_and_updates_state() {
        let mut st = AppState::initial();
        assert!(!st.detail.byok.enabled);
        assert!(!st.show_byok_key);

        let key = "byok-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let _ = st.update(Message::ByokEnableFinished(PoolKind::Anthropic, Ok(ByokActionOutcome {
            enabled: true,
            generated: true,
            api_key: key.to_string(),
            base_url: "http://127.0.0.1:3456/byok/v1".to_string(),
            message: "새 고정 API 키를 자동 생성하고 BYOK를 켰습니다.".to_string(),
        })));

        assert!(st.detail.byok.enabled);
        assert!(st.detail.byok.has_key);
        assert_eq!(st.detail.byok.api_key, key);
        assert!(st.show_byok_key);
        assert!(st.toast.as_ref().is_some_and(|t| !t.is_error && t.message.contains("자동 생성")));
        assert!(mask_secret(key).starts_with("byok-012"));
        assert!(mask_secret(key).ends_with("cdef"));
    }

    #[test]
    fn closed_manual_login_receiver_does_not_acknowledge_or_discard_the_code() {
        let mut st = AppState::initial();
        let _ = st.update(Message::OpenAddAccountModal);
        let seq = st.add_modal.as_ref().unwrap().seq;
        let _ = st.update(Message::LoginEvent(seq, LoginStreamEvent::AuthUrl {
            url: "https://example.invalid".into(),
            user_code: None,
            supports_manual_code: true,
        }));
        let (tx, rx) = oneshot::channel();
        drop(rx);
        st.manual_code_tx = Some(Arc::new(Mutex::new(Some(tx))));
        let _ = st.update(Message::AddModalManualCodeChanged("sample-code".into()));
        let _ = st.update(Message::SubmitManualAuthCode);
        let modal = st.add_modal.as_ref().unwrap();
        assert_eq!(modal.manual_code_input, "sample-code");
        assert!(matches!(&modal.flow,
            LoginFlowState::Waiting { supports_manual_code: false, status_text, .. }
                if status_text.contains("결과") && !status_text.contains("sample-code")));
        let _ = st.update(Message::LoginEvent(seq, LoginStreamEvent::Finished(Ok("저장됨".into()))));
        assert!(st.add_modal.is_none() && !st.toast.unwrap().is_error);
    }

    #[test]
    fn login_modal_device_code_manual_submit_and_completion_flow() {
        let mut st = AppState::initial();
        st.apply_snapshot(1, sample_snapshot(PoolKind::Anthropic));

        let _ = st.update(Message::OpenAddAccountModal);
        let modal = st.add_modal.as_ref().expect("modal opened");
        assert_eq!(modal.account_name, "claude-4");
        assert_eq!(modal.flow, LoginFlowState::Idle);
        let seq = modal.seq;

        // Wire a test manual code oneshot channel and emit AuthUrl event.
        let (tx, mut rx) = oneshot::channel::<String>();
        st.manual_code_tx = Some(Arc::new(Mutex::new(Some(tx))));
        let _ = st.update(Message::LoginEvent(seq, LoginStreamEvent::AuthUrl {
            url: "https://claude.ai/oauth/authorize?state=abc".to_string(),
            user_code: Some("ABCD-1234".to_string()),
            supports_manual_code: true,
        }));
        match &st.add_modal.as_ref().unwrap().flow {
            LoginFlowState::Waiting {
                auth_url,
                user_code,
                supports_manual_code,
                ..
            } => {
                assert_eq!(
                    auth_url.as_deref(),
                    Some("https://claude.ai/oauth/authorize?state=abc")
                );
                assert_eq!(user_code.as_deref(), Some("ABCD-1234"));
                assert!(*supports_manual_code);
            }
            other => panic!("expected Waiting, got {other:?}"),
        }

        // Submit manual auth code.
        let _ = st.update(Message::AddModalManualCodeChanged("code-xyz#abc".to_string()));
        let _ = st.update(Message::SubmitManualAuthCode);
        assert_eq!(rx.try_recv().ok().as_deref(), Some("code-xyz#abc"));
        let exchanging = st.add_modal.as_ref().unwrap().flow.clone();
        let _ = st.update(Message::SubmitManualAuthCode);
        assert_eq!(st.add_modal.as_ref().unwrap().flow, exchanging, "ignore a queued second Enter");

        // Login error keeps modal open for retry.
        let _ = st.update(Message::AddModalManualCodeChanged("expired-code".into()));
        let _ = st.update(Message::LoginEvent(seq, LoginStreamEvent::Finished(Err(
            "토큰 교환 실패".to_string(),
        ))));
        assert!(st.add_modal.is_some());
        assert!(st.add_modal.as_ref().unwrap().manual_code_input.is_empty());
        assert_eq!(
            st.add_modal.as_ref().unwrap().flow,
            LoginFlowState::Error("토큰 교환 실패".to_string())
        );
        // A secret in the provider's error text never reaches the modal.
        let _ = st.update(Message::LoginEvent(seq, LoginStreamEvent::Finished(Err(
            "토큰 교환 실패: refresh_token=sk-ant-ort01-SECRETSECRETSECRET1234".to_string(),
        ))));
        match &st.add_modal.as_ref().unwrap().flow {
            LoginFlowState::Error(err) => {
                assert!(!err.contains("SECRETSECRET"), "{err}");
                assert!(err.contains("[redacted]"), "{err}");
            }
            other => panic!("expected Error, got {other:?}"),
        }

        // Login success closes modal and emits success toast.
        let _ = st.update(Message::LoginEvent(seq, LoginStreamEvent::Finished(Ok(
            "계정 \"claude-4\" 저장 완료".to_string(),
        ))));
        assert!(st.add_modal.is_none());
        assert!(st.toast.as_ref().is_some_and(|t| !t.is_error && t.message.contains("claude-4")));
    }

    #[test]
    fn manual_switchover_reauth_modal_and_remote_install_state_transitions() {
        let mut st = AppState::initial();
        let snap = sample_snapshot(PoolKind::Codex);
        let _ = st.update(Message::SelectPool(PoolKind::Codex));
        let msg = fresh_snapshot(&mut st, snap);
        let _ = st.update(msg);

        // Manual switchover sets busy indicator
        let _ = st.update(Message::UseAccount(2, "claude-2".to_string()));
        assert!(st.busy_action.as_deref().is_some_and(|b| b.contains("claude-2")));
        let _ = st.update(Message::ActionFinished(Ok("수동 전환 완료".to_string())));
        assert!(st.busy_action.is_none());
        assert!(st.toast.as_ref().is_some_and(|t| !t.is_error && t.message.contains("수동 전환")));

        // Reauth modal pre-populates existing account name and marks is_reauth
        let _ = st.update(Message::OpenReauthModal("claude-2".to_string()));
        let m = st.add_modal.as_ref().unwrap();
        assert!(m.is_reauth);
        assert_eq!(m.account_name, "claude-2");
        let _ = st.update(Message::AddModalDeviceAuthToggled(true));
        assert!(st.add_modal.as_ref().unwrap().device_auth);
        let _ = st.update(Message::CloseAddAccountModal);
        assert!(st.add_modal.is_none());

        // Remote & Install toggles and confirmation modals
        let _ = st.update(Message::RemoteClientUrlChanged("https://host.ts.net:8444".to_string()));
        let _ = st.update(Message::RemoteClientTokenChanged("secret-tok".to_string()));
        assert_eq!(st.remote_client_url_input, "https://host.ts.net:8444");
        let _ = st.update(Message::ToggleInstallWithService(false));
        assert!(!st.install_with_service);
        let _ = st.update(Message::RequestUninstall(false));
        assert_eq!(st.confirm_modal, Some(ConfirmAction::UninstallAll { purge: false }));
        let _ = st.update(Message::DismissToast);
        assert!(st.toast.is_none());
    }

    #[test]
    fn gateway_presets_and_always_on_tray_close_behavior() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Gateway));
        assert_eq!(st.selected_pool, PoolKind::Gateway);
        // Isolate from whatever the real ~/.config gateway pool holds.
        st.detail.accounts.clear();

        // Open add modal for Gateway -> OpenRouter default preset & URL
        let _ = st.update(Message::OpenAddAccountModal);
        let m = st.add_modal.as_ref().unwrap();
        assert_eq!(m.gateway_preset, GatewayPreset::OpenRouter);
        assert_eq!(m.gateway_url, "https://openrouter.ai/api");
        assert_eq!(m.account_name, "openrouter-1");

        // Switch preset -> OpenGateway.ai auto-fills URL and name
        let _ = st.update(Message::SelectGatewayPreset(GatewayPreset::OpenGateway));
        let m = st.add_modal.as_ref().unwrap();
        assert_eq!(m.gateway_preset, GatewayPreset::OpenGateway);
        assert_eq!(m.gateway_url, "https://apis.opengateway.ai");
        assert_eq!(m.account_name, "opengateway-1");

        // Switch preset -> Custom clears URL for user entry
        let _ = st.update(Message::SelectGatewayPreset(GatewayPreset::Custom));
        assert_eq!(st.add_modal.as_ref().unwrap().gateway_url, "");

        // Close-to-tray needs a tray icon. Headless (no tray, as here) a hidden window could
        // never come back, so closing exits instead of hiding — Always-On or not.
        assert!(window_can_hide(true));
        assert!(!window_can_hide(false));
        assert!(st.tray.is_none());
        assert!(!st.always_on);
        assert!(!st.window_hidden);
        let fake_id = window::Id::unique();
        let _ = st.update(Message::WindowCloseRequested(fake_id));
        assert!(!st.window_hidden);

        // Always-On activation sets login autostart flag, still never hides without a tray
        let _ = st.update(Message::AlwaysOnFinished(
            true,
            Ok(AlwaysOnOutcome {
                message: "항상 켜두기 활성화".to_string(),
                partial_failure: false,
            }),
        ));
        assert!(st.always_on);
        assert!(st.toast.as_ref().is_some_and(|t| !t.is_error));
        let _ = st.update(Message::WindowCloseRequested(fake_id));
        assert!(!st.window_hidden);

        // Tray "OpenDashboard" always leaves the window visible
        let _ = st.update(Message::TrayEvent(TrayCommand::OpenDashboard));
        assert!(!st.window_hidden);
    }

    #[test]
    fn gateway_preset_switch_suggests_first_unused_number_and_keeps_typed_names() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Gateway));
        st.detail.accounts = vec![
            sample_account(1, "openrouter-1", None, Some(1)),
            sample_account(2, "opengateway-1", None, Some(2)),
            sample_account(3, "opengateway-2", None, Some(3)),
        ];
        let _ = st.update(Message::OpenAddAccountModal);
        assert_eq!(st.add_modal.as_ref().unwrap().account_name, "openrouter-2");
        let _ = st.update(Message::SelectGatewayPreset(GatewayPreset::OpenGateway));
        assert_eq!(st.add_modal.as_ref().unwrap().account_name, "opengateway-3");

        // A name the user typed survives a preset switch.
        let _ = st.update(Message::AddModalNameChanged("my-router".to_string()));
        let _ = st.update(Message::SelectGatewayPreset(GatewayPreset::OpenRouter));
        assert_eq!(st.add_modal.as_ref().unwrap().account_name, "my-router");
        assert!(is_auto_gateway_name("custom-12"));
        assert!(is_auto_gateway_name(""));
        assert!(!is_auto_gateway_name("openrouter-x"));
        assert!(!is_auto_gateway_name("openrouter-"));
    }

    #[test]
    fn shared_byok_toggle_rotate_modal_and_basic_auth_transitions() {
        let mut st = AppState::initial();
        assert!(!st.show_shared_byok_key);
        assert!(st.shared_byok.enabled);
        assert!(!st.shared_byok.basic_auth_enabled);

        // Toggle shared master key visibility
        let _ = st.update(Message::ToggleShowSharedByokKey);
        assert!(st.show_shared_byok_key);
        let _ = st.update(Message::ToggleShowSharedByokKey);
        assert!(!st.show_shared_byok_key);

        // Snapshot populates username input only when input is empty
        let mut snap = sample_snapshot(PoolKind::Anthropic);
        let master_key = "byok-abcdef0123456789abcdef0123456789abcdef0123456789abcdef01234567";
        snap.shared_byok = SharedByokViewState {
            enabled: true,
            has_key: true,
            api_key: master_key.to_string(),
            basic_auth_enabled: true,
            username: "team-admin".to_string(),
            prefix: "/byok".to_string(),
            min_usable_accounts: 1,
            max_concurrent: 2,
            load_error: None,
        };
        let msg = fresh_snapshot(&mut st, snap.clone());
        let _ = st.update(msg);
        assert_eq!(st.shared_byok.api_key, master_key);
        assert!(st.shared_byok.basic_auth_enabled);
        assert_eq!(st.shared_auth_user_input, "team-admin");

        // User editing input must not be overwritten by periodic SnapshotLoaded
        let _ = st.update(Message::SharedByokUserChanged("custom-user".to_string()));
        let _ = st.update(Message::SharedByokPasswordChanged("s3cr3t-pass!".to_string()));
        let msg = fresh_snapshot(&mut st, snap.clone());
        let _ = st.update(msg);
        assert_eq!(st.shared_auth_user_input, "custom-user");
        assert_eq!(st.shared_auth_pass_input, "s3cr3t-pass!");

        // Not even when the user cleared the field to retype it.
        let _ = st.update(Message::SharedByokUserChanged(String::new()));
        let msg = fresh_snapshot(&mut st, snap);
        let _ = st.update(msg);
        assert_eq!(st.shared_auth_user_input, "");
        let _ = st.update(Message::SharedByokUserChanged("custom-user".to_string()));

        // RequestSharedByokRotate opens RotateSharedByokKey confirm modal
        let _ = st.update(Message::RequestSharedByokRotate);
        assert_eq!(st.confirm_modal, Some(ConfirmAction::RotateSharedByokKey));
        let _ = st.update(Message::ConfirmModalCancel);
        assert!(st.confirm_modal.is_none());

        // ConfirmModalProceed on RotateSharedByokKey reveals key and sets busy_action
        let _ = st.update(Message::RequestSharedByokRotate);
        let _ = st.update(Message::ConfirmModalProceed);
        assert!(st.confirm_modal.is_none());
        assert!(st.show_shared_byok_key);
        assert!(st
            .busy_action
            .as_deref()
            .is_some_and(|b| b.contains("마스터 키")));

        // SharedByokActionFinished (Basic Auth saved) clears password input immediately and updates state
        let saved_view = SharedByokViewState {
            enabled: true,
            has_key: true,
            api_key: master_key.to_string(),
            basic_auth_enabled: true,
            username: "custom-user".to_string(),
            prefix: "/byok".to_string(),
            min_usable_accounts: 1,
            max_concurrent: 2,
            load_error: None,
        };
        let _ = st.update(Message::SharedByokActionFinished(
            Some(st.shared_auth_revision),
            "전 풀 공통 Basic Auth 인증을 저장했습니다 (6개 풀 즉시 반영).".to_string(),
            Ok(saved_view),
        ));
        assert!(st.busy_action.is_none());
        assert!(st.shared_auth_pass_input.is_empty());
        assert_eq!(st.shared_auth_user_input, "custom-user");
        assert!(st.shared_byok.basic_auth_enabled);
        assert!(st
            .toast
            .as_ref()
            .is_some_and(|t| !t.is_error && !t.message.contains("s3cr3t-pass!")));

        // ClearSharedByokAuth completion clears both username and password inputs
        st.shared_auth_pass_input = "temp-pass".to_string();
        let cleared_view = SharedByokViewState {
            enabled: true,
            has_key: true,
            api_key: master_key.to_string(),
            basic_auth_enabled: false,
            username: String::new(),
            prefix: "/byok".to_string(),
            min_usable_accounts: 1,
            max_concurrent: 2,
            load_error: None,
        };
        let _ = st.update(Message::SharedByokActionFinished(
            Some(st.shared_auth_revision),
            "전 풀 공통 Basic Auth 인증을 해제했습니다 (6개 풀 즉시 반영).".to_string(),
            Ok(cleared_view),
        ));
        assert!(!st.shared_byok.basic_auth_enabled);
        assert!(st.shared_byok.username.is_empty());
        assert!(st.shared_auth_user_input.is_empty());
        assert!(st.shared_auth_pass_input.is_empty());
        assert!(st
            .toast
            .as_ref()
            .is_some_and(|t| !t.is_error && t.message.contains("해제")));
    }

    // ── AI usage totals ──────────────────────────────────────────────────

    fn usage_summary(
        source: backend::UsageSource,
        total: usize,
        reported: usize,
        requests: u64,
        input: u64,
        output: u64,
    ) -> backend::PoolUsageSummary {
        backend::PoolUsageSummary {
            source,
            accounts_total: total,
            accounts_reported: reported,
            requests,
            input_tokens: input,
            output_tokens: output,
            ..Default::default()
        }
    }

    #[test]
    fn all_pool_usage_sums_each_pool_once_and_names_unknown_partial_saved() {
        use backend::UsageSource::*;
        let mut snap = sample_snapshot(PoolKind::Anthropic);
        snap.overviews[0].usage = usage_summary(Live, 3, 3, 10, 1_000, 200);
        snap.overviews[1].total = 2;
        snap.overviews[1].usage = usage_summary(OldServer, 2, 0, 0, 0, 0);
        snap.overviews[2].usage = usage_summary(Saved, 2, 1, 5, 50, 5);
        snap.overviews[4].usage = usage_summary(Live, 1, 1, 7, 0, 0);
        snap.overviews[4].usage.accounts_tokens_unreported = 1;
        // A duplicated pool entry must not be counted twice.
        let mut ovs = snap.overviews.clone();
        ovs.push(snap.overviews[0].clone());
        let t = all_pool_usage(&ovs);
        assert_eq!(t.requests, 22);
        assert_eq!(t.input_tokens, 1_050);
        assert_eq!(t.output_tokens, 205);
        assert_eq!(t.total_tokens(), 1_255);
        assert_eq!(t.pools_reported, 3);
        assert_eq!(t.pools_partial, 1);
        assert_eq!(t.pools_saved, 1);
        assert_eq!(t.pools_unknown, 1, "registered accounts without numbers are 미확인");
        assert_eq!(t.accounts_tokens_unreported, 1);
        // An unreachable remote-client pool is 미확인 even with zero locally known accounts;
        // a pool still loading is not counted either way.
        let mut ovs2 = snap.overviews.clone();
        ovs2[3].total = 0;
        ovs2[3].usage = usage_summary(RemoteOffline, 0, 0, 0, 0, 0);
        ovs2[5].total = 0;
        ovs2[5].usage = usage_summary(Pending, 0, 0, 0, 0, 0);
        assert_eq!(all_pool_usage(&ovs2).pools_unknown, 2);
        // Empty pools (no accounts) are neither reported nor unknown.
        assert_eq!(all_pool_usage(&[]), AllPoolUsage::default());
    }

    #[test]
    fn all_pool_usage_saturates_instead_of_overflowing() {
        let mut snap = sample_snapshot(PoolKind::Anthropic);
        for ov in snap.overviews.iter_mut().take(2) {
            ov.usage =
                usage_summary(backend::UsageSource::Live, 1, 1, u64::MAX, u64::MAX, u64::MAX);
        }
        let t = all_pool_usage(&snap.overviews);
        assert_eq!(t.requests, u64::MAX);
        assert_eq!(t.total_tokens(), u64::MAX);
    }

    #[test]
    fn repeated_refreshes_and_pool_switches_never_inflate_totals() {
        let mut st = AppState::initial();
        let mut snap = sample_snapshot(PoolKind::Anthropic);
        for (i, ov) in snap.overviews.iter_mut().enumerate() {
            ov.usage = usage_summary(backend::UsageSource::Live, 1, 1, i as u64 + 1, 100, 10);
        }
        let expected = all_pool_usage(&snap.overviews);
        for seq in 1..=5 {
            let _ = st.update(Message::SnapshotLoaded {
                seq,
                snap: Box::new(snap.clone()),
            });
        }
        for &pool in PoolKind::ALL.iter() {
            let _ = st.update(Message::SelectPool(pool));
            let mut sel = sample_snapshot(pool);
            sel.detail.pool = pool;
            let ov = snap.overviews.iter().find(|o| o.pool == pool).unwrap().clone();
            st.selected_seq += 1;
            let seq = 10 + st.selected_seq;
            let _ = st.update(Message::SelectedPoolLoaded {
                seq,
                overview: Box::new(ov),
                detail: Box::new(sel.detail),
            });
        }
        assert_eq!(all_pool_usage(&st.overviews), expected);
        assert_eq!(expected.requests, 21);
        // A late snapshot issued before the newest data does not roll a pool's numbers back.
        let mut stale = snap.clone();
        stale.overviews[0].usage.requests = 0;
        let _ = st.update(Message::SnapshotLoaded {
            seq: 2,
            snap: Box::new(stale),
        });
        assert_eq!(all_pool_usage(&st.overviews), expected);
    }

    // ── Batch 4 regression tests ─────────────────────────────────────────

    #[test]
    fn stale_full_snapshot_never_overwrites_newer_data() {
        let mut st = AppState::initial();
        // Newer fast-path result (seq 5) for the selected pool.
        let mut fresh = sample_snapshot(PoolKind::Anthropic);
        fresh.detail.active_account = Some("claude-2".to_string());
        fresh.overviews[0].active_account = Some("claude-2".to_string());
        st.selected_seq = 5;
        let _ = st.update(Message::SelectedPoolLoaded {
            seq: 5,
            overview: Box::new(fresh.overviews[0].clone()),
            detail: Box::new(fresh.detail.clone()),
        });
        assert_eq!(st.detail.active_account.as_deref(), Some("claude-2"));

        // A full snapshot issued earlier (seq 3) lands late: it must not roll the pool back.
        let mut stale = sample_snapshot(PoolKind::Anthropic);
        stale.detail.active_account = Some("claude-1".to_string());
        stale.overviews[0].active_account = Some("claude-1".to_string());
        stale.shared_byok.api_key = "byok-old".to_string();
        let _ = st.update(Message::SnapshotLoaded {
            seq: 3,
            snap: Box::new(stale.clone()),
        });
        assert_eq!(st.detail.active_account.as_deref(), Some("claude-2"));
        assert_eq!(
            st.detail_cache[&PoolKind::Anthropic].active_account.as_deref(),
            Some("claude-2")
        );
        assert_eq!(st.overviews[0].active_account.as_deref(), Some("claude-2"));
        // Pools without newer data still take the (older but first) overview.
        assert_eq!(st.overviews[1].pool, PoolKind::Codex);
        assert_eq!(st.shared_byok.api_key, "byok-old");

        // A shared-BYOK action result is not reverted by a snapshot issued before it.
        let mut action_view = st.shared_byok.clone();
        action_view.api_key = "byok-new".to_string();
        let _ = st.update(Message::SharedByokActionFinished(
            None,
            "전 풀 공통 BYOK 마스터 키를 재발급했습니다 (6개 풀 즉시 반영).".to_string(),
            Ok(action_view),
        ));
        let issued_after_action = st.selected_seq;
        let _ = st.update(Message::SnapshotLoaded {
            seq: 4,
            snap: Box::new(stale),
        });
        assert_eq!(st.shared_byok.api_key, "byok-new");
        assert!(issued_after_action > 5);
    }

    #[test]
    fn closed_modal_results_are_ignored_and_never_clear_other_busy_actions() {
        let mut st = AppState::initial();
        st.apply_snapshot(1, sample_snapshot(PoolKind::Anthropic));

        // Import submitted, then the modal is closed while it runs.
        let _ = st.update(Message::OpenAddAccountModal);
        let _ = st.update(Message::SetAddAccountTab(AddAccountTab::Import));
        let _ = st.update(Message::SubmitImportAccount);
        let import_seq = st.add_modal.as_ref().unwrap().seq;
        assert!(st.modal_busy_owned);
        let _ = st.update(Message::CloseAddAccountModal);
        assert!(st.add_modal.is_none());
        assert!(st.busy_action.is_none());

        // Another action is now running; the late import result must not touch it.
        let _ = st.update(Message::StartServer);
        let toast_before = st.toast.clone();
        let _ = st.update(Message::LoginEvent(
            import_seq,
            LoginStreamEvent::Finished(Ok("계정 \"late\"을 가져왔습니다.".to_string())),
        ));
        assert_eq!(st.busy_action.as_deref(), Some("서버 시작 중..."));
        assert_eq!(st.toast, toast_before);
        assert!(st.add_modal.is_none());

        // Closing a modal never clears a busy state the modal did not start.
        let _ = st.update(Message::OpenAddAccountModal);
        let _ = st.update(Message::CloseAddAccountModal);
        assert_eq!(st.busy_action.as_deref(), Some("서버 시작 중..."));

        // Events of an earlier login attempt in a reopened modal are ignored as well.
        let _ = st.update(Message::ActionFinished(Ok("ok".to_string())));
        let _ = st.update(Message::OpenAddAccountModal);
        let old_seq = st.add_modal.as_ref().unwrap().seq;
        let _ = st.update(Message::CloseAddAccountModal);
        let _ = st.update(Message::OpenAddAccountModal);
        let _ = st.update(Message::LoginEvent(
            old_seq,
            LoginStreamEvent::Finished(Err("old failure".to_string())),
        ));
        assert_eq!(st.add_modal.as_ref().unwrap().flow, LoginFlowState::Idle);
    }

    #[test]
    fn byok_enable_result_applies_only_to_its_own_pool() {
        let mut st = AppState::initial();
        st.apply_snapshot(1, sample_snapshot(PoolKind::Anthropic));
        let codex_detail = {
            let mut d = sample_snapshot(PoolKind::Codex).detail;
            d.byok.enabled = false;
            d
        };
        st.detail_cache.insert(PoolKind::Codex, codex_detail);
        let before = st.detail.byok.clone();
        let _ = st.update(Message::ByokEnableFinished(
            PoolKind::Codex,
            Ok(ByokActionOutcome {
                enabled: true,
                generated: true,
                api_key: "byok-codex".to_string(),
                base_url: "http://127.0.0.1:3457/byok/v1".to_string(),
                message: "켰습니다".to_string(),
            }),
        ));
        assert_eq!(st.detail.pool, PoolKind::Anthropic);
        assert_eq!(st.detail.byok.api_key, before.api_key);
        assert_eq!(st.detail.byok.enabled, before.enabled);
        assert!(!st.show_byok_key);
        let cached = &st.detail_cache[&PoolKind::Codex];
        assert!(cached.byok.enabled);
        assert_eq!(cached.byok.api_key, "byok-codex");
    }

    #[test]
    fn reauth_modal_is_identity_bound_and_remote_mode_blocks_local_accounts() {
        let mut st = AppState::initial();
        st.apply_snapshot(1, sample_snapshot(PoolKind::Anthropic));

        // New Claude account: API-key tab available.
        let _ = st.update(Message::OpenAddAccountModal);
        assert!(st.add_modal.as_ref().unwrap().api_key_tab_available());

        // Reauth: name locked, API-key tab hidden/refused, target passed to the backend.
        let _ = st.update(Message::OpenReauthModal("claude-2".to_string()));
        let m = st.add_modal.as_ref().unwrap();
        assert!(m.is_reauth && !m.api_key_tab_available());
        assert_eq!(m.reauth_target().as_deref(), Some("claude-2"));
        let _ = st.update(Message::AddModalNameChanged("someone-else".to_string()));
        let _ = st.update(Message::SetAddAccountTab(AddAccountTab::ApiKey));
        let m = st.add_modal.as_ref().unwrap();
        assert_eq!(m.account_name, "claude-2");
        assert_eq!(m.tab, AddAccountTab::Browser);
        let _ = st.update(Message::SubmitApiKeyAccount);
        assert!(st.busy_action.is_none());

        // Unknown / API-key-only accounts cannot be reauthenticated.
        let _ = st.update(Message::CloseAddAccountModal);
        let _ = st.update(Message::OpenReauthModal("ghost".to_string()));
        assert!(st.add_modal.is_none());
        assert!(st.toast.as_ref().is_some_and(|t| t.is_error));

        // Grok has no API-key accounts.
        let grok = AddAccountModalState::new(PoolKind::Grok, "grok-1".to_string(), 1);
        assert!(!grok.api_key_tab_available());

        // Remote-client pool: no local add / reauth.
        st.toast = None;
        st.detail.remote.client_url = Some("https://host.ts.net:8444".to_string());
        assert!(st.is_remote_client());
        let _ = st.update(Message::OpenAddAccountModal);
        assert!(st.add_modal.is_none());
        let _ = st.update(Message::OpenReauthModal("claude-2".to_string()));
        assert!(st.add_modal.is_none());
        assert!(st.toast.as_ref().is_some_and(|t| t.is_error && t.message.contains("원격")));
    }

    #[test]
    fn pool_switch_clears_remote_inputs_and_priority_moves_never_go_backwards() {
        let mut st = AppState::initial();
        let _ = st.update(Message::RemoteClientUrlChanged("https://a.ts.net:8444".to_string()));
        let _ = st.update(Message::RemoteClientTokenChanged("tok-a".to_string()));
        let _ = st.update(Message::SelectPool(PoolKind::Codex));
        assert!(st.remote_client_url_input.is_empty());
        assert!(st.remote_client_token_input.is_empty());

        let accounts = vec![
            sample_account(1, "zero", Some(0), Some(1)),
            sample_account(2, "neg", Some(-3), Some(2)),
            sample_account(3, "five", Some(5), Some(3)),
        ];
        // ▲ on an account already at/above #1 is a no-op (never raises its number).
        assert_eq!(compute_move_priority(&accounts, "zero", true), None);
        assert_eq!(compute_move_priority(&accounts, "neg", true), None);
        assert_eq!(compute_move_priority(&accounts, "five", true), Some(4));
        // ▼ always raises the number.
        assert_eq!(compute_move_priority(&accounts, "neg", false), Some(-2));
        assert_eq!(compute_move_priority(&accounts, "missing", false), None);

        // A no-op move sends nothing and leaves no busy indicator.
        st.detail.accounts = accounts;
        let _ = st.update(Message::MovePriorityUp(1, "zero".to_string()));
        assert!(st.busy_action.is_none());
        let _ = st.update(Message::MovePriorityUp(3, "five".to_string()));
        assert!(st.busy_action.is_some());
    }

    #[test]
    fn inline_reauth_only_for_reauth_fixable_local_accounts() {
        let mut acct = sample_account(1, "a", None, Some(1));
        acct.error_message = Some("인증이 취소되었습니다 (auth-revoked)".to_string());
        acct.needs_reauth = true;
        assert!(shows_inline_reauth(false, &acct));
        // A remote-client pool's credential is not on this computer.
        assert!(!shows_inline_reauth(true, &acct));
        // A re-login does not fix it (e.g. subscription ended).
        acct.needs_reauth = false;
        assert!(!shows_inline_reauth(false, &acct));
        // API-key accounts have no OAuth credential to replace.
        acct.needs_reauth = true;
        acct.can_reauth = false;
        assert!(!shows_inline_reauth(false, &acct));

        assert!(shows_remove_button(false));
        assert!(!shows_remove_button(true));

        // The inline button opens the identity-bound reauth modal for that account.
        let mut st = AppState::initial();
        st.apply_snapshot(1, sample_snapshot(PoolKind::Anthropic));
        let _ = st.update(Message::OpenReauthModal("claude-1".to_string()));
        assert_eq!(st.add_modal.as_ref().and_then(|m| m.reauth_target()).as_deref(), Some("claude-1"));
    }

    #[test]
    fn error_toasts_are_redacted_and_only_a_successful_connect_clears_the_token() {
        let mut st = AppState::initial();
        st.push_toast("로그인 실패: access_token=sk-ant-oat01-SECRETSECRETSECRET1234", true);
        let msg = &st.toast.as_ref().unwrap().message;
        assert!(!msg.contains("SECRETSECRET"), "{msg}");
        assert!(msg.contains("[redacted]"), "{msg}");
        // Success messages are shown as written.
        st.push_toast("계정 \"a\"을 추가했습니다.", false);
        assert_eq!(st.toast.as_ref().unwrap().message, "계정 \"a\"을 추가했습니다.");

        // Some other action finishing never wipes a token being typed.
        let _ = st.update(Message::RemoteClientTokenChanged("tok-typed".to_string()));
        let _ = st.update(Message::ActionFinished(Ok("다른 작업 완료".to_string())));
        assert_eq!(st.remote_client_token_input, "tok-typed");
        // A failed connect keeps it for a retry; a successful one clears it.
        let pool = st.selected_pool;
        let _ = st.update(Message::RemoteClientConnectFinished(pool, st.remote_token_revision, Err("연결 실패".to_string())));
        assert_eq!(st.remote_client_token_input, "tok-typed");
        assert!(st.busy_action.is_none());
        let _ = st.update(Message::RemoteClientConnectFinished(pool, st.remote_token_revision, Ok("연결됨".to_string())));
        assert!(st.remote_client_token_input.is_empty());

        // ActionFinished clears the busy indicator and with it any modal ownership.
        st.busy_action = Some("x".to_string());
        st.modal_busy_owned = true;
        let _ = st.update(Message::ActionFinished(Err("실패".to_string())));
        assert!(st.busy_action.is_none());
        assert!(!st.modal_busy_owned);
    }

    #[test]
    fn modal_submissions_are_abortable_and_escape_closes_the_top_modal() {
        let mut st = AppState::initial();
        st.apply_snapshot(1, sample_snapshot(PoolKind::Anthropic));
        let _ = st.update(Message::OpenAddAccountModal);
        let _ = st.update(Message::SetAddAccountTab(AddAccountTab::Import));
        let _ = st.update(Message::SubmitImportAccount);
        assert!(st.active_login_handle.is_some(), "import submission must be abortable");
        assert!(st.modal_busy_owned);
        let _ = st.update(Message::SetAddAccountTab(AddAccountTab::ApiKey));
        let _ = st.update(Message::AddModalApiKeyChanged("sk-ant-api".to_string()));
        let _ = st.update(Message::SubmitApiKeyAccount);
        assert!(st.active_login_handle.is_some(), "API-key submission must be abortable");

        // Captured Esc while typing in a modal input must not close the add-account modal.
        let _ = st.update(Message::EscapePressed { captured: true });
        assert!(st.add_modal.is_some());

        // Esc closes the confirm dialog first, the add-account modal next (aborting its task).
        st.confirm_modal = Some(ConfirmAction::RotateSharedByokKey);
        let _ = st.update(Message::EscapePressed { captured: false });
        assert!(st.confirm_modal.is_none());
        assert!(st.add_modal.is_some());
        let _ = st.update(Message::EscapePressed { captured: false });
        assert!(st.add_modal.is_none());
        assert!(st.active_login_handle.is_none());
        assert!(st.busy_action.is_none() && !st.modal_busy_owned);
        // Nothing open: a no-op.
        let _ = st.update(Message::EscapePressed { captured: false });

        // Gateway submission too.
        st.selected_pool = PoolKind::Gateway;
        st.detail.pool = PoolKind::Gateway;
        let _ = st.update(Message::OpenAddAccountModal);
        let _ = st.update(Message::SubmitGatewayAccount);
        assert!(st.active_login_handle.is_some(), "gateway submission must be abortable");
    }

    #[test]
    fn allow_login_input_is_validated_before_sending_and_cleared_on_pool_switch() {
        let mut st = AppState::initial();
        let _ = st.update(Message::RemoteAllowLoginChanged("a@x.com, b@x.com".to_string()));
        let _ = st.update(Message::SubmitRemoteAllowLogin);
        assert!(st.busy_action.is_none());
        assert!(st.toast.as_ref().is_some_and(|t| t.is_error));
        assert_eq!(st.remote_allow_login_input, "a@x.com, b@x.com");

        let _ = st.update(Message::RemoteAllowLoginChanged(" Me@Example.com ".to_string()));
        let _ = st.update(Message::SubmitRemoteAllowLogin);
        // Sent normalized (trimmed, ASCII-lowercased); the field keeps the text until the result.
        assert!(st.busy_action.as_deref().is_some_and(|b| b.contains("me@example.com")));
        assert_eq!(st.remote_allow_login_input, " Me@Example.com ");

        st.busy_action = None;
        let _ = st.update(Message::RemoteAllowLoginChanged("typed@x.com".to_string()));
        let _ = st.update(Message::SelectPool(PoolKind::Codex));
        assert!(st.remote_allow_login_input.is_empty());
    }

    #[test]
    fn allow_login_field_is_cleared_only_by_a_saved_login_on_the_same_pool() {
        let mut st = AppState::initial();
        let pool = st.selected_pool;
        let _ = st.update(Message::RemoteAllowLoginChanged("me@example.com".to_string()));
        let _ = st.update(Message::SubmitRemoteAllowLogin);
        // A failed save keeps the text to fix and retry.
        let _ = st.update(Message::RemoteAllowLoginFinished(
            pool,
            st.remote_login_revision,
            Err("설정 저장 실패".to_string()),
        ));
        assert_eq!(st.remote_allow_login_input, "me@example.com");
        assert!(st.busy_action.is_none());
        assert!(st.toast.as_ref().is_some_and(|t| t.is_error));
        // A saved one clears it.
        let _ = st.update(Message::RemoteAllowLoginFinished(pool, st.remote_login_revision, Ok("추가했습니다".to_string())));
        assert!(st.remote_allow_login_input.is_empty());
        assert!(st.toast.as_ref().is_some_and(|t| !t.is_error));
        // A late success for a pool no longer selected leaves the new pool's typing alone.
        let _ = st.update(Message::SelectPool(PoolKind::Codex));
        let _ = st.update(Message::RemoteAllowLoginChanged("other@example.com".to_string()));
        let _ = st.update(Message::RemoteAllowLoginFinished(pool, st.remote_login_revision, Ok("추가했습니다".to_string())));
        assert_eq!(st.remote_allow_login_input, "other@example.com");
    }

    #[test]
    fn late_remote_connect_result_never_clears_another_pools_token() {
        let mut st = AppState::initial();
        let first = st.selected_pool;
        let _ = st.update(Message::RemoteClientTokenChanged("tok-first".to_string()));
        let _ = st.update(Message::SubmitRemoteClientConnect);
        // The user switches pools and starts typing a token there before the result arrives.
        let _ = st.update(Message::SelectPool(PoolKind::Codex));
        let _ = st.update(Message::RemoteClientTokenChanged("tok-codex".to_string()));
        let _ = st.update(Message::RemoteClientConnectFinished(first, st.remote_token_revision, Ok("연결됨".to_string())));
        assert_eq!(st.remote_client_token_input, "tok-codex");
        assert!(st.busy_action.is_none());
        // The current pool's own success clears it.
        let _ = st.update(Message::RemoteClientConnectFinished(
            PoolKind::Codex,
            st.remote_token_revision,
            Ok("연결됨".to_string()),
        ));
        assert!(st.remote_client_token_input.is_empty());
    }

    #[test]
    fn always_on_partial_failure_keeps_the_mode_but_shows_an_error() {
        let mut st = AppState::initial();
        let _ = st.update(Message::AlwaysOnFinished(
            true,
            Ok(AlwaysOnOutcome {
                message: "항상 켜두기를 활성화했지만 일부 단계가 실패했습니다 (활성 풀 시작 실패 — Codex: x)."
                    .to_string(),
                partial_failure: true,
            }),
        ));
        assert!(st.always_on, "autostart is registered: the mode is on");
        assert!(st.toast.as_ref().is_some_and(|t| t.is_error), "never a success toast");
        // A failed toggle leaves the mode as it was.
        let _ = st.update(Message::AlwaysOnFinished(false, Err("해제 실패".to_string())));
        assert!(st.always_on);
        assert!(st.toast.as_ref().is_some_and(|t| t.is_error));
    }

    #[test]
    fn remote_byok_enable_without_a_key_keeps_the_known_key_state() {
        let mut st = AppState::initial();
        let pool = st.selected_pool;
        st.detail.byok.has_key = true;
        st.detail.byok.api_key = String::new();
        let _ = st.update(Message::ByokEnableFinished(
            pool,
            Ok(ByokActionOutcome {
                enabled: true,
                generated: true,
                api_key: String::new(),
                base_url: "http://127.0.0.1:3456/byok".to_string(),
                message: format!("원격 서버에 BYOK를 켰습니다. {}", backend::REMOTE_BYOK_KEY_HIDDEN_NOTICE),
            }),
        ));
        assert!(st.detail.byok.enabled);
        assert!(st.detail.byok.has_key, "an omitted remote key is not \"no key\"");
        let toast = st.toast.as_ref().unwrap();
        assert!(!toast.is_error);
        assert!(toast.message.contains(backend::REMOTE_BYOK_KEY_HIDDEN_NOTICE));
    }

    #[test]
    fn shared_byok_switch_keeps_a_username_being_typed() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SharedByokUserChanged("typing".to_string()));
        let _ = st.update(Message::ToggleSharedByokEnabled(false));
        assert!(st.busy_action.as_deref().is_some_and(|b| b.contains("공용 BYOK")));
        let off = SharedByokViewState {
            enabled: false,
            ..SharedByokViewState::default()
        };
        let _ = st.update(Message::SharedByokActionFinished(None, "껐습니다".to_string(), Ok(off)));
        assert!(!st.shared_byok.enabled);
        assert_eq!(st.shared_auth_user_input, "typing");
    }

    // ── External CLI one-click install ──────────────────────────────────────────────────────

    fn cli_vm(pool: PoolKind, installed: bool) -> ExternalCliStatusVm {
        let spec = teamproxy_core::cli_tools::external_cli_for_pool(pool).expect("pool has a CLI");
        let kind = teamproxy_platform::InstallerKind::PosixShell;
        ExternalCliStatusVm {
            pool,
            id: spec.id,
            display_name: spec.display_name,
            installed,
            bin_path: installed.then(|| format!("/home/u/.local/bin/{}", spec.binary_names[0])),
            version: installed.then(|| "1.2.3".to_string()),
            installer_url: spec.installer_url_for(kind),
            manual_fallback_hint: spec.manual_fallback_for(kind),
            manual_install_command: spec.manual_install_command_for(kind),
            required_for_login: spec.required_for_login(),
            path_in_env: true,
        }
    }

    fn cli_result(pool: PoolKind, ok: bool, error: Option<&str>) -> Box<CliInstallResultVm> {
        Box::new(CliInstallResultVm {
            ok,
            status: cli_vm(pool, ok),
            cancelled: false,
            timed_out: false,
            logs: vec!["downloading".to_string(), "done".to_string()],
            path_hint: None,
            error: error.map(str::to_string),
        })
    }

    /// State with the five CLIs detected (`installed` decides each one) and an add-account modal
    /// open on `pool`.
    fn state_with_modal(pool: PoolKind, installed: bool) -> AppState {
        let mut st = AppState::initial();
        let clis = teamproxy_core::cli_tools::ALL_EXTERNAL_CLIS
            .iter()
            .map(|s| cli_vm(s.pool, installed))
            .collect();
        st.apply_external_cli_scan(
            1,
            ExternalCliScan {
                clis,
                agy_custom_oauth: false,
            },
        );
        st.selected_pool = pool;
        st.detail = PoolDetailSnapshot::empty(pool);
        let _ = st.update(Message::OpenAddAccountModal);
        assert!(st.add_modal.is_some());
        st
    }

    #[test]
    fn onboarding_banner_only_for_a_detected_missing_cli_of_the_selected_pool() {
        let idle = CliInstallProgress::Idle;
        let missing = cli_vm(PoolKind::Anthropic, false);
        let installed = cli_vm(PoolKind::Anthropic, true);
        assert!(should_show_onboarding_banner(PoolKind::Anthropic, Some(&missing), &idle));
        assert!(!should_show_onboarding_banner(PoolKind::Anthropic, Some(&installed), &idle));
        // Before the first detection nothing is known: no card.
        assert!(!should_show_onboarding_banner(PoolKind::Anthropic, None, &idle));
        // Gateway has no external CLI, whatever is passed.
        assert!(!should_show_onboarding_banner(PoolKind::Gateway, Some(&missing), &idle));
        assert!(!should_show_onboarding_banner(PoolKind::Gateway, None, &idle));
        // A row for another pool never drives this pool's card.
        assert!(!should_show_onboarding_banner(PoolKind::Grok, Some(&missing), &idle));
        // While installing the card stays (it shows the progress).
        let running = CliInstallProgress::Running {
            logs: Vec::new(),
            started_at_ms: 1,
        };
        assert!(should_show_onboarding_banner(PoolKind::Anthropic, Some(&missing), &running));

        // Through the app state: a finished install hides the card at once.
        let mut st = AppState::initial();
        st.apply_external_cli_scan(
            1,
            ExternalCliScan {
                clis: vec![cli_vm(PoolKind::Agy, false), cli_vm(PoolKind::Codex, true)],
                agy_custom_oauth: false,
            },
        );
        let shown = |st: &AppState, pool| {
            should_show_onboarding_banner(pool, st.external_clis.get(&pool), st.cli_progress(pool))
        };
        assert!(shown(&st, PoolKind::Agy));
        assert!(!shown(&st, PoolKind::Codex));
        assert!(!shown(&st, PoolKind::Gateway));
        let _ = st.update(Message::StartCliInstall(PoolKind::Agy));
        let _ = st.update(Message::CliInstallFinished(PoolKind::Agy, Ok(cli_result(PoolKind::Agy, true, None))));
        assert!(!shown(&st, PoolKind::Agy));
    }

    #[test]
    fn agy_login_is_blocked_until_its_cli_installs_then_enabled_in_place() {
        let mut st = state_with_modal(PoolKind::Agy, false);
        assert_eq!(st.modal_login_preflight(), Some(LoginPreflight::Required));
        assert!(!st.modal_login_preflight().unwrap().login_allowed());
        // Enter / a stray click cannot start the OAuth flow.
        let _ = st.update(Message::StartBrowserLogin);
        assert_eq!(st.add_modal.as_ref().unwrap().flow, LoginFlowState::Idle);
        // A required CLI cannot be skipped.
        let _ = st.update(Message::SetCliPreflightSkipped(true));
        assert_eq!(st.modal_login_preflight(), Some(LoginPreflight::Required));

        let _ = st.update(Message::StartCliInstall(PoolKind::Agy));
        assert_eq!(
            st.modal_login_preflight(),
            Some(LoginPreflight::Installing { blocks_login: true })
        );
        assert!(!st.modal_login_preflight().unwrap().login_allowed());

        let _ = st.update(Message::CliInstallFinished(PoolKind::Agy, Ok(cli_result(PoolKind::Agy, true, None))));
        // The modal stays open and the login is enabled immediately.
        assert!(st.add_modal.is_some());
        assert_eq!(
            st.modal_login_preflight(),
            Some(LoginPreflight::JustInstalled {
                version: Some("1.2.3".to_string())
            })
        );
        assert!(st.modal_login_preflight().unwrap().login_allowed());
        let toast = st.toast.as_ref().unwrap();
        assert!(!toast.is_error);
        assert!(toast.message.contains("설치 완료 (1.2.3)"));

        // A custom OAuth client in the TeamAgy config makes the CLI only recommended.
        let missing = cli_vm(PoolKind::Agy, false);
        assert_eq!(
            login_preflight(PoolKind::Agy, Some(&missing), &CliInstallProgress::Idle, false, true),
            LoginPreflight::Recommended { can_skip: true }
        );
    }

    #[test]
    fn recommended_cli_preflight_allows_login_and_can_be_skipped() {
        for pool in [PoolKind::Anthropic, PoolKind::Grok, PoolKind::Cursor] {
            let mut st = state_with_modal(pool, false);
            let pf = st.modal_login_preflight().unwrap();
            assert_eq!(pf, LoginPreflight::Recommended { can_skip: true }, "{pool:?}");
            assert!(pf.login_allowed());
            let _ = st.update(Message::SetCliPreflightSkipped(true));
            assert_eq!(st.modal_login_preflight(), Some(LoginPreflight::Skipped));
            assert!(st.modal_login_preflight().unwrap().login_allowed());
            let _ = st.update(Message::SetCliPreflightSkipped(false));
            let _ = st.update(Message::StartCliInstall(pool));
            assert_eq!(
                st.modal_login_preflight(),
                Some(LoginPreflight::Installing { blocks_login: false })
            );
            assert!(st.modal_login_preflight().unwrap().login_allowed());
            // Reopening the modal forgets the skip.
            let _ = st.update(Message::SetCliPreflightSkipped(true));
            let _ = st.update(Message::CloseAddAccountModal);
            let _ = st.update(Message::OpenAddAccountModal);
            assert!(!st.add_modal.as_ref().unwrap().cli_preflight_skipped);
        }
        // Installed CLI or Gateway: no preflight card at all.
        let st = state_with_modal(PoolKind::Grok, true);
        assert_eq!(st.modal_login_preflight(), Some(LoginPreflight::NotNeeded));
        assert_eq!(
            login_preflight(PoolKind::Gateway, None, &CliInstallProgress::Idle, false, false),
            LoginPreflight::NotNeeded
        );
    }

    #[test]
    fn codex_browser_login_stays_blocked_without_its_cli_even_when_skipped() {
        let mut st = state_with_modal(PoolKind::Codex, false);
        assert_eq!(st.modal_login_preflight(), Some(LoginPreflight::Required));
        // "건너뛰기" cannot turn the `codex login` browser flow on.
        let _ = st.update(Message::SetCliPreflightSkipped(true));
        assert_eq!(st.modal_login_preflight(), Some(LoginPreflight::Required));
        assert!(!st.modal_login_preflight().unwrap().login_allowed());
        let _ = st.update(Message::StartBrowserLogin);
        assert_eq!(st.add_modal.as_ref().unwrap().flow, LoginFlowState::Idle);
        // Importing an existing login does not need the binary: that tab stays usable.
        let _ = st.update(Message::SetAddAccountTab(AddAccountTab::Import));
        assert_eq!(st.add_modal.as_ref().unwrap().tab, AddAccountTab::Import);

        let _ = st.update(Message::StartCliInstall(PoolKind::Codex));
        assert_eq!(
            st.modal_login_preflight(),
            Some(LoginPreflight::Installing { blocks_login: true })
        );
        let _ = st.update(Message::CliInstallFinished(PoolKind::Codex, Ok(cli_result(PoolKind::Codex, true, None))));
        assert!(st.modal_login_preflight().unwrap().login_allowed());
        assert!(matches!(
            st.modal_login_preflight(),
            Some(LoginPreflight::JustInstalled { .. })
        ));
    }

    /// A server restart is "stop, then start" inside this process: ending it in between leaves the
    /// pool off. Every exit waits for the running action, up to a limit that covers a restart.
    #[test]
    fn an_exit_waits_for_the_running_action() {
        for finished in [Ok("재시작했습니다".to_string()), Err("실패".to_string())] {
            for quit in [
                Message::QuitApp,
                Message::TrayEvent(TrayCommand::QuitApp),
                Message::WindowCloseRequested(window::Id::unique()),
            ] {
                let mut st = AppState::initial();
                let _ = st.update(Message::RestartServer);
                assert!(st.update(quit).units() > 0, "the limit is running");
                assert!(st.quitting && !st.exit_sent, "ended in the middle of a restart");
                assert!(st.toast.as_ref().is_some_and(|t| t.message.contains("서버 재시작 중")));
                let _ = st.update(Message::DismissToast);
                assert!(!st.exit_sent);
                let _ = st.update(Message::ActionFinished(finished.clone()));
                assert!(st.exit_sent, "the action is done");
            }
        }
        // The limit itself, for an action that never reports back.
        let mut st = AppState::initial();
        let _ = st.update(Message::ToggleAlwaysOn(true));
        let _ = st.update(Message::QuitApp);
        let _ = st.update(Message::ExitAfterInstallCancel);
        assert!(st.exit_sent);
        // Nothing running, or only an add-account submission, which ends with its modal: at once.
        let mut st = AppState::initial();
        let _ = st.update(Message::QuitApp);
        assert!(st.exit_sent);
        let mut st = AppState::initial();
        st.set_modal_busy("API 키 계정 추가 중...");
        let _ = st.update(Message::QuitApp);
        assert!(st.exit_sent);
    }

    /// With a cancelled install and an action both running, the exit waits for the later one.
    #[test]
    fn an_exit_waits_for_both_an_install_and_an_action() {
        for install_first in [true, false] {
            let mut st = AppState::initial();
            let _ = st.update(Message::StartCliInstall(PoolKind::Grok));
            let _ = st.update(Message::RestartServer);
            let _ = st.update(Message::QuitApp);
            let mut cancelled = cli_result(PoolKind::Grok, false, None);
            cancelled.cancelled = true;
            let mut done = vec![
                Message::ActionFinished(Ok("재시작했습니다".to_string())),
                Message::CliInstallFinished(PoolKind::Grok, Ok(cancelled)),
            ];
            if install_first {
                done.reverse();
            }
            for (left, message) in [(1, done.remove(0)), (0, done.remove(0))] {
                let _ = st.update(message);
                assert_eq!(st.exit_sent, left == 0, "install first: {install_first}, left: {left}");
            }
        }
    }

    /// The update relaunch ends this process too: not while an action or the login autostart runs.
    #[test]
    fn restart_for_update_is_refused_while_an_action_runs() {
        let mut st = update_state(true);
        st.self_update.stage = UpdateStage::Ready { version: "2.0.21".to_string() };
        let _ = st.update(Message::RestartServer);
        assert!(!st.can_restart_for_update());
        assert_eq!(st.update(Message::RestartForUpdate).units(), 0);
        assert!(!st.self_update.restarting && !st.quitting);
        assert_eq!(st.busy_action.as_deref(), Some("서버 재시작 중..."));
        let _ = st.update(Message::ActionFinished(Ok("재시작했습니다".to_string())));

        st.autostart_running = true;
        assert_eq!(st.update(Message::RestartForUpdate).units(), 0);
        let _ = st.update(Message::AutostartPoolsFinished(Ok("활성 풀 대기 중".to_string())));

        assert!(st.can_restart_for_update());
        let _ = st.update(Message::RestartForUpdate);
        assert!(st.self_update.restarting);
        // Its own busy text does not hold the exit that follows the relaunch.
        st.self_update.restarting = false;
        let _ = st.finish_quit_after_relaunch();
        assert!(st.exit_sent);
    }

    #[test]
    fn quit_action_grace_covers_a_whole_server_restart() {
        let waits = teamproxy_server::lifecycle::LifecycleTimeouts::default();
        let restart = teamproxy_server::lifecycle::SERVER_STOP_GRACE + waits.stop + waits.ready;
        assert!(quit_action_grace() > restart, "{:?} <= {restart:?}", quit_action_grace());
    }

    #[test]
    fn every_exit_path_cancels_running_installs_first() {
        // Menu / tray quit with two installs running.
        let mut st = AppState::initial();
        let _ = st.update(Message::StartCliInstall(PoolKind::Grok));
        let _ = st.update(Message::StartCliInstall(PoolKind::Cursor));
        let flags: Vec<_> = st.cli_install_cancel.values().cloned().collect();
        assert_eq!(flags.len(), 2);
        let _ = st.update(Message::QuitApp);
        assert!(st.quitting);
        assert!(flags.iter().all(|f| f.load(Ordering::SeqCst)));
        // No new installer starts while the app is going away.
        let _ = st.update(Message::StartCliInstall(PoolKind::Anthropic));
        assert!(!st.cli_install.contains_key(&PoolKind::Anthropic));

        let mut st = AppState::initial();
        let _ = st.update(Message::StartCliInstall(PoolKind::Agy));
        let flag = st.cli_install_cancel[&PoolKind::Agy].clone();
        let _ = st.update(Message::TrayEvent(TrayCommand::QuitApp));
        assert!(st.quitting && flag.load(Ordering::SeqCst));

        // Closing the window without a tray icon exits too.
        let mut st = AppState::initial();
        assert!(st.tray.is_none());
        let _ = st.update(Message::StartCliInstall(PoolKind::Codex));
        let flag = st.cli_install_cancel[&PoolKind::Codex].clone();
        let _ = st.update(Message::WindowCloseRequested(window::Id::unique()));
        assert!(st.quitting && flag.load(Ordering::SeqCst));
        // The cancelled install reports back; nothing is left running.
        let mut cancelled = cli_result(PoolKind::Codex, false, None);
        cancelled.cancelled = true;
        let _ = st.update(Message::CliInstallFinished(PoolKind::Codex, Ok(cancelled)));
        assert!(!st.any_cli_install_running());
    }

    #[test]
    fn a_refresh_that_finds_the_cli_clears_old_results_and_failure_logs_are_capped() {
        let mut st = AppState::initial();
        let _ = st.update(Message::StartCliInstall(PoolKind::Grok));
        let mut failed = cli_result(PoolKind::Grok, false, Some("exit 1"));
        failed.logs = (0..400).map(|i| format!("line {i}")).collect();
        let _ = st.update(Message::CliInstallFinished(PoolKind::Grok, Ok(failed)));
        match st.cli_progress(PoolKind::Grok) {
            CliInstallProgress::Failed { logs, .. } => {
                assert_eq!(logs.len(), backend::CLI_INSTALL_LOG_CAP);
                assert_eq!(logs.last().map(String::as_str), Some("line 399"));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        // Installed by hand, then "상태 새로고침".
        let _ = st.update(Message::RefreshExternalClis);
        let seq = st.external_cli_seq;
        let _ = st.update(Message::ExternalClisLoaded(
            seq,
            Box::new(ExternalCliScan {
                clis: vec![cli_vm(PoolKind::Grok, true), cli_vm(PoolKind::Cursor, false)],
                agy_custom_oauth: false,
            }),
        ));
        assert_eq!(st.cli_progress(PoolKind::Grok), &CliInstallProgress::Idle);
        assert!(st.external_clis[&PoolKind::Grok].installed);
    }

    /// Detection at start: claude missing, codex installed, agy only named by an env override
    /// (path known, file missing), grok and cursor missing.
    fn first_start_scan(seq: u64) -> Message {
        let mut agy = cli_vm(PoolKind::Agy, false);
        agy.bin_path = Some("/custom/agy".to_string());
        Message::ExternalClisLoaded(
            seq,
            Box::new(ExternalCliScan {
                clis: vec![
                    cli_vm(PoolKind::Anthropic, false),
                    cli_vm(PoolKind::Codex, true),
                    agy,
                    cli_vm(PoolKind::Grok, false),
                    cli_vm(PoolKind::Cursor, false),
                ],
                agy_custom_oauth: false,
            }),
        )
    }

    #[test]
    fn first_start_installs_only_the_missing_auto_install_clis_once() {
        let mut st = AppState::initial();
        let _ = st.arm_cli_auto_install(true);
        assert!(st.cli_auto_install_pending);

        let _ = st.update(first_start_scan(1));
        assert!(!st.cli_auto_install_pending);
        assert!(st.cli_progress(PoolKind::Anthropic).is_running());
        for pool in [PoolKind::Codex, PoolKind::Agy, PoolKind::Grok, PoolKind::Cursor, PoolKind::Gateway] {
            assert_eq!(st.cli_progress(pool), &CliInstallProgress::Idle, "{pool:?}");
        }
        assert!(st.toast.as_ref().is_some_and(|t| !t.is_error));

        // The claude install failed; a later detection (e.g. "상태 새로고침") never restarts it.
        let _ = st.update(Message::CliInstallFinished(
            PoolKind::Anthropic,
            Ok(cli_result(PoolKind::Anthropic, false, Some("exit 1"))),
        ));
        let _ = st.update(first_start_scan(2));
        assert!(matches!(st.cli_progress(PoolKind::Anthropic), CliInstallProgress::Failed { .. }));
        assert!(!st.any_cli_install_running());
    }

    #[test]
    fn first_start_queues_multiple_missing_auto_install_clis_sequentially() {
        let mut st = AppState::initial();
        let _ = st.arm_cli_auto_install(true);

        let scan = Message::ExternalClisLoaded(
            1,
            Box::new(ExternalCliScan {
                clis: vec![
                    cli_vm(PoolKind::Anthropic, false),
                    cli_vm(PoolKind::Codex, false),
                    cli_vm(PoolKind::Agy, true),
                    cli_vm(PoolKind::Grok, false),
                    cli_vm(PoolKind::Cursor, false),
                ],
                agy_custom_oauth: false,
            }),
        );
        let _ = st.update(scan);
        // Only the first missing auto-install CLI starts immediately so they never contend on the
        // shared inter-process install lock.
        assert!(st.cli_progress(PoolKind::Anthropic).is_running());
        assert_eq!(st.cli_progress(PoolKind::Codex), &CliInstallProgress::Idle);

        // Once Anthropic finishes (even with failure), Codex starts next.
        let _ = st.update(Message::CliInstallFinished(
            PoolKind::Anthropic,
            Ok(cli_result(PoolKind::Anthropic, false, Some("exit 1"))),
        ));
        assert!(st.cli_progress(PoolKind::Codex).is_running());

        let _ = st.update(Message::CliInstallFinished(
            PoolKind::Codex,
            Ok(cli_result(PoolKind::Codex, true, None)),
        ));
        assert!(!st.any_cli_install_running());
    }

    #[test]
    fn no_auto_install_unless_first_normal_start() {
        // Not the first start.
        let mut st = AppState::initial();
        let _ = st.arm_cli_auto_install(false);
        let _ = st.update(first_start_scan(1));
        assert!(!st.any_cli_install_running());
        assert!(st.toast.is_none());

        // First start, but the `--minimized` autostart.
        let mut st = AppState::initial();
        st.start_minimized = true;
        let _ = st.arm_cli_auto_install(true);
        assert!(!st.cli_auto_install_pending);
        let _ = st.update(first_start_scan(1));
        assert!(!st.any_cli_install_running());
    }

    #[test]
    fn a_running_install_is_never_started_twice_and_cancel_sets_its_flag() {
        let mut st = AppState::initial();
        let _ = st.update(Message::StartCliInstall(PoolKind::Grok));
        let flag = st.cli_install_cancel.get(&PoolKind::Grok).cloned().unwrap();
        let started = st.cli_progress(PoolKind::Grok).clone();
        assert!(started.is_running());
        assert!(st.any_cli_install_running());

        let _ = st.update(Message::StartCliInstall(PoolKind::Grok));
        assert!(Arc::ptr_eq(&flag, st.cli_install_cancel.get(&PoolKind::Grok).unwrap()));
        assert_eq!(st.cli_progress(PoolKind::Grok), &started);

        // Gateway has nothing to install.
        let _ = st.update(Message::StartCliInstall(PoolKind::Gateway));
        assert!(!st.cli_install.contains_key(&PoolKind::Gateway));

        let _ = st.update(Message::CancelCliInstall(PoolKind::Grok));
        assert!(flag.load(Ordering::SeqCst));
        let mut cancelled = cli_result(PoolKind::Grok, false, None);
        cancelled.cancelled = true;
        let _ = st.update(Message::CliInstallFinished(PoolKind::Grok, Ok(cancelled)));
        assert!(!st.any_cli_install_running());
        assert!(st.cli_install_cancel.is_empty() && st.cli_install_logs.is_empty());
        assert!(matches!(
            st.cli_progress(PoolKind::Grok),
            CliInstallProgress::Failed { error, .. } if error.contains("취소")
        ));
        assert!(!st.toast.as_ref().unwrap().is_error, "a user cancel is not an error");
        // After it ended, a retry starts a fresh install.
        let _ = st.update(Message::StartCliInstall(PoolKind::Grok));
        assert!(!Arc::ptr_eq(&flag, st.cli_install_cancel.get(&PoolKind::Grok).unwrap()));
    }

    #[test]
    fn install_log_buffer_is_capped_and_ticks_copy_it_into_the_progress() {
        let mut buf = Vec::new();
        for i in 0..250 {
            backend::push_install_log_line(&mut buf, &format!("line {i}"), backend::CLI_INSTALL_LOG_CAP);
        }
        assert_eq!(buf.len(), backend::CLI_INSTALL_LOG_CAP);
        assert_eq!(buf.first().map(String::as_str), Some("line 50"));
        assert_eq!(buf.last().map(String::as_str), Some("line 249"));
        let tail = backend::log_tail(&buf, CLI_LOG_VIEWER_LINES);
        assert_eq!(tail.len(), CLI_LOG_VIEWER_LINES);
        assert_eq!(tail.last().map(String::as_str), Some("line 249"));
        assert_eq!(backend::log_tail(&buf[..2], CLI_LOG_VIEWER_LINES).len(), 2);

        let mut st = AppState::initial();
        let _ = st.update(Message::StartCliInstall(PoolKind::Cursor));
        let shared = st.cli_install_logs.get(&PoolKind::Cursor).cloned().unwrap();
        backend::push_install_log_line(&mut shared.lock().unwrap(), "Installing cursor-agent", 3);
        let _ = st.update(Message::CliInstallLogTick);
        assert!(matches!(
            st.cli_progress(PoolKind::Cursor),
            CliInstallProgress::Running { logs, .. } if logs == &vec!["Installing cursor-agent".to_string()]
        ));
        // A failure keeps the lines gathered so far when the installer could not report its own.
        let _ = st.update(Message::CliInstallFinished(PoolKind::Cursor, Err("spawn failed".to_string())));
        assert!(matches!(
            st.cli_progress(PoolKind::Cursor),
            CliInstallProgress::Failed { logs, .. } if logs.len() == 1
        ));
        // Ticks after the end change nothing.
        let before = st.cli_progress(PoolKind::Cursor).clone();
        let _ = st.update(Message::CliInstallLogTick);
        assert_eq!(st.cli_progress(PoolKind::Cursor), &before);
    }

    #[test]
    fn install_failures_keep_secrets_masked_in_state_logs_and_toasts() {
        let token = "sk-ant-oat01-AAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let mut buf = Vec::new();
        backend::push_install_log_line(&mut buf, &format!("Authorization: Bearer {token}"), 10);
        assert!(!buf[0].contains(token));

        let mut st = AppState::initial();
        let _ = st.update(Message::StartCliInstall(PoolKind::Anthropic));
        let _ = st.update(Message::CliInstallFinished(
            PoolKind::Anthropic,
            Err(format!("download failed: access_token={token}")),
        ));
        match st.cli_progress(PoolKind::Anthropic) {
            CliInstallProgress::Failed { error, .. } => {
                assert!(!error.contains(token));
                assert!(error.contains("[redacted]"));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        let toast = st.toast.as_ref().unwrap();
        assert!(toast.is_error && !toast.message.contains(token));

        // A script that ran and failed: its error and log lines are masked too.
        let _ = st.update(Message::StartCliInstall(PoolKind::Codex));
        let mut failed = cli_result(PoolKind::Codex, false, Some(&format!("exit 1: token={token}")));
        failed.logs = vec![format!("echo {token}")];
        let _ = st.update(Message::CliInstallFinished(PoolKind::Codex, Ok(failed)));
        match st.cli_progress(PoolKind::Codex) {
            CliInstallProgress::Failed { error, logs } => {
                assert!(!error.contains(token));
                assert!(logs.iter().all(|l| !l.contains(token)));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(!st.external_clis[&PoolKind::Codex].installed);
    }

    #[test]
    fn an_older_detection_pass_never_hides_a_finished_install() {
        let mut st = AppState::initial();
        let _ = st.update(Message::RefreshExternalClis);
        assert!(st.external_cli_scan_in_flight);
        let scan_seq = st.external_cli_seq;
        // A second refresh while one runs is ignored.
        let _ = st.update(Message::RefreshExternalClis);
        assert_eq!(st.external_cli_seq, scan_seq);

        let _ = st.update(Message::StartCliInstall(PoolKind::Grok));
        let _ = st.update(Message::CliInstallFinished(PoolKind::Grok, Ok(cli_result(PoolKind::Grok, true, None))));
        // The pass started before the install finished still says "missing" for Grok.
        let _ = st.update(Message::ExternalClisLoaded(
            scan_seq,
            Box::new(ExternalCliScan {
                clis: vec![cli_vm(PoolKind::Grok, false), cli_vm(PoolKind::Anthropic, false)],
                agy_custom_oauth: true,
            }),
        ));
        assert!(!st.external_cli_scan_in_flight);
        assert!(st.external_clis[&PoolKind::Grok].installed);
        assert!(!st.external_clis[&PoolKind::Anthropic].installed);
        assert!(st.agy_custom_oauth);
    }

    // ── TeamProxy self-update (pure state transitions; no engine call, no network) ──

    fn supported_target() -> SelfUpdateTarget {
        SelfUpdateTarget::LinuxStaticCli {
            bin_path: std::path::PathBuf::from("/opt/teamproxy/teamproxy"),
            arch: "x64".to_string(),
        }
    }

    fn update_info(latest: &str, available: bool, supported: bool) -> Box<UpdateInfo> {
        Box::new(UpdateInfo {
            current: APP_VERSION.to_string(),
            latest: latest.to_string(),
            update_available: available,
            asset: supported.then(|| format!("TeamProxy-{latest}-linux-x64-musl-cli.tar.gz")),
            supported,
            reason: (!supported).then(|| "이 설치 위치는 자동 업데이트를 지원하지 않습니다.".to_string()),
            release: teamproxy_core::updater::ReleaseInfo {
                tag: format!("v{latest}"),
                version: latest.to_string(),
                assets: Vec::new(),
                notes: String::new(),
                via_fallback: false,
            },
        })
    }

    fn update_state(auto_update: bool) -> AppState {
        let mut st = AppState::initial();
        st.self_update.auto_update = auto_update;
        st.self_update.target = Some(supported_target());
        st
    }

    fn finish_check(st: &mut AppState, manual: bool, result: Result<Box<UpdateInfo>, SelfUpdateError>) {
        let seq = st.self_update.seq;
        let _ = st.update(Message::UpdateCheckFinished { seq, manual, result });
    }

    fn finish_install(st: &mut AppState, result: Result<SelfUpdateOutcome, SelfUpdateError>) {
        let seq = st.self_update.seq;
        let version = match &st.self_update.stage {
            UpdateStage::Downloading { version, .. }
            | UpdateStage::Verifying { version }
            | UpdateStage::Applying { version } => version.clone(),
            other => panic!("no install running: {other:?}"),
        };
        let _ = st.update(Message::UpdateInstallFinished { seq, version, result: result.map(Box::new) });
    }

    fn applied(to: &str) -> SelfUpdateOutcome {
        SelfUpdateOutcome::Applied { from: APP_VERSION.to_string(), to: to.to_string(), replaced: Vec::new() }
    }

    fn failure(kind: teamproxy_core::updater::UpdateFailureKind, message: &str) -> SelfUpdateError {
        SelfUpdateError::new(kind, message)
    }

    #[test]
    fn auto_update_off_never_schedules_a_check_but_manual_check_works() {
        let mut st = update_state(false);
        let _ = st.update(Message::UpdateScheduleTick);
        assert_eq!(st.self_update.stage, UpdateStage::Idle);
        assert_eq!(st.self_update.seq, 0);
        assert!(st.self_update.last_check_ms.is_none());
        assert!(!st.self_update.auto_check_due(now_ms()));

        let _ = st.update(Message::CheckForUpdate);
        assert_eq!(st.self_update.stage, UpdateStage::Checking);
        assert_eq!(st.self_update.seq, 1);

        // Auto on, but no inspected target / an install that cannot update in place: no request.
        let mut st = AppState::initial();
        assert!(st.self_update.auto_update, "auto-update defaults to on");
        let _ = st.update(Message::UpdateScheduleTick);
        assert_eq!(st.self_update.stage, UpdateStage::Idle);
        st.self_update.target = Some(SelfUpdateTarget::Unsupported(
            teamproxy_core::updater::UnsupportedInstallReason::DevBuild,
        ));
        let _ = st.update(Message::UpdateScheduleTick);
        assert_eq!(st.self_update.seq, 0);
    }

    #[test]
    fn automatic_checks_run_first_and_then_every_six_hours() {
        let mut st = update_state(true);
        let now = now_ms();
        assert!(st.self_update.auto_check_due(now));
        let _ = st.update(Message::UpdateScheduleTick);
        assert_eq!(st.self_update.stage, UpdateStage::Checking);
        // A second tick while a check runs starts nothing.
        let _ = st.update(Message::UpdateScheduleTick);
        assert_eq!(st.self_update.seq, 1);

        finish_check(&mut st, false, Ok(update_info(APP_VERSION, false, true)));
        assert!(matches!(st.self_update.stage, UpdateStage::UpToDate { .. }));
        assert_eq!(st.self_update.status_line(), "최신 버전");
        assert!(st.toast.is_none(), "an automatic up-to-date check is silent");

        let last = st.self_update.last_check_ms.unwrap();
        assert!(!st.self_update.auto_check_due(last + UPDATE_CHECK_INTERVAL_MS - 1));
        assert!(st.self_update.auto_check_due(last + UPDATE_CHECK_INTERVAL_MS));
        st.self_update.last_check_ms = Some(now_ms() - UPDATE_CHECK_INTERVAL_MS);
        let _ = st.update(Message::UpdateScheduleTick);
        assert_eq!(st.self_update.stage, UpdateStage::Checking);
        assert_eq!(st.self_update.seq, 2);
    }

    #[test]
    fn update_banner_transitions_checking_downloading_ready_and_later_hides_it() {
        use teamproxy_core::updater::UpdateEvent;
        let mut st = update_state(true);
        let _ = st.update(Message::UpdateScheduleTick);
        finish_check(&mut st, false, Ok(update_info("2.0.21", true, true)));
        assert_eq!(
            st.self_update.stage,
            UpdateStage::Downloading { version: "2.0.21".to_string(), received: 0, total: None }
        );
        assert!(st.self_update.install_is_auto && st.self_update.cancel.is_some());
        assert_eq!(st.self_update.seq, 2, "the install gets its own id");
        assert!(st.self_update.banner_version().is_none());

        st.self_update.progress.record(&UpdateEvent::Download { received: 50, total: Some(200) });
        let _ = st.update(Message::UpdateProgressTick);
        assert_eq!(
            st.self_update.stage,
            UpdateStage::Downloading { version: "2.0.21".to_string(), received: 50, total: Some(200) }
        );
        assert_eq!(st.self_update.status_line(), "v2.0.21 다운로드 25%");
        st.self_update.progress.record(&UpdateEvent::Verify { asset: "a.tar.gz".to_string() });
        let _ = st.update(Message::UpdateProgressTick);
        assert_eq!(st.self_update.stage, UpdateStage::Verifying { version: "2.0.21".to_string() });
        st.self_update.progress.record(&UpdateEvent::Apply { version: "2.0.21".to_string() });
        let _ = st.update(Message::UpdateProgressTick);
        assert_eq!(st.self_update.stage, UpdateStage::Applying { version: "2.0.21".to_string() });

        finish_install(&mut st, Ok(applied("2.0.21")));
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.21".to_string() });
        assert_eq!(st.self_update.banner_version(), Some("2.0.21"));
        assert_eq!(st.self_update.status_line(), "v2.0.21 준비됨");
        assert!(st.self_update.cancel.is_none());

        // Ready: waits 6 hours before checking again; same version stays Ready with zero downloads.
        let last = st.self_update.last_check_ms.unwrap();
        assert!(!st.self_update.auto_check_due(last + UPDATE_CHECK_INTERVAL_MS - 1));
        assert!(st.self_update.auto_check_due(last + UPDATE_CHECK_INTERVAL_MS));
        let seq_before = st.self_update.seq;
        let _ = st.update(Message::UpdateScheduleTick);
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.21".to_string() });
        assert_eq!(st.self_update.seq, seq_before);

        st.self_update.last_check_ms = Some(now_ms() - UPDATE_CHECK_INTERVAL_MS);
        let _ = st.update(Message::UpdateScheduleTick);
        assert_eq!(st.self_update.stage, UpdateStage::Checking);
        assert_eq!(st.self_update.ready_version(), Some("2.0.21"));
        finish_check(&mut st, false, Ok(update_info("2.0.21", true, true)));
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.21".to_string() });
        assert!(!st.self_update.is_installing());

        // "나중에" hides the banner for this session only; a manual check shows it again.
        let _ = st.update(Message::DeferUpdate);
        assert!(st.self_update.banner_version().is_none());
        assert_eq!(st.self_update.ready_version(), Some("2.0.21"));
        let _ = st.update(Message::CheckForUpdate);
        assert_eq!(st.self_update.banner_version(), Some("2.0.21"));
        finish_check(&mut st, true, Ok(update_info("2.0.21", false, true)));
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.21".to_string() });
        assert_eq!(st.self_update.banner_version(), Some("2.0.21"));
        assert!(st
            .toast
            .as_ref()
            .is_some_and(|t| !t.is_error && t.message.contains("v2.0.21")));
    }

    #[test]
    fn ready_state_rechecks_every_six_hours_skips_same_version_and_installs_newer() {
        let mut st = update_state(true);
        let _ = st.update(Message::UpdateScheduleTick);
        finish_check(&mut st, false, Ok(update_info("2.0.21", true, true)));
        finish_install(&mut st, Ok(applied("2.0.21")));
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.21".to_string() });

        // Hide banner with "나중에": automatic re-checks keep it hidden while no newer version exists.
        let _ = st.update(Message::DeferUpdate);
        assert!(st.self_update.deferred);
        assert!(st.self_update.banner_version().is_none());

        let last = st.self_update.last_check_ms.unwrap();
        assert!(!st.self_update.auto_check_due(last + UPDATE_CHECK_INTERVAL_MS - 1));
        assert!(st.self_update.auto_check_due(last + UPDATE_CHECK_INTERVAL_MS));

        for same_or_older in ["2.0.21", "v2.0.21", "2.0.20"] {
            st.self_update.last_check_ms = Some(now_ms() - UPDATE_CHECK_INTERVAL_MS);
            let _ = st.update(Message::UpdateScheduleTick);
            assert_eq!(st.self_update.stage, UpdateStage::Checking);
            assert_eq!(st.self_update.ready_version(), Some("2.0.21"));
            assert!(st.self_update.banner_version().is_none());
            finish_check(&mut st, false, Ok(update_info(same_or_older, true, true)));
            assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.21".to_string() });
            assert!(!st.self_update.is_installing(), "never re-download {same_or_older}");
            assert!(st.self_update.deferred, "automatic up-to-date check preserves defer");
            assert!(st.self_update.banner_version().is_none());
            assert!(st.toast.is_none());
        }

        // Six hours later a newer release arrives: install starts automatically, banner & restart are blocked.
        st.self_update.last_check_ms = Some(now_ms() - UPDATE_CHECK_INTERVAL_MS);
        let _ = st.update(Message::UpdateScheduleTick);
        finish_check(&mut st, false, Ok(update_info("2.0.22", true, true)));
        assert_eq!(
            st.self_update.stage,
            UpdateStage::Downloading { version: "2.0.22".to_string(), received: 0, total: None }
        );
        assert!(st.self_update.is_installing());
        assert_eq!(st.self_update.ready_version(), Some("2.0.21"));
        assert!(st.self_update.banner_version().is_none());
        let _ = st.update(Message::RestartForUpdate);
        assert!(!st.self_update.restarting && !st.quitting, "restart blocked during install");

        finish_install(&mut st, Ok(applied("2.0.22")));
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.22".to_string() });
        assert_eq!(st.self_update.ready_version(), Some("2.0.22"));
        assert!(!st.self_update.deferred);
        assert_eq!(st.self_update.banner_version(), Some("2.0.22"));

        // With auto_update disabled, Ready never schedules automatic checks.
        let _ = st.update(Message::ToggleAutoUpdate(false));
        st.self_update.last_check_ms = Some(now_ms() - UPDATE_CHECK_INTERVAL_MS);
        assert!(!st.self_update.auto_check_due(now_ms()));
        let seq_before = st.self_update.seq;
        let _ = st.update(Message::UpdateScheduleTick);
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.22".to_string() });
        assert_eq!(st.self_update.seq, seq_before);
    }

    #[test]
    fn ready_state_preserves_ready_version_on_newer_hold_error_cancel_and_restart() {
        use teamproxy_core::updater::UpdateFailureKind;

        let make_ready = || {
            let mut st = update_state(true);
            let _ = st.update(Message::UpdateScheduleTick);
            finish_check(&mut st, false, Ok(update_info("2.0.21", true, true)));
            finish_install(&mut st, Ok(applied("2.0.21")));
            st
        };

        // 1. Newer release install fails → held, previous ready version stays restartable,
        //    same newer release stays held, even newer release clears hold and installs.
        let mut st = make_ready();
        st.self_update.last_check_ms = Some(now_ms() - UPDATE_CHECK_INTERVAL_MS);
        let _ = st.update(Message::UpdateScheduleTick);
        finish_check(&mut st, false, Ok(update_info("2.0.22", true, true)));
        assert!(st.self_update.is_installing());
        assert!(
            st.self_update.banner_version().is_none(),
            "banner hidden while installing newer version even when not deferred"
        );
        let _ = st.update(Message::RestartForUpdate);
        assert!(!st.self_update.restarting);

        finish_install(&mut st, Err(failure(UpdateFailureKind::Security, "서명 검증 실패")));
        assert_eq!(st.self_update.held_version.as_deref(), Some("2.0.22"));
        assert!(matches!(st.self_update.stage, UpdateStage::Failed { .. }));
        assert_eq!(st.self_update.ready_version(), Some("2.0.21"));
        assert_eq!(st.self_update.banner_version(), Some("2.0.21"));

        // Next automatic check still holds 2.0.22 and preserves ready 2.0.21.
        st.self_update.last_check_ms = Some(now_ms() - UPDATE_CHECK_INTERVAL_MS);
        let _ = st.update(Message::UpdateScheduleTick);
        finish_check(&mut st, false, Ok(update_info("2.0.22", true, true)));
        assert_eq!(st.self_update.stage, UpdateStage::Available { version: "2.0.22".to_string() });
        assert!(!st.self_update.is_installing());
        assert_eq!(st.self_update.held_version.as_deref(), Some("2.0.22"));
        assert_eq!(st.self_update.ready_version(), Some("2.0.21"));

        // Next automatic check with 2.0.23 releases hold and installs 2.0.23.
        st.self_update.last_check_ms = Some(now_ms() - UPDATE_CHECK_INTERVAL_MS);
        let _ = st.update(Message::UpdateScheduleTick);
        finish_check(&mut st, false, Ok(update_info("2.0.23", true, true)));
        assert!(st.self_update.is_installing());
        assert!(st.self_update.held_version.is_none());
        finish_install(&mut st, Ok(applied("2.0.23")));
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.23".to_string() });
        assert_eq!(st.self_update.ready_version(), Some("2.0.23"));

        // 2. Cancelling a newer download keeps the previous ready version intact, and an
        //    UpToDate install outcome restores Ready instead of overwriting it.
        let mut st = make_ready();
        st.self_update.last_check_ms = Some(now_ms() - UPDATE_CHECK_INTERVAL_MS);
        let _ = st.update(Message::UpdateScheduleTick);
        finish_check(&mut st, false, Ok(update_info("2.0.22", true, true)));
        let _ = st.update(Message::CancelUpdate);
        finish_install(&mut st, Err(failure(UpdateFailureKind::Other, "다운로드가 취소되었습니다")));
        assert_eq!(st.self_update.stage, UpdateStage::Available { version: "2.0.22".to_string() });
        assert!(st.self_update.held_version.is_none());
        assert_eq!(st.self_update.ready_version(), Some("2.0.21"));
        assert_eq!(st.self_update.banner_version(), Some("2.0.21"));

        st.self_update.last_check_ms = Some(now_ms() - UPDATE_CHECK_INTERVAL_MS);
        let _ = st.update(Message::UpdateScheduleTick);
        finish_check(&mut st, false, Ok(update_info("2.0.22", true, true)));
        finish_install(
            &mut st,
            Ok(SelfUpdateOutcome::UpToDate {
                current: "2.0.21".to_string(),
                latest: "2.0.21".to_string(),
            }),
        );
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.21".to_string() });
        assert_eq!(st.self_update.ready_version(), Some("2.0.21"));

        // 3. Automatic check network failure quietly restores Ready; manual failure shows toast but keeps ready.
        let mut st = make_ready();
        st.self_update.last_check_ms = Some(now_ms() - UPDATE_CHECK_INTERVAL_MS);
        let _ = st.update(Message::UpdateScheduleTick);
        finish_check(&mut st, false, Err(failure(UpdateFailureKind::Network, "연결 실패")));
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.21".to_string() });
        assert!(st.toast.is_none());
        assert_eq!(st.self_update.ready_version(), Some("2.0.21"));

        let _ = st.update(Message::CheckForUpdate);
        finish_check(&mut st, true, Err(failure(UpdateFailureKind::Network, "연결 실패")));
        assert!(matches!(st.self_update.stage, UpdateStage::Failed { version: None, .. }));
        assert!(st.toast.as_ref().is_some_and(|t| t.is_error && t.message.contains("연결 실패")));
        assert_eq!(st.self_update.ready_version(), Some("2.0.21"));
        assert_eq!(st.self_update.banner_version(), Some("2.0.21"));

        // 4. Turning auto-update off during an automatic check in Ready returns to Ready and ignores late results.
        let mut st = make_ready();
        st.self_update.last_check_ms = Some(now_ms() - UPDATE_CHECK_INTERVAL_MS);
        let _ = st.update(Message::UpdateScheduleTick);
        assert_eq!(st.self_update.stage, UpdateStage::Checking);
        let in_flight_seq = st.self_update.seq;
        let _ = st.update(Message::ToggleAutoUpdate(false));
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.21".to_string() });
        assert!(st.self_update.seq > in_flight_seq);
        assert!(!st.self_update.check_is_auto);
        let _ = st.update(Message::UpdateCheckFinished {
            seq: in_flight_seq,
            manual: false,
            result: Ok(update_info("2.0.22", true, true)),
        });
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.21".to_string() });
        assert!(!st.self_update.is_installing());

        // 5. RestartForUpdate during an in-flight check invalidates the check and enters restarting.
        let mut st = make_ready();
        st.self_update.last_check_ms = Some(now_ms() - UPDATE_CHECK_INTERVAL_MS);
        let _ = st.update(Message::UpdateScheduleTick);
        assert_eq!(st.self_update.stage, UpdateStage::Checking);
        let in_flight_seq = st.self_update.seq;
        let _ = st.update(Message::RestartForUpdate);
        assert!(st.self_update.restarting && st.quitting);
        assert!(st.self_update.seq > in_flight_seq);
        assert!(!st.self_update.check_is_auto);
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.21".to_string() });
        let _ = st.update(Message::UpdateCheckFinished {
            seq: in_flight_seq,
            manual: false,
            result: Ok(update_info("2.0.22", true, true)),
        });
        assert!(st.self_update.restarting);
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.21".to_string() });
        assert!(!st.self_update.is_installing());
    }

    #[test]
    fn effective_version_for_picks_higher_of_running_and_ready() {
        assert_eq!(effective_version_for("2.0.24", None), "2.0.24");
        assert_eq!(effective_version_for("2.0.24", Some("2.0.25")), "2.0.25");
        assert_eq!(effective_version_for("2.0.25", Some("2.0.25")), "2.0.25");
        assert_eq!(effective_version_for("2.0.25", Some("2.0.24")), "2.0.25");
    }

    #[test]
    fn a_failed_version_is_held_until_a_manual_check_or_a_newer_release() {
        use teamproxy_core::updater::UpdateFailureKind;
        let mut st = update_state(true);
        let _ = st.update(Message::UpdateScheduleTick);
        finish_check(&mut st, false, Ok(update_info("2.0.21", true, true)));
        finish_install(&mut st, Err(failure(UpdateFailureKind::Security, "서명 검증 실패")));
        assert_eq!(
            st.self_update.stage,
            UpdateStage::Failed {
                version: Some("2.0.21".to_string()),
                kind: UpdateFailureKind::Security,
                message: "서명 검증 실패".to_string(),
            }
        );
        assert_eq!(st.self_update.held_version.as_deref(), Some("2.0.21"));
        assert!(st.toast.as_ref().is_some_and(|t| t.is_error && t.message.contains("2.0.21")));

        // Automatic check: same version → held, nothing downloads.
        st.self_update.last_check_ms = None;
        let _ = st.update(Message::UpdateScheduleTick);
        finish_check(&mut st, false, Ok(update_info("v2.0.21", true, true)));
        assert_eq!(st.self_update.stage, UpdateStage::Available { version: "v2.0.21".to_string() });
        assert!(st.self_update.status_line().contains("보류"));
        assert!(!st.self_update.is_installing());

        // A newer release releases the hold and installs automatically.
        let mut newer = update_state(true);
        newer.self_update.held_version = Some("2.0.21".to_string());
        let _ = newer.update(Message::UpdateScheduleTick);
        finish_check(&mut newer, false, Ok(update_info("2.0.22", true, true)));
        assert!(newer.self_update.is_installing());
        assert!(newer.self_update.held_version.is_none());

        // A manual check retries the held version.
        let _ = st.update(Message::CheckForUpdate);
        finish_check(&mut st, true, Ok(update_info("2.0.21", true, true)));
        assert!(st.self_update.is_installing());
        assert!(!st.self_update.install_is_auto);
        assert!(st.self_update.held_version.is_none());
        finish_install(&mut st, Ok(applied("2.0.21")));
        assert_eq!(st.self_update.ready_version(), Some("2.0.21"));
    }

    #[test]
    fn cancel_and_auto_off_stop_an_install_without_holding_the_version() {
        use teamproxy_core::updater::UpdateFailureKind;
        let mut st = update_state(true);
        let _ = st.update(Message::UpdateScheduleTick);
        finish_check(&mut st, false, Ok(update_info("2.0.21", true, true)));
        let flag = st.self_update.cancel.clone().unwrap();
        let _ = st.update(Message::CancelUpdate);
        assert!(flag.load(Ordering::SeqCst));
        finish_install(&mut st, Err(failure(UpdateFailureKind::Other, "다운로드가 취소되었습니다")));
        assert_eq!(st.self_update.stage, UpdateStage::Available { version: "2.0.21".to_string() });
        assert!(st.self_update.held_version.is_none());
        assert!(st.toast.as_ref().is_some_and(|t| !t.is_error));

        // Turning auto-update off cancels an automatic install...
        st.self_update.last_check_ms = None;
        let _ = st.update(Message::UpdateScheduleTick);
        finish_check(&mut st, false, Ok(update_info("2.0.21", true, true)));
        let flag = st.self_update.cancel.clone().unwrap();
        let _ = st.update(Message::ToggleAutoUpdate(false));
        assert!(!st.self_update.auto_update);
        assert!(flag.load(Ordering::SeqCst));

        // ...but never a manual one.
        let mut manual = update_state(false);
        let _ = manual.update(Message::CheckForUpdate);
        finish_check(&mut manual, true, Ok(update_info("2.0.21", true, true)));
        let flag = manual.self_update.cancel.clone().unwrap();
        let _ = manual.update(Message::ToggleAutoUpdate(false));
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[test]
    fn check_errors_unsupported_installs_and_stale_results() {
        use teamproxy_core::updater::UpdateFailureKind;
        let mut st = update_state(true);
        let _ = st.update(Message::UpdateScheduleTick);
        finish_check(&mut st, false, Err(failure(UpdateFailureKind::Network, "연결 실패")));
        assert!(matches!(
            st.self_update.stage,
            UpdateStage::Failed { version: None, kind: UpdateFailureKind::Network, .. }
        ));
        assert!(st.self_update.held_version.is_none(), "a failed check holds nothing");
        assert!(st.toast.is_none(), "an automatic check fails quietly");

        let _ = st.update(Message::CheckForUpdate);
        // A result for an older id is ignored.
        let _ = st.update(Message::UpdateCheckFinished {
            seq: st.self_update.seq - 1,
            manual: true,
            result: Ok(update_info("2.0.21", true, true)),
        });
        assert_eq!(st.self_update.stage, UpdateStage::Checking);
        finish_check(&mut st, true, Err(failure(UpdateFailureKind::Network, "연결 실패")));
        assert!(st.toast.as_ref().is_some_and(|t| t.is_error && t.message.contains("연결 실패")));

        let _ = st.update(Message::CheckForUpdate);
        finish_check(&mut st, true, Ok(update_info("2.0.21", true, false)));
        assert_eq!(
            st.self_update.stage,
            UpdateStage::Unsupported {
                reason: UnsupportedInstallReason::Unknown,
                message: "이 설치 위치는 자동 업데이트를 지원하지 않습니다.".to_string(),
            }
        );
        assert!(st.toast.as_ref().is_some_and(|t| t.is_error && t.message.contains("v2.0.21")));
        assert!(!st.self_update.is_installing());

        let _ = st.update(Message::CheckForUpdate);
        finish_check(&mut st, true, Ok(update_info(APP_VERSION, false, true)));
        assert!(st.toast.as_ref().is_some_and(|t| !t.is_error && t.message.contains("최신 버전")));

        // An install result with a stale id changes nothing.
        let _ = st.update(Message::CheckForUpdate);
        finish_check(&mut st, true, Ok(update_info("2.0.21", true, true)));
        let _ = st.update(Message::UpdateInstallFinished {
            seq: st.self_update.seq - 1,
            version: "2.0.21".to_string(),
            result: Ok(Box::new(applied("2.0.21"))),
        });
        assert!(st.self_update.is_installing());
    }

    #[test]
    fn restart_does_not_race_a_quit_timer_or_a_preference_write() {
        let mut st = update_state(true);
        st.self_update.stage = UpdateStage::Ready { version: "2.0.21".into() };
        let _ = st.update(Message::StartCliInstall(PoolKind::Grok));
        let _ = st.update(Message::QuitApp);
        assert_eq!(st.update(Message::RestartForUpdate).units(), 0);
        assert!(!st.self_update.restarting);

        let mut st = update_state(true);
        st.self_update.stage = UpdateStage::Ready { version: "2.0.21".into() };
        let _ = st.update(Message::ToggleAutoUpdate(false));
        assert_eq!(st.update(Message::RestartForUpdate).units(), 0);
        let _ = st.update(Message::AutoUpdateSaved(Ok(())));
        assert!(st.update(Message::RestartForUpdate).units() > 0);
    }

    #[test]
    fn cancelled_cli_waits_for_update_restart_but_not_for_normal_exit() {
        for restart in [true, false] {
            let mut st = update_state(true);
            st.self_update.stage = UpdateStage::Ready { version: "2.0.21".to_string() };
            let pool = PoolKind::Grok;
            let _ = st.update(Message::StartCliInstall(pool));
            let _ = st.update(if restart { Message::RestartForUpdate } else { Message::QuitApp });
            if restart {
                assert_eq!(st.update(Message::QuitApp).units(), 0);
            }
            let mut cancelled = cli_result(pool, false, None);
            cancelled.cancelled = true;
            let task = st.update(Message::CliInstallFinished(pool, Ok(cancelled)));
            assert_eq!(task.units() > 0, !restart, "early exit during restart preparation");
        }
    }

    #[test]
    fn automatic_checks_wait_for_the_toggle_write_and_ignore_repeated_clicks() {
        let mut st = update_state(false);
        let save = st.update(Message::ToggleAutoUpdate(true));
        assert_eq!(save.units(), 1, "only the preference write may start");
        assert_eq!(st.update(Message::ToggleAutoUpdate(true)).units(), 0);
        assert_eq!(st.update(Message::ToggleAutoUpdate(false)).units(), 0);
        let _ = st.update(Message::UpdateScheduleTick);
        assert!(!st.self_update.auto_update && !st.self_update.is_busy());
        let _ = st.update(Message::AutoUpdateSaved(Err("읽기 전용".into())));
        assert!(!st.self_update.auto_update && st.self_update.pending_auto_update.is_none());
        assert!(st.self_update.auto_update_error.is_some());
        assert_eq!(st.update(Message::ToggleAutoUpdate(true)).units(), 1);
        let _ = st.update(Message::AutoUpdateSaved(Ok(())));
        assert!(st.self_update.auto_update && st.self_update.check_is_auto);
        assert!(st.self_update.auto_update_error.is_none());
        let _ = st.update(Message::ToggleAutoUpdate(false));
        assert!(!st.self_update.is_busy() && !st.self_update.auto_update);
        let _ = st.update(Message::AutoUpdateSaved(Err("잠금 실패".into())));
        assert!(st.self_update.auto_update && !st.self_update.is_busy());
        let _ = st.update(Message::ToggleAutoUpdate(false));
        let _ = st.update(Message::AutoUpdateSaved(Ok(())));
        assert!(!st.self_update.auto_update && st.self_update.auto_update_error.is_none());
    }

    #[test]
    fn always_on_refreshes_an_open_install_tab_even_on_partial_success() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SelectNav(NavTab::Install));
        let old = st.install_seq;
        let _ = st.update(Message::AlwaysOnFinished(true, Ok(AlwaysOnOutcome {
            message: "자동 시작 등록, 저장 실패".into(),
            partial_failure: true,
        })));
        assert!(st.always_on && st.toast.as_ref().is_some_and(|toast| toast.is_error));
        let latest = st.install_seq;
        assert!(latest > old && st.install_loading);
        let _ = st.update(Message::InstallStatusLoaded(old, Err("오래된 오류".into())));
        assert!(st.install_loading && st.install_error.is_none());
        let _ = st.update(Message::InstallStatusLoaded(latest, Ok(Box::new(InstallViewState {
            bin_dir: "new".into(),
            ..Default::default()
        }))));
        let _ = st.update(Message::InstallStatusLoaded(old, Ok(Box::default())));
        assert!(!st.install_loading && st.install.bin_dir == "new");
        let _ = st.update(Message::RefreshInstallStatus);
        let _ = st.update(Message::InstallStatusLoaded(st.install_seq, Err("조회 거부".into())));
        assert_eq!(st.install_error.as_deref(), Some("조회 거부"));
        assert_eq!(st.install.bin_dir, "new", "keep the last successful read");
        let _ = st.update(Message::RefreshInstallStatus);
        assert!(st.install_loading && st.install_error.is_none());
    }

    #[test]
    fn restart_for_update_runs_once_and_cancels_cli_installs_first() {
        let mut st = update_state(true);
        let _ = st.update(Message::RestartForUpdate);
        assert!(!st.self_update.restarting, "nothing to apply yet");

        st.self_update.stage = UpdateStage::Ready { version: "2.0.21".to_string() };
        let _ = st.update(Message::StartCliInstall(PoolKind::Grok));
        let flag = st.cli_install_cancel[&PoolKind::Grok].clone();
        let _ = st.update(Message::RestartForUpdate);
        assert!(st.self_update.restarting && st.quitting);
        assert!(st.busy_action.is_some());
        assert!(flag.load(Ordering::SeqCst));
        // No new install and no update check while restarting.
        let _ = st.update(Message::StartCliInstall(PoolKind::Codex));
        assert!(!st.cli_progress(PoolKind::Codex).is_running());
        st.self_update.last_check_ms = None;
        let _ = st.update(Message::UpdateScheduleTick);
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.21".to_string() });
    }

    #[test]
    fn a_shared_switch_does_not_discard_an_auth_draft() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SharedByokUserChanged("next-user".into()));
        let _ = st.update(Message::SharedByokPasswordChanged("draft".into()));
        let _ = st.update(Message::ToggleSharedByokEnabled(false));
        let _ = st.update(Message::SharedByokActionFinished(None, "꺼짐".into(), Ok(SharedByokViewState {
            username: "saved".into(),
            basic_auth_enabled: true,
            ..Default::default()
        })));
        assert_eq!(st.shared_auth_user_input, "next-user");
        assert_eq!(st.shared_auth_pass_input, "draft");
        let _ = st.update(Message::SubmitSharedByokAuth);
        let submitted = st.shared_auth_revision;
        let _ = st.update(Message::SharedByokPasswordChanged("new draft".into()));
        let _ = st.update(Message::SharedByokActionFinished(
            Some(submitted), "저장됨".into(), Ok(SharedByokViewState::default()),
        ));
        assert_eq!(st.shared_auth_pass_input, "new draft");
    }

    #[test]
    fn late_remote_success_keeps_edits_made_after_submit() {
        let mut st = AppState::initial();
        let pool = st.selected_pool;
        let _ = st.update(Message::RemoteAllowLoginChanged("first@example.com".into()));
        let _ = st.update(Message::SubmitRemoteAllowLogin);
        let login_revision = st.remote_login_revision;
        let _ = st.update(Message::RemoteAllowLoginChanged("next@example.com".into()));
        let _ = st.update(Message::RemoteAllowLoginFinished(pool, login_revision, Ok("추가됨".into())));
        assert_eq!(st.remote_allow_login_input, "next@example.com");
        let _ = st.update(Message::RemoteClientTokenChanged("first".into()));
        let _ = st.update(Message::SubmitRemoteClientConnect);
        let token_revision = st.remote_token_revision;
        let _ = st.update(Message::RemoteClientTokenChanged("next".into()));
        let _ = st.update(Message::RemoteClientConnectFinished(pool, token_revision, Ok("연결됨".into())));
        assert_eq!(st.remote_client_token_input, "next");
    }

    #[test]
    fn restart_never_relaunches_while_another_owner_keeps_the_instance_lock() {
        let dir = std::env::temp_dir().join(format!(
            "teamproxy-gui-update-lock-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let guard = match teamproxy_platform::acquire_single_instance_in(&dir, "update-test", false).unwrap() {
            teamproxy_platform::SingleInstanceAcquisition::Primary(g) => Arc::new(g),
            teamproxy_platform::SingleInstanceAcquisition::Secondary { .. } => panic!("fresh dir is free"),
        };
        let extra_owner = guard.clone();
        let mut st = update_state(true);
        st.instance_guard = Some(guard);
        st.self_update.stage = UpdateStage::Ready { version: "2.0.21".to_string() };
        let _ = st.update(Message::RestartForUpdate);
        let _ = st.update(Message::UpdateRestartPrepared { saved: Ok(()) });
        // The lock could not really be released: the GUI stays, keeps the lock and says why.
        assert!(!st.self_update.restarting && !st.quitting && st.busy_action.is_none());
        assert!(st.instance_guard.is_some());
        assert!(st.toast.as_ref().is_some_and(|t| t.is_error && t.message.contains("잠금")));
        assert_eq!(st.self_update.ready_version(), Some("2.0.21"));
        drop(st);
        drop(extra_owner);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn instance_guard_is_released_only_by_its_last_owner() {
        struct Probe(Arc<std::sync::atomic::AtomicUsize>);
        impl Drop for Probe {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let drops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut slot = Some(Arc::new(Probe(drops.clone())));
        let other = slot.clone();
        assert!(!release_instance_guard(&mut slot));
        assert!(slot.is_some(), "a shared guard stays in place");
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(other);
        assert!(release_instance_guard(&mut slot));
        assert!(slot.is_none());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(release_instance_guard::<Probe>(&mut None));
    }

    #[test]
    fn pending_upgrade_notice_only_shows_for_running_pools_with_version() {
        assert_eq!(
            pending_upgrade_notice(true, Some("2.0.41")).as_deref(),
            Some("새 판 v2.0.41 대기 · 재시작 필요")
        );
        assert_eq!(
            pending_upgrade_notice(true, Some("v2.0.41")).as_deref(),
            Some("새 판 v2.0.41 대기 · 재시작 필요")
        );
        assert_eq!(pending_upgrade_notice(false, Some("2.0.41")), None);
        assert_eq!(pending_upgrade_notice(true, None), None);
        assert_eq!(pending_upgrade_notice(true, Some("   ")), None);
    }

    #[test]
    fn updated_notice_is_shown_once_after_a_restart() {
        assert_eq!(
            update_completed_notice(Some("2.0.19"), "2.0.20").as_deref(),
            Some("TeamProxy가 v2.0.20로 업데이트되었습니다 (이전 v2.0.19)")
        );
        assert_eq!(update_completed_notice(Some("v2.0.20"), "2.0.20"), None);
        assert_eq!(update_completed_notice(None, "2.0.20"), None);
        assert_eq!(update_completed_notice(Some(" "), "2.0.20"), None);

        let mut st = AppState::initial();
        let prefs = backend::GuiPreferences {
            auto_update: false,
            held_update_version: Some("2.0.30".to_string()),
            pending_updated_from: Some("2.0.0".to_string()),
            ..backend::GuiPreferences::default()
        };
        let _ = st.boot_self_update(&prefs, supported_target());
        assert!(!st.self_update.auto_update);
        assert_eq!(st.self_update.held_version.as_deref(), Some("2.0.30"));
        assert_eq!(st.self_update.target, Some(supported_target()));
        assert_eq!(st.self_update.stage, UpdateStage::Idle);
        let toast = st.toast.as_ref().expect("one-time notice");
        assert!(!toast.is_error);
        assert_eq!(
            toast.message,
            format!("TeamProxy가 v{APP_VERSION}로 업데이트되었습니다 (이전 v2.0.0)")
        );
    }

    /// A booted-like state whose gate reads a temp settings file (removed with the guard).
    fn gated_state(on: bool) -> (teamproxy_platform::TempDirGuard, std::path::PathBuf, AppState) {
        let dir = teamproxy_platform::create_unique_private_dir(&std::env::temp_dir(), "teamproxy-gui-gate-").unwrap();
        let prefs = dir.join("teamproxy-gui.json");
        write_setting(&prefs, on);
        let mut st = update_state(on);
        st.self_update.gate = Some(AutoUpdateGate {
            prefs: prefs.clone(),
            disabled_by_env: false,
            target: supported_target(),
        });
        (teamproxy_platform::TempDirGuard(dir), prefs, st)
    }

    /// What `self-update --auto on|off` does from another process.
    fn write_setting(prefs: &std::path::Path, on: bool) {
        teamproxy_core::auto_update::set_auto_update_enabled_at(prefs, on).unwrap();
    }

    #[test]
    fn setting_turned_off_in_the_file_stops_checks_and_downloads_of_a_running_app() {
        // Off before the scheduled check: the check never starts, although the last read said on.
        let (_dir, prefs, mut st) = gated_state(true);
        write_setting(&prefs, false);
        assert_eq!(st.update(Message::UpdateScheduleTick).units(), 0, "no check");
        assert_eq!((st.self_update.seq, &st.self_update.stage), (0, &UpdateStage::Idle));
        assert!(!st.self_update.auto_update, "the switch shows the file's value");

        // Off while the check ran: its result downloads nothing.
        let (_dir, prefs, mut st) = gated_state(true);
        assert!(st.update(Message::UpdateScheduleTick).units() > 0);
        write_setting(&prefs, false);
        let task = st.update(Message::UpdateCheckFinished {
            seq: st.self_update.seq,
            manual: false,
            result: Ok(update_info("2.0.99", true, true)),
        });
        assert_eq!(task.units(), 0, "no download");
        assert_eq!(st.self_update.stage, UpdateStage::Available { version: "2.0.99".to_string() });
        assert!(!st.self_update.auto_update);

        // Off during an automatic download: the next 2-second tick cancels it.
        let (_dir, prefs, mut st) = gated_state(true);
        let _ = st.update(Message::UpdateScheduleTick);
        finish_check(&mut st, false, Ok(update_info("2.0.99", true, true)));
        let cancel = st.self_update.cancel.clone().unwrap();
        write_setting(&prefs, false);
        let _ = st.update(Message::TickRefresh);
        assert!(cancel.load(Ordering::SeqCst) && !st.self_update.auto_update);

        // What the user starts by hand is not automatic work: it checks and installs as before.
        let (_dir, _prefs, mut st) = gated_state(false);
        assert!(st.update(Message::CheckForUpdate).units() > 0);
        let _ = st.update(Message::TickRefresh);
        finish_check(&mut st, true, Ok(update_info("2.0.99", true, true)));
        assert!(st.self_update.is_installing() && !st.self_update.install_is_auto);
    }

    #[test]
    fn setting_turned_on_in_the_file_starts_a_check_and_the_switch_never_flickers() {
        let (_dir, prefs, mut st) = gated_state(false);
        let _ = st.update(Message::TickRefresh);
        assert!(!st.self_update.auto_update && st.self_update.seq == 0);
        write_setting(&prefs, true);
        let _ = st.update(Message::TickRefresh);
        assert!(st.self_update.auto_update && st.self_update.check_is_auto);
        assert_eq!(st.self_update.stage, UpdateStage::Checking);

        // The user presses the switch: until that write is done the old file value is ignored.
        let _ = st.update(Message::ToggleAutoUpdate(false));
        let _ = st.update(Message::TickRefresh);
        assert!(!st.self_update.auto_update, "the pressed value stays");
        write_setting(&prefs, false);
        let _ = st.update(Message::AutoUpdateSaved(Ok(())));
        let _ = st.update(Message::TickRefresh);
        assert!(!st.self_update.auto_update && st.self_update.pending_auto_update.is_none());

        // A failed write goes back to the stored value and keeps its message on screen.
        let _ = st.update(Message::ToggleAutoUpdate(true));
        let _ = st.update(Message::AutoUpdateSaved(Err("읽기 전용".into())));
        let _ = st.update(Message::TickRefresh);
        assert!(!st.self_update.auto_update && st.self_update.auto_update_error.is_some());
    }

    #[test]
    fn environment_switch_blocks_automatic_checks_but_not_manual_ones() {
        let (_dir, _prefs, mut st) = gated_state(true);
        st.self_update.gate.as_mut().unwrap().disabled_by_env = true;
        assert_eq!(st.update(Message::UpdateScheduleTick).units(), 0);
        assert!(st.self_update.auto_update && st.self_update.env_blocked, "on, but blocked here");
        let info = update_info("2.0.99", true, true);
        assert_eq!(st.self_update.decide_after_check(&info, false), UpdateCheckDecision::AutoDisabled);
        assert!(st.update(Message::CheckForUpdate).units() > 0);
        finish_check(&mut st, true, Ok(info));
        assert!(st.self_update.is_installing());
    }

    #[test]
    fn only_a_final_failure_holds_the_version_others_retry_at_the_next_check() {
        use teamproxy_core::updater::UpdateFailureKind as Kind;
        for (kind, held) in [
            (Kind::Network, false),
            (Kind::Other, false),
            (Kind::DiskFull, false),
            (Kind::Unwritable, false),
            (Kind::Security, true),
            (Kind::UnsupportedPath, true),
        ] {
            let mut st = update_state(true);
            let _ = st.update(Message::UpdateScheduleTick);
            finish_check(&mut st, false, Ok(update_info("2.0.99", true, true)));
            finish_install(&mut st, Err(failure(kind, "실패")));
            assert_eq!(st.self_update.held_version.is_some(), held, "{kind:?}");
            assert!(matches!(st.self_update.stage, UpdateStage::Failed { .. }), "{kind:?}");
            // Not at once: the next automatic check, one interval later.
            assert_eq!(st.update(Message::UpdateScheduleTick).units(), 0, "{kind:?}");
            st.self_update.last_check_ms = Some(now_ms() - UPDATE_CHECK_INTERVAL_MS);
            let _ = st.update(Message::UpdateScheduleTick);
            finish_check(&mut st, false, Ok(update_info("2.0.99", true, true)));
            assert_eq!(st.self_update.is_installing(), !held, "{kind:?}");
        }
    }

    #[test]
    fn toggling_auto_update_off_during_automatic_check_blocks_late_download_and_install() {
        let mut st = update_state(true);
        let _ = st.update(Message::UpdateScheduleTick);
        assert_eq!(st.self_update.stage, UpdateStage::Checking);
        assert!(st.self_update.check_is_auto);
        let in_flight_seq = st.self_update.seq;

        // Turning auto-update off invalidates the in-flight automatic check and returns to Idle.
        let _ = st.update(Message::ToggleAutoUpdate(false));
        assert!(!st.self_update.auto_update);
        assert!(st.self_update.seq > in_flight_seq);
        assert_eq!(st.self_update.stage, UpdateStage::Idle);

        // Late arrival of the automatic check result does not download or install.
        let _ = st.update(Message::UpdateCheckFinished {
            seq: in_flight_seq,
            manual: false,
            result: Ok(update_info("2.0.21", true, true)),
        });
        assert_eq!(st.self_update.stage, UpdateStage::Idle);
        assert!(!st.self_update.is_installing());

        // Defence in depth: even if decide_after_check is called directly for an automatic check
        // while auto_update is off, it never schedules Install.
        let info = update_info("2.0.21", true, true);
        assert_eq!(
            st.self_update.decide_after_check(&info, false),
            UpdateCheckDecision::AutoDisabled
        );
        // A manual check with auto-update off still proceeds to Install.
        assert_eq!(
            st.self_update.decide_after_check(&info, true),
            UpdateCheckDecision::Install { release_hold: false }
        );

        // Turning auto-update off during a *manual* check must not cancel the manual check.
        let mut manual = update_state(true);
        let _ = manual.update(Message::CheckForUpdate);
        assert_eq!(manual.self_update.stage, UpdateStage::Checking);
        assert!(!manual.self_update.check_is_auto);
        let manual_seq = manual.self_update.seq;
        let _ = manual.update(Message::ToggleAutoUpdate(false));
        assert_eq!(manual.self_update.seq, manual_seq);
        assert_eq!(manual.self_update.stage, UpdateStage::Checking);
    }

    #[test]
    fn disk_already_newer_check_transitions_directly_to_ready_without_downloading() {
        let mut st = update_state(true);
        let _ = st.update(Message::UpdateScheduleTick);
        assert_eq!(st.self_update.stage, UpdateStage::Checking);
        assert!(st.self_update.ready_version.is_none());

        let mut info = update_info("2.0.99", false, true);
        info.current = "2.0.99".to_string();
        let task = st.update(Message::UpdateCheckFinished {
            seq: st.self_update.seq,
            manual: false,
            result: Ok(info),
        });
        assert_eq!(task.units(), 0, "disk already holds latest: zero downloads");
        assert!(!st.self_update.is_installing());
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.99".to_string() });
        assert_eq!(st.self_update.ready_version(), Some("2.0.99"));
        assert_eq!(st.self_update.banner_version(), Some("2.0.99"));

        let mut manual = update_state(false);
        let _ = manual.update(Message::CheckForUpdate);
        let mut manual_info = update_info("2.0.99", false, true);
        manual_info.current = "2.0.99".to_string();
        let manual_task = manual.update(Message::UpdateCheckFinished {
            seq: manual.self_update.seq,
            manual: true,
            result: Ok(manual_info),
        });
        assert_eq!(manual_task.units(), 0, "manual check with disk already latest starts zero downloads");
        assert!(!manual.self_update.is_installing());
        assert_eq!(manual.self_update.stage, UpdateStage::Ready { version: "2.0.99".to_string() });
        assert!(manual
            .toast
            .as_ref()
            .is_some_and(|t| !t.is_error && t.message.contains("v2.0.99")));
    }

    #[test]
    fn up_to_date_install_outcome_with_newer_disk_version_transitions_to_ready() {
        let mut st = update_state(true);
        let _ = st.update(Message::UpdateScheduleTick);
        finish_check(&mut st, false, Ok(update_info("2.0.99", true, true)));
        assert!(st.self_update.is_installing());
        assert!(st.self_update.ready_version.is_none());

        finish_install(
            &mut st,
            Ok(SelfUpdateOutcome::UpToDate {
                current: "2.0.99".to_string(),
                latest: "2.0.99".to_string(),
            }),
        );
        assert!(!st.self_update.is_installing());
        assert_eq!(st.self_update.stage, UpdateStage::Ready { version: "2.0.99".to_string() });
        assert_eq!(st.self_update.ready_version(), Some("2.0.99"));
        assert_eq!(st.self_update.banner_version(), Some("2.0.99"));
    }

    #[test]
    fn inline_rename_allows_only_one_card_at_a_time() {
        let mut st = AppState::initial();
        st.apply_snapshot(1, sample_snapshot(PoolKind::Anthropic));

        let _ = st.update(Message::StartRenameAccount {
            account_id: "acc_1".to_string(),
            current_name: "claude-1".to_string(),
        });
        let first = st.rename_edit.as_ref().expect("first rename active");
        assert_eq!(first.account_id, "acc_1");
        assert_eq!(first.draft, "claude-1");

        let _ = st.update(Message::StartRenameAccount {
            account_id: "acc_2".to_string(),
            current_name: "claude-2".to_string(),
        });
        let second = st.rename_edit.as_ref().expect("second rename replaces first");
        assert_eq!(second.account_id, "acc_2");
        assert_eq!(second.original_name, "claude-2");
        assert_eq!(second.draft, "claude-2");
    }

    #[test]
    fn inline_rename_validates_empty_duplicate_length_and_control_chars_without_saving() {
        let mut st = AppState::initial();
        st.apply_snapshot(1, sample_snapshot(PoolKind::Anthropic));
        let _ = st.update(Message::StartRenameAccount {
            account_id: "acc_1".to_string(),
            current_name: "claude-1".to_string(),
        });

        let too_long = "a".repeat(65);
        for invalid in ["", "   ", "claude-2", "  claude-2  ", &too_long, "bad\nname", "bad\tname"] {
            let _ = st.update(Message::RenameAccountDraftChanged(invalid.to_string()));
            assert!(
                st.rename_edit.as_ref().unwrap().error.is_none(),
                "typing clears previous error"
            );
            let _ = st.update(Message::CommitRenameAccount);
            assert!(
                st.rename_edit.as_ref().and_then(|e| e.error.as_ref()).is_some(),
                "expected validation error for {invalid:?}"
            );
            assert!(
                st.busy_action.is_none(),
                "invalid rename {invalid:?} must not trigger save"
            );
        }

        // Unchanged name (even with surrounding spaces) closes editor without saving.
        let _ = st.update(Message::RenameAccountDraftChanged("  claude-1  ".to_string()));
        let _ = st.update(Message::CommitRenameAccount);
        assert!(st.rename_edit.is_none());
        assert!(st.busy_action.is_none());

        // Valid new name starts the save action and closes editor.
        let _ = st.update(Message::StartRenameAccount {
            account_id: "acc_1".to_string(),
            current_name: "claude-1".to_string(),
        });
        let _ = st.update(Message::RenameAccountDraftChanged("lt-1 [cine]".to_string()));
        let _ = st.update(Message::CommitRenameAccount);
        assert!(st.rename_edit.is_none());
        assert!(st.busy_action.is_some());
    }

    #[test]
    fn escape_cancels_inline_rename_after_modals_and_pool_switch_clears_it() {
        let mut st = AppState::initial();
        st.apply_snapshot(1, sample_snapshot(PoolKind::Anthropic));
        let _ = st.update(Message::StartRenameAccount {
            account_id: "acc_1".to_string(),
            current_name: "claude-1".to_string(),
        });
        st.confirm_modal = Some(ConfirmAction::RotateSharedByokKey);

        // Confirm modal closes first while rename stays open.
        let _ = st.update(Message::EscapePressed { captured: false });
        assert!(st.confirm_modal.is_none());
        assert!(st.rename_edit.is_some());

        // Next Esc (even captured by the focused inline rename text_input) cancels inline rename.
        let _ = st.update(Message::EscapePressed { captured: true });
        assert!(st.rename_edit.is_none());

        // Switching pool clears inline rename.
        let _ = st.update(Message::StartRenameAccount {
            account_id: "acc_1".to_string(),
            current_name: "claude-1".to_string(),
        });
        let _ = st.update(Message::SelectPool(PoolKind::Codex));
        assert!(st.rename_edit.is_none());
    }

    #[test]
    fn periodic_snapshot_preserves_active_rename_draft_and_error_until_card_removed() {
        let mut st = AppState::initial();
        st.apply_snapshot(1, sample_snapshot(PoolKind::Anthropic));
        let _ = st.update(Message::StartRenameAccount {
            account_id: "acc_1".to_string(),
            current_name: "claude-1".to_string(),
        });
        let _ = st.update(Message::RenameAccountDraftChanged("claude-2".to_string()));
        let _ = st.update(Message::CommitRenameAccount);
        let expected_err = st.rename_edit.as_ref().unwrap().error.clone();
        assert!(expected_err.is_some());

        // 2-second snapshot refresh arrives while editing: draft and error survive.
        st.apply_snapshot(2, sample_snapshot(PoolKind::Anthropic));
        let kept = st.rename_edit.as_ref().expect("rename_edit must survive snapshot");
        assert_eq!(kept.draft, "claude-2");
        assert_eq!(kept.error, expected_err);

        // Snapshot where the edited account was removed clears rename_edit.
        let mut removed = sample_snapshot(PoolKind::Anthropic);
        removed.detail.accounts.retain(|a| a.id != "acc_1");
        st.apply_snapshot(3, removed);
        assert!(st.rename_edit.is_none());
    }

    #[test]
    fn keyboard_only_tab_and_enter_or_f2_can_rename_account_cards() {
        let mut st = AppState::initial();
        st.apply_snapshot(1, sample_snapshot(PoolKind::Anthropic));
        assert!(st.rename_focus_key.is_none());

        // Enter before focusing a card does nothing, while Tab selects the first card.
        let _ = st.update(Message::ActivateRenameShortcut { require_focus: true });
        assert!(st.rename_edit.is_none());

        let _ = st.update(Message::FocusNextWidget);
        assert_eq!(st.rename_focus_key.as_deref(), Some("acc_1"));
        let _ = st.update(Message::FocusNextWidget);
        assert_eq!(st.rename_focus_key.as_deref(), Some("acc_2"));
        let _ = st.update(Message::FocusPrevWidget);
        assert_eq!(st.rename_focus_key.as_deref(), Some("acc_1"));

        // Enter opens inline rename on the focused card.
        let _ = st.update(Message::ActivateRenameShortcut { require_focus: true });
        let edit = st.rename_edit.as_ref().expect("Enter should open inline rename");
        assert_eq!(edit.account_id, "acc_1");
        assert_eq!(edit.draft, "claude-1");

        // Esc cancels inline rename, second Esc clears keyboard focus, F2 opens active/first card.
        let _ = st.update(Message::EscapePressed { captured: true });
        assert!(st.rename_edit.is_none());
        assert_eq!(st.rename_focus_key.as_deref(), Some("acc_1"));
        let _ = st.update(Message::EscapePressed { captured: false });
        assert!(st.rename_focus_key.is_none());

        let _ = st.update(Message::ActivateRenameShortcut { require_focus: false });
        assert_eq!(st.rename_edit.as_ref().unwrap().account_id, "acc_1");
    }

    // ── Inline rename through the real dashboard row with IME (Hangul) composition ──────────

    // The headless `()` renderer exists only with debug assertions (see `ime_input::headless`).
    #[cfg(debug_assertions)]
    mod ime_rename {
        use super::*;
        use crate::views::ime_input::headless::Ui;
        use iced::advanced::input_method;
        use iced::advanced::widget::operation::{focusable, text_input as ti};
        use iced::widget::{button, row, text};
        use iced::{keyboard, mouse, Element, Event};

        /// The dashboard's rename row (`[input, 저장, 취소]`) beside a pool button, as in the window.
        fn view(st: &AppState) -> Element<'_, Message, iced::Theme, ()> {
            let pool = button(text("Codex"))
                .padding([5, 10])
                .on_press(Message::SelectPool(PoolKind::Codex));
            match st.rename_edit.as_ref() {
                Some(edit) => row![
                    crate::views::dashboard::rename_editor(st.theme_mode, edit, st.busy_action.is_some()),
                    pool
                ]
                .into(),
                None => row![pool].into(),
            }
        }

        /// What the app did, in order; for `CommitRenameAccount` the draft it saved from.
        #[derive(Debug, PartialEq)]
        enum Seen {
            Draft(String),
            Commit { draft: Option<String> },
            SelectPool,
            Other,
        }

        struct Harness {
            st: AppState,
            ui: Ui,
        }

        impl Harness {
            fn open() -> Self {
                let mut st = AppState::initial();
                st.apply_snapshot(1, sample_snapshot(PoolKind::Anthropic));
                let _ = st.update(Message::StartRenameAccount {
                    account_id: "acc_1".to_string(),
                    current_name: "claude-1".to_string(),
                });
                let id = st.rename_edit.as_ref().unwrap().input_id.clone();
                let mut ui = Ui::default();
                // The two operations `StartRenameAccount` returns as its task.
                ui.operate(view(&st), &mut focusable::focus::<()>(id.clone()));
                ui.operate(view(&st), &mut ti::select_all::<()>(id));
                Self { st, ui }
            }

            fn send(&mut self, event: Event, at: Option<iced::Point>) -> Vec<Seen> {
                let messages = self.ui.send(view(&self.st), event, at);
                messages
                    .into_iter()
                    .map(|m| {
                        let seen = match &m {
                            Message::RenameAccountDraftChanged(d) => Seen::Draft(d.clone()),
                            Message::CommitRenameAccount => Seen::Commit {
                                draft: self.st.rename_edit.as_ref().map(|e| e.draft.clone()),
                            },
                            Message::SelectPool(_) => Seen::SelectPool,
                            _ => Seen::Other,
                        };
                        let _ = self.st.update(m);
                        seen
                    })
                    .collect()
            }

            fn type_events(&mut self, events: Vec<Event>) {
                for e in events {
                    self.send(e, None);
                }
            }

            /// One click (press, then release in the next frame) on the widget at `path`.
            fn click(&mut self, path: &[usize]) -> Vec<Seen> {
                let at = self.ui.bounds(view(&self.st), path).center();
                let mut seen = self.send(Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)), Some(at));
                seen.extend(self.send(Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)), Some(at)));
                seen
            }

            fn draft(&self) -> Option<&str> {
                self.st.rename_edit.as_ref().map(|e| e.draft.as_str())
            }
        }

        const SAVE: &[usize] = &[0, 1];
        const POOL: &[usize] = &[1];

        fn preedit(s: &str) -> Event {
            Event::InputMethod(input_method::Event::Preedit(s.to_string(), Some(s.len()..s.len())))
        }

        fn commit(s: &str) -> Event {
            Event::InputMethod(input_method::Event::Commit(s.to_string()))
        }

        fn key(named: keyboard::key::Named, code: keyboard::key::Code) -> Event {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(named),
                modified_key: keyboard::Key::Named(named),
                physical_key: keyboard::key::Physical::Code(code),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            })
        }

        #[test]
        fn save_click_while_the_last_hangul_syllable_is_composing_saves_the_whole_name() {
            let mut h = Harness::open();
            h.type_events(vec![commit("신디홀"), preedit("릭")]);
            assert_eq!(h.draft(), Some("신디홀"), "the composing 릭 is not in the draft yet");

            let seen = h.click(SAVE);
            assert_eq!(
                seen,
                vec![
                    Seen::Draft("신디홀릭".to_string()),
                    Seen::Commit { draft: Some("신디홀릭".to_string()) },
                ]
            );
            assert!(h.st.rename_edit.is_none(), "editor closed");
            assert!(h.st.busy_action.is_some(), "the rename was sent to be saved");

            // The IME's own late commit after the click changes nothing.
            assert!(h.send(preedit(""), None).is_empty());
            assert!(h.send(commit("릭"), None).is_empty());
        }

        #[test]
        fn enter_while_composing_saves_the_whole_name() {
            let mut h = Harness::open();
            h.type_events(vec![commit("신디홀"), preedit("릭")]);
            let seen = h.send(key(keyboard::key::Named::Enter, keyboard::key::Code::Enter), None);
            assert_eq!(
                seen,
                vec![
                    Seen::Draft("신디홀릭".to_string()),
                    Seen::Commit { draft: Some("신디홀릭".to_string()) },
                ]
            );
        }

        #[test]
        fn escape_while_composing_cancels_without_saving() {
            let mut h = Harness::open();
            h.type_events(vec![commit("신디홀"), preedit("릭")]);
            assert!(h.send(key(keyboard::key::Named::Escape, keyboard::key::Code::Escape), None).is_empty());
            // The window-level Escape handler sees the event captured by the input.
            let _ = h.st.update(Message::EscapePressed { captured: true });
            assert!(h.st.rename_edit.is_none());
            assert!(h.send(commit("릭"), None).is_empty());
            assert!(h.st.busy_action.is_none(), "cancel never saves");
        }

        #[test]
        fn switching_pool_while_composing_closes_the_editor_without_saving() {
            let mut h = Harness::open();
            h.type_events(vec![commit("신디홀"), preedit("릭")]);
            let seen = h.click(POOL);
            assert_eq!(seen, vec![Seen::Draft("신디홀릭".to_string()), Seen::SelectPool]);
            assert!(h.st.rename_edit.is_none());
            assert!(h.st.busy_action.is_none(), "a pool switch never saves the rename");
        }
    }

    // ── Google screen "Gemini 웹 MCP" card ───────────────────────────────────

    use teamproxy_core::gemini_mcp::registration::Registration;
    use teamproxy_core::gemini_mcp::{AccountHealth, AccountMode};

    fn sample_relay(agy_available: bool, installed: bool, enabled: bool) -> RelayStatus {
        RelayStatus {
            plugin_name: teamproxy_core::gemini_mcp::relay::PLUGIN_NAME.to_string(),
            agy_available,
            staged: installed,
            installed,
            enabled,
            detail: String::new(),
            model_commands: Vec::new(),
            status_error: None,
        }
    }

    fn sample_gemini_account(
        id: &str,
        name: &str,
        priority: usize,
        enabled: bool,
    ) -> AccountPublicView {
        AccountPublicView {
            n: priority,
            profile_id: id.to_string(),
            profile_name: name.to_string(),
            masked_email: "al…@example.com".to_string(),
            mode: AccountMode::Agent,
            enabled,
            priority,
            status: AccountHealth::Ready,
            status_reason: String::new(),
            model_count: 2,
            models: Vec::new(),
            last_checked_ms: 1_700_000_000_000,
            usage: None,
            auto_select_note: None,
        }
    }

    fn gemini_status(reg: Registration) -> Box<GeminiMcpStatusVm> {
        Box::new(GeminiMcpStatusVm {
            registration: Ok(Some(reg)),
            ego_installed: true,
            accounts: Ok(Vec::new()),
            relay: sample_relay(true, false, false),
            relay_default: RelaySessionState::default(),
        })
    }

    #[test]
    fn selecting_google_only_reads_the_registration_and_never_writes_or_checks() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Codex));
        assert!(!st.gemini_mcp.reading && st.gemini_mcp.seq == 0, "other pools read nothing");

        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        assert!(st.gemini_mcp.reading);
        assert_eq!(st.gemini_mcp.seq, 1);
        assert_eq!(st.gemini_mcp.action, None, "no 등록/해제 without a button");
        assert_eq!(st.gemini_mcp.ego, EgoCheckState::NotChecked, "no EGO check without a button");
        assert_eq!(
            st.gemini_mcp.accounts_scan,
            GeminiAccountsScanState::Idle,
            "no EGO scan without a button"
        );
        assert_eq!(
            st.gemini_mcp.usage_refresh,
            GeminiUsageRefreshState::Idle,
            "no EGO usage refresh without a button"
        );
        assert_eq!(st.gemini_mcp.relay_action, None, "no relay action without a button");
        assert!(!st.gemini_mcp.relay_default_busy, "no relay default write without a button");
        // A second click while the read runs does not stack another read.
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        assert_eq!(st.gemini_mcp.seq, 1);

        let _ = st.update(Message::GeminiMcpStatusLoaded(1, gemini_status(Registration::Missing)));
        assert!(!st.gemini_mcp.reading);
        assert_eq!(st.gemini_mcp.registration, Some(Ok(Some(Registration::Missing))));
        assert_eq!(st.gemini_mcp.ego_installed, Some(true));
        assert_eq!(st.gemini_mcp.ego, EgoCheckState::NotChecked);
        assert_eq!(st.gemini_mcp.accounts_scan, GeminiAccountsScanState::Idle);
        assert_eq!(st.gemini_mcp.accounts, Some(Ok(Vec::new())));
        assert_eq!(st.gemini_mcp.relay, Some(sample_relay(true, false, false)));
        assert_eq!(st.gemini_mcp.relay_default, Some(RelaySessionState::default()));
    }

    #[test]
    fn register_runs_only_from_its_button_and_a_stale_read_never_overwrites_it() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        let read_seq = st.gemini_mcp.seq;

        let _ = st.update(Message::GeminiMcpRegister);
        assert_eq!(st.gemini_mcp.action, Some(GeminiRegAction::Register));
        assert!(!st.gemini_mcp.reading, "the write supersedes the running read");
        let write_seq = st.gemini_mcp.seq;
        // Pressing again while it runs does nothing.
        let _ = st.update(Message::GeminiMcpUnregister);
        assert_eq!((st.gemini_mcp.seq, st.gemini_mcp.action), (write_seq, Some(GeminiRegAction::Register)));

        // The older read lands late: dropped.
        let _ = st.update(Message::GeminiMcpStatusLoaded(read_seq, gemini_status(Registration::Missing)));
        assert_eq!(st.gemini_mcp.registration, None);

        let done = Registration::Registered { current: true, disabled: false };
        let _ = st.update(Message::GeminiMcpActionFinished(write_seq, Ok(Some(done.clone()))));
        assert_eq!(st.gemini_mcp.action, None);
        assert_eq!(st.gemini_mcp.registration, Some(Ok(Some(done))));
        let toast = st.toast.as_ref().unwrap();
        assert!(!toast.is_error && toast.message.contains("등록했습니다"));
    }

    #[test]
    fn a_failed_write_keeps_the_last_state_shows_the_reason_and_rereads() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        let conflict = Registration::Conflict { reason: "다른 항목".to_string() };
        let _ = st.update(Message::GeminiMcpStatusLoaded(1, gemini_status(conflict.clone())));

        let _ = st.update(Message::GeminiMcpUnregister);
        let seq = st.gemini_mcp.seq;
        let _ = st.update(Message::GeminiMcpActionFinished(seq, Err("바꾸거나 지우지 않았습니다".to_string())));
        assert_eq!(st.gemini_mcp.registration, Some(Ok(Some(conflict))));
        let toast = st.toast.as_ref().unwrap();
        assert!(toast.is_error && toast.message.contains("지우지 않았습니다"));
        assert!(st.gemini_mcp.reading && st.gemini_mcp.seq == seq + 1, "read-only refresh after a failure");
    }

    #[test]
    fn ego_check_runs_only_from_its_button_once_at_a_time() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        assert_eq!(st.gemini_mcp.ego, EgoCheckState::NotChecked);
        let _ = st.update(Message::GeminiEgoCheck);
        assert_eq!(st.gemini_mcp.ego, EgoCheckState::Checking);
        assert!(!st.gemini_mcp.begin_check(), "a second press while checking is ignored");

        let _ = st.update(Message::GeminiEgoCheckFinished(EgoCheckOutcome::Unavailable("없음".into())));
        assert_eq!(st.gemini_mcp.ego_installed, Some(false));
        let _ = st.update(Message::GeminiEgoCheck);
        let _ = st.update(Message::GeminiEgoCheckFinished(EgoCheckOutcome::Ready { models: 4 }));
        assert_eq!(st.gemini_mcp.ego, EgoCheckState::Done(EgoCheckOutcome::Ready { models: 4 }));
        assert_eq!(st.gemini_mcp.ego_installed, Some(true));
        // The login result never touches the registration state.
        assert_eq!(st.gemini_mcp.registration, None);
        assert_eq!(st.gemini_mcp.action, None);
    }

    #[test]
    fn returning_to_the_dashboard_on_google_rereads_the_registration_once() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        let _ = st.update(Message::GeminiMcpStatusLoaded(1, gemini_status(Registration::Missing)));

        let _ = st.update(Message::SelectNav(NavTab::Install));
        assert!(!st.gemini_mcp.reading && st.gemini_mcp.seq == 1, "leaving the dashboard reads nothing");
        let _ = st.update(Message::SelectNav(NavTab::Dashboard));
        assert!(st.gemini_mcp.reading && st.gemini_mcp.seq == 2, "back on the dashboard: one read");
        // Clicking the dashboard tab again while already there does not read again.
        let _ = st.update(Message::GeminiMcpStatusLoaded(2, gemini_status(Registration::Missing)));
        let _ = st.update(Message::SelectNav(NavTab::Dashboard));
        assert!(!st.gemini_mcp.reading && st.gemini_mcp.seq == 2);
        // Periodic sync never reads it.
        let _ = st.update(Message::TickRefresh);
        assert_eq!(st.gemini_mcp.seq, 2);

        // Other pools read nothing on the way back.
        let _ = st.update(Message::SelectPool(PoolKind::Codex));
        let _ = st.update(Message::SelectNav(NavTab::Install));
        let _ = st.update(Message::SelectNav(NavTab::Dashboard));
        assert!(!st.gemini_mcp.reading && st.gemini_mcp.seq == 2);
    }

    #[test]
    fn recheck_only_reads_and_recovers_after_a_read_error() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        let failed = Box::new(GeminiMcpStatusVm {
            registration: Err("읽지 못했습니다".into()),
            ego_installed: true,
            accounts: Ok(Vec::new()),
            relay: sample_relay(true, false, false),
            relay_default: RelaySessionState::default(),
        });
        let _ = st.update(Message::GeminiMcpStatusLoaded(1, failed));
        assert_eq!(st.gemini_mcp.registration, Some(Err("읽지 못했습니다".to_string())));

        let _ = st.update(Message::GeminiMcpRecheck);
        assert!(st.gemini_mcp.reading && st.gemini_mcp.seq == 2);
        assert_eq!(st.gemini_mcp.action, None, "re-check never writes");
        assert_eq!(st.gemini_mcp.ego, EgoCheckState::NotChecked, "re-check never starts EGO");
        assert_eq!(
            st.gemini_mcp.accounts_scan,
            GeminiAccountsScanState::Idle,
            "re-check never starts EGO scan"
        );
        assert_eq!(
            st.gemini_mcp.usage_refresh,
            GeminiUsageRefreshState::Idle,
            "re-check never starts EGO usage refresh"
        );
        let _ = st.update(Message::GeminiMcpStatusLoaded(2, gemini_status(Registration::Missing)));
        assert_eq!(st.gemini_mcp.registration, Some(Ok(Some(Registration::Missing))));

        // While a write runs, re-check waits for it.
        let _ = st.update(Message::GeminiMcpRegister);
        let seq = st.gemini_mcp.seq;
        let _ = st.update(Message::GeminiMcpRecheck);
        assert_eq!((st.gemini_mcp.seq, st.gemini_mcp.reading), (seq, false));
    }

    #[test]
    fn accounts_scan_prevents_overlap_and_updates_accounts_and_ego_installed() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        assert_eq!(st.gemini_mcp.accounts_scan, GeminiAccountsScanState::Idle);

        // Starting a scan prevents a second scan, concurrent EGO check, MCP register/unregister,
        // and relay install/uninstall.
        let _ = st.update(Message::GeminiAccountsScan);
        assert_eq!(st.gemini_mcp.accounts_scan, GeminiAccountsScanState::Scanning);
        assert!(!st.gemini_mcp.begin_scan(), "second scan while running is ignored");
        assert!(!st.gemini_mcp.begin_check(), "EGO check while scanning is ignored");
        assert!(
            !st.gemini_mcp.begin_usage_refresh(),
            "usage refresh while scanning is ignored"
        );
        assert!(
            st.gemini_mcp.begin_action(GeminiRegAction::Register).is_none(),
            "MCP register while scanning is ignored"
        );
        assert!(
            st.gemini_mcp.begin_action(GeminiRegAction::Unregister).is_none(),
            "MCP unregister while scanning is ignored"
        );
        assert!(
            !st.gemini_mcp.begin_relay_action(GeminiRelayAction::Install),
            "relay install while scanning is ignored"
        );
        assert!(
            !st.gemini_mcp.begin_relay_action(GeminiRelayAction::Uninstall),
            "relay uninstall while scanning is ignored"
        );
        let _ = st.update(Message::GeminiMcpRegister);
        let _ = st.update(Message::GeminiMcpUnregister);
        let _ = st.update(Message::GeminiRelayInstall);
        let _ = st.update(Message::GeminiRelayUninstall);
        assert_eq!(st.gemini_mcp.action, None);
        assert_eq!(st.gemini_mcp.relay_action, None);

        let _ = st.update(Message::GeminiAccountsScanFinished(
            GeminiAccountsScanOutcome::Unavailable("EGO 없음".into()),
        ));
        assert_eq!(st.gemini_mcp.ego_installed, Some(false));
        assert_eq!(
            st.gemini_mcp.accounts_scan,
            GeminiAccountsScanState::Unavailable("EGO 없음".into())
        );
        assert!(st.toast.as_ref().unwrap().is_error);

        // An EGO check or MCP register/unregister running blocks a scan too.
        let _ = st.update(Message::GeminiEgoCheck);
        assert!(!st.gemini_mcp.begin_scan(), "scan while checking EGO is ignored");
        let _ = st.update(Message::GeminiEgoCheckFinished(EgoCheckOutcome::Ready { models: 2 }));
        assert_eq!(
            st.gemini_mcp.accounts_scan,
            GeminiAccountsScanState::Idle,
            "confirming EGO clears stale scan Unavailable state"
        );

        let _ = st.update(Message::GeminiMcpRegister);
        let reg_seq = st.gemini_mcp.seq;
        assert!(!st.gemini_mcp.begin_scan(), "scan while registering MCP is ignored");
        let _ = st.update(Message::GeminiAccountsScan);
        assert_eq!(st.gemini_mcp.accounts_scan, GeminiAccountsScanState::Idle);
        let _ = st.update(Message::GeminiMcpActionFinished(
            reg_seq,
            Ok(Some(Registration::Registered {
                current: true,
                disabled: false,
            })),
        ));

        // Completed scan sets ego_installed = true and updates accounts list.
        let acc = sample_gemini_account("Profile A", "알파", 1, true);
        let _ = st.update(Message::GeminiAccountsScan);
        let _ = st.update(Message::GeminiAccountsScanFinished(
            GeminiAccountsScanOutcome::Done {
                accounts: vec![acc.clone()],
                ready: 1,
                needs_login: 0,
                failed: 0,
                registration: None,
                relay: None,
                setup: None,
            },
        ));
        assert_eq!(st.gemini_mcp.ego_installed, Some(true));
        assert_eq!(st.gemini_mcp.accounts, Some(Ok(vec![acc])));
        assert_eq!(
            st.gemini_mcp.accounts_scan,
            GeminiAccountsScanState::Done {
                ready: 1,
                needs_login: 0,
                failed: 0,
                setup: None,
            }
        );
        let toast = st.toast.as_ref().unwrap();
        assert!(!toast.is_error && toast.message.contains("1개"));
    }

    #[test]
    fn accounts_scan_updates_registration_relay_and_single_line_toast() {
        use crate::backend::{ScanMcpSetup, ScanRelaySetup};

        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        let initial_relay = sample_relay(true, false, false);
        let _ = st.update(Message::GeminiMcpStatusLoaded(
            1,
            Box::new(GeminiMcpStatusVm {
                registration: Ok(Some(Registration::Missing)),
                ego_installed: true,
                accounts: Ok(Vec::new()),
                relay: initial_relay.clone(),
                relay_default: RelaySessionState::default(),
            }),
        ));
        assert_eq!(st.gemini_mcp.relay, Some(initial_relay));
        assert_eq!(st.gemini_mcp.relay_default, Some(RelaySessionState::default()));

        let acc = sample_gemini_account("Profile A", "알파", 1, true);
        let active_reg = Registration::Registered {
            current: true,
            disabled: false,
        };
        let mut installed_relay = sample_relay(true, true, true);
        installed_relay.model_commands = vec![
            "/gemini-web-auto".to_string(),
            "/gemini-web-carbon".to_string(),
            "/gemini-web-neon".to_string(),
        ];

        // 1) First scan: registers MCP + installs relay in one pass and updates both card fields.
        let _ = st.update(Message::GeminiAccountsScan);
        // Scanning must reject concurrent MCP register/unregister and relay install/uninstall.
        assert!(st.gemini_mcp.begin_action(GeminiRegAction::Register).is_none());
        assert!(st.gemini_mcp.begin_action(GeminiRegAction::Unregister).is_none());
        assert!(!st.gemini_mcp.begin_relay_action(GeminiRelayAction::Uninstall));
        assert!(!st.gemini_mcp.begin_relay_action(GeminiRelayAction::Install));
        let setup_fresh = GeminiScanSetupOutcome {
            mcp: ScanMcpSetup::Registered,
            relay: Some(ScanRelaySetup::Installed { model_commands: 3 }),
        };
        let _ = st.update(Message::GeminiAccountsScanFinished(
            GeminiAccountsScanOutcome::Done {
                accounts: vec![acc.clone()],
                ready: 1,
                needs_login: 0,
                failed: 0,
                registration: Some(Ok(Some(active_reg.clone()))),
                relay: Some(Box::new(installed_relay.clone())),
                setup: Some(setup_fresh),
            },
        ));
        assert_eq!(st.gemini_mcp.accounts, Some(Ok(vec![acc.clone()])));
        assert_eq!(st.gemini_mcp.registration, Some(Ok(Some(active_reg.clone()))));
        assert_eq!(st.gemini_mcp.relay, Some(installed_relay.clone()));
        assert_eq!(
            st.gemini_mcp.relay_default,
            Some(RelaySessionState::default()),
            "scan must never touch always-relay default"
        );
        let toast = st.toast.as_ref().unwrap();
        assert!(!toast.is_error);
        assert_eq!(toast.message, "계정 1개 · MCP 등록함 · 중계 설치함(명령 3개)");

        // 2) Already configured scan: reports "이미 설정됨 · 명령 갱신".
        let _ = st.update(Message::GeminiAccountsScan);
        let _ = st.update(Message::GeminiAccountsScanFinished(
            GeminiAccountsScanOutcome::Done {
                accounts: vec![acc.clone()],
                ready: 1,
                needs_login: 0,
                failed: 0,
                registration: Some(Ok(Some(active_reg.clone()))),
                relay: Some(Box::new(installed_relay.clone())),
                setup: Some(GeminiScanSetupOutcome {
                    mcp: ScanMcpSetup::AlreadyConfigured,
                    relay: Some(ScanRelaySetup::Refreshed { model_commands: 3 }),
                }),
            },
        ));
        let toast = st.toast.as_ref().unwrap();
        assert!(!toast.is_error);
        assert_eq!(toast.message, "계정 1개 · 이미 설정됨 · 명령 갱신(3개)");

        // 3) MCP failure stops before relay and shows error toast + conflict registration.
        let conflict = Registration::Conflict {
            reason: "다른 항목".to_string(),
        };
        let _ = st.update(Message::GeminiAccountsScan);
        let _ = st.update(Message::GeminiAccountsScanFinished(
            GeminiAccountsScanOutcome::Done {
                accounts: vec![acc.clone()],
                ready: 1,
                needs_login: 0,
                failed: 0,
                registration: Some(Ok(Some(conflict.clone()))),
                relay: None,
                setup: Some(GeminiScanSetupOutcome {
                    mcp: ScanMcpSetup::Failed("다른 항목".to_string()),
                    relay: None,
                }),
            },
        ));
        assert_eq!(st.gemini_mcp.registration, Some(Ok(Some(conflict))));
        assert_eq!(st.gemini_mcp.relay, Some(installed_relay.clone()));
        let toast = st.toast.as_ref().unwrap();
        assert!(toast.is_error);
        assert_eq!(toast.message, "계정 1개 · MCP 등록 실패: 다른 항목");

        // 4) Relay refresh failure shows error toast while keeping accounts.
        let _ = st.update(Message::GeminiAccountsScan);
        let _ = st.update(Message::GeminiAccountsScanFinished(
            GeminiAccountsScanOutcome::Done {
                accounts: vec![acc.clone()],
                ready: 1,
                needs_login: 0,
                failed: 0,
                registration: Some(Ok(Some(active_reg.clone()))),
                relay: None,
                setup: Some(GeminiScanSetupOutcome {
                    mcp: ScanMcpSetup::AlreadyConfigured,
                    relay: Some(ScanRelaySetup::RefreshFailed("agy 검증 실패".to_string())),
                }),
            },
        ));
        let toast = st.toast.as_ref().unwrap();
        assert!(toast.is_error);
        assert_eq!(
            toast.message,
            "계정 1개 · 이미 설정됨 · 중계 명령 갱신 실패: agy 검증 실패"
        );

        // 5) Missing agy skips relay with non-error notice toast.
        let _ = st.update(Message::GeminiAccountsScan);
        let _ = st.update(Message::GeminiAccountsScanFinished(
            GeminiAccountsScanOutcome::Done {
                accounts: vec![acc.clone()],
                ready: 1,
                needs_login: 0,
                failed: 0,
                registration: Some(Ok(Some(active_reg))),
                relay: Some(Box::new(sample_relay(false, false, false))),
                setup: Some(GeminiScanSetupOutcome {
                    mcp: ScanMcpSetup::Registered,
                    relay: Some(ScanRelaySetup::SkippedNoAgy),
                }),
            },
        ));
        let toast = st.toast.as_ref().unwrap();
        assert!(!toast.is_error);
        assert_eq!(
            toast.message,
            "계정 1개 · MCP 등록함 · Antigravity가 없어 중계 설치를 건너뜀"
        );

        // 6) Running a relay action blocks concurrent scans, and any late scan result must not
        //    overwrite `self.relay` while a relay action is still in flight.
        let _ = st.update(Message::GeminiRelayInstall);
        assert!(!st.gemini_mcp.begin_scan());
        let stale_relay = sample_relay(true, false, false);
        st.gemini_mcp.apply_scan(GeminiAccountsScanOutcome::Done {
            accounts: vec![acc],
            ready: 1,
            needs_login: 0,
            failed: 0,
            registration: None,
            relay: Some(Box::new(stale_relay)),
            setup: None,
        });
        assert_eq!(
            st.gemini_mcp.relay,
            Some(sample_relay(false, false, false)),
            "scan result must not overwrite relay while relay_action is active"
        );
        let _ = st.update(Message::GeminiRelayActionFinished(Ok(installed_relay)));
        let toast = st.toast.as_ref().unwrap();
        assert!(!toast.is_error);
        assert!(toast.message.contains("/gemini-web-effort"), "{}", toast.message);
        assert!(toast.message.contains("모델 바로가기 3개"), "{}", toast.message);
    }

    #[test]
    fn gemini_accounts_scan_disabled_in_antigravity_shows_non_error_notice_toast() {
        use crate::backend::{ScanMcpSetup, ScanRelaySetup};

        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        let disabled_reg = Registration::Registered {
            current: true,
            disabled: true,
        };
        let initial_relay = sample_relay(true, true, true);
        let _ = st.update(Message::GeminiMcpStatusLoaded(
            1,
            Box::new(GeminiMcpStatusVm {
                registration: Ok(Some(disabled_reg.clone())),
                ego_installed: true,
                accounts: Ok(Vec::new()),
                relay: initial_relay,
                relay_default: RelaySessionState::default(),
            }),
        ));

        let acc = sample_gemini_account("Profile A", "알파", 1, true);
        let mut refreshed_relay = sample_relay(true, true, true);
        refreshed_relay.model_commands = vec![
            "/gemini-web-auto".to_string(),
            "/gemini-web-carbon".to_string(),
            "/gemini-web-neon".to_string(),
        ];

        let _ = st.update(Message::GeminiAccountsScan);
        let _ = st.update(Message::GeminiAccountsScanFinished(
            GeminiAccountsScanOutcome::Done {
                accounts: vec![acc.clone()],
                ready: 1,
                needs_login: 0,
                failed: 0,
                registration: Some(Ok(Some(disabled_reg.clone()))),
                relay: Some(Box::new(refreshed_relay.clone())),
                setup: Some(GeminiScanSetupOutcome {
                    mcp: ScanMcpSetup::DisabledInAntigravity,
                    relay: Some(ScanRelaySetup::Refreshed { model_commands: 3 }),
                }),
            },
        ));

        assert_eq!(st.gemini_mcp.accounts, Some(Ok(vec![acc])));
        assert_eq!(st.gemini_mcp.registration, Some(Ok(Some(disabled_reg))));
        assert_eq!(st.gemini_mcp.relay, Some(refreshed_relay));
        assert_eq!(
            st.gemini_mcp.relay_default,
            Some(RelaySessionState::default()),
            "scan must never touch always-relay default"
        );
        let toast = st.toast.as_ref().unwrap();
        assert!(!toast.is_error, "disabled MCP toast must not be an error: {}", toast.message);
        assert!(
            !toast.message.contains("실패"),
            "disabled MCP toast must not report failure: {}",
            toast.message
        );
        assert_eq!(
            toast.message,
            "계정 1개 · MCP는 Antigravity에서 꺼 둠(직접 켜기 필요) · 명령 갱신(3개)"
        );
    }

    #[test]
    fn account_toggle_and_priority_move_guard_against_double_click() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        let a = sample_gemini_account("Profile A", "알파", 1, true);
        let b = sample_gemini_account("Profile B", "베타", 2, true);
        let _ = st.update(Message::GeminiMcpStatusLoaded(
            1,
            Box::new(GeminiMcpStatusVm {
                registration: Ok(Some(Registration::Missing)),
                ego_installed: true,
                accounts: Ok(vec![a.clone(), b.clone()]),
                relay: sample_relay(true, false, false),
                relay_default: RelaySessionState::default(),
            }),
        ));

        let _ = st.update(Message::GeminiAccountToggle("Profile A".into(), false));
        assert!(st.gemini_mcp.account_busy);
        assert!(!st.gemini_mcp.begin_account_edit(), "duplicate click ignored while busy");

        let mut a_off = a.clone();
        a_off.enabled = false;
        let _ = st.update(Message::GeminiAccountEditFinished(Ok(vec![
            a_off.clone(),
            b.clone(),
        ])));
        assert!(!st.gemini_mcp.account_busy);
        assert_eq!(st.gemini_mcp.accounts, Some(Ok(vec![a_off.clone(), b.clone()])));
        assert!(!st.toast.as_ref().unwrap().is_error);

        // Priority move error keeps last list and shows error toast.
        let _ = st.update(Message::GeminiAccountMove("Profile B".into(), 1));
        assert!(st.gemini_mcp.account_busy);
        let _ = st.update(Message::GeminiAccountEditFinished(Err("저장 실패".into())));
        assert!(!st.gemini_mcp.account_busy);
        assert_eq!(st.gemini_mcp.accounts, Some(Ok(vec![a_off, b])));
        let toast = st.toast.as_ref().unwrap();
        assert!(toast.is_error && toast.message.contains("저장 실패"));
    }

    #[test]
    fn relay_install_and_uninstall_transitions_and_error_recovery() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        let _ = st.update(Message::GeminiMcpStatusLoaded(1, gemini_status(Registration::Missing)));

        let _ = st.update(Message::GeminiRelayInstall);
        assert_eq!(st.gemini_mcp.relay_action, Some(GeminiRelayAction::Install));
        // Duplicate click while running is ignored.
        let _ = st.update(Message::GeminiRelayUninstall);
        assert_eq!(st.gemini_mcp.relay_action, Some(GeminiRelayAction::Install));

        let installed = sample_relay(true, true, true);
        let _ = st.update(Message::GeminiRelayActionFinished(Ok(installed.clone())));
        assert_eq!(st.gemini_mcp.relay_action, None);
        assert_eq!(st.gemini_mcp.relay, Some(installed.clone()));
        let toast = st.toast.as_ref().unwrap();
        assert!(!toast.is_error && toast.message.contains("/gemini-web"));
        assert!(toast.message.contains("/gemini-web-effort"));
        assert!(!toast.message.contains("모델 바로가기"));

        // Failed uninstall keeps previous relay state, shows error toast, and triggers read-only refresh.
        let seq_before = st.gemini_mcp.seq;
        let _ = st.update(Message::GeminiRelayUninstall);
        assert_eq!(st.gemini_mcp.relay_action, Some(GeminiRelayAction::Uninstall));
        let _ = st.update(Message::GeminiRelayActionFinished(Err("제거 실패".into())));
        assert_eq!(st.gemini_mcp.relay_action, None);
        assert_eq!(st.gemini_mcp.relay, Some(installed));
        let toast = st.toast.as_ref().unwrap();
        assert!(toast.is_error && toast.message.contains("제거 실패"));
        assert!(st.gemini_mcp.reading && st.gemini_mcp.seq == seq_before + 1);
    }

    #[test]
    fn account_edit_in_flight_blocks_scan_start() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        let a = sample_gemini_account("Profile A", "알파", 1, true);
        let _ = st.update(Message::GeminiMcpStatusLoaded(
            1,
            Box::new(GeminiMcpStatusVm {
                registration: Ok(Some(Registration::Missing)),
                ego_installed: true,
                accounts: Ok(vec![a.clone()]),
                relay: sample_relay(true, false, false),
                relay_default: RelaySessionState::default(),
            }),
        ));

        let _ = st.update(Message::GeminiAccountToggle("Profile A".into(), false));
        assert!(st.gemini_mcp.account_busy);
        // Starting an EGO scan while an account edit is in flight is ignored.
        let _ = st.update(Message::GeminiAccountsScan);
        assert_eq!(st.gemini_mcp.accounts_scan, GeminiAccountsScanState::Idle);
        assert!(!st.gemini_mcp.begin_scan(), "scan while editing account is ignored");

        let mut a_off = a;
        a_off.enabled = false;
        let _ = st.update(Message::GeminiAccountEditFinished(Ok(vec![a_off])));
        assert!(!st.gemini_mcp.account_busy);

        // Once the edit finishes, scanning is allowed again.
        let _ = st.update(Message::GeminiAccountsScan);
        assert_eq!(st.gemini_mcp.accounts_scan, GeminiAccountsScanState::Scanning);
    }

    #[test]
    fn relay_default_toggle_transitions_toasts_and_error_handling() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        assert_eq!(st.gemini_mcp.relay_default, None);
        assert!(!st.gemini_mcp.relay_default_busy);

        // Initial read loads relay_default = OFF and relay = not installed.
        let _ = st.update(Message::GeminiMcpStatusLoaded(
            1,
            gemini_status(Registration::Missing),
        ));
        assert_eq!(st.gemini_mcp.relay_default, Some(RelaySessionState::default()));

        // Toggle ON while plugin is not installed: busy guards against duplicate clicks.
        let _ = st.update(Message::GeminiRelayDefaultToggle(true));
        assert!(st.gemini_mcp.relay_default_busy);
        assert!(
            !st.gemini_mcp.begin_relay_default_edit(),
            "duplicate click ignored while busy"
        );
        let _ = st.update(Message::GeminiRelayDefaultToggle(false));
        assert!(st.gemini_mcp.relay_default_busy);

        let on_state = RelaySessionState {
            enabled: true,
            account: Some("Profile A".to_string()),
            model: Some("gemini-3-pro".to_string()),
            effort: None,
            thread: None,
            updated_at_ms: 1_700_000_000_100,
        };
        let _ = st.update(Message::GeminiRelayDefaultFinished(Ok(on_state.clone())));
        assert!(!st.gemini_mcp.relay_default_busy);
        assert_eq!(st.gemini_mcp.relay_default, Some(on_state.clone()));
        let toast = st.toast.as_ref().unwrap();
        assert!(!toast.is_error);
        assert!(toast.message.contains("중계 설치"), "{}", toast.message);

        // Install and enable the relay plugin, then turn always-relay ON again -> active toast.
        let _ = st.update(Message::GeminiRelayInstall);
        let _ = st.update(Message::GeminiRelayActionFinished(Ok(sample_relay(
            true, true, true,
        ))));
        let _ = st.update(Message::GeminiRelayDefaultToggle(true));
        let _ = st.update(Message::GeminiRelayDefaultFinished(Ok(on_state)));
        let toast = st.toast.as_ref().unwrap();
        assert!(!toast.is_error);
        assert!(toast.message.contains("/gemini-web-off"), "{}", toast.message);

        // Turn always-relay OFF -> off toast.
        let off_state = RelaySessionState {
            enabled: false,
            account: Some("Profile A".to_string()),
            model: Some("gemini-3-pro".to_string()),
            effort: None,
            thread: None,
            updated_at_ms: 1_700_000_000_200,
        };
        let _ = st.update(Message::GeminiRelayDefaultToggle(false));
        assert!(st.gemini_mcp.relay_default_busy);
        let _ = st.update(Message::GeminiRelayDefaultFinished(Ok(off_state.clone())));
        assert!(!st.gemini_mcp.relay_default_busy);
        assert_eq!(st.gemini_mcp.relay_default, Some(off_state.clone()));
        let toast = st.toast.as_ref().unwrap();
        assert!(!toast.is_error);
        assert!(toast.message.contains("/gemini-web으로 켠 대화만"), "{}", toast.message);

        // Error preserves previous relay_default state and shows error toast.
        let _ = st.update(Message::GeminiRelayDefaultToggle(true));
        assert!(st.gemini_mcp.relay_default_busy);
        let _ = st.update(Message::GeminiRelayDefaultFinished(Err("저장 오류".into())));
        assert!(!st.gemini_mcp.relay_default_busy);
        assert_eq!(st.gemini_mcp.relay_default, Some(off_state));
        let toast = st.toast.as_ref().unwrap();
        assert!(toast.is_error && toast.message.contains("저장 오류"));
    }

    #[test]
    fn stale_status_read_never_overwrites_newer_scan_edit_or_relay_result() {
        let mut st = AppState::initial();
        let a_on = sample_gemini_account("Profile A", "알파", 1, true);
        let mut a_off = a_on.clone();
        a_off.enabled = false;
        let b = sample_gemini_account("Profile B", "베타", 2, true);
        let relay_off = sample_relay(true, false, false);
        let relay_on = sample_relay(true, true, true);
        let default_off = RelaySessionState::default();
        let default_on = RelaySessionState {
            enabled: true,
            account: Some("Profile A".to_string()),
            model: None,
            effort: None,
            thread: None,
            updated_at_ms: 1_700_000_000_999,
        };
        let status_with = |accounts: Vec<AccountPublicView>,
                           relay: RelayStatus,
                           relay_default: RelaySessionState| {
            Box::new(GeminiMcpStatusVm {
                registration: Ok(Some(Registration::Missing)),
                ego_installed: true,
                accounts: Ok(accounts),
                relay,
                relay_default,
            })
        };

        // 1) Reads started before or during a scan never overwrite the completed scan result.
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        let pre_scan_seq = st.gemini_mcp.seq;
        assert!(st.gemini_mcp.reading);

        let _ = st.update(Message::GeminiAccountsScan);
        assert!(!st.gemini_mcp.reading);
        let _ = st.update(Message::GeminiMcpRecheck);
        let mid_scan_seq = st.gemini_mcp.seq;
        assert!(st.gemini_mcp.reading);

        let _ = st.update(Message::GeminiAccountsScanFinished(
            GeminiAccountsScanOutcome::Done {
                accounts: vec![a_on.clone(), b.clone()],
                ready: 2,
                needs_login: 0,
                failed: 0,
                registration: None,
                relay: None,
                setup: None,
            },
        ));
        // `registration`/`relay` are still unloaded, so completion starts a fresh read
        // (`seq > mid_scan_seq`) while older pre/mid-scan reads stay ignored.
        assert!(st.gemini_mcp.reading);
        assert!(st.gemini_mcp.seq > mid_scan_seq);
        let _ = st.update(Message::GeminiMcpStatusLoaded(
            pre_scan_seq,
            status_with(Vec::new(), relay_off.clone(), default_off.clone()),
        ));
        let _ = st.update(Message::GeminiMcpStatusLoaded(
            mid_scan_seq,
            status_with(Vec::new(), relay_off.clone(), default_off.clone()),
        ));
        assert_eq!(st.gemini_mcp.accounts, Some(Ok(vec![a_on.clone(), b.clone()])));

        // 2) Reads started before or during an account edit never overwrite the edit result.
        let _ = st.update(Message::GeminiMcpRecheck);
        let pre_edit_seq = st.gemini_mcp.seq;
        let _ = st.update(Message::GeminiAccountToggle("Profile A".into(), false));
        assert!(!st.gemini_mcp.reading);
        let _ = st.update(Message::GeminiMcpRecheck);
        let mid_edit_seq = st.gemini_mcp.seq;
        assert!(st.gemini_mcp.reading);

        let _ = st.update(Message::GeminiAccountEditFinished(Ok(vec![
            a_off.clone(),
            b.clone(),
        ])));
        assert!(st.gemini_mcp.reading);
        assert!(st.gemini_mcp.seq > mid_edit_seq);
        let _ = st.update(Message::GeminiMcpStatusLoaded(
            pre_edit_seq,
            status_with(vec![a_on.clone(), b.clone()], relay_off.clone(), default_off.clone()),
        ));
        let _ = st.update(Message::GeminiMcpStatusLoaded(
            mid_edit_seq,
            status_with(vec![a_on.clone(), b.clone()], relay_off.clone(), default_off.clone()),
        ));
        assert_eq!(st.gemini_mcp.accounts, Some(Ok(vec![a_off.clone(), b.clone()])));

        // 3) Reads started before or during a relay action never overwrite the relay result.
        let _ = st.update(Message::GeminiMcpRecheck);
        let pre_relay_seq = st.gemini_mcp.seq;
        let _ = st.update(Message::GeminiRelayInstall);
        assert!(!st.gemini_mcp.reading);
        let _ = st.update(Message::GeminiMcpRecheck);
        let mid_relay_seq = st.gemini_mcp.seq;
        assert!(st.gemini_mcp.reading);

        let _ = st.update(Message::GeminiRelayActionFinished(Ok(relay_on.clone())));
        assert!(st.gemini_mcp.reading);
        assert!(st.gemini_mcp.seq > mid_relay_seq);
        let _ = st.update(Message::GeminiMcpStatusLoaded(
            pre_relay_seq,
            status_with(vec![a_on.clone(), b.clone()], relay_off.clone(), default_off.clone()),
        ));
        let _ = st.update(Message::GeminiMcpStatusLoaded(
            mid_relay_seq,
            status_with(vec![a_on.clone(), b.clone()], relay_off.clone(), default_off.clone()),
        ));
        assert_eq!(st.gemini_mcp.relay, Some(relay_on.clone()));
        assert_eq!(st.gemini_mcp.accounts, Some(Ok(vec![a_off.clone(), b.clone()])));

        // 4) Reads started before or during an always-relay default toggle never overwrite it.
        let _ = st.update(Message::GeminiMcpRecheck);
        let pre_default_seq = st.gemini_mcp.seq;
        let _ = st.update(Message::GeminiRelayDefaultToggle(true));
        assert!(!st.gemini_mcp.reading);
        assert!(st.gemini_mcp.relay_default_busy);
        let _ = st.update(Message::GeminiMcpRecheck);
        let mid_default_seq = st.gemini_mcp.seq;
        assert!(st.gemini_mcp.reading);

        let _ = st.update(Message::GeminiRelayDefaultFinished(Ok(default_on.clone())));
        assert!(!st.gemini_mcp.reading);
        assert!(!st.gemini_mcp.relay_default_busy);
        let _ = st.update(Message::GeminiMcpStatusLoaded(
            pre_default_seq,
            status_with(vec![a_on.clone(), b.clone()], relay_off.clone(), default_off.clone()),
        ));
        let _ = st.update(Message::GeminiMcpStatusLoaded(
            mid_default_seq,
            status_with(vec![a_on, b.clone()], relay_off, default_off.clone()),
        ));
        assert_eq!(st.gemini_mcp.relay_default, Some(default_on));
        assert_eq!(st.gemini_mcp.relay, Some(relay_on));
        assert_eq!(st.gemini_mcp.accounts, Some(Ok(vec![a_off, b])));

        // 5) Running a relay action or always-relay toggle while a registration write is in
        //    flight keeps the write's `seq`.
        let _ = st.update(Message::GeminiMcpRegister);
        let reg_seq = st.gemini_mcp.seq;
        let _ = st.update(Message::GeminiRelayUninstall);
        let _ = st.update(Message::GeminiRelayActionFinished(Ok(sample_relay(true, false, false))));
        let _ = st.update(Message::GeminiRelayDefaultToggle(false));
        let _ = st.update(Message::GeminiRelayDefaultFinished(Ok(default_off.clone())));
        assert_eq!(st.gemini_mcp.seq, reg_seq);
        let done = Registration::Registered { current: true, disabled: false };
        let _ = st.update(Message::GeminiMcpActionFinished(reg_seq, Ok(Some(done.clone()))));
        assert_eq!(st.gemini_mcp.action, None);
        assert_eq!(st.gemini_mcp.registration, Some(Ok(Some(done))));
        assert_eq!(st.gemini_mcp.relay_default, Some(default_off));
    }

    #[test]
    fn tray_gemini_relay_toggle_syncs_card_external_updates_and_shows_missing_plugin_notice() {
        let mut st = AppState::initial();
        assert!(!st.gemini_relay_default_on());

        // 1) Tray click toggles ON when plugin is installed & enabled -> card state synced + ON toast.
        let _ = st.update(Message::TrayEvent(TrayCommand::ToggleGeminiRelay));
        assert!(st.gemini_mcp.relay_default_busy);
        // Duplicate click while in flight is ignored.
        let _ = st.update(Message::TrayEvent(TrayCommand::ToggleGeminiRelay));
        assert!(st.gemini_mcp.relay_default_busy);

        let on_state = RelaySessionState {
            enabled: true,
            account: Some("Profile A".to_string()),
            model: Some("id-carbon".to_string()),
            effort: Some("deep".to_string()),
            thread: None,
            updated_at_ms: 1_700_000_000_100,
        };
        let active_relay = sample_relay(true, true, true);
        let _ = st.update(Message::TrayGeminiRelayToggleFinished(
            Ok(on_state.clone()),
            active_relay.clone(),
        ));
        assert!(!st.gemini_mcp.relay_default_busy);
        assert!(st.gemini_relay_default_on());
        assert_eq!(st.gemini_mcp.relay_default, Some(on_state.clone()));
        assert_eq!(st.gemini_mcp.relay, Some(active_relay.clone()));
        let toast = st.toast.as_ref().unwrap();
        assert!(!toast.is_error && toast.message.contains("항상 중계를 켰습니다"), "{}", toast.message);

        // 2) Tray click toggles OFF -> card state synced + OFF toast.
        let off_state = RelaySessionState {
            enabled: false,
            ..on_state.clone()
        };
        let _ = st.update(Message::TrayEvent(TrayCommand::ToggleGeminiRelay));
        assert!(st.gemini_mcp.relay_default_busy);
        let _ = st.update(Message::TrayGeminiRelayToggleFinished(
            Ok(off_state.clone()),
            active_relay,
        ));
        assert!(!st.gemini_mcp.relay_default_busy);
        assert!(!st.gemini_relay_default_on());
        assert_eq!(st.gemini_mcp.relay_default, Some(off_state.clone()));
        let toast = st.toast.as_ref().unwrap();
        assert!(!toast.is_error && toast.message.contains("항상 중계를 껐습니다"), "{}", toast.message);

        // 3) External CLI change synced on 2-second TickRefresh even when window is hidden,
        //    actually scheduling a relay_default sync (detectable via relay_default_sync_in_flight)
        //    without bumping gemini_mcp.seq or setting refresh_in_flight.
        st.window_hidden = true;
        let seq_before = st.gemini_mcp.seq;
        assert!(!st.gemini_mcp.relay_default_sync_in_flight);
        let _ = st.update(Message::TickRefresh);
        assert!(
            st.gemini_mcp.relay_default_sync_in_flight,
            "TickRefresh must schedule gemini_relay_read_default even when window is hidden"
        );
        assert!(!st.refresh_in_flight, "hidden window still skips full pool snapshot tick");
        assert_eq!(st.gemini_mcp.seq, seq_before);
        let sync_gen = st.gemini_mcp.relay_default_gen;
        let _ = st.update(Message::GeminiRelayDefaultSynced(sync_gen, on_state.clone()));
        assert!(!st.gemini_mcp.relay_default_sync_in_flight);
        assert!(st.gemini_relay_default_on());
        assert_eq!(st.gemini_mcp.relay_default, Some(on_state.clone()));

        // A read that started before a local write (older generation) must be dropped both while
        // the write is in flight AND if it arrives late after the write has finished.
        let _ = st.update(Message::TickRefresh);
        assert!(st.gemini_mcp.relay_default_sync_in_flight);
        let stale_gen = st.gemini_mcp.relay_default_gen;

        let _ = st.update(Message::TrayEvent(TrayCommand::ToggleGeminiRelay));
        assert!(st.gemini_mcp.relay_default_busy);
        // TickRefresh while a write is busy must not start a new sync.
        st.gemini_mcp.relay_default_sync_in_flight = false;
        let _ = st.update(Message::TickRefresh);
        assert!(
            !st.gemini_mcp.relay_default_sync_in_flight,
            "TickRefresh skips default sync while a local write is busy"
        );
        let _ = st.update(Message::GeminiRelayDefaultSynced(stale_gen, off_state.clone()));
        assert_eq!(st.gemini_mcp.relay_default, Some(on_state.clone()));
        let _ = st.update(Message::TrayGeminiRelayToggleFinished(
            Ok(off_state.clone()),
            sample_relay(true, false, false),
        ));
        assert!(!st.gemini_relay_default_on());
        // Late response carrying pre-write `stale_gen` arrives after write finished -> dropped!
        let _ = st.update(Message::GeminiRelayDefaultSynced(stale_gen, on_state.clone()));
        assert!(
            !st.gemini_relay_default_on(),
            "stale pre-write periodic sync must not revert checkmark after write completes"
        );
        assert_eq!(st.gemini_mcp.relay_default, Some(off_state.clone()));

        // 4) Plugin not installed or agy missing -> same guidance as card ("중계 플러그인이 설치되지 않아 …"),
        //    and when hidden, reveals the Antigravity dashboard via SelectPool cleanup (clearing
        //    previous pool's BYOK visibility, remote inputs, detail, and starting gemini_mcp read).
        for missing_relay in [
            sample_relay(true, false, false),
            sample_relay(false, false, false),
        ] {
            st.window_hidden = true;
            st.selected_pool = PoolKind::Anthropic;
            st.nav_tab = NavTab::Install;
            st.show_byok_key = true;
            st.show_remote_token = true;
            st.remote_client_url_input = "https://other-pool.example".to_string();
            st.remote_client_token_input = "secret-token".to_string();
            st.remote_allow_login_input = "other-user".to_string();
            st.detail = offline_detail(PoolKind::Anthropic);
            let _ = st.update(Message::TrayEvent(TrayCommand::ToggleGeminiRelay));
            let _ = st.update(Message::TrayGeminiRelayToggleFinished(
                Ok(on_state.clone()),
                missing_relay,
            ));
            assert!(st.gemini_relay_default_on());
            let toast = st.toast.as_ref().unwrap();
            assert!(
                !toast.is_error
                    && toast.message.contains("중계 플러그인이 설치되지 않아")
                    && toast.message.contains("중계 설치"),
                "{}",
                toast.message
            );
            assert!(!st.window_hidden);
            assert_eq!(st.selected_pool, PoolKind::Agy);
            assert_eq!(st.nav_tab, NavTab::Dashboard);
            assert!(!st.show_byok_key, "SelectPool must hide previous pool's BYOK key");
            assert!(!st.show_remote_token, "SelectPool must hide previous pool's remote token");
            assert!(st.remote_client_url_input.is_empty());
            assert!(st.remote_client_token_input.is_empty());
            assert!(st.remote_allow_login_input.is_empty());
            assert_eq!(st.detail.pool, PoolKind::Agy);
            assert!(st.gemini_mcp.reading, "SelectPool must trigger gemini_mcp_read_task");
            // Reset back to OFF for next loop iteration using current generation.
            let cur_gen = st.gemini_mcp.relay_default_gen;
            let _ = st.update(Message::GeminiRelayDefaultSynced(cur_gen, off_state.clone()));
        }
    }

    #[test]
    fn usage_refresh_runs_only_from_button_blocks_conflicts_and_transitions_cleanly() {
        let mut st = AppState::initial();
        let acc = sample_gemini_account("Profile A", "알파", 1, true);

        // Selecting Google pool and periodic TickRefresh never start EGO usage refresh.
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        assert_eq!(st.gemini_mcp.usage_refresh, GeminiUsageRefreshState::Idle);
        let read_seq = st.gemini_mcp.seq;
        let _ = st.update(Message::GeminiMcpStatusLoaded(
            read_seq,
            Box::new(GeminiMcpStatusVm {
                registration: Ok(Some(Registration::Missing)),
                ego_installed: true,
                accounts: Ok(vec![acc.clone()]),
                relay: sample_relay(true, false, false),
                relay_default: RelaySessionState::default(),
            }),
        ));
        let _ = st.update(Message::TickRefresh);
        assert_eq!(
            st.gemini_mcp.usage_refresh,
            GeminiUsageRefreshState::Idle,
            "TickRefresh must never trigger EGO usage refresh"
        );

        // Pre-refresh read is superseded; starting usage refresh prevents overlap with a second
        // refresh, EGO check, account scan, or account edit.
        let _ = st.update(Message::GeminiMcpRecheck);
        let pre_refresh_seq = st.gemini_mcp.seq;
        assert!(st.gemini_mcp.reading);

        let _ = st.update(Message::GeminiUsageRefresh);
        assert_eq!(
            st.gemini_mcp.usage_refresh,
            GeminiUsageRefreshState::Refreshing
        );
        assert!(!st.gemini_mcp.reading, "usage refresh supersedes pending read");
        assert!(!st.gemini_mcp.begin_usage_refresh(), "second refresh blocked");
        assert!(!st.gemini_mcp.begin_check(), "EGO check blocked while refreshing");
        assert!(!st.gemini_mcp.begin_scan(), "account scan blocked while refreshing");
        assert!(
            !st.gemini_mcp.begin_account_edit(),
            "account edit blocked while refreshing"
        );

        // TickRefresh while refreshing does not disturb state; mid-refresh apply_status does not
        // overwrite accounts.
        let _ = st.update(Message::TickRefresh);
        assert_eq!(
            st.gemini_mcp.usage_refresh,
            GeminiUsageRefreshState::Refreshing
        );
        let _ = st.update(Message::GeminiMcpRecheck);
        let mid_refresh_seq = st.gemini_mcp.seq;
        let _ = st.update(Message::GeminiMcpStatusLoaded(
            mid_refresh_seq,
            Box::new(GeminiMcpStatusVm {
                registration: Ok(Some(Registration::Missing)),
                ego_installed: true,
                accounts: Ok(Vec::new()),
                relay: sample_relay(true, false, false),
                relay_default: RelaySessionState::default(),
            }),
        ));
        assert_eq!(
            st.gemini_mcp.accounts,
            Some(Ok(vec![acc.clone()])),
            "apply_status during Refreshing must not overwrite accounts"
        );

        // Done updates accounts, sets ego_installed = true, shows non-error toast, and ignores
        // older reads.
        let mut updated_acc = acc.clone();
        updated_acc.usage = Some(teamproxy_core::gemini_mcp::AccountUsage {
            five_hour: Some(teamproxy_core::gemini_mcp::UsageWindow {
                percent_used: teamproxy_core::gemini_mcp::UsagePct::from_bps(4200),
                remaining_credits: None,
                reset_at_ms: Some(1_700_010_000_000),
            }),
            fetched_at_ms: 1_700_000_000_000,
            ..Default::default()
        });
        let _ = st.update(Message::GeminiUsageRefreshFinished(
            GeminiUsageRefreshOutcome::Done {
                accounts: vec![updated_acc.clone()],
                total: 1,
                updated: 1,
                failed: 0,
            },
        ));
        assert_eq!(st.gemini_mcp.ego_installed, Some(true));
        assert_eq!(
            st.gemini_mcp.usage_refresh,
            GeminiUsageRefreshState::Done {
                total: 1,
                updated: 1,
                failed: 0,
            }
        );
        assert_eq!(st.gemini_mcp.accounts, Some(Ok(vec![updated_acc.clone()])));
        let toast = st.toast.as_ref().unwrap();
        assert!(!toast.is_error && toast.message.contains("1/1"));
        // Stale pre-refresh read is dropped.
        let _ = st.update(Message::GeminiMcpStatusLoaded(
            pre_refresh_seq,
            Box::new(GeminiMcpStatusVm {
                registration: Ok(Some(Registration::Missing)),
                ego_installed: false,
                accounts: Ok(Vec::new()),
                relay: sample_relay(true, false, false),
                relay_default: RelaySessionState::default(),
            }),
        ));
        assert_eq!(st.gemini_mcp.accounts, Some(Ok(vec![updated_acc.clone()])));

        // Unavailable marks ego_installed = false and shows error toast.
        let _ = st.update(Message::GeminiUsageRefresh);
        let _ = st.update(Message::GeminiUsageRefreshFinished(
            GeminiUsageRefreshOutcome::Unavailable("EGO 없음".into()),
        ));
        assert_eq!(st.gemini_mcp.ego_installed, Some(false));
        assert_eq!(
            st.gemini_mcp.usage_refresh,
            GeminiUsageRefreshState::Unavailable("EGO 없음".into())
        );
        assert!(st.toast.as_ref().unwrap().is_error);

        // Failed keeps prior accounts and shows error toast.
        let _ = st.update(Message::GeminiUsageRefresh);
        let _ = st.update(Message::GeminiUsageRefreshFinished(
            GeminiUsageRefreshOutcome::Failed("시간 초과".into()),
        ));
        assert_eq!(
            st.gemini_mcp.usage_refresh,
            GeminiUsageRefreshState::Failed("시간 초과".into())
        );
        assert_eq!(st.gemini_mcp.accounts, Some(Ok(vec![updated_acc])));
        let toast = st.toast.as_ref().unwrap();
        assert!(toast.is_error && toast.message.contains("시간 초과"));

        // Running EGO check, account edit, or MCP registration write blocks usage refresh.
        assert!(st.gemini_mcp.begin_check());
        assert!(!st.gemini_mcp.begin_usage_refresh());
        st.gemini_mcp.apply_check(EgoCheckOutcome::Ready { models: 1 });

        assert!(st.gemini_mcp.begin_account_edit());
        assert!(!st.gemini_mcp.begin_usage_refresh());
        st.gemini_mcp.apply_account_edit(&Err("취소".into()));

        let reg_seq = st.gemini_mcp.begin_action(GeminiRegAction::Register).unwrap();
        assert!(!st.gemini_mcp.begin_usage_refresh());
        let _ = st
            .gemini_mcp
            .apply_action(reg_seq, &Ok(Some(Registration::Missing)));
        assert!(st.gemini_mcp.begin_usage_refresh());
    }

    #[test]
    fn every_pool_dashboard_renders_in_both_themes() {
        for pool in PoolKind::ALL {
            let mut st = AppState::initial();
            st.apply_snapshot(1, sample_snapshot(pool));
            st.selected_pool = pool;
            for mode in [AppThemeMode::Dark, AppThemeMode::Light] {
                st.theme_mode = mode;
                let _ = crate::views::view(&st);
            }
        }
    }

    #[test]
    fn quit_install_grace_covers_kill_drain_and_version_probe() {
        // Runner SIGTERM->SIGKILL (2s) + pipe drain (2s) + post-cancel version probe (2s) = 6s worst case.
        let min_required = Duration::from_secs(2 + 2) + teamproxy_core::cli_tools::VERSION_PROBE_TIMEOUT;
        assert!(
            QUIT_INSTALL_GRACE >= min_required,
            "QUIT_INSTALL_GRACE ({QUIT_INSTALL_GRACE:?}) must cover installer stop + drain + version probe ({min_required:?})"
        );
    }

    #[test]
    fn always_relay_on_toast_mentions_auto_runs_and_env_opt_out() {
        let mut st = AppState::initial();
        st.gemini_mcp.relay = Some(RelayStatus {
            plugin_name: "teamproxy-gemini-relay".to_string(),
            agy_available: true,
            staged: true,
            installed: true,
            enabled: true,
            detail: String::new(),
            model_commands: Vec::new(),
            status_error: None,
        });
        st.gemini_mcp.relay_default = Some(RelaySessionState {
            enabled: false,
            updated_at_ms: 1,
            ..RelaySessionState::default()
        });
        let _ = st.update(Message::GeminiRelayDefaultToggle(true));
        let _ = st.update(Message::GeminiRelayDefaultFinished(Ok(RelaySessionState {
            enabled: true,
            updated_at_ms: 2,
            ..RelaySessionState::default()
        })));
        let toast = st.toast.as_ref().expect("toast expected");
        assert!(!toast.is_error);
        assert!(
            toast.message.contains("(자동 실행 포함)"),
            "toast must match card hint with auto-run scope: {}",
            toast.message
        );
        assert!(
            toast.message.contains("TEAMPROXY_GEMINI_RELAY=off"),
            "toast must include env opt-out hint: {}",
            toast.message
        );
    }

    #[test]
    fn superseded_initial_gemini_read_retriggers_after_scan_edit_or_relay() {
        // 1) Scan started during initial read (`registration == None`, `relay == None`),
        //    finishes without populating registration/relay -> must retrigger status read.
        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        assert!(st.gemini_mcp.reading);
        let _ = st.update(Message::GeminiAccountsScan);
        assert!(!st.gemini_mcp.reading, "begin_scan invalidates in-flight read");
        let _ = st.update(Message::GeminiAccountsScanFinished(
            GeminiAccountsScanOutcome::Done {
                accounts: Vec::new(),
                ready: 0,
                needs_login: 1,
                failed: 0,
                registration: None,
                relay: None,
                setup: None,
            },
        ));
        assert!(
            st.gemini_mcp.reading,
            "scan finishing while registration/relay are still None must retrigger gemini_mcp_read_task"
        );

        // 2) Account edit started during initial read -> must retrigger status read on finish.
        let mut st2 = AppState::initial();
        let _ = st2.update(Message::SelectPool(PoolKind::Agy));
        assert!(st2.gemini_mcp.reading);
        let _ = st2.update(Message::GeminiAccountToggle("p1".into(), false));
        assert!(!st2.gemini_mcp.reading);
        let _ = st2.update(Message::GeminiAccountEditFinished(Ok(Vec::new())));
        assert!(
            st2.gemini_mcp.reading,
            "account edit finishing while registration/relay are still None must retrigger gemini_mcp_read_task"
        );

        // 3) Relay action started during initial read (`registration == None`) -> even on Ok(relay),
        //    registration is still None so status read must retrigger.
        let mut st3 = AppState::initial();
        let _ = st3.update(Message::SelectPool(PoolKind::Agy));
        assert!(st3.gemini_mcp.reading);
        let _ = st3.update(Message::GeminiRelayInstall);
        assert!(!st3.gemini_mcp.reading);
        let _ = st3.update(Message::GeminiRelayActionFinished(Ok(RelayStatus {
            plugin_name: "teamproxy-gemini-relay".into(),
            agy_available: true,
            staged: true,
            installed: true,
            enabled: true,
            detail: String::new(),
            model_commands: Vec::new(),
            status_error: None,
        })));
        assert!(
            st3.gemini_mcp.reading,
            "relay action finishing while registration is still None must retrigger gemini_mcp_read_task"
        );

        // 4) When both registration and relay are already populated, finishing scan does NOT re-read.
        let mut st4 = AppState::initial();
        let _ = st4.update(Message::SelectPool(PoolKind::Agy));
        st4.gemini_mcp.registration = Some(Ok(Some(Registration::Missing)));
        st4.gemini_mcp.relay = Some(RelayStatus {
            plugin_name: "teamproxy-gemini-relay".into(),
            agy_available: true,
            staged: false,
            installed: false,
            enabled: false,
            detail: String::new(),
            model_commands: Vec::new(),
            status_error: None,
        });
        let _ = st4.update(Message::GeminiAccountsScan);
        let _ = st4.update(Message::GeminiAccountsScanFinished(
            GeminiAccountsScanOutcome::Done {
                accounts: Vec::new(),
                ready: 0,
                needs_login: 0,
                failed: 0,
                registration: None,
                relay: None,
                setup: None,
            },
        ));
        assert!(!st4.gemini_mcp.reading);
    }

    #[test]
    fn autostart_pools_finished_does_not_clear_in_flight_user_busy_action() {
        let mut st = AppState::initial();
        st.busy_action = Some("계정 추가 처리 중...".to_string());
        st.modal_busy_owned = true;

        let _ = st.update(Message::AutostartPoolsFinished(Ok("자동 시작 완료".to_string())));

        assert_eq!(
            st.busy_action.as_deref(),
            Some("계정 추가 처리 중..."),
            "background autostart completion must not clear an active user busy_action"
        );
        assert!(
            st.modal_busy_owned,
            "background autostart completion must not clear modal_busy_owned"
        );
        assert!(st.toast.as_ref().is_some_and(|t| !t.is_error && t.message.contains("자동 시작 완료")));
    }

    #[test]
    fn shared_byok_disable_toast_matches_core_key_behavior() {
        let off_msg = shared_byok_toggle_toast(false);
        assert!(
            off_msg.contains("고정 API 키") && off_msg.contains("비활성화"),
            "disable toast must accurately reflect core behavior: {off_msg}"
        );
    }

    #[test]
    fn start_browser_login_is_ignored_while_busy_action_runs() {
        let mut st = AppState::initial();
        st.apply_snapshot(1, sample_snapshot(PoolKind::Anthropic));
        let _ = st.update(Message::OpenAddAccountModal);
        st.busy_action = Some("기존 CLI 로그인 가져오는 중...".to_string());
        st.modal_busy_owned = true;

        let _ = st.update(Message::StartBrowserLogin);

        assert_eq!(
            st.add_modal.as_ref().unwrap().flow,
            LoginFlowState::Idle,
            "StartBrowserLogin must be ignored while busy_action is active"
        );
        assert!(st.active_login_handle.is_none());
    }
}
