//! Backend adapter for TeamProxy GUI — talks to running proxy control APIs
//! (`/teamproxy/*`, `/teamclaude/*`) and falls back directly to `teamproxy-core`
//! config files & `teamproxy-platform` OS services when a pool server is stopped.

use crate::outlook::{account_trouble, troubles_from_status, Trouble};
use anyhow::{anyhow, Result};
use futures_util::Stream;
use http::Method;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use teamproxy_core::app_json::{claude_session_window, describe_error_reason_ko, mask_email};
use teamproxy_core::cli_tools::{self, ExternalCliStatus, ALL_EXTERNAL_CLIS};
use teamproxy_core::byok::{
    clear_shared_byok_basic_auth, disable_byok, enable_byok, ensure_shared_byok_config,
    format_byok_base_url, load_shared_byok_config, normalize_byok_config_with_shared,
    read_shared_byok_of, rotate_byok_key, rotate_shared_byok_key, set_shared_byok_basic_auth, set_shared_byok_enabled,
    SharedByokConfig, DEFAULT_BYOK_PREFIX, DEFAULT_MAX_CONCURRENT, DEFAULT_MIN_USABLE_ACCOUNTS,
};
use teamproxy_core::config::{
    atomic_config_update, get_quota_cache_path,
    load_config, load_or_create_config, now_ms, place_oauth_import, pool_config_mismatch, pool_config_path,
    read_server_state, redact_log_line, relative_shared_byok_config,
    shared_byok_location_for_configs, load_config_readonly, AccountConfig,
    OAuthImportInput, PoolKind, RemoteClientConfig, RemoteConfig, ServerStateFile,
    SharedByokLocation, TeamProxyConfig,
};
use teamproxy_core::forecast::PoolReading;
use teamproxy_core::gemini_mcp::accounts::{
    self as gemini_accounts, AccountPublicView, AccountsRegistry,
};
use teamproxy_core::gemini_mcp::registration::{self as gemini_registration, Registration};
use teamproxy_core::gemini_mcp::relay::{self as gemini_relay, RelayStatus};
use teamproxy_core::gemini_mcp::{GeminiError, RelaySessionState, ScanResult, UsageRefreshResult};
use teamproxy_core::lifecycle::{ensure_reauth_identity, service_owns_config, RestartPlan, SyncOutcome};
use teamproxy_core::subscription::normalize_subscription_cancellation;
use teamproxy_core::metrics::HostTracker;
use teamproxy_core::providers::agy::{
    login_agy_oauth, parse_agy_credentials, parse_agy_stored_login, read_agy_keychain_login,
    resolve_agy_bin, resolve_agy_oauth_client,
};
use teamproxy_core::providers::anthropic::{
    claude_credentials_file, import_credentials as import_claude_credentials,
    login_anthropic_oauth_with_manual,
};
use teamproxy_core::providers::codex::{
    import_codex_credentials, resolve_codex_cli_bin, revoke_codex_refresh_token,
};
use teamproxy_core::providers::cursor::{login_cursor_browser, read_cursor_local_login};
use teamproxy_core::providers::enrich::enrich_oauth_input;
use teamproxy_core::providers::gateway::{
    join_gateway_upstream_url, resolve_account_base_url, GatewayPreset,
};
use teamproxy_core::providers::grok::{login_grok_device, read_grok_auth_file};
use teamproxy_core::server_identity::{new_identity_nonce, verify_identity_proof, IDENTITY_PATH};
use teamproxy_core::auto_update::{applied_marker_path, auto_update_state_path, AutoUpdateGate};
use teamproxy_core::tls::{build_http_client, build_http_client_with_timeouts, HttpTimeouts};
use teamproxy_core::updater::{
    check_for_update, perform_self_update, ReleaseSourceConfig, SelfUpdateError,
    SelfUpdateOutcome, SelfUpdateTarget, UpdateEvent, UpdateInfo,
};
use teamproxy_platform::{
    autostart_disable, autostart_enable, autostart_status, create_multicall_link,
    create_unique_private_dir, default_bin_dir, default_config_dir, default_tailscale_bin,
    expand_tilde, is_process_alive, open_browser, plan_self_link, platform_name,
    private_temp_root, remove_multicall_link, resolve_binary_in_path, self_link_removable,
    service_status, service_stop, service_uninstall, LegacyService, SelfLinkPlan, ServiceConfig, ServiceDefinition, ServiceStatus, TempDirGuard, SELF_LINK_NAME,
};
use teamproxy_server::auto_update_task::{announce_this_process, effective_target_installed_version, APP_CHECKER};
use teamproxy_server::lifecycle::{
    install_pool_service, ServiceInstallReport,
    local_server_port, notify_running_server_sync as notify_server_sync,
    probe_local_server, purge_pool, PurgeReport, restart_local_server_opt, server_log_path, stop_local_server,
    RestartReport, StopReport,
};
use teamproxy_server::remote::{
    describe_reload, new_remote_token, normalize_client_url, remote_call, run_tailscale, tailscale_limit, valid_remote_token,
    REMOTE_CALL_TIMEOUT, REMOTE_RELOAD_TIMEOUT,
};
use teamproxy_server::upgrade_watcher::{probe_binary_version, VersionProbe};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{mpsc, oneshot};

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

static HOST_TRACKER: OnceLock<HostTracker> = OnceLock::new();

fn sample_host_metrics() -> HostSummary {
    let tracker = HOST_TRACKER.get_or_init(HostTracker::new);
    let sample = tracker.sample();
    let mem_text = if sample.memory.total_bytes > 0 {
        let gb = 1024.0 * 1024.0 * 1024.0;
        format!(
            "{:.1} / {:.1} GB",
            sample.memory.used_bytes as f64 / gb,
            sample.memory.total_bytes as f64 / gb
        )
    } else {
        "-".to_string()
    };
    HostSummary {
        cpu_percent: sample.cpu.used_pct,
        mem_used_pct: sample.memory.used_pct,
        mem_text,
    }
}

// ── View Models ──────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct PoolOverview {
    pub pool: PoolKind,
    pub port: u16,
    pub running: bool,
    pub usable: usize,
    pub total: usize,
    pub active_account: Option<String>,
    pub manual_account: Option<String>,
    /// Version waiting on disk reported by `/teamproxy/status` `pendingUpgrade` while running.
    pub pending_upgrade: Option<String>,
    /// Why this pool's config file could not be read. What is then shown of the pool is neither its
    /// accounts nor its settings.
    pub config_error: Option<String>,
    /// Cumulative proxy usage of this pool's registered accounts, always from the same source
    /// as the overview itself (`/teamproxy/status` when live, `.quota.json` when stopped), so
    /// changing the selected pool never changes the totals.
    pub usage: PoolUsageSummary,
    /// What the running server said about its accounts' limits, for the forecast.
    pub reading: Option<PoolReading>,
    /// What needs repair in this pool.
    pub troubles: Vec<Trouble>,
}

/// Cumulative per-account counters the proxy records (`accounts[].usage`). Tokens are what the
/// provider reported; requests are counted by the proxy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageVm {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// ISO-8601 as the server wrote it.
    pub last_used: Option<String>,
    pub origin: UsageOrigin,
}

impl UsageVm {
    /// Requests were served but the provider reported no tokens at all — "토큰 미보고", never
    /// "사용 없음" (e.g. Build/Cursor streams that carry no token counts).
    pub fn tokens_unreported(&self) -> bool {
        self.requests > 0 && self.input_tokens == 0 && self.output_tokens == 0
    }
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// Where one account's usage numbers came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UsageOrigin {
    /// `/teamproxy/status` of the running (local or remote) server.
    #[default]
    Live,
    /// An older LOCAL server whose `/teamproxy/status` lacks `usage`: read from the same
    /// server's `/teamclaude/status` (matched by stable id), for summary and rows alike.
    LegacyStatus,
    /// The stopped local pool's `.quota.json` snapshot.
    Saved,
}

/// Why a pool's totals are what they are.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UsageSource {
    /// Live server status carried usage.
    Live,
    /// Stopped local pool, read from `.quota.json`.
    Saved,
    /// Live server answered without any `usage` field (older server).
    OldServer,
    /// Stopped local pool with no readable `.quota.json` usage.
    NoSaved,
    /// Remote-client pool whose remote is unreachable — local files are NOT the remote's data.
    RemoteOffline,
    /// The pool's config file cannot be read — its accounts are not known.
    ConfigUnreadable,
    /// Not fetched yet (app start).
    #[default]
    Pending,
}

/// Pool totals; sums saturate. `accounts_reported < accounts_total` means partial.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PoolUsageSummary {
    pub source: UsageSource,
    pub accounts_total: usize,
    pub accounts_reported: usize,
    /// Accounts with requests but zero reported tokens.
    pub accounts_tokens_unreported: usize,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Latest `last_used` (ISO-8601 strings of one format compare correctly as text).
    pub last_used: Option<String>,
}

impl PoolUsageSummary {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
    pub fn is_partial(&self) -> bool {
        self.accounts_reported > 0 && self.accounts_reported < self.accounts_total
    }
    pub fn has_data(&self) -> bool {
        self.accounts_reported > 0
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GaugeVm {
    pub label: String,
    pub percent: Option<f32>,
    pub reset_text: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AccountCardVm {
    /// 1-based index in config (`n`), used by `/teamproxy/accounts/<n>/*`.
    pub n: usize,
    /// Stable per-account identifier (`acc_...`) persisted in config, survives renames.
    pub id: String,
    pub name: String,
    pub plan: String,
    pub email_masked: String,
    pub status_code: String,
    pub status_label: String,
    pub order: Option<usize>,
    pub priority: Option<i64>,
    pub enabled: bool,
    pub usable: bool,
    pub is_active: bool,
    pub is_manual: bool,
    pub active_requests: u64,
    /// Korean description of the server `errorReason` code (shared CLI/GUI table), ending in
    /// the raw code for support/search.
    pub error_message: Option<String>,
    /// Re-login fixes the error (shared table), so the card offers one-click reauth.
    pub needs_reauth: bool,
    /// The quota reading is older than the server's staleness limit.
    pub quota_stale: bool,
    /// Scheduled (or reached) subscription end, ISO-8601, when the provider reported one.
    pub subscription_end: Option<String>,
    pub gauges: Vec<GaugeVm>,
    pub weekly_reset_ms: Option<i64>,
    pub session_reset_ms: Option<i64>,
    pub reset_credits: Option<u64>,
    pub gateway_preset: Option<String>,
    pub base_url: Option<String>,
    pub default_model: Option<String>,
    pub can_reauth: bool,
    /// `None` = 미확인 (no usage in the source); `Some` with zeros = recorded, unused.
    pub usage: Option<UsageVm>,
}

#[derive(Debug, Clone)]
pub struct ByokViewState {
    pub enabled: bool,
    pub has_key: bool,
    pub api_key: String,
    pub base_url: String,
    pub allow_local_without_key: bool,
    pub inflight: u64,
    pub admitted: u64,
    pub rejected: u64,
}

impl Default for ByokViewState {
    fn default() -> Self {
        Self {
            enabled: false,
            has_key: false,
            api_key: String::new(),
            base_url: "http://127.0.0.1:3456/byok/v1".to_string(),
            allow_local_without_key: false,
            inflight: 0,
            admitted: 0,
            rejected: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SharedByokViewState {
    pub enabled: bool,
    pub has_key: bool,
    pub api_key: String,
    pub basic_auth_enabled: bool,
    pub username: String,
    pub prefix: String,
    pub min_usable_accounts: usize,
    pub max_concurrent: usize,
    pub load_error: Option<String>,
}

impl Default for SharedByokViewState {
    fn default() -> Self {
        Self {
            enabled: true,
            has_key: false,
            api_key: String::new(),
            basic_auth_enabled: false,
            username: String::new(),
            prefix: DEFAULT_BYOK_PREFIX.to_string(),
            min_usable_accounts: DEFAULT_MIN_USABLE_ACCOUNTS,
            max_concurrent: DEFAULT_MAX_CONCURRENT,
            load_error: None,
        }
    }
}

fn shared_byok_view_from_config(cfg: &SharedByokConfig) -> SharedByokViewState {
    let basic_auth_enabled = cfg.has_basic_auth();
    SharedByokViewState {
        enabled: cfg.enabled,
        has_key: cfg.has_valid_key(),
        api_key: if cfg.has_valid_key() {
            cfg.api_key.trim().to_string()
        } else {
            String::new()
        },
        basic_auth_enabled,
        username: if basic_auth_enabled {
            cfg.username.trim().to_string()
        } else {
            String::new()
        },
        prefix: if cfg.prefix.trim().is_empty() {
            DEFAULT_BYOK_PREFIX.to_string()
        } else {
            cfg.prefix.trim().to_string()
        },
        min_usable_accounts: cfg.min_usable_accounts,
        max_concurrent: cfg.max_concurrent.max(1),
        load_error: None,
    }
}

fn shared_byok_view_from_result(res: &Result<SharedByokConfig, String>) -> SharedByokViewState {
    match res {
        Ok(cfg) => shared_byok_view_from_config(cfg),
        Err(err) => SharedByokViewState {
            enabled: false,
            load_error: Some(err.clone()),
            ..SharedByokViewState::default()
        },
    }
}

fn load_shared_byok_raw_at(path: &Path) -> Result<SharedByokConfig, String> {
    ensure_shared_byok_config(path).map_err(|e| {
        format!(
            "공용 BYOK 설정 파일(teamproxy-byok.json)을 읽지 못했습니다: {}",
            redact_log_line(&e.to_string())
        )
    })
}

/// `pool`'s config file in this app: the one answer behind every read, write and server start here.
///
/// It stands in for core's function of the same name, which answers for one pool per process
/// (a CLI run, a server) and so gives `TEAMCLAUDE_CONFIG` to whichever pool asks. The app asks for
/// all six; an inherited variable names one pool's file ([`env_config_pool`]) and the others keep
/// their own.
pub(crate) fn get_config_path(pool: Option<PoolKind>) -> PathBuf {
    let env = |key: &str| std::env::var(key).ok();
    config_path_for(
        env("TEAMCLAUDE_CONFIG").as_deref(),
        env("TEAMCLAUDE_PROVIDER").as_deref(),
        &default_config_dir(),
        pool.unwrap_or(PoolKind::Anthropic),
    )
}

fn config_path_for(
    env_config: Option<&str>,
    env_provider: Option<&str>,
    dir: &Path,
    pool: PoolKind,
) -> PathBuf {
    env_config
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .map(expand_tilde)
        .filter(|file| env_config_pool(file, env_provider) == Some(pool))
        .unwrap_or_else(|| pool_config_path(dir, pool))
}

/// The pool a config file named by `TEAMCLAUDE_CONFIG` belongs to: its `provider`, else (not
/// written yet, unreadable, or without one) `TEAMCLAUDE_PROVIDER`, else the pool whose default
/// file has that name, else Claude. `None` for a file the CLI refuses to use for that pool
/// ([`pool_config_mismatch`]).
fn env_config_pool(file: &Path, env_provider: Option<&str>) -> Option<PoolKind> {
    let on_disk = load_config_readonly(file).ok().flatten();
    let provider = on_disk.as_ref().and_then(|c| c.provider.as_deref());
    let by_name = || {
        let stem = file.file_stem()?.to_str()?;
        PoolKind::ALL
            .into_iter()
            .find(|p| p.config_stem() == stem || p.legacy_config_stem() == Some(stem))
    };
    let pool = provider
        .and_then(PoolKind::from_str_loose)
        .or_else(|| env_provider.and_then(PoolKind::from_str_loose))
        .or_else(by_name)
        .unwrap_or(PoolKind::Anthropic);
    (!pool_config_mismatch(provider, Some(pool), on_disk.is_some())).then_some(pool)
}

/// This computer's pool configs (`get_config_path` per pool), the ones its pool servers start from.
pub(crate) fn gui_pool_configs() -> Vec<(PoolKind, PathBuf)> {
    PoolKind::ALL
        .iter()
        .map(|&pool| (pool, get_config_path(Some(pool))))
        .collect()
}

/// The file the shared BYOK card reads and writes: the one every pool server opens. When the
/// pool configs resolve to different files the card refuses (read-only) and says which pool
/// uses which file.
fn shared_byok_card_path(location: &SharedByokLocation) -> Result<PathBuf, String> {
    match location {
        SharedByokLocation::One(path) => Ok(path.clone()),
        SharedByokLocation::Split(per_pool) => Err(format!(
            "풀마다 공용 BYOK 파일이 다릅니다 ({}). 각 풀은 자기 파일의 키로만 인증하므로 이 카드는 읽기 전용입니다 — 풀 설정의 sharedByokConfig를 같은 경로로 맞추면 다시 바꿀 수 있습니다.",
            per_pool
                .iter()
                .map(|(pool, path)| format!("{} → {}", pool.cli_name(), path.display()))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// The notice while a pool config names a relative `sharedByokConfig`: the server resolves it
/// against its own working dir and this app against its current dir, so the app never creates
/// or writes that file.
fn relative_shared_byok_notice(configs: &[(PoolKind, PathBuf)]) -> Option<String> {
    let relative: Vec<String> = configs
        .iter()
        .filter_map(|(pool, path)| {
            let cfg = load_config_readonly(path).ok().flatten()?;
            relative_shared_byok_config(&cfg).map(|raw| format!("{} → \"{raw}\"", pool.cli_name()))
        })
        .collect();
    (!relative.is_empty()).then(|| {
        format!(
            "풀 설정의 sharedByokConfig가 상대 경로입니다 ({}). 서버(작업 폴더 기준)와 이 앱(현재 폴더 기준)이 서로 다른 파일을 열어, 이 카드는 공용 BYOK 파일을 만들거나 바꾸지 않습니다 — 절대 경로(또는 ~/…)로 고치세요.",
            relative.join(", ")
        )
    })
}

/// The card's shared BYOK config, created when missing like the server does — refused (with the
/// notice) while the pools disagree or a pool names a relative `sharedByokConfig`.
fn load_shared_byok_raw_in(
    configs: &[(PoolKind, PathBuf)],
    location: &SharedByokLocation,
) -> Result<SharedByokConfig, String> {
    if let Some(notice) = relative_shared_byok_notice(configs) {
        return Err(notice);
    }
    load_shared_byok_raw_at(&shared_byok_card_path(location)?)
}

fn load_shared_byok_raw() -> Result<SharedByokConfig, String> {
    let configs = gui_pool_configs();
    load_shared_byok_raw_in(&configs, &shared_byok_location_for_configs(&configs))
}

/// The shared BYOK config `pool`'s server checks, for that pool's own BYOK view: the card's
/// file, or — while the card refuses (pools disagree, a relative `sharedByokConfig`) — that
/// pool's own file, read without creating it.
fn pool_shared_byok(
    location: &SharedByokLocation,
    card: &Result<SharedByokConfig, String>,
    pool: PoolKind,
) -> Option<SharedByokConfig> {
    match (location, card) {
        (SharedByokLocation::One(_), Ok(cfg)) => Some(cfg.clone()),
        _ => load_shared_byok_config(&location.path_for(pool)).ok().flatten(),
    }
}

fn shared_byok_for_pool(pool: PoolKind) -> Option<SharedByokConfig> {
    let configs = gui_pool_configs();
    let location = shared_byok_location_for_configs(&configs);
    pool_shared_byok(&location, &load_shared_byok_raw_in(&configs, &location), pool)
}

/// Apply `write` to the card's file, refused while the pool configs disagree.
fn write_shared_byok_in<F>(
    configs: &[(PoolKind, PathBuf)],
    failed: &str,
    write: F,
) -> Result<SharedByokConfig, String>
where
    F: FnOnce(&Path) -> anyhow::Result<SharedByokConfig>,
{
    if let Some(notice) = relative_shared_byok_notice(configs) {
        return Err(notice);
    }
    let path = shared_byok_card_path(&shared_byok_location_for_configs(configs))?;
    write(&path).map_err(|e| format!("{failed}: {e}"))
}

#[cfg(test)]
fn load_shared_byok_view_state_at(path: &Path) -> SharedByokViewState {
    shared_byok_view_from_result(&load_shared_byok_raw_at(path))
}

pub fn load_shared_byok_view_state() -> SharedByokViewState {
    shared_byok_view_from_result(&load_shared_byok_raw())
}

#[derive(Debug, Clone)]
pub struct RemoteViewState {
    pub enabled: bool,
    pub port: u16,
    pub has_token: bool,
    pub token: String,
    pub allow_logins: Vec<String>,
    pub client_url: Option<String>,
}

impl Default for RemoteViewState {
    fn default() -> Self {
        Self {
            enabled: false,
            port: PoolKind::Anthropic.default_remote_port(),
            has_token: false,
            token: String::new(),
            allow_logins: Vec::new(),
            client_url: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct InstallPoolStatus {
    pub pool: PoolKind,
    pub cli_name: String,
    pub link_installed: bool,
    pub service_label: String,
    pub service_error: Option<String>,
    pub service_installed: bool,
    pub service_running: bool,
    pub config_exists: bool,
    /// Where this pool's server writes its output (service and background daemon alike).
    pub log_path: String,
    /// Legacy (`com.hyeongsu.team*`) services still present for this pool; they fight the new
    /// service for the same port, so installing the new service retires them first.
    pub legacy_services: Vec<LegacyService>,
}

#[derive(Debug, Clone, Default)]
pub struct InstallViewState {
    pub bin_dir: String,
    pub config_dir: String,
    pub teamproxy_bin: Option<String>,
    pub pools: Vec<InstallPoolStatus>,
}

#[derive(Debug, Clone, Default)]
pub struct HostSummary {
    pub cpu_percent: Option<f64>,
    pub mem_used_pct: Option<f64>,
    pub mem_text: String,
}

#[derive(Debug, Clone)]
pub struct PoolDetailSnapshot {
    pub pool: PoolKind,
    pub port: u16,
    pub running: bool,
    /// True when the local proxy server on `127.0.0.1:{port}` is running (tracked
    /// independently so remote-client pools can display AND control both remote & local).
    pub local_running: bool,
    pub pid: Option<u32>,
    pub config_path: String,
    /// This pool's local server log (see [`server_log_path`]).
    pub log_path: String,
    pub active_account: Option<String>,
    pub manual_account: Option<String>,
    /// Version waiting on disk reported by `/teamproxy/status` `pendingUpgrade` while running.
    pub pending_upgrade: Option<String>,
    /// See [`PoolOverview::config_error`].
    pub config_error: Option<String>,
    pub usable: usize,
    pub total: usize,
    pub total_active_requests: u64,
    pub accounts: Vec<AccountCardVm>,
    pub byok: ByokViewState,
    pub remote: RemoteViewState,
    pub host: HostSummary,
    pub last_updated_ms: i64,
}

impl PoolDetailSnapshot {
    pub fn empty(pool: PoolKind) -> Self {
        let port = pool.default_port();
        Self {
            pool,
            port,
            running: false,
            local_running: false,
            pid: None,
            config_path: get_config_path(Some(pool)).to_string_lossy().to_string(),
            log_path: server_log_path(pool).to_string_lossy().to_string(),
            active_account: None,
            manual_account: None,
            pending_upgrade: None,
            config_error: None,
            usable: 0,
            total: 0,
            total_active_requests: 0,
            accounts: Vec::new(),
            byok: ByokViewState {
                base_url: teamproxy_core::byok::format_byok_base_url(port, "/byok"),
                ..Default::default()
            },
            remote: RemoteViewState {
                port: pool.default_remote_port(),
                ..Default::default()
            },
            host: HostSummary::default(),
            last_updated_ms: now_ms(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DashboardSnapshot {
    pub overviews: Vec<PoolOverview>,
    pub detail: PoolDetailSnapshot,
    pub shared_byok: SharedByokViewState,
}

#[derive(Debug, Clone)]
pub enum LoginStreamEvent {
    AuthUrl {
        url: String,
        user_code: Option<String>,
        supports_manual_code: bool,
    },
    Status(String),
    Finished(Result<String, String>),
}

#[derive(Debug, Clone)]
pub struct ByokActionOutcome {
    pub enabled: bool,
    pub generated: bool,
    pub api_key: String,
    pub base_url: String,
    pub message: String,
}

// ── Formatting helpers ───────────────────────────────────────────────────

pub fn pool_display_label(pool: PoolKind) -> &'static str {
    match pool {
        PoolKind::Anthropic => "Claude",
        PoolKind::Codex => "Codex",
        PoolKind::Agy => "Antigravity",
        PoolKind::Grok => "Grok",
        PoolKind::Cursor => "Cursor / Build",
        PoolKind::Gateway => "게이트웨이",
    }
}

/// Label of a pool's primary quota gauge (the `session` window of `/teamproxy/status`, i.e.
/// `unified5h`): what that window measures differs per provider.
pub fn primary_gauge_label(pool: PoolKind) -> &'static str {
    match pool {
        PoolKind::Cursor => "포함 사용량",
        PoolKind::Grok => "요청 한도",
        PoolKind::Gateway => "크레딧",
        PoolKind::Anthropic | PoolKind::Codex | PoolKind::Agy => "5시간(Ses)",
    }
}

/// Korean text for an account `errorReason` code (the shared CLI/GUI table) and whether a
/// re-login fixes it.
fn error_view(reason: &str) -> (String, bool) {
    let info = describe_error_reason_ko(reason);
    (info.display(reason), info.needs_reauth)
}

/// The account manager's staleness threshold
/// ([`teamproxy_core::account_manager::quota_stale_after_ms`]) applied to an offline
/// reading. Without an `updatedAt` nothing is stale.
fn quota_reading_stale(updated_at: Option<i64>, quota_max_age_ms: Option<u64>, now: i64) -> bool {
    let stale_ms = teamproxy_core::account_manager::quota_stale_after_ms(quota_max_age_ms);
    updated_at.is_some_and(|t| now - t > stale_ms)
}

/// The subscription end the server reports for Claude/Codex accounts (`/teamproxy/status`
/// `end`), derived offline from the recorded cancellation.
fn offline_subscription_end(pool: PoolKind, acct: &AccountConfig) -> Option<String> {
    if !matches!(pool, PoolKind::Anthropic | PoolKind::Codex) {
        return None;
    }
    normalize_subscription_cancellation(acct.subscription_cancellation.as_ref())
        .and_then(|c| c.ends_at)
        .filter(|s| !s.trim().is_empty())
}

/// Badge text for a subscription end date (`YYYY-MM-DD`, local time).
pub fn subscription_end_badge(end: &str, now: i64) -> String {
    let Some(ms) = parse_reset_ms(Some(&Value::String(end.to_string()))) else {
        return format!("구독 종료 {end}");
    };
    let date = chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| end.to_string());
    if ms <= now {
        format!("구독 종료됨 ({date})")
    } else {
        format!("구독 종료 예정 {date}")
    }
}

/// Persisted GUI preferences (`~/.config/teamproxy-gui.json`).
///
/// Always change it through [`modify_gui_preferences`] (read → change one field → save) so a
/// write for one setting never resets the others.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuiPreferences {
    #[serde(default)]
    pub always_on: bool,
    /// Background self-update (check 5 s after start, then every 6 h). Default on; a file
    /// written before this field existed also reads as on. Shared with the CLI and headless
    /// servers through `teamproxy_core::auto_update` (one rule, one file).
    #[serde(default = "default_auto_update")]
    pub auto_update: bool,
    /// Tell when a pool is about to stop, and when it can be used again.
    #[serde(default = "on_by_default")]
    pub notify_before_stop: bool,
    #[serde(default = "on_by_default")]
    pub notify_on_resume: bool,
    /// A release that was refused for good (`updater::failure_is_final`): not retried
    /// automatically until a manual check or a newer release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_update_version: Option<String>,
    /// Version that ran before "지금 재시작하여 적용": the next start shows the one-time
    /// "업데이트되었습니다" notice and clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_updated_from: Option<String>,
    /// Fields this build does not know (written by a newer GUI/CLI), kept verbatim on save.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

fn default_auto_update() -> bool {
    teamproxy_core::auto_update::AUTO_UPDATE_DEFAULT
}

fn on_by_default() -> bool {
    true
}

impl Default for GuiPreferences {
    fn default() -> Self {
        Self {
            always_on: false,
            auto_update: default_auto_update(),
            notify_before_stop: true,
            notify_on_resume: true,
            held_update_version: None,
            pending_updated_from: None,
            extra: serde_json::Map::new(),
        }
    }
}

fn gui_prefs_path() -> PathBuf {
    teamproxy_core::auto_update::auto_update_prefs_path()
}

/// The GUI starts for the first time on this machine: no GUI preferences file and no pool config
/// in the default config dir. Updated or existing users always have one of them.
pub fn is_first_gui_launch() -> bool {
    first_gui_launch_at(&gui_prefs_path(), &default_config_dir())
}

fn first_gui_launch_at(prefs_path: &Path, cfg_dir: &Path) -> bool {
    !prefs_path.exists() && !PoolKind::ALL.iter().any(|&pool| pool_config_path(cfg_dir, pool).exists())
}

/// Preferences from the stored JSON object (unreadable → defaults); `autoUpdate` always follows
/// the shared core rule so the GUI, CLI and headless servers never disagree.
fn gui_preferences_from(stored: serde_json::Map<String, serde_json::Value>) -> GuiPreferences {
    let auto_update = teamproxy_core::auto_update::auto_update_enabled_in(&stored);
    let mut prefs: GuiPreferences =
        serde_json::from_value(serde_json::Value::Object(stored)).unwrap_or_default();
    prefs.auto_update = auto_update;
    prefs
}

/// The stored preferences as written (missing / unreadable file → defaults).
fn read_stored_gui_preferences(path: &Path) -> GuiPreferences {
    gui_preferences_from(teamproxy_core::auto_update::read_prefs_at(path))
}

pub fn load_gui_preferences() -> GuiPreferences {
    sync_preferences_with_os(read_stored_gui_preferences(&gui_prefs_path()), autostart_status())
}

/// Read the stored preferences, apply `change`, save atomically and return the saved value.
/// Every preference write goes through here, so changing one setting keeps all the others.
pub fn modify_gui_preferences(change: impl FnOnce(&mut GuiPreferences)) -> Result<GuiPreferences> {
    modify_gui_preferences_at(&gui_prefs_path(), change)
}

fn modify_gui_preferences_at(
    path: &Path,
    change: impl FnOnce(&mut GuiPreferences),
) -> Result<GuiPreferences> {
    modify_gui_preferences_within(path, teamproxy_core::auto_update::PREFS_LOCK_TIMEOUT, change)
}

/// [`modify_gui_preferences_at`] waiting at most `lock_timeout` for another writer's lock.
fn modify_gui_preferences_within(
    path: &Path,
    lock_timeout: Duration,
    change: impl FnOnce(&mut GuiPreferences),
) -> Result<GuiPreferences> {
    teamproxy_core::auto_update::modify_prefs_within(path, lock_timeout, |stored| {
        let mut prefs = gui_preferences_from(std::mem::take(stored));
        change(&mut prefs);
        let serde_json::Value::Object(saved) = serde_json::to_value(&prefs)? else {
            return Err(anyhow!("GUI 설정을 JSON 객체로 저장하지 못했습니다"));
        };
        *stored = saved;
        Ok(prefs)
    })
}

/// The OS login-autostart registration is the source of truth for Always-On: a stale
/// `alwaysOn: true` left in the prefs file after the OS entry was removed must read as off,
/// and an OS entry registered elsewhere (CLI, previous install) must read as on.
fn sync_preferences_with_os(mut prefs: GuiPreferences, os_autostart_active: bool) -> GuiPreferences {
    prefs.always_on = os_autostart_active;
    prefs
}

/// One-click Always-On activation:
/// 1) register OS login autostart (`--minimized`)
/// 2) install all 6 CLI multicall links
/// 3) start proxy servers for every pool that has >= 1 configured account
/// 4) persist `alwaysOn: true` in `~/.config/teamproxy-gui.json`
pub async fn enable_always_on_mode() -> Result<AlwaysOnOutcome, String> {
    let gui_exe = autostart_exe(launch_exe())?;
    run_blocking("OS 자동 실행 등록", move || {
        autostart_enable(&gui_exe).map_err(|e| format!("OS 자동 실행 등록 실패: {e}"))
    })
    .await?;
    // Autostart is registered at this point, so a failed CLI install or pool start does not undo
    // it — but it is reported as a failure, never inside a success message.
    let cli = install_cli_and_services(false)
        .await
        .map(|_| "CLI 명령 설치".to_string())
        .map_err(|e| format!("CLI 명령 설치 실패: {e} — 설치 탭에서 다시 시도하세요"));
    let started = autostart_active_pool_servers().await;
    let saved = persist_gui_preferences(|p| p.always_on = true).await;
    Ok(finish_always_on(always_on_enabled_outcome(cli, started), saved))
}

/// The path this app was started from. `main` asks first: after an update has replaced the file,
/// Linux names the running image `teamproxy-gui (deleted)`, while this path holds the new version.
pub fn launch_exe() -> Option<&'static Path> {
    static LAUNCH_EXE: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    LAUNCH_EXE.get_or_init(|| std::env::current_exe().ok()).as_deref()
}

/// What login autostart runs: `launch`, once it is known to be there at the next login.
fn autostart_exe(launch: Option<&Path>) -> Result<PathBuf, String> {
    let exe = launch.ok_or("GUI 실행 경로를 확인하지 못했습니다.")?;
    teamproxy_platform::check_registrable_exe(exe).map_err(|e| e.to_string())?;
    Ok(exe.to_path_buf())
}

/// Once OS registration has changed, follow-up failures are partial outcomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlwaysOnOutcome {
    pub message: String,
    pub partial_failure: bool,
}

fn always_on_enabled_outcome(
    cli: Result<String, String>,
    started: Result<String, String>,
) -> AlwaysOnOutcome {
    let partial_failure = cli.is_err() || started.is_err();
    let part = |r: Result<String, String>| r.unwrap_or_else(|e| e);
    let detail = format!("로그인 자동 실행 등록 · {} · {}", part(cli), part(started));
    let message = if partial_failure {
        redact_log_line(&format!("항상 켜두기를 활성화했지만 일부 단계가 실패했습니다 ({detail})."))
    } else {
        format!("항상 켜두기를 활성화했습니다 ({detail}).")
    };
    AlwaysOnOutcome {
        message,
        partial_failure,
    }
}

fn finish_always_on(
    mut outcome: AlwaysOnOutcome,
    saved: Result<(), String>,
) -> AlwaysOnOutcome {
    if let Err(err) = saved {
        outcome.partial_failure = true;
        outcome.message.push_str(&format!(" {}. 로그인 자동 시작 변경은 적용됐습니다.", redact_log_line(&err)));
    }
    outcome
}

pub async fn disable_always_on_mode() -> Result<AlwaysOnOutcome, String> {
    run_blocking("항상 켜두기 해제", || {
        autostart_disable().map_err(|e| format!("OS 자동 실행 해제 실패: {e}"))
    })
    .await?;
    let saved = persist_gui_preferences(|p| p.always_on = false).await;
    Ok(finish_always_on(AlwaysOnOutcome {
        message: "로그인 자동 시작을 껐습니다. 실행 중인 앱은 트레이 메뉴에서 종료할 수 있습니다.".into(),
        partial_failure: false,
    }, saved))
}

/// Run blocking OS / file work off the async runtime; a panicked or cancelled job is reported
/// as `<what> 작업 오류`.
async fn run_blocking<T, F>(what: &str, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| format!("{what} 작업 오류: {e}"))?
}

/// A pool whose server should run at login: it has accounts, or it relays to a remote pool.
fn pool_wants_server(cfg: &TeamProxyConfig) -> bool {
    !cfg.accounts.is_empty() || cfg.client.is_some()
}

/// Start the proxy server of every pool that has an account or a remote-client connection.
/// Pools that fail to start make the result an error (see [`autostart_summary`]) instead of
/// being skipped silently or reported inside a success message.
pub async fn autostart_active_pool_servers() -> Result<String, String> {
    let mut started_pools = Vec::new();
    let (wanted, mut failed_pools) = autostart_plan(&gui_pool_configs());
    for pool in wanted {
        match server_start(pool).await {
            Ok(_) => started_pools.push(pool_display_label(pool).to_string()),
            Err(e) => failed_pools.push(format!("{}: {e}", pool_display_label(pool))),
        }
    }
    autostart_summary(&started_pools, &failed_pools)
}

/// The pools to start at login, and a line per pool that cannot be: a config that cannot be read
/// does not say whether its pool wants a server.
fn autostart_plan(configs: &[(PoolKind, PathBuf)]) -> (Vec<PoolKind>, Vec<String>) {
    let mut wanted = Vec::new();
    let mut failed = Vec::new();
    for (pool, cfg_path) in configs {
        match load_config(cfg_path) {
            Ok(Some(cfg)) if pool_wants_server(&cfg) => wanted.push(*pool),
            Ok(_) => {}
            Err(e) => failed.push(format!(
                "{}: {}",
                pool_display_label(*pool),
                unreadable_config_message(cfg_path, &e)
            )),
        }
    }
    (wanted, failed)
}

/// `Ok` names the pools started; any failed pool makes it an `Err` that still lists what did
/// start. Start errors can embed server/CLI output, so the error text is secret-redacted.
fn autostart_summary(started_pools: &[String], failed_pools: &[String]) -> Result<String, String> {
    let started = (!started_pools.is_empty()).then(|| {
        format!(
            "활성 풀 {}개 자동 실행 ({})",
            started_pools.len(),
            started_pools.join(", ")
        )
    });
    if failed_pools.is_empty() {
        return Ok(started.unwrap_or_else(|| "활성 풀 대기 중".to_string()));
    }
    let mut msg = format!("활성 풀 시작 실패 — {}", failed_pools.join(" / "));
    if let Some(started) = started {
        msg.push_str(&format!(" · {started}"));
    }
    Err(redact_log_line(&msg))
}

pub async fn add_gateway_account(
    preset: GatewayPreset,
    raw_name: String,
    raw_api_key: String,
    raw_url: String,
    raw_model: String,
) -> Result<String, String> {
    let api_key = raw_api_key.trim().to_string();
    if api_key.is_empty() {
        return Err("API 키를 입력하세요.".to_string());
    }
    let trimmed_url = raw_url.trim().to_string();
    if preset == GatewayPreset::Custom && trimmed_url.is_empty() {
        return Err("직접 입력(Custom) 프리셋은 Base URL을 반드시 입력해야 합니다.".to_string());
    }
    let resolved_url = resolve_account_base_url(
        (!trimmed_url.is_empty()).then_some(trimmed_url.as_str()),
        Some(preset.id()),
        PoolKind::Gateway.default_upstream(),
    );
    join_gateway_upstream_url(&resolved_url, "/v1/models").map_err(|e| e.to_string())?;

    let default_model = (!raw_model.trim().is_empty()).then(|| raw_model.trim().to_string());
    let mut saved_name = raw_name.trim().to_string();
    let cfg_path = get_config_path(Some(PoolKind::Gateway));

    let updated = atomic_config_update(&cfg_path, PoolKind::Gateway, |c| {
        if saved_name.is_empty() {
            for i in 1..=999 {
                let cand = format!("{}-{i}", preset.id());
                if !c.accounts.iter().any(|a| a.name == cand) {
                    saved_name = cand;
                    break;
                }
            }
        }
        if c.accounts.iter().any(|a| a.name == saved_name) {
            return Err(anyhow!("계정 이름 \"{saved_name}\"이 이미 존재합니다."));
        }
        c.provider = Some(PoolKind::Gateway.as_provider_str().to_string());
        c.accounts.push(AccountConfig {
            name: saved_name.clone(),
            account_type: "apikey".to_string(),
            provider: Some(PoolKind::Gateway.as_provider_str().to_string()),
            source: Some("gateway".to_string()),
            plan_type: Some(preset.short_badge().to_string()),
            api_key: Some(api_key.clone()),
            enabled: Some(true),
            gateway_preset: Some(preset.id().to_string()),
            base_url: Some(resolved_url.clone()),
            default_model: default_model.clone(),
            ..Default::default()
        });
        Ok(())
    })
    .map_err(|e| e.to_string())?;

    let synced = sync_running_server(PoolKind::Gateway, &cfg_path, &updated).await;
    Ok(format!(
        "{} 계정 \"{saved_name}\"을 추가했습니다 ({}).",
        preset.display_name(),
        saved_suffix(synced)
    ))
}

fn parse_reset_ms(reset_val: Option<&Value>) -> Option<i64> {
    let v = reset_val?;
    if let Some(n) = v.as_i64() {
        if n > 10_000_000_000 {
            Some(n)
        } else {
            Some(n * 1000)
        }
    } else if let Some(s) = v.as_str() {
        chrono::DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|dt| dt.timestamp_millis())
    } else {
        None
    }
}

pub fn format_reset_remaining(reset_val: Option<&Value>, now: i64) -> String {
    let Some(target_ms) = parse_reset_ms(reset_val) else {
        return String::new();
    };
    let diff_ms = target_ms - now;
    if diff_ms <= 0 {
        return "곧 초기화".to_string();
    }
    let total_mins = (diff_ms / 60_000).max(1);
    let days = total_mins / (60 * 24);
    let hours = (total_mins % (60 * 24)) / 60;
    let mins = total_mins % 60;
    if days > 0 {
        format!("{days}일 {hours}시간 후 초기화")
    } else if hours > 0 {
        format!("{hours}시간 {mins}분 후 초기화")
    } else {
        format!("{mins}분 후 초기화")
    }
}

fn future_reset_key(reset_ms: Option<i64>, now: i64) -> i64 {
    match reset_ms {
        Some(ts) if ts > now => ts,
        _ => i64::MAX,
    }
}

/// Sort accounts for display:
/// 1. Usable accounts always come first, sorted by manual pin → explicit priority →
///    soonest reset time (weekly reset, then session reset) → proxy order → config index.
/// 2. Unusable accounts (limit/wait/cool/error/disabled) sink to the bottom, with
///    recoverable limit/cooldown accounts above error/disabled ones, sorted by soonest
///    recovery reset time.
pub fn sort_account_cards(cards: &mut [AccountCardVm], now: i64) {
    cards.sort_by_key(|c| {
        let wk = future_reset_key(c.weekly_reset_ms, now);
        let ses = future_reset_key(c.session_reset_ms, now);
        let order = c.order.unwrap_or(usize::MAX);
        if c.usable {
            (
                0u8,
                if c.is_manual { 0u8 } else { 1u8 },
                c.priority.unwrap_or(i64::MAX),
                wk,
                ses,
                order,
                c.n,
            )
        } else {
            let unavail_rank = if !c.enabled {
                2u8
            } else if matches!(
                c.status_code.as_str(),
                "err" | "error" | "auth" | "auth-revoked" | "reauth" | "expired"
            ) {
                1u8
            } else {
                0u8
            };
            let soonest = wk.min(ses);
            (1u8, unavail_rank, soonest, wk, ses, order, c.n)
        }
    });
}

fn status_code_to_korean(code: &str, is_manual: bool, is_active: bool) -> &'static str {
    if is_manual {
        return "수동";
    }
    match code {
        "active" | "busy" => {
            if is_active || code == "busy" {
                "활성"
            } else {
                "대기"
            }
        }
        "ready" | "ok" => {
            if is_active {
                "활성"
            } else {
                "대기"
            }
        }
        // `back`: capacity recovered within the last 10 minutes (server `account_state`).
        "back" => "복귀",
        "limit" | "limited" | "throttled" | "rate_limited" => "한도",
        "wait" => "제한",
        "cool" | "cooldown" => "냉각",
        "disabled" | "off" => "꺼짐",
        "err" | "error" | "auth" | "auth-revoked" | "reauth" | "expired" => "오류",
        _ => "대기",
    }
}

fn extract_manual_account_name(v: Option<&Value>) -> Option<String> {
    let val = v?;
    if let Some(s) = val.as_str() {
        return (!s.is_empty()).then(|| s.to_string());
    }
    val.get("name")
        .and_then(|n| n.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_manual_account_id(v: Option<&Value>) -> Option<String> {
    v?.get("id")
        .and_then(|id| id.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_reset_val(obj: &Value) -> Option<&Value> {
    obj.get("resetsAt").or_else(|| obj.get("reset"))
}

fn apply_control_auth(req: reqwest::RequestBuilder, api_key: Option<&str>) -> reqwest::RequestBuilder {
    match api_key.filter(|k| !k.is_empty()) {
        Some(k) => req.header("x-api-key", k),
        None => req,
    }
}

fn gauge_pct_from_value(v: Option<&Value>) -> Option<f32> {
    Some(v?.as_f64()?.clamp(0.0, 100.0) as f32)
}

fn ratio_to_pct(v: Option<f64>) -> Option<f32> {
    let r = v.filter(|x| x.is_finite())?;
    let pct = if r <= 1.0 { r * 100.0 } else { r };
    Some(pct.clamp(0.0, 100.0) as f32)
}

fn unit_ratio_to_pct(v: Option<f64>) -> Option<f32> {
    let u = v.filter(|x| x.is_finite())?;
    Some((u.clamp(0.0, 1.0) * 100.0) as f32)
}

fn extract_agy_3p_window(q: &Value) -> Option<(f64, Option<&Value>)> {
    let g3 = q.get("agyGroups")?.get("3p")?;
    [g3.get("fiveHour"), g3.get("weekly")]
        .into_iter()
        .flatten()
        .filter_map(|w| {
            let u = w.get("utilization")?.as_f64().filter(|v| v.is_finite())?;
            Some((u, w.get("reset")))
        })
        .max_by(|(ux, _), (uy, _)| ux.partial_cmp(uy).unwrap_or(std::cmp::Ordering::Equal))
}

pub fn suggest_next_account_name(pool: PoolKind, existing: &[AccountCardVm]) -> String {
    suggest_account_name_with_prefix(pool.pool_key(), existing)
}

/// First unused `<prefix>-<n>` name (e.g. a gateway preset id `openrouter` → `openrouter-2`
/// when `openrouter-1` already exists).
pub fn suggest_account_name_with_prefix(prefix: &str, existing: &[AccountCardVm]) -> String {
    for i in 1..=999 {
        let cand = format!("{prefix}-{i}");
        if !existing.iter().any(|a| a.name == cand) {
            return cand;
        }
    }
    format!("{prefix}-new")
}

// ── Snapshot fetching (live server + offline config fallback) ────────────

fn local_http_client(timeout_ms: u64) -> Option<reqwest::Client> {
    build_http_client(Some(Duration::from_millis(timeout_ms)), false).ok()
}

/// Persistent loopback HTTP client with keep-alive pooling and fast failure on closed ports.
fn shared_local_client() -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| build_http_client(Some(Duration::from_millis(350)), false).ok())
        .as_ref()
}

/// Persistent remote Tailscale HTTPS client that reuses TCP sockets and TLS sessions across ticks.
fn shared_remote_client() -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| build_http_client(Some(Duration::from_millis(2500)), false).ok())
        .as_ref()
}

fn pool_effective_port(config_path: &Path, cfg: &TeamProxyConfig) -> u16 {
    legacy_effective_port(
        read_server_state(config_path).as_ref(),
        cfg,
        &is_process_alive,
    )
}

/// The 2.0.40 port rule: a `.server.json` whose PID is alive names the port, else the config's.
fn legacy_effective_port(
    state: Option<&ServerStateFile>,
    cfg: &TeamProxyConfig,
    is_alive: &(dyn Fn(u32) -> bool + Sync),
) -> u16 {
    match state {
        Some(st) if st.pid > 0 && st.port > 0 && is_alive(st.pid) => st.port,
        _ => cfg.effective_port(),
    }
}

#[derive(Debug, Clone)]
struct PoolControlEndpoint {
    base_url: String,
    api_key: Option<String>,
    is_remote: bool,
}

/// What a local port proved before `proxy.apiKey` is attached to a request to it (#126/#127).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdentityCheck {
    /// No proof asked: there is no `proxy.apiKey` to protect.
    NotNeeded,
    /// The server proved it holds this config's `proxy.apiKey`.
    Proven,
    /// It answered the challenge, but not with this config's key (an older key, or a forgery).
    KeyMismatch,
    /// No valid answer (404, malformed, another run): the key is not sent.
    Unproven,
    /// Nothing answered on the port (closed, or no answer in time): the key is not sent.
    Unreachable,
    /// A pre-proof teamproxy server (its `/teamproxy/*` key refusal): running, but its identity
    /// cannot be checked, so the key is not sent.
    OlderServer,
}

/// The refusal a keyed pre-proof (2.0.40) server gives `/teamproxy/*` without the key.
fn is_older_teamproxy_refusal(body: &Value) -> bool {
    let error = body.get("error");
    error.and_then(|e| e.get("type")).and_then(Value::as_str) == Some("authentication_error")
        && error
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .is_some_and(|m| m.starts_with("The teamproxy surface needs"))
}

/// One resolution of a pool's local control target: done once per sync tick or action, never
/// cached across them.
#[derive(Debug, Clone)]
struct LocalControl {
    port: u16,
    endpoint: PoolControlEndpoint,
}

/// Challenge the server on `127.0.0.1:port` (`GET /teamproxy/identity`, no key) and check that
/// its answer proves `api_key` for this nonce and port — and, when `.server.json` names the run
/// (`expected_lifecycle`), that it is that run. One loopback request, no process spawn.
async fn prove_server_identity(
    client: Option<&reqwest::Client>,
    port: u16,
    api_key: &str,
    expected_lifecycle: Option<&str>,
) -> IdentityCheck {
    let Some(client) = client else {
        return IdentityCheck::Unproven;
    };
    let nonce = new_identity_nonce();
    let url = format!("http://127.0.0.1:{port}{IDENTITY_PATH}?nonce={nonce}");
    let body = match client.get(url).send().await {
        Ok(resp) if resp.status().is_success() => resp.json::<Value>().await.ok(),
        Ok(resp) if resp.status() == reqwest::StatusCode::UNAUTHORIZED => {
            let refusal = resp.json::<Value>().await.ok();
            if refusal.as_ref().is_some_and(is_older_teamproxy_refusal) {
                return IdentityCheck::OlderServer;
            }
            None
        }
        Ok(_) => None,
        Err(_) => return IdentityCheck::Unreachable,
    };
    // A teamproxy answer: a non-empty lifecycle id and a 32-byte hex proof. Anything else is not
    // a teamproxy server, so a failed check is only "another key" for that shape.
    let answer = body
        .as_ref()
        .and_then(|b| Some((b.get("lifecycleId")?.as_str()?, b.get("proof")?.as_str()?)))
        .filter(|(lifecycle_id, proof)| {
            !lifecycle_id.is_empty()
                && proof.len() == 64
                && proof.bytes().all(|c| c.is_ascii_hexdigit())
        });
    let Some((lifecycle_id, proof)) = answer else {
        return IdentityCheck::Unproven;
    };
    if !verify_identity_proof(api_key, &nonce, lifecycle_id, port, proof) {
        return IdentityCheck::KeyMismatch;
    }
    // Our key, but not the run `.server.json` advertises: not the server the state names.
    if expected_lifecycle.is_some_and(|expected| expected != lifecycle_id) {
        return IdentityCheck::Unproven;
    }
    IdentityCheck::Proven
}

/// The local control target of a pool and whether it may carry `proxy.apiKey`.
///
/// - remote-client pool, or no `proxy.apiKey`: unchanged 2.0.40 resolution (nothing to protect);
/// - `.server.json` advertising `identityProof`: never the PID rule. Its port, key only after a
///   valid proof from the run it names — a 404 or a wrong answer keeps the key back; only when
///   nothing listens there any more (the run is gone) or it names no port does it count as absent;
/// - `.server.json` without it (2.0.40 server) whose PID is alive: 2.0.40 rule, no extra cost;
/// - no live `.server.json`: the config port, key only after a valid proof (#127).
///
/// `is_alive` is consulted only on the 2.0.40 paths; the proof path spawns no process.
async fn resolve_local_control_with(
    client: Option<&reqwest::Client>,
    config_path: &Path,
    cfg: &TeamProxyConfig,
    is_alive: &(dyn Fn(u32) -> bool + Sync),
) -> LocalControl {
    let state = read_server_state(config_path);
    let api_key = cfg.proxy.api_key.as_deref().filter(|k| !k.is_empty());
    let Some(api_key) = api_key.filter(|_| !pool_endpoint_for_port(cfg, 0).is_remote) else {
        let port = legacy_effective_port(state.as_ref(), cfg, is_alive);
        return LocalControl {
            port,
            endpoint: pool_endpoint_for_port(cfg, port),
        };
    };
    let cfg_port = cfg.effective_port();
    match &state {
        Some(st) if st.identity_proof.is_some() => {
            if st.port > 0 {
                let expected = st.lifecycle_id.as_deref();
                let check = prove_server_identity(client, st.port, api_key, expected).await;
                if check != IdentityCheck::Unreachable || st.port == cfg_port {
                    return local_control(cfg, st.port, check);
                }
            }
        }
        Some(st) if st.pid > 0 && st.port > 0 && is_alive(st.pid) => {
            return local_control(cfg, st.port, IdentityCheck::NotNeeded);
        }
        _ => {}
    }
    let check = prove_server_identity(client, cfg_port, api_key, None).await;
    local_control(cfg, cfg_port, check)
}

/// The local control target on `port` — the only place `proxy.apiKey` is attached: when
/// `identity` is [`IdentityCheck::Proven`], or [`IdentityCheck::NotNeeded`] on the 2.0.40
/// PID-alive rule.
fn local_control(cfg: &TeamProxyConfig, port: u16, identity: IdentityCheck) -> LocalControl {
    let mut endpoint = pool_endpoint_for_port(cfg, port);
    if matches!(identity, IdentityCheck::Proven | IdentityCheck::NotNeeded) {
        endpoint.api_key = cfg.proxy.api_key.clone().filter(|k| !k.is_empty());
    }
    LocalControl { port, endpoint }
}

async fn resolve_local_control(
    client: Option<&reqwest::Client>,
    config_path: &Path,
    cfg: &TeamProxyConfig,
) -> LocalControl {
    resolve_local_control_with(client, config_path, cfg, &is_process_alive).await
}

/// Control endpoint for a one-off action (account/BYOK controls).
async fn resolve_pool_endpoint(config_path: &Path, cfg: &TeamProxyConfig) -> PoolControlEndpoint {
    let client = local_http_client(2000);
    resolve_local_control(client.as_ref(), config_path, cfg)
        .await
        .endpoint
}

/// `server_start` when `port` is taken without a verified `.server.json`: a pool server answers
/// its status, anything else is a foreign process the new server could not bind next to. The
/// key goes along only after the port proved it holds it (#127).
async fn describe_port_taken(
    pool: PoolKind,
    port: u16,
    cfg: &TeamProxyConfig,
) -> Result<String, String> {
    let client = local_http_client(600);
    let api_key = cfg.proxy.api_key.clone().filter(|k| !k.is_empty());
    let identity = match api_key.as_deref() {
        Some(key) => prove_server_identity(client.as_ref(), port, key, None).await,
        None => IdentityCheck::NotNeeded,
    };
    let local_ep = PoolControlEndpoint {
        base_url: format!("http://127.0.0.1:{port}"),
        api_key: api_key.filter(|_| identity == IdentityCheck::Proven),
        is_remote: false,
    };
    let answers = match client {
        Some(client) => probe_pool_live(&client, &local_ep, false).await.is_some(),
        None => false,
    };
    port_taken_outcome(pool, port, identity, answers)
}

/// `server_start` outcome when the local port is open without a verified `.server.json`.
fn port_taken_outcome(
    pool: PoolKind,
    port: u16,
    identity: IdentityCheck,
    answers: bool,
) -> Result<String, String> {
    let label = pool_display_label(pool);
    if identity == IdentityCheck::KeyMismatch {
        return Err(format!(
            "포트 {port}의 서버가 이 설정의 프록시 키(proxy.apiKey)를 가진 {label} 서버가 아닙니다 — 키를 바꿨다면 그 서버를 재시작하세요."
        ));
    }
    if identity == IdentityCheck::OlderServer {
        return Ok(format!(
            "포트 {port}에서 신원을 확인할 수 없는 이전 판 teamproxy {label} 서버가 실행 중입니다 — 키는 보내지 않았고, 그 서버가 새 판으로 바뀌면 다시 연결됩니다."
        ));
    }
    if answers {
        Ok(format!(
            "{label} 서버가 이미 포트 {port}에서 실행 중입니다."
        ))
    } else {
        Err(format!(
            "포트 {port}를 다른 프로세스가 쓰고 있어 {label} 서버를 시작할 수 없습니다."
        ))
    }
}

/// Control endpoint for `port`: a remote-client pool's URL and token, or the local port with no
/// key — `proxy.apiKey` is attached only by [`local_control`] after the identity check.
fn pool_endpoint_for_port(cfg: &TeamProxyConfig, port: u16) -> PoolControlEndpoint {
    if let Some(ref client) = cfg.client {
        let url = client.url.trim().trim_end_matches('/');
        if !url.is_empty() {
            return PoolControlEndpoint {
                base_url: url.to_string(),
                api_key: (!client.token.is_empty()).then(|| client.token.clone()),
                is_remote: true,
            };
        }
    }
    PoolControlEndpoint {
        base_url: format!("http://127.0.0.1:{port}"),
        api_key: None,
        is_remote: false,
    }
}

/// The local server's `/teamclaude/status` with account identity (id/name).
async fn fetch_teamclaude_status(
    client: &reqwest::Client,
    endpoint: &PoolControlEndpoint,
) -> Option<Value> {
    let tc_url = format!("{}/teamclaude/status", endpoint.base_url);
    let resp = apply_control_auth(client.get(&tc_url), endpoint.api_key.as_deref())
        .header("x-teamcodex-status-identity", "1")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

async fn probe_pool_live(
    client: &reqwest::Client,
    endpoint: &PoolControlEndpoint,
    detailed: bool,
) -> Option<(Value, Option<Value>)> {
    let tp_url = format!("{}/teamproxy/status", endpoint.base_url);
    if detailed && !endpoint.is_remote {
        let tp_fut = apply_control_auth(client.get(&tp_url), endpoint.api_key.as_deref()).send();
        let (tp_res, tc_json) = tokio::join!(tp_fut, fetch_teamclaude_status(client, endpoint));
        let tp_resp = tp_res.ok()?;
        if !tp_resp.status().is_success() {
            return None;
        }
        let tp_json: Value = tp_resp.json().await.ok()?;
        return Some((tp_json, tc_json));
    }

    let resp = apply_control_auth(client.get(&tp_url), endpoint.api_key.as_deref())
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let tp_json: Value = resp.json().await.ok()?;
    Some((tp_json, None))
}

fn build_accounts_from_live(
    pool: PoolKind,
    tp_json: &Value,
    tc_json: Option<&Value>,
    cfg: &TeamProxyConfig,
    now: i64,
) -> (Vec<AccountCardVm>, Option<String>, Option<String>, usize, u64) {
    let manual = extract_manual_account_name(tp_json.get("manualAccount"))
        .or_else(|| extract_manual_account_name(tc_json.and_then(|v| v.get("manualAccount"))));
    let manual_id = extract_manual_account_id(tp_json.get("manualAccount"))
        .or_else(|| extract_manual_account_id(tc_json.and_then(|v| v.get("manualAccount"))));
    let mut active_name: Option<String> = tc_json
        .and_then(|v| v.get("currentAccount"))
        .and_then(|v| v.as_str())
        .map(str::to_string);

    // Build lookup maps from `/teamclaude/status` and local config, prioritizing stable `id`
    // over `name` so renames never drop metadata during transient sync windows.
    let mut tc_by_id: HashMap<String, &Value> = HashMap::new();
    let mut tc_by_name: HashMap<String, &Value> = HashMap::new();
    if let Some(arr) = tc_json
        .and_then(|v| v.get("accounts"))
        .and_then(|v| v.as_array())
    {
        for a in arr {
            if let Some(id) = a
                .get("id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                tc_by_id.insert(id.to_string(), a);
            }
            if let Some(name) = a.get("name").and_then(|v| v.as_str()) {
                tc_by_name.insert(name.to_string(), a);
            }
        }
    }
    let cfg_by_id: HashMap<&str, &AccountConfig> = cfg
        .accounts
        .iter()
        .filter_map(|a| {
            let id = a.id.trim();
            (!id.is_empty()).then_some((id, a))
        })
        .collect();
    let cfg_by_name: HashMap<String, &AccountConfig> =
        cfg.accounts.iter().map(|a| (a.name.clone(), a)).collect();

    let raw_accounts = tp_json
        .get("accounts")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let (_, mut usages) = live_account_usages(tp_json, tc_json);

    let mut usable_count = 0usize;
    let mut total_reqs = 0u64;
    let mut cards = Vec::with_capacity(raw_accounts.len());

    for (idx, a) in raw_accounts.iter().enumerate() {
        let n = a.get("n").and_then(|v| v.as_u64()).unwrap_or((idx + 1) as u64) as usize;
        let name = a
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let tp_id = a
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let tc_acct = tp_id
            .and_then(|id| tc_by_id.get(id).copied())
            .or_else(|| tc_by_name.get(&name).copied());
        let cfg_acct = tp_id
            .and_then(|id| cfg_by_id.get(id).copied())
            .or_else(|| {
                tc_acct
                    .and_then(|v| v.get("id").and_then(|i| i.as_str()))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .and_then(|id| cfg_by_id.get(id).copied())
            })
            .or_else(|| cfg_by_name.get(&name).copied());
        let id = tp_id
            .map(str::to_string)
            .or_else(|| {
                tc_acct
                    .and_then(|v| v.get("id").and_then(|i| i.as_str()))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .or_else(|| {
                cfg_acct
                    .map(|c| c.id.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_default();

        let is_active = a.get("active").and_then(|v| v.as_bool()).unwrap_or(false);
        if is_active && active_name.is_none() {
            active_name = Some(name.clone());
        }
        let is_manual = match (manual_id.as_deref(), id.as_str()) {
            (Some(mid), acct_id) if !acct_id.is_empty() => acct_id == mid,
            _ => manual.as_deref() == Some(name.as_str()),
        };
        let enabled = a.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
        let usable = a.get("usable").and_then(|v| v.as_bool()).unwrap_or(false);
        if usable {
            usable_count += 1;
        }
        let state = a
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or(if enabled { "ready" } else { "disabled" })
            .to_string();
        let order = a.get("order").and_then(|v| v.as_u64()).map(|v| v as usize);
        let priority = a.get("priority").and_then(|v| v.as_i64());

        let inflight = tc_acct
            .and_then(|v| v.get("inflight"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        total_reqs += inflight;

        // `errorReason` is the server contract on both `/teamproxy/status` (local and remote)
        // and `/teamclaude/status`; the bare `error` key is only a legacy fallback.
        let error_reason = live_error_reason(a).or_else(|| tc_acct.and_then(live_error_reason));
        let (error_message, needs_reauth) = match error_reason.map(error_view) {
            Some((msg, reauth)) => (Some(msg), reauth),
            None => (None, false),
        };
        let quota_stale = a
            .get("stale")
            .and_then(|v| v.as_bool())
            .or_else(|| tc_acct.and_then(|v| v.get("quotaStale")).and_then(|v| v.as_bool()))
            .unwrap_or(false);
        let subscription_end = a
            .get("end")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let email_raw = cfg_acct
            .and_then(|c| c.email.as_deref())
            .or_else(|| tc_acct.and_then(|v| v.get("email")).and_then(|v| v.as_str()));
        let email_masked = mask_email(email_raw).unwrap_or_default();

        let plan = a
            .get("tag")
            .and_then(|v| v.as_str())
            .or_else(|| cfg_acct.and_then(|c| c.plan_type.as_deref()))
            .or_else(|| cfg_acct.and_then(|c| c.tier_id.as_deref()))
            .unwrap_or("")
            .to_string();

        let mut gauges = Vec::new();
        let mut session_reset_ms = None;
        let mut weekly_reset_ms = None;

        let gateway_preset = a
            .get("gatewayPreset")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| cfg_acct.and_then(|c| c.gateway_preset.clone()));
        let base_url = a
            .get("baseUrl")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| cfg_acct.and_then(|c| c.base_url.clone()));
        let default_model = a
            .get("defaultModel")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| cfg_acct.and_then(|c| c.default_model.clone()));

        if pool == PoolKind::Gateway {
            let gc = a
                .get("gatewayCredit")
                .filter(|v| !v.is_null())
                .or_else(|| {
                    tc_acct
                        .and_then(|v| v.get("quota"))
                        .and_then(|q| q.get("gatewayCredit"))
                        .filter(|v| !v.is_null())
                });
            if let Some(c) = gc {
                gauges.push(gateway_credit_gauge(c));
            } else {
                gauges.push(GaugeVm {
                    label: "게이트웨이 상태".to_string(),
                    percent: None,
                    reset_text: String::new(),
                    note: Some(if gateway_preset.as_deref() == Some("openrouter") {
                        "새로고침(Reload) 시 OpenRouter 잔액 조회".to_string()
                    } else {
                        "API 키 라우팅 준비됨".to_string()
                    }),
                });
            }
        } else {
            let tc_quota = tc_acct.and_then(|v| v.get("quota"));
            let primary_label = primary_gauge_label(pool);
            let no_window = a.get("fiveHourWindow").and_then(|v| v.as_bool()) == Some(false);
            if let Some(ses) = a.get("session").filter(|v| !v.is_null() && !no_window) {
                let pct = unit_ratio_to_pct(
                    tc_quota
                        .and_then(|q| q.get("unified5h"))
                        .and_then(|v| v.as_f64()),
                )
                .or_else(|| gauge_pct_from_value(ses.get("pct")));
                let r_val = extract_reset_val(ses);
                session_reset_ms = parse_reset_ms(r_val);
                let reset_text = format_reset_remaining(r_val, now);
                gauges.push(GaugeVm {
                    label: primary_label.to_string(),
                    percent: pct,
                    reset_text,
                    note: None,
                });
            } else if pool != PoolKind::Anthropic {
                // A Claude account without a live 5h reading has no 5h window: no row.
                gauges.push(GaugeVm {
                    label: primary_label.to_string(),
                    percent: None,
                    reset_text: String::new(),
                    note: Some("측정 대기".to_string()),
                });
            }

            if let Some(wk) = a.get("weekly").filter(|v| !v.is_null()) {
                let pct = unit_ratio_to_pct(
                    tc_quota
                        .and_then(|q| q.get("unified7d"))
                        .and_then(|v| v.as_f64()),
                )
                .or_else(|| gauge_pct_from_value(wk.get("pct")));
                let r_val = extract_reset_val(wk);
                weekly_reset_ms = parse_reset_ms(r_val);
                let reset_text = format_reset_remaining(r_val, now);
                gauges.push(GaugeVm {
                    label: "주간(Wk)".to_string(),
                    percent: pct,
                    reset_text,
                    note: None,
                });
            } else if !matches!(pool, PoolKind::Grok | PoolKind::Cursor) {
                gauges.push(GaugeVm {
                    label: "주간(Wk)".to_string(),
                    percent: None,
                    reset_text: String::new(),
                    note: Some("측정 대기".to_string()),
                });
            }

            if let Some(fbl) = a.get("fable").filter(|v| !v.is_null()) {
                let pct = unit_ratio_to_pct(
                    tc_quota
                        .and_then(|q| q.get("modelWeekly"))
                        .and_then(|mw| mw.get("7d_oi"))
                        .and_then(|w| w.get("utilization"))
                        .and_then(|v| v.as_f64()),
                )
                .or_else(|| gauge_pct_from_value(fbl.get("pct")));
                gauges.push(GaugeVm {
                    label: "모델 주간(Fbl)".to_string(),
                    percent: pct,
                    reset_text: format_reset_remaining(extract_reset_val(fbl), now),
                    note: None,
                });
            }
            if let Some(tp3) = a.get("thirdParty").filter(|v| !v.is_null()) {
                let pct = tc_quota
                    .and_then(extract_agy_3p_window)
                    .and_then(|(u, _)| unit_ratio_to_pct(Some(u)))
                    .or_else(|| gauge_pct_from_value(tp3.get("pct")));
                gauges.push(GaugeVm {
                    label: "3P 그룹(3p)".to_string(),
                    percent: pct,
                    reset_text: format_reset_remaining(extract_reset_val(tp3), now),
                    note: None,
                });
            }
        }

        let reset_credits = tc_acct
            .and_then(|v| v.get("quota"))
            .and_then(|q| q.get("codexResetCredits"))
            .and_then(|v| v.as_u64());

        let status_label = status_code_to_korean(&state, is_manual, is_active).to_string();
        let can_reauth = cfg_acct
            .map(|c| c.account_type != "apikey" && c.account_type != "api_key")
            .unwrap_or(pool != PoolKind::Gateway);

        cards.push(AccountCardVm {
            n,
            id,
            name,
            plan,
            email_masked,
            status_code: state,
            status_label,
            order,
            priority,
            enabled,
            usable,
            is_active,
            is_manual,
            active_requests: inflight,
            error_message,
            needs_reauth,
            quota_stale,
            subscription_end,
            gauges,
            weekly_reset_ms,
            session_reset_ms,
            reset_credits,
            gateway_preset,
            base_url,
            default_model,
            can_reauth,
            usage: usages.get_mut(idx).and_then(Option::take),
        });
    }

    // Remote pools have no `/teamclaude/status` detail, so per-account inflight is unknown there;
    // the pool-wide `requests.active` counter from `/teamproxy/status` is the truth in that case.
    if tc_json.is_none() {
        if let Some(active) = tp_json
            .get("requests")
            .and_then(|r| r.get("active"))
            .and_then(|v| v.as_u64())
        {
            total_reqs = active;
        }
    }

    sort_account_cards(&mut cards, now);
    (cards, active_name, manual, usable_count, total_reqs)
}

/// One `accounts[].usage` object → `UsageVm`. Not an object, or an object without a single
/// valid (u64) counter, is `None` (미확인 — never "0 사용"). Beside a valid counter an invalid
/// one (missing, `null`, negative, fractional, text) reads 0, like core's `null_default`.
fn parse_usage_vm(v: Option<&Value>, origin: UsageOrigin) -> Option<UsageVm> {
    let u = v?.as_object()?;
    let [requests, input, output] =
        ["totalRequests", "totalInputTokens", "totalOutputTokens"].map(|k| u.get(k).and_then(Value::as_u64));
    if requests.is_none() && input.is_none() && output.is_none() {
        return None;
    }
    Some(UsageVm {
        requests: requests.unwrap_or(0),
        input_tokens: input.unwrap_or(0),
        output_tokens: output.unwrap_or(0),
        last_used: u
            .get("lastUsed")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        origin,
    })
}

/// The entry of `accounts` that is the same account as (`id`, `name`). The stable id wins, and
/// two different ids never match by name — a removed account's name can be reused by a new one.
fn find_same_account<'a>(accounts: &'a [Value], id: &str, name: &str) -> Option<&'a Value> {
    fn id_of(a: &Value) -> Option<&str> {
        a.get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    let id = id.trim();
    if !id.is_empty() {
        if let Some(a) = accounts.iter().find(|a| id_of(a) == Some(id)) {
            return Some(a);
        }
    }
    accounts.iter().find(|a| {
        !name.is_empty()
            && a.get("name").and_then(Value::as_str) == Some(name)
            && (id.is_empty() || id_of(a).is_none())
    })
}

/// A `/teamproxy/status` answer from a server that reports usage (every account carries the
/// `usage` key; with no accounts there is nothing to fill in either).
fn status_carries_usage(tp_json: &Value) -> bool {
    let accounts = tp_json.get("accounts").and_then(Value::as_array);
    accounts.is_none_or(|a| a.is_empty() || a.iter().any(|x| x.get("usage").is_some()))
}

/// Per-account usage of one live answer, index-aligned with `tp_json.accounts`. The pool
/// summary and the account rows are both built from this, so selecting a pool never changes
/// its numbers. An older local server (no `usage` in `/teamproxy/status`) is filled from the
/// same server's `/teamclaude/status` when the caller fetched it.
fn live_account_usages(tp_json: &Value, tc_json: Option<&Value>) -> (UsageSource, Vec<Option<UsageVm>>) {
    let accounts = tp_json
        .get("accounts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if status_carries_usage(tp_json) {
        let usages = accounts
            .iter()
            .map(|a| parse_usage_vm(a.get("usage"), UsageOrigin::Live))
            .collect();
        return (UsageSource::Live, usages);
    }
    let tc_accounts = tc_json
        .and_then(|v| v.get("accounts"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let usages: Vec<Option<UsageVm>> = accounts
        .iter()
        .map(|a| {
            let s = |k: &str| a.get(k).and_then(Value::as_str).unwrap_or("");
            find_same_account(tc_accounts, s("id"), s("name"))
                .and_then(|t| parse_usage_vm(t.get("usage"), UsageOrigin::LegacyStatus))
        })
        .collect();
    let source = if usages.iter().any(Option::is_some) {
        UsageSource::Live
    } else {
        UsageSource::OldServer
    };
    (source, usages)
}

/// Pool totals from `(account id, usage)` pairs: an id seen twice counts once, sums saturate,
/// and live and saved numbers are never mixed (each call gets one source).
fn summarize_usage<'a>(
    source: UsageSource,
    accounts: impl IntoIterator<Item = (&'a str, Option<&'a UsageVm>)>,
) -> PoolUsageSummary {
    let mut out = PoolUsageSummary {
        source,
        ..Default::default()
    };
    let mut seen = std::collections::HashSet::new();
    for (id, usage) in accounts {
        let id = id.trim();
        if !id.is_empty() && !seen.insert(id) {
            continue;
        }
        out.accounts_total += 1;
        let Some(u) = usage else { continue };
        out.accounts_reported += 1;
        out.accounts_tokens_unreported += usize::from(u.tokens_unreported());
        out.requests = out.requests.saturating_add(u.requests);
        out.input_tokens = out.input_tokens.saturating_add(u.input_tokens);
        out.output_tokens = out.output_tokens.saturating_add(u.output_tokens);
        out.last_used = later_iso(out.last_used.take(), u.last_used.clone());
    }
    out
}

/// The later of two ISO-8601 instants (mixed precision / offsets compare as time); text order
/// only when one does not parse.
fn later_iso(a: Option<String>, b: Option<String>) -> Option<String> {
    let at = |s: &str| chrono::DateTime::parse_from_rfc3339(s).ok();
    match (a, b) {
        (Some(x), Some(y)) => Some(match (at(&x), at(&y)) {
            (Some(tx), Some(ty)) => if ty > tx { y } else { x },
            _ => x.max(y),
        }),
        (x, y) => x.or(y),
    }
}

fn live_usage_summary(tp_json: &Value, tc_json: Option<&Value>) -> PoolUsageSummary {
    let (source, usages) = live_account_usages(tp_json, tc_json);
    let empty = Vec::new();
    let accounts = tp_json.get("accounts").and_then(Value::as_array).unwrap_or(&empty);
    summarize_usage(
        source,
        accounts.iter().zip(&usages).map(|(a, u)| {
            (a.get("id").and_then(Value::as_str).unwrap_or(""), u.as_ref())
        }),
    )
}

/// A stopped pool's totals from the rows `build_accounts_from_offline_config` built. An
/// unreachable remote client pool reports nothing — not even an account count, since the local
/// config's accounts are not the remote's.
fn offline_usage_summary(cfg: &TeamProxyConfig, cards: &[AccountCardVm]) -> PoolUsageSummary {
    if pool_endpoint_for_port(cfg, 0).is_remote {
        return PoolUsageSummary {
            source: UsageSource::RemoteOffline,
            ..Default::default()
        };
    }
    let source = if cards.iter().any(|c| c.usage.is_some()) {
        UsageSource::Saved
    } else {
        UsageSource::NoSaved
    };
    summarize_usage(source, cards.iter().map(|c| (c.id.as_str(), c.usage.as_ref())))
}

fn live_error_reason(account: &Value) -> Option<&str> {
    account
        .get("errorReason")
        .or_else(|| account.get("error"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Gauge for a Gateway `gatewayCredit` block (live status or offline `.quota.json`). When the
/// provider omits `utilization` / `usage` they are derived from `limit - limitRemaining`, the
/// same rule the account manager uses for the threshold.
fn gateway_credit_gauge(c: &Value) -> GaugeVm {
    let num = |k: &str| c.get(k).and_then(|v| v.as_f64()).filter(|v| v.is_finite());
    let limit = num("limit");
    let rem = num("limitRemaining");
    let usage = num("usage").or_else(|| match (limit, rem) {
        (Some(l), Some(r)) => Some((l - r).max(0.0)),
        _ => None,
    });
    let pct = ratio_to_pct(num("utilization")).or_else(|| match (limit, rem) {
        (Some(l), Some(r)) if l > 0.0 => unit_ratio_to_pct(Some(1.0 - r / l)),
        _ => None,
    });
    let summary = match (usage, limit, rem) {
        (Some(u), Some(l), Some(r)) => format!("사용 ${u:.2} / 한도 ${l:.2} (잔여 ${r:.2})"),
        (Some(u), Some(l), None) => format!("사용 ${u:.2} / 한도 ${l:.2}"),
        (Some(u), None, _) => format!("누적 사용 ${u:.2} (한도 무제한)"),
        _ => "잔액 정보 확인됨".to_string(),
    };
    GaugeVm {
        label: primary_gauge_label(PoolKind::Gateway).to_string(),
        percent: pct,
        reset_text: summary.clone(),
        note: pct.is_none().then_some(summary),
    }
}

struct CachedQuotaEntry {
    quota: Option<Value>,
    rate_limited_until_ms: Option<i64>,
}

fn parse_cached_quota_entry(val: &Value) -> CachedQuotaEntry {
    let rate_limited_until_ms = parse_reset_ms(val.get("rateLimitedUntil"));
    let quota = match val.get("quota") {
        Some(q) if q.is_object() => Some(q.clone()),
        _ if val.is_object() => Some(val.clone()),
        _ => None,
    };
    CachedQuotaEntry {
        quota,
        rate_limited_until_ms,
    }
}

fn parse_quota_cache_map(raw: &Value) -> HashMap<String, CachedQuotaEntry> {
    let mut map = HashMap::new();
    let Some(accounts) = raw.get("accounts") else {
        return map;
    };
    if let Some(arr) = accounts.as_array() {
        for item in arr {
            if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                map.insert(name.to_string(), parse_cached_quota_entry(item));
            }
        }
    } else if let Some(obj) = accounts.as_object() {
        for (name, item) in obj {
            map.insert(name.clone(), parse_cached_quota_entry(item));
        }
    }
    map
}

fn is_window_live(reset_val: Option<&Value>, now: i64) -> bool {
    !parse_reset_ms(reset_val).is_some_and(|r| now >= r)
}

fn is_window_over_threshold(
    util: Option<f64>,
    reset_val: Option<&Value>,
    threshold: f64,
    now: i64,
) -> bool {
    util.is_some_and(|u| u.is_finite() && u >= threshold) && is_window_live(reset_val, now)
}

fn is_offline_account_limited(
    pool: PoolKind,
    entry: Option<&CachedQuotaEntry>,
    threshold: f64,
    now: i64,
) -> bool {
    let Some(entry) = entry else {
        return false;
    };
    if entry.rate_limited_until_ms.is_some_and(|until| until > now) {
        return true;
    }
    let Some(q) = entry.quota.as_ref() else {
        return false;
    };
    match pool {
        PoolKind::Grok | PoolKind::Cursor => false,
        PoolKind::Agy => {
            if let Some(gemini) = q
                .get("agyGroups")
                .and_then(|g| g.get("gemini"))
                .filter(|v| v.is_object())
            {
                if parse_reset_ms(gemini.get("blockedUntil")).is_some_and(|until| until > now) {
                    return true;
                }
                let fh_over = gemini.get("fiveHour").is_some_and(|w| {
                    is_window_over_threshold(
                        w.get("utilization").and_then(|v| v.as_f64()),
                        w.get("reset"),
                        threshold,
                        now,
                    )
                });
                let wk_over = gemini.get("weekly").is_some_and(|w| {
                    is_window_over_threshold(
                        w.get("utilization").and_then(|v| v.as_f64()),
                        w.get("reset"),
                        threshold,
                        now,
                    )
                });
                fh_over || wk_over
            } else {
                is_window_over_threshold(
                    q.get("unified5h").and_then(|v| v.as_f64()),
                    q.get("unified5hReset"),
                    threshold,
                    now,
                ) || is_window_over_threshold(
                    q.get("unified7d").and_then(|v| v.as_f64()),
                    q.get("unified7dReset"),
                    threshold,
                    now,
                )
            }
        }
        _ => {
            let sws = q.get("sessionWindowStated").and_then(|v| v.as_bool());
            let ses_over = sws != Some(false)
                && is_window_over_threshold(
                    q.get("unified5h").and_then(|v| v.as_f64()),
                    q.get("unified5hReset"),
                    threshold,
                    now,
                );
            let wk_over = is_window_over_threshold(
                q.get("unified7d").and_then(|v| v.as_f64()),
                q.get("unified7dReset"),
                threshold,
                now,
            );
            let tok_over = match (
                q.get("tokensLimit").and_then(|v| v.as_i64()),
                q.get("tokensRemaining").and_then(|v| v.as_i64()),
            ) {
                (Some(lim), Some(rem)) if lim > 0 => is_window_over_threshold(
                    Some(1.0 - rem as f64 / lim as f64),
                    q.get("tokensReset").or_else(|| q.get("resetsAt")),
                    threshold,
                    now,
                ),
                _ => false,
            };
            let req_over = match (
                q.get("requestsLimit").and_then(|v| v.as_i64()),
                q.get("requestsRemaining").and_then(|v| v.as_i64()),
            ) {
                (Some(lim), Some(rem)) if lim > 0 => is_window_over_threshold(
                    Some(1.0 - rem as f64 / lim as f64),
                    q.get("requestsReset").or_else(|| q.get("resetsAt")),
                    threshold,
                    now,
                ),
                _ => false,
            };
            ses_over || wk_over || tok_over || req_over
        }
    }
}

fn build_accounts_from_offline_config(
    pool: PoolKind,
    config_path: &Path,
    cfg: &TeamProxyConfig,
    now: i64,
) -> (Vec<AccountCardVm>, usize) {
    let quota_raw: Option<Value> = std::fs::read_to_string(get_quota_cache_path(config_path))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let quota_cache: HashMap<String, CachedQuotaEntry> =
        quota_raw.as_ref().map(parse_quota_cache_map).unwrap_or_default();
    // Saved usage is matched by stable id (the quota lookup above stays name-keyed). A remote
    // client pool's local snapshot is not the remote's usage, so it gets none.
    let saved_usage_accounts: &[Value] = if pool_endpoint_for_port(cfg, 0).is_remote {
        &[]
    } else {
        quota_raw
            .as_ref()
            .and_then(|v| v.get("accounts"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    };

    let threshold = cfg.effective_switch_threshold();
    let mut usable_count = 0usize;
    let mut cards: Vec<AccountCardVm> = cfg
        .accounts
        .iter()
        .enumerate()
        .map(|(idx, acct)| {
            let enabled = acct.enabled.unwrap_or(true);
            let entry = quota_cache.get(&acct.name);
            let q = entry.and_then(|e| e.quota.as_ref());
            let subscription_reason = enabled
                .then(|| offline_subscription_error_reason(pool, acct))
                .flatten();
            let limited = enabled
                && subscription_reason.is_none()
                && is_offline_account_limited(pool, entry, threshold, now);
            let usable = enabled && subscription_reason.is_none() && !limited;
            if usable {
                usable_count += 1;
            }
            let email_masked = mask_email(acct.email.as_deref()).unwrap_or_default();
            let plan = acct
                .plan_type
                .clone()
                .or_else(|| acct.tier_id.clone())
                .unwrap_or_default();
            let mut gauges = Vec::new();
            let mut session_reset_ms = None;
            let mut weekly_reset_ms = None;
            let gateway_credit = (pool == PoolKind::Gateway)
                .then(|| q.and_then(|v| v.get("gatewayCredit")).filter(|v| v.is_object()))
                .flatten();
            if pool == PoolKind::Gateway {
                gauges.push(match gateway_credit {
                    Some(c) => gateway_credit_gauge(c),
                    None => GaugeVm {
                        label: "게이트웨이 상태".to_string(),
                        percent: None,
                        reset_text: String::new(),
                        note: Some("서버 중지됨".to_string()),
                    },
                });
            } else {
                let agy_gemini = (pool == PoolKind::Agy)
                    .then(|| q.and_then(|v| v.get("agyGroups")).and_then(|g| g.get("gemini")))
                    .flatten();
                // Cursor keeps its included-usage reading in `cursorUsage` (the server mirrors it
                // into `unified5h`; an older cache may only have the former).
                let cursor_usage = (pool == PoolKind::Cursor)
                    .then(|| q.and_then(|v| v.get("cursorUsage")).filter(|v| v.is_object()))
                    .flatten();
                if pool != PoolKind::Anthropic || q.is_some_and(|v| claude_session_window(v, now)) {
                    let u5 = q
                        .and_then(|v| v.get("unified5h"))
                        .and_then(|v| v.as_f64())
                        .or_else(|| {
                            agy_gemini
                                .and_then(|gm| gm.get("fiveHour"))
                                .and_then(|w| w.get("utilization"))
                                .and_then(|v| v.as_f64())
                        })
                        .or_else(|| {
                            cursor_usage
                                .and_then(|cu| cu.get("utilization"))
                                .and_then(|v| v.as_f64())
                        });
                    let pct = unit_ratio_to_pct(u5);
                    let r_val = q
                        .and_then(|v| v.get("unified5hReset"))
                        .filter(|v| !v.is_null())
                        .or_else(|| {
                            agy_gemini
                                .and_then(|gm| gm.get("fiveHour"))
                                .and_then(|w| w.get("reset"))
                                .filter(|v| !v.is_null())
                        })
                        .or_else(|| cursor_usage.and_then(|cu| cu.get("cycleEnd")).filter(|v| !v.is_null()));
                    session_reset_ms = parse_reset_ms(r_val);
                    let reset_text = format_reset_remaining(r_val, now);
                    gauges.push(GaugeVm {
                        label: primary_gauge_label(pool).to_string(),
                        percent: pct,
                        reset_text,
                        note: if pct.is_none() {
                            Some("서버 중지됨".to_string())
                        } else {
                            None
                        },
                    });
                }
                if !matches!(pool, PoolKind::Grok | PoolKind::Cursor) {
                    let u7 = q
                        .and_then(|v| v.get("unified7d"))
                        .and_then(|v| v.as_f64())
                        .or_else(|| {
                            agy_gemini
                                .and_then(|gm| gm.get("weekly"))
                                .and_then(|w| w.get("utilization"))
                                .and_then(|v| v.as_f64())
                        });
                    let pct = unit_ratio_to_pct(u7);
                    let r_val = q
                        .and_then(|v| v.get("unified7dReset"))
                        .filter(|v| !v.is_null())
                        .or_else(|| {
                            agy_gemini
                                .and_then(|gm| gm.get("weekly"))
                                .and_then(|w| w.get("reset"))
                                .filter(|v| !v.is_null())
                        });
                    weekly_reset_ms = parse_reset_ms(r_val);
                    let reset_text = format_reset_remaining(r_val, now);
                    gauges.push(GaugeVm {
                        label: "주간(Wk)".to_string(),
                        percent: pct,
                        reset_text,
                        note: if pct.is_none() {
                            Some("서버 중지됨".to_string())
                        } else {
                            None
                        },
                    });
                }
                if pool == PoolKind::Agy {
                    if let Some((u3p, r3p)) = q.and_then(extract_agy_3p_window) {
                        if let Some(pct) = unit_ratio_to_pct(Some(u3p)) {
                            gauges.push(GaugeVm {
                                label: "3P 그룹(3p)".to_string(),
                                percent: Some(pct),
                                reset_text: format_reset_remaining(r3p, now),
                                note: None,
                            });
                        }
                    }
                }
            }
            let status_code = if !enabled {
                "disabled"
            } else if subscription_reason.is_some() {
                "error"
            } else if limited {
                "limit"
            } else {
                "ready"
            };
            let status_label = status_code_to_korean(status_code, false, false).to_string();
            let (error_message, needs_reauth) = match subscription_reason.map(error_view) {
                Some((msg, reauth)) => (Some(msg), reauth),
                None => (None, false),
            };
            let quota_stale = enabled
                && subscription_reason.is_none()
                && quota_reading_stale(
                    q.and_then(|v| v.get("updatedAt")).and_then(|v| v.as_i64()),
                    cfg.quota_max_age_ms,
                    now,
                );
            AccountCardVm {
                n: idx + 1,
                id: acct.id.clone(),
                name: acct.name.clone(),
                plan,
                email_masked,
                status_code: status_code.to_string(),
                status_label,
                // Assigned after sorting so the badge shows the 1..=k display rank.
                order: None,
                priority: acct.priority,
                enabled,
                usable,
                is_active: false,
                is_manual: false,
                active_requests: 0,
                error_message,
                needs_reauth,
                quota_stale,
                subscription_end: offline_subscription_end(pool, acct),
                gauges,
                weekly_reset_ms,
                session_reset_ms,
                reset_credits: q
                    .and_then(|v| v.get("codexResetCredits"))
                    .and_then(|v| v.as_u64()),
                gateway_preset: acct.gateway_preset.clone(),
                base_url: acct.base_url.clone(),
                default_model: acct.default_model.clone(),
                can_reauth: acct.account_type != "apikey" && acct.account_type != "api_key",
                usage: find_same_account(saved_usage_accounts, &acct.id, &acct.name)
                    .and_then(|e| parse_usage_vm(e.get("usage"), UsageOrigin::Saved)),
            }
        })
        .collect();

    sort_account_cards(&mut cards, now);
    // Offline there is no server-side order, so the dense 1..=k rank of usable accounts is the
    // sorted display order itself (a config index would show gaps and disagree with the list).
    for (rank, card) in cards.iter_mut().filter(|c| c.usable).enumerate() {
        card.order = Some(rank + 1);
    }
    (cards, usable_count)
}

/// Offline mirror of the account manager's subscription parking (`live_account_from_config`):
/// an Anthropic organization that denied access (`subscriptionDisabled`) or a Codex subscription
/// recorded as `ended` is out until the subscription flags change, regardless of quota. A Codex
/// cancellation that is only scheduled stays usable (the server turns it into `ended` only on a
/// terminal refresh failure).
fn offline_subscription_error_reason(pool: PoolKind, acct: &AccountConfig) -> Option<&'static str> {
    match pool {
        PoolKind::Anthropic if acct.subscription_disabled == Some(true) => {
            Some("subscription-disabled")
        }
        PoolKind::Codex => normalize_subscription_cancellation(acct.subscription_cancellation.as_ref())
            .filter(|c| c.status == "ended")
            .map(|_| "subscription-ended"),
        _ => None,
    }
}

fn install_pool_status(
    pool: PoolKind,
    bin_dir: &Path,
    cfg_dir: &Path,
    services: &impl ServiceOps,
) -> InstallPoolStatus {
    let is_win = platform_name() == "windows";
    let cli_name = pool.cli_name().to_string();
    let link_path = if is_win {
        bin_dir.join(format!("{cli_name}.cmd"))
    } else {
        bin_dir.join(&cli_name)
    };
    let link_installed = link_path.is_file();
    let label = ServiceConfig::default_label(pool.pool_key());
    let (svc, service_error) = match services.status_for_display(&label) {
        Ok(status) => (Some(status), None),
        Err(err) => (None, Some(redact_log_line(&err))),
    };
    let cfg_exists = pool_config_path(cfg_dir, pool).is_file();
    InstallPoolStatus {
        pool,
        cli_name,
        link_installed,
        service_label: label,
        service_error,
        service_installed: svc.as_ref().is_some_and(|s| s.installed),
        service_running: svc.as_ref().is_some_and(|s| {
            service_running_verified(s.running, s.pid, is_process_alive)
        }),
        config_exists: cfg_exists,
        log_path: server_log_path(pool).to_string_lossy().to_string(),
        // `service_status` already detected them; no second OS query.
        legacy_services: svc.map(|s| s.legacy).unwrap_or_default(),
    }
}

fn collect_install_status() -> Result<InstallViewState, String> {
    let bin_dir = default_bin_dir();
    let cfg_dir = default_config_dir();
    let teamproxy_bin = find_teamproxy_cli_bin().map(|p| p.to_string_lossy().to_string());

    // Probe all 6 OS services concurrently so Windows `schtasks` calls don't serialize 6x.
    let pools = std::thread::scope(|s| {
        let handles: Vec<_> = PoolKind::ALL
            .iter()
            .map(|&pool| {
                let bin_dir = &bin_dir;
                let cfg_dir = &cfg_dir;
                s.spawn(move || install_pool_status(pool, bin_dir, cfg_dir, &OsServices))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().map_err(|_| "서비스 조회 작업이 중단됐습니다".to_string()))
            .collect::<Result<Vec<_>, _>>()
    })?;

    Ok(InstallViewState {
        bin_dir: bin_dir.to_string_lossy().to_string(),
        config_dir: cfg_dir.to_string_lossy().to_string(),
        teamproxy_bin,
        pools,
    })
}

/// A service counts as running only when its reported PID (if any) is still alive: a stale PID
/// from the service manager must not show "실행 중".
fn service_running_verified(running: bool, pid: Option<u32>, alive: impl Fn(u32) -> bool) -> bool {
    running && pid.is_none_or(alive)
}

/// Async off-thread wrapper for install/service status (invoked only on boot and Install tab).
pub async fn fetch_install_status() -> Result<InstallViewState, String> {
    run_blocking("설치 상태 확인", collect_install_status).await
}

// ── External AI CLI (claude · codex · agy · grok · cursor-agent) ────────────────────────────

/// One external CLI's detected state, as the screens show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalCliStatusVm {
    pub pool: PoolKind,
    pub id: &'static str,
    pub display_name: &'static str,
    pub installed: bool,
    pub bin_path: Option<String>,
    pub version: Option<String>,
    pub installer_url: &'static str,
    pub manual_fallback_hint: &'static str,
    /// One-line terminal equivalent of the one-click install ("수동 명령 복사").
    pub manual_install_command: String,
    pub required_for_login: bool,
    pub path_in_env: bool,
}

impl ExternalCliStatusVm {
    /// The VM for a status row; `None` when the row names no catalog CLI (cannot happen for
    /// rows `cli_tools` produced).
    pub fn from_status(st: &ExternalCliStatus) -> Option<Self> {
        let spec = ALL_EXTERNAL_CLIS.iter().find(|s| s.id == st.id)?;
        Some(Self {
            pool: spec.pool,
            id: st.id,
            display_name: st.display_name,
            installed: st.installed,
            bin_path: st.bin_path.as_ref().map(|p| p.to_string_lossy().to_string()),
            version: st.version.clone(),
            installer_url: st.installer_url,
            manual_fallback_hint: st.manual_fallback_hint,
            manual_install_command: st.manual_install_command.clone(),
            required_for_login: st.required_for_login,
            path_in_env: st.path_in_env,
        })
    }
}

impl From<&ExternalCliStatus> for ExternalCliStatusVm {
    fn from(st: &ExternalCliStatus) -> Self {
        Self::from_status(st).expect("cli_tools status rows always name a catalog CLI")
    }
}

/// Result of one detection pass over the five CLIs.
#[derive(Debug, Clone, Default)]
pub struct ExternalCliScan {
    pub clis: Vec<ExternalCliStatusVm>,
    /// The TeamAgy config names its own OAuth client (`agyOAuthClientId` + secret), so an Agy
    /// login does not need the `agy` binary to read the client out of.
    pub agy_custom_oauth: bool,
}

fn collect_external_clis() -> ExternalCliScan {
    let clis = cli_tools::detect_all_external_clis(true)
        .iter()
        .filter_map(ExternalCliStatusVm::from_status)
        .collect();
    let agy_custom_oauth = load_config(&get_config_path(Some(PoolKind::Agy)))
        .ok()
        .flatten()
        .is_some_and(|cfg| cli_tools::agy_config_has_custom_oauth(&cfg));
    ExternalCliScan {
        clis,
        agy_custom_oauth,
    }
}

/// Detect all five CLIs off the async runtime (runs `--version` once per installed binary).
/// Called on boot, after an install, and on a manual refresh — never from the 2-second poll.
pub async fn detect_external_clis() -> ExternalCliScan {
    tokio::task::spawn_blocking(collect_external_clis)
        .await
        .unwrap_or_default()
}

/// Redacted install log lines kept in memory per CLI (the screens show the last few of them).
pub const CLI_INSTALL_LOG_CAP: usize = 200;

/// Append one install output line (redacted again, defensively) and drop the oldest lines past
/// `cap`.
pub fn push_install_log_line(buf: &mut Vec<String>, line: &str, cap: usize) {
    buf.push(redact_log_line(line));
    if buf.len() > cap {
        let excess = buf.len() - cap;
        buf.drain(..excess);
    }
}

/// The last `n` lines of a log (what a log preview / viewer shows).
pub fn log_tail(logs: &[String], n: usize) -> &[String] {
    &logs[logs.len().saturating_sub(n)..]
}

/// Result of one one-click CLI install, as the screens use it.
#[derive(Debug, Clone)]
pub struct CliInstallResultVm {
    /// The script exited 0 and the binary is now detected.
    pub ok: bool,
    /// Detection right after the run (with `--version`).
    pub status: ExternalCliStatusVm,
    pub cancelled: bool,
    pub timed_out: bool,
    /// Redacted output lines.
    pub logs: Vec<String>,
    pub path_hint: Option<String>,
    /// Redacted Korean failure summary when `!ok`.
    pub error: Option<String>,
}

/// Install a pool's CLI from its official installer. Every output line is appended (redacted,
/// capped) to `logs`, which the UI copies on a short tick while the install runs. `Err` = nothing
/// ran (download/validation/spawn failure), already redacted.
pub async fn install_external_cli(
    pool: PoolKind,
    cancel: Arc<AtomicBool>,
    logs: Arc<Mutex<Vec<String>>>,
) -> Result<CliInstallResultVm, String> {
    install_external_cli_in(&default_config_dir(), pool, cancel, logs).await
}

async fn install_external_cli_in(
    cfg_dir: &Path,
    pool: PoolKind,
    cancel: Arc<AtomicBool>,
    logs: Arc<Mutex<Vec<String>>>,
) -> Result<CliInstallResultVm, String> {
    let _install_lock = cli_tools::try_acquire_install_lock_in(cfg_dir)
        .map_err(|e| redact_log_line(&e.to_string()))?;
    let sink = logs.clone();
    let outcome = cli_tools::install_external_cli(pool, cancel, move |line| {
        if let Ok(mut buf) = sink.lock() {
            push_install_log_line(&mut buf, line, CLI_INSTALL_LOG_CAP);
        }
    })
    .await
    .map_err(|e| redact_log_line(&format!("{e:#}")))?;
    let status = ExternalCliStatusVm::from_status(&outcome.status)
        .ok_or_else(|| "설치 결과의 CLI를 알 수 없습니다.".to_string())?;
    Ok(CliInstallResultVm {
        ok: outcome.ok,
        status,
        cancelled: outcome.cancelled,
        timed_out: outcome.timed_out,
        logs: outcome.logs.iter().map(|l| redact_log_line(l)).collect(),
        path_hint: outcome.path_hint,
        error: outcome.error.map(|e| redact_log_line(&e)),
    })
}

/// `pool`'s config for showing it, and why when the file cannot be read. The stand-in config then
/// has no `proxy.apiKey`: the server's real one is not known, and the random key of a new default
/// config would only make a live server look like somebody else's.
fn config_for_display(cfg_path: &Path, pool: PoolKind) -> (TeamProxyConfig, Option<String>) {
    match load_config(cfg_path) {
        Ok(cfg) => (cfg.unwrap_or_else(|| TeamProxyConfig::create_default(pool)), None),
        Err(e) => {
            let mut cfg = TeamProxyConfig::create_default(pool);
            cfg.proxy.api_key = None;
            (cfg, Some(unreadable_config_message(cfg_path, &e)))
        }
    }
}

fn unreadable_config_message(cfg_path: &Path, e: &anyhow::Error) -> String {
    redact_log_line(&format!("설정 파일을 읽지 못했습니다({}): {e}", cfg_path.display()))
}

/// Whether the `.server.json` beside `cfg_path` names a port and a process that is alive.
fn recorded_server_alive(cfg_path: &Path) -> bool {
    read_server_state(cfg_path).is_some_and(|st| st.pid > 0 && st.port > 0 && is_process_alive(st.pid))
}

/// Whether a teamproxy server answers on this local port. Asked without any key, so it cannot say
/// whose server it is.
async fn teamproxy_answers(client: Option<&reqwest::Client>, port: u16) -> bool {
    matches!(
        prove_server_identity(client, port, "", None).await,
        IdentityCheck::Proven | IdentityCheck::KeyMismatch | IdentityCheck::OlderServer
    )
}

/// The shared BYOK config `pool`'s server checks, for a preview: read, never created.
pub(crate) fn shared_byok_for_pool_readonly_in(
    configs: &[(PoolKind, PathBuf)],
    pool: PoolKind,
) -> Option<SharedByokConfig> {
    let path = shared_byok_location_for_configs(configs).path_for(pool);
    load_shared_byok_config(&path).ok().flatten()
}

/// Build an instant (<1ms) offline preview from the pool config at `cfg_path` + cached
/// `.quota.json` and an already-read shared BYOK config, so switching to an uncached pool never
/// flashes a blank empty screen while live probing runs. Reads only; never creates a file.
pub fn build_instant_offline_detail_with(
    pool: PoolKind,
    cfg_path: &Path,
    shared_opt: Option<SharedByokConfig>,
) -> PoolDetailSnapshot {
    let now = now_ms();
    let cfg_path = cfg_path.to_path_buf();
    let (cfg, config_error) = config_for_display(&cfg_path, pool);
    let port = cfg.effective_port();
    let (accounts, usable_cnt) = build_accounts_from_offline_config(pool, &cfg_path, &cfg, now);
    let byok_norm = normalize_byok_config_with_shared(cfg.byok.as_ref(), shared_opt.as_ref());
    let byok = ByokViewState {
        enabled: byok_norm.enabled,
        has_key: !byok_norm.api_key.is_empty(),
        api_key: byok_norm.api_key,
        base_url: format_byok_base_url(port, &byok_norm.prefix),
        allow_local_without_key: byok_norm.allow_local_without_key,
        inflight: 0,
        admitted: 0,
        rejected: 0,
    };
    let rem = cfg.remote.clone().unwrap_or_default();
    let remote = RemoteViewState {
        enabled: rem.enabled,
        port: rem.port.unwrap_or_else(|| pool.default_remote_port()),
        has_token: rem.token.as_deref().is_some_and(|t| !t.is_empty()),
        token: rem.token.unwrap_or_default(),
        allow_logins: rem.allow_logins,
        client_url: cfg.client.as_ref().map(|c| c.url.clone()),
    };
    PoolDetailSnapshot {
        pool,
        port,
        running: false,
        local_running: false,
        pid: None,
        config_path: cfg_path.to_string_lossy().to_string(),
        log_path: server_log_path(pool).to_string_lossy().to_string(),
        active_account: None,
        manual_account: None,
        pending_upgrade: None,
        config_error,
        usable: usable_cnt,
        total: accounts.len(),
        total_active_requests: 0,
        accounts,
        byok,
        remote,
        host: HostSummary::default(),
        last_updated_ms: now,
    }
}

/// Parse `/teamproxy/status` `pendingUpgrade`, stripping an optional leading `v` and ignoring
/// missing or blank values.
pub(crate) fn parse_pending_upgrade(tp_json: &Value) -> Option<String> {
    let raw = tp_json.get("pendingUpgrade").and_then(|v| v.as_str())?.trim();
    let plain = raw.strip_prefix('v').unwrap_or(raw).trim();
    (!plain.is_empty()).then(|| plain.to_string())
}

fn build_live_pool_overview(
    pool: PoolKind,
    port: u16,
    tp_json: &Value,
    tc_json: Option<&Value>,
    is_remote: bool,
) -> PoolOverview {
    let raw_accts = tp_json
        .get("accounts")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let total = raw_accts.len();
    let usable = raw_accts
        .iter()
        .filter(|a| a.get("usable").and_then(|v| v.as_bool()).unwrap_or(false))
        .count();
    let active = raw_accts
        .iter()
        .find(|a| a.get("active").and_then(|v| v.as_bool()).unwrap_or(false))
        .and_then(|a| a.get("name").and_then(|v| v.as_str()))
        .map(str::to_string);
    let manual = extract_manual_account_name(tp_json.get("manualAccount"));

    PoolOverview {
        pool,
        port,
        running: true,
        usable,
        total,
        active_account: active,
        manual_account: manual,
        pending_upgrade: if is_remote {
            None
        } else {
            parse_pending_upgrade(tp_json)
        },
        config_error: None,
        usage: live_usage_summary(tp_json, tc_json),
        reading: None,
        troubles: Vec::new(),
    }
}

async fn probe_single_pool(
    pool: PoolKind,
    detailed: bool,
    now: i64,
    shared: Option<&SharedByokConfig>,
) -> (PoolOverview, Option<PoolDetailSnapshot>) {
    probe_single_pool_at(pool, &get_config_path(Some(pool)), detailed, now, shared).await
}

async fn probe_single_pool_at(
    pool: PoolKind,
    cfg_path: &Path,
    detailed: bool,
    now: i64,
    shared: Option<&SharedByokConfig>,
) -> (PoolOverview, Option<PoolDetailSnapshot>) {
    let cfg_path = cfg_path.to_path_buf();
    let (cfg, config_error) = config_for_display(&cfg_path, pool);
    // A config that cannot be read names no port, and whoever holds the pool's default one may
    // serve another config: only the live server recorded beside this config is asked.
    let local_c = shared_local_client()
        .filter(|_| config_error.is_none() || recorded_server_alive(&cfg_path));
    // Once per tick and pool: the identity proof (if needed) gates the key for every request below.
    let LocalControl { port, endpoint } = resolve_local_control(local_c, &cfg_path, &cfg).await;
    let remote_c = shared_remote_client();
    let http = if endpoint.is_remote { remote_c } else { local_c };

    // Run primary live status, local relay check, and remote BYOK detail concurrently.
    let (live, local_running_remote, remote_byok_detail) = if detailed && endpoint.is_remote {
        let live_fut = async {
            match http {
                Some(c) => probe_pool_live(c, &endpoint, true).await,
                None => None,
            }
        };
        // The local relay forwards `/teamproxy/status` to the remote, so a down remote would make
        // an HTTP probe call a running relay "stopped": liveness comes from the shared OS probe.
        let local_fut = async { probe_local_server(&cfg_path, port).await.running() };
        let byok_fut = async {
            if let Some(c) = remote_c {
                match apply_control_auth(
                    c.get(format!("{}/teamproxy/byok/status", endpoint.base_url)),
                    endpoint.api_key.as_deref(),
                )
                .send()
                .await
                {
                    Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
                    _ => None,
                }
            } else {
                None
            }
        };
        tokio::join!(live_fut, local_fut, byok_fut)
    } else {
        let live = match http {
            Some(c) => probe_pool_live(c, &endpoint, detailed).await,
            None => None,
        };
        (live, false, None)
    };

    // An older local server reports usage only in `/teamclaude/status`; the selected pool already
    // fetched it, any other local pool fetches it once here — and only from such a server, so a
    // current server costs no extra request per poll. Remote pools stay on `/teamproxy/status`.
    let live = match (live, http) {
        (Some((tp, None)), Some(c))
            if !detailed && !endpoint.is_remote && !status_carries_usage(&tp) =>
        {
            let tc = fetch_teamclaude_status(c, &endpoint).await;
            Some((tp, tc))
        }
        (live, _) => live,
    };

    let local_running = if endpoint.is_remote {
        local_running_remote
    } else {
        live.is_some()
    };

    if let Some((tp_json, tc_json)) = live {
        let mut overview =
            build_live_pool_overview(pool, port, &tp_json, tc_json.as_ref(), endpoint.is_remote);
        overview.config_error = config_error.clone();
        overview.reading =
            Some(PoolReading::from_status(pool, &tp_json, cfg.effective_switch_threshold(), now));
        overview.troubles = troubles_from_status(pool, &tp_json, now, endpoint.is_remote);

        let detail = if detailed {
            let (accounts, active_account, manual_account, usable_cnt, total_reqs) =
                build_accounts_from_live(pool, &tp_json, tc_json.as_ref(), &cfg, now);
            let byok_norm = normalize_byok_config_with_shared(cfg.byok.as_ref(), shared);
            let live_byok = tp_json.get("byok");
            let byok_prefix = remote_byok_detail
                .as_ref()
                .and_then(|b| b.get("prefix"))
                .and_then(|v| v.as_str())
                .unwrap_or(&byok_norm.prefix);
            let byok_base_url = if endpoint.is_remote && !local_running {
                format!(
                    "{}{}/v1",
                    endpoint.base_url.trim_end_matches('/'),
                    byok_prefix.trim_end_matches('/')
                )
            } else {
                teamproxy_core::byok::format_byok_base_url(port, byok_prefix)
            };
            let byok_enabled = remote_byok_detail
                .as_ref()
                .and_then(|b| b.get("enabled"))
                .and_then(|v| v.as_bool())
                .or_else(|| {
                    live_byok
                        .and_then(|b| b.get("enabled"))
                        .and_then(|v| v.as_bool())
                })
                .unwrap_or(byok_norm.enabled);
            let byok_api_key = if endpoint.is_remote {
                remote_byok_detail
                    .as_ref()
                    .and_then(|b| b.get("apiKey"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string()
            } else {
                byok_norm.api_key.clone()
            };
            let byok_has_key = if endpoint.is_remote {
                remote_byok_detail
                    .as_ref()
                    .and_then(|b| b.get("hasKey"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(!byok_api_key.is_empty())
            } else {
                !byok_norm.api_key.is_empty()
            };
            let byok_allow_local = remote_byok_detail
                .as_ref()
                .and_then(|b| b.get("allowLocalWithoutKey"))
                .and_then(|v| v.as_bool())
                .unwrap_or(byok_norm.allow_local_without_key);
            let byok = ByokViewState {
                enabled: byok_enabled,
                has_key: byok_has_key,
                api_key: byok_api_key,
                base_url: byok_base_url,
                allow_local_without_key: byok_allow_local,
                inflight: live_byok
                    .and_then(|b| b.get("inflight"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                admitted: live_byok
                    .and_then(|b| b.get("admitted"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                rejected: live_byok
                    .and_then(|b| b.get("rejected"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
            };

            let rem = cfg.remote.clone().unwrap_or_default();
            let remote = RemoteViewState {
                enabled: rem.enabled,
                port: rem.port.unwrap_or_else(|| pool.default_remote_port()),
                has_token: rem.token.as_deref().is_some_and(|t| !t.is_empty()),
                token: rem.token.unwrap_or_default(),
                allow_logins: rem.allow_logins,
                client_url: cfg.client.as_ref().map(|c| c.url.clone()),
            };

            let host = parse_host_from_live(
                tp_json
                    .get("host")
                    .or_else(|| tc_json.as_ref().and_then(|v| v.get("host"))),
            )
            .unwrap_or_else(sample_host_metrics);
            let pid = if local_running {
                read_server_state(&cfg_path).map(|s| s.pid)
            } else {
                None
            };

            Some(PoolDetailSnapshot {
                pool,
                port,
                running: true,
                local_running,
                pid,
                config_path: cfg_path.to_string_lossy().to_string(),
                log_path: server_log_path(pool).to_string_lossy().to_string(),
                active_account,
                manual_account,
                pending_upgrade: overview.pending_upgrade.clone(),
                config_error,
                usable: usable_cnt,
                total: accounts.len(),
                total_active_requests: total_reqs,
                accounts,
                byok,
                remote,
                host,
                last_updated_ms: now,
            })
        } else {
            None
        };
        (overview, detail)
    } else {
        let (accounts, usable_cnt) =
            build_accounts_from_offline_config(pool, &cfg_path, &cfg, now);
        let total = accounts.len();
        // Without the config its key is not known either, so a server that runs refuses the status
        // request: that is not a stopped pool.
        let running = config_error.is_some() && teamproxy_answers(local_c, port).await;
        let local_running = local_running || running;
        let usage = match config_error {
            Some(_) => PoolUsageSummary { source: UsageSource::ConfigUnreadable, ..Default::default() },
            None => offline_usage_summary(&cfg, &accounts),
        };
        // Without a server only the config's own subscription records say that an account is out.
        let troubles = accounts
            .iter()
            .filter(|_| !endpoint.is_remote)
            .filter_map(|card| {
                let acct = cfg.accounts.get(card.n.checked_sub(1)?)?;
                let reason = offline_subscription_error_reason(pool, acct).filter(|_| card.enabled)?;
                Some(account_trouble(pool, (card.n, &card.name), reason, usable_cnt > 0, false))
            })
            .collect();
        let overview = PoolOverview {
            pool,
            port,
            running,
            usable: usable_cnt,
            total,
            active_account: None,
            manual_account: None,
            pending_upgrade: None,
            config_error: config_error.clone(),
            usage,
            reading: None,
            troubles,
        };
        let detail = if detailed {
            let byok_norm = normalize_byok_config_with_shared(cfg.byok.as_ref(), shared);
            let byok = ByokViewState {
                enabled: byok_norm.enabled,
                has_key: !byok_norm.api_key.is_empty(),
                api_key: byok_norm.api_key,
                base_url: format_byok_base_url(port, &byok_norm.prefix),
                allow_local_without_key: byok_norm.allow_local_without_key,
                inflight: 0,
                admitted: 0,
                rejected: 0,
            };
            let rem = cfg.remote.clone().unwrap_or_default();
            let remote = RemoteViewState {
                enabled: rem.enabled,
                port: rem.port.unwrap_or_else(|| pool.default_remote_port()),
                has_token: rem.token.as_deref().is_some_and(|t| !t.is_empty()),
                token: rem.token.unwrap_or_default(),
                allow_logins: rem.allow_logins,
                client_url: cfg.client.as_ref().map(|c| c.url.clone()),
            };
            Some(PoolDetailSnapshot {
                pool,
                port,
                running,
                local_running,
                pid: if local_running {
                    read_server_state(&cfg_path).map(|s| s.pid)
                } else {
                    None
                },
                config_path: cfg_path.to_string_lossy().to_string(),
                log_path: server_log_path(pool).to_string_lossy().to_string(),
                active_account: None,
                manual_account: None,
                pending_upgrade: None,
                config_error,
                usable: usable_cnt,
                total: accounts.len(),
                total_active_requests: 0,
                accounts,
                byok,
                remote,
                host: sample_host_metrics(),
                last_updated_ms: now,
            })
        } else {
            None
        };
        (overview, detail)
    }
}

/// Fast-path probe for ONLY the currently selected pool (never waits on closed ports of other
/// pools or OS service queries; typically completes in 2–45ms).
pub async fn fetch_selected_pool_snapshot(pool: PoolKind) -> (PoolOverview, PoolDetailSnapshot) {
    let now = now_ms();
    let shared_raw = shared_byok_for_pool(pool);
    let (overview, detail_opt) = probe_single_pool(pool, true, now, shared_raw.as_ref()).await;
    (
        overview,
        detail_opt.unwrap_or_else(|| PoolDetailSnapshot::empty(pool)),
    )
}

/// Full 6-pool concurrent dashboard snapshot using persistent HTTP clients and ZERO OS service
/// subprocesses (`install` status is fetched separately on boot and on the Install tab).
pub async fn fetch_dashboard_snapshot(selected_pool: PoolKind) -> DashboardSnapshot {
    let now = now_ms();
    let configs = gui_pool_configs();
    let location = shared_byok_location_for_configs(&configs);
    let shared_res = load_shared_byok_raw_in(&configs, &location);
    let shared_byok = shared_byok_view_from_result(&shared_res);
    let per_pool_shared: Vec<Option<SharedByokConfig>> = PoolKind::ALL
        .iter()
        .map(|&pool| pool_shared_byok(&location, &shared_res, pool))
        .collect();
    let futs = PoolKind::ALL.iter().zip(&per_pool_shared).map(|(&pool, shared)| {
        probe_single_pool(pool, pool == selected_pool, now, shared.as_ref())
    });
    let results = futures_util::future::join_all(futs).await;

    let mut overviews = Vec::with_capacity(PoolKind::ALL.len());
    let mut selected_detail = PoolDetailSnapshot::empty(selected_pool);
    for (overview, detail_opt) in results {
        overviews.push(overview);
        if let Some(detail) = detail_opt {
            selected_detail = detail;
        }
    }

    DashboardSnapshot {
        overviews,
        detail: selected_detail,
        shared_byok,
    }
}

fn parse_host_from_live(host: Option<&Value>) -> Option<HostSummary> {
    let h = host?;
    if h.is_null() {
        return None;
    }
    let cpu_percent = h
        .get("cpu")
        .and_then(|c| c.get("usedPct").or_else(|| c.get("percent")))
        .and_then(|v| v.as_f64());
    let mem_obj = h.get("memory").or_else(|| h.get("mem"));
    let mem_used_pct = mem_obj
        .and_then(|m| m.get("usedPct"))
        .and_then(|v| v.as_f64());
    let used = mem_obj
        .and_then(|m| m.get("usedBytes"))
        .and_then(|v| v.as_u64());
    let total = mem_obj
        .and_then(|m| m.get("totalBytes"))
        .and_then(|v| v.as_u64());
    let mem_text = match (used, total) {
        (Some(u), Some(t)) if t > 0 => {
            let gb = 1024.0 * 1024.0 * 1024.0;
            format!("{:.1} / {:.1} GB", u as f64 / gb, t as f64 / gb)
        }
        _ => return None,
    };
    Some(HostSummary {
        cpu_percent,
        mem_used_pct,
        mem_text,
    })
}

// ── Server Control ───────────────────────────────────────────────────────

fn find_teamproxy_cli_candidates() -> Vec<PathBuf> {
    let bin_name = if platform_name() == "windows" {
        "teamproxy.exe"
    } else {
        "teamproxy"
    };
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(bin_name)));
    sibling
        .into_iter()
        .chain(resolve_binary_in_path("teamproxy"))
        .chain(resolve_binary_in_path("teamclaude"))
        .filter_map(|candidate| resolve_real_cli_binary(&candidate))
        .collect()
}

pub fn find_teamproxy_cli_bin() -> Option<PathBuf> {
    find_teamproxy_cli_candidates().into_iter().next()
}

/// Finds a permanently installed TeamProxy CLI binary safe to record in external configs such as
/// `~/.gemini/config/mcp_config.json` and Antigravity relay plugins (rejecting App Translocation,
/// read-only DMG `/Volumes/`, temp folders, and Cargo dev builds).
fn find_persistent_teamproxy_cli_bin() -> Result<PathBuf, String> {
    select_persistent_cli_bin(find_teamproxy_cli_candidates())
}

/// Resolve a CLI candidate to the real executable. A PATH hit is usually a multicall alias
/// (`~/.local/bin/teamclaude` → `teamproxy`); using it as a link target or service program would
/// make `install` create `teamclaude` → `teamclaude` (ELOOP) or chain links, so the path is
/// canonicalized. Windows `.cmd`/`.bat` shims are text wrappers, never the binary itself.
fn resolve_real_cli_binary(candidate: &Path) -> Option<PathBuf> {
    if is_script_shim(candidate) {
        return None;
    }
    let real = strip_verbatim_prefix(std::fs::canonicalize(candidate).ok()?);
    (real.is_file() && !is_script_shim(&real)).then_some(real)
}

fn is_script_shim(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}

/// `canonicalize` yields `\\?\C:\…` verbatim paths on Windows, which `cmd.exe` shims and the task
/// scheduler cannot run; a plain drive path is equivalent. UNC verbatim paths are kept as-is.
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let raw = path.to_string_lossy();
    match raw.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => path,
    }
}

pub async fn server_start(pool: PoolKind) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = {
        let cfg_path = cfg_path.clone();
        run_blocking("설정 준비", move || prepare_start_config(&cfg_path, pool)).await?
    };
    let port = local_server_port(&cfg_path, &cfg).await;

    // Already running? Judged by the verified `.server.json` process or the open port — never by
    // `/teamproxy/status` alone (a relay forwards it to the remote, so a down remote would look
    // like "not running" and a second server would be spawned onto the busy port).
    let local = probe_local_server(&cfg_path, port).await;
    if local.verified_state.is_some() {
        return Ok(format!("{} 서버가 이미 포트 {port}에서 실행 중입니다.", pool_display_label(pool)));
    }
    if local.port_open {
        return describe_port_taken(pool, port, &cfg).await;
    }

    // Nothing runs: start it through the one shared rule — the owning OS service (installed and
    // enabled), else the owning legacy service, else a background daemon — exactly as `restart`.
    // Only the daemon plan needs the CLI binary; OS/legacy/supervisor plans succeed without it.
    let bin = find_teamproxy_cli_bin();
    let report = restart_local_server_opt(pool, &cfg_path, port, bin.as_deref())
        .await
        .map_err(|e| e.to_string())?;
    Ok(describe_restart(pool, &report, "시작"))
}

/// Load (or create) the pool config for a start; an account-less local config gets
/// `proxy.allowNoAccounts` under the config lock (a concurrent CLI/GUI writer keeps its change).
fn prepare_start_config(cfg_path: &Path, pool: PoolKind) -> Result<TeamProxyConfig, String> {
    let cfg = load_or_create_config(cfg_path, pool).map_err(|e| e.to_string())?;
    if !needs_allow_no_accounts(&cfg) {
        return Ok(cfg);
    }
    atomic_config_update(cfg_path, pool, |c| {
        if needs_allow_no_accounts(c) {
            c.proxy.allow_no_accounts = Some(true);
        }
        Ok(())
    })
    .map_err(|e| format!("설정 저장 실패({}): {e}", cfg_path.display()))
}

/// A config with no accounts needs `proxy.allowNoAccounts` before a local server will start;
/// a remote-client config (`client`) relays to the remote pool and never gets that flag.
fn needs_allow_no_accounts(cfg: &TeamProxyConfig) -> bool {
    cfg.accounts.is_empty() && cfg.client.is_none() && cfg.proxy.allow_no_accounts != Some(true)
}

/// User message for a shared-lifecycle start/restart (`verb`: "시작" | "재시작").
fn describe_restart(pool: PoolKind, report: &RestartReport, verb: &str) -> String {
    let label = pool_display_label(pool);
    let port = report.port;
    match &report.plan {
        RestartPlan::Service(service) => {
            format!("{label} OS 서비스({service})를 {verb}했습니다 (포트 {port}).")
        }
        RestartPlan::Legacy => {
            let labels: Vec<&str> = report.legacy_restarted.iter().map(|l| l.label.as_str()).collect();
            format!("{label} 레거시 서비스를 {verb}했습니다 ({}, 포트 {port}).", labels.join(", "))
        }
        RestartPlan::Supervisor => format!("{label} 감독 중인 프록시 서버를 {verb}했습니다 (포트 {port})."),
        RestartPlan::Daemon => format!("{label} 프록시 서버를 {verb}했습니다 (포트 {port})."),
    }
}

/// User message for a shared-lifecycle stop.
fn describe_stop(pool: PoolKind, report: &StopReport) -> String {
    let label = pool_display_label(pool);
    if !report.stopped {
        return format!("{label} 실행 중인 서버가 없습니다.");
    }
    let mut done: Vec<String> = Vec::new();
    if let Some(ref service) = report.service {
        done.push(format!("OS 서비스 {service} 중지"));
    }
    if !report.legacy_stopped.is_empty() {
        let labels: Vec<&str> = report.legacy_stopped.iter().map(|l| l.label.as_str()).collect();
        done.push(format!("레거시 서비스 중지({}, 다음 로그인 때 다시 시작)", labels.join(", ")));
    }
    if report.pid_terminated {
        if let Some(pid) = report.pid {
            done.push(format!("서버 PID {pid} 중지"));
        }
    }
    if done.is_empty() {
        format!("{label} 서버를 중지했습니다.")
    } else {
        format!("{label} 서버를 중지했습니다 ({}).", done.join(" · "))
    }
}

/// The pool config (or its default) and the port its local server is bound to.
async fn pool_config_and_port(pool: PoolKind) -> Result<(PathBuf, TeamProxyConfig, u16), String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_config(&cfg_path)
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let port = local_server_port(&cfg_path, &cfg).await;
    Ok((cfg_path, cfg, port))
}

/// Stop everything that serves `pool` locally (shared lifecycle): the owning OS service, loaded
/// legacy services for this session, then the verified `.server.json` process.
pub async fn server_stop(pool: PoolKind) -> Result<String, String> {
    let (cfg_path, _cfg, port) = pool_config_and_port(pool).await?;
    let report = stop_local_server(pool, &cfg_path, port)
        .await
        .map_err(|e| e.to_string())?;
    Ok(describe_stop(pool, &report))
}

/// Restart the pool's local server through the shared [`plan_restart`] rule (owning OS service,
/// else owning legacy service, else stop + background daemon).
///
/// [`plan_restart`]: teamproxy_core::lifecycle::plan_restart
pub async fn server_restart(pool: PoolKind) -> Result<String, String> {
    let (cfg_path, _cfg, port) = pool_config_and_port(pool).await?;
    let bin = find_teamproxy_cli_bin();
    let report = restart_local_server_opt(pool, &cfg_path, port, bin.as_deref())
        .await
        .map_err(|e| e.to_string())?;
    Ok(describe_restart(pool, &report, "재시작"))
}

// ── TeamProxy self-update (engine: `teamproxy_core::updater` + `teamproxy_platform`) ──

/// Phase of a running self-update install, as reported by the engine's events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfUpdatePhase {
    Downloading,
    Verifying,
    Applying,
}

/// Progress of a running self-update, shared between the engine's event callback (writer, on the
/// async runtime) and the UI (reader, polled on a short tick).
#[derive(Debug)]
pub struct SelfUpdateProgress {
    phase: AtomicU8,
    received: AtomicU64,
    /// `u64::MAX` = total size unknown.
    total: AtomicU64,
}

impl Default for SelfUpdateProgress {
    fn default() -> Self {
        Self {
            phase: AtomicU8::new(0),
            received: AtomicU64::new(0),
            total: AtomicU64::new(u64::MAX),
        }
    }
}

impl SelfUpdateProgress {
    pub fn record(&self, event: &UpdateEvent) {
        match event {
            UpdateEvent::Check { .. } => {}
            UpdateEvent::Download { received, total } => {
                self.received.store(*received, AtomicOrdering::Relaxed);
                self.total.store(total.unwrap_or(u64::MAX), AtomicOrdering::Relaxed);
                self.phase.store(0, AtomicOrdering::Relaxed);
            }
            UpdateEvent::Verify { .. } => self.phase.store(1, AtomicOrdering::Relaxed),
            UpdateEvent::Apply { .. } => self.phase.store(2, AtomicOrdering::Relaxed),
        }
    }

    /// `(phase, received, total)`.
    pub fn snapshot(&self) -> (SelfUpdatePhase, u64, Option<u64>) {
        let phase = match self.phase.load(AtomicOrdering::Relaxed) {
            0 => SelfUpdatePhase::Downloading,
            1 => SelfUpdatePhase::Verifying,
            _ => SelfUpdatePhase::Applying,
        };
        let total = self.total.load(AtomicOrdering::Relaxed);
        (
            phase,
            self.received.load(AtomicOrdering::Relaxed),
            (total != u64::MAX).then_some(total),
        )
    }
}

/// Engine messages can quote URLs or server text: never show anything secret-shaped.
fn redact_update_error(err: SelfUpdateError) -> SelfUpdateError {
    SelfUpdateError::new(err.kind, redact_log_line(&err.message))
}

/// Compute the disk-aware comparison baseline off the async runtime: the highest of
/// `current_version` and the binary already on disk (`probe`, falling back to
/// `self-update-applied.json` when probing returns `None`).
async fn resolve_target_baseline(
    target: SelfUpdateTarget,
    marker_path: PathBuf,
    current_version: String,
    probe: VersionProbe,
) -> String {
    let fallback = current_version.clone();
    tokio::task::spawn_blocking(move || {
        effective_target_installed_version(
            &target,
            &marker_path,
            &current_version,
            None,
            move |bin| probe(bin),
        )
    })
    .await
    .unwrap_or(fallback)
}

async fn check_self_update_with_probe(
    config: &ReleaseSourceConfig,
    target: SelfUpdateTarget,
    marker_path: PathBuf,
    current_version: String,
    probe: VersionProbe,
) -> Result<UpdateInfo, SelfUpdateError> {
    let baseline = resolve_target_baseline(target.clone(), marker_path, current_version, probe).await;
    check_for_update(config, &baseline, &target)
        .await
        .map_err(redact_update_error)
}

/// Ask the release source whether a newer TeamProxy exists relative to the highest of
/// `current_version` and the binary already installed on disk (probed via `--version`, falling
/// back to `self-update-applied.json`).
pub async fn check_self_update(
    target: SelfUpdateTarget,
    current_version: String,
) -> Result<UpdateInfo, SelfUpdateError> {
    let config = ReleaseSourceConfig::resolve();
    check_self_update_with_probe(
        &config,
        target,
        applied_marker_path(),
        current_version,
        Arc::new(probe_binary_version),
    )
    .await
}

async fn install_self_update_with_probe(
    config: &ReleaseSourceConfig,
    target: SelfUpdateTarget,
    marker_path: PathBuf,
    current_version: String,
    progress: Arc<SelfUpdateProgress>,
    cancel: Arc<AtomicBool>,
    probe: VersionProbe,
) -> Result<SelfUpdateOutcome, SelfUpdateError> {
    let baseline = resolve_target_baseline(target.clone(), marker_path, current_version, probe).await;
    let events = move |event: UpdateEvent| progress.record(&event);
    perform_self_update(config, &baseline, &target, false, &events, cancel)
        .await
        .map_err(redact_update_error)
}

/// The engine's full pipeline (check → signed checksums → download → SHA-256 → staging → atomic
/// swap) relative to the highest of `current_version` and the binary already installed on disk.
/// The swapped install takes effect on the next start ("지금 재시작하여 적용").
pub async fn install_self_update(
    target: SelfUpdateTarget,
    current_version: String,
    progress: Arc<SelfUpdateProgress>,
    cancel: Arc<AtomicBool>,
) -> Result<SelfUpdateOutcome, SelfUpdateError> {
    let config = ReleaseSourceConfig::resolve();
    install_self_update_with_probe(
        &config,
        target,
        applied_marker_path(),
        current_version,
        progress,
        cancel,
        Arc::new(probe_binary_version),
    )
    .await
}

/// Tell `self-update --auto status` that this app checks for releases while it runs.
pub async fn announce_update_checker(gate: AutoUpdateGate) {
    let announce = move || announce_this_process(&auto_update_state_path(), &gate, APP_CHECKER);
    let _ = tokio::task::spawn_blocking(announce).await;
}

/// Remove leftovers of an earlier swap (Windows `*.exe.old`) off the UI thread.
pub async fn cleanup_self_update_leftovers() {
    let _ = tokio::task::spawn_blocking(teamproxy_platform::cleanup_old_update_files).await;
}

/// Persist one preference change (read → change → save, other fields kept).
pub async fn persist_gui_preferences(
    change: impl FnOnce(&mut GuiPreferences) + Send + 'static,
) -> Result<(), String> {
    run_blocking("GUI 설정 저장", move || {
        modify_gui_preferences(change)
            .map(|_| ())
            .map_err(|e| format!("GUI 설정 저장 실패: {e}"))
    })
    .await
}

// ── Helper: notify running server to sync from disk ──────────────────────

/// Tell the pool's running local server that its config changed (shared lifecycle: HTTP sync,
/// SIGHUP fallback only to the verified process; a relay or an unverifiable port holder needs a
/// restart instead).
async fn sync_running_server(pool: PoolKind, cfg_path: &Path, cfg: &TeamProxyConfig) -> SyncOutcome {
    let port = local_server_port(cfg_path, cfg).await;
    notify_server_sync(pool, cfg_path, port).await
}

/// How a saved config change reached the running server, for the result toast.
fn saved_suffix(outcome: SyncOutcome) -> &'static str {
    match outcome {
        SyncOutcome::NotRunning => "설정 저장됨",
        SyncOutcome::LiveReloaded => "설정 저장 · 실행 중 서버 반영",
        SyncOutcome::RestartRequired => {
            "설정 저장됨 · 실행 중인 서버에 반영하려면 서버를 재시작하세요"
        }
    }
}

// ── Account Operations ───────────────────────────────────────────────────

pub async fn account_use(pool: PoolKind, n: usize, name: String) -> Result<String, String> {
    account_use_at(&get_config_path(Some(pool)), pool, n, name).await
}

async fn account_use_at(
    cfg_path: &Path,
    pool: PoolKind,
    n: usize,
    name: String,
) -> Result<String, String> {
    let cfg = load_config(cfg_path)
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let ep = resolve_pool_endpoint(cfg_path, &cfg).await;
    let timeout = if ep.is_remote { 5000 } else { 2000 };
    let client = local_http_client(timeout).ok_or_else(|| "HTTP 클라이언트 생성 실패".to_string())?;
    let resp = apply_control_auth(
        client.post(format!("{}/teamproxy/accounts/{n}/use", ep.base_url)),
        ep.api_key.as_deref(),
    )
    .json(&json!({ "name": name }))
    .send()
    .await
    .map_err(|_| "서버가 실행 중일 때만 수동 계정 전환이 가능합니다. 먼저 서버를 시작하세요.".to_string())?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        return Err(format!(
            "계정 \"{name}\" 전환 실패: {}",
            describe_control_error(status, &body)
        ));
    }
    Ok(format!("계정 \"{name}\"을 수동 활성 계정으로 고정했습니다."))
}

/// Human-readable reason for a non-2xx `/teamproxy/accounts/<n>/*` reply. `409 account_changed`
/// means the list moved under the user's click (another client added/removed an account).
fn describe_control_error(status: u16, body: &Value) -> String {
    let error = body.get("error");
    match error.and_then(|v| v.as_str()) {
        Some("account_changed") => format!(
            "계정 목록이 바뀌었습니다 ({}번은 지금 \"{}\") — 새로고침 뒤 다시 고르세요.",
            body.get("n").and_then(|v| v.as_u64()).unwrap_or(0),
            body.get("name").and_then(|v| v.as_str()).unwrap_or("?")
        ),
        Some("account_unusable") => format!(
            "지금 쓸 수 없는 계정입니다 ({})",
            body.get("reason").and_then(|v| v.as_str()).unwrap_or("unknown")
        ),
        Some(other) => other.to_string(),
        None => error
            .and_then(|e| e.get("message"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("HTTP {status}")),
    }
}

/// POST an account control action. `Ok(true)`: the running server applied it. `Ok(false)`: no
/// local server answered usefully, so the caller falls back to a locked config write.
/// `Err`: remote failure, or `409 account_changed` (never papered over by a by-name fallback).
async fn post_account_action(
    ep: &PoolControlEndpoint,
    path: &str,
    body: Value,
    what: &str,
) -> Result<bool, String> {
    let timeout = if ep.is_remote { 5000 } else { 2000 };
    let Some(client) = local_http_client(timeout) else {
        return if ep.is_remote {
            Err("HTTP 클라이언트 생성 실패".to_string())
        } else {
            Ok(false)
        };
    };
    match apply_control_auth(client.post(format!("{}{path}", ep.base_url)), ep.api_key.as_deref())
        .json(&body)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => Ok(true),
        Ok(resp) => {
            let status = resp.status().as_u16();
            let body: Value = resp.json().await.unwrap_or(Value::Null);
            if status == 409 && body.get("error").and_then(|v| v.as_str()) == Some("account_changed") {
                return Err(describe_control_error(status, &body));
            }
            if ep.is_remote {
                Err(format!("원격 {what} 실패: {}", describe_control_error(status, &body)))
            } else {
                Ok(false)
            }
        }
        Err(_) if ep.is_remote => Err(format!("원격 서버({})에 연결할 수 없습니다.", ep.base_url)),
        Err(_) => Ok(false),
    }
}

pub async fn account_use_auto(pool: PoolKind) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_config(&cfg_path)
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let ep = resolve_pool_endpoint(&cfg_path, &cfg).await;
    let timeout = if ep.is_remote { 5000 } else { 2000 };
    let client = local_http_client(timeout).ok_or_else(|| "HTTP 클라이언트 생성 실패".to_string())?;
    let resp = apply_control_auth(
        client.post(format!("{}/teamproxy/use/auto", ep.base_url)),
        ep.api_key.as_deref(),
    )
    .send()
    .await
    .map_err(|_| "서버에 연결할 수 없습니다.".to_string())?;
    if !resp.status().is_success() {
        return Err(format!("자동 복귀 실패 (HTTP {})", resp.status().as_u16()));
    }
    Ok("자동 계정 선택 모드로 복귀했습니다.".to_string())
}

pub async fn account_set_enabled(
    pool: PoolKind,
    n: usize,
    name: String,
    enable: bool,
) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_config(&cfg_path)
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let ep = resolve_pool_endpoint(&cfg_path, &cfg).await;
    let action = if enable { "enable" } else { "disable" };
    let verb = if enable { "켰습니다" } else { "껐습니다" };
    if post_account_action(
        &ep,
        &format!("/teamproxy/accounts/{n}/{action}"),
        json!({ "name": name }),
        "계정 상태 변경",
    )
    .await?
    {
        return Ok(format!("계정 \"{name}\"을 {verb}."));
    }
    // Offline fallback: locked config write, then make a running server pick it up.
    let updated = atomic_config_update(&cfg_path, pool, |c| {
        let acct = c
            .accounts
            .iter_mut()
            .find(|a| a.name == name)
            .ok_or_else(|| anyhow!("계정 \"{name}\"을 찾을 수 없습니다."))?;
        acct.enabled = Some(enable);
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let synced = sync_running_server(pool, &cfg_path, &updated).await;
    Ok(format!("계정 \"{name}\"을 {verb} ({}).", saved_suffix(synced)))
}

pub async fn account_set_priority(
    pool: PoolKind,
    n: usize,
    name: String,
    priority: Option<i64>,
) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_config(&cfg_path)
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let ep = resolve_pool_endpoint(&cfg_path, &cfg).await;
    let prio_val = match priority {
        Some(v) => json!(v),
        None => json!("auto"),
    };
    if post_account_action(
        &ep,
        &format!("/teamproxy/accounts/{n}/priority"),
        json!({ "name": name, "priority": prio_val }),
        "우선순위 변경",
    )
    .await?
    {
        return Ok(match priority {
            Some(v) => format!("계정 \"{name}\" 우선순위를 #{v}로 변경했습니다."),
            None => format!("계정 \"{name}\" 우선순위를 자동(해제)으로 바꿨습니다."),
        });
    }
    let updated = atomic_config_update(&cfg_path, pool, |c| {
        let acct = c
            .accounts
            .iter_mut()
            .find(|a| a.name == name)
            .ok_or_else(|| anyhow!("계정 \"{name}\"을 찾을 수 없습니다."))?;
        acct.priority = priority;
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let synced = sync_running_server(pool, &cfg_path, &updated).await;
    Ok(match priority {
        Some(v) => format!("계정 \"{name}\" 우선순위를 #{v}로 바꿨습니다 ({}).", saved_suffix(synced)),
        None => format!("계정 \"{name}\" 우선순위를 해제했습니다 ({}).", saved_suffix(synced)),
    })
}

/// From now on requests for the model `from` go to `to` (`modelFallbacks` of the pool's config).
pub async fn rename_model(pool: PoolKind, from: String, to: String) -> Result<String, String> {
    rename_model_at(pool, &get_config_path(Some(pool)), from, to).await
}

async fn rename_model_at(pool: PoolKind, cfg_path: &Path, from: String, to: String) -> Result<String, String> {
    let updated = atomic_config_update(cfg_path, pool, |c| {
        let fallbacks = c.model_fallbacks.get_or_insert_default();
        // Models that so far went to the one that is gone follow it to the new name.
        for (model, list) in fallbacks.iter_mut() {
            if let Some(gone) = list.iter().position(|m| *m == from) {
                list.retain(|m| *m != from && *m != to);
                if *model != to {
                    list.insert(gone.min(list.len()), to.clone());
                }
            }
        }
        let own = fallbacks.entry(from.clone()).or_default();
        own.retain(|m| *m != to);
        own.insert(0, to.clone());
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let synced = sync_running_server(pool, cfg_path, &updated).await;
    Ok(format!("「{from}」 요청을 앞으로 「{to}」로 보냅니다 ({}).", saved_suffix(synced)))
}

/// Renames the account (by id, else by `fallback_name`) in the config file at `cfg_path`;
/// returns the saved config and the validated name.
fn rename_account_in_config(
    cfg_path: &Path,
    pool: PoolKind,
    account_id: &str,
    fallback_name: &str,
    new_name: &str,
) -> Result<(TeamProxyConfig, String), String> {
    let mut validated_name = String::new();
    let updated = atomic_config_update(cfg_path, pool, |c| {
        let trimmed_id = account_id.trim();
        let idx = if !trimmed_id.is_empty() {
            c.accounts
                .iter()
                .position(|a| a.id.trim() == trimmed_id)
                .or_else(|| c.accounts.iter().position(|a| a.name == fallback_name))
        } else {
            c.accounts.iter().position(|a| a.name == fallback_name)
        }
        .ok_or_else(|| anyhow!("계정 \"{fallback_name}\"을 찾을 수 없습니다."))?;
        let validated =
            teamproxy_core::config::validate_account_name(new_name, &c.accounts, Some(idx))
                .map_err(|e| anyhow!(e))?;
        c.accounts[idx].name = validated.clone();
        validated_name = validated;
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    Ok((updated, validated_name))
}

pub async fn account_rename(
    pool: PoolKind,
    account_id: String,
    fallback_name: String,
    new_name: String,
) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let (updated, validated_name) =
        rename_account_in_config(&cfg_path, pool, &account_id, &fallback_name, &new_name)?;
    let synced = sync_running_server(pool, &cfg_path, &updated).await;
    Ok(format!(
        "계정 이름을 \"{validated_name}\"으로 바꿨습니다 ({}).",
        saved_suffix(synced)
    ))
}

pub async fn account_remove(pool: PoolKind, n: usize, name: String) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_config(&cfg_path)
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let ep = resolve_pool_endpoint(&cfg_path, &cfg).await;
    if post_account_action(
        &ep,
        &format!("/teamproxy/accounts/{n}/remove"),
        json!({ "name": name }),
        "계정 제거",
    )
    .await?
    {
        return Ok(format!("계정 \"{name}\"을 제거하고 실행 중 서버에 반영했습니다."));
    }
    let updated = atomic_config_update(&cfg_path, pool, |c| {
        let before = c.accounts.len();
        c.accounts.retain(|a| a.name != name);
        if c.accounts.len() == before {
            return Err(anyhow!("계정 \"{name}\"을 찾을 수 없습니다."));
        }
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let synced = sync_running_server(pool, &cfg_path, &updated).await;
    Ok(format!("계정 \"{name}\"을 제거했습니다 ({}).", saved_suffix(synced)))
}

/// How long 「사용량 새로고침」 waits for a local server to re-measure every account: the same
/// 30 seconds as the CLI's `reload`. A remote pool gets [`REMOTE_RELOAD_TIMEOUT`], also like the CLI.
const LOCAL_RELOAD_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn reload_pool(pool: PoolKind) -> Result<String, String> {
    reload_pool_at(&get_config_path(Some(pool)), pool, LOCAL_RELOAD_TIMEOUT).await
}

async fn reload_pool_at(
    cfg_path: &Path,
    pool: PoolKind,
    local_limit: Duration,
) -> Result<String, String> {
    let cfg = load_config(cfg_path)
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let ep = resolve_pool_endpoint(cfg_path, &cfg).await;
    let limit = if ep.is_remote { REMOTE_RELOAD_TIMEOUT } else { local_limit };
    let whose = if ep.is_remote { "원격 서버" } else { "로컬 서버" };
    let client = build_http_client_with_timeouts(
        HttpTimeouts {
            connect: Some(limit.min(REMOTE_CALL_TIMEOUT)),
            read: None,
            total: Some(limit),
        },
        false,
    )
    .map_err(|_| "HTTP 클라이언트 생성 실패".to_string())?;
    let sent = apply_control_auth(
        client.post(format!("{}/teamproxy/reload", ep.base_url)),
        ep.api_key.as_deref(),
    )
    .send()
    .await;
    let resp = match sent {
        Ok(resp) => resp,
        // The one offline case: nothing listens on this computer's port.
        Err(e) if e.is_connect() && !e.is_timeout() && !ep.is_remote => {
            return Ok("서버가 꺼져 있어 오프라인 설정에서 상태를 다시 읽었습니다.".to_string());
        }
        Err(e) => return Err(reload_transport_error(whose, limit, &e)),
    };
    let status = resp.status();
    let raw = resp.bytes().await.map_err(|e| reload_transport_error(whose, limit, &e))?;
    let body: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    if status.is_success() {
        return describe_reload(&body);
    }
    if status == reqwest::StatusCode::CONFLICT {
        if !ep.is_remote && sync_running_server(pool, cfg_path, &cfg).await == SyncOutcome::RestartRequired {
            return Err(
                "실행 중인 서버가 설정 동기화를 받지 않았습니다 — 서버를 재시작하세요.".to_string(),
            );
        }
        return Ok("설정 동기화를 완료했습니다 (첫 요청 이후 쿼터 워밍업이 활성화됩니다).".to_string());
    }
    let hint = if status == reqwest::StatusCode::UNAUTHORIZED && !ep.is_remote {
        " — 이 설정의 프록시 키로 확인되지 않은 서버입니다. 서버를 재시작하세요."
    } else {
        ""
    };
    Err(format!(
        "사용량 새로고침 실패: {whose} HTTP {} · {}{hint}",
        status.as_u16(),
        describe_control_error(status.as_u16(), &body)
    ))
}

fn reload_transport_error(whose: &str, limit: Duration, e: &reqwest::Error) -> String {
    // Only the cause, never the full error text (it quotes the address and request details).
    let cause = if e.is_connect() {
        "연결 실패".to_string()
    } else if e.is_timeout() {
        format!("{}초 안에 답이 없음", limit.as_secs_f64())
    } else {
        "응답을 받지 못함".to_string()
    };
    format!("사용량 새로고침 실패: {whose} {cause}")
}

// ── Shared BYOK Operations (All 6 Pools Unified) ─────────────────────────

pub async fn shared_byok_rotate() -> Result<SharedByokViewState, String> {
    let cfg = run_blocking("공통 BYOK 마스터 키 재발급", || {
        write_shared_byok_in(
            &gui_pool_configs(),
            "전 풀 공통 BYOK 마스터 키 재발급 실패",
            rotate_shared_byok_key,
        )
    })
    .await?;
    Ok(shared_byok_view_from_config(&cfg))
}

/// Turn this computer's shared BYOK switch (`teamproxy-byok.json` `enabled`) on or off; pools
/// without an explicit per-pool `byok.enabled` follow it (servers hot-reload the file).
pub async fn shared_byok_set_enabled(enabled: bool) -> Result<SharedByokViewState, String> {
    let cfg = run_blocking("공통 BYOK 켜기/끄기", move || {
        write_shared_byok_in(&gui_pool_configs(), "공통 BYOK 설정 저장 실패", |path| {
            set_shared_byok_enabled(path, enabled)
        })
    })
    .await?;
    Ok(shared_byok_view_from_config(&cfg))
}

pub async fn shared_byok_set_auth(
    username: String,
    password: String,
) -> Result<SharedByokViewState, String> {
    let trimmed_user = username.trim();
    if trimmed_user.is_empty() {
        return Err("Basic Auth 아이디를 입력하세요.".to_string());
    }
    if trimmed_user.contains(':') {
        return Err("Basic Auth 아이디에는 콜론(':')을 사용할 수 없습니다.".to_string());
    }
    if password.is_empty() {
        return Err("Basic Auth 비밀번호를 입력하세요.".to_string());
    }
    let user_owned = trimmed_user.to_string();
    let cfg = tokio::task::spawn_blocking(move || {
        write_shared_byok_in(&gui_pool_configs(), "Basic Auth 설정 저장 실패", |path| {
            set_shared_byok_basic_auth(path, &user_owned, &password)
        })
    })
    .await
    .map_err(|e| format!("Basic Auth 설정 작업 오류: {e}"))??;
    Ok(shared_byok_view_from_config(&cfg))
}

pub async fn shared_byok_clear_auth() -> Result<SharedByokViewState, String> {
    let cfg = run_blocking("Basic Auth 해제", || {
        write_shared_byok_in(
            &gui_pool_configs(),
            "Basic Auth 해제 실패",
            clear_shared_byok_basic_auth,
        )
    })
    .await?;
    Ok(shared_byok_view_from_config(&cfg))
}

// ── BYOK Operations (One-click Auto Fixed Key) ───────────────────────────

pub use teamproxy_core::byok::REMOTE_BYOK_KEY_HIDDEN_NOTICE;

/// `msg`, plus [`REMOTE_BYOK_KEY_HIDDEN_NOTICE`] when the remote answer `data` carries no
/// (or an empty) `apiKey`.
fn with_remote_byok_key_notice(msg: &str, is_remote: bool, data: &Value) -> String {
    if is_remote && teamproxy_core::byok::remote_byok_new_key(data).is_none() {
        format!("{msg} {REMOTE_BYOK_KEY_HIDDEN_NOTICE}")
    } else {
        msg.to_string()
    }
}

pub async fn byok_enable_auto(pool: PoolKind) -> Result<ByokActionOutcome, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_or_create_config(&cfg_path, pool).map_err(|e| e.to_string())?;
    let LocalControl { port, endpoint } =
        resolve_local_control(local_http_client(2000).as_ref(), &cfg_path, &cfg).await;

    if let Some(client) = local_http_client(if endpoint.is_remote { 6000 } else { 2500 }) {
        if let Ok(resp) = apply_control_auth(
            client.post(format!("{}/teamproxy/byok/enable", endpoint.base_url)),
            endpoint.api_key.as_deref(),
        )
        .json(&json!({}))
        .send()
        .await
        {
            if resp.status().is_success() {
                let data: Value = resp.json().await.unwrap_or(Value::Null);
                let generated = data.get("generated").and_then(|v| v.as_bool()).unwrap_or(false);
                let api_key = data
                    .get("apiKey")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let prefix = data
                    .get("prefix")
                    .and_then(|v| v.as_str())
                    .unwrap_or("/byok");
                let base_url = if endpoint.is_remote {
                    teamproxy_core::byok::format_byok_base_url(port, prefix)
                } else {
                    data.get("baseUrl")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| teamproxy_core::byok::format_byok_base_url(port, prefix))
                };
                let msg = if endpoint.is_remote {
                    "원격 서버에 BYOK를 켰습니다 (로컬 중계 및 원격 접속 즉시 반영)."
                } else if generated {
                    "새 고정 API 키를 자동 생성하고 BYOK를 켰습니다 (실행 중 서버 즉시 반영)."
                } else {
                    "기존 고정 API 키로 BYOK를 켰습니다 (실행 중 서버 즉시 반영)."
                };
                return Ok(ByokActionOutcome {
                    enabled: true,
                    generated,
                    api_key,
                    base_url,
                    message: with_remote_byok_key_notice(msg, endpoint.is_remote, &data),
                });
            }
        }
    }

    if endpoint.is_remote {
        return Err(format!(
            "원격 서버({})에서 BYOK를 켜지 못했습니다. 원격 서버 연결을 확인하세요.",
            endpoint.base_url
        ));
    }

    let mut outcome_opt = None;
    let updated = atomic_config_update(&cfg_path, pool, |c| {
        let shared = read_shared_byok_of(c);
        outcome_opt = Some(enable_byok(c, shared.as_ref()));
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let synced = sync_running_server(pool, &cfg_path, &updated).await;
    let res = outcome_opt.ok_or_else(|| "BYOK 설정 갱신 결과를 받지 못했습니다.".to_string())?;
    let msg = if res.generated {
        "새 고정 API 키를 자동 생성해 저장하고 BYOK를 켰습니다"
    } else {
        "보존된 고정 API 키로 BYOK를 켰습니다"
    };
    Ok(ByokActionOutcome {
        enabled: true,
        generated: res.generated,
        api_key: res.api_key,
        base_url: res.base_url,
        message: format!("{msg} ({}).", saved_suffix(synced)),
    })
}

pub async fn byok_disable_keep_key(pool: PoolKind) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_or_create_config(&cfg_path, pool).map_err(|e| e.to_string())?;
    let endpoint = resolve_pool_endpoint(&cfg_path, &cfg).await;

    if let Some(client) = local_http_client(if endpoint.is_remote { 6000 } else { 2500 }) {
        if let Ok(resp) = apply_control_auth(
            client.post(format!("{}/teamproxy/byok/disable", endpoint.base_url)),
            endpoint.api_key.as_deref(),
        )
        .send()
        .await
        {
            if resp.status().is_success() {
                return Ok(if endpoint.is_remote {
                    "원격 서버의 BYOK를 껐습니다 (기존 고정키는 보존됩니다).".to_string()
                } else {
                    "BYOK를 껐습니다 (기존 고정키는 보존되어 다시 켤 때 재사용됩니다).".to_string()
                });
            }
        }
    }
    if endpoint.is_remote {
        return Err(format!(
            "원격 서버({})에서 BYOK를 끄지 못했습니다.",
            endpoint.base_url
        ));
    }
    let updated = atomic_config_update(&cfg_path, pool, |c| {
        disable_byok(c);
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let synced = sync_running_server(pool, &cfg_path, &updated).await;
    Ok(format!("BYOK를 껐습니다 (기존 고정키는 보존됩니다 · {}).", saved_suffix(synced)))
}

pub async fn byok_rotate(pool: PoolKind) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_or_create_config(&cfg_path, pool).map_err(|e| e.to_string())?;
    let endpoint = resolve_pool_endpoint(&cfg_path, &cfg).await;

    if let Some(client) = local_http_client(if endpoint.is_remote { 6000 } else { 2500 }) {
        if let Ok(resp) = apply_control_auth(
            client.post(format!("{}/teamproxy/byok/rotate", endpoint.base_url)),
            endpoint.api_key.as_deref(),
        )
        .send()
        .await
        {
            if resp.status().is_success() {
                if !endpoint.is_remote {
                    return Ok("새 고정 API 키로 재발급하고 실행 중 서버에 즉시 반영했습니다.".to_string());
                }
                let data: Value = resp.json().await.unwrap_or(Value::Null);
                return Ok(with_remote_byok_key_notice(
                    "원격 서버의 BYOK 고정 API 키를 재발급했습니다.",
                    true,
                    &data,
                ));
            }
        }
    }
    if endpoint.is_remote {
        return Err(format!(
            "원격 서버({})의 BYOK 키를 재발급하지 못했습니다.",
            endpoint.base_url
        ));
    }
    // Only the key changes; `byok.enabled` (explicit or inherited) is left exactly as it was.
    let updated = atomic_config_update(&cfg_path, pool, |c| {
        apply_byok_rotate(c);
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let synced = sync_running_server(pool, &cfg_path, &updated).await;
    Ok(format!("새 고정 API 키로 재발급했습니다 ({}).", saved_suffix(synced)))
}

/// Config change of the "local without key" toggle: only `allowLocalWithoutKey` moves;
/// `byok.enabled` keeps its value (an inherited `None` stays inherited).
fn apply_byok_allow_local(cfg: &mut TeamProxyConfig, allow: bool) {
    cfg.byok.get_or_insert_with(Default::default).allow_local_without_key = Some(allow);
}

/// Config change of a key rotation: only the per-pool key moves; `byok.enabled` is untouched.
/// Returns the new key.
fn apply_byok_rotate(cfg: &mut TeamProxyConfig) -> String {
    rotate_byok_key(cfg)
}

pub async fn byok_set_allow_local(pool: PoolKind, allow: bool) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let existing_cfg = load_or_create_config(&cfg_path, pool).map_err(|e| e.to_string())?;
    let endpoint = resolve_pool_endpoint(&cfg_path, &existing_cfg).await;
    if endpoint.is_remote {
        if let Some(client) = local_http_client(6000) {
            // The server only exposes this option through `/byok/enable`, which also switches
            // BYOK on; never let an option toggle silently re-enable a pool someone turned off.
            let remote_enabled = match apply_control_auth(
                client.get(format!("{}/teamproxy/byok/status", endpoint.base_url)),
                endpoint.api_key.as_deref(),
            )
            .send()
            .await
            {
                Ok(r) if r.status().is_success() => r
                    .json::<Value>()
                    .await
                    .ok()
                    .and_then(|v| v.get("enabled").and_then(|e| e.as_bool())),
                _ => None,
            };
            if remote_enabled != Some(true) {
                return Err(
                    "원격 풀의 BYOK가 꺼져 있거나 상태를 확인할 수 없어 로컬 무키 옵션을 바꾸지 않았습니다."
                        .to_string(),
                );
            }
            if let Ok(resp) = apply_control_auth(
                client.post(format!("{}/teamproxy/byok/enable", endpoint.base_url)),
                endpoint.api_key.as_deref(),
            )
            .json(&json!({ "allowLocalWithoutKey": allow }))
            .send()
            .await
            {
                if resp.status().is_success() {
                    return Ok(if allow {
                        "원격 서버의 로컬 무키 접속을 허용했습니다.".to_string()
                    } else {
                        "원격 서버에 고정 API 키 검증을 적용합니다.".to_string()
                    });
                }
            }
        }
        return Err(format!(
            "원격 서버({})의 BYOK 옵션을 바꾸지 못했습니다.",
            endpoint.base_url
        ));
    }
    // Only the option changes: `byok.enabled` keeps its value (an inherited `None` stays
    // inherited from the shared switch instead of being pinned on or off).
    let updated = atomic_config_update(&cfg_path, pool, |c| {
        apply_byok_allow_local(c, allow);
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    // The server's config reload installs the new BYOK view immediately.
    let synced = sync_running_server(pool, &cfg_path, &updated).await;
    let applied = saved_suffix(synced);
    Ok(if allow {
        format!("로컬(127.0.0.1) 무키 접속을 허용했습니다 ({applied}).")
    } else {
        format!("로컬 접속에도 고정 API 키 검증을 적용합니다 ({applied}).")
    })
}

// ── Remote Tailscale Operations ──────────────────────────────────────────

/// The Tailscale CLI calls remote sharing makes. A seam: tests pass a fake so no real
/// `tailscale` runs.
trait TailscaleOps {
    /// `tailscale status --json` stdout.
    async fn status_json(&self) -> Result<String, String>;
    /// `tailscale <args>` (`serve …`).
    async fn run(&self, args: &[String]) -> Result<(), String>;
}

/// [`TailscaleOps`] through this machine's Tailscale CLI.
struct SystemTailscale;

impl TailscaleOps for SystemTailscale {
    async fn status_json(&self) -> Result<String, String> {
        run_tailscale(&tailscale_bin(), &["status", "--json"], tailscale_limit()).await
    }
    async fn run(&self, args: &[String]) -> Result<(), String> {
        run_tailscale(&tailscale_bin(), args, tailscale_limit()).await.map(|_| ())
    }
}

pub async fn remote_set_enabled(pool: PoolKind, enable: bool) -> Result<String, String> {
    remote_set_enabled_with(&SystemTailscale, &get_config_path(Some(pool)), pool, enable).await
}

async fn remote_set_enabled_with(
    tailscale: &impl TailscaleOps,
    cfg_path: &Path,
    pool: PoolKind,
    enable: bool,
) -> Result<String, String> {
    let current = load_or_create_config(cfg_path, pool).map_err(|e| e.to_string())?;
    let remote_port = current
        .remote
        .as_ref()
        .and_then(|r| r.port)
        .unwrap_or_else(|| pool.default_remote_port());
    let local_port = local_server_port(cfg_path, &current).await;
    let serve_args: Vec<String> = if enable {
        vec![
            "serve".to_string(),
            "--bg".to_string(),
            format!("--https={remote_port}"),
            format!("http://127.0.0.1:{local_port}"),
        ]
    } else {
        vec!["serve".to_string(), format!("--https={remote_port}"), "off".to_string()]
    };

    // The server answers remote calls only for logins in `allowLogins`; an empty list blocks
    // every one of them (403). Turning sharing on with none would look on but serve nobody, so
    // this machine's own Tailscale login is registered — detected before anything changes.
    let self_login = if enable && current.remote.as_ref().is_none_or(|r| r.allow_logins.is_empty()) {
        Some(detect_tailscale_self_login(tailscale).await?)
    } else {
        None
    };

    // Turning on: Tailscale must accept the route before the config claims remote access is on.
    if enable {
        tailscale.run(&serve_args).await?;
    }
    let mut registered_login: Option<String> = None;
    let updated = atomic_config_update(cfg_path, pool, |cfg| {
        let rem = cfg.remote.get_or_insert_with(RemoteConfig::default);
        rem.enabled = enable;
        if enable && rem.token.as_deref().unwrap_or("").is_empty() {
            rem.token = Some(new_remote_token());
        }
        if let Some(ref login) = self_login {
            if rem.allow_logins.is_empty() {
                rem.allow_logins.push(login.clone());
                registered_login = Some(login.clone());
            }
        }
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let synced = sync_running_server(pool, cfg_path, &updated).await;
    // Turning off: the config is off first (the server stops accepting remote calls), then the
    // Tailscale route is removed; a failure there is reported rather than hidden.
    if !enable {
        tailscale.run(&serve_args).await.map_err(|e| {
            format!("원격 접속 설정은 껐지만 Tailscale 경로 해제에 실패했습니다: {e}")
        })?;
    }
    let login_note = registered_login
        .map(|l| format!(" · 허용 로그인 {l} 자동 등록"))
        .unwrap_or_default();
    Ok(if enable {
        format!(
            "Tailscale 원격 접속(HTTPS {remote_port} → 127.0.0.1:{local_port})을 켰습니다 ({}{login_note}).",
            saved_suffix(synced)
        )
    } else {
        format!("Tailscale 원격 접속을 껐습니다 ({}).", saved_suffix(synced))
    })
}

/// The Tailscale CLI: the platform's default location when it exists there, else `tailscale`
/// found on `PATH`, else the default (so the spawn error names the expected binary).
fn tailscale_bin() -> PathBuf {
    let default = default_tailscale_bin();
    if default.is_file() {
        return default;
    }
    resolve_binary_in_path("tailscale").unwrap_or(default)
}

/// This machine's Tailscale login (`tailscale status --json`), for the default `allowLogins`,
/// in the same normalized form a typed login is stored in.
async fn detect_tailscale_self_login(tailscale: &impl TailscaleOps) -> Result<String, String> {
    let fail = |why: String| {
        format!(
            "이 컴퓨터의 Tailscale 로그인을 확인하지 못해 원격 공유를 켜지 않았습니다 ({why}). \
             허용 로그인을 직접 추가한 뒤 다시 켜세요."
        )
    };
    let raw = tailscale.status_json().await.map_err(fail)?;
    let status: Value = serde_json::from_str(&raw)
        .map_err(|e| fail(format!("tailscale status 출력을 읽지 못함: {e}")))?;
    let login = parse_tailscale_self_login(&status)
        .ok_or_else(|| fail("로그인 정보가 없거나 태그 기기로 로그인됨".to_string()))?;
    normalize_allow_login(&login).map_err(fail)
}

/// The login of the user this node belongs to, from `tailscale status --json`:
/// `Self.UserID` → `User["<id>"].LoginName`. A tagged node (`tagged-devices`) has no user login.
pub fn parse_tailscale_self_login(status: &Value) -> Option<String> {
    let key = match status.get("Self")?.get("UserID")? {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.trim().to_string(),
        _ => return None,
    };
    let login = status.get("User")?.get(&key)?.get("LoginName")?.as_str()?.trim();
    (!login.is_empty() && login != "tagged-devices").then(|| login.to_string())
}

/// A Tailscale login as typed into the allow list: trimmed, one token, ASCII-lowercased
/// (Tailscale login names are email-like; the server compares the `Tailscale-User-Login` header
/// ignoring ASCII case, so `Me@Example.com` and `me@example.com` are one login).
pub fn normalize_allow_login(raw: &str) -> Result<String, String> {
    let login = raw.trim();
    if login.is_empty() {
        return Err("허용할 Tailscale 로그인(예: user@example.com)을 입력하세요.".to_string());
    }
    if login.chars().any(|c| c.is_whitespace() || c == ',') || login.len() > 256 {
        return Err("Tailscale 로그인은 공백·쉼표 없이 하나씩 입력하세요.".to_string());
    }
    Ok(login.to_ascii_lowercase())
}

/// Add `login` unless it is already listed (ignoring ASCII case, like the server's check).
/// Returns whether the list changed.
fn add_allow_login(list: &mut Vec<String>, login: &str) -> bool {
    if list.iter().any(|l| l.eq_ignore_ascii_case(login)) {
        return false;
    }
    list.push(login.to_string());
    true
}

/// Remove `login`. Returns whether the list changed.
fn remove_allow_login(list: &mut Vec<String>, login: &str) -> bool {
    let before = list.len();
    list.retain(|l| l != login);
    list.len() != before
}

pub async fn remote_add_allow_login(pool: PoolKind, raw_login: String) -> Result<String, String> {
    let login = normalize_allow_login(&raw_login)?;
    let cfg_path = get_config_path(Some(pool));
    let mut added = false;
    let updated = atomic_config_update(&cfg_path, pool, |cfg| {
        let rem = cfg.remote.get_or_insert_with(RemoteConfig::default);
        added = add_allow_login(&mut rem.allow_logins, &login);
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    if !added {
        return Err(format!("{login}은 이미 허용 로그인에 있습니다."));
    }
    let synced = sync_running_server(pool, &cfg_path, &updated).await;
    Ok(format!("허용 로그인 {login}을 추가했습니다 ({}).", saved_suffix(synced)))
}

pub async fn remote_remove_allow_login(pool: PoolKind, login: String) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let mut removed = false;
    let mut now_empty = false;
    let updated = atomic_config_update(&cfg_path, pool, |cfg| {
        if let Some(rem) = cfg.remote.as_mut() {
            removed = remove_allow_login(&mut rem.allow_logins, &login);
            now_empty = rem.enabled && rem.allow_logins.is_empty();
        }
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    if !removed {
        return Err(format!("허용 로그인 {login}을 찾을 수 없습니다."));
    }
    let synced = sync_running_server(pool, &cfg_path, &updated).await;
    let warn = if now_empty {
        " — 허용 로그인이 비어 모든 원격 요청이 403으로 차단됩니다"
    } else {
        ""
    };
    Ok(format!("허용 로그인 {login}을 삭제했습니다 ({}){warn}.", saved_suffix(synced)))
}

pub async fn remote_rotate_token(pool: PoolKind) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let updated = atomic_config_update(&cfg_path, pool, |cfg| {
        let rem = cfg.remote.get_or_insert_with(RemoteConfig::default);
        rem.token = Some(new_remote_token());
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let synced = sync_running_server(pool, &cfg_path, &updated).await;
    Ok(format!("원격 접속 토큰을 새로 발급했습니다 ({}).", saved_suffix(synced)))
}

pub async fn remote_connect_client(
    pool: PoolKind,
    raw_url: String,
    raw_token: String,
) -> Result<String, String> {
    if pool == PoolKind::Cursor {
        return Err("Cursor(teambuild) 풀은 원격 클라이언트 모드를 지원하지 않습니다.".to_string());
    }
    let origin = normalize_client_url(raw_url.trim(), pool).map_err(|e| e.to_string())?;
    let token = raw_token.trim().to_string();
    if !valid_remote_token(&token) {
        return Err("유효한 원격 토큰을 입력하세요 (출력 가능한 ASCII 문자열).".to_string());
    }
    let client_cfg = RemoteClientConfig {
        url: origin.clone(),
        token,
        extra: Default::default(),
    };
    let check = remote_call(&client_cfg, Method::GET, "/teamproxy/status", None)
        .await
        .map_err(|e| format!("원격 풀 연결 확인 실패: {e}"))?;
    if check.get("pool").and_then(|v| v.as_str()) != Some(pool.pool_key()) {
        return Err(format!(
            "원격 풀 종류({:?})가 현재 풀({})과 다릅니다.",
            check.get("pool").and_then(|v| v.as_str()),
            pool.pool_key()
        ));
    }
    let cfg_path = get_config_path(Some(pool));
    let local_port_before = load_config(&cfg_path)
        .ok()
        .flatten()
        .map(|c| pool_effective_port(&cfg_path, &c));
    atomic_config_update(&cfg_path, pool, |cfg| {
        if !cfg.accounts.is_empty() {
            return Err(anyhow!(
                "로컬 계정이 있는 설정에서는 원격 클라이언트 모드를 켤 수 없습니다."
            ));
        }
        cfg.provider = Some(pool.as_provider_str().to_string());
        cfg.client = Some(client_cfg.clone());
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let local = restart_local_server_for_mode_change(pool, local_port_before).await?;
    Ok(format!("원격 풀({origin})에 연결했습니다{local}."))
}

pub async fn remote_disconnect_client(pool: PoolKind) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let local_port_before = load_config(&cfg_path)
        .ok()
        .flatten()
        .map(|c| pool_effective_port(&cfg_path, &c));
    atomic_config_update(&cfg_path, pool, |cfg| {
        cfg.client = None;
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let local = restart_local_server_for_mode_change(pool, local_port_before).await?;
    Ok(format!("원격 풀 클라이언트 연결을 해제했습니다{local}."))
}

/// A local server picks relay vs. pool mode only at startup, so after `client` is set or
/// cleared a server still running on the local port would keep serving the old mode. Restart it
/// (stop + wait for the port + start) so the local port matches the saved config.
async fn restart_local_server_for_mode_change(
    pool: PoolKind,
    local_port: Option<u16>,
) -> Result<String, String> {
    let Some(port) = local_port else {
        return Ok(String::new());
    };
    let cfg_path = get_config_path(Some(pool));
    // Process/port liveness, not HTTP: disconnecting usually happens *because* the remote is
    // down, and then the relay's `/teamproxy/status` fails although the relay is still running.
    if !probe_local_server(&cfg_path, port).await.running() {
        return Ok(String::new());
    }
    server_restart(pool)
        .await
        .map(|_| " (실행 중이던 로컬 서버를 새 모드로 재시작했습니다)".to_string())
        .map_err(|e| format!("설정은 저장했지만 실행 중인 로컬 서버를 재시작하지 못했습니다: {e}"))
}

// ── Install / Uninstall CLI & OS Services ────────────────────────────────

pub async fn install_cli_and_services(register_service: bool) -> Result<String, String> {
    let cli_bin = select_installable_cli_bin(find_teamproxy_cli_candidates())?;
    tokio::task::spawn_blocking(move || {
        install_cli_and_services_at(
            &cli_bin,
            &default_bin_dir(),
            &default_config_dir(),
            register_service,
            &OsServices,
        )
    })
    .await
    .map_err(|e| format!("설치 작업 오류: {e}"))?
}

/// The OS service calls install/uninstall make. A seam: tests pass a fake so no real
/// `systemctl`/`launchctl`/`schtasks` runs.
trait ServiceOps {
    fn status(&self, label: &str) -> Result<ServiceStatus, String>;
    fn status_for_display(&self, label: &str) -> Result<ServiceStatus, String>;
    /// Register the pool's service, taking over from a running daemon ([`install_pool_service`]).
    fn install(&self, pool: PoolKind, program: &Path, cfg_path: &Path) -> Result<ServiceInstallReport, String>;
    fn stop(&self, label: &str) -> Result<(), String>;
    fn uninstall(&self, label: &str) -> Result<(), String>;
    fn definition(&self, label: &str) -> ServiceDefinition;
    /// Stop the pool's server and delete its files ([`purge_pool`]).
    fn purge(&self, pool: PoolKind, cfg_path: &Path) -> Result<PurgeReport, String>;
}

/// [`ServiceOps`] of this OS (`teamproxy-platform`).
struct OsServices;

impl ServiceOps for OsServices {
    fn status(&self, label: &str) -> Result<ServiceStatus, String> {
        service_status(label).map_err(|e| e.to_string())
    }
    fn status_for_display(&self, label: &str) -> Result<ServiceStatus, String> {
        teamproxy_platform::service_status_for_display(label).map_err(|e| e.to_string())
    }
    fn install(&self, pool: PoolKind, program: &Path, cfg_path: &Path) -> Result<ServiceInstallReport, String> {
        // Called from `spawn_blocking`, off the async workers.
        tokio::runtime::Handle::current()
            .block_on(install_pool_service(pool, program, cfg_path))
            .map_err(|e| e.to_string())
    }
    fn stop(&self, label: &str) -> Result<(), String> {
        service_stop(label).map_err(|e| e.to_string())
    }
    fn uninstall(&self, label: &str) -> Result<(), String> {
        service_uninstall(label).map_err(|e| e.to_string())
    }
    fn definition(&self, label: &str) -> ServiceDefinition {
        teamproxy_platform::service_definition(label)
    }
    fn purge(&self, pool: PoolKind, cfg_path: &Path) -> Result<PurgeReport, String> {
        // Called from `run_blocking`, off the async workers.
        tokio::runtime::Handle::current().block_on(purge_pool(pool, cfg_path)).map_err(|e| e.to_string())
    }
}

/// Install the `teamproxy` command per the shared [`plan_self_link`] rule. Returns the note for
/// the result message: a real `teamproxy` binary already in `bin_dir` is kept, never replaced.
fn install_self_link(cli_bin: &Path, bin_dir: &Path) -> Result<String, String> {
    match plan_self_link(cli_bin, bin_dir) {
        SelfLinkPlan::Create => {
            create_multicall_link(cli_bin, bin_dir, SELF_LINK_NAME)
                .map_err(|e| format!("심볼릭 링크 생성 실패({SELF_LINK_NAME}): {e}"))?;
            Ok(String::new())
        }
        SelfLinkPlan::AlreadyTarget => Ok(String::new()),
        SelfLinkPlan::KeepExistingBinary => Ok(format!(
            " · 기존 {} 실행 파일은 지우거나 덮어쓰지 않고 그대로 보존했습니다",
            teamproxy_platform::self_binary_path(bin_dir).display()
        )),
    }
}

fn install_cli_and_services_at(
    cli_bin: &Path,
    bin_dir: &Path,
    cfg_dir: &Path,
    register_service: bool,
    services: &dyn ServiceOps,
) -> Result<String, String> {
    // One pool that fails must not leave the others without commands: every step is tried and
    // all failures are told together, as `teamproxy install` does.
    let mut failures: Vec<String> = Vec::new();
    let mut handed_over: Vec<&str> = Vec::new();
    let _install_lock = cli_tools::try_acquire_install_lock_in(cfg_dir)
        .map_err(|e| redact_log_line(&e.to_string()))?;
    let mut retired_labels: Vec<String> = Vec::new();

    let self_link_note = install_self_link(cli_bin, bin_dir).unwrap_or_else(|e| {
        failures.push(e);
        String::new()
    });
    for pool in PoolKind::ALL {
        if let Err(e) = create_multicall_link(cli_bin, bin_dir, pool.cli_name()) {
            failures.push(format!("심볼릭 링크 생성 실패({}): {e}", pool.cli_name()));
        }
        if pool == PoolKind::Cursor {
            let _ = create_multicall_link(cli_bin, bin_dir, "teamcursor");
        }
        if register_service {
            match services.install(pool, cli_bin, &pool_config_path(cfg_dir, pool)) {
                Ok(report) => {
                    if report.stopped_pid.is_some() {
                        handed_over.push(pool_display_label(pool));
                    }
                    retired_labels.extend(report.retired_legacy);
                }
                Err(e) => failures.push(format!("{} 자동 시작 서비스 등록 실패: {e}", pool_display_label(pool))),
            }
        }
    }
    if !failures.is_empty() {
        return Err(redact_log_line(&format!(
            "일부 항목을 설치하지 못했습니다: {} — 나머지 항목은 설치했습니다.",
            failures.join(" / ")
        )));
    }
    let pool_count = PoolKind::ALL.len();
    let retired_note = if retired_labels.is_empty() {
        String::new()
    } else {
        format!(" · 레거시 서비스 정리(백업): {}", retired_labels.join(", "))
    };
    let handed_over_note = if handed_over.is_empty() {
        String::new()
    } else {
        format!(" · 실행 중이던 서버를 서비스에 넘김: {}", handed_over.join(", "))
    };
    Ok(if register_service {
        format!(
            "{pool_count}개 풀 CLI 명령({}) 및 OS 자동 시작 서비스 설치를 완료했습니다{handed_over_note}{retired_note}{self_link_note}.",
            bin_dir.display()
        )
    } else {
        format!(
            "{pool_count}개 풀 CLI 명령 링크를 {}에 설치했습니다{self_link_note}.",
            bin_dir.display()
        )
    })
}

pub async fn uninstall_cli_and_services(purge: bool) -> Result<String, String> {
    run_blocking("제거", move || {
        uninstall_cli_and_services_at(&default_bin_dir(), &default_config_dir(), purge, &OsServices)
    })
    .await
}

/// Remove every service, link and (with `purge`) pool file; every step is attempted and each
/// failure — including a service whose state could not be read — is reported instead of being
/// swallowed. Same rules as `teamproxy uninstall`: a service that is not this config's
/// ([`service_owns_config`]) is left alone, and a pool whose service or server could not be
/// stopped keeps its files.
fn uninstall_cli_and_services_at(
    bin_dir: &Path,
    cfg_dir: &Path,
    purge: bool,
    services: &dyn ServiceOps,
) -> Result<String, String> {
    let mut failures: Vec<String> = Vec::new();
    let mut kept_services: Vec<String> = Vec::new();
    let mut kept_configs: Vec<String> = Vec::new();
    let mut note = |what: String, res: Result<(), String>| -> bool {
        let ok = res.is_ok();
        if let Err(e) = res {
            failures.push(format!("{what}: {e}"));
        }
        ok
    };
    for pool in PoolKind::ALL {
        let label = ServiceConfig::default_label(pool.pool_key());
        let cfg_path = pool_config_path(cfg_dir, pool);
        let service_gone = match services.status(&label) {
            Ok(st) if st.installed => {
                let default_config = pool_config_path(&default_config_dir(), pool);
                if service_owns_config(&services.definition(&label), pool, &default_config, &cfg_path) {
                    if st.running {
                        note(format!("{label} 중지"), services.stop(&label));
                    }
                    note(format!("{label} 제거"), services.uninstall(&label))
                } else {
                    kept_services.push(label.clone());
                    true
                }
            }
            Ok(_) => true,
            Err(e) => note(format!("{label} 상태 조회"), Err(e)),
        };
        let mut aliases = vec![pool.cli_name()];
        if pool == PoolKind::Cursor {
            aliases.push("teamcursor");
        }
        for alias in aliases {
            note(
                format!("{alias} 링크 제거"),
                remove_multicall_link(bin_dir, alias).map(|_| ()).map_err(|e| e.to_string()),
            );
        }
        if purge {
            let purged = if service_gone {
                services.purge(pool, &cfg_path)
            } else {
                Err("서비스를 제거하지 못해 서버가 다시 뜰 수 있어 지우지 않았습니다".to_string())
            };
            let purged = purged.map(|report| kept_configs.extend(report.kept_note(&cfg_path)));
            note(format!("{} 삭제", cfg_path.display()), purged);
        }
    }
    if self_link_removable(bin_dir) {
        note(
            format!("{SELF_LINK_NAME} 링크 제거"),
            remove_multicall_link(bin_dir, SELF_LINK_NAME).map(|_| ()).map_err(|e| e.to_string()),
        );
    }
    let kept_configs = kept_configs.iter().map(|kept| format!(" {kept}.")).collect::<String>();
    if !failures.is_empty() {
        return Err(format!("일부 항목을 제거하지 못했습니다: {}{kept_configs}", failures.join(" / ")));
    }
    let mut done = if purge {
        "CLI 심볼릭 링크와 OS 자동 시작 서비스를 제거하고, 풀 설정·상태·쿼터 캐시 파일도 삭제했습니다."
            .to_string()
    } else {
        "CLI 심볼릭 링크와 OS 자동 시작 서비스를 제거했습니다 (계정 설정 파일은 유지됩니다).".to_string()
    };
    done.push_str(&kept_configs);
    if !kept_services.is_empty() {
        done.push_str(&format!(
            " 이 설정을 실행하는 것으로 확인되지 않은 서비스는 건드리지 않았습니다: {}",
            kept_services.join(", ")
        ));
    }
    Ok(done)
}

// ── Account Login / Import / API Key ─────────────────────────────────────

/// Aborts a spawned task when dropped, so cancelling the UI side of a flow (closing the modal
/// drops the stream) also stops the work behind it (browser callback server, CLI child, …).
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Start a browser/device login. `reauth_target` names the existing account being re-logged
/// in: the credential is then only saved over that account when the identity matches.
pub fn start_browser_login_stream(
    pool: PoolKind,
    preferred_name: Option<String>,
    device_auth: bool,
    reauth_target: Option<String>,
    manual_code_rx: oneshot::Receiver<String>,
) -> impl Stream<Item = LoginStreamEvent> {
    let (tx, rx) = mpsc::unbounded_channel::<LoginStreamEvent>();

    let task = tokio::spawn(async move {
        let res = run_browser_login(
            pool,
            preferred_name,
            device_auth,
            reauth_target,
            manual_code_rx,
            &tx,
        )
        .await;
        let _ = tx.send(LoginStreamEvent::Finished(res));
    });

    guarded_event_stream(rx, task)
}

/// Stream of `rx` that owns `task`: when iced drops the stream (modal closed / aborted), the
/// task is aborted with it instead of running on and saving a credential later.
fn guarded_event_stream<E: Send + 'static, T: Send + 'static>(
    rx: mpsc::UnboundedReceiver<E>,
    task: tokio::task::JoinHandle<T>,
) -> impl Stream<Item = E> {
    futures_util::stream::unfold((rx, AbortOnDrop(task)), |(mut rx, guard)| async move {
        rx.recv().await.map(|ev| (ev, (rx, guard)))
    })
}

async fn run_browser_login(
    pool: PoolKind,
    preferred_name: Option<String>,
    device_auth: bool,
    reauth_target: Option<String>,
    manual_code_rx: oneshot::Receiver<String>,
    tx: &mpsc::UnboundedSender<LoginStreamEvent>,
) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_or_create_config(&cfg_path, pool).map_err(|e| e.to_string())?;
    let reauth_target = reauth_target
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref target) = reauth_target {
        // Fail before opening a browser when the target vanished in the meantime.
        if !cfg.accounts.iter().any(|a| a.name == *target) {
            return Err(format!("재인증할 계정 \"{target}\"을 찾을 수 없습니다."));
        }
    }
    let clean_name = reauth_target.clone().or_else(|| {
        preferred_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    });

    let _ = tx.send(LoginStreamEvent::Status("로그인 세션을 준비하는 중...".to_string()));

    // Identity/plan metadata beyond what the login itself returns is filled by the shared
    // `enrich_oauth_input` below (same rule as CLI `login`/`import`).
    let mut agy_oauth_client: Option<(String, String)> = None;
    let mut import_input: OAuthImportInput = match pool {
        PoolKind::Anthropic => {
            let tx_cb = tx.clone();
            let tokens = login_anthropic_oauth_with_manual(
                cfg.anthropic_token_url.as_deref(),
                manual_code_rx,
                move |url| {
                    let _ = open_browser(url);
                    let _ = tx_cb.send(LoginStreamEvent::AuthUrl {
                        url: url.to_string(),
                        user_code: None,
                        supports_manual_code: true,
                    });
                },
            )
            .await
            .map_err(|e| e.to_string())?;
            OAuthImportInput {
                preferred_name: clean_name,
                provider: PoolKind::Anthropic,
                source: oauth_source("login", reauth_target.is_some()),
                account_uuid: None,
                account_id: None,
                email: None,
                team_id: None,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: tokens.access_token,
                refresh_token: tokens.refresh_token,
                id_token: None,
                expires_at: tokens.expires_at,
            }
        }
        PoolKind::Codex => {
            let creds = run_codex_cli_login(device_auth, tx).await?;
            OAuthImportInput {
                preferred_name: clean_name,
                provider: PoolKind::Codex,
                source: oauth_source("login", reauth_target.is_some()),
                account_uuid: Some(creds.account_uuid),
                account_id: Some(creds.account_id),
                email: creds.email,
                team_id: None,
                plan_type: creds.plan_type,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: creds.id_token,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Agy => {
            let _ = tx.send(LoginStreamEvent::Status(
                "Antigravity OAuth 클라이언트를 확인하는 중...".to_string(),
            ));
            let bin = resolve_agy_bin();
            let resolved = resolve_agy_oauth_client(
                &cfg,
                None,
                bin.is_file().then_some(bin.as_path()),
                None,
            )
            .await
            .map_err(|e| e.to_string())?;
            let tx_cb = tx.clone();
            let creds = login_agy_oauth(
                &resolved.client_id,
                &resolved.client_secret,
                cfg.agy_auth_url.as_deref(),
                cfg.agy_token_url.as_deref(),
                move |url| {
                    let _ = open_browser(url);
                    let _ = tx_cb.send(LoginStreamEvent::AuthUrl {
                        url: url.to_string(),
                        user_code: None,
                        supports_manual_code: false,
                    });
                },
            )
            .await
            .map_err(|e| e.to_string())?;
            // The resolved OAuth client is cached with the account below (the account manager
            // refreshes with it).
            agy_oauth_client = Some((resolved.client_id.clone(), resolved.client_secret.clone()));
            OAuthImportInput {
                preferred_name: clean_name,
                provider: PoolKind::Agy,
                source: oauth_source("login", reauth_target.is_some()),
                account_uuid: Some(creds.account_uuid),
                account_id: None,
                email: creds.email,
                team_id: None,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: creds.id_token,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Grok => {
            let tx_cb = tx.clone();
            let creds = login_grok_device(
                cfg.grok_oauth_client_id.as_deref(),
                cfg.grok_device_url.as_deref(),
                cfg.grok_token_url.as_deref(),
                move |url, code| {
                    let _ = open_browser(url);
                    let _ = tx_cb.send(LoginStreamEvent::AuthUrl {
                        url: url.to_string(),
                        user_code: Some(code.to_string()),
                        supports_manual_code: false,
                    });
                },
            )
            .await
            .map_err(|e| e.to_string())?;
            OAuthImportInput {
                preferred_name: clean_name,
                provider: PoolKind::Grok,
                source: oauth_source("login", reauth_target.is_some()),
                account_uuid: creds.account_uuid,
                account_id: None,
                email: creds.email,
                team_id: creds.team_id,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: creds.id_token,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Cursor => {
            let tx_cb = tx.clone();
            let creds = login_cursor_browser(
                Some(&cfg.effective_upstream()),
                cfg.cursor_website_url.as_deref(),
                move |url| {
                    let _ = open_browser(url);
                    let _ = tx_cb.send(LoginStreamEvent::AuthUrl {
                        url: url.to_string(),
                        user_code: None,
                        supports_manual_code: false,
                    });
                },
            )
            .await
            .map_err(|e| e.to_string())?;
            OAuthImportInput {
                preferred_name: clean_name,
                provider: PoolKind::Cursor,
                source: oauth_source("login", reauth_target.is_some()),
                account_uuid: creds.account_uuid,
                account_id: None,
                email: None,
                team_id: None,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: None,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Gateway => {
            return Err("게이트웨이 풀은 API 키 입력으로 추가하세요.".to_string());
        }
    };

    let _ = tx.send(LoginStreamEvent::Status("계정 정보를 확인하는 중...".to_string()));
    let enriched = enrich_oauth_input(pool, &cfg, &mut import_input, None)
        .await
        .map_err(|e| e.to_string())?;
    let agy_oauth_client = enriched.agy_oauth_client.or(agy_oauth_client);

    let (saved_name, updated_cfg) =
        save_browser_login(pool, &cfg_path, import_input, reauth_target.as_deref(), agy_oauth_client)
            .await?;
    let synced = sync_running_server(pool, &cfg_path, &updated_cfg).await;
    Ok(format!("계정 \"{saved_name}\"을 저장했습니다 ({}).", saved_suffix(synced)))
}

/// Write a fresh login to the pool config, then revoke the Codex refresh token it replaced — only
/// the one `place_oauth_import` proved to be the same account's. Returns the saved account name
/// and the config as written.
async fn save_browser_login(
    pool: PoolKind,
    cfg_path: &Path,
    input: OAuthImportInput,
    reauth_target: Option<&str>,
    agy_oauth_client: Option<(String, String)>,
) -> Result<(String, TeamProxyConfig), String> {
    let mut saved_name = String::new();
    let mut old_codex_rt: Option<String> = None;
    let updated_cfg = atomic_config_update(cfg_path, pool, |c| {
        let (name, prev_rt) = apply_oauth_import(&mut c.accounts, input.clone(), reauth_target)?;
        saved_name = name;
        old_codex_rt = prev_rt;
        if let Some((ref id, ref secret)) = agy_oauth_client {
            c.agy_oauth_client_id = Some(id.clone());
            c.agy_oauth_client_secret = Some(secret.clone());
        }
        Ok(())
    })
    .map_err(|e| e.to_string())?;

    if pool == PoolKind::Codex {
        if let Some(prev_rt) = old_codex_rt {
            if Some(prev_rt.as_str()) != input.refresh_token.as_deref() {
                let _ = revoke_codex_refresh_token(&prev_rt, updated_cfg.codex_revoke_url.as_deref())
                    .await;
            }
        }
    }
    Ok((saved_name, updated_cfg))
}

/// `source` recorded on an OAuth account: `reauth` when the login replaced an existing
/// account's credential, otherwise how it was added (`login` / `import`).
fn oauth_source(added_by: &str, reauth: bool) -> String {
    if reauth { "reauth" } else { added_by }.to_string()
}

/// `TEAMCLAUDE_*` variables of `vars`: a child CLI (e.g. `codex login`) must not inherit the
/// proxy's pool/config pins.
fn teamclaude_env_keys(vars: impl IntoIterator<Item = (OsString, OsString)>) -> Vec<OsString> {
    vars.into_iter()
        .map(|(k, _)| k)
        .filter(|k| k.to_str().is_some_and(|s| s.starts_with("TEAMCLAUDE_")))
        .collect()
}

async fn run_codex_cli_login(
    device_auth: bool,
    tx: &mpsc::UnboundedSender<LoginStreamEvent>,
) -> Result<teamproxy_core::providers::codex::CodexCredentials, String> {
    let codex_bin = resolve_codex_cli_bin();
    // A fresh private (0700) `CODEX_HOME` under the config dir, never the shared system temp dir:
    // the login writes a live credential there.
    let tmp_dir = run_blocking("임시 폴더 생성", || {
        create_unique_private_dir(&private_temp_root(), "codex-login-")
            .map_err(|e| format!("Codex 로그인 임시 폴더 생성 실패: {e}"))
    })
    .await?;
    // Removed on success, failure and cancellation alike (the dir holds a fresh auth.json).
    let tmp_guard = TempDirGuard(tmp_dir.clone());
    let mut args = vec![
        "login".to_string(),
        "-c".to_string(),
        "cli_auth_credentials_store=\"file\"".to_string(),
    ];
    if device_auth {
        args.push("--device-auth".to_string());
    }

    let mut codex_cmd = tokio::process::Command::new(&codex_bin);
    teamproxy_platform::configure_hidden_tokio_command(&mut codex_cmd);
    for key in teamclaude_env_keys(std::env::vars_os()) {
        codex_cmd.env_remove(key);
    }
    // `kill_on_drop`: cancelling the login (modal closed) drops this future and must not leave
    // a `codex login` process holding its localhost callback port.
    let mut child = codex_cmd
        .args(&args)
        .env("CODEX_HOME", &tmp_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Codex CLI 실행 실패({}): {e}", codex_bin.display()))?;

    let state = Arc::new(Mutex::new((Option::<String>::None, Option::<String>::None, false)));

    let parse_line = {
        let tx = tx.clone();
        let state = state.clone();
        move |line: &str| {
            let clean = strip_ansi(line);
            let mut guard = match state.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(url) = extract_https_url(&clean) {
                guard.0 = Some(url);
            }
            if let Some(code) = extract_device_code(&clean) {
                guard.1 = Some(code);
            }
            if let Some(url) = guard.0.clone() {
                if !guard.2 {
                    let _ = open_browser(&url);
                    guard.2 = true;
                }
                let _ = tx.send(LoginStreamEvent::AuthUrl {
                    url,
                    user_code: guard.1.clone(),
                    supports_manual_code: false,
                });
            }
        }
    };

    let stdout_task = child.stdout.take().map(|out| {
        let parse = parse_line.clone();
        AbortOnDrop(tokio::spawn(async move {
            let mut lines = BufReader::new(out).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                parse(&l);
            }
        }))
    });
    let stderr_task = child.stderr.take().map(|err| {
        let parse = parse_line;
        AbortOnDrop(tokio::spawn(async move {
            let mut lines = BufReader::new(err).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                parse(&l);
            }
        }))
    });

    let status = child.wait().await.map_err(|e| e.to_string())?;
    if let Some(mut t) = stdout_task {
        let _ = (&mut t.0).await;
    }
    if let Some(mut t) = stderr_task {
        let _ = (&mut t.0).await;
    }

    let auth_path = tmp_dir.join("auth.json");
    let res = if status.success() {
        import_codex_credentials(&auth_path.to_string_lossy()).map_err(|e| e.to_string())
    } else {
        Err(format!("Codex 로그인이 종료되었습니다 (코드 {:?}).", status.code()))
    };
    drop(tmp_guard);
    res
}

/// Write an imported/logged-in OAuth credential into `accounts`. For a re-authentication the
/// identity must match `reauth_target` and the plan must land on that exact entry; otherwise
/// a different account's tokens would silently overwrite it (or be added as a new one).
/// Returns the saved account name and the same account's replaced refresh token (for Codex
/// revocation; `None` when the replaced entry is not proven to be the account that logged in).
fn apply_oauth_import(
    accounts: &mut Vec<AccountConfig>,
    mut input: OAuthImportInput,
    reauth_target: Option<&str>,
) -> Result<(String, Option<String>)> {
    let target_idx = match reauth_target {
        Some(target) => {
            verify_reauth_identity(accounts, target, &input)?;
            // The reauth keeps the target's name; it is never renamed by the login.
            input.preferred_name = Some(target.to_string());
            accounts.iter().position(|a| a.name == target)
        }
        None => None,
    };
    let planned = place_oauth_import(accounts, input)?;
    if let Some(target) = reauth_target {
        if planned.index != target_idx {
            return Err(anyhow!(
                "로그인한 계정이 재인증 대상 \"{target}\"과 다른 항목에 해당해 저장하지 않았습니다."
            ));
        }
    }
    let name = planned.account.name.clone();
    let previous = planned.previous_refresh_token;
    match planned.index {
        Some(i) => accounts[i] = planned.account,
        None => accounts.push(planned.account),
    }
    Ok((name, previous))
}

/// The re-authentication target exists, is an OAuth account, and is the account that logged in
/// (`ensure_reauth_identity`, the same rule and messages as CLI `reauth`).
fn verify_reauth_identity(
    accounts: &[AccountConfig],
    target: &str,
    input: &OAuthImportInput,
) -> Result<()> {
    let acct = accounts
        .iter()
        .find(|a| a.name == target)
        .ok_or_else(|| anyhow!("재인증할 계정 \"{target}\"을 찾을 수 없습니다."))?;
    if acct.account_type == "apikey" || acct.account_type == "api_key" {
        return Err(anyhow!("계정 \"{target}\"은 API 키 계정이라 재인증 대상이 아닙니다."));
    }
    ensure_reauth_identity(acct, input)
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for ch in chars.by_ref() {
                if ch.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The first `https://` address on a `codex login` output line: the sign-in page. The CLI's own
/// callback address (`http://localhost:1455`) is not a page to open.
fn extract_https_url(line: &str) -> Option<String> {
    for tok in line.split_whitespace() {
        let cleaned = tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '"' | '\'' | ','));
        if cleaned.starts_with("https://") {
            return Some(cleaned.to_string());
        }
    }
    None
}

fn extract_device_code(line: &str) -> Option<String> {
    for tok in line.split_whitespace() {
        let cleaned = tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '"' | '\'' | '.' | ','));
        if let Some((a, b)) = cleaned.split_once('-') {
            if (4..=5).contains(&a.len())
                && (4..=5).contains(&b.len())
                && a.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                && b.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            {
                return Some(cleaned.to_string());
            }
        }
    }
    None
}

pub async fn import_existing_cli_account(
    pool: PoolKind,
    preferred_name: Option<String>,
    file_override: Option<String>,
    reauth_target: Option<String>,
) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_or_create_config(&cfg_path, pool).map_err(|e| e.to_string())?;
    let reauth_target = reauth_target
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let clean_name = reauth_target.clone().or_else(|| {
        preferred_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    });
    let file = file_override
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    // Grok: the client id recorded in the imported auth file (used if a refresh is needed).
    let mut grok_client_id: Option<String> = None;

    let mut input = match pool {
        PoolKind::Anthropic => {
            let src = &file.clone().unwrap_or_else(claude_credentials_file);
            let creds = import_claude_credentials(src).map_err(|e| e.to_string())?;
            OAuthImportInput {
                preferred_name: clean_name,
                provider: PoolKind::Anthropic,
                source: oauth_source("import", reauth_target.is_some()),
                account_uuid: None,
                account_id: None,
                email: None,
                team_id: None,
                plan_type: creds.subscription_type,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: creds.refresh_token,
                id_token: None,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Codex => {
            let src = file.as_deref().unwrap_or("~/.codex/auth.json");
            let creds = import_codex_credentials(src).map_err(|e| e.to_string())?;
            OAuthImportInput {
                preferred_name: clean_name,
                provider: PoolKind::Codex,
                source: oauth_source("import", reauth_target.is_some()),
                account_uuid: Some(creds.account_uuid),
                account_id: Some(creds.account_id),
                email: creds.email,
                team_id: None,
                plan_type: creds.plan_type,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: creds.id_token,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Agy => {
            let creds = if let Some(ref f) = file {
                let raw = std::fs::read_to_string(expand_tilde(f)).map_err(|e| e.to_string())?;
                let stored = parse_agy_stored_login(&raw).map_err(|e| e.to_string())?;
                parse_agy_credentials(&stored).map_err(|e| e.to_string())?
            } else {
                read_agy_keychain_login().map_err(|e| e.to_string())?
            };
            OAuthImportInput {
                preferred_name: clean_name,
                provider: PoolKind::Agy,
                source: oauth_source("import", reauth_target.is_some()),
                account_uuid: Some(creds.account_uuid),
                account_id: None,
                email: creds.email,
                team_id: None,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: creds.id_token,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Grok => {
            let path = file.as_deref().map(expand_tilde);
            let creds = read_grok_auth_file(path.as_deref(), cfg.grok_oauth_client_id.as_deref())
                .map_err(|e| e.to_string())?;
            grok_client_id = creds.client_id.clone();
            OAuthImportInput {
                preferred_name: clean_name,
                provider: PoolKind::Grok,
                source: oauth_source("import", reauth_target.is_some()),
                account_uuid: creds.account_uuid,
                account_id: None,
                email: creds.email,
                team_id: creds.team_id,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: creds.id_token,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Cursor => {
            let path = file.as_deref().map(expand_tilde);
            let creds = read_cursor_local_login(path.as_deref()).map_err(|e| e.to_string())?;
            OAuthImportInput {
                preferred_name: clean_name,
                provider: PoolKind::Cursor,
                source: oauth_source("import", reauth_target.is_some()),
                account_uuid: creds.account_uuid,
                account_id: None,
                email: None,
                team_id: None,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: None,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Gateway => {
            return Err("게이트웨이 풀은 API 키 입력으로 추가하세요.".to_string());
        }
    };

    // Same metadata/refresh rule as CLI `import` (shared core function): Agy/Grok refresh only
    // when expiring within 5 minutes (so a valid Agy token needs no agy binary), Cursor rejects an
    // expired token, metadata lookups that fail keep the imported values.
    let enriched = enrich_oauth_input(pool, &cfg, &mut input, grok_client_id.as_deref())
        .await
        .map_err(|e| e.to_string())?;

    let mut saved_name = String::new();
    let updated = atomic_config_update(&cfg_path, pool, |c| {
        let (name, _previous) =
            apply_oauth_import(&mut c.accounts, input.clone(), reauth_target.as_deref())?;
        saved_name = name;
        // Cache the Agy OAuth client a refresh had to resolve (the account manager reuses it).
        if let Some((ref id, ref secret)) = enriched.agy_oauth_client {
            c.agy_oauth_client_id = Some(id.clone());
            c.agy_oauth_client_secret = Some(secret.clone());
        }
        Ok(())
    })
    .map_err(|e| e.to_string())?;

    let synced = sync_running_server(pool, &cfg_path, &updated).await;
    Ok(format!("기존 CLI 계정 \"{saved_name}\"을 가져왔습니다 ({}).", saved_suffix(synced)))
}

pub async fn add_api_key_account(
    pool: PoolKind,
    raw_name: String,
    raw_api_key: String,
) -> Result<String, String> {
    // Only the Claude pool routes plain API-key accounts (gateway keys go through
    // `add_gateway_account`); other pools would save an account the server can never use.
    if pool != PoolKind::Anthropic {
        return Err(format!(
            "{} 풀은 API 키 계정 추가를 지원하지 않습니다. 브라우저 로그인 또는 기존 CLI 가져오기를 사용하세요.",
            pool_display_label(pool)
        ));
    }
    let name = raw_name.trim().to_string();
    let api_key = raw_api_key.trim().to_string();
    if name.is_empty() {
        return Err("계정 이름을 입력하세요.".to_string());
    }
    if api_key.is_empty() {
        return Err("API 키를 입력하세요.".to_string());
    }
    let cfg_path = get_config_path(Some(pool));
    let updated = atomic_config_update(&cfg_path, pool, |c| {
        if c.accounts.iter().any(|a| a.name == name) {
            return Err(anyhow!("계정 이름 \"{name}\"이 이미 존재합니다."));
        }
        c.accounts.push(AccountConfig {
            name: name.clone(),
            account_type: "apikey".to_string(),
            api_key: Some(api_key.clone()),
            enabled: Some(true),
            source: Some("api".to_string()),
            ..Default::default()
        });
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let synced = sync_running_server(pool, &cfg_path, &updated).await;
    Ok(format!("API 키 계정 \"{name}\"을 추가했습니다 ({}).", saved_suffix(synced)))
}

/// Where an import without a path reads from, as the import tab says it.
pub fn default_import_hint(pool: PoolKind) -> String {
    match pool {
        PoolKind::Anthropic => return claude_credentials_file(),
        PoolKind::Codex => "~/.codex/auth.json",
        PoolKind::Agy => "시스템 키체인(Antigravity) 또는 JSON 파일",
        PoolKind::Grok => "~/.grok/auth.json",
        PoolKind::Cursor => "시스템 키체인(Cursor) 또는 auth.json",
        PoolKind::Gateway => "게이트웨이 풀은 프리셋 + API 키로 직접 추가합니다",
    }
    .to_string()
}

// ── Gemini web MCP (Google screen card) ──────────────────────────────────

/// Our entry in Antigravity's MCP config, as the card shows it: `Ok(None)` = no TeamProxy CLI
/// was found (nothing to register or compare with), `Err` = the config could not be read.
pub type GeminiMcpRegistration = Result<Option<Registration>, String>;

/// One read of the card's state: registration (read only), whether EGO is installed (a path
/// lookup, no browser started), registered accounts (read only), Antigravity relay status, and
/// the global always-relay default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiMcpStatusVm {
    pub registration: GeminiMcpRegistration,
    pub ego_installed: bool,
    pub accounts: Result<Vec<AccountPublicView>, String>,
    pub relay: RelayStatus,
    pub relay_default: RelaySessionState,
}

/// Result of the idempotent MCP registration step run after a successful EGO account scan
/// (`ready > 0`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanMcpSetup {
    /// No ready account: registration was not even looked at (only an installed relay is refreshed).
    NotRun,
    /// Already registered & active (`Registration::is_active()`): no write performed.
    AlreadyConfigured,
    /// Was missing; registered via `write_gemini_registration`.
    Registered,
    /// Existing TeamProxy entry pointed to another binary; re-registered via
    /// `write_gemini_registration`.
    Reregistered,
    /// Registered for this binary, but turned off in Antigravity (`"disabled": true`).
    /// Treated as a non-error user switch: never overwritten and does not stop relay setup.
    DisabledInAntigravity,
    /// Failed or remained inactive (conflict, broken JSON, symlink, or missing CLI).
    /// Error text is scrubbed via `scrub_gemini_error`.
    Failed(String),
}

/// Result of the idempotent Antigravity relay plugin step run after MCP registration is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanRelaySetup {
    /// Plugin was missing (or disabled); installed & enabled via `gemini_relay::install`.
    Installed { model_commands: usize },
    /// Plugin was already installed & enabled; model commands refreshed via `refresh_if_installed`.
    Refreshed { model_commands: usize },
    /// `agy` CLI was not found; relay installation skipped with user-facing notice.
    SkippedNoAgy,
    /// `gemini_relay::install` failed (scrubbed error text).
    InstallFailed(String),
    /// `gemini_relay::refresh_if_installed` failed (scrubbed error text).
    RefreshFailed(String),
}

/// Combined idempotent MCP + relay setup outcome attached to a successful scan (`ready > 0`), or
/// the failed relay refresh of one without a ready account ([`ScanMcpSetup::NotRun`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiScanSetupOutcome {
    pub mcp: ScanMcpSetup,
    /// `None` when `mcp` failed (later steps never run after an earlier failure).
    pub relay: Option<ScanRelaySetup>,
}

impl GeminiScanSetupOutcome {
    pub fn has_error(&self) -> bool {
        matches!(self.mcp, ScanMcpSetup::Failed(_))
            || matches!(
                self.relay,
                Some(ScanRelaySetup::InstallFailed(_) | ScanRelaySetup::RefreshFailed(_))
            )
    }
}

/// Output of running the post-scan idempotent setup pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct GeminiScanSetupRun {
    pub registration: Option<GeminiMcpRegistration>,
    pub relay: Option<RelayStatus>,
    pub setup: Option<GeminiScanSetupOutcome>,
}

/// Result of the "EGO에서 계정 찾기" button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeminiAccountsScanOutcome {
    Done {
        accounts: Vec<AccountPublicView>,
        ready: usize,
        needs_login: usize,
        failed: usize,
        registration: Option<GeminiMcpRegistration>,
        relay: Option<Box<RelayStatus>>,
        setup: Option<GeminiScanSetupOutcome>,
    },
    Unavailable(String),
    Failed(String),
}

/// Result of the "사용량 새로고침" button on the Gemini web MCP card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeminiUsageRefreshOutcome {
    Done {
        accounts: Vec<AccountPublicView>,
        total: usize,
        updated: usize,
        failed: usize,
    },
    Unavailable(String),
    Failed(String),
}

/// Result of the "EGO 연결 확인" button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgoCheckOutcome {
    Ready { models: usize },
    /// EGO Browser is not installed.
    Unavailable(String),
    /// The user has to log in in the EGO window first.
    NeedsUser(String),
    Failed(String),
}

/// Maps a core `GeminiError` (its `kind()` and Korean `Display`) to the card's outcome.
pub fn ego_outcome_from_error(kind: &str, message: String) -> EgoCheckOutcome {
    match kind {
        "ego_unavailable" => EgoCheckOutcome::Unavailable(message),
        "needs_user" => EgoCheckOutcome::NeedsUser(message),
        _ => EgoCheckOutcome::Failed(message),
    }
}

/// Reads our entry at `path` for the CLI `exe` (never writes; no CLI = `Ok(None)`).
pub(crate) fn read_gemini_registration(path: &Path, exe: Option<&Path>) -> GeminiMcpRegistration {
    let Some(exe) = exe else {
        return Ok(None);
    };
    gemini_registration::status(path, exe)
        .map(Some)
        .map_err(|e| format!("{e:#}"))
}

/// Validates that `exe` is a persistent installed CLI binary suitable for recording in
/// `~/.gemini/config/mcp_config.json` (not App Translocation, DMG, temp folder, or dev build).
pub(crate) fn validate_mcp_cli_bin(exe: &Path) -> Result<(), String> {
    use teamproxy_core::updater::UnsupportedInstallReason as R;
    match teamproxy_platform::transient_exe_reason(exe) {
        Some(reason) => Err(match reason {
            R::MacAppTranslocation => "macOS 격리 실행(App Translocation) 경로는 MCP에 등록할 수 없습니다. TeamProxy.app을 응용 프로그램 폴더로 옮긴 뒤 다시 시도하세요.".to_string(),
            R::ReadOnlyVolume => "읽기 전용 볼륨(디스크 이미지 등)의 경로는 MCP에 등록할 수 없습니다. 응용 프로그램 폴더로 복사한 뒤 다시 시도하세요.".to_string(),
            R::TempFolder => "임시 폴더 경로의 바이너리는 MCP에 등록할 수 없습니다. 고정된 폴더에 설치한 뒤 다시 시도하세요.".to_string(),
            R::DevBuild => "개발 빌드(target/debug·target/release) 경로는 MCP에 등록할 수 없습니다. 정식 설치된 바이너리에서 다시 시도하세요.".to_string(),
            R::Unknown => "실행 파일 위치를 확인할 수 없어 MCP에 등록할 수 없습니다.".to_string(),
        }),
        None => Ok(()),
    }
}

fn select_persistent_cli_bin(candidates: impl IntoIterator<Item = PathBuf>) -> Result<PathBuf, String> {
    first_accepted_cli_bin(candidates, validate_mcp_cli_bin)
        .unwrap_or_else(|| Err("TeamProxy CLI를 찾지 못했습니다. 설치 탭에서 CLI를 먼저 설치하세요.".to_string()))
}

/// The CLI binary that command links and OS services may name: the first candidate that lasts
/// (an installed one on `PATH` stands in for the copy inside a disk image).
fn select_installable_cli_bin(candidates: impl IntoIterator<Item = PathBuf>) -> Result<PathBuf, String> {
    first_accepted_cli_bin(candidates, |exe| {
        teamproxy_platform::check_registrable_exe(exe).map_err(|e| e.to_string())
    })
    .unwrap_or_else(|| Err("teamproxy CLI 바이너리를 찾을 수 없습니다.".to_string()))
}

/// The first candidate `check` accepts, else why it refused the first one (`None`: no candidate).
fn first_accepted_cli_bin(
    candidates: impl IntoIterator<Item = PathBuf>,
    check: impl Fn(&Path) -> Result<(), String>,
) -> Option<Result<PathBuf, String>> {
    let mut first_err = None;
    for candidate in candidates {
        match check(&candidate) {
            Ok(()) => return Some(Ok(candidate)),
            Err(err) => first_err = first_err.or(Some(Err(err))),
        }
    }
    first_err
}

pub(crate) fn write_gemini_registration_validated(
    path: &Path,
    exe: Result<&Path, &str>,
    register: bool,
) -> GeminiMcpRegistration {
    if register {
        let exe = exe.map_err(str::to_string)?;
        validate_mcp_cli_bin(exe)?;
        write_gemini_registration(path, Some(exe), true)
    } else {
        write_gemini_registration(path, exe.ok(), false)
    }
}

/// "등록" (`register = true`) / "해제" on the config at `path`, then reads it back. `Err` = the
/// file was not changed (conflict, broken JSON, no CLI, …).
pub(crate) fn write_gemini_registration(
    path: &Path,
    exe: Option<&Path>,
    register: bool,
) -> GeminiMcpRegistration {
    if register {
        let Some(exe) = exe else {
            return Err("TeamProxy CLI를 찾지 못했습니다. 설치 탭에서 CLI를 먼저 설치하세요.".to_string());
        };
        gemini_registration::register(path, exe).map_err(|e| format!("{e:#}"))?;
    } else {
        gemini_registration::unregister(path).map_err(|e| format!("{e:#}"))?;
    }
    read_gemini_registration(path, exe)
}

/// Strips local filesystem paths and credentials from error strings shown on the card/toasts.
fn scrub_gemini_error(raw: String, paths: &[&Path], placeholder: &str) -> String {
    let mut needles: Vec<String> = Vec::new();
    for path in paths {
        for ancestor in path.ancestors().take(3) {
            if ancestor.parent().is_none() {
                continue;
            }
            let s = ancestor.display().to_string();
            if s.len() > 3 && !needles.contains(&s) {
                needles.push(s);
            }
        }
    }
    needles.sort_by_key(|s| std::cmp::Reverse(s.len()));
    let mut out = raw;
    for needle in &needles {
        out = out.replace(needle, placeholder);
    }
    redact_log_line(&out)
}

/// Reads the saved Gemini web accounts registry at `path` (never writes, never starts EGO).
pub(crate) fn read_gemini_accounts(path: &Path) -> Result<Vec<AccountPublicView>, String> {
    match AccountsRegistry::read(path) {
        Ok(Some(reg)) => Ok(reg.public_views()),
        Ok(None) => Ok(Vec::new()),
        Err(e) => Err(scrub_gemini_error(format!("{e:#}"), &[path], "계정 등록부")),
    }
}

fn format_relay_refreshed(model_commands: usize) -> String {
    if model_commands > 0 {
        format!("명령 갱신({model_commands}개)")
    } else {
        "명령 갱신".to_string()
    }
}

/// Formats the single status line shared by the scan toast and the Gemini web MCP card.
/// Returns `(line, is_error)`.
pub(crate) fn format_gemini_scan_summary(
    ready: usize,
    needs_login: usize,
    failed: usize,
    setup: Option<&GeminiScanSetupOutcome>,
) -> (String, bool) {
    let setup_ran = setup.is_some_and(|s| s.mcp != ScanMcpSetup::NotRun);
    let mut parts = if setup_ran {
        vec![format!("계정 {ready}개")]
    } else {
        let total = ready + needs_login + failed;
        vec![format!("프로필 {total}개 확인됨"), format!("정상 {ready}")]
    };
    if needs_login > 0 {
        parts.push(format!("로그인 필요 {needs_login}"));
    }
    if failed > 0 {
        parts.push(format!("오류 {failed}"));
    }
    let Some(setup) = setup else {
        return (parts.join(" · "), false);
    };

    match (&setup.mcp, &setup.relay) {
        // The words of CLI `accounts scan`.
        (ScanMcpSetup::NotRun, Some(ScanRelaySetup::RefreshFailed(err))) => {
            parts.push(format!("중계 플러그인 모델 목록 갱신에 실패했습니다: {err}"));
        }
        (ScanMcpSetup::NotRun, _) => {}
        (ScanMcpSetup::Failed(err), _) => {
            parts.push(format!("MCP 등록 실패: {err}"));
        }
        (ScanMcpSetup::AlreadyConfigured, Some(ScanRelaySetup::Refreshed { model_commands })) => {
            parts.push("이미 설정됨".to_string());
            parts.push(format_relay_refreshed(*model_commands));
        }
        (ScanMcpSetup::AlreadyConfigured, Some(ScanRelaySetup::RefreshFailed(err))) => {
            parts.push("이미 설정됨".to_string());
            parts.push(format!("중계 명령 갱신 실패: {err}"));
        }
        (mcp, relay) => {
            match mcp {
                ScanMcpSetup::AlreadyConfigured => parts.push("MCP 이미 등록됨".to_string()),
                ScanMcpSetup::Registered => parts.push("MCP 등록함".to_string()),
                ScanMcpSetup::Reregistered => parts.push("MCP 다시 등록함".to_string()),
                ScanMcpSetup::DisabledInAntigravity => {
                    parts.push("MCP는 Antigravity에서 꺼 둠(직접 켜기 필요)".to_string())
                }
                ScanMcpSetup::NotRun | ScanMcpSetup::Failed(_) => unreachable!(),
            }
            if let Some(relay_step) = relay {
                match relay_step {
                    ScanRelaySetup::Installed { model_commands } => {
                        if *model_commands > 0 {
                            parts.push(format!("중계 설치함(명령 {model_commands}개)"));
                        } else {
                            parts.push("중계 설치함".to_string());
                        }
                    }
                    ScanRelaySetup::Refreshed { model_commands } => {
                        parts.push(format_relay_refreshed(*model_commands));
                    }
                    ScanRelaySetup::SkippedNoAgy => {
                        parts.push("Antigravity가 없어 중계 설치를 건너뜀".to_string());
                    }
                    ScanRelaySetup::InstallFailed(err) => {
                        parts.push(format!("중계 설치 실패: {err}"));
                    }
                    ScanRelaySetup::RefreshFailed(err) => {
                        parts.push(format!("중계 명령 갱신 실패: {err}"));
                    }
                }
            }
        }
    }
    (parts.join(" · "), setup.has_error())
}

/// Formats the single status line shared by the usage-refresh toast and the Gemini web MCP card.
/// Returns `(line, is_error)`.
pub(crate) fn format_gemini_usage_refresh_summary(
    total: usize,
    updated: usize,
    failed: usize,
) -> (String, bool) {
    if total == 0 {
        return ("사용량을 확인할 등록 계정이 없습니다.".to_string(), false);
    }
    if failed == 0 {
        return (
            format!("사용량 새로고침 완료 · {updated}/{total}개 갱신"),
            false,
        );
    }
    if updated == 0 {
        return (
            format!("사용량을 읽지 못함 · 실패 {failed}/{total}개"),
            true,
        );
    }
    (
        format!("사용량 일부 갱신 · 성공 {updated}/{total} · 실패 {failed}"),
        true,
    )
}

/// Idempotent post-scan setup (MCP registration + Antigravity relay plugin install/refresh).
///
/// Reuses the exact card paths (`read_gemini_registration`, `write_gemini_registration`,
/// `gemini_relay::status`, `gemini_relay::install`, `gemini_relay::refresh_if_installed`).
/// Stops immediately when `ready == 0` or when MCP registration fails (conflict, broken JSON,
/// symlink, or missing CLI); when our entry is already current but turned off in Antigravity
/// (`"disabled": true`), leaves it untouched, reports `ScanMcpSetup::DisabledInAntigravity`, and
/// continues to the relay step; skips relay when `agy` is absent, scrubs all error text with
/// `scrub_gemini_error`, and never touches `gemini-relay-default.json`.
pub(crate) fn run_gemini_scan_setup_with(
    ready: usize,
    mcp_path: &Path,
    exe: Option<&Path>,
    sensitive_paths: &[&Path],
    relay_status_fn: impl FnOnce() -> RelayStatus,
    relay_install_fn: impl FnOnce(&Path) -> Result<RelayStatus>,
    relay_refresh_fn: impl FnOnce(&Path) -> Result<Option<RelayStatus>>,
) -> GeminiScanSetupRun {
    if ready == 0 {
        return GeminiScanSetupRun::default();
    }

    let mut mcp_sensitive: Vec<&Path> = vec![mcp_path];
    if let Some(e) = exe {
        mcp_sensitive.push(e);
    }

    let Some(exe_path) = exe else {
        let err = match write_gemini_registration(mcp_path, None, true) {
            Err(e) => scrub_gemini_error(e, &mcp_sensitive, "MCP 설정"),
            Ok(_) => {
                "TeamProxy CLI를 찾지 못했습니다. 설치 탭에서 CLI를 먼저 설치하세요.".to_string()
            }
        };
        return GeminiScanSetupRun {
            registration: Some(Ok(None)),
            relay: None,
            setup: Some(GeminiScanSetupOutcome {
                mcp: ScanMcpSetup::Failed(err),
                relay: None,
            }),
        };
    };

    let current_reg = read_gemini_registration(mcp_path, Some(exe_path));
    let (final_reg, mcp_step) = match &current_reg {
        Ok(Some(reg)) if reg.is_active() => (
            Some(Ok(Some(reg.clone()))),
            ScanMcpSetup::AlreadyConfigured,
        ),
        Ok(Some(reg @ Registration::Registered { current: true, disabled: true })) => (
            Some(Ok(Some(reg.clone()))),
            ScanMcpSetup::DisabledInAntigravity,
        ),
        _ => {
            let was_outdated = matches!(
                current_reg,
                Ok(Some(Registration::Registered { current: false, .. }))
            );
            match write_gemini_registration(mcp_path, Some(exe_path), true) {
                Ok(Some(after)) if after.is_active() => (
                    Some(Ok(Some(after))),
                    if was_outdated {
                        ScanMcpSetup::Reregistered
                    } else {
                        ScanMcpSetup::Registered
                    },
                ),
                Ok(Some(after @ Registration::Registered { current: true, disabled: true })) => (
                    Some(Ok(Some(after))),
                    ScanMcpSetup::DisabledInAntigravity,
                ),
                Ok(Some(after)) => {
                    let reason = scrub_gemini_error(after.label_ko(), &mcp_sensitive, "MCP 설정");
                    return GeminiScanSetupRun {
                        registration: Some(Ok(Some(after))),
                        relay: None,
                        setup: Some(GeminiScanSetupOutcome {
                            mcp: ScanMcpSetup::Failed(reason),
                            relay: None,
                        }),
                    };
                }
                Ok(None) => {
                    return GeminiScanSetupRun {
                        registration: Some(Ok(None)),
                        relay: None,
                        setup: Some(GeminiScanSetupOutcome {
                            mcp: ScanMcpSetup::Failed(
                                "TeamProxy CLI를 찾지 못했습니다. 설치 탭에서 CLI를 먼저 설치하세요."
                                    .to_string(),
                            ),
                            relay: None,
                        }),
                    };
                }
                Err(err) => {
                    let scrubbed = scrub_gemini_error(err, &mcp_sensitive, "MCP 설정");
                    let observed_reg = match current_reg {
                        Ok(Some(reg @ Registration::Conflict { .. })) => Some(Ok(Some(reg))),
                        Err(_) => Some(Err(scrubbed.clone())),
                        _ => None,
                    };
                    return GeminiScanSetupRun {
                        registration: observed_reg,
                        relay: None,
                        setup: Some(GeminiScanSetupOutcome {
                            mcp: ScanMcpSetup::Failed(scrubbed),
                            relay: None,
                        }),
                    };
                }
            }
        }
    };

    let mut relay_sensitive: Vec<&Path> = sensitive_paths.to_vec();
    relay_sensitive.push(exe_path);

    let cur_relay = relay_status_fn();
    if !cur_relay.agy_available {
        return GeminiScanSetupRun {
            registration: final_reg,
            relay: Some(cur_relay),
            setup: Some(GeminiScanSetupOutcome {
                mcp: mcp_step,
                relay: Some(ScanRelaySetup::SkippedNoAgy),
            }),
        };
    }

    if let Some(ref status_err) = cur_relay.status_error {
        let scrubbed = scrub_gemini_error(status_err.clone(), &relay_sensitive, "중계 플러그인 경로");
        return GeminiScanSetupRun {
            registration: final_reg,
            relay: Some(cur_relay),
            setup: Some(GeminiScanSetupOutcome {
                mcp: mcp_step,
                relay: Some(ScanRelaySetup::RefreshFailed(scrubbed)),
            }),
        };
    }

    if cur_relay.installed && cur_relay.enabled {
        match relay_refresh_fn(exe_path) {
            Ok(Some(st)) => {
                let count = st.model_commands.len();
                GeminiScanSetupRun {
                    registration: final_reg,
                    relay: Some(st),
                    setup: Some(GeminiScanSetupOutcome {
                        mcp: mcp_step,
                        relay: Some(ScanRelaySetup::Refreshed {
                            model_commands: count,
                        }),
                    }),
                }
            }
            Ok(None) => GeminiScanSetupRun {
                registration: final_reg,
                relay: None,
                setup: Some(GeminiScanSetupOutcome {
                    mcp: mcp_step,
                    relay: None,
                }),
            },
            Err(e) => {
                let scrubbed =
                    scrub_gemini_error(format!("{e:#}"), &relay_sensitive, "중계 플러그인 경로");
                GeminiScanSetupRun {
                    registration: final_reg,
                    relay: Some(cur_relay),
                    setup: Some(GeminiScanSetupOutcome {
                        mcp: mcp_step,
                        relay: Some(ScanRelaySetup::RefreshFailed(scrubbed)),
                    }),
                }
            }
        }
    } else {
        match relay_install_fn(exe_path) {
            Ok(st) => {
                let count = st.model_commands.len();
                GeminiScanSetupRun {
                    registration: final_reg,
                    relay: Some(st),
                    setup: Some(GeminiScanSetupOutcome {
                        mcp: mcp_step,
                        relay: Some(ScanRelaySetup::Installed {
                            model_commands: count,
                        }),
                    }),
                }
            }
            Err(e) => {
                let scrubbed =
                    scrub_gemini_error(format!("{e:#}"), &relay_sensitive, "중계 플러그인 경로");
                GeminiScanSetupRun {
                    registration: final_reg,
                    relay: Some(cur_relay),
                    setup: Some(GeminiScanSetupOutcome {
                        mcp: mcp_step,
                        relay: Some(ScanRelaySetup::InstallFailed(scrubbed)),
                    }),
                }
            }
        }
    }
}

/// When a scan finds zero ready accounts (`scan.ready == 0`), never auto-register MCP or freshly
/// install the relay plugin, but still refresh an already-installed relay plugin so stale
/// `/gemini-web-<model>` shortcuts are pruned (matching CLI `accounts scan`, which also tells when
/// that failed).
pub(crate) fn refresh_installed_relay_on_zero_ready(
    exe: Option<&Path>,
    sensitive_paths: &[&Path],
    relay_refresh_fn: impl FnOnce(&Path) -> Result<Option<RelayStatus>>,
) -> GeminiScanSetupRun {
    let Some(exe_path) = exe else {
        return GeminiScanSetupRun::default();
    };
    match relay_refresh_fn(exe_path) {
        Ok(relay) => GeminiScanSetupRun {
            relay,
            ..Default::default()
        },
        Err(e) => {
            let mut sensitive = sensitive_paths.to_vec();
            sensitive.push(exe_path);
            zero_ready_relay_refresh_failed(scrub_gemini_error(
                format!("{e:#}"),
                &sensitive,
                "중계 플러그인 경로",
            ))
        }
    }
}

fn zero_ready_relay_refresh_failed(err: String) -> GeminiScanSetupRun {
    GeminiScanSetupRun {
        setup: Some(GeminiScanSetupOutcome {
            mcp: ScanMcpSetup::NotRun,
            relay: Some(ScanRelaySetup::RefreshFailed(err)),
        }),
        ..Default::default()
    }
}

/// Maps the core multi-profile scan result and post-scan setup run into the card outcome.
pub(crate) fn scan_outcome_from_result_with_setup(
    result: Result<ScanResult, GeminiError>,
    setup_run: GeminiScanSetupRun,
) -> GeminiAccountsScanOutcome {
    match result {
        Ok(res) => GeminiAccountsScanOutcome::Done {
            accounts: res.registry.public_views(),
            ready: res.ready,
            needs_login: res.needs_login,
            failed: res.failed,
            registration: setup_run.registration,
            relay: setup_run.relay.map(Box::new),
            setup: setup_run.setup,
        },
        Err(e @ GeminiError::EgoUnavailable) => {
            GeminiAccountsScanOutcome::Unavailable(e.to_string())
        }
        Err(e) => {
            let accounts_path = gemini_accounts::accounts_path();
            GeminiAccountsScanOutcome::Failed(scrub_gemini_error(
                e.to_string(),
                &[accounts_path.as_path()],
                "계정 등록부",
            ))
        }
    }
}

/// Maps the core multi-profile scan result into the card outcome.
pub(crate) fn scan_outcome_from_result(
    result: Result<ScanResult, GeminiError>,
) -> GeminiAccountsScanOutcome {
    scan_outcome_from_result_with_setup(result, GeminiScanSetupRun::default())
}

/// Maps the core usage refresh result into the card outcome, scrubbing any local paths or secrets.
pub(crate) fn usage_refresh_outcome_from_result(
    result: Result<UsageRefreshResult, GeminiError>,
) -> GeminiUsageRefreshOutcome {
    match result {
        Ok(res) => GeminiUsageRefreshOutcome::Done {
            accounts: res.registry.public_views(),
            total: res.total,
            updated: res.updated,
            failed: res.failed,
        },
        Err(e @ GeminiError::EgoUnavailable) => {
            GeminiUsageRefreshOutcome::Unavailable(e.to_string())
        }
        Err(e) => {
            let accounts_path = gemini_accounts::accounts_path();
            GeminiUsageRefreshOutcome::Failed(scrub_gemini_error(
                e.to_string(),
                &[accounts_path.as_path()],
                "계정 등록부",
            ))
        }
    }
}

pub(crate) fn set_gemini_account_enabled_at(
    path: &Path,
    profile_id: &str,
    enabled: bool,
) -> Result<Vec<AccountPublicView>, String> {
    AccountsRegistry::set_enabled_at(path, profile_id, enabled)
        .map(|reg| reg.public_views())
        .map_err(|e| scrub_gemini_error(e.to_string(), &[path], "계정 등록부"))
}

pub(crate) fn set_gemini_account_priority_at(
    path: &Path,
    profile_id: &str,
    priority: usize,
) -> Result<Vec<AccountPublicView>, String> {
    AccountsRegistry::set_priority_at(path, profile_id, priority)
        .map(|reg| reg.public_views())
        .map_err(|e| scrub_gemini_error(e.to_string(), &[path], "계정 등록부"))
}

/// Reads the global always-relay default under `config_dir` (read only, fail-open to OFF;
/// never writes files and never starts EGO or `agy`).
pub(crate) fn read_gemini_relay_default_at(config_dir: &Path) -> RelaySessionState {
    gemini_relay::read_default_state_or_off(config_dir)
}

/// Persists the global always-relay `enabled` flag under `config_dir` inside a single locked
/// read-modify-write, preserving any existing `account`, `model`, and `effort` preferences and
/// failing without overwriting if the file is unreadable or corrupt.
pub(crate) fn set_gemini_relay_default_enabled_at(
    config_dir: &Path,
    enabled: bool,
) -> Result<RelaySessionState, String> {
    toggle_gemini_relay_default_at(config_dir, Some(enabled))
}

/// Toggles the global always-relay default under `config_dir` using the same locked core helper as
/// the card switch. When `target` is `None` (state not yet synced into UI), flips the current
/// on-disk value.
pub(crate) fn toggle_gemini_relay_default_at(
    config_dir: &Path,
    target: Option<bool>,
) -> Result<RelaySessionState, String> {
    let path = gemini_relay::relay_default_path(config_dir);
    gemini_relay::set_default_enabled_with(config_dir, target, teamproxy_core::config::now_ms())
        .map_err(|e| scrub_gemini_error(format!("{e:#}"), &[path.as_path()], "항상 중계 설정"))
}

/// Card status for the Google screen: registration read + EGO installed + saved accounts + relay
/// status + global always-relay default (no browser launch, no file writes).
pub async fn gemini_mcp_status() -> GeminiMcpStatusVm {
    tokio::task::spawn_blocking(|| GeminiMcpStatusVm {
        registration: read_gemini_registration(
            &gemini_registration::config_path(),
            find_persistent_teamproxy_cli_bin().ok().as_deref(),
        ),
        ego_installed: teamproxy_platform::find_ego_browser().is_some(),
        accounts: read_gemini_accounts(&gemini_accounts::accounts_path()),
        relay: gemini_relay::status(),
        relay_default: read_gemini_relay_default_at(&teamproxy_platform::default_config_dir()),
    })
    .await
    .unwrap_or_else(|e| GeminiMcpStatusVm {
        registration: Err(format!("상태 확인 작업 실패: {e}")),
        ego_installed: false,
        accounts: Err(format!("계정 목록 확인 작업 실패: {e}")),
        relay: RelayStatus {
            plugin_name: gemini_relay::PLUGIN_NAME.to_string(),
            agy_available: false,
            staged: false,
            installed: false,
            enabled: false,
            detail: "중계 상태 확인 작업 실패".to_string(),
            model_commands: Vec::new(),
            status_error: Some("중계 상태 확인 작업 실패".to_string()),
        },
        relay_default: RelaySessionState::default(),
    })
}

/// "등록" (`register = true`) / "해제": writes the Antigravity MCP config, then reads it back.
pub async fn gemini_mcp_set_registered(register: bool) -> GeminiMcpRegistration {
    tokio::task::spawn_blocking(move || {
        let cli = find_persistent_teamproxy_cli_bin();
        write_gemini_registration_validated(
            &gemini_registration::config_path(),
            cli.as_deref().map_err(String::as_str),
            register,
        )
    })
    .await
    .map_err(|e| format!("등록 작업 실패: {e}"))?
}

/// "EGO 연결 확인": only ever runs from the button.
pub async fn gemini_ego_check() -> EgoCheckOutcome {
    match teamproxy_core::gemini_mcp::connect_check().await {
        Ok(models) => EgoCheckOutcome::Ready { models: models.len() },
        Err(e) => ego_outcome_from_error(e.kind(), e.to_string()),
    }
}

/// "EGO에서 계정 찾기": only ever runs from the button.
///
/// When at least one ready account is found, idempotently ensures MCP registration and
/// Antigravity relay plugin installation/refresh without touching the global always-relay default.
pub async fn gemini_accounts_scan() -> GeminiAccountsScanOutcome {
    match teamproxy_core::gemini_mcp::scan_ego_accounts(true).await {
        Ok(scan) if scan.ready == 0 => {
            let registry = scan.registry.clone();
            let setup_run = tokio::task::spawn_blocking(move || {
                let exe = find_persistent_teamproxy_cli_bin().ok();
                let plugin_dir = gemini_relay::default_plugin_dir();
                let agy_bin = gemini_relay::find_agy_bin();
                let sensitive: Vec<&Path> =
                    std::iter::once(plugin_dir.as_path()).chain(agy_bin.as_deref()).collect();
                refresh_installed_relay_on_zero_ready(exe.as_deref(), &sensitive, |exe_path| {
                    gemini_relay::refresh_if_installed(exe_path, &registry)
                })
            })
            .await
            .unwrap_or_else(|e| zero_ready_relay_refresh_failed(e.to_string()));
            scan_outcome_from_result_with_setup(Ok(scan), setup_run)
        }
        Ok(scan) => {
            let ready = scan.ready;
            let registry = scan.registry.clone();
            let setup_run = tokio::task::spawn_blocking(move || {
                let mcp_path = gemini_registration::config_path();
                let exe = match find_persistent_teamproxy_cli_bin() {
                    Ok(exe) => exe,
                    Err(err) => {
                        return GeminiScanSetupRun {
                            registration: None,
                            relay: None,
                            setup: Some(GeminiScanSetupOutcome {
                                mcp: ScanMcpSetup::Failed(err),
                                relay: None,
                            }),
                        };
                    }
                };
                let plugin_dir = gemini_relay::default_plugin_dir();
                let agy_bin = gemini_relay::find_agy_bin();
                let mut sensitive: Vec<&Path> = vec![plugin_dir.as_path()];
                if let Some(b) = agy_bin.as_deref() {
                    sensitive.push(b);
                }
                run_gemini_scan_setup_with(
                    ready,
                    &mcp_path,
                    Some(&exe),
                    &sensitive,
                    gemini_relay::status,
                    gemini_relay::install,
                    |exe_path| gemini_relay::refresh_if_installed(exe_path, &registry),
                )
            })
            .await
            .unwrap_or_else(|e| GeminiScanSetupRun {
                registration: None,
                relay: None,
                setup: (ready > 0).then(|| GeminiScanSetupOutcome {
                    mcp: ScanMcpSetup::Failed(format!("자동 설정 작업 실패: {e}")),
                    relay: None,
                }),
            });
            scan_outcome_from_result_with_setup(Ok(scan), setup_run)
        }
        Err(err) => scan_outcome_from_result(Err(err)),
    }
}

/// "사용량 새로고침": only ever runs from the card button (never from background ticks).
pub async fn gemini_usage_refresh() -> GeminiUsageRefreshOutcome {
    usage_refresh_outcome_from_result(
        teamproxy_core::gemini_mcp::refresh_ego_usage(None, true).await,
    )
}

/// Enables or disables one registered Gemini web account and returns updated public views.
pub async fn gemini_account_set_enabled(
    profile_id: String,
    enabled: bool,
) -> Result<Vec<AccountPublicView>, String> {
    tokio::task::spawn_blocking(move || {
        set_gemini_account_enabled_at(&gemini_accounts::accounts_path(), &profile_id, enabled)
    })
    .await
    .map_err(|e| format!("계정 상태 변경 작업 실패: {e}"))?
}

/// Moves one registered Gemini web account to `priority` (`1..=len`) and returns updated views.
pub async fn gemini_account_set_priority(
    profile_id: String,
    priority: usize,
) -> Result<Vec<AccountPublicView>, String> {
    tokio::task::spawn_blocking(move || {
        set_gemini_account_priority_at(&gemini_accounts::accounts_path(), &profile_id, priority)
    })
    .await
    .map_err(|e| format!("계정 순서 변경 작업 실패: {e}"))?
}

/// Installs (`install = true`) or uninstalls the Antigravity Gemini web relay plugin.
pub async fn gemini_relay_set_installed(install: bool) -> Result<RelayStatus, String> {
    tokio::task::spawn_blocking(move || {
        let plugin_dir = gemini_relay::default_plugin_dir();
        let agy_bin = gemini_relay::find_agy_bin();
        if install {
            let exe = find_persistent_teamproxy_cli_bin()?;
            let mut sensitive: Vec<&Path> = vec![plugin_dir.as_path(), exe.as_path()];
            if let Some(b) = agy_bin.as_deref() {
                sensitive.push(b);
            }
            gemini_relay::install(&exe).map_err(|e| {
                scrub_gemini_error(format!("{e:#}"), &sensitive, "중계 플러그인 경로")
            })
        } else {
            let mut sensitive: Vec<&Path> = vec![plugin_dir.as_path()];
            if let Some(b) = agy_bin.as_deref() {
                sensitive.push(b);
            }
            gemini_relay::uninstall().map_err(|e| {
                scrub_gemini_error(format!("{e:#}"), &sensitive, "중계 플러그인 경로")
            })
        }
    })
    .await
    .map_err(|e| format!("중계 모드 변경 작업 실패: {e}"))?
}

/// Enables (`enabled = true`) or disables the global always-relay default (never starts EGO or
/// `agy`).
pub async fn gemini_relay_set_default_enabled(enabled: bool) -> Result<RelaySessionState, String> {
    tokio::task::spawn_blocking(move || {
        set_gemini_relay_default_enabled_at(&teamproxy_platform::default_config_dir(), enabled)
    })
    .await
    .map_err(|e| format!("항상 중계 설정 저장 작업 실패: {e}"))?
}

/// Lightweight read-only poll of `gemini-relay-default.json` used by the 2-second GUI tick so
/// external CLI changes stay reflected in both the system tray checkmark and the card switch
/// without launching EGO or `agy`.
pub async fn gemini_relay_read_default() -> RelaySessionState {
    tokio::task::spawn_blocking(|| {
        read_gemini_relay_default_at(&teamproxy_platform::default_config_dir())
    })
    .await
    .unwrap_or_default()
}

/// Handles a click on the tray menu's "Gemini 웹 중계" check item: writes `gemini-relay-default.json`
/// through the exact same helper as the card switch and reads the relay plugin status so missing
/// plugin / missing `agy` guidance matches the card.
pub async fn gemini_relay_toggle_default_from_tray(
    target: Option<bool>,
) -> (Result<RelaySessionState, String>, RelayStatus) {
    tokio::task::spawn_blocking(move || {
        let saved = toggle_gemini_relay_default_at(&teamproxy_platform::default_config_dir(), target);
        let relay = gemini_relay::status();
        (saved, relay)
    })
    .await
    .unwrap_or_else(|e| {
        (
            Err(format!("항상 중계 설정 저장 작업 실패: {e}")),
            RelayStatus {
                plugin_name: gemini_relay::PLUGIN_NAME.to_string(),
                agy_available: false,
                staged: false,
                installed: false,
                enabled: false,
                detail: "중계 상태 확인 작업 실패".to_string(),
                model_commands: Vec::new(),
                status_error: Some("중계 상태 확인 작업 실패".to_string()),
            },
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn parses_live_teamproxy_status_contract() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-08T08:00:00Z")
            .unwrap()
            .timestamp_millis();
        let tp = json!({
            "pool": "claude",
            "manualAccount": { "name": "lt-1 [cine]", "n": 1 },
            "accounts": [
                {
                    "n": 1,
                    "name": "lt-1 [cine]",
                    "enabled": true,
                    "active": true,
                    "order": 2,
                    "state": "busy",
                    "usable": true,
                    "fiveHourWindow": false,
                    "weekly": { "pct": 75, "resetsAt": "2026-12-10T08:00:00Z" },
                    "fable": { "pct": 12, "resetsAt": "2026-12-10T08:00:00Z" }
                },
                {
                    "n": 2,
                    "name": "lt-2 [kimron]",
                    "enabled": true,
                    "active": false,
                    "order": 1,
                    "state": "limit",
                    "usable": false,
                    "fiveHourWindow": false,
                    "weekly": { "pct": 99, "resetsAt": "2026-12-08T10:00:00Z" }
                }
            ]
        });
        let cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        let (cards, active, manual, usable, _) =
            build_accounts_from_live(PoolKind::Anthropic, &tp, None, &cfg, now);
        assert_eq!(active.as_deref(), Some("lt-1 [cine]"));
        assert_eq!(manual.as_deref(), Some("lt-1 [cine]"));
        assert_eq!(usable, 1);
        assert_eq!(cards.len(), 2);
        let weekly = |c: &AccountCardVm| c.gauges.iter().find(|g| g.label == "주간(Wk)").unwrap().clone();
        // Usable accounts first (sorted by soonest reset time), unusable accounts below.
        assert_eq!(cards[0].name, "lt-1 [cine]");
        assert_eq!(cards[0].status_label, "수동");
        assert!(weekly(&cards[0]).reset_text.contains("2일"));
        assert_eq!(cards[1].name, "lt-2 [kimron]");
        assert_eq!(cards[1].status_label, "한도");
        assert!(weekly(&cards[1]).reset_text.contains("2시간"));
    }

    #[test]
    fn sorts_usable_accounts_by_soonest_reset_and_unusable_at_bottom() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-08T08:00:00Z")
            .unwrap()
            .timestamp_millis();
        let tp = json!({
            "pool": "claude",
            "accounts": [
                {
                    "n": 1,
                    "name": "usable-late",
                    "enabled": true,
                    "active": false,
                    "order": 4,
                    "state": "ready",
                    "usable": true,
                    "fiveHourWindow": false,
                    "weekly": { "pct": 10, "resetsAt": "2026-12-14T22:00:00Z" }
                },
                {
                    "n": 2,
                    "name": "limit-soon",
                    "enabled": true,
                    "active": false,
                    "order": 1,
                    "state": "limit",
                    "usable": false,
                    "fiveHourWindow": false,
                    "weekly": { "pct": 99, "resetsAt": "2026-12-08T13:00:00Z" }
                },
                {
                    "n": 3,
                    "name": "usable-earliest",
                    "enabled": true,
                    "active": true,
                    "order": 2,
                    "state": "busy",
                    "usable": true,
                    "fiveHourWindow": false,
                    "weekly": { "pct": 75, "resetsAt": "2026-12-12T12:00:00Z" }
                },
                {
                    "n": 4,
                    "name": "usable-mid",
                    "enabled": true,
                    "active": false,
                    "order": 3,
                    "state": "ready",
                    "usable": true,
                    "fiveHourWindow": false,
                    "weekly": { "pct": 20, "resetsAt": "2026-12-12T17:00:00Z" }
                },
                {
                    "n": 5,
                    "name": "disabled-acct",
                    "enabled": false,
                    "active": false,
                    "order": 5,
                    "state": "off",
                    "usable": false,
                    "fiveHourWindow": false
                }
            ]
        });
        let cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        let (cards, _, _, usable, _) =
            build_accounts_from_live(PoolKind::Anthropic, &tp, None, &cfg, now);
        assert_eq!(usable, 3);
        let names: Vec<&str> = cards.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "usable-earliest",
                "usable-mid",
                "usable-late",
                "limit-soon",
                "disabled-acct"
            ]
        );
    }

    #[tokio::test]
    async fn probe_pool_live_sends_api_key_header() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).to_lowercase();
            let authorized = req_text.contains("x-api-key: secret-key-123");
            let resp = if authorized {
                let body = r#"{"pool":"claude","accounts":[]}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                let body = r#"{"error":"unauthorized"}"#;
                format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            };
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let client = local_http_client(1500).unwrap();
        let ep = PoolControlEndpoint {
            base_url: format!("http://127.0.0.1:{port}"),
            api_key: Some("secret-key-123".to_string()),
            is_remote: false,
        };
        let res = probe_pool_live(&client, &ep, false).await;
        assert!(res.is_some());
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn resolve_pool_endpoint_uses_remote_client_and_probes_remote_accounts() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).to_lowercase();
            assert!(req_text.contains("x-api-key: remote-tok-999"));
            let body = r#"{"pool":"claude","accounts":[{"n":1,"name":"lt-1 [cine]","usable":true,"active":true,"state":"ready"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.client = Some(RemoteClientConfig {
            url: format!("http://127.0.0.1:{port}/"),
            token: "remote-tok-999".to_string(),
            extra: Default::default(),
        });
        let ep = resolve_pool_endpoint(Path::new("/tmp/nonexistent-tp.json"), &cfg).await;
        assert!(ep.is_remote);
        assert_eq!(ep.base_url, format!("http://127.0.0.1:{port}"));
        assert_eq!(ep.api_key.as_deref(), Some("remote-tok-999"));

        let client = local_http_client(1500).unwrap();
        let (tp_json, tc_json) = probe_pool_live(&client, &ep, true).await.unwrap();
        assert!(tc_json.is_none());
        assert_eq!(tp_json["accounts"].as_array().unwrap().len(), 1);
        assert_eq!(tp_json["accounts"][0]["name"], "lt-1 [cine]");
        srv.await.unwrap();
    }

    // ── Server identity before the proxy key (#126/#127) ────────────────────────────────────

    const LOCAL_KEY: &str = "local-proxy-key-must-not-leak";
    const LIVE_STATUS: &str = r#"{"pool":"claude","accounts":[]}"#;

    type PortReply = dyn Fn(u16, &str) -> (&'static str, String) + Send + Sync;

    /// Whatever holds a pool's port in a test: a loopback HTTP/1.1 listener that records every
    /// request (lowercased, headers included) before answering it with `reply(port, path)`.
    struct RecordingPort {
        port: u16,
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl RecordingPort {
        async fn start(
            reply: impl Fn(u16, &str) -> (&'static str, String) + Send + Sync + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let reply: std::sync::Arc<PortReply> = std::sync::Arc::new(reply);
            let task_seen = seen.clone();
            let task = tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let seen = task_seen.clone();
                    let reply = reply.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 4096];
                        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            match sock.read(&mut chunk).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let text = String::from_utf8_lossy(&buf).to_lowercase();
                        let path = text.split_whitespace().nth(1).unwrap_or("/").to_string();
                        seen.lock().unwrap().push(text);
                        let (status, body) = reply(port, &path);
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            Self { port, seen, task }
        }

        fn requests(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }

        fn identity_requests(&self) -> usize {
            self.requests()
                .iter()
                .filter(|r| r.starts_with("get /teamproxy/identity?nonce="))
                .count()
        }

        fn assert_never_saw_key(&self) {
            let reqs = self.requests();
            assert!(!reqs.is_empty(), "the port was never asked anything");
            for r in reqs {
                assert!(
                    !r.contains(&LOCAL_KEY.to_lowercase()),
                    "proxy key leaked: {r}"
                );
                assert!(
                    !r.contains("x-api-key") && !r.contains("authorization:"),
                    "credential sent: {r}"
                );
            }
        }
    }

    impl Drop for RecordingPort {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn nonce_of(path: &str) -> &str {
        path.split("nonce=").nth(1).unwrap_or("")
    }

    /// A 2.0.40-style answer to everything except the identity path: live status.
    fn status_or(identity: (&'static str, String), path: &str) -> (&'static str, String) {
        if path.starts_with("/teamproxy/identity") {
            identity
        } else {
            ("200 OK", LIVE_STATUS.to_string())
        }
    }

    fn identity_test_config(port: u16, key: Option<&str>) -> TeamProxyConfig {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.proxy.port = port;
        cfg.proxy.api_key = key.map(str::to_string);
        cfg
    }

    fn write_test_state(cfg_path: &Path, pid: u32, port: u16, identity_proof: Option<u8>) {
        teamproxy_core::config::write_server_state(
            cfg_path,
            &ServerStateFile {
                pid,
                port,
                provider: "anthropic".to_string(),
                started_at: "2026-12-19T00:00:00Z".to_string(),
                start_token: None,
                start_token_utc: None,
                lifecycle_id: Some(STATE_LIFE.to_string()),
                config_path: Some(cfg_path.to_string_lossy().to_string()),
                supervision: None,
                identity_proof,
            },
        )
        .unwrap();
    }

    /// Counts the PID-liveness probes a resolution makes (macOS spawns `/bin/ps` for each).
    struct AliveProbe {
        calls: std::sync::atomic::AtomicUsize,
        alive: bool,
    }

    impl AliveProbe {
        fn new(alive: bool) -> Self {
            Self {
                calls: std::sync::atomic::AtomicUsize::new(0),
                alive,
            }
        }
        fn check(&self, _pid: u32) -> bool {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.alive
        }
        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// One 2-second sync tick of a local pool: resolve the endpoint, then probe it.
    async fn sync_tick(
        cfg_path: &Path,
        cfg: &TeamProxyConfig,
        probe: &AliveProbe,
    ) -> (LocalControl, bool) {
        let client = local_http_client(1500).unwrap();
        let ctl =
            resolve_local_control_with(Some(&client), cfg_path, cfg, &|pid| probe.check(pid)).await;
        let live = probe_pool_live(&client, &ctl.endpoint, true)
            .await
            .is_some();
        (ctl, live)
    }

    /// A port whose holder answers the challenge with 404 and everything else with live status.
    async fn identity_404_port() -> RecordingPort {
        RecordingPort::start(|_, path| status_or(("404 Not Found", "{}".to_string()), path)).await
    }

    /// The lifecycle id [`write_test_state`] records.
    const STATE_LIFE: &str = "state-life";

    /// An honest current server of run `lifecycle_id`: proves [`LOCAL_KEY`] for its port.
    async fn honest_port(lifecycle_id: &'static str) -> RecordingPort {
        RecordingPort::start(move |port, path| {
            if !path.starts_with("/teamproxy/identity") {
                return ("200 OK", LIVE_STATUS.to_string());
            }
            let nonce = nonce_of(path);
            let proof = teamproxy_core::server_identity::identity_proof(
                LOCAL_KEY,
                nonce,
                lifecycle_id,
                port,
            );
            let body = json!({ "lifecycleId": lifecycle_id, "proof": proof });
            ("200 OK", body.to_string())
        })
        .await
    }

    /// A keyed 2.0.40 server without a usable `.server.json` (no identity path, `/teamproxy/*`
    /// needs the key): starting is not "a foreign process holds the port" but an older server
    /// already running whose identity cannot be checked — and it still never gets the key.
    #[tokio::test]
    async fn port_taken_by_unverifiable_older_teamproxy_server_is_named_not_foreign() {
        // `v2.0.40` `admit_local_teamproxy`: everything but the HUD shell answers this 401.
        let older = RecordingPort::start(|_, _| {
            let body = json!({ "type": "error", "error": { "type": "authentication_error", "message": "The teamproxy surface needs the proxy API key or the remote token." } });
            ("401 Unauthorized", body.to_string())
        })
        .await;
        let cfg = identity_test_config(older.port, Some(LOCAL_KEY));
        let outcome = describe_port_taken(PoolKind::Anthropic, older.port, &cfg).await;
        let msg = outcome.unwrap();
        assert!(msg.contains("이전 판"), "{msg}");
        older.assert_never_saw_key();

        // A foreign 401 (not teamproxy's) is still a foreign process.
        let foreign = RecordingPort::start(|_, _| ("401 Unauthorized", "{}".to_string())).await;
        let cfg = identity_test_config(foreign.port, Some(LOCAL_KEY));
        let outcome = describe_port_taken(PoolKind::Anthropic, foreign.port, &cfg).await;
        assert!(outcome.unwrap_err().contains("다른 프로세스"));
        foreign.assert_never_saw_key();
    }

    /// The app handles six pools at once: an inherited `TEAMCLAUDE_CONFIG` is one pool's file, and
    /// every other pool keeps its own (else a gateway key would turn the Claude config into a
    /// gateway one).
    #[test]
    fn an_inherited_config_variable_names_one_pools_file_only() {
        let dir = unique_temp_dir("env-config");
        let _guard = TempDirGuard(dir.clone());
        let home = dir.join("config");
        let resolve = |file: &Path, provider: Option<&str>| -> Vec<PoolKind> {
            let env = file.to_string_lossy().to_string();
            PoolKind::ALL
                .into_iter()
                .filter(|&pool| {
                    let path = config_path_for(Some(&env), provider, &home, pool);
                    assert!(path == file || path == pool_config_path(&home, pool), "{pool:?}: {path:?}");
                    path == file
                })
                .collect()
        };
        for pool in PoolKind::ALL {
            // By what the file says, whatever it is called.
            let file = dir.join(format!("work-{}.json", pool.pool_key()));
            let cfg = TeamProxyConfig::create_default(pool);
            teamproxy_core::config::save_config_atomic(&file, &cfg).unwrap();
            assert_eq!(resolve(&file, None), vec![pool]);
            // A file that does not exist yet or cannot be read: by its default name.
            let named = dir.join(format!("{}.json", pool.config_stem()));
            assert_eq!(resolve(&named, None), vec![pool]);
            std::fs::write(&named, "{ broken").unwrap();
            assert_eq!(resolve(&named, None), vec![pool]);
        }
        // Nothing says whose it is: the provider variable, else Claude, like the CLI.
        let unnamed = dir.join("mine.json");
        assert_eq!(resolve(&unnamed, Some("grok")), vec![PoolKind::Grok]);
        assert_eq!(resolve(&unnamed, None), vec![PoolKind::Anthropic]);
        // The CLI refuses a dedicated pool's file without its provider; so does the app.
        let nameless = dir.join("sub");
        std::fs::create_dir_all(&nameless).unwrap();
        let nameless = nameless.join("teamagy.json");
        std::fs::write(&nameless, r#"{"accounts":[]}"#).unwrap();
        assert_eq!(resolve(&nameless, None), vec![]);
        // Unset or blank: every pool's own file.
        for env in [None, Some("  ")] {
            assert_eq!(
                config_path_for(env, None, &home, PoolKind::Codex),
                pool_config_path(&home, PoolKind::Codex)
            );
        }
    }

    /// A pool config that cannot be read is said so, in the live snapshot and in the instant
    /// preview; a server that still answers on its port is not called stopped.
    #[tokio::test]
    async fn an_unreadable_config_is_an_error_and_its_live_server_is_not_called_stopped() {
        let (_dir, cfg_path) = identity_temp_cfg("broken-config");
        std::fs::write(&cfg_path, r#"{"proxy": {"port": 1, "apiKey": "byok-0123456789abcdef0123"#).unwrap();
        let probe = || probe_single_pool_at(PoolKind::Anthropic, &cfg_path, true, now_ms(), None);
        let says_why = |error: &Option<String>| {
            let error = error.as_deref().unwrap_or_default();
            assert!(error.contains("teamclaude.json") && !error.contains("0123456789abcdef"), "{error:?}");
        };

        // The server it was started with still runs, and still wants the key we cannot read.
        let server = RecordingPort::start(|port, path| {
            if !path.starts_with("/teamproxy/identity") {
                return ("401 Unauthorized", "{}".to_string());
            }
            let proof = teamproxy_core::server_identity::identity_proof(LOCAL_KEY, nonce_of(path), STATE_LIFE, port);
            ("200 OK", json!({ "lifecycleId": STATE_LIFE, "proof": proof }).to_string())
        })
        .await;
        write_test_state(&cfg_path, std::process::id(), server.port, Some(1));
        let (overview, detail) = probe().await;
        let detail = detail.unwrap();
        assert!(overview.running && detail.running, "a live server called stopped");
        assert_eq!(overview.port, server.port);
        assert_eq!(detail.pid, Some(std::process::id()));
        says_why(&overview.config_error);
        says_why(&detail.config_error);
        assert_eq!(overview.usage.source, UsageSource::ConfigUnreadable);

        // It is gone — its record names a dead process, or there is none: not running, and still an
        // error rather than an empty pool. Neither the recorded port, held by somebody else by now,
        // nor the pool's default one (this machine's real server) counts as this config's server.
        write_test_state(&cfg_path, 4_000_000, server.port, Some(1));
        let asked = server.requests().len();
        for recorded in [true, false] {
            if !recorded {
                std::fs::remove_file(teamproxy_core::config::get_server_state_path(&cfg_path)).unwrap();
            }
            assert!(!recorded_server_alive(&cfg_path));
            let (overview, detail) = probe().await;
            assert!(!overview.running && !detail.unwrap().running, "recorded: {recorded}");
            says_why(&overview.config_error);
        }
        assert_eq!(server.requests().len(), asked);

        // Once the config can be read again, its own port is enough: no record is needed.
        let readable = identity_test_config(server.port, Some(LOCAL_KEY));
        teamproxy_core::config::save_config_atomic(&cfg_path, &readable).unwrap();
        assert_eq!(probe().await.0.config_error, None);
        assert!(server.requests().len() > asked, "the configured port is asked");
        std::fs::write(&cfg_path, "{").unwrap();

        says_why(&build_instant_offline_detail_with(PoolKind::Anthropic, &cfg_path, None).config_error);
    }

    #[test]
    fn autostart_names_a_pool_whose_config_cannot_be_read() {
        let dir = unique_temp_dir("autostart-broken");
        let _guard = TempDirGuard(dir.clone());
        let path = |pool| pool_config_path(&dir, pool);
        std::fs::write(path(PoolKind::Anthropic), "{ broken").unwrap();
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        cfg.accounts.push(test_oauth_account("a", true));
        teamproxy_core::config::save_config_atomic(&path(PoolKind::Codex), &cfg).unwrap();
        let configs = [PoolKind::Anthropic, PoolKind::Codex, PoolKind::Grok].map(|p| (p, path(p)));
        let (wanted, failed) = autostart_plan(&configs);
        assert_eq!(wanted, vec![PoolKind::Codex]);
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(failed[0].starts_with(pool_display_label(PoolKind::Anthropic)), "{failed:?}");
    }

    /// The offline preview reads the shared BYOK file its pool's server checks but never
    /// creates it (switching pools must not write a master key file).
    #[test]
    fn offline_preview_reads_shared_byok_without_creating_it() {
        let dir = unique_temp_dir("offline-byok");
        let _guard = TempDirGuard(dir.clone());
        let cfg_path = dir.join("teamclaude.json");
        let byok_path = dir.join("named-byok.json");
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.proxy.port = 4567;
        cfg.shared_byok_config = Some(byok_path.to_string_lossy().to_string());
        teamproxy_core::config::save_config_atomic(&cfg_path, &cfg).unwrap();
        let configs = [(PoolKind::Anthropic, cfg_path.clone())];

        assert!(shared_byok_for_pool_readonly_in(&configs, PoolKind::Anthropic).is_none());
        assert!(!byok_path.exists(), "the preview created the file");

        let written = ensure_shared_byok_config(&byok_path).unwrap();
        let before = std::fs::read(&byok_path).unwrap();
        let read = shared_byok_for_pool_readonly_in(&configs, PoolKind::Anthropic).unwrap();
        assert_eq!(read.api_key, written.api_key);
        assert_eq!(std::fs::read(&byok_path).unwrap(), before);

        let detail = build_instant_offline_detail_with(PoolKind::Anthropic, &cfg_path, Some(read));
        assert_eq!(detail.port, 4567);
        assert_eq!(detail.config_path, cfg_path.to_string_lossy());
    }

    /// Only the identity check attaches `proxy.apiKey`: the endpoint builder never does.
    #[test]
    fn pool_endpoint_for_port_never_attaches_local_proxy_key() {
        let cfg = identity_test_config(3456, Some(LOCAL_KEY));
        let ep = pool_endpoint_for_port(&cfg, 3456);
        assert!(!ep.is_remote);
        assert_eq!(ep.api_key, None);
    }

    /// Save a pool config with [`LOCAL_KEY`] on `port` at `cfg_path`.
    fn save_identity_config(cfg_path: &Path, port: u16) {
        let cfg = identity_test_config(port, Some(LOCAL_KEY));
        teamproxy_core::config::save_config_atomic(cfg_path, &cfg).unwrap();
    }

    /// Requests `port` received whose text contains every one of `needles`.
    fn requests_with(port: &RecordingPort, needles: &[&str]) -> usize {
        let reqs = port.requests();
        reqs.iter()
            .filter(|r| needles.iter().all(|n| r.contains(n)))
            .count()
    }

    /// The real 2-second sync entry (`probe_single_pool`) sends the key only to a proven server.
    #[tokio::test]
    async fn probe_single_pool_sends_key_only_after_proof() {
        let (_dir, cfg_path) = identity_temp_cfg("id-probe-pool");
        let squatter = identity_404_port().await;
        save_identity_config(&cfg_path, squatter.port);
        let (overview, detail) =
            probe_single_pool_at(PoolKind::Anthropic, &cfg_path, true, now_ms(), None).await;
        assert_eq!(overview.port, squatter.port);
        assert!(detail.is_some());
        squatter.assert_never_saw_key();

        let server = honest_port(STATE_LIFE).await;
        write_test_state(&cfg_path, std::process::id(), server.port, Some(1));
        let (overview, _) =
            probe_single_pool_at(PoolKind::Anthropic, &cfg_path, true, now_ms(), None).await;
        assert!(overview.running);
        let key_header = format!("x-api-key: {}", LOCAL_KEY.to_lowercase());
        let keyed = requests_with(&server, &[&key_header]);
        assert!(keyed >= 1, "{:?}", server.requests());
    }

    /// What a real server's status body says reaches the forecast and 「손볼 곳」; a stopped pool has
    /// no forecast, only what its own config records.
    #[tokio::test]
    async fn a_live_status_feeds_the_forecast_and_the_repairs() {
        use crate::outlook::Fix;
        use teamproxy_core::forecast::Standing;
        let (_dir, cfg_path) = identity_temp_cfg("forecast-probe");
        let mut cfg = identity_test_config(teamproxy_testkit::closed_port(), None);
        cfg.accounts = vec![test_oauth_account("a", true), test_oauth_account("b", true)];
        cfg.accounts[1].subscription_disabled = Some(true);
        teamproxy_core::config::save_config_atomic(&cfg_path, &cfg).unwrap();
        let (off, _) = probe_single_pool_at(PoolKind::Anthropic, &cfg_path, false, now_ms(), None).await;
        assert!(off.reading.is_none());
        let fixes = |ov: &PoolOverview| ov.troubles.iter().map(|t| t.fix.clone()).collect::<Vec<_>>();
        assert_eq!(fixes(&off), [Fix::TurnOff(2, "b".into())]);

        let am = teamproxy_core::account_manager::AccountManager::from_config(&cfg);
        am.note_model_served("claude-example-2");
        am.note_model_failure("claude-example-1", "claude-example-1");
        let body = teamproxy_server::remote::build_teamproxy_status(
            &am.get_status(true), PoolKind::Anthropic, "test", Value::Null, Value::Null, 0,
        )
        .to_string();
        let server = RecordingPort::start(move |_, _| ("200 OK", body.clone())).await;
        cfg.proxy.port = server.port;
        teamproxy_core::config::save_config_atomic(&cfg_path, &cfg).unwrap();
        let (on, _) = probe_single_pool_at(PoolKind::Anthropic, &cfg_path, false, 77, None).await;
        let look = on.reading.as_ref().expect("a live pool is read");
        assert_eq!((look.at, look.threshold), (77, cfg.effective_switch_threshold()));
        let standings: Vec<Standing> = look.accounts.iter().map(|a| a.standing).collect();
        assert_eq!(standings, [Standing::Unmeasured, Standing::Error]);
        assert_eq!(
            fixes(&on),
            [
                Fix::TurnOff(2, "b".into()),
                Fix::RenameModel("claude-example-1".into(), "claude-example-2".into()),
            ]
        );
    }

    /// The real account manager's own answers right after a 5h reset, and past Cursor's included use.
    #[tokio::test]
    async fn real_status_answers_after_a_reset_or_past_the_included_use_are_not_misread() {
        use teamproxy_core::account_manager::AccountManager;
        use teamproxy_core::forecast::{forecast, ForecastBook, Outlook};
        let read = |am: &AccountManager, pool, at| {
            let status = teamproxy_server::remote::build_teamproxy_status(
                &am.get_status(true), pool, "test", Value::Null, Value::Null, 0,
            );
            (PoolReading::from_status(pool, &status, 0.99, at), status)
        };
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.accounts = vec![test_oauth_account("a", true)];
        let am = AccountManager::from_config(&cfg);
        let id = am.list_poll_targets()[0].id;
        let start = now_ms();
        let mut headers = http::HeaderMap::new();
        for (name, value) in [
            ("5h-utilization", "0.99".to_string()),
            ("5h-reset", (start / 1000 + 2).to_string()),
            ("7d-utilization", "0.10".to_string()),
            ("7d-reset", (start / 1000 + 5 * 86_400).to_string()),
        ] {
            let name = format!("anthropic-ratelimit-unified-{name}");
            headers.insert(http::HeaderName::try_from(name).unwrap(), value.parse().unwrap());
        }
        am.update_quota(id, &headers, Some(200));
        let (full, _) = read(&am, PoolKind::Anthropic, start);
        assert_eq!(full.serving(), Some(false));
        teamproxy_testkit::wait_until("the 5h window to start over", || {
            read(&am, PoolKind::Anthropic, 0).1["accounts"][0]["session"].is_null()
        })
        .await;
        let (free, status) = read(&am, PoolKind::Anthropic, now_ms());
        assert_eq!(status["accounts"][0]["fiveHourWindow"], json!(false), "what the server says then");
        // Three hours of filling that window came before.
        let mut history: Vec<PoolReading> = (0..36)
            .map(|i| {
                let mut look = full.clone();
                look.at = start - (36 - i) * 300_000;
                look.accounts[0].standing = teamproxy_core::forecast::Standing::Ready;
                look.accounts[0].windows[0].as_mut().unwrap().used = i as f64 * 0.0275;
                look
            })
            .collect();
        history.extend([full, free]);
        let f = forecast(PoolKind::Anthropic, &history);
        assert!(f.now() == Outlook::Available && f.stop().is_some(), "{f:?}");

        let mut cfg = TeamProxyConfig::create_default(PoolKind::Cursor);
        cfg.accounts = vec![test_oauth_account("c", true)];
        let am = AccountManager::from_config(&cfg);
        let id = am.list_poll_targets()[0].id;
        let usage = serde_json::from_value(json!({ "utilization": 1.0, "cycleEnd": start + 9 * 86_400_000 }));
        am.update_cursor_usage(id, usage.unwrap());
        let (look, status) = read(&am, PoolKind::Cursor, start);
        assert_eq!(status["accounts"][0]["usable"], json!(true));
        assert_eq!(status["accounts"][0]["session"]["pct"], json!(100));
        let (f, notice) = ForecastBook::default().observe(PoolKind::Cursor, look);
        assert!(f.now() == Outlook::Unknown && !f.has(Outlook::Stopped) && notice.is_none(), "{f:?} {notice:?}");
    }

    /// A control action (`account_use`) sends the key only to a proven server.
    #[tokio::test]
    async fn account_use_control_sends_key_only_after_proof() {
        let use_path = "/teamproxy/accounts/1/use";
        let (_dir, cfg_path) = identity_temp_cfg("id-account-use");
        let squatter = identity_404_port().await;
        save_identity_config(&cfg_path, squatter.port);
        let _ = account_use_at(&cfg_path, PoolKind::Anthropic, 1, "a".to_string()).await;
        assert_eq!(requests_with(&squatter, &[use_path]), 1);
        squatter.assert_never_saw_key();

        let server = honest_port(STATE_LIFE).await;
        write_test_state(&cfg_path, std::process::id(), server.port, Some(1));
        let used = account_use_at(&cfg_path, PoolKind::Anthropic, 1, "a".to_string()).await;
        assert!(used.is_ok(), "{used:?}");
        let key_header = format!("x-api-key: {}", LOCAL_KEY.to_lowercase());
        assert_eq!(requests_with(&server, &[use_path, &key_header]), 1);
    }

    /// 「사용량 새로고침」 on a local pool whose server answers `/teamproxy/reload` with `reply`.
    async fn reload_with(reply: (&'static str, Value)) -> Result<String, String> {
        let (_dir, cfg_path) = identity_temp_cfg("reload");
        let (status, body) = (reply.0, reply.1.to_string());
        let server = RecordingPort::start(move |_, _| (status, body.clone())).await;
        let cfg = identity_test_config(server.port, None);
        teamproxy_core::config::save_config_atomic(&cfg_path, &cfg).unwrap();
        let res = reload_pool_at(&cfg_path, PoolKind::Anthropic, teamproxy_testkit::HANG_GUARD).await;
        assert_eq!(requests_with(&server, &["post /teamproxy/reload"]), 1);
        res
    }

    /// Only a stopped local server means "offline": a refusal, a server error and an answer in
    /// which nothing could be measured are failures, never a green toast.
    #[tokio::test]
    async fn reload_reports_a_refusal_an_error_and_a_pass_that_measured_nothing() {
        let refused = reload_with(("401 Unauthorized", json!({"error": {"message": "bad key"}}))).await;
        assert!(refused.as_ref().is_err_and(|e| e.contains("bad key")), "{refused:?}");
        let broken = reload_with(("500 Internal Server Error", json!({}))).await;
        assert!(broken.as_ref().is_err_and(|e| e.contains("HTTP 500")), "{broken:?}");
        let none = reload_with(("200 OK", json!({
            "targets": 2, "measured": 0, "total": 2,
            "unmeasured": [{"name": "a", "reason": "HTTP 429"}, {"name": "b", "reason": "HTTP 429"}],
        }))).await;
        assert!(none.as_ref().is_err_and(|e| e.contains("a: HTTP 429")), "{none:?}");
        let crashed = reload_with(("200 OK", json!({
            "targets": 0, "measured": 0, "unmeasured": [], "error": "task panicked",
        }))).await;
        assert!(crashed.as_ref().is_err_and(|e| e.contains("task panicked")), "{crashed:?}");
        let unreadable = reload_with(("200 OK", Value::Null)).await;
        assert!(unreadable.is_err(), "{unreadable:?}");
    }

    #[tokio::test]
    async fn reload_says_how_many_accounts_were_measured() {
        let all = reload_with(("200 OK", json!({"targets": 2, "measured": 2, "unmeasured": [], "total": 2}))).await;
        assert!(all.as_ref().is_ok_and(|m| m.contains("2/2")), "{all:?}");
        let some = reload_with(("200 OK", json!({
            "targets": 2, "measured": 1, "total": 2, "unmeasured": [{"name": "b", "reason": "HTTP 429"}],
        }))).await;
        assert!(some.as_ref().is_ok_and(|m| m.contains("1/2") && m.contains("b: HTTP 429")), "{some:?}");
        let nobody = reload_with(("200 OK", json!({"targets": 0, "measured": 0, "unmeasured": [], "total": 0}))).await;
        assert!(nobody.as_ref().is_ok_and(|m| m.contains("없습니다")), "{nobody:?}");
    }

    /// Nothing listens on the local port → the offline reading; a server that takes too long or a
    /// remote pool that cannot be reached → an error.
    #[tokio::test]
    async fn reload_is_offline_only_when_the_local_server_is_down() {
        let (_dir, cfg_path) = identity_temp_cfg("reload-down");
        let mut cfg = identity_test_config(teamproxy_testkit::closed_port(), None);
        let save = |cfg: &TeamProxyConfig| teamproxy_core::config::save_config_atomic(&cfg_path, cfg).unwrap();
        let reload = |limit| reload_pool_at(&cfg_path, PoolKind::Anthropic, limit);
        save(&cfg);
        let down = reload(teamproxy_testkit::HANG_GUARD).await;
        assert!(down.as_ref().is_ok_and(|m| m.contains("오프라인")), "{down:?}");

        // Accepts connections (the kernel does) and never answers.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        cfg.proxy.port = silent.local_addr().unwrap().port();
        save(&cfg);
        let slow = reload(teamproxy_testkit::NEVER_HAPPENS).await;
        assert!(slow.as_ref().is_err_and(|e| e.contains("안에 답")), "{slow:?}");

        cfg.client = Some(RemoteClientConfig {
            url: format!("http://127.0.0.1:{}", teamproxy_testkit::closed_port()),
            token: "tok".to_string(),
            extra: Default::default(),
        });
        save(&cfg);
        let gone = reload(teamproxy_testkit::HANG_GUARD).await;
        assert!(gone.as_ref().is_err_and(|e| e.contains("원격")), "{gone:?}");
    }

    /// The run a proof-advertising `.server.json` names is gone (nothing listens on its port):
    /// the state counts as absent, so the config port is used — still under proof.
    #[tokio::test]
    async fn proof_state_whose_server_is_gone_falls_back_to_config_port_under_proof() {
        let (_dir, cfg_path) = identity_temp_cfg("id-gone");
        let gone_port = teamproxy_testkit::closed_port();
        write_test_state(&cfg_path, 4_000_000, gone_port, Some(1));
        let alive = AliveProbe::new(false);

        let server = honest_port("a-later-run").await;
        let cfg = identity_test_config(server.port, Some(LOCAL_KEY));
        let (ctl, live) = sync_tick(&cfg_path, &cfg, &alive).await;
        assert_eq!(ctl.port, server.port);
        assert_eq!(ctl.endpoint.api_key.as_deref(), Some(LOCAL_KEY));
        assert!(live);

        let squatter = identity_404_port().await;
        let cfg = identity_test_config(squatter.port, Some(LOCAL_KEY));
        let (ctl, _) = sync_tick(&cfg_path, &cfg, &alive).await;
        assert_eq!(ctl.port, squatter.port);
        assert_eq!(ctl.endpoint.api_key, None);
        squatter.assert_never_saw_key();
        assert_eq!(alive.calls(), 0, "the proof path never asks about the PID");
    }

    /// `identityProof` with no port never falls to the PID rule: the config port, under proof.
    #[tokio::test]
    async fn proof_state_with_zero_port_demands_proof_not_pid_rule() {
        let (_dir, cfg_path) = identity_temp_cfg("id-zero-port");
        write_test_state(&cfg_path, std::process::id(), 0, Some(1));
        let squatter = identity_404_port().await;
        let cfg = identity_test_config(squatter.port, Some(LOCAL_KEY));
        let alive = AliveProbe::new(true);

        let (ctl, _) = sync_tick(&cfg_path, &cfg, &alive).await;
        assert_eq!(ctl.port, squatter.port);
        assert_eq!(ctl.endpoint.api_key, None);
        assert_eq!(squatter.identity_requests(), 1);
        assert_eq!(alive.calls(), 0);
        squatter.assert_never_saw_key();
    }

    /// A valid proof from a run other than the one `.server.json` names is not trusted.
    #[tokio::test]
    async fn proof_from_another_run_than_state_file_is_not_trusted() {
        let (_dir, cfg_path) = identity_temp_cfg("id-other-run");
        let server = honest_port("another-run").await;
        write_test_state(&cfg_path, std::process::id(), server.port, Some(1));
        let cfg = identity_test_config(teamproxy_testkit::closed_port(), Some(LOCAL_KEY));

        let (ctl, _) = sync_tick(&cfg_path, &cfg, &AliveProbe::new(true)).await;
        assert_eq!(ctl.port, server.port);
        assert_eq!(ctl.endpoint.api_key, None);
        assert_eq!(server.identity_requests(), 1);
        server.assert_never_saw_key();
    }

    fn identity_temp_cfg(tag: &str) -> (TempDirGuard, PathBuf) {
        let dir = unique_temp_dir(tag);
        let cfg_path = dir.join("teamclaude.json");
        (TempDirGuard(dir), cfg_path)
    }

    /// What `port` proves for [`LOCAL_KEY`] on a fresh challenge.
    async fn prove_local_key(port: u16) -> IdentityCheck {
        prove_server_identity(local_http_client(1500).as_ref(), port, LOCAL_KEY, None).await
    }

    #[tokio::test]
    async fn squatter_on_port_never_receives_api_key_when_state_advertises_proof() {
        let (_dir, cfg_path) = identity_temp_cfg("id-squatter");
        // The squatter answers the challenge with a forged proof and everything else with 200.
        let squatter = RecordingPort::start(|_, path| {
            let forged = json!({ "lifecycleId": "forged", "proof": "00".repeat(32) }).to_string();
            status_or(("200 OK", forged), path)
        })
        .await;
        // `.server.json` of a crashed proof-advertising server; its PID is reused (alive).
        write_test_state(&cfg_path, std::process::id(), squatter.port, Some(1));
        let cfg = identity_test_config(teamproxy_testkit::closed_port(), Some(LOCAL_KEY));

        let alive = AliveProbe::new(true);
        let (ctl, _) = sync_tick(&cfg_path, &cfg, &alive).await;
        assert_eq!(ctl.port, squatter.port);
        assert_eq!(ctl.endpoint.api_key, None);
        assert_eq!(squatter.identity_requests(), 1);
        squatter.assert_never_saw_key();
        assert_eq!(
            prove_local_key(squatter.port).await,
            IdentityCheck::KeyMismatch
        );
    }

    #[tokio::test]
    async fn squatter_returning_404_does_not_downgrade_when_proof_advertised() {
        let (_dir, cfg_path) = identity_temp_cfg("id-404");
        let squatter = identity_404_port().await;
        write_test_state(&cfg_path, std::process::id(), squatter.port, Some(1));
        let cfg = identity_test_config(teamproxy_testkit::closed_port(), Some(LOCAL_KEY));

        let (ctl, _) = sync_tick(&cfg_path, &cfg, &AliveProbe::new(true)).await;
        assert_eq!(
            ctl.endpoint.api_key, None,
            "a 404 never falls back to the PID rule"
        );
        assert_eq!(squatter.identity_requests(), 1);
        squatter.assert_never_saw_key();
        assert_eq!(
            prove_local_key(squatter.port).await,
            IdentityCheck::Unproven
        );
    }

    #[tokio::test]
    async fn no_state_file_and_unproven_port_sends_no_api_key() {
        let (_dir, cfg_path) = identity_temp_cfg("id-nostate");
        let squatter = identity_404_port().await;
        let cfg = identity_test_config(squatter.port, Some(LOCAL_KEY));

        let (ctl, _) = sync_tick(&cfg_path, &cfg, &AliveProbe::new(true)).await;
        assert_eq!(ctl.port, squatter.port);
        assert_eq!(ctl.endpoint.api_key, None);
        assert_eq!(squatter.identity_requests(), 1);
        squatter.assert_never_saw_key();
    }

    /// A 2.0.40 `.server.json` whose PID is gone names no live server: the config port gets the
    /// key only after a proof, exactly like a missing state file.
    #[tokio::test]
    async fn legacy_state_with_dead_pid_needs_proof_like_no_state() {
        let (_dir, cfg_path) = identity_temp_cfg("id-legacy-dead");
        let squatter = identity_404_port().await;
        write_test_state(&cfg_path, 4_000_000, teamproxy_testkit::closed_port(), None);
        let cfg = identity_test_config(squatter.port, Some(LOCAL_KEY));

        let (ctl, _) = sync_tick(&cfg_path, &cfg, &AliveProbe::new(false)).await;
        assert_eq!(ctl.port, squatter.port);
        assert_eq!(ctl.endpoint.api_key, None);
        squatter.assert_never_saw_key();
    }

    #[tokio::test]
    async fn legacy_state_without_proof_flag_keeps_2_0_40_behavior() {
        let (_dir, cfg_path) = identity_temp_cfg("id-legacy");
        // A 2.0.40 server: `/teamproxy/*` (identity included) needs the key.
        let old_server = RecordingPort::start(|_, path| {
            if path.starts_with("/teamproxy/identity") {
                ("401 Unauthorized", "{}".to_string())
            } else {
                ("200 OK", LIVE_STATUS.to_string())
            }
        })
        .await;
        write_test_state(&cfg_path, std::process::id(), old_server.port, None);
        let cfg = identity_test_config(teamproxy_testkit::closed_port(), Some(LOCAL_KEY));

        let alive = AliveProbe::new(true);
        let (ctl, live) = sync_tick(&cfg_path, &cfg, &alive).await;
        assert_eq!(ctl.port, old_server.port);
        assert_eq!(ctl.endpoint.api_key.as_deref(), Some(LOCAL_KEY));
        assert!(live);
        // Same cost as 2.0.40: one PID probe, no extra challenge request.
        assert_eq!(alive.calls(), 1);
        assert_eq!(old_server.identity_requests(), 0);
        assert!(old_server
            .requests()
            .iter()
            .all(|r| r.contains(&format!("x-api-key: {}", LOCAL_KEY.to_lowercase()))));
    }

    #[tokio::test]
    async fn two_sync_ticks_spawn_no_process_identity_check() {
        let (_dir, cfg_path) = identity_temp_cfg("id-two-ticks");
        // An honest new server: the run `.server.json` names, proving the key.
        let server = honest_port(STATE_LIFE).await;
        write_test_state(&cfg_path, std::process::id(), server.port, Some(1));
        let cfg = identity_test_config(teamproxy_testkit::closed_port(), Some(LOCAL_KEY));

        let alive = AliveProbe::new(true);
        for tick in 1..=2 {
            let (ctl, live) = sync_tick(&cfg_path, &cfg, &alive).await;
            assert_eq!(
                ctl.endpoint.api_key.as_deref(),
                Some(LOCAL_KEY),
                "tick {tick}"
            );
            assert!(live, "tick {tick}");
            // One fresh challenge per tick, never cached across ticks.
            assert_eq!(server.identity_requests(), tick);
        }
        assert_eq!(alive.calls(), 0, "no PID/process probe on the proof path");
        // The challenge itself never carries the key.
        for r in server
            .requests()
            .iter()
            .filter(|r| r.starts_with("get /teamproxy/identity"))
        {
            assert!(!r.contains("x-api-key"), "{r}");
        }
    }

    /// A real current server (`.server.json` with `identityProof: 1`) proves itself and then gets
    /// the key; a server still holding an older key fails the proof and is named as such.
    #[tokio::test]
    async fn new_app_with_new_server_proves_identity_then_sends_key_and_old_key_is_named() {
        for (server_key, expect) in [
            (LOCAL_KEY, IdentityCheck::Proven),
            ("an-older-proxy-key-0000", IdentityCheck::KeyMismatch),
        ] {
            let (dir, cfg_path) = identity_temp_cfg("id-real");
            let mut server_cfg = identity_test_config(0, Some(server_key));
            server_cfg.proxy.host = Some("127.0.0.1".to_string());
            server_cfg.proxy.allow_no_accounts = Some(true);
            server_cfg.active_warmup = Some(false);
            let byok_path = dir.0.join("teamproxy-byok.json");
            server_cfg.shared_byok_config = Some(byok_path.to_string_lossy().to_string());
            let proxy =
                teamproxy_server::start_proxy_server(server_cfg, Some(cfg_path.clone()), true)
                    .await
                    .unwrap();
            let app_cfg = identity_test_config(teamproxy_testkit::closed_port(), Some(LOCAL_KEY));

            let alive = AliveProbe::new(true);
            let (ctl, live) = sync_tick(&cfg_path, &app_cfg, &alive).await;
            assert_eq!(ctl.port, proxy.port);
            assert_eq!(alive.calls(), 0);
            let identity = prove_local_key(proxy.port).await;
            assert_eq!(identity, expect);
            if expect == IdentityCheck::Proven {
                assert_eq!(ctl.endpoint.api_key.as_deref(), Some(LOCAL_KEY));
                assert!(live);
            } else {
                assert_eq!(ctl.endpoint.api_key, None);
                assert!(!live, "without the key the server's status stays closed");
                let msg = port_taken_outcome(PoolKind::Anthropic, proxy.port, identity, live)
                    .unwrap_err();
                assert!(msg.contains("이 설정의 프록시 키"), "{msg}");
            }
            proxy.shutdown(std::time::Duration::from_secs(2)).await;
        }
    }

    /// Only a teamproxy-shaped answer (a lifecycle id and a 32-byte hex proof) that fails to
    /// verify is "another key"; any other 200 JSON is not a teamproxy server at all.
    #[tokio::test]
    async fn non_teamproxy_json_answer_is_unproven_not_key_mismatch() {
        let bodies = [
            json!({ "lifecycleId": "x", "proof": "not-hex" }),
            json!({ "lifecycleId": "", "proof": "00".repeat(32) }),
            json!({ "lifecycleId": "x", "proof": "00".repeat(31) }),
            json!({ "lifecycleId": 7, "proof": "00".repeat(32) }),
        ];
        for body in bodies {
            let text = body.to_string();
            let port =
                RecordingPort::start(move |_, path| status_or(("200 OK", text.clone()), path))
                    .await;
            let identity = prove_local_key(port.port).await;
            assert_eq!(identity, IdentityCheck::Unproven, "{body}");
        }
    }

    #[test]
    fn port_taken_outcome_keeps_running_and_foreign_messages() {
        let ok =
            port_taken_outcome(PoolKind::Anthropic, 3456, IdentityCheck::Proven, true).unwrap();
        assert!(ok.contains("이미 포트 3456에서 실행 중"), "{ok}");
        let foreign = port_taken_outcome(PoolKind::Anthropic, 3456, IdentityCheck::Unproven, false)
            .unwrap_err();
        assert!(foreign.contains("다른 프로세스"), "{foreign}");
    }

    #[tokio::test]
    async fn remote_client_pool_skips_identity_check_and_uses_client_token() {
        let (_dir, cfg_path) = identity_temp_cfg("id-remote");
        let remote = identity_404_port().await;
        let mut cfg = identity_test_config(teamproxy_testkit::closed_port(), Some(LOCAL_KEY));
        cfg.client = Some(RemoteClientConfig {
            url: format!("http://127.0.0.1:{}", remote.port),
            token: "remote-tok-identity".to_string(),
            extra: Default::default(),
        });
        let (ctl, live) = sync_tick(&cfg_path, &cfg, &AliveProbe::new(false)).await;
        assert!(ctl.endpoint.is_remote && live);
        assert_eq!(ctl.endpoint.api_key.as_deref(), Some("remote-tok-identity"));
        assert_eq!(remote.identity_requests(), 0);
    }

    #[tokio::test]
    async fn empty_proxy_key_skips_identity_check_and_sends_no_key() {
        let (_dir, cfg_path) = identity_temp_cfg("id-nokey");
        let server = identity_404_port().await;
        let cfg = identity_test_config(server.port, None);
        let (ctl, live) = sync_tick(&cfg_path, &cfg, &AliveProbe::new(false)).await;
        assert_eq!(ctl.endpoint.api_key, None);
        assert!(live);
        assert_eq!(server.identity_requests(), 0);
        server.assert_never_saw_key();
    }

    fn temp_config_path_with_quota(tag: &str, quota_json: &Value) -> (PathBuf, PathBuf) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pid = std::process::id();
        let cfg_path = std::env::temp_dir().join(format!("teamproxy-gui-test-{tag}-{pid}-{id}.json"));
        let quota_path = get_quota_cache_path(&cfg_path);
        std::fs::write(&quota_path, serde_json::to_string(quota_json).unwrap()).unwrap();
        (cfg_path, quota_path)
    }

    fn test_oauth_account(name: &str, enabled: bool) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            account_type: "oauth".to_string(),
            enabled: Some(enabled),
            ..Default::default()
        }
    }

    #[test]
    fn status_code_to_korean_distinguishes_active_ready_from_standby() {
        assert_eq!(status_code_to_korean("ready", false, true), "활성");
        assert_eq!(status_code_to_korean("ready", false, false), "대기");
        assert_eq!(status_code_to_korean("ok", false, true), "활성");
        assert_eq!(status_code_to_korean("ok", false, false), "대기");
        assert_eq!(status_code_to_korean("ready", true, true), "수동");
        assert_eq!(status_code_to_korean("limit", false, false), "한도");
    }

    #[test]
    fn build_accounts_from_live_prefers_tc_json_precise_ratios_and_3p_max() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-08T08:00:00Z")
            .unwrap()
            .timestamp_millis();
        let tp = json!({
            "pool": "agy",
            "accounts": [
                {
                    "n": 1,
                    "name": "agy-active",
                    "enabled": true,
                    "active": true,
                    "order": 1,
                    "state": "ready",
                    "usable": true,
                    "session": { "pct": 99, "resetsAt": "2026-12-08T12:00:00Z" },
                    "weekly": { "pct": 99, "resetsAt": "2026-12-10T08:00:00Z" },
                    "thirdParty": { "pct": 99, "resetsAt": "2026-12-09T08:00:00Z" }
                },
                {
                    "n": 2,
                    "name": "agy-standby",
                    "enabled": true,
                    "active": false,
                    "order": 2,
                    "state": "ready",
                    "usable": true,
                    "session": { "pct": 42, "resetsAt": "2026-12-08T13:00:00Z" },
                    "weekly": { "pct": 99, "resetsAt": "2026-12-11T08:00:00Z" },
                    "thirdParty": { "pct": 77, "resetsAt": "2026-12-09T12:00:00Z" }
                }
            ]
        });
        let tc = json!({
            "currentAccount": "agy-active",
            "accounts": [
                {
                    "name": "agy-active",
                    "inflight": 0,
                    "quota": {
                        "unified5h": 0.9882,
                        "unified7d": 0.9903,
                        "agyGroups": {
                            "gemini": {
                                "fiveHour": { "utilization": 0.9882, "reset": now + 3_600_000 },
                                "weekly": { "utilization": 0.9903, "reset": now + 86_400_000 }
                            },
                            "3p": {
                                "fiveHour": { "utilization": 0.45, "reset": now + 3_600_000 },
                                "weekly": { "utilization": 0.9865, "reset": now + 86_400_000 }
                            }
                        }
                    }
                }
            ]
        });
        let cfg = TeamProxyConfig::create_default(PoolKind::Agy);
        let (cards, active, _, usable, _) =
            build_accounts_from_live(PoolKind::Agy, &tp, Some(&tc), &cfg, now);
        assert_eq!(active.as_deref(), Some("agy-active"));
        assert_eq!(usable, 2);

        let a1 = cards.iter().find(|c| c.name == "agy-active").unwrap();
        assert_eq!(a1.status_label, "활성");
        let g_ses = a1.gauges.iter().find(|g| g.label == "5시간(Ses)").unwrap();
        let g_wk = a1.gauges.iter().find(|g| g.label == "주간(Wk)").unwrap();
        let g_3p = a1.gauges.iter().find(|g| g.label == "3P 그룹(3p)").unwrap();
        assert!((g_ses.percent.unwrap() - 98.82).abs() < 0.001);
        assert!((g_wk.percent.unwrap() - 99.03).abs() < 0.001);
        assert!((g_3p.percent.unwrap() - 98.65).abs() < 0.001);

        // Account missing from tc_json falls back to tp_json integer pct.
        let a2 = cards.iter().find(|c| c.name == "agy-standby").unwrap();
        assert_eq!(a2.status_label, "대기");
        assert_eq!(
            a2.gauges.iter().find(|g| g.label == "5시간(Ses)").unwrap().percent,
            Some(42.0)
        );
        assert_eq!(
            a2.gauges.iter().find(|g| g.label == "주간(Wk)").unwrap().percent,
            Some(99.0)
        );
        assert_eq!(
            a2.gauges.iter().find(|g| g.label == "3P 그룹(3p)").unwrap().percent,
            Some(77.0)
        );
    }

    #[test]
    fn offline_config_parses_array_quota_cache_and_classifies_limited_accounts() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-08T08:00:00Z")
            .unwrap()
            .timestamp_millis();
        let future = now + 3_600_000;
        let quota_json = json!({
            "currentAccount": "agy-ok",
            "accounts": [
                {
                    "name": "agy-ok",
                    "quota": {
                        "unified5h": 0.40,
                        "unified5hReset": future,
                        "unified7d": 0.9882,
                        "unified7dReset": future,
                        "agyGroups": {
                            "gemini": {
                                "fiveHour": { "utilization": 0.40, "reset": future },
                                "weekly": { "utilization": 0.9882, "reset": future },
                                "blockedUntil": null
                            },
                            "3p": {
                                "fiveHour": { "utilization": 0.25, "reset": future },
                                "weekly": { "utilization": 0.62, "reset": future },
                                "blockedUntil": null
                            }
                        }
                    },
                    "rateLimitedUntil": null
                },
                {
                    "name": "agy-wk-limit",
                    "quota": {
                        "unified5h": 0.20,
                        "unified5hReset": future,
                        "unified7d": 0.9903,
                        "unified7dReset": future,
                        "agyGroups": {
                            "gemini": {
                                "fiveHour": { "utilization": 0.20, "reset": future },
                                "weekly": { "utilization": 0.9903, "reset": future },
                                "blockedUntil": null
                            }
                        }
                    },
                    "rateLimitedUntil": null
                },
                {
                    "name": "agy-blocked",
                    "quota": {
                        "unified5h": 0.10,
                        "unified5hReset": future,
                        "unified7d": 0.30,
                        "unified7dReset": future,
                        "agyGroups": {
                            "gemini": {
                                "fiveHour": { "utilization": 0.10, "reset": future },
                                "weekly": { "utilization": 0.30, "reset": future },
                                "blockedUntil": future
                            }
                        }
                    },
                    "rateLimitedUntil": null
                },
                {
                    "name": "agy-rl",
                    "quota": {
                        "unified5h": 0.10,
                        "unified5hReset": future,
                        "unified7d": 0.10,
                        "unified7dReset": future
                    },
                    "rateLimitedUntil": future
                }
            ]
        });

        let (cfg_path, quota_path) = temp_config_path_with_quota("agy-offline", &quota_json);
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
        cfg.switch_threshold = Some(0.99);
        cfg.accounts = vec![
            test_oauth_account("agy-ok", true),
            test_oauth_account("agy-wk-limit", true),
            test_oauth_account("agy-blocked", true),
            test_oauth_account("agy-rl", true),
            test_oauth_account("agy-off", false),
        ];

        let (cards, usable_count) =
            build_accounts_from_offline_config(PoolKind::Agy, &cfg_path, &cfg, now);
        let _ = std::fs::remove_file(&quota_path);

        assert_eq!(usable_count, 1);
        let by_name: HashMap<&str, &AccountCardVm> =
            cards.iter().map(|c| (c.name.as_str(), c)).collect();

        let ok = by_name["agy-ok"];
        assert!(ok.usable);
        assert_eq!(ok.status_code, "ready");
        assert_eq!(ok.status_label, "대기");
        assert!(ok.order.is_some());
        let ok_wk = ok.gauges.iter().find(|g| g.label == "주간(Wk)").unwrap();
        assert!((ok_wk.percent.unwrap() - 98.82).abs() < 0.001);
        let ok_3p = ok.gauges.iter().find(|g| g.label == "3P 그룹(3p)").unwrap();
        assert!((ok_3p.percent.unwrap() - 62.0).abs() < 0.001);

        for name in ["agy-wk-limit", "agy-blocked", "agy-rl"] {
            let c = by_name[name];
            assert!(!c.usable, "{name} should be unusable");
            assert_eq!(c.status_code, "limit", "{name} status_code");
            assert_eq!(c.status_label, "한도", "{name} status_label");
            assert_eq!(c.order, None, "{name} order");
        }

        let off = by_name["agy-off"];
        assert!(!off.usable);
        assert_eq!(off.status_code, "disabled");
        assert_eq!(off.status_label, "꺼짐");
    }

    #[test]
    fn offline_config_recovers_accounts_when_windows_and_blocks_expired() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-08T08:00:00Z")
            .unwrap()
            .timestamp_millis();
        let past = now - 60_000;
        let future = now + 3_600_000;
        let quota_json = json!({
            "accounts": [
                {
                    "name": "agy-expired-all",
                    "quota": {
                        "unified5h": 1.0,
                        "unified5hReset": past,
                        "unified7d": 0.995,
                        "unified7dReset": past,
                        "agyGroups": {
                            "gemini": {
                                "fiveHour": { "utilization": 1.0, "reset": past },
                                "weekly": { "utilization": 0.995, "reset": past },
                                "blockedUntil": past
                            }
                        }
                    },
                    "rateLimitedUntil": past
                },
                {
                    "name": "agy-still-blocked",
                    "quota": {
                        "agyGroups": {
                            "gemini": {
                                "fiveHour": { "utilization": 1.0, "reset": past },
                                "weekly": { "utilization": 0.20, "reset": future },
                                "blockedUntil": future
                            }
                        }
                    },
                    "rateLimitedUntil": null
                }
            ]
        });

        let (cfg_path, quota_path) = temp_config_path_with_quota("agy-expired", &quota_json);
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
        cfg.switch_threshold = Some(0.99);
        cfg.accounts = vec![
            test_oauth_account("agy-expired-all", true),
            test_oauth_account("agy-still-blocked", true),
        ];

        let (cards, usable_count) =
            build_accounts_from_offline_config(PoolKind::Agy, &cfg_path, &cfg, now);
        let _ = std::fs::remove_file(&quota_path);

        assert_eq!(usable_count, 1);
        let recovered = cards.iter().find(|c| c.name == "agy-expired-all").unwrap();
        assert!(recovered.usable);
        assert_eq!(recovered.status_code, "ready");
        assert_eq!(recovered.status_label, "대기");

        let blocked = cards.iter().find(|c| c.name == "agy-still-blocked").unwrap();
        assert!(!blocked.usable);
        assert_eq!(blocked.status_code, "limit");
        assert_eq!(blocked.status_label, "한도");
    }

    #[test]
    fn offline_config_respects_anthropic_ultra_and_grok_pool_rules() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-08T08:00:00Z")
            .unwrap()
            .timestamp_millis();
        let future = now + 3_600_000;

        // Anthropic Ultra (sessionWindowStated: false) ignores unified5h, still gates on unified7d.
        let claude_quota = json!({
            "accounts": [
                {
                    "name": "ultra-ok",
                    "quota": {
                        "sessionWindowStated": false,
                        "unified5h": 1.0,
                        "unified5hReset": future,
                        "unified7d": 0.50,
                        "unified7dReset": future
                    }
                },
                {
                    "name": "ultra-wk-limit",
                    "quota": {
                        "sessionWindowStated": false,
                        "unified7d": 0.99,
                        "unified7dReset": future
                    }
                }
            ]
        });
        let (c_path, c_qpath) = temp_config_path_with_quota("claude-ultra", &claude_quota);
        let mut c_cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        c_cfg.switch_threshold = Some(0.99);
        c_cfg.accounts = vec![
            test_oauth_account("ultra-ok", true),
            test_oauth_account("ultra-wk-limit", true),
        ];
        let (c_cards, c_usable) =
            build_accounts_from_offline_config(PoolKind::Anthropic, &c_path, &c_cfg, now);
        let _ = std::fs::remove_file(&c_qpath);
        assert_eq!(c_usable, 1);
        assert!(c_cards.iter().find(|c| c.name == "ultra-ok").unwrap().usable);
        assert!(!c_cards.iter().find(|c| c.name == "ultra-wk-limit").unwrap().usable);

        // Grok does not meter-gate on unified5h, but still honors rateLimitedUntil > now.
        let grok_quota = json!({
            "accounts": [
                {
                    "name": "grok-high-meter",
                    "quota": { "unified5h": 1.0, "unified5hReset": future },
                    "rateLimitedUntil": null
                },
                {
                    "name": "grok-rl",
                    "quota": { "unified5h": 0.1, "unified5hReset": future },
                    "rateLimitedUntil": future
                }
            ]
        });
        let (g_path, g_qpath) = temp_config_path_with_quota("grok-rules", &grok_quota);
        let mut g_cfg = TeamProxyConfig::create_default(PoolKind::Grok);
        g_cfg.accounts = vec![
            test_oauth_account("grok-high-meter", true),
            test_oauth_account("grok-rl", true),
        ];
        let (g_cards, g_usable) =
            build_accounts_from_offline_config(PoolKind::Grok, &g_path, &g_cfg, now);
        let _ = std::fs::remove_file(&g_qpath);
        assert_eq!(g_usable, 1);
        assert!(g_cards.iter().find(|c| c.name == "grok-high-meter").unwrap().usable);
        assert!(!g_cards.iter().find(|c| c.name == "grok-rl").unwrap().usable);
    }

    // ── Batch 4 regression tests ─────────────────────────────────────────

    /// One-shot loopback HTTP server answering every connection with `status` + `body`,
    /// stopped by aborting the returned handle.
    async fn spawn_fixed_http(status: &'static str, body: &'static str) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (port, handle)
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "teamproxy-gui-test-{tag}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn a_renamed_model_and_those_that_led_to_it_go_to_the_new_name() {
        let dir = unique_temp_dir("rename-model");
        let _guard = TempDirGuard(dir.clone());
        let cfg_path = dir.join("teamclaude.json");
        let port = teamproxy_testkit::closed_port();
        atomic_config_update(&cfg_path, PoolKind::Anthropic, |c| {
            c.proxy.port = port;
            let list = |of: &[&str]| of.iter().map(|m| m.to_string()).collect::<Vec<_>>();
            c.model_fallbacks = Some(HashMap::from([
                ("older".to_string(), list(&["old", "spare"])),
                ("new".to_string(), list(&["old"])),
                ("other".to_string(), list(&["spare"])),
            ]));
            Ok(())
        })
        .unwrap();
        for _twice in 0..2 {
            let said = rename_model_at(PoolKind::Anthropic, &cfg_path, "old".into(), "new".into()).await.unwrap();
            assert!(said.contains("「old」") && said.contains("「new」"), "{said}");
        }
        let saved = load_config(&cfg_path).unwrap().unwrap().model_fallbacks.unwrap();
        assert_eq!(saved["old"], ["new"]);
        assert_eq!(saved["older"], ["new", "spare"]);
        assert!(saved["new"].is_empty(), "never to itself: {saved:?}");
        assert_eq!(saved["other"], ["spare"]);
    }

    #[test]
    fn rename_saves_a_hangul_name_to_the_config_file_and_reads_it_back() {
        // A temp config with fake secret-free accounts; `account_rename` itself resolves the
        // user's real config from the environment, so the path-taking half is tested here.
        let dir = unique_temp_dir("rename-hangul");
        let _guard = TempDirGuard(dir.clone());
        let cfg_path = dir.join("teamclaude.json");
        let seeded = atomic_config_update(&cfg_path, PoolKind::Anthropic, |c| {
            c.accounts = vec![test_oauth_account("claude-1", true), test_oauth_account("claude-2", true)];
            Ok(())
        })
        .unwrap();
        let id = seeded.accounts[0].id.clone();
        assert!(!id.is_empty());

        let (_, saved) =
            rename_account_in_config(&cfg_path, PoolKind::Anthropic, &id, "claude-1", "신디홀릭").unwrap();
        assert_eq!(saved, "신디홀릭");

        let reread = load_config(&cfg_path).unwrap().expect("config file exists");
        let names: Vec<&str> = reread.accounts.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["신디홀릭", "claude-2"]);
        assert_eq!(reread.accounts[0].id, id, "the rename keeps the account id");
    }

    #[test]
    fn live_error_reason_is_read_from_server_contract_and_requests_active_fallback() {
        let now = now_ms();
        // Remote/local `/teamproxy/status`: `errorReason` on the account, no `/teamclaude/status`.
        let tp = json!({
            "pool": "claude",
            "accounts": [
                {"n": 1, "name": "a1", "state": "error", "usable": false, "errorReason": "auth-revoked"},
                {"n": 2, "name": "a2", "state": "back", "usable": true, "errorReason": null},
            ],
            "requests": {"active": 7},
        });
        let cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        let (cards, _, _, _, total_reqs) =
            build_accounts_from_live(PoolKind::Anthropic, &tp, None, &cfg, now);
        let a1 = cards.iter().find(|c| c.name == "a1").unwrap();
        let msg = a1.error_message.as_deref().unwrap();
        assert!(msg.contains("재인증") && msg.contains("(auth-revoked)"), "{msg}");
        assert_eq!(a1.status_label, "오류");
        let a2 = cards.iter().find(|c| c.name == "a2").unwrap();
        assert!(a2.error_message.is_none());
        assert_eq!(a2.status_label, "복귀");
        // No per-account inflight detail: the pool-wide counter is used.
        assert_eq!(total_reqs, 7);

        // Local: `/teamclaude/status` carries `errorReason` (never `error`) and inflight.
        let tp_local = json!({"accounts": [{"n": 1, "name": "a1", "state": "error", "usable": false}]});
        let tc = json!({"accounts": [{"name": "a1", "inflight": 2, "errorReason": "refresh-failed"}]});
        let (cards, _, _, _, total_reqs) =
            build_accounts_from_live(PoolKind::Anthropic, &tp_local, Some(&tc), &cfg, now);
        assert!(cards[0].error_message.as_deref().unwrap().contains("(refresh-failed)"));
        assert_eq!(total_reqs, 2);
    }

    #[test]
    fn offline_cards_get_dense_display_order_and_subscription_parking() {
        let now = now_ms();
        let (path, qpath) = temp_config_path_with_quota("dense-order", &json!({"accounts": {}}));
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        let mut parked = test_oauth_account("org-denied", true);
        parked.subscription_disabled = Some(true);
        let mut pinned = test_oauth_account("pinned", true);
        pinned.priority = Some(1);
        cfg.accounts = vec![
            test_oauth_account("off", false),
            parked,
            test_oauth_account("plain", true),
            pinned,
        ];
        let (cards, usable) = build_accounts_from_offline_config(PoolKind::Anthropic, &path, &cfg, now);
        let _ = std::fs::remove_file(&qpath);
        assert_eq!(usable, 2);
        let orders: Vec<(String, Option<usize>)> =
            cards.iter().map(|c| (c.name.clone(), c.order)).collect();
        assert_eq!(
            orders,
            vec![
                ("pinned".to_string(), Some(1)),
                ("plain".to_string(), Some(2)),
                ("org-denied".to_string(), None),
                ("off".to_string(), None),
            ]
        );
        let denied = cards.iter().find(|c| c.name == "org-denied").unwrap();
        assert!(!denied.usable);
        assert_eq!(denied.status_code, "error");
        assert!(denied.error_message.as_deref().unwrap().contains("subscription-disabled"));

        // Codex: only an `ended` cancellation parks the account; `scheduled` stays usable.
        let mut ended = test_oauth_account("ended", true);
        ended.subscription_cancellation = Some(teamproxy_core::subscription::SubscriptionCancellation {
            status: "ended".to_string(),
            recorded_at: "2026-01-01T00:00:00Z".to_string(),
            ends_at: None,
            ended_at: Some("2026-01-02T00:00:00Z".to_string()),
            evidence: Some("auth-failure-after-cancellation".to_string()),
        });
        assert_eq!(offline_subscription_error_reason(PoolKind::Codex, &ended), Some("subscription-ended"));
        assert_eq!(offline_subscription_error_reason(PoolKind::Anthropic, &ended), None);
        let mut scheduled = ended.clone();
        if let Some(c) = scheduled.subscription_cancellation.as_mut() {
            c.status = "scheduled".to_string();
            c.ends_at = Some("2026-01-03T00:00:00Z".to_string());
            c.ended_at = None;
            c.evidence = None;
        }
        assert_eq!(offline_subscription_error_reason(PoolKind::Codex, &scheduled), None);
    }

    #[test]
    fn cli_binary_resolution_canonicalizes_aliases_and_rejects_script_shims() {
        let dir = unique_temp_dir("cli-bin");
        let real = dir.join("teamproxy-real");
        std::fs::write(&real, b"bin").unwrap();
        let canonical_real = strip_verbatim_prefix(std::fs::canonicalize(&real).unwrap());
        assert_eq!(resolve_real_cli_binary(&real), Some(canonical_real.clone()));

        // A multicall alias resolves to the real binary (or, as a Windows `.cmd` shim, is refused).
        let bin_dir = dir.join("bin");
        let link = create_multicall_link(&real, &bin_dir, "teamclaude").unwrap();
        let resolved = resolve_real_cli_binary(&link);
        if is_script_shim(&link) {
            assert_eq!(resolved, None);
        } else {
            assert_eq!(resolved, Some(canonical_real));
        }

        let shim = dir.join("teamproxy.CMD");
        std::fs::write(&shim, b"@echo off").unwrap();
        assert_eq!(resolve_real_cli_binary(&shim), None);
        assert!(is_script_shim(Path::new("teamclaude.bat")));
        assert!(resolve_real_cli_binary(&dir.join("missing")).is_none());
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\C:\Tools\teamproxy.exe")),
            PathBuf::from(r"C:\Tools\teamproxy.exe")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\UNC\srv\share\teamproxy.exe")),
            PathBuf::from(r"\\?\UNC\srv\share\teamproxy.exe")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from("/usr/local/bin/teamproxy")),
            PathBuf::from("/usr/local/bin/teamproxy")
        );
    }

    fn reauth_input(uuid: Option<&str>, email: Option<&str>) -> OAuthImportInput {
        OAuthImportInput {
            preferred_name: Some("target".to_string()),
            provider: PoolKind::Anthropic,
            source: "login".to_string(),
            account_uuid: uuid.map(str::to_string),
            account_id: None,
            email: email.map(str::to_string),
            team_id: None,
            plan_type: None,
            tier_id: None,
            project_id: None,
            access_token: "at-new".to_string(),
            refresh_token: Some("rt-new".to_string()),
            id_token: None,
            expires_at: None,
        }
    }

    #[test]
    fn reauth_saves_only_over_the_same_identity() {
        let mut target = test_oauth_account("target", true);
        target.account_uuid = Some("uuid-T".to_string());
        target.email = Some("t@example.com".to_string());
        let mut other = test_oauth_account("other", true);
        other.account_uuid = Some("uuid-O".to_string());
        let base = vec![target, other];

        // Same UUID -> replaces the target in place.
        let mut accts = base.clone();
        let (name, _) =
            apply_oauth_import(&mut accts, reauth_input(Some("uuid-T"), None), Some("target")).unwrap();
        assert_eq!(name, "target");
        assert_eq!(accts.len(), 2);
        assert_eq!(accts[0].access_token.as_deref(), Some("at-new"));

        // Different UUID (another account logged in) -> rejected, nothing written.
        let mut accts = base.clone();
        assert!(apply_oauth_import(&mut accts, reauth_input(Some("uuid-O"), None), Some("target")).is_err());
        assert!(apply_oauth_import(&mut accts, reauth_input(Some("uuid-X"), Some("t@example.com")), Some("target")).is_err());
        assert_eq!(accts[0].access_token, None);
        assert_eq!(accts.len(), 2);

        // Target has a UUID: a login without UUID never passes, not even with the same email
        // (CLI rule, audit low 26).
        let mut accts = base.clone();
        assert!(apply_oauth_import(&mut accts, reauth_input(None, Some("t@example.com")), Some("target")).is_err());
        let mut accts = base.clone();
        assert!(apply_oauth_import(&mut accts, reauth_input(None, None), Some("target")).is_err());

        // Target without UUID: email must match (case-insensitive).
        let mut no_uuid = test_oauth_account("target", true);
        no_uuid.email = Some("t@example.com".to_string());
        let mut accts = vec![no_uuid.clone()];
        assert!(apply_oauth_import(&mut accts, reauth_input(None, Some("T@Example.com")), Some("target")).is_ok());
        let mut accts = vec![no_uuid];
        assert!(apply_oauth_import(&mut accts, reauth_input(None, Some("x@example.com")), Some("target")).is_err());

        // Target without UUID/email: compared by name (CLI rule); a UUID that belongs to a
        // different entry makes the plan land elsewhere -> rejected.
        let mut legacy = test_oauth_account("me@example.com", true);
        legacy.account_uuid = None;
        let mut owner = test_oauth_account("owner", true);
        owner.account_uuid = Some("uuid-O".to_string());
        let mut accts = vec![legacy.clone(), owner.clone()];
        assert!(apply_oauth_import(&mut accts, reauth_input(Some("uuid-O"), Some("me@example.com")), Some("me@example.com")).is_err());
        let mut accts = vec![legacy, owner];
        assert!(apply_oauth_import(&mut accts, reauth_input(None, Some("me@example.com")), Some("me@example.com")).is_ok());

        // API-key accounts and missing targets are never reauth targets.
        let mut key_acct = test_oauth_account("key", true);
        key_acct.account_type = "apikey".to_string();
        let mut accts = vec![key_acct];
        assert!(apply_oauth_import(&mut accts, reauth_input(None, Some("key")), Some("key")).is_err());
        assert!(apply_oauth_import(&mut accts, reauth_input(None, None), Some("ghost")).is_err());

        // A plain add (no target) still works as before.
        let mut accts = base;
        let (name, _) = apply_oauth_import(&mut accts, reauth_input(Some("uuid-N"), None), None).unwrap();
        assert_eq!(name, "target-2");
        assert_eq!(accts.len(), 3);
    }

    /// Two members of one ChatGPT workspace: a browser login of the second adds an account and
    /// revokes nothing; only the same person's replaced token is ever revoked.
    #[tokio::test]
    async fn codex_browser_login_revokes_only_the_same_persons_replaced_token() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}/revoke", listener.local_addr().unwrap().port());
        let revoked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = revoked.clone();
        let server = AbortOnDrop(tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            }
        }));
        let dir = unique_temp_dir("codex-revoke");
        let _guard = TempDirGuard(dir.clone());
        let cfg_path = dir.join("teamcodex.json");
        atomic_config_update(&cfg_path, PoolKind::Codex, |c| {
            c.codex_revoke_url = Some(url.clone());
            Ok(())
        })
        .unwrap();
        let login = |email: &str, rt: &str| OAuthImportInput {
            preferred_name: None,
            provider: PoolKind::Codex,
            account_id: Some("ws-1".to_string()),
            refresh_token: Some(rt.to_string()),
            access_token: format!("at-{rt}"),
            ..reauth_input(Some("ws-1"), Some(email))
        };
        let save = |input: OAuthImportInput, target: Option<&'static str>| {
            let cfg_path = cfg_path.clone();
            async move { save_browser_login(PoolKind::Codex, &cfg_path, input, target, None).await }
        };
        let revoked = || revoked.load(std::sync::atomic::Ordering::SeqCst);

        save(login("a@x.com", "rt-a"), None).await.unwrap();
        let (name, cfg) = save(login("b@x.com", "rt-b"), None).await.unwrap();
        assert_eq!((name.as_str(), cfg.accounts.len(), revoked()), ("b@x.com", 2, 0));
        assert_eq!(cfg.accounts[0].refresh_token.as_deref(), Some("rt-a"));
        let err = save(login("b@x.com", "rt-b2"), Some("a@x.com")).await.unwrap_err();
        assert!(err.contains("일치하지 않아"), "{err}");
        assert_eq!(revoked(), 0);
        let (name, cfg) = save(login("a@x.com", "rt-a2"), Some("a@x.com")).await.unwrap();
        assert_eq!((name.as_str(), cfg.accounts.len(), revoked()), ("a@x.com", 2, 1));
        assert_eq!(cfg.accounts[0].refresh_token.as_deref(), Some("rt-a2"));
        drop(server);
    }

    #[test]
    fn reauth_tells_an_unverifiable_login_from_another_account() {
        let mut target = test_oauth_account("target", true);
        target.account_uuid = Some("uuid-T".to_string());
        let mut accts = vec![target];
        let mut message = |uuid| {
            apply_oauth_import(&mut accts, reauth_input(uuid, None), Some("target")).unwrap_err().to_string()
        };
        assert!(message(Some("uuid-X")).contains("일치하지 않아"));
        let unknown = message(None);
        assert!(unknown.contains("확인할 수 없어") && !unknown.contains("일치하지 않아"), "{unknown}");
    }

    #[tokio::test]
    async fn account_action_conflict_is_reported_and_local_errors_fall_back() {
        let local = |port: u16| PoolControlEndpoint {
            base_url: format!("http://127.0.0.1:{port}"),
            api_key: None,
            is_remote: false,
        };
        let (p409, h409) =
            spawn_fixed_http("409 Conflict", r#"{"error":"account_changed","n":2,"name":"lt-9"}"#).await;
        let err = post_account_action(&local(p409), "/teamproxy/accounts/2/disable", json!({"name": "lt-2"}), "x")
            .await
            .unwrap_err();
        assert!(err.contains("계정 목록이 바뀌었습니다") && err.contains("lt-9"), "{err}");
        h409.abort();

        let (p500, h500) = spawn_fixed_http("500 Internal Server Error", r#"{"error":{"message":"boom"}}"#).await;
        assert_eq!(
            post_account_action(&local(p500), "/teamproxy/accounts/1/enable", json!({}), "x").await,
            Ok(false)
        );
        let remote = PoolControlEndpoint {
            base_url: format!("http://127.0.0.1:{p500}"),
            api_key: Some("tok".to_string()),
            is_remote: true,
        };
        let err = post_account_action(&remote, "/teamproxy/accounts/1/enable", json!({}), "계정 상태 변경")
            .await
            .unwrap_err();
        assert!(err.contains("boom"), "{err}");
        h500.abort();

        let (p200, h200) = spawn_fixed_http("200 OK", r#"{"ok":true}"#).await;
        assert_eq!(
            post_account_action(&local(p200), "/teamproxy/accounts/1/enable", json!({}), "x").await,
            Ok(true)
        );
        h200.abort();

        // Nothing listening locally -> config fallback.
        let closed_port = teamproxy_testkit::closed_port();
        assert_eq!(
            post_account_action(&local(closed_port), "/teamproxy/accounts/1/enable", json!({}), "x").await,
            Ok(false)
        );

        assert!(describe_control_error(409, &json!({"error":"account_unusable","reason":"limit"})).contains("limit"));
        assert_eq!(describe_control_error(502, &Value::Null), "HTTP 502");
    }

    /// A relay whose remote is down: it still listens locally, but `/teamproxy/status` (forwarded
    /// to the dead remote) fails. The old HTTP check called it "not running" and skipped the
    /// restart on disconnect (audit M4); the process/port probe must see it as running.
    #[tokio::test]
    async fn relay_with_dead_remote_is_running_and_gets_restarted_on_mode_change() {
        let no_state = unique_temp_dir("relay-dead-remote").join("teamclaude.json");
        let (port, handle) =
            spawn_fixed_http("502 Bad Gateway", r#"{"error":"remote_unreachable"}"#).await;
        let ep = PoolControlEndpoint {
            base_url: format!("http://127.0.0.1:{port}"),
            api_key: None,
            is_remote: false,
        };
        let client = local_http_client(1000).unwrap();
        assert!(probe_pool_live(&client, &ep, false).await.is_none());
        let probe = probe_local_server(&no_state, port).await;
        assert!(probe.port_open);
        assert!(probe.running(), "mode change must restart the relay");
        // No verified `.server.json` -> no SIGHUP target even though the port is up.
        assert_eq!(probe.sighup_target(), None);
        handle.abort();
        let _ = handle.await;
        assert!(!probe_local_server(&no_state, port).await.running());
        if let Some(dir) = no_state.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn byok_option_and_rotation_keep_enabled_in_all_three_states() {
        for enabled in [None, Some(false), Some(true)] {
            let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
            cfg.byok = Some(teamproxy_core::config::ByokConfig {
                enabled,
                api_key: Some("byok-old".to_string()),
                ..Default::default()
            });
            apply_byok_allow_local(&mut cfg, true);
            let b = cfg.byok.as_ref().unwrap();
            assert_eq!(b.enabled, enabled, "allow-local changed enabled {enabled:?}");
            assert_eq!(b.allow_local_without_key, Some(true));

            let fresh = apply_byok_rotate(&mut cfg);
            let b = cfg.byok.as_ref().unwrap();
            assert_eq!(b.enabled, enabled, "rotate changed enabled {enabled:?}");
            assert_ne!(fresh, "byok-old");
            assert_eq!(b.api_key.as_deref(), Some(fresh.as_str()));
            assert_eq!(b.allow_local_without_key, Some(true));
        }
        // No `byok` block at all: the toggle creates one that still inherits (`None`).
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.byok = None;
        apply_byok_allow_local(&mut cfg, false);
        assert_eq!(cfg.byok.as_ref().unwrap().enabled, None);
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.byok = None;
        apply_byok_rotate(&mut cfg);
        assert_eq!(cfg.byok.as_ref().unwrap().enabled, None);
    }

    /// audit atq9pwf 낮음 9 (GUI): a relative `sharedByokConfig` names the server's working dir
    /// to the server but this app's current dir to the app, so the app never creates or writes it.
    #[test]
    fn relative_shared_byok_config_is_never_created_or_written_by_the_app() {
        let dir = TempDirGuard(create_unique_private_dir(&private_temp_root(), "tp-gui-byok-rel").unwrap());
        let rel_dir = format!("tp-gui-rel-byok-{}", std::process::id());
        let rel = format!("{rel_dir}/teamproxy-byok.json");
        // Where a relative path lands for this process; removed even if an assertion fails.
        let stray_dir = TempDirGuard(std::env::current_dir().unwrap().join(&rel_dir));
        let stray = stray_dir.0.join("teamproxy-byok.json");
        let cfg_dir = dir.0.join("cfg");
        let configs: Vec<(PoolKind, PathBuf)> =
            PoolKind::ALL.iter().map(|&p| (p, pool_config_path(&cfg_dir, p))).collect();
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.shared_byok_config = Some(rel.clone());
        teamproxy_core::config::save_config_atomic(&pool_config_path(&cfg_dir, PoolKind::Anthropic), &cfg).unwrap();

        let writes: [&dyn Fn() -> Result<SharedByokConfig, String>; 4] = [
            &|| write_shared_byok_in(&configs, "실패", rotate_shared_byok_key),
            &|| write_shared_byok_in(&configs, "실패", |p| set_shared_byok_enabled(p, false)),
            &|| write_shared_byok_in(&configs, "실패", |p| set_shared_byok_basic_auth(p, "alice", "pw")),
            &|| write_shared_byok_in(&configs, "실패", clear_shared_byok_basic_auth),
        ];
        for write in &writes {
            let err = write().expect_err("a relative sharedByokConfig must be refused");
            assert!(err.contains("상대 경로") && err.contains(&rel), "{err}");
            assert!(!stray.exists(), "the app created {}", stray.display());
        }

        // The card shows the notice in its `load_error` banner and creates nothing; the pool's own
        // view finds no file and creates none.
        let location = shared_byok_location_for_configs(&configs);
        let card = load_shared_byok_raw_in(&configs, &location);
        let view = shared_byok_view_from_result(&card);
        assert!(view.load_error.as_deref().is_some_and(|e| e.contains("상대 경로")), "{view:?}");
        assert!(pool_shared_byok(&location, &card, PoolKind::Anthropic).is_none());
        assert!(!stray.exists());

        // An existing file there is read for the pool's view, but still never written.
        let existing = ensure_shared_byok_config(&stray).unwrap();
        let before = std::fs::read(&stray).unwrap();
        let card = load_shared_byok_raw_in(&configs, &location);
        assert!(card.is_err());
        assert_eq!(pool_shared_byok(&location, &card, PoolKind::Anthropic).unwrap().api_key, existing.api_key);
        for write in &writes {
            assert!(write().is_err());
        }
        assert_eq!(std::fs::read(&stray).unwrap(), before);
    }

    #[test]
    fn shared_byok_card_path_follows_pool_configs_and_refuses_writes_on_disagreement() {
        let dir = TempDirGuard(create_unique_private_dir(&private_temp_root(), "tp-gui-byok-path").unwrap());
        let p_file = dir.0.join("p").join("teamproxy-byok.json");
        let q_file = dir.0.join("q").join("teamproxy-byok.json");
        let p_key = ensure_shared_byok_config(&p_file).unwrap().api_key;
        let q_key = ensure_shared_byok_config(&q_file).unwrap().api_key;
        let cfg_dir = dir.0.join("cfg");
        let configs: Vec<(PoolKind, PathBuf)> =
            PoolKind::ALL.iter().map(|&p| (p, pool_config_path(&cfg_dir, p))).collect();
        let name_shared = |pool: PoolKind, shared: &Path| {
            let mut cfg = TeamProxyConfig::create_default(pool);
            cfg.shared_byok_config = Some(shared.to_string_lossy().into_owned());
            teamproxy_core::config::save_config_atomic(&pool_config_path(&cfg_dir, pool), &cfg).unwrap();
        };
        let disk_key = |path: &Path| load_shared_byok_config(path).unwrap().unwrap().api_key;

        // Both configured pools name P: the card is P, the file their servers open (`sharedByokConfig`).
        name_shared(PoolKind::Anthropic, &p_file);
        name_shared(PoolKind::Codex, &p_file);
        let location = shared_byok_location_for_configs(&configs);
        assert_eq!(shared_byok_card_path(&location), Ok(p_file.clone()));
        let card = load_shared_byok_raw_in(&configs, &location);
        assert_eq!(shared_byok_view_from_result(&card).api_key, p_key);
        assert_eq!(pool_shared_byok(&location, &card, PoolKind::Codex).unwrap().api_key, p_key);
        // A write lands in P only.
        let q_before = std::fs::read(&q_file).unwrap();
        let rotated = write_shared_byok_in(&configs, "실패", rotate_shared_byok_key).unwrap();
        assert_ne!(rotated.api_key, p_key);
        assert_eq!(disk_key(&p_file), rotated.api_key);
        assert_eq!(std::fs::read(&q_file).unwrap(), q_before);

        // Codex now names Q: read-only, the notice names each pool's file, and every write is
        // refused with no byte changed anywhere.
        name_shared(PoolKind::Codex, &q_file);
        let location = shared_byok_location_for_configs(&configs);
        let notice = shared_byok_card_path(&location).unwrap_err();
        for needle in ["teamclaude", "teamcodex", "읽기 전용"] {
            assert!(notice.contains(needle), "{needle}: {notice}");
        }
        assert!(notice.contains(&p_file.display().to_string()) && notice.contains(&q_file.display().to_string()));
        let card = load_shared_byok_raw_in(&configs, &location);
        let view = shared_byok_view_from_result(&card);
        assert_eq!(view.load_error.as_deref(), Some(notice.as_str()));
        assert!(!view.enabled && view.api_key.is_empty());
        // Each pool's own BYOK view keeps the key its server checks.
        assert_eq!(pool_shared_byok(&location, &card, PoolKind::Anthropic).unwrap().api_key, rotated.api_key);
        assert_eq!(pool_shared_byok(&location, &card, PoolKind::Codex).unwrap().api_key, q_key);
        let before = (std::fs::read(&p_file).unwrap(), std::fs::read(&q_file).unwrap());
        let refused = Some(notice);
        assert_eq!(write_shared_byok_in(&configs, "실패", rotate_shared_byok_key).err(), refused);
        assert_eq!(
            write_shared_byok_in(&configs, "실패", |p| set_shared_byok_enabled(p, false)).err(),
            refused
        );
        assert_eq!(
            write_shared_byok_in(&configs, "실패", |p| set_shared_byok_basic_auth(p, "alice", "pw")).err(),
            refused
        );
        assert_eq!(write_shared_byok_in(&configs, "실패", clear_shared_byok_basic_auth).err(), refused);
        assert_eq!((std::fs::read(&p_file).unwrap(), std::fs::read(&q_file).unwrap()), before);
    }

    #[test]
    fn shared_byok_broken_file_surfaces_load_error_and_valid_file_keeps_0600() {
        let dir = TempDirGuard(create_unique_private_dir(&private_temp_root(), "tp-gui-shared-byok").unwrap());
        let broken = dir.0.join("broken-byok.json");
        std::fs::write(&broken, "{not valid json").unwrap();

        let broken_view = load_shared_byok_view_state_at(&broken);
        assert!(
            broken_view.load_error.is_some(),
            "broken teamproxy-byok.json must surface load_error instead of silent defaults"
        );
        assert!(!broken_view.enabled, "broken config must not claim shared BYOK is enabled");

        // Fresh file creation writes a valid master key with 0600 permissions on Unix.
        let fresh = dir.0.join("teamproxy-byok.json");
        let fresh_view = load_shared_byok_view_state_at(&fresh);
        assert!(fresh_view.load_error.is_none());
        assert!(fresh_view.enabled);
        assert!(fresh_view.has_key);
        assert!(fresh_view.api_key.starts_with("byok-"));
        if let Some(mode) = teamproxy_platform::file_mode_bits(&fresh) {
            assert_eq!(mode, 0o600, "teamproxy-byok.json must be 0600");
        }

        // shared_byok_view_from_config normalizes blank prefix, zero max_concurrent, and auth fields.
        let mut cfg = ensure_shared_byok_config(&fresh).unwrap();
        cfg.prefix = "   ".to_string();
        cfg.max_concurrent = 0;
        cfg.enabled = false;
        let mapped = shared_byok_view_from_config(&cfg);
        assert!(!mapped.enabled);
        assert_eq!(mapped.prefix, DEFAULT_BYOK_PREFIX);
        assert_eq!(mapped.max_concurrent, 1);
        assert!(!mapped.basic_auth_enabled);
        assert!(mapped.username.is_empty());

        let authed = set_shared_byok_basic_auth(&fresh, "admin", "s3cr3t-pass").unwrap();
        let authed_view = shared_byok_view_from_config(&authed);
        assert!(authed_view.basic_auth_enabled);
        assert_eq!(authed_view.username, "admin");
        if let Some(mode) = teamproxy_platform::file_mode_bits(&fresh) {
            assert_eq!(mode, 0o600, "teamproxy-byok.json must stay 0600 after auth save");
        }
    }
    #[tokio::test]
    async fn closing_the_login_stream_aborts_the_task_and_cleans_its_temp_dir() {
        let dir = unique_temp_dir("login-cancel");
        std::fs::write(dir.join("auth.json"), b"{}").unwrap();
        let (tx, rx) = mpsc::unbounded_channel::<&'static str>();
        let (alive_tx, alive_rx) = oneshot::channel::<()>();
        let task_dir = dir.clone();
        let task = tokio::spawn(async move {
            let _tmp = TempDirGuard(task_dir);
            let _alive = alive_tx;
            let _ = tx.send("auth-url");
            std::future::pending::<()>().await;
        });
        let mut stream = Box::pin(guarded_event_stream(rx, task));
        assert_eq!(futures_util::StreamExt::next(&mut stream).await, Some("auth-url"));
        // Modal closed: iced drops the stream -> the login task is aborted, its temp dir removed.
        drop(stream);
        // Aborting the task drops its state, closing `alive_tx` (never sent).
        let _ = teamproxy_testkit::within("the login task to be aborted with the stream", alive_rx).await;
        assert!(!dir.exists(), "temp dir left behind: {}", dir.display());

        // TempDirGuard also cleans up on a normal exit path.
        let dir2 = unique_temp_dir("login-tmp-normal");
        drop(TempDirGuard(dir2.clone()));
        assert!(!dir2.exists());
    }

    #[test]
    fn lifecycle_reports_become_korean_start_stop_restart_messages() {
        let legacy = LegacyService {
            label: "com.hyeongsu.teamclaude".to_string(),
            path: Some(PathBuf::from("/tmp/com.hyeongsu.teamclaude.plist")),
            loaded: true,
            running: true,
            pid: Some(7),
        };
        let report = |plan: RestartPlan| RestartReport {
            plan,
            port: 3456,
            stopped: None,
            legacy_restarted: vec![legacy.clone()],
        };
        let svc = describe_restart(
            PoolKind::Anthropic,
            &report(RestartPlan::Service("com.teamproxy.claude".to_string())),
            "시작",
        );
        assert!(svc.contains("OS 서비스(com.teamproxy.claude)를 시작") && svc.contains("3456"), "{svc}");
        let leg = describe_restart(PoolKind::Anthropic, &report(RestartPlan::Legacy), "재시작");
        assert!(leg.contains("레거시 서비스를 재시작") && leg.contains("com.hyeongsu.teamclaude"), "{leg}");
        let sup = describe_restart(PoolKind::Grok, &report(RestartPlan::Supervisor), "재시작");
        assert!(sup.contains("Grok 감독 중인 프록시 서버를 재시작") && sup.contains("3456"), "{sup}");
        let daemon = describe_restart(PoolKind::Codex, &report(RestartPlan::Daemon), "시작");
        assert!(daemon.contains("Codex 프록시 서버를 시작") && daemon.contains("3456"), "{daemon}");

        // Nothing ran: not an error, but never "stopped".
        let idle = describe_stop(PoolKind::Grok, &StopReport::default());
        assert!(idle.contains("실행 중인 서버가 없습니다"), "{idle}");
        let stopped = describe_stop(
            PoolKind::Anthropic,
            &StopReport {
                stopped: true,
                service: Some("com.teamproxy.claude".to_string()),
                pid: Some(4242),
                pid_terminated: true,
                legacy_stopped: vec![legacy],
            },
        );
        assert!(
            stopped.contains("OS 서비스 com.teamproxy.claude 중지")
                && stopped.contains("레거시 서비스 중지(com.hyeongsu.teamclaude")
                && stopped.contains("서버 PID 4242 중지"),
            "{stopped}"
        );
        // A recorded pid that was not ours to terminate is not claimed as stopped.
        let svc_only = describe_stop(
            PoolKind::Anthropic,
            &StopReport {
                stopped: true,
                service: Some("svc".to_string()),
                pid: Some(9),
                pid_terminated: false,
                legacy_stopped: Vec::new(),
            },
        );
        assert!(!svc_only.contains("PID"), "{svc_only}");
    }

    #[test]
    fn sync_outcome_tells_the_user_when_a_restart_is_needed() {
        assert_eq!(saved_suffix(SyncOutcome::NotRunning), "설정 저장됨");
        assert!(saved_suffix(SyncOutcome::LiveReloaded).contains("실행 중 서버 반영"));
        let restart = saved_suffix(SyncOutcome::RestartRequired);
        assert!(restart.contains("재시작"), "{restart}");
        assert!(!restart.contains("반영 ·"), "{restart}");
    }

    #[test]
    fn tailscale_self_login_is_read_from_status_json() {
        // Shape of `tailscale status --json`: `Self.UserID` keys into the `User` map (string keys).
        let status = json!({
            "Version": "1.80.0",
            "BackendState": "Running",
            "Self": {"ID": "nABC", "HostName": "mac", "UserID": 123456789, "Online": true},
            "User": {
                "123456789": {"ID": 123456789, "LoginName": "owner@example.com", "DisplayName": "Owner"},
                "42": {"ID": 42, "LoginName": "other@example.com"}
            }
        });
        assert_eq!(parse_tailscale_self_login(&status).as_deref(), Some("owner@example.com"));
        // String user ids are accepted too.
        let mut s2 = status.clone();
        s2["Self"]["UserID"] = json!("42");
        assert_eq!(parse_tailscale_self_login(&s2).as_deref(), Some("other@example.com"));
        // Logged out / unknown user / tagged node / blank login -> no login to register.
        assert_eq!(parse_tailscale_self_login(&json!({"BackendState": "NeedsLogin"})), None);
        let mut missing = status.clone();
        missing["Self"]["UserID"] = json!(7);
        assert_eq!(parse_tailscale_self_login(&missing), None);
        let mut tagged = status.clone();
        tagged["User"]["123456789"]["LoginName"] = json!("tagged-devices");
        assert_eq!(parse_tailscale_self_login(&tagged), None);
        let mut blank = status;
        blank["User"]["123456789"]["LoginName"] = json!("  ");
        assert_eq!(parse_tailscale_self_login(&blank), None);
    }

    #[test]
    fn allow_login_list_edits_are_validated_and_deduplicated() {
        assert_eq!(normalize_allow_login("  me@example.com ").as_deref(), Ok("me@example.com"));
        assert!(normalize_allow_login("   ").is_err());
        assert!(normalize_allow_login("a@x.com, b@x.com").is_err());
        assert!(normalize_allow_login("a b").is_err());

        let mut list = vec!["a@x.com".to_string()];
        assert!(!add_allow_login(&mut list, "a@x.com"));
        assert!(add_allow_login(&mut list, "b@x.com"));
        assert_eq!(list, vec!["a@x.com".to_string(), "b@x.com".to_string()]);
        assert!(remove_allow_login(&mut list, "a@x.com"));
        assert!(!remove_allow_login(&mut list, "a@x.com"));
        assert_eq!(list, vec!["b@x.com".to_string()]);
    }

    /// PR #98 L26: a login typed with capitals is stored ASCII-lowercased, and an entry that
    /// differs only in case is the same login (the server compares ignoring ASCII case).
    #[test]
    fn allow_login_is_ascii_lowercased_and_deduplicated_ignoring_case() {
        assert_eq!(normalize_allow_login(" Me@Example.COM ").as_deref(), Ok("me@example.com"));
        let mut list = vec!["Owner@Example.com".to_string()];
        assert!(!add_allow_login(&mut list, "owner@example.com"));
        assert_eq!(list.len(), 1);
    }

    /// [`TailscaleOps`] that never runs `tailscale`: `status --json` answers from `status`,
    /// every call is recorded.
    struct FakeTailscale {
        status: Result<String, String>,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl FakeTailscale {
        fn new(status: Result<String, String>) -> Self {
            Self {
                status,
                calls: Mutex::new(Vec::new()),
            }
        }
        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }
        fn served(&self) -> bool {
            self.calls().iter().any(|c| c.first().map(String::as_str) == Some("serve"))
        }
    }

    impl TailscaleOps for FakeTailscale {
        async fn status_json(&self) -> Result<String, String> {
            self.calls.lock().unwrap().push(vec!["status".to_string(), "--json".to_string()]);
            self.status.clone()
        }
        async fn run(&self, args: &[String]) -> Result<(), String> {
            self.calls.lock().unwrap().push(args.to_vec());
            Ok(())
        }
    }

    /// A pool config in a temp dir whose local port has nothing listening (so the config-sync
    /// step reaches no server — never a real one on the default port).
    async fn remote_test_config(tag: &str, allow_logins: Vec<String>) -> PathBuf {
        let path = unique_temp_dir(tag).join("teamclaude.json");
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.proxy.port = teamproxy_testkit::closed_port();
        cfg.remote = Some(RemoteConfig {
            allow_logins,
            ..Default::default()
        });
        teamproxy_core::config::save_config_atomic(&path, &cfg).unwrap();
        path
    }

    const TS_STATUS_OWNER: &str =
        r#"{"Self":{"UserID":7},"User":{"7":{"LoginName":"Owner@Example.com"}}}"#;

    /// PR #98 M4 ①: empty `allowLogins` + a detected login → registered (normalized) inside the
    /// locked update, then `serve` is on.
    #[tokio::test]
    async fn remote_enable_registers_the_detected_login_when_the_list_is_empty() {
        let path = remote_test_config("remote-on-detect", Vec::new()).await;
        let ts = FakeTailscale::new(Ok(TS_STATUS_OWNER.to_string()));
        let msg = remote_set_enabled_with(&ts, &path, PoolKind::Anthropic, true)
            .await
            .expect("enabled");
        assert!(msg.contains("owner@example.com 자동 등록"), "{msg}");
        let calls = ts.calls();
        assert_eq!(calls[0], vec!["status", "--json"]);
        assert_eq!(calls[1][0], "serve");
        assert!(calls[1].iter().any(|a| a == "--bg"), "{calls:?}");
        let cfg = load_config(&path).unwrap().unwrap();
        let rem = cfg.remote.unwrap();
        assert!(rem.enabled);
        assert_eq!(rem.allow_logins, vec!["owner@example.com".to_string()]);
        assert!(rem.token.as_deref().is_some_and(|t| !t.is_empty()), "a token is issued");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Sharing leads to the port the running server is really on (`server --port N`), not to the
    /// configured one nobody listens on. This test process stands in for the verified server; its
    /// recorded port is closed, so the config sync signals nothing.
    #[tokio::test]
    async fn remote_enable_serves_the_port_of_the_running_server() {
        let path = remote_test_config("remote-on-port", vec!["me@example.com".to_string()]).await;
        let configured = load_config(&path).unwrap().unwrap().proxy.port;
        let running = teamproxy_testkit::closed_port();
        for port in [configured, running] {
            if port == running {
                write_test_state(&path, std::process::id(), running, None);
            }
            let ts = FakeTailscale::new(Err("must not be called".to_string()));
            let msg = remote_set_enabled_with(&ts, &path, PoolKind::Anthropic, true).await.expect("enabled");
            let target = format!("http://127.0.0.1:{port}");
            assert_eq!(ts.calls()[0].last(), Some(&target), "{:?}", ts.calls());
            assert!(msg.contains(&format!("127.0.0.1:{port}")), "{msg}");
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The import tab names the file the import really reads: Claude Code's, wherever
    /// `CLAUDE_CONFIG_DIR` puts it. The variable is set only for a second run of this test.
    #[test]
    fn import_hint_follows_claude_config_dir() {
        const DIR: &str = "import-hint-claude-config-dir";
        let shown = default_import_hint(PoolKind::Anthropic);
        if std::env::var("CLAUDE_CONFIG_DIR").is_ok_and(|dir| dir == DIR) {
            assert_eq!(Path::new(&shown), Path::new(DIR).join(".credentials.json"));
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["backend::tests::import_hint_follows_claude_config_dir", "--exact"])
            .env("CLAUDE_CONFIG_DIR", DIR)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
    }

    /// PR #98 M4 ②: empty `allowLogins` + no detectable login → no `serve`, config untouched, a
    /// clear Korean error.
    #[tokio::test]
    async fn remote_enable_without_a_detectable_login_changes_nothing() {
        for status in [
            Err("tailscale 실행 실패(/usr/bin/tailscale): No such file or directory".to_string()),
            Ok(r#"{"BackendState":"NeedsLogin"}"#.to_string()),
            Ok("not json".to_string()),
        ] {
            let path = remote_test_config("remote-on-nologin", Vec::new()).await;
            let before = std::fs::read(&path).unwrap();
            let ts = FakeTailscale::new(status);
            let err = remote_set_enabled_with(&ts, &path, PoolKind::Anthropic, true)
                .await
                .unwrap_err();
            assert!(err.contains("Tailscale 로그인을 확인하지 못해 원격 공유를 켜지 않았습니다"), "{err}");
            assert!(err.contains("허용 로그인을 직접 추가"), "{err}");
            assert!(!ts.served(), "serve must not run: {:?}", ts.calls());
            assert_eq!(std::fs::read(&path).unwrap(), before, "config untouched");
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    /// PR #98 M4 ③: a non-empty `allowLogins` is kept as is — no login detection at all.
    #[tokio::test]
    async fn remote_enable_with_listed_logins_skips_detection_and_keeps_the_list() {
        let listed = vec!["friend@example.com".to_string()];
        let path = remote_test_config("remote-on-listed", listed.clone()).await;
        // `status --json` would fail: it must not be asked.
        let ts = FakeTailscale::new(Err("must not be called".to_string()));
        let msg = remote_set_enabled_with(&ts, &path, PoolKind::Anthropic, true)
            .await
            .expect("enabled");
        assert!(!msg.contains("자동 등록"), "{msg}");
        let calls = ts.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0][0], "serve");
        let rem = load_config(&path).unwrap().unwrap().remote.unwrap();
        assert!(rem.enabled);
        assert_eq!(rem.allow_logins, listed);

        // Turning off: the config goes off first, then the route is removed — no detection.
        let ts_off = FakeTailscale::new(Err("must not be called".to_string()));
        remote_set_enabled_with(&ts_off, &path, PoolKind::Anthropic, false)
            .await
            .expect("disabled");
        let calls = ts_off.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].last().map(String::as_str), Some("off"));
        let rem = load_config(&path).unwrap().unwrap().remote.unwrap();
        assert!(!rem.enabled);
        assert_eq!(rem.allow_logins, listed);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// PR #97 L3: a remote `byok/enable`·`byok/rotate` answer without the plaintext key says
    /// where to read it; a local answer (or one that carries the key) does not.
    #[test]
    fn remote_byok_answers_without_a_key_carry_the_hidden_key_notice() {
        let expected = "새 BYOK 키는 보안상 원격으로 표시되지 않습니다. 서버 호스트에서 'byok status'로 확인하세요.";
        assert_eq!(REMOTE_BYOK_KEY_HIDDEN_NOTICE, expected);
        for data in [json!({"ok": true}), json!({"apiKey": ""}), json!({"apiKey": null}), Value::Null] {
            let msg = with_remote_byok_key_notice("원격 서버의 BYOK 고정 API 키를 재발급했습니다.", true, &data);
            assert!(msg.ends_with(expected), "{msg}");
        }
        let shown = with_remote_byok_key_notice("켰습니다.", true, &json!({"apiKey": "byok-abc"}));
        assert_eq!(shown, "켰습니다.");
        let local = with_remote_byok_key_notice("켰습니다.", false, &json!({}));
        assert_eq!(local, "켰습니다.");
    }

    /// PR #98 L28: a pool that failed to start makes the autostart result an error (redacted),
    /// never part of a success message; Always-On stays on but reports a partial failure.
    #[test]
    fn autostart_failures_are_errors_and_redacted() {
        assert_eq!(autostart_summary(&[], &[]).as_deref(), Ok("활성 풀 대기 중"));
        assert_eq!(
            autostart_summary(&["Claude".to_string()], &[]).as_deref(),
            Ok("활성 풀 1개 자동 실행 (Claude)")
        );
        let err = autostart_summary(
            &["Claude".to_string()],
            &["Codex: 401 access_token=sk-SECRETSECRETSECRET1234".to_string()],
        )
        .unwrap_err();
        assert!(err.starts_with("활성 풀 시작 실패 — Codex"), "{err}");
        assert!(err.contains("활성 풀 1개 자동 실행 (Claude)"), "{err}");
        assert!(!err.contains("SECRETSECRET"), "{err}");

        let ok = always_on_enabled_outcome(Ok("CLI 명령 설치".to_string()), Ok("활성 풀 대기 중".to_string()));
        assert!(!ok.partial_failure);
        assert!(ok.message.starts_with("항상 켜두기를 활성화했습니다"), "{}", ok.message);
        let partial = always_on_enabled_outcome(Ok("CLI 명령 설치".to_string()), Err(err));
        assert!(partial.partial_failure);
        assert!(partial.message.contains("일부 단계가 실패"), "{}", partial.message);
        assert!(!partial.message.contains("SECRETSECRET"), "{}", partial.message);
        let cli_failed = always_on_enabled_outcome(
            Err("CLI 명령 설치 실패: x".to_string()),
            Ok("활성 풀 대기 중".to_string()),
        );
        assert!(cli_failed.partial_failure);
    }

    #[test]
    fn primary_gauge_label_matches_what_each_pool_measures() {
        assert_eq!(primary_gauge_label(PoolKind::Cursor), "포함 사용량");
        assert_eq!(primary_gauge_label(PoolKind::Grok), "요청 한도");
        assert_eq!(primary_gauge_label(PoolKind::Gateway), "크레딧");
        for pool in [PoolKind::Anthropic, PoolKind::Codex, PoolKind::Agy] {
            assert_eq!(primary_gauge_label(pool), "5시간(Ses)");
        }
        // Live cards use the same labels for the session window.
        let now = now_ms();
        let tp = json!({"accounts": [{"n": 1, "name": "c1", "usable": true, "state": "ready",
            "session": {"pct": 40.0, "resetsAt": null}}]});
        for pool in [PoolKind::Cursor, PoolKind::Grok, PoolKind::Codex] {
            let cfg = TeamProxyConfig::create_default(pool);
            let (cards, ..) = build_accounts_from_live(pool, &tp, None, &cfg, now);
            assert_eq!(cards[0].gauges[0].label, primary_gauge_label(pool), "{pool:?}");
            assert_eq!(cards[0].gauges[0].percent, Some(40.0));
        }
    }

    fn gauge_labels(card: &AccountCardVm) -> Vec<&str> {
        card.gauges.iter().map(|g| g.label.as_str()).collect()
    }

    #[test]
    fn live_claude_cards_draw_a_five_hour_row_only_for_a_live_window() {
        let now = now_ms();
        let weekly = json!({"pct": 40, "resetsAt": null});
        let tp = json!({"accounts": [
            {"n": 1, "name": "gone", "usable": true, "state": "ready", "session": null, "fiveHourWindow": false, "weekly": weekly},
            // An old server keeps saying `true` after the window is gone.
            {"n": 2, "name": "old-server", "usable": true, "state": "ready", "session": null, "fiveHourWindow": true, "weekly": weekly},
            {"n": 3, "name": "unmeasured", "usable": true, "state": "ready", "session": null, "fiveHourWindow": null, "weekly": null},
            {"n": 4, "name": "live", "usable": true, "state": "ready", "fiveHourWindow": true, "weekly": weekly,
             "session": {"pct": 10, "resetsAt": "2099-01-01T00:00:00Z"}},
            {"n": 5, "name": "idle", "usable": true, "state": "ready", "fiveHourWindow": true, "weekly": weekly,
             "session": {"pct": 0, "resetsAt": null}},
        ]});
        let cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        let (cards, ..) = build_accounts_from_live(PoolKind::Anthropic, &tp, None, &cfg, now);
        let card = |n: &str| cards.iter().find(|c| c.name == n).unwrap();
        for name in ["gone", "old-server", "unmeasured"] {
            assert_eq!(gauge_labels(card(name)), ["주간(Wk)"], "{name}");
        }
        for (name, pct) in [("live", 10.0), ("idle", 0.0)] {
            assert_eq!(gauge_labels(card(name)), ["5시간(Ses)", "주간(Wk)"], "{name}");
            assert_eq!(card(name).gauges[0].percent, Some(pct), "{name}");
        }
        assert!(!card("live").gauges[0].reset_text.is_empty());
        // Codex still says it is waiting for the first reading.
        let cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        let (cards, ..) = build_accounts_from_live(PoolKind::Codex, &tp, None, &cfg, now);
        let waiting = cards.iter().find(|c| c.name == "unmeasured").unwrap();
        assert_eq!(gauge_labels(waiting), ["5시간(Ses)", "주간(Wk)"]);
        assert_eq!(waiting.gauges[0].note.as_deref(), Some("측정 대기"));
    }

    #[test]
    fn offline_claude_cards_draw_a_five_hour_row_only_for_a_live_window() {
        let now = now_ms();
        let cache = json!({"accounts": [
            {"name": "ultra", "quota": {"unified7d": 0.4, "sessionWindowStated": false}},
            {"name": "lapsed", "quota": {"unified5h": 0.1, "unified5hReset": now - 1, "unified7d": 0.4, "sessionWindowStated": true}},
            {"name": "live", "quota": {"unified5h": 0.1, "unified5hReset": now + 3_600_000, "unified7d": 0.4, "sessionWindowStated": true}},
        ]});
        let (path, qpath) = temp_config_path_with_quota("offline-claude-5h", &cache);
        let names = ["ultra", "lapsed", "live", "unknown"];
        let build = |pool: PoolKind| {
            let mut cfg = TeamProxyConfig::create_default(pool);
            cfg.accounts = names.iter().map(|n| test_oauth_account(n, true)).collect();
            build_accounts_from_offline_config(pool, &path, &cfg, now).0
        };
        let claude = build(PoolKind::Anthropic);
        let codex = build(PoolKind::Codex);
        let _ = std::fs::remove_file(&qpath);
        let card = |n: &str| claude.iter().find(|c| c.name == n).unwrap();
        for name in ["ultra", "lapsed", "unknown"] {
            assert_eq!(gauge_labels(card(name)), ["주간(Wk)"], "{name}");
        }
        assert_eq!(gauge_labels(card("live")), ["5시간(Ses)", "주간(Wk)"]);
        assert_eq!(card("live").gauges[0].percent, Some(10.0));
        let unknown = codex.iter().find(|c| c.name == "unknown").unwrap();
        assert_eq!(gauge_labels(unknown), ["5시간(Ses)", "주간(Wk)"]);
        assert_eq!(unknown.gauges[0].note.as_deref(), Some("서버 중지됨"));
    }

    #[test]
    fn gateway_credit_falls_back_to_limit_minus_remaining() {
        let g = gateway_credit_gauge(&json!({"limit": 20.0, "limitRemaining": 5.0}));
        assert_eq!(g.label, "크레딧");
        assert_eq!(g.percent, Some(75.0));
        assert!(g.reset_text.contains("사용 $15.00") && g.reset_text.contains("잔여 $5.00"), "{}", g.reset_text);
        // A reported utilization / usage wins over the derived values.
        let g = gateway_credit_gauge(&json!({"usage": 3.0, "limit": 20.0, "limitRemaining": 5.0, "utilization": 0.1}));
        assert_eq!(g.percent, Some(10.0));
        assert!(g.reset_text.contains("사용 $3.00"));
        // Unlimited key: no gauge percentage, usage note instead.
        let g = gateway_credit_gauge(&json!({"usage": 1.5}));
        assert_eq!(g.percent, None);
        assert!(g.note.as_deref().unwrap().contains("한도 무제한"));

        // Live: the `gatewayCredit` block of `/teamproxy/status` without utilization.
        let tp = json!({"accounts": [{"n": 1, "name": "or-1", "usable": true, "state": "ready",
            "gatewayCredit": {"limit": 10.0, "limitRemaining": 2.5}}]});
        let cfg = TeamProxyConfig::create_default(PoolKind::Gateway);
        let (cards, ..) = build_accounts_from_live(PoolKind::Gateway, &tp, None, &cfg, now_ms());
        assert_eq!(cards[0].gauges[0].percent, Some(75.0));
    }

    #[test]
    fn offline_cache_shows_cursor_usage_gateway_credit_and_stale_badges() {
        let now = now_ms();
        let cycle_end = now + 3 * 24 * 3_600_000;
        let cache = json!({"accounts": [
            {"name": "cur-1", "quota": {"cursorUsage": {"utilization": 0.42, "cycleEnd": cycle_end}, "updatedAt": now}},
            {"name": "cur-old", "quota": {"unified5h": 0.1, "updatedAt": now - 3 * 3_600_000}},
        ]});
        let (path, qpath) = temp_config_path_with_quota("offline-cursor", &cache);
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Cursor);
        cfg.quota_max_age_ms = Some(900_000);
        cfg.accounts = vec![test_oauth_account("cur-1", true), test_oauth_account("cur-old", true)];
        let (cards, _) = build_accounts_from_offline_config(PoolKind::Cursor, &path, &cfg, now);
        let _ = std::fs::remove_file(&qpath);
        let cur = cards.iter().find(|c| c.name == "cur-1").unwrap();
        assert_eq!(cur.gauges.len(), 1);
        assert_eq!(cur.gauges[0].label, "포함 사용량");
        assert_eq!(cur.gauges[0].percent, Some(42.0));
        assert!(cur.gauges[0].reset_text.contains("일"), "{}", cur.gauges[0].reset_text);
        assert!(!cur.quota_stale);
        let old = cards.iter().find(|c| c.name == "cur-old").unwrap();
        assert!(old.quota_stale, "a 3h-old reading is older than 2 x 15min");

        let cache = json!({"accounts": [
            {"name": "or-1", "quota": {"gatewayCredit": {"usage": 4.0, "limit": 8.0, "limitRemaining": 4.0}}},
            {"name": "or-2", "quota": {}},
        ]});
        let (path, qpath) = temp_config_path_with_quota("offline-gateway", &cache);
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Gateway);
        let mut k1 = test_oauth_account("or-1", true);
        k1.account_type = "apikey".to_string();
        let mut k2 = test_oauth_account("or-2", true);
        k2.account_type = "apikey".to_string();
        cfg.accounts = vec![k1, k2];
        let (cards, _) = build_accounts_from_offline_config(PoolKind::Gateway, &path, &cfg, now);
        let _ = std::fs::remove_file(&qpath);
        let g1 = cards.iter().find(|c| c.name == "or-1").unwrap();
        assert_eq!(g1.gauges[0].label, "크레딧");
        assert_eq!(g1.gauges[0].percent, Some(50.0));
        let g2 = cards.iter().find(|c| c.name == "or-2").unwrap();
        assert_eq!(g2.gauges[0].note.as_deref(), Some("서버 중지됨"));

        // Staleness rule mirrors the account manager.
        assert!(!quota_reading_stale(None, None, now));
        assert!(!quota_reading_stale(Some(now - 29 * 60_000), None, now));
        assert!(quota_reading_stale(Some(now - 31 * 60_000), None, now));
        assert!(quota_reading_stale(Some(now - 31 * 60_000), Some(0), now));
        assert!(!quota_reading_stale(Some(now - 31 * 60_000), Some(3_600_000), now));
    }

    #[test]
    fn error_reason_and_subscription_end_reach_the_card() {
        let now = now_ms();
        let tp = json!({"accounts": [
            {"n": 1, "name": "a1", "state": "error", "usable": false, "errorReason": "refresh-failed",
             "stale": true, "end": "2099-01-02T00:00:00Z"},
            {"n": 2, "name": "a2", "state": "error", "usable": false, "errorReason": "subscription-disabled"},
            {"n": 3, "name": "a3", "state": "ready", "usable": true},
        ]});
        let cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        let (cards, ..) = build_accounts_from_live(PoolKind::Anthropic, &tp, None, &cfg, now);
        let a1 = cards.iter().find(|c| c.name == "a1").unwrap();
        assert!(a1.error_message.as_deref().unwrap().ends_with("(refresh-failed)"));
        assert!(a1.needs_reauth);
        assert!(a1.quota_stale);
        assert_eq!(a1.subscription_end.as_deref(), Some("2099-01-02T00:00:00Z"));
        let a2 = cards.iter().find(|c| c.name == "a2").unwrap();
        assert!(!a2.needs_reauth, "a re-login does not fix an organization denial");
        assert!(a2.error_message.as_deref().unwrap().contains("(subscription-disabled)"));
        let a3 = cards.iter().find(|c| c.name == "a3").unwrap();
        assert!(a3.error_message.is_none() && !a3.needs_reauth && !a3.quota_stale);

        // Offline: a scheduled Codex cancellation shows its end date, an ended one parks.
        let mut acct = test_oauth_account("cx", true);
        acct.subscription_cancellation = Some(teamproxy_core::subscription::SubscriptionCancellation {
            status: "scheduled".to_string(),
            recorded_at: "2026-01-01T00:00:00Z".to_string(),
            ends_at: Some("2026-01-03T00:00:00Z".to_string()),
            ended_at: None,
            evidence: None,
        });
        // The shared normalizer writes millisecond ISO-8601 (same as the server's `end`).
        assert_eq!(
            offline_subscription_end(PoolKind::Codex, &acct).as_deref(),
            Some("2026-01-03T00:00:00.000Z")
        );
        assert_eq!(offline_subscription_end(PoolKind::Grok, &acct), None);

        let future = subscription_end_badge("2099-01-02T00:00:00Z", now);
        assert!(future.starts_with("구독 종료 예정 2099-01-0"), "{future}");
        let past = subscription_end_badge("2020-01-02T00:00:00Z", now);
        assert!(past.starts_with("구독 종료됨 (2020-01-0"), "{past}");
        assert_eq!(subscription_end_badge("soon", now), "구독 종료 soon");
    }

    /// [`ServiceOps`] that never touches the OS: `status` answers from `status`, every call is
    /// recorded.
    struct FakeServices {
        status: Result<ServiceStatus, String>,
        display_error: Option<&'static str>,
        /// What the service manager holds for every label.
        definition: ServiceDefinition,
        /// The pool whose registration fails, and why.
        install_error: Option<(PoolKind, &'static str)>,
        /// The pool whose config is a link to this file.
        linked_config: Option<(PoolKind, PathBuf)>,
        /// The pool whose server does not stop.
        purge_fails: Option<PoolKind>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeServices {
        fn new(status: Result<ServiceStatus, String>) -> Self {
            Self {
                status,
                display_error: None,
                definition: ServiceDefinition::Absent,
                install_error: None,
                linked_config: None,
                purge_fails: None,
                calls: Mutex::new(Vec::new()),
            }
        }
        /// Services that run the pool configs of `cfg_dir`.
        fn running_configs_in(cfg_dir: &Path) -> Self {
            let mut services = Self::new(Ok(service_state(true, true)));
            services.definition = ServiceDefinition::DefaultsIn(cfg_dir.to_path_buf());
            services
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ServiceOps for FakeServices {
        fn status_for_display(&self, label: &str) -> Result<ServiceStatus, String> {
            match self.display_error {
                Some(error) => Err(error.to_string()),
                None => self.status(label),
            }
        }
        fn status(&self, label: &str) -> Result<ServiceStatus, String> {
            self.calls.lock().unwrap().push(format!("status {label}"));
            self.status.clone().map(|mut s| {
                s.label = label.to_string();
                s
            })
        }
        fn install(&self, pool: PoolKind, _program: &Path, cfg_path: &Path) -> Result<ServiceInstallReport, String> {
            // The refusals themselves are tested where the shared install lives (server lifecycle).
            let label = ServiceConfig::default_label(pool.pool_key());
            let conflict = teamproxy_core::lifecycle::service_install_conflict(&label, None, pool, cfg_path, |l| self.definition(l));
            if let Some(why) = conflict {
                return Err(why);
            }
            self.calls.lock().unwrap().push(format!("install {label}"));
            match self.install_error {
                Some((failing, why)) if failing == pool => Err(why.to_string()),
                _ => Ok(ServiceInstallReport {
                    status: service_state(true, true),
                    stopped_pid: Some(31),
                    retired_legacy: Vec::new(),
                }),
            }
        }
        fn stop(&self, label: &str) -> Result<(), String> {
            self.calls.lock().unwrap().push(format!("stop {label}"));
            Ok(())
        }
        fn uninstall(&self, label: &str) -> Result<(), String> {
            self.calls.lock().unwrap().push(format!("uninstall {label}"));
            Ok(())
        }
        fn definition(&self, _label: &str) -> ServiceDefinition {
            self.definition.clone()
        }
        fn purge(&self, pool: PoolKind, _cfg_path: &Path) -> Result<PurgeReport, String> {
            self.calls.lock().unwrap().push(format!("purge {}", pool.pool_key()));
            if self.purge_fails == Some(pool) {
                return Err("still running".to_string());
            }
            let linked = self.linked_config.clone().filter(|(linked, _)| *linked == pool);
            Ok(PurgeReport { kept_target: linked.map(|(_, target)| target) })
        }
    }

    fn service_state(installed: bool, running: bool) -> ServiceStatus {
        ServiceStatus {
            label: String::new(),
            installed,
            enabled: installed,
            running,
            pid: None,
            detail: None,
            legacy: Vec::new(),
        }
    }

    /// `bin_dir` holds the `name` command in this OS's form (`name` link, `name.cmd` shim).
    #[test]
    fn changed_os_registration_survives_a_failed_preference_write() {
        for enabled in [true, false] {
            let dir = unique_temp_dir(if enabled { "on-write" } else { "off-write" });
            let file = dir.join("not-a-directory");
            std::fs::write(&file, b"keep").unwrap();
            let saved = modify_gui_preferences_at(&file.join("prefs.json"), |p| p.always_on = enabled)
                .map(|_| ()).map_err(|e| format!("GUI 설정 저장 실패: {e}"));
            assert!(saved.is_err());
            let result = finish_always_on(AlwaysOnOutcome {
                message: "OS 변경 완료".into(),
                partial_failure: false,
            }, saved);
            assert!(result.partial_failure && result.message.contains("OS 변경 완료"));
            assert!(result.message.contains("저장 실패"));
            assert_eq!(std::fs::read(file).unwrap(), b"keep");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn install_status_query_error_does_not_hide_a_running_service_from_uninstall() {
        let (dir, _, bin, cfg) = install_layout("install-display-error");
        let mut services = FakeServices::running_configs_in(&cfg);
        services.display_error = Some("systemctl is-enabled failed");
        let view = install_pool_status(PoolKind::Codex, &bin, &cfg, &services);
        assert_eq!(view.service_error.as_deref(), services.display_error);

        uninstall_cli_and_services_at(&bin, &cfg, false, &services).unwrap();
        let calls = services.calls();
        assert!(calls.contains(&format!("stop {}", view.service_label)));
        assert!(calls.contains(&format!("uninstall {}", view.service_label)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn install_status_follows_file_links_and_distinguishes_a_failed_query() {
        let (dir, target, bin, cfg) = install_layout("install-status");
        let pool = PoolKind::Codex;
        let absent = FakeServices::new(Ok(service_state(false, false)));
        let failed = FakeServices::new(Err("서비스 조회 거부".into()));
        let link = create_multicall_link(&target, &bin, pool.cli_name()).unwrap();
        let installed = install_pool_status(pool, &bin, &cfg, &absent);
        assert!(installed.link_installed && !installed.service_installed && installed.service_error.is_none());
        if link.is_symlink() {
            std::fs::remove_file(&target).unwrap();
            assert!(!install_pool_status(pool, &bin, &cfg, &absent).link_installed);
        }
        std::fs::remove_file(&link).unwrap();
        std::fs::create_dir(&link).unwrap();
        assert!(!install_pool_status(pool, &bin, &cfg, &absent).link_installed);
        let unknown = install_pool_status(pool, &bin, &cfg, &failed);
        assert_eq!(unknown.service_error.as_deref(), Some("서비스 조회 거부"));
        let _ = std::fs::remove_dir_all(dir);
    }

    fn alias_installed(bin_dir: &Path, name: &str) -> bool {
        std::fs::read_dir(bin_dir).unwrap().flatten().any(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            file == name || file.strip_prefix(name).is_some_and(|rest| rest.starts_with('.'))
        })
    }

    /// A temp install layout: the running CLI binary in `app/`, the link folder `bin/`, the
    /// config folder `cfg/` — never the real home.
    fn install_layout(tag: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let dir = unique_temp_dir(tag);
        let cli_bin = dir
            .join("app")
            .join(format!("teamproxy{}", std::env::consts::EXE_SUFFIX));
        std::fs::create_dir_all(cli_bin.parent().unwrap()).unwrap();
        std::fs::write(&cli_bin, b"running teamproxy").unwrap();
        let bin_dir = dir.join("bin");
        let cfg_dir = dir.join("cfg");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&cfg_dir).unwrap();
        (dir, cli_bin, bin_dir, cfg_dir)
    }

    /// PR #98 M3: a real `teamproxy` binary already in the link folder survives the GUI install
    /// (and uninstall) untouched, and the result message says it was kept.
    #[test]
    fn gui_install_keeps_a_real_teamproxy_binary_in_the_bin_dir() {
        let (dir, cli_bin, bin_dir, cfg_dir) = install_layout("keep-real-bin");
        let real = teamproxy_platform::self_binary_path(&bin_dir);
        std::fs::write(&real, b"another real teamproxy").unwrap();
        let services = FakeServices::new(Ok(service_state(false, false)));

        let msg = install_cli_and_services_at(&cli_bin, &bin_dir, &cfg_dir, false, &services)
            .expect("install");
        assert!(msg.contains("보존"), "{msg}");
        assert!(msg.contains(&real.display().to_string()), "{msg}");
        let meta = real.symlink_metadata().unwrap();
        assert!(meta.file_type().is_file(), "still a real file, not a link");
        assert_eq!(std::fs::read(&real).unwrap(), b"another real teamproxy");
        // The pool commands were installed; no service was touched (registration off).
        for pool in PoolKind::ALL {
            assert!(alias_installed(&bin_dir, pool.cli_name()), "{} installed", pool.cli_name());
        }
        assert!(services.calls().is_empty(), "{:?}", services.calls());

        // Uninstall removes the pool links but never the real binary.
        let msg = uninstall_cli_and_services_at(&bin_dir, &cfg_dir, false, &services)
            .expect("uninstall");
        assert!(msg.contains("제거"), "{msg}");
        assert_eq!(std::fs::read(&real).unwrap(), b"another real teamproxy");
        for pool in PoolKind::ALL {
            assert!(!alias_installed(&bin_dir, pool.cli_name()), "{} removed", pool.cli_name());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gui_install_creates_the_self_link_when_none_exists_and_uninstall_removes_it() {
        let (dir, cli_bin, bin_dir, cfg_dir) = install_layout("self-link-create");
        let services = FakeServices::new(Ok(service_state(false, false)));
        let msg = install_cli_and_services_at(&cli_bin, &bin_dir, &cfg_dir, false, &services)
            .expect("install");
        assert!(!msg.contains("보존"), "{msg}");
        let link = teamproxy_platform::self_link_path(&bin_dir);
        assert!(link.symlink_metadata().is_ok(), "teamproxy command installed");
        assert!(self_link_removable(&bin_dir));
        // Installing again over its own link is a no-op success, never "kept another binary".
        assert_ne!(plan_self_link(&cli_bin, &bin_dir), SelfLinkPlan::KeepExistingBinary);
        let again = install_cli_and_services_at(&cli_bin, &bin_dir, &cfg_dir, false, &services)
            .expect("reinstall");
        assert!(!again.contains("보존"), "{again}");
        assert!(link.symlink_metadata().is_ok());

        uninstall_cli_and_services_at(&bin_dir, &cfg_dir, false, &services).expect("uninstall");
        assert!(link.symlink_metadata().is_err(), "link removed");
        assert!(cli_bin.is_file(), "the running binary is never touched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PR #98 L32: a service whose state cannot be read is a reported failure, not "absent";
    /// every other step still runs.
    #[test]
    fn gui_uninstall_reports_a_failed_service_status_instead_of_swallowing_it() {
        let (dir, cli_bin, bin_dir, cfg_dir) = install_layout("uninstall-status-err");
        let ok = FakeServices::new(Ok(service_state(false, false)));
        install_cli_and_services_at(&cli_bin, &bin_dir, &cfg_dir, false, &ok).expect("install");

        let failing = FakeServices::new(Err("Failed to connect to bus".to_string()));
        let err = uninstall_cli_and_services_at(&bin_dir, &cfg_dir, false, &failing).unwrap_err();
        assert!(err.contains("상태 조회"), "{err}");
        assert!(err.contains("Failed to connect to bus"), "{err}");
        // No stop/uninstall was attempted on an unknown state, but the links were still removed.
        assert!(failing.calls().iter().all(|c| c.starts_with("status ")), "{:?}", failing.calls());
        assert_eq!(failing.calls().len(), PoolKind::ALL.len());
        for pool in PoolKind::ALL {
            assert!(!alias_installed(&bin_dir, pool.cli_name()), "{} removed", pool.cli_name());
        }

        // An installed, running service is stopped then removed.
        let installed = FakeServices::running_configs_in(&cfg_dir);
        uninstall_cli_and_services_at(&bin_dir, &cfg_dir, false, &installed).expect("uninstall");
        let label = ServiceConfig::default_label(PoolKind::Anthropic.pool_key());
        let calls = installed.calls();
        let stop = calls.iter().position(|c| *c == format!("stop {label}")).expect("stopped");
        let rm = calls.iter().position(|c| *c == format!("uninstall {label}")).expect("removed");
        assert!(stop < rm, "{calls:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A linked config loses only its link: the result says so and names the file that stays, also
    /// when another step failed.
    #[test]
    fn gui_uninstall_names_the_file_behind_a_linked_config() {
        let (dir, _, bin_dir, cfg_dir) = install_layout("linked-config");
        let target = dir.join("dotfiles").join("claude.json");
        let mut services = FakeServices::new(Ok(service_state(false, false)));
        services.linked_config = Some((PoolKind::Anthropic, target.clone()));
        let expected = PurgeReport { kept_target: Some(target.clone()) }
            .kept_note(&pool_config_path(&cfg_dir, PoolKind::Anthropic))
            .unwrap();
        let msg = uninstall_cli_and_services_at(&bin_dir, &cfg_dir, true, &services).expect("uninstall");
        assert!(msg.contains(&expected), "{msg}");

        services.linked_config = None;
        let msg = uninstall_cli_and_services_at(&bin_dir, &cfg_dir, true, &services).expect("uninstall");
        assert!(!msg.contains("링크만"), "{msg}");

        services.linked_config = Some((PoolKind::Anthropic, target));
        services.purge_fails = Some(PoolKind::Codex);
        let err = uninstall_cli_and_services_at(&bin_dir, &cfg_dir, true, &services).unwrap_err();
        assert!(err.contains("still running") && err.contains(&expected), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Labels are per OS user: a service that runs another `HOME`'s config is neither removed nor
    /// taken over, and a pool whose service could not be checked keeps its files.
    #[test]
    fn gui_install_and_uninstall_leave_a_service_of_another_config_alone() {
        let (dir, cli_bin, bin_dir, cfg_dir) = install_layout("foreign-service");
        let acted = |services: &FakeServices| -> Vec<String> {
            services.calls().into_iter().filter(|c| !c.starts_with("status ")).collect()
        };
        let purges: Vec<String> = PoolKind::ALL.iter().map(|p| format!("purge {}", p.pool_key())).collect();

        let foreign = FakeServices::running_configs_in(&dir.join("real"));
        let msg = uninstall_cli_and_services_at(&bin_dir, &cfg_dir, true, &foreign).expect("uninstall");
        assert!(msg.contains("건드리지 않았습니다"), "{msg}");
        assert_eq!(acted(&foreign), purges, "only this config's own files were purged");

        let foreign = FakeServices::running_configs_in(&dir.join("real"));
        let err = install_cli_and_services_at(&cli_bin, &bin_dir, &cfg_dir, true, &foreign).unwrap_err();
        assert!(err.contains("다른 설정"), "{err}");
        assert!(acted(&foreign).is_empty(), "{:?}", foreign.calls());
        assert!(!pool_config_path(&cfg_dir, PoolKind::Anthropic).exists(), "no config left for a refused service");

        let unreadable = FakeServices::new(Err("조회 거부".into()));
        assert!(uninstall_cli_and_services_at(&bin_dir, &cfg_dir, true, &unreadable).is_err());
        assert!(acted(&unreadable).is_empty(), "{:?}", unreadable.calls());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One pool's service cannot be registered: the other five still get their commands and
    /// services, and the message names only the failure.
    #[test]
    fn gui_install_goes_on_with_the_other_pools_when_one_registration_fails() {
        let (dir, cli_bin, bin_dir, cfg_dir) = install_layout("one-pool-fails");
        let mut services = FakeServices::new(Ok(service_state(false, false)));
        services.install_error = Some((PoolKind::Anthropic, "Bootstrap failed: 5"));
        let err = install_cli_and_services_at(&cli_bin, &bin_dir, &cfg_dir, true, &services).unwrap_err();
        assert!(err.contains("Claude") && err.contains("Bootstrap failed: 5"), "{err}");
        assert_eq!(err.matches("등록 실패").count(), 1, "{err}");
        for pool in PoolKind::ALL {
            assert!(alias_installed(&bin_dir, pool.cli_name()), "{} installed", pool.cli_name());
            let label = ServiceConfig::default_label(pool.pool_key());
            assert!(services.calls().contains(&format!("install {label}")), "{:?}", services.calls());
        }

        // All of them fine: the message says which running servers the services took over.
        let services = FakeServices::new(Ok(service_state(false, false)));
        let ok = install_cli_and_services_at(&cli_bin, &bin_dir, &cfg_dir, true, &services).unwrap();
        assert!(ok.contains("서비스에 넘김"), "{ok}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Neither a copy that will be gone (temp folder here; a disk image or App Translocation on
    /// macOS) nor a replaced image Linux calls `… (deleted)` is registered; an installed CLI on
    /// `PATH` stands in for the first, and a development build may still be installed.
    #[test]
    fn gui_registers_only_executables_that_will_still_be_there() {
        let (dir, in_temp, _, _) = install_layout("lasting-exe");
        // A development build, wherever this test binary itself was built.
        let lasting = dir.join("target").join("debug").join("teamproxy-gui");
        std::fs::create_dir_all(lasting.parent().unwrap()).unwrap();
        std::fs::write(&lasting, b"development build").unwrap();
        assert_eq!(autostart_exe(Some(&lasting)), Ok(lasting.clone()));
        assert!(autostart_exe(Some(&in_temp)).unwrap_err().contains("임시 폴더"));
        let replaced = lasting.with_file_name("teamproxy-gui (deleted)");
        assert!(autostart_exe(Some(&replaced)).unwrap_err().contains("다시 켠 뒤"));
        assert!(autostart_exe(None).is_err());

        assert_eq!(select_installable_cli_bin([in_temp.clone(), lasting.clone()]), Ok(lasting));
        assert!(select_installable_cli_bin([in_temp]).unwrap_err().contains("임시 폴더"));
        assert!(select_installable_cli_bin([]).unwrap_err().contains("찾을 수 없습니다"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gui_install_and_external_cli_install_fail_immediately_when_shared_lock_is_held() {
        let (dir, cli_bin, bin_dir, cfg_dir) = install_layout("install-shared-lock");
        let services = FakeServices::new(Ok(service_state(false, false)));

        let held = teamproxy_core::cli_tools::try_acquire_install_lock_in(&cfg_dir)
            .expect("pre-acquire shared install lock");

        // 1. Unified GUI CLI/service install must refuse immediately without creating links/services.
        let err = install_cli_and_services_at(&cli_bin, &bin_dir, &cfg_dir, true, &services)
            .unwrap_err();
        assert!(err.contains("다른 설치가 진행 중"), "{err}");
        assert!(services.calls().is_empty(), "locked install must not touch OS services");
        for pool in PoolKind::ALL {
            assert!(!alias_installed(&bin_dir, pool.cli_name()), "locked install must not create {}", pool.cli_name());
        }

        // 2. GUI external CLI install must also refuse immediately on the same shared lock
        //    (cancelled flag guarantees zero network even if lock were bypassed).
        let ext_err = install_external_cli_in(
            &cfg_dir,
            PoolKind::Anthropic,
            Arc::new(AtomicBool::new(true)),
            Arc::new(Mutex::new(Vec::new())),
        )
        .await
        .unwrap_err();
        assert!(ext_err.contains("다른 설치가 진행 중"), "{ext_err}");

        // 3. Releasing the shared lock allows GUI install to proceed normally.
        drop(held);
        let ok = install_cli_and_services_at(&cli_bin, &bin_dir, &cfg_dir, false, &services)
            .expect("install succeeds once lock is released");
        assert!(ok.contains("설치했습니다"), "{ok}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn service_liveness_needs_a_live_pid() {
        // A service reported running with a dead PID is not "실행 중".
        assert!(service_running_verified(true, None, |_| false));
        assert!(service_running_verified(true, Some(5), |_| true));
        assert!(!service_running_verified(true, Some(5), |_| false));
        assert!(!service_running_verified(false, Some(5), |_| true));
    }

    #[test]
    fn oauth_source_and_child_env_rules() {
        assert_eq!(oauth_source("login", false), "login");
        assert_eq!(oauth_source("import", false), "import");
        assert_eq!(oauth_source("login", true), "reauth");
        assert_eq!(oauth_source("import", true), "reauth");

        let vars = vec![
            (OsString::from("TEAMCLAUDE_CONFIG"), OsString::from("/x.json")),
            (OsString::from("TEAMCLAUDE_PROVIDER"), OsString::from("codex")),
            (OsString::from("PATH"), OsString::from("/bin")),
            (OsString::from("XTEAMCLAUDE_NOT"), OsString::from("1")),
        ];
        assert_eq!(
            teamclaude_env_keys(vars),
            vec![OsString::from("TEAMCLAUDE_CONFIG"), OsString::from("TEAMCLAUDE_PROVIDER")]
        );
    }

    /// `codex login` first prints its own callback server's address (the first line below is its
    /// real wording). Only the sign-in page is opened and shown.
    #[test]
    fn codex_login_opens_only_the_https_sign_in_page() {
        assert_eq!(extract_https_url("Starting local login server on http://localhost:1455."), None);
        assert_eq!(extract_https_url("http://localhost:1455/auth/callback"), None);
        for line in [
            "https://auth.openai.com/oauth/authorize?redirect_uri=http%3A%2F%2Flocalhost%3A1455",
            "  open \"https://auth.openai.com/codex/device\", then enter the code",
        ] {
            let url = extract_https_url(line).unwrap();
            assert!(url.starts_with("https://auth.openai.com/") && !url.ends_with(['"', ',']), "{url}");
        }
    }

    #[test]
    fn autostart_covers_pools_with_accounts_or_a_remote_client() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        assert!(!pool_wants_server(&cfg));
        cfg.client = Some(RemoteClientConfig {
            url: "https://host.ts.net:8444".to_string(),
            token: "tok".to_string(),
            extra: Default::default(),
        });
        assert!(pool_wants_server(&cfg));
        cfg.client = None;
        cfg.accounts.push(test_oauth_account("a", true));
        assert!(pool_wants_server(&cfg));
    }

    #[tokio::test]
    async fn api_key_accounts_are_claude_only() {
        for pool in [PoolKind::Grok, PoolKind::Codex, PoolKind::Agy, PoolKind::Cursor, PoolKind::Gateway] {
            let err = add_api_key_account(pool, "k".to_string(), "sk-test".to_string())
                .await
                .unwrap_err();
            assert!(err.contains("지원하지 않습니다"), "{pool:?}: {err}");
        }
    }

    #[test]
    fn gui_preferences_default_to_auto_update_on_even_for_old_files() {
        let fresh = GuiPreferences::default();
        assert!(fresh.auto_update && !fresh.always_on);
        assert!(fresh.held_update_version.is_none() && fresh.pending_updated_from.is_none());

        // A file written before the self-updater existed.
        let old: GuiPreferences = serde_json::from_str(r#"{"alwaysOn":true}"#).unwrap();
        assert!(old.always_on && old.auto_update);
        let empty: GuiPreferences = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, GuiPreferences::default());
        assert!(empty.notify_before_stop && empty.notify_on_resume);

        let full = GuiPreferences {
            always_on: true,
            auto_update: false,
            held_update_version: Some("2.0.21".to_string()),
            pending_updated_from: Some("2.0.20".to_string()),
            ..GuiPreferences::default()
        };
        let text = serde_json::to_string(&full).unwrap();
        assert!(text.contains("\"autoUpdate\":false"));
        assert!(text.contains("\"heldUpdateVersion\":\"2.0.21\""));
        assert!(text.contains("\"pendingUpdatedFrom\":\"2.0.20\""));
        assert_eq!(serde_json::from_str::<GuiPreferences>(&text).unwrap(), full);
    }

    /// The app has no field for `routePrefixes`: what it saves about an account leaves them as they are.
    #[tokio::test]
    async fn account_changes_saved_by_the_app_keep_route_prefixes() {
        let dir = unique_temp_dir("route-prefixes");
        let _guard = TempDirGuard(dir.clone());
        let path = dir.join("teamgateway.json");
        let routes = serde_json::json!(["/v1/videos"]);
        let raw = serde_json::json!({
            "provider": "gateway",
            "proxy": { "port": teamproxy_testkit::closed_port(), "apiKey": "tc-routes" },
            "accounts": [
                { "id": "acc-1", "name": "chat", "type": "apikey", "apiKey": "k1" },
                { "id": "acc-2", "name": "video", "type": "apikey", "apiKey": "k2", "routePrefixes": routes }
            ]
        });
        std::fs::write(&path, raw.to_string()).unwrap();

        rename_account_in_config(&path, PoolKind::Gateway, "acc-2", "video", "영상").unwrap();
        rename_model_at(PoolKind::Gateway, &path, "old".into(), "new".into()).await.unwrap();
        atomic_config_update(&path, PoolKind::Gateway, |c| {
            c.accounts[1].enabled = Some(false);
            c.accounts[1].priority = Some(2);
            Ok(())
        })
        .unwrap();

        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["accounts"][1]["name"], "영상");
        assert_eq!(saved["accounts"][1]["enabled"], false);
        assert_eq!(saved["accounts"][1]["routePrefixes"], routes);
        assert!(saved["accounts"][0].get("routePrefixes").is_none());
    }

    /// Files 2.0.47 left behind (`tests/fixtures/v2.0.47`: the pool and BYOK files were written by
    /// its CLI from made-up accounts, the app's own by hand after its `GuiPreferences`).
    #[test]
    fn files_written_by_2_0_47_open_unchanged() {
        use teamproxy_core::account_manager::AccountManager;
        use teamproxy_core::byok::{load_shared_byok_config, save_shared_byok_config_atomic};
        let dir = unique_temp_dir("saved-by-2-0-47");
        let _guard = TempDirGuard(dir.clone());
        let json = |text: &str| serde_json::from_str::<Value>(text).unwrap();
        let on_disk = |path: &Path| json(&std::fs::read_to_string(path).unwrap());
        let place = |name: &str, text: &str| {
            let path = dir.join(name);
            std::fs::write(&path, text).unwrap();
            path
        };

        let claude = include_str!("../tests/fixtures/v2.0.47/teamclaude.json");
        let codex = include_str!("../tests/fixtures/v2.0.47/teamcodex.json");
        let gateway = include_str!("../tests/fixtures/v2.0.47/teamgateway.json");
        for (pool, text, accounts) in [
            (PoolKind::Anthropic, claude, json!([["계정 1", true], ["계정 2", false]])),
            (PoolKind::Codex, codex, json!([["codex-1", true]])),
            (PoolKind::Gateway, gateway, json!([["키 1", true]])),
        ] {
            let path = place(&format!("{}.json", pool.cli_name()), text);
            let cfg = load_config(&path).unwrap().unwrap();
            assert_eq!(cfg.pool_kind(), pool);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{pool:?}: opening rewrites nothing");
            let status = AccountManager::from_config(&cfg).get_status(true);
            let listed = status["accounts"].as_array().unwrap().iter();
            let listed: Vec<Value> = listed.map(|a| json!([a["name"], a["enabled"]])).collect();
            assert_eq!(json!(listed), accounts, "{pool:?}");
            teamproxy_core::config::save_config_atomic(&path, &cfg).unwrap();
            assert_eq!(on_disk(&path), json(text), "{pool:?}: saving loses and adds nothing");
        }

        let text = include_str!("../tests/fixtures/v2.0.47/teamproxy-byok.json");
        let path = place("teamproxy-byok.json", text);
        let byok = load_shared_byok_config(&path).unwrap().unwrap();
        assert!(byok.has_valid_key() && byok.has_basic_auth());
        save_shared_byok_config_atomic(&path, &byok).unwrap();
        assert_eq!(on_disk(&path), json(text));

        // The app's settings gain the two notice switches, on until turned off; the rest stays.
        let text = include_str!("../tests/fixtures/v2.0.47/teamproxy-gui.json");
        let path = place("teamproxy-gui.json", text);
        let prefs = read_stored_gui_preferences(&path);
        assert!(prefs.always_on && !prefs.auto_update);
        assert!(prefs.notify_before_stop && prefs.notify_on_resume);
        modify_gui_preferences_at(&path, |p| p.notify_on_resume = false).unwrap();
        let mut expected = json(text);
        expected["notifyBeforeStop"] = json!(true);
        expected["notifyOnResume"] = json!(false);
        assert_eq!(on_disk(&path), expected);
    }

    #[test]
    fn first_gui_launch_only_without_gui_prefs_and_pool_configs() {
        let empty = unique_temp_dir("first-launch-empty");
        assert!(first_gui_launch_at(&empty.join("teamproxy-gui.json"), &empty));

        let with_prefs = unique_temp_dir("first-launch-prefs");
        std::fs::write(with_prefs.join("teamproxy-gui.json"), "{}").unwrap();
        assert!(!first_gui_launch_at(&with_prefs.join("teamproxy-gui.json"), &with_prefs));

        for (tag, file) in [("claude", "teamclaude.json"), ("legacy-cursor", "teamcursor.json"), ("gateway", "teamgateway.json")] {
            let dir = unique_temp_dir(&format!("first-launch-{tag}"));
            std::fs::write(dir.join(file), "{}").unwrap();
            assert!(!first_gui_launch_at(&dir.join("teamproxy-gui.json"), &dir), "{file}");
        }
    }

    #[test]
    fn always_on_toggle_keeps_the_update_preferences() {
        let dir = unique_temp_dir("gui-prefs");
        let path = dir.join("teamproxy-gui.json");
        // Missing file: defaults + the one change.
        let saved = modify_gui_preferences_at(&path, |p| p.auto_update = false).unwrap();
        assert!(!saved.auto_update && !saved.always_on);
        modify_gui_preferences_at(&path, |p| p.held_update_version = Some("2.0.21".to_string())).unwrap();
        modify_gui_preferences_at(&path, |p| p.pending_updated_from = Some("2.0.20".to_string())).unwrap();

        // The Always-On switch (both directions) changes only `alwaysOn`.
        modify_gui_preferences_at(&path, |p| p.always_on = true).unwrap();
        let on = read_stored_gui_preferences(&path);
        assert_eq!(
            on,
            GuiPreferences {
                always_on: true,
                auto_update: false,
                held_update_version: Some("2.0.21".to_string()),
                pending_updated_from: Some("2.0.20".to_string()),
                ..GuiPreferences::default()
            }
        );
        modify_gui_preferences_at(&path, |p| p.always_on = false).unwrap();
        let off = read_stored_gui_preferences(&path);
        assert_eq!(off, GuiPreferences { always_on: false, ..on });

        // Unknown / unreadable file content falls back to defaults instead of failing.
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(read_stored_gui_preferences(&path), GuiPreferences::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gui_preference_writes_keep_unknown_fields_and_share_the_core_auto_update_rule() {
        let dir = unique_temp_dir("gui-prefs-extra");
        let path = dir.join("teamproxy-gui.json");
        std::fs::write(&path, r#"{"alwaysOn":false,"autoUpdate":true,"futureField":{"x":[1,2]}}"#).unwrap();
        // The CLI/headless writer and the GUI writer see each other's changes and the unknown field.
        teamproxy_core::auto_update::set_auto_update_enabled_at(&path, false).unwrap();
        assert!(!read_stored_gui_preferences(&path).auto_update);
        modify_gui_preferences_at(&path, |p| p.always_on = true).unwrap();
        let stored = teamproxy_core::auto_update::read_prefs_at(&path);
        assert_eq!(stored.get("futureField"), Some(&serde_json::json!({"x":[1,2]})));
        assert_eq!(stored.get("alwaysOn"), Some(&serde_json::Value::Bool(true)));
        assert!(!teamproxy_core::auto_update::load_auto_update_enabled_at(&path));

        // A non-boolean `autoUpdate` reads the same (default on) in the GUI and in core.
        std::fs::write(&path, r#"{"autoUpdate":"no"}"#).unwrap();
        assert_eq!(
            read_stored_gui_preferences(&path).auto_update,
            teamproxy_core::auto_update::load_auto_update_enabled_at(&path)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_gui_preference_updates_do_not_lose_either_toggle() {
        let dir = unique_temp_dir("gui-prefs-lock");
        let path = dir.join("teamproxy-gui.json");
        let p1 = path.clone();
        let p2 = path.clone();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let b1 = barrier.clone();
        let b2 = barrier.clone();
        // The waiter waits for the other writer's lock release: under the hang guard, not the
        // product's 10 s, which a loaded machine's slow fsync can outlast.
        let guard = teamproxy_testkit::HANG_GUARD;
        let t1 = std::thread::spawn(move || {
            b1.wait();
            modify_gui_preferences_within(&p1, guard, |p| p.always_on = true).unwrap();
        });
        let t2 = std::thread::spawn(move || {
            b2.wait();
            modify_gui_preferences_within(&p2, guard, |p| p.auto_update = false).unwrap();
        });
        t1.join().unwrap();
        t2.join().unwrap();
        let final_prefs = read_stored_gui_preferences(&path);
        assert!(final_prefs.always_on, "always_on toggle must survive concurrent save");
        assert!(!final_prefs.auto_update, "auto_update toggle must survive concurrent save");
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn spawn_loopback_release_server(
        latest_version: &str,
        asset_name: &str,
    ) -> (
        ReleaseSourceConfig,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let repo = teamproxy_core::updater::RELEASE_REPO.to_string();
        let expected_path = format!("/repos/{repo}/releases/latest");
        let payload = json!({
            "tag_name": format!("v{latest_version}"),
            "assets": [{
                "name": asset_name,
                "browser_download_url": format!("{base}/download/{asset_name}"),
            }]
        })
        .to_string();
        let metadata_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let asset_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let meta_counter = metadata_hits.clone();
        let asset_counter = asset_hits.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                    if buf.len() > 64 * 1024 {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&buf);
                let path = req.split_whitespace().nth(1).unwrap_or("/");
                let (status, body) = if path == expected_path {
                    meta_counter.fetch_add(1, AtomicOrdering::SeqCst);
                    ("200 OK", payload.as_str())
                } else {
                    asset_counter.fetch_add(1, AtomicOrdering::SeqCst);
                    ("404 Not Found", "")
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        let config = ReleaseSourceConfig {
            repo,
            api_base: base.clone(),
            web_base: base,
            public_keys: Vec::new(),
            allow_loopback_for_test: true,
        };
        (config, metadata_hits, asset_hits, task)
    }

    #[tokio::test]
    async fn self_update_with_probe_uses_disk_baseline_against_loopback_release_server() {
        let dir = unique_temp_dir("gui-self-update-probe");
        let _guard = TempDirGuard(dir.clone());
        let marker = dir.join("self-update-applied.json");
        let app_bundle = dir.join("TeamProxy.app");
        let expected_probe_bin = app_bundle.join("Contents").join("MacOS").join("teamproxy");
        let target = SelfUpdateTarget::MacosAppBundle {
            app_bundle,
            arch: "arm64".to_string(),
        };
        let asset_name_40 = teamproxy_core::updater::release_asset_name(
            "2.0.40",
            teamproxy_core::updater::ReleaseAssetKind::MacosAppZip {
                arch: "arm64".to_string(),
            },
        );
        let (config_40, meta_40, asset_40, server_40) =
            spawn_loopback_release_server("2.0.40", &asset_name_40).await;

        let probed_paths = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
        let probed_paths_ref = probed_paths.clone();
        let probe: VersionProbe = Arc::new(move |bin: &Path| {
            probed_paths_ref.lock().unwrap().push(bin.to_path_buf());
            Some("2.0.40".to_string())
        });

        // 1) Disk `--version` already reports 2.0.40 while running GUI is 2.0.37, and latest is 2.0.40:
        //    check reports up-to-date with current == "2.0.40", and direct install returns UpToDate
        //    with zero asset download requests.
        let info = check_self_update_with_probe(
            &config_40,
            target.clone(),
            marker.clone(),
            "2.0.37".to_string(),
            probe.clone(),
        )
        .await
        .expect("loopback check 2.0.40");
        assert!(!info.update_available);
        assert_eq!(info.current, "2.0.40");
        assert_eq!(info.latest, "2.0.40");
        assert!(info.supported);
        assert_eq!(meta_40.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(asset_40.load(AtomicOrdering::SeqCst), 0);

        let outcome = install_self_update_with_probe(
            &config_40,
            target.clone(),
            marker.clone(),
            "2.0.37".to_string(),
            Arc::new(SelfUpdateProgress::default()),
            Arc::new(AtomicBool::new(false)),
            probe.clone(),
        )
        .await
        .expect("loopback install 2.0.40");
        assert_eq!(
            outcome,
            SelfUpdateOutcome::UpToDate {
                current: "2.0.40".to_string(),
                latest: "2.0.40".to_string(),
            }
        );
        assert_eq!(meta_40.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(
            asset_40.load(AtomicOrdering::SeqCst),
            0,
            "already-installed disk version must trigger zero asset downloads"
        );
        server_40.abort();

        // 2) Disk `--version` reports 2.0.40 while latest release is 2.0.41:
        //    check reports update_available == true, current == "2.0.40", latest == "2.0.41".
        let asset_name_41 = teamproxy_core::updater::release_asset_name(
            "2.0.41",
            teamproxy_core::updater::ReleaseAssetKind::MacosAppZip {
                arch: "arm64".to_string(),
            },
        );
        let (config_41, meta_41, asset_41, server_41) =
            spawn_loopback_release_server("2.0.41", &asset_name_41).await;

        let info_41 = check_self_update_with_probe(
            &config_41,
            target,
            marker,
            "2.0.37".to_string(),
            probe,
        )
        .await
        .expect("loopback check 2.0.41");
        assert!(info_41.update_available);
        assert_eq!(info_41.current, "2.0.40");
        assert_eq!(info_41.latest, "2.0.41");
        assert!(info_41.supported);
        assert_eq!(meta_41.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(asset_41.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(
            probed_paths.lock().unwrap().as_slice(),
            &[
                expected_probe_bin.clone(),
                expected_probe_bin.clone(),
                expected_probe_bin,
            ]
        );
        server_41.abort();
    }

    #[test]
    fn self_update_progress_follows_engine_events() {
        let progress = SelfUpdateProgress::default();
        assert_eq!(progress.snapshot(), (SelfUpdatePhase::Downloading, 0, None));
        progress.record(&UpdateEvent::Check {
            current: "2.0.20".to_string(),
            latest: "2.0.21".to_string(),
            update_available: true,
            asset: None,
        });
        assert_eq!(progress.snapshot(), (SelfUpdatePhase::Downloading, 0, None));
        progress.record(&UpdateEvent::Download { received: 10, total: Some(40) });
        assert_eq!(progress.snapshot(), (SelfUpdatePhase::Downloading, 10, Some(40)));
        progress.record(&UpdateEvent::Download { received: 20, total: None });
        assert_eq!(progress.snapshot(), (SelfUpdatePhase::Downloading, 20, None));
        progress.record(&UpdateEvent::Verify { asset: "a".to_string() });
        assert_eq!(progress.snapshot().0, SelfUpdatePhase::Verifying);
        progress.record(&UpdateEvent::Apply { version: "2.0.21".to_string() });
        assert_eq!(progress.snapshot().0, SelfUpdatePhase::Applying);

        let err = redact_update_error(SelfUpdateError::new(
            teamproxy_core::updater::UpdateFailureKind::Network,
            "요청 실패 access_token=sk-ant-oat01-SECRETSECRETSECRET",
        ));
        assert!(!err.message.contains("SECRETSECRETSECRET"), "{}", err.message);
    }

    #[test]
    fn always_on_follows_os_autostart_and_allow_no_accounts_skips_remote_clients() {
        let stored_on = GuiPreferences { always_on: true, ..GuiPreferences::default() };
        assert!(!sync_preferences_with_os(stored_on, false).always_on);
        let stored_off = GuiPreferences::default();
        assert!(sync_preferences_with_os(stored_off, true).always_on);

        let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        cfg.proxy.allow_no_accounts = None;
        assert!(needs_allow_no_accounts(&cfg));
        cfg.client = Some(RemoteClientConfig {
            url: "https://host.ts.net:8444".to_string(),
            token: "tok".to_string(),
            extra: Default::default(),
        });
        assert!(!needs_allow_no_accounts(&cfg));
        cfg.client = None;
        cfg.proxy.allow_no_accounts = Some(true);
        assert!(!needs_allow_no_accounts(&cfg));
        cfg.proxy.allow_no_accounts = None;
        cfg.accounts.push(test_oauth_account("a", true));
        assert!(!needs_allow_no_accounts(&cfg));
    }

    #[test]
    fn gateway_name_suggestion_skips_used_numbers() {
        let card = |name: &str| AccountCardVm {
            n: 1,
            id: format!("acc_{name}"),
            name: name.to_string(),
            plan: String::new(),
            email_masked: String::new(),
            status_code: "ready".to_string(),
            status_label: "대기".to_string(),
            order: None,
            priority: None,
            enabled: true,
            usable: true,
            is_active: false,
            is_manual: false,
            active_requests: 0,
            error_message: None,
            needs_reauth: false,
            quota_stale: false,
            subscription_end: None,
            gauges: Vec::new(),
            weekly_reset_ms: None,
            session_reset_ms: None,
            reset_credits: None,
            gateway_preset: None,
            base_url: None,
            default_model: None,
            can_reauth: false,
            usage: None,
        };
        let existing = vec![card("openrouter-1"), card("openrouter-3")];
        assert_eq!(suggest_account_name_with_prefix("openrouter", &existing), "openrouter-2");
        assert_eq!(suggest_account_name_with_prefix("custom", &existing), "custom-1");
        assert_eq!(suggest_next_account_name(PoolKind::Anthropic, &[]), "claude-1");
    }

    #[test]
    fn external_cli_status_rows_map_to_their_pool() {
        let row = ExternalCliStatus {
            pool: "cursor",
            id: "cursor-agent",
            display_name: "Cursor CLI",
            installed: true,
            bin_path: Some(PathBuf::from("/home/u/.local/bin/cursor-agent")),
            source: cli_tools::CliDetectSource::DefaultLocation,
            version: Some("2026.12.01".to_string()),
            installer_url: "https://cursor.com/install",
            manual_fallback_hint: "공식 페이지 https://cursor.com 에서 설치",
            manual_install_command: "curl -fsSL https://cursor.com/install | bash".to_string(),
            required_for_login: false,
            path_in_env: false,
        };
        let vm = ExternalCliStatusVm::from(&row);
        assert_eq!(vm.pool, PoolKind::Cursor);
        assert_eq!(vm.bin_path.as_deref(), Some("/home/u/.local/bin/cursor-agent"));
        assert_eq!(vm.version.as_deref(), Some("2026.12.01"));
        assert!(!vm.path_in_env);
        let unknown = ExternalCliStatus { id: "nope", ..row };
        assert!(ExternalCliStatusVm::from_status(&unknown).is_none());
    }

    #[test]
    fn build_accounts_from_live_matches_by_id_across_rename_and_manual_pin() {
        let now = 1_700_000_000_000i64;
        let tp = json!({
            "pool": "claude",
            "manualAccount": { "id": "acc_alpha", "name": "old-alpha" },
            "accounts": [
                {
                    "n": 1,
                    "id": "acc_alpha",
                    "name": "renamed-alpha",
                    "enabled": true,
                    "active": true,
                    "order": 1,
                    "state": "active",
                    "usable": true
                }
            ]
        });
        let tc = json!({
            "accounts": [
                {
                    "id": "acc_alpha",
                    "name": "old-alpha",
                    "inflight": 3,
                    "email": "alpha@example.com"
                }
            ]
        });
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        let mut acct = test_oauth_account("old-alpha", true);
        acct.id = "acc_alpha".to_string();
        acct.plan_type = Some("max".to_string());
        cfg.accounts.push(acct);

        let (cards, _, _, _, total_reqs) =
            build_accounts_from_live(PoolKind::Anthropic, &tp, Some(&tc), &cfg, now);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].id, "acc_alpha");
        assert_eq!(cards[0].name, "renamed-alpha");
        assert!(cards[0].is_manual, "manualAccount.id must match even after rename");
        assert_eq!(cards[0].active_requests, 3);
        assert_eq!(total_reqs, 3);
        assert_eq!(cards[0].plan, "max");
        assert!(!cards[0].email_masked.is_empty());
    }

    // ── Usage (AI 사용량) ────────────────────────────────────────────────

    fn usage_json(req: u64, input: u64, output: u64, last: Option<&str>) -> Value {
        json!({ "totalRequests": req, "totalInputTokens": input, "totalOutputTokens": output, "lastUsed": last })
    }

    fn uvm(req: u64, input: u64, output: u64, last: Option<&str>, origin: UsageOrigin) -> UsageVm {
        UsageVm {
            requests: req,
            input_tokens: input,
            output_tokens: output,
            last_used: last.map(str::to_string),
            origin,
        }
    }

    fn card_usage<'a>(cards: &'a [AccountCardVm], name: &str) -> Option<&'a UsageVm> {
        cards.iter().find(|c| c.name == name).unwrap().usage.as_ref()
    }

    fn summary_of_cards(source: UsageSource, cards: &[AccountCardVm]) -> PoolUsageSummary {
        summarize_usage(source, cards.iter().map(|c| (c.id.as_str(), c.usage.as_ref())))
    }

    #[test]
    fn usage_live_new_server_fills_rows_and_summary_from_status_partially() {
        let now = now_ms();
        let tp = json!({ "accounts": [
            { "n": 1, "id": "acc_a", "name": "a", "usable": true,
              "usage": usage_json(3, 100, 20, Some("2026-12-13T01:00:00.000Z")) },
            { "n": 2, "id": "acc_b", "name": "b", "usable": true,
              "usage": usage_json(1, 5, 5, Some("2026-12-13T09:00:00.000Z")) },
            { "n": 3, "id": "acc_c", "name": "c", "usable": true, "usage": null },
        ]});
        // A `/teamclaude/status` that disagrees must not be used once the server reports usage.
        let tc = json!({ "accounts": [{ "id": "acc_a", "name": "a", "usage": usage_json(999, 9, 9, None) }] });
        let cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        let (cards, ..) = build_accounts_from_live(PoolKind::Anthropic, &tp, Some(&tc), &cfg, now);
        assert_eq!(
            card_usage(&cards, "a"),
            Some(&uvm(3, 100, 20, Some("2026-12-13T01:00:00.000Z"), UsageOrigin::Live))
        );
        assert_eq!(card_usage(&cards, "c"), None, "null usage = 미확인");

        let s = live_usage_summary(&tp, Some(&tc));
        assert_eq!(s, live_usage_summary(&tp, None), "selected (tc fetched) == unselected");
        assert_eq!(s, summary_of_cards(UsageSource::Live, &cards), "summary == rows");
        assert_eq!(
            s,
            PoolUsageSummary {
                source: UsageSource::Live,
                accounts_total: 3,
                accounts_reported: 2,
                accounts_tokens_unreported: 0,
                requests: 4,
                input_tokens: 105,
                output_tokens: 25,
                last_used: Some("2026-12-13T09:00:00.000Z".to_string()),
            }
        );
        assert!(s.is_partial());
    }

    #[test]
    fn usage_old_local_server_is_filled_from_teamclaude_status_by_stable_id() {
        let now = now_ms();
        // 2.0.2x: no `usage` in `/teamproxy/status`.
        let tp = json!({ "accounts": [
            { "n": 1, "id": "acc_a", "name": "a", "usable": true },
            { "n": 2, "id": "acc_new", "name": "reused", "usable": true },
            { "n": 3, "name": "legacy", "usable": true },
        ]});
        let tc = json!({ "accounts": [
            { "id": "acc_a", "name": "a-renamed-on-tc", "usage": usage_json(7, 70, 7, Some("2026-12-12T00:00:00.000Z")) },
            // Same name, different id: a removed account whose name was reused — never matched.
            { "id": "acc_old", "name": "reused", "usage": usage_json(500, 5000, 500, None) },
            // No ids on either side (the real 2.0.21 shape): matched by name.
            { "name": "legacy", "usage": usage_json(2, 0, 0, None) },
        ]});
        let cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        let (cards, ..) = build_accounts_from_live(PoolKind::Anthropic, &tp, Some(&tc), &cfg, now);
        assert_eq!(
            card_usage(&cards, "a"),
            Some(&uvm(7, 70, 7, Some("2026-12-12T00:00:00.000Z"), UsageOrigin::LegacyStatus))
        );
        assert_eq!(card_usage(&cards, "reused"), None);
        assert_eq!(card_usage(&cards, "legacy"), Some(&uvm(2, 0, 0, None, UsageOrigin::LegacyStatus)));

        let s = live_usage_summary(&tp, Some(&tc));
        assert_eq!(s, summary_of_cards(UsageSource::Live, &cards), "overview == detail rows");
        assert_eq!((s.source, s.accounts_total, s.accounts_reported), (UsageSource::Live, 3, 2));
        assert_eq!((s.requests, s.input_tokens, s.output_tokens), (9, 70, 7));
        assert_eq!(s.accounts_tokens_unreported, 1);

        // Remote (or `/teamclaude/status` unavailable): no usage anywhere → old server, rows 미확인.
        let remote = live_usage_summary(&tp, None);
        assert_eq!((remote.source, remote.accounts_total, remote.accounts_reported), (UsageSource::OldServer, 3, 0));
        let (cards, ..) = build_accounts_from_live(PoolKind::Anthropic, &tp, None, &cfg, now);
        assert!(cards.iter().all(|c| c.usage.is_none()));
    }

    #[test]
    fn usage_parse_zero_unreported_tokens_bad_numbers_and_overflow() {
        let o = UsageOrigin::Live;
        assert_eq!(parse_usage_vm(Some(&usage_json(0, 0, 0, None)), o), Some(UsageVm::default()), "0 사용 = recorded");
        assert!(!UsageVm::default().tokens_unreported());
        assert_eq!(parse_usage_vm(Some(&Value::Null), o), None);
        assert_eq!(parse_usage_vm(Some(&json!("garbage")), o), None);
        assert_eq!(parse_usage_vm(None, o), None);
        // No valid counter at all is 미확인, never "0 사용".
        for bad in [
            json!({}),
            json!({ "totalRequests": null, "totalInputTokens": null, "totalOutputTokens": null }),
            json!({ "totalRequests": "x", "totalInputTokens": -1, "totalOutputTokens": 1.5, "lastUsed": "2026-12-13T00:00:00Z" }),
        ] {
            assert_eq!(parse_usage_vm(Some(&bad), o), None, "{bad}");
        }
        // One valid counter makes it a reading; the invalid ones beside it read 0 (core `null_default`).
        let one = json!({ "totalRequests": null, "totalInputTokens": -5, "totalOutputTokens": 1.5, "lastUsed": "" });
        assert_eq!(parse_usage_vm(Some(&one), o), None, "still no valid counter");
        let one = json!({ "totalRequests": 4, "totalInputTokens": -5, "totalOutputTokens": "x" });
        assert_eq!(parse_usage_vm(Some(&one), o), Some(uvm(4, 0, 0, None, o)));
        let all_bad = live_usage_summary(
            &json!({ "accounts": [{ "id": "acc_a", "usage": {} }, { "id": "acc_b", "usage": { "totalRequests": -1 } }] }),
            None,
        );
        assert_eq!((all_bad.source, all_bad.accounts_total, all_bad.accounts_reported), (UsageSource::Live, 2, 0));
        assert!(!all_bad.has_data());
        let big = json!({ "totalRequests": u64::MAX, "totalInputTokens": u64::MAX, "totalOutputTokens": u64::MAX });
        assert_eq!(parse_usage_vm(Some(&big), o).unwrap().total_tokens(), u64::MAX);

        // Build/Cursor: requests served, no tokens reported.
        let build = parse_usage_vm(Some(&usage_json(12, 0, 0, None)), o).unwrap();
        assert!(build.tokens_unreported());
        let max = parse_usage_vm(Some(&big), o).unwrap();
        let s = summarize_usage(
            UsageSource::Live,
            [("acc_1", Some(&max)), ("acc_2", Some(&max)), ("acc_1", Some(&max)), ("", Some(&build)), ("", None)],
        );
        assert_eq!(s.accounts_total, 4, "the repeated id acc_1 counts once");
        assert_eq!(s.accounts_reported, 3);
        assert_eq!(s.accounts_tokens_unreported, 1);
        assert_eq!((s.requests, s.input_tokens, s.output_tokens), (u64::MAX, u64::MAX, u64::MAX));
        assert_eq!(s.total_tokens(), u64::MAX);
    }

    #[test]
    fn usage_summary_latest_last_used_compares_instants_not_text() {
        let at = |iso: &str| UsageVm {
            requests: 1,
            last_used: Some(iso.to_string()),
            ..Default::default()
        };
        // Text order would pick ".000Z"/"Z" wrongly: '.' < 'Z' and "+09:00" sorts after "Z".
        let (a, b, c) = (
            at("2026-12-13T10:00:00Z"),
            at("2026-12-13T10:00:00.500Z"),
            at("2026-12-13T18:00:01+09:00"),
        );
        let s = summarize_usage(UsageSource::Live, [("a", Some(&a)), ("b", Some(&b))]);
        assert_eq!(s.last_used.as_deref(), Some("2026-12-13T10:00:00.500Z"));
        let s = summarize_usage(UsageSource::Live, [("c", Some(&c)), ("b", Some(&b))]);
        assert_eq!(s.last_used.as_deref(), Some("2026-12-13T10:00:00.500Z"), "18:00:01+09 is 09:00:01Z");
    }

    #[test]
    fn usage_status_carries_usage_only_when_accounts_have_the_key() {
        assert!(status_carries_usage(&json!({ "accounts": [{ "name": "a", "usage": null }] })));
        assert!(status_carries_usage(&json!({ "accounts": [] })), "nothing to fill in");
        assert!(!status_carries_usage(&json!({ "accounts": [{ "name": "a" }] })));
    }

    #[test]
    fn usage_offline_saved_snapshot_matches_by_id_and_skips_reused_names() {
        let now = now_ms();
        let (path, qpath) = temp_config_path_with_quota(
            "usage-saved",
            &json!({ "accounts": [
                { "id": "acc_a", "name": "a-old-name", "usage": usage_json(4, 40, 4, Some("2026-12-01T00:00:00.000Z")),
                  "quota": { "unified5h": 0.5 } },
                { "id": "acc_old", "name": "b", "usage": usage_json(900, 9, 9, None) },
                { "name": "c", "usage": usage_json(1, 1, 1, None) },
                { "id": "acc_gone", "name": "gone", "usage": usage_json(50, 50, 50, None) },
            ]}),
        );
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        let mut a = test_oauth_account("a", true);
        a.id = "acc_a".to_string();
        let mut b = test_oauth_account("b", true);
        b.id = "acc_new".to_string();
        let mut c = test_oauth_account("c", true);
        c.id = "acc_c".to_string();
        cfg.accounts = vec![a, b, c];
        let (cards, _) = build_accounts_from_offline_config(PoolKind::Anthropic, &path, &cfg, now);
        let _ = std::fs::remove_file(&qpath);
        assert_eq!(
            card_usage(&cards, "a"),
            Some(&uvm(4, 40, 4, Some("2026-12-01T00:00:00.000Z"), UsageOrigin::Saved))
        );
        assert_eq!(card_usage(&cards, "b"), None, "same name, different id");
        assert_eq!(card_usage(&cards, "c"), Some(&uvm(1, 1, 1, None, UsageOrigin::Saved)), "id-less entry by name");

        let s = offline_usage_summary(&cfg, &cards);
        assert_eq!((s.source, s.accounts_total, s.accounts_reported), (UsageSource::Saved, 3, 2));
        assert_eq!((s.requests, s.input_tokens, s.output_tokens), (5, 41, 5), "unregistered `gone` excluded");
        assert_eq!(s, summary_of_cards(UsageSource::Saved, &cards), "summary == rows");
    }

    #[test]
    fn usage_offline_without_snapshot_is_no_saved() {
        let now = now_ms();
        let (path, qpath) = temp_config_path_with_quota("usage-none", &json!({}));
        let _ = std::fs::remove_file(&qpath);
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        cfg.accounts = vec![test_oauth_account("a", true)];
        let (cards, _) = build_accounts_from_offline_config(PoolKind::Codex, &path, &cfg, now);
        assert!(cards[0].usage.is_none());
        let s = offline_usage_summary(&cfg, &cards);
        assert_eq!((s.source, s.accounts_total, s.accounts_reported), (UsageSource::NoSaved, 1, 0));
    }

    #[test]
    fn usage_unreachable_remote_client_never_shows_the_local_snapshot() {
        let now = now_ms();
        let (path, qpath) = temp_config_path_with_quota(
            "usage-remote",
            &json!({ "accounts": [{ "name": "a", "usage": usage_json(3, 3, 3, None) }] }),
        );
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.accounts = vec![test_oauth_account("a", true)];
        cfg.client = Some(RemoteClientConfig {
            url: "https://remote.example.ts.net".to_string(),
            token: "t".to_string(),
            extra: Default::default(),
        });
        let (cards, _) = build_accounts_from_offline_config(PoolKind::Anthropic, &path, &cfg, now);
        let _ = std::fs::remove_file(&qpath);
        assert!(cards[0].usage.is_none());
        let s = offline_usage_summary(&cfg, &cards);
        // The remote's accounts are unknown: the local config's count is not reported as theirs.
        assert_eq!(
            s,
            PoolUsageSummary {
                source: UsageSource::RemoteOffline,
                ..Default::default()
            }
        );
    }

    #[tokio::test]
    async fn usage_fetch_teamclaude_status_sends_key_and_identity_header() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
            assert!(req.starts_with("get /teamclaude/status "), "{req}");
            assert!(req.contains("x-api-key: k-123") && req.contains("x-teamcodex-status-identity: 1"), "{req}");
            let body = r#"{"accounts":[{"name":"a","usage":{"totalRequests":2}}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        let client = local_http_client(1500).unwrap();
        let ep = PoolControlEndpoint {
            base_url: format!("http://127.0.0.1:{port}"),
            api_key: Some("k-123".to_string()),
            is_remote: false,
        };
        let tc = fetch_teamclaude_status(&client, &ep).await.unwrap();
        assert_eq!(tc["accounts"][0]["usage"]["totalRequests"], 2);
        srv.await.unwrap();
    }

    // ── Gemini web MCP card (temp MCP config; never ~/.gemini) ──────────────

    #[test]
    fn gemini_registration_read_never_creates_the_config() {
        let dir = unique_temp_dir("gemini-read");
        let _guard = TempDirGuard(dir.clone());
        let path = dir.join(".gemini").join("config").join("mcp_config.json");
        let exe = dir.join("bin").join("teamproxy");
        assert_eq!(read_gemini_registration(&path, Some(&exe)), Ok(Some(Registration::Missing)));
        // No CLI: nothing to compare with, still no write.
        assert_eq!(read_gemini_registration(&path, None), Ok(None));
        assert!(!path.exists() && !dir.join(".gemini").exists());
    }

    #[test]
    fn gemini_register_and_unregister_round_trip_and_leave_other_servers() {
        let dir = unique_temp_dir("gemini-write");
        let _guard = TempDirGuard(dir.clone());
        let path = dir.join("mcp_config.json");
        std::fs::write(&path, r#"{"mcpServers":{"other":{"command":"/usr/bin/other"}}}"#).unwrap();
        let exe = dir.join("bin").join("teamproxy");

        let registered = write_gemini_registration(&path, Some(&exe), true);
        assert_eq!(registered, Ok(Some(Registration::Registered { current: true, disabled: false })));
        // Another binary sees our entry as outdated, and no CLI cannot register.
        let other_exe = dir.join("other-bin").join("teamproxy");
        assert_eq!(
            read_gemini_registration(&path, Some(&other_exe)),
            Ok(Some(Registration::Registered { current: false, disabled: false }))
        );
        assert!(write_gemini_registration(&path, None, true)
            .unwrap_err()
            .contains("TeamProxy CLI를 찾지 못했습니다"));

        assert_eq!(write_gemini_registration(&path, Some(&exe), false), Ok(Some(Registration::Missing)));
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["mcpServers"]["other"]["command"], "/usr/bin/other");
        assert!(root["mcpServers"].get(gemini_registration::SERVER_NAME).is_none());
    }

    #[test]
    fn gemini_conflicting_entry_is_shown_and_never_touched() {
        let dir = unique_temp_dir("gemini-conflict");
        let _guard = TempDirGuard(dir.clone());
        let path = dir.join("mcp_config.json");
        let foreign = format!(
            r#"{{"mcpServers":{{"{}":{{"command":"/usr/bin/somebody-else","args":[]}}}}}}"#,
            gemini_registration::SERVER_NAME
        );
        std::fs::write(&path, &foreign).unwrap();
        let exe = dir.join("bin").join("teamproxy");

        assert!(matches!(
            read_gemini_registration(&path, Some(&exe)),
            Ok(Some(Registration::Conflict { .. }))
        ));
        assert!(write_gemini_registration(&path, Some(&exe), true).is_err());
        assert!(write_gemini_registration(&path, Some(&exe), false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), foreign);
    }

    #[test]
    fn gemini_mcp_rejects_transient_or_dev_cli_paths() {
        let dir = unique_temp_dir("gemini-transient-cli");
        let _guard = TempDirGuard(dir.clone());
        let mcp_path = dir.join("mcp_config.json");

        let dev_debug = PathBuf::from("/Users/tester/src/teamproxy/target/debug/teamproxy");
        let dev_release = PathBuf::from("/Users/tester/src/teamproxy/target/release/teamproxy");
        let temp_bin = dir.join("teamproxy");

        assert!(validate_mcp_cli_bin(&dev_debug).is_err(), "target/debug must be rejected");
        assert!(validate_mcp_cli_bin(&dev_release).is_err(), "target/release must be rejected");
        assert!(validate_mcp_cli_bin(&temp_bin).is_err(), "temp folder binary must be rejected");

        if platform_name() == "macos" {
            let translocated = PathBuf::from(
                "/private/var/folders/aa/bb/T/AppTranslocation/1234/d/TeamProxy.app/Contents/MacOS/teamproxy",
            );
            let dmg_bin = PathBuf::from("/Volumes/TeamProxy/TeamProxy.app/Contents/MacOS/teamproxy");
            assert!(validate_mcp_cli_bin(&translocated).is_err(), "AppTranslocation must be rejected");
            assert!(validate_mcp_cli_bin(&dmg_bin).is_err(), "/Volumes DMG must be rejected");
            assert!(
                validate_mcp_cli_bin(Path::new("/Applications/TeamProxy.app/Contents/MacOS/teamproxy"))
                    .is_ok()
            );
        }

        let permanent = if platform_name() == "windows" {
            PathBuf::from(r"C:\Program Files\TeamProxy\teamproxy.exe")
        } else {
            PathBuf::from("/usr/local/bin/teamproxy")
        };
        assert!(validate_mcp_cli_bin(&permanent).is_ok());

        // Candidate selection skips transient sibling and picks persistent fallback; when all
        // candidates are transient, returns the first validation error without writing mcp_config.
        assert_eq!(
            select_persistent_cli_bin(vec![dev_debug.clone(), permanent.clone()]),
            Ok(permanent.clone())
        );
        let only_dev = select_persistent_cli_bin(vec![dev_debug.clone()]);
        assert!(only_dev.is_err());
        assert!(write_gemini_registration_validated(
            &mcp_path,
            only_dev.as_deref().map_err(String::as_str),
            true,
        )
        .is_err());
        assert!(!mcp_path.exists(), "rejected registration must never write mcp_config.json");
    }

    #[test]
    fn gemini_mcp_allows_package_manager_cli_paths_and_rejects_dmg() {
        let dir = unique_temp_dir("gemini-pkgmgr-cli");
        let _guard = TempDirGuard(dir.clone());

        let homebrew_arm = PathBuf::from("/opt/homebrew/Cellar/teamproxy/2.0.40/bin/teamproxy");
        let homebrew_intel = PathBuf::from("/usr/local/Cellar/teamproxy/2.0.40/bin/teamproxy");
        let nix_store = PathBuf::from("/nix/store/abc-teamproxy/bin/teamproxy");
        let dev_debug = PathBuf::from("/Users/tester/src/teamproxy/target/debug/teamproxy");
        let temp_bin = dir.join("teamproxy");

        assert!(
            validate_mcp_cli_bin(&homebrew_arm).is_ok(),
            "Homebrew arm64 Cellar binary is a persistent install and must be allowed for MCP"
        );
        assert!(
            validate_mcp_cli_bin(&homebrew_intel).is_ok(),
            "Homebrew Intel Cellar binary is a persistent install and must be allowed for MCP"
        );
        assert!(
            validate_mcp_cli_bin(&nix_store).is_ok(),
            "Nix store binary is a persistent install and must be allowed for MCP"
        );
        assert_eq!(
            select_persistent_cli_bin(vec![dev_debug.clone(), homebrew_arm.clone()]),
            Ok(homebrew_arm)
        );
        assert!(validate_mcp_cli_bin(&dev_debug).is_err(), "target/debug must remain rejected");
        assert!(validate_mcp_cli_bin(&temp_bin).is_err(), "temp folder binary must remain rejected");
        if platform_name() == "macos" {
            let dmg_bin = PathBuf::from("/Volumes/TeamProxy/TeamProxy.app/Contents/MacOS/teamproxy");
            assert!(validate_mcp_cli_bin(&dmg_bin).is_err(), "/Volumes DMG must remain rejected");
        }
    }

    #[test]
    fn ego_error_kinds_map_to_the_card_outcomes() {
        assert_eq!(
            ego_outcome_from_error("ego_unavailable", "없음".into()),
            EgoCheckOutcome::Unavailable("없음".into())
        );
        assert_eq!(
            ego_outcome_from_error("needs_user", "로그인".into()),
            EgoCheckOutcome::NeedsUser("로그인".into())
        );
        assert_eq!(ego_outcome_from_error("timeout", "늦음".into()), EgoCheckOutcome::Failed("늦음".into()));
    }

    #[test]
    fn gemini_accounts_read_edits_and_scrubs_paths() {
        use teamproxy_core::gemini_mcp::accounts::{AccountHealth, AccountMode, GeminiWebAccount};

        let dir = unique_temp_dir("gemini-accounts");
        let _guard = TempDirGuard(dir.clone());
        let path = gemini_accounts::default_accounts_path(&dir);

        // Missing file reads as empty without creating anything.
        assert_eq!(read_gemini_accounts(&path), Ok(Vec::new()));
        assert!(!path.exists());

        // Broken JSON error never leaks the raw registry file path.
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{broken").unwrap();
        let err = read_gemini_accounts(&path).unwrap_err();
        assert!(err.contains("JSON"), "{err}");
        assert!(!err.contains(&path.display().to_string()), "raw path leaked: {err}");

        // Valid 2-account registry: read, toggle enabled, reorder priority.
        let reg = AccountsRegistry {
            version: 1,
            accounts: vec![
                GeminiWebAccount {
                    profile_id: "Profile A".to_string(),
                    profile_name: "알파".to_string(),
                    is_default_profile: true,
                    masked_email: gemini_accounts::mask_email("alpha.one@example.com"),
                    email_sha256: gemini_accounts::hash_email("alpha.one@example.com"),
                    mode: AccountMode::Agent,
                    enabled: true,
                    priority: 1,
                    status: AccountHealth::Ready,
                    status_reason: String::new(),
                    last_checked_ms: 1_700_000_000_000,
                    models: Vec::new(),
                    usage: None,
                },
                GeminiWebAccount {
                    profile_id: "Profile B".to_string(),
                    profile_name: "베타".to_string(),
                    is_default_profile: false,
                    masked_email: gemini_accounts::mask_email("beta.two@example.com"),
                    email_sha256: gemini_accounts::hash_email("beta.two@example.com"),
                    mode: AccountMode::Chat,
                    enabled: true,
                    priority: 2,
                    status: AccountHealth::NeedsLogin,
                    status_reason: "로그인 필요".to_string(),
                    last_checked_ms: 1_700_000_000_000,
                    models: Vec::new(),
                    usage: None,
                },
            ],
        };
        AccountsRegistry::write(&path, &reg).unwrap();

        let loaded = read_gemini_accounts(&path).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].profile_id, "Profile A");
        assert_eq!(loaded[0].masked_email, "al…@example.com");

        let toggled = set_gemini_account_enabled_at(&path, "Profile A", false).unwrap();
        assert!(!toggled[0].enabled);

        let moved = set_gemini_account_priority_at(&path, "Profile B", 1).unwrap();
        assert_eq!(moved[0].profile_id, "Profile B");
        assert_eq!(moved[0].priority, 1);
        assert_eq!(moved[1].profile_id, "Profile A");
        assert_eq!(moved[1].priority, 2);
    }

    #[test]
    fn gemini_scan_outcome_maps_done_unavailable_and_failed() {
        let done = scan_outcome_from_result(Ok(ScanResult {
            registry: AccountsRegistry::default(),
            total: 0,
            ready: 0,
            needs_login: 0,
            failed: 0,
        }));
        assert_eq!(
            done,
            GeminiAccountsScanOutcome::Done {
                accounts: Vec::new(),
                ready: 0,
                needs_login: 0,
                failed: 0,
                registration: None,
                relay: None,
                setup: None,
            }
        );
        let refreshed_relay = RelayStatus {
            plugin_name: gemini_relay::PLUGIN_NAME.to_string(),
            agy_available: true,
            staged: true,
            installed: true,
            enabled: true,
            detail: "설치됨 (활성화됨)".to_string(),
            model_commands: vec![
                "/gemini-web-auto".to_string(),
                "/gemini-web-carbon".to_string(),
            ],
            status_error: None,
        };
        let setup_refreshed = GeminiScanSetupOutcome {
            mcp: ScanMcpSetup::AlreadyConfigured,
            relay: Some(ScanRelaySetup::Refreshed { model_commands: 2 }),
        };
        let done_with_relay = scan_outcome_from_result_with_setup(
            Ok(ScanResult {
                registry: AccountsRegistry::default(),
                total: 1,
                ready: 1,
                needs_login: 0,
                failed: 0,
            }),
            GeminiScanSetupRun {
                registration: Some(Ok(Some(Registration::Registered {
                    current: true,
                    disabled: false,
                }))),
                relay: Some(refreshed_relay.clone()),
                setup: Some(setup_refreshed.clone()),
            },
        );
        assert_eq!(
            done_with_relay,
            GeminiAccountsScanOutcome::Done {
                accounts: Vec::new(),
                ready: 1,
                needs_login: 0,
                failed: 0,
                registration: Some(Ok(Some(Registration::Registered {
                    current: true,
                    disabled: false,
                }))),
                relay: Some(Box::new(refreshed_relay)),
                setup: Some(setup_refreshed),
            }
        );
        let setup_failed = GeminiScanSetupOutcome {
            mcp: ScanMcpSetup::AlreadyConfigured,
            relay: Some(ScanRelaySetup::RefreshFailed("agy 검증 실패".to_string())),
        };
        let done_with_warning = scan_outcome_from_result_with_setup(
            Ok(ScanResult {
                registry: AccountsRegistry::default(),
                total: 1,
                ready: 1,
                needs_login: 0,
                failed: 0,
            }),
            GeminiScanSetupRun {
                registration: None,
                relay: None,
                setup: Some(setup_failed.clone()),
            },
        );
        assert_eq!(
            done_with_warning,
            GeminiAccountsScanOutcome::Done {
                accounts: Vec::new(),
                ready: 1,
                needs_login: 0,
                failed: 0,
                registration: None,
                relay: None,
                setup: Some(setup_failed),
            }
        );
        assert!(matches!(
            scan_outcome_from_result(Err(GeminiError::EgoUnavailable)),
            GeminiAccountsScanOutcome::Unavailable(_)
        ));
        assert!(matches!(
            scan_outcome_from_result(Err(GeminiError::TimedOut)),
            GeminiAccountsScanOutcome::Failed(_)
        ));
    }

    struct FakeAgyRunner {
        state: Mutex<FakeAgyState>,
    }

    #[derive(Default)]
    struct FakeAgyState {
        installed: bool,
        enabled: bool,
        skills: Vec<String>,
        calls: Vec<Vec<String>>,
        fail_install: Option<String>,
    }

    impl FakeAgyRunner {
        fn new(installed: bool, enabled: bool) -> Self {
            Self {
                state: Mutex::new(FakeAgyState {
                    installed,
                    enabled,
                    skills: Vec::new(),
                    calls: Vec::new(),
                    fail_install: None,
                }),
            }
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.state.lock().unwrap().calls.clone()
        }

        fn count_cmd(&self, subcmd: &str) -> usize {
            self.state
                .lock()
                .unwrap()
                .calls
                .iter()
                .filter(|c| c.get(1).map(String::as_str) == Some(subcmd))
                .count()
        }
    }

    impl gemini_relay::AgyPluginRunner for FakeAgyRunner {
        fn run(&self, args: &[&str]) -> Result<gemini_relay::AgyCmdOutput> {
            let mut st = self.state.lock().unwrap();
            st.calls.push(args.iter().map(|s| (*s).to_string()).collect());
            match args {
                ["plugin", "list", "--json"] => {
                    let body = if st.installed {
                        serde_json::json!([{
                            "name": gemini_relay::PLUGIN_NAME,
                            "enabled": st.enabled,
                            "skills": st.skills,
                        }])
                    } else {
                        serde_json::json!([])
                    };
                    Ok(gemini_relay::AgyCmdOutput {
                        success: true,
                        stdout: body.to_string(),
                        stderr: String::new(),
                    })
                }
                ["plugin", "validate", "--strict", "--json", _dir] => {
                    Ok(gemini_relay::AgyCmdOutput {
                        success: true,
                        stdout: r#"{"valid":true}"#.to_string(),
                        stderr: String::new(),
                    })
                }
                ["plugin", "install", dir] => {
                    if let Some(err) = st.fail_install.clone() {
                        return Ok(gemini_relay::AgyCmdOutput {
                            success: false,
                            stdout: String::new(),
                            stderr: err,
                        });
                    }
                    let mut skills = Vec::new();
                    if let Ok(entries) = std::fs::read_dir(Path::new(dir).join("skills")) {
                        for entry in entries.flatten() {
                            if let Some(name) = entry.file_name().to_str() {
                                skills.push(name.to_string());
                            }
                        }
                    }
                    skills.sort();
                    st.installed = true;
                    st.skills = skills;
                    Ok(gemini_relay::AgyCmdOutput {
                        success: true,
                        stdout: "installed".to_string(),
                        stderr: String::new(),
                    })
                }
                ["plugin", "enable", name] if *name == gemini_relay::PLUGIN_NAME => {
                    st.enabled = true;
                    Ok(gemini_relay::AgyCmdOutput {
                        success: true,
                        stdout: "enabled".to_string(),
                        stderr: String::new(),
                    })
                }
                ["plugin", "uninstall", name] if *name == gemini_relay::PLUGIN_NAME => {
                    st.installed = false;
                    st.enabled = false;
                    st.skills.clear();
                    Ok(gemini_relay::AgyCmdOutput {
                        success: true,
                        stdout: "uninstalled".to_string(),
                        stderr: String::new(),
                    })
                }
                _ => Ok(gemini_relay::AgyCmdOutput {
                    success: false,
                    stdout: String::new(),
                    stderr: format!("unexpected args: {args:?}"),
                }),
            }
        }
    }

    fn sample_scan_models() -> Vec<teamproxy_core::gemini_mcp::AccountModelSummary> {
        vec![
            teamproxy_core::gemini_mcp::AccountModelSummary {
                id: "m-auto".to_string(),
                title: "자동".to_string(),
                english_title: Some("Auto".to_string()),
                mode_category: Some("MODE_CATEGORY_FLASH_LITE".to_string()),
            },
            teamproxy_core::gemini_mcp::AccountModelSummary {
                id: "m-carbon".to_string(),
                title: "카본".to_string(),
                english_title: Some("Gemini 4 Carbon".to_string()),
                mode_category: Some("MODE_CATEGORY_ULTRA".to_string()),
            },
        ]
    }

    #[test]
    fn gemini_scan_setup_fresh_registers_mcp_installs_relay_and_never_touches_default() {
        let dir = unique_temp_dir("gemini-scan-fresh");
        let _guard = TempDirGuard(dir.clone());
        let mcp_path = dir.join(".gemini").join("config").join("mcp_config.json");
        let cfg_dir = dir.join("config");
        let exe = dir.join("bin").join("teamproxy");
        let models = sample_scan_models();
        let runner = FakeAgyRunner::new(false, false);
        let default_path = gemini_relay::relay_default_path(&cfg_dir);

        let mut install_calls = 0usize;
        let mut refresh_calls = 0usize;
        let run = run_gemini_scan_setup_with(
            3,
            &mcp_path,
            Some(&exe),
            &[cfg_dir.as_path()],
            || gemini_relay::status_with(&cfg_dir, true, Some(&runner)),
            |exe_path| {
                install_calls += 1;
                gemini_relay::install_with_models(&cfg_dir, exe_path, &runner, &models)
            },
            |exe_path| {
                refresh_calls += 1;
                gemini_relay::refresh_if_installed_with(&cfg_dir, exe_path, &runner, &models)
            },
        );

        assert_eq!(install_calls, 1);
        assert_eq!(refresh_calls, 0);
        assert_eq!(runner.count_cmd("enable"), 1);
        assert_eq!(
            read_gemini_registration(&mcp_path, Some(&exe)),
            Ok(Some(Registration::Registered {
                current: true,
                disabled: false,
            }))
        );
        assert_eq!(
            run.setup,
            Some(GeminiScanSetupOutcome {
                mcp: ScanMcpSetup::Registered,
                relay: Some(ScanRelaySetup::Installed { model_commands: 2 }),
            })
        );
        let relay = run.relay.expect("relay status returned");
        assert!(relay.installed && relay.enabled);
        assert_eq!(relay.model_commands.len(), 2);

        let (line, is_err) = format_gemini_scan_summary(3, 0, 0, run.setup.as_ref());
        assert!(!is_err);
        assert_eq!(line, "계정 3개 · MCP 등록함 · 중계 설치함(명령 2개)");
        assert!(
            !default_path.exists(),
            "always-relay default file must never be created by scan"
        );
    }

    #[test]
    fn gemini_scan_setup_idempotent_when_already_configured_only_refreshes_commands() {
        let dir = unique_temp_dir("gemini-scan-idempotent");
        let _guard = TempDirGuard(dir.clone());
        let mcp_path = dir.join(".gemini").join("config").join("mcp_config.json");
        let cfg_dir = dir.join("config");
        let exe = dir.join("bin").join("teamproxy");
        let models = sample_scan_models();
        let runner = FakeAgyRunner::new(false, false);

        // Pre-seed: MCP registered + trailing whitespace sentinel, relay installed & enabled,
        // and always-relay default file set to OFF with custom sentinel spacing.
        write_gemini_registration(&mcp_path, Some(&exe), true).unwrap();
        let mcp_sentinel = format!("{}   \n", std::fs::read_to_string(&mcp_path).unwrap());
        std::fs::write(&mcp_path, &mcp_sentinel).unwrap();
        gemini_relay::install_with_models(&cfg_dir, &exe, &runner, &models).unwrap();
        let default_path = gemini_relay::relay_default_path(&cfg_dir);
        let default_sentinel = "{\n  \"enabled\": false,\n  \"updatedAtMs\": 42\n}  \n";
        std::fs::create_dir_all(default_path.parent().unwrap()).unwrap();
        std::fs::write(&default_path, default_sentinel).unwrap();
        let enable_before = runner.count_cmd("enable");

        let mut install_calls = 0usize;
        let mut refresh_calls = 0usize;
        let run = run_gemini_scan_setup_with(
            3,
            &mcp_path,
            Some(&exe),
            &[cfg_dir.as_path()],
            || gemini_relay::status_with(&cfg_dir, true, Some(&runner)),
            |exe_path| {
                install_calls += 1;
                gemini_relay::install_with_models(&cfg_dir, exe_path, &runner, &models)
            },
            |exe_path| {
                refresh_calls += 1;
                gemini_relay::refresh_if_installed_with(&cfg_dir, exe_path, &runner, &models)
            },
        );

        assert_eq!(install_calls, 0, "already-installed relay must not call install");
        assert_eq!(refresh_calls, 1, "only refresh_if_installed should run");
        assert_eq!(
            runner.count_cmd("enable"),
            enable_before,
            "refresh must not re-run plugin enable"
        );
        assert_eq!(
            std::fs::read_to_string(&mcp_path).unwrap(),
            mcp_sentinel,
            "active MCP config must not be rewritten"
        );
        assert_eq!(
            run.setup,
            Some(GeminiScanSetupOutcome {
                mcp: ScanMcpSetup::AlreadyConfigured,
                relay: Some(ScanRelaySetup::Refreshed { model_commands: 2 }),
            })
        );
        let (line, is_err) = format_gemini_scan_summary(3, 0, 0, run.setup.as_ref());
        assert!(!is_err);
        assert_eq!(line, "계정 3개 · 이미 설정됨 · 명령 갱신(2개)");
        assert_eq!(
            std::fs::read_to_string(&default_path).unwrap(),
            default_sentinel,
            "always-relay default file must stay byte-for-byte unchanged"
        );
    }

    #[test]
    fn gemini_scan_setup_reinstalls_after_user_unregistered_and_uninstalled() {
        let dir = unique_temp_dir("gemini-scan-reinstall");
        let _guard = TempDirGuard(dir.clone());
        let mcp_path = dir.join(".gemini").join("config").join("mcp_config.json");
        let cfg_dir = dir.join("config");
        let exe = dir.join("bin").join("teamproxy");
        let models = sample_scan_models();
        let runner = FakeAgyRunner::new(false, false);
        let default_path = gemini_relay::relay_default_path(&cfg_dir);
        let default_sentinel = "{\"enabled\":true,\"effort\":\"high\",\"updatedAtMs\":99}\n";
        std::fs::create_dir_all(default_path.parent().unwrap()).unwrap();
        std::fs::write(&default_path, default_sentinel).unwrap();

        // First set up, then explicitly unregister MCP and uninstall relay.
        write_gemini_registration(&mcp_path, Some(&exe), true).unwrap();
        gemini_relay::install_with_models(&cfg_dir, &exe, &runner, &models).unwrap();
        write_gemini_registration(&mcp_path, Some(&exe), false).unwrap();
        gemini_relay::uninstall_with(&cfg_dir, &runner).unwrap();
        assert_eq!(
            read_gemini_registration(&mcp_path, Some(&exe)),
            Ok(Some(Registration::Missing))
        );
        assert!(!gemini_relay::status_with(&cfg_dir, true, Some(&runner)).installed);

        // User decision ("빠진 것은 늘 채움"): scan fills both back in and clearly reports both.
        let mut install_calls = 0usize;
        let run = run_gemini_scan_setup_with(
            2,
            &mcp_path,
            Some(&exe),
            &[cfg_dir.as_path()],
            || gemini_relay::status_with(&cfg_dir, true, Some(&runner)),
            |exe_path| {
                install_calls += 1;
                gemini_relay::install_with_models(&cfg_dir, exe_path, &runner, &models)
            },
            |exe_path| gemini_relay::refresh_if_installed_with(&cfg_dir, exe_path, &runner, &models),
        );

        assert_eq!(install_calls, 1);
        assert_eq!(
            read_gemini_registration(&mcp_path, Some(&exe)),
            Ok(Some(Registration::Registered {
                current: true,
                disabled: false,
            }))
        );
        let relay = run.relay.expect("relay installed back");
        assert!(relay.installed && relay.enabled);
        let (line, is_err) = format_gemini_scan_summary(2, 0, 0, run.setup.as_ref());
        assert!(!is_err);
        assert!(line.contains("등록함") && line.contains("설치함"), "{line}");
        assert_eq!(
            std::fs::read_to_string(&default_path).unwrap(),
            default_sentinel
        );

        // Outdated MCP binary path + disabled relay plugin also get repaired cleanly.
        let old_exe = dir.join("old-bin").join("teamproxy");
        write_gemini_registration(&mcp_path, Some(&old_exe), true).unwrap();
        runner.state.lock().unwrap().enabled = false;
        let mut repair_install_calls = 0usize;
        let repair = run_gemini_scan_setup_with(
            2,
            &mcp_path,
            Some(&exe),
            &[cfg_dir.as_path()],
            || gemini_relay::status_with(&cfg_dir, true, Some(&runner)),
            |exe_path| {
                repair_install_calls += 1;
                gemini_relay::install_with_models(&cfg_dir, exe_path, &runner, &models)
            },
            |exe_path| gemini_relay::refresh_if_installed_with(&cfg_dir, exe_path, &runner, &models),
        );
        assert_eq!(repair_install_calls, 1);
        assert_eq!(
            repair.setup,
            Some(GeminiScanSetupOutcome {
                mcp: ScanMcpSetup::Reregistered,
                relay: Some(ScanRelaySetup::Installed { model_commands: 2 }),
            })
        );
        assert!(repair.relay.unwrap().enabled);
        let (repair_line, is_err) = format_gemini_scan_summary(2, 0, 0, repair.setup.as_ref());
        assert!(!is_err);
        assert!(
            repair_line.contains("MCP 다시 등록함") && repair_line.contains("중계 설치함"),
            "{repair_line}"
        );
    }

    #[test]
    fn gemini_scan_setup_skips_all_steps_when_zero_ready_accounts() {
        let dir = unique_temp_dir("gemini-scan-zero-ready");
        let _guard = TempDirGuard(dir.clone());
        let mcp_path = dir.join(".gemini").join("config").join("mcp_config.json");
        let cfg_dir = dir.join("config");
        let exe = dir.join("bin").join("teamproxy");
        let default_path = gemini_relay::relay_default_path(&cfg_dir);

        let mut status_calls = 0usize;
        let mut install_calls = 0usize;
        let mut refresh_calls = 0usize;
        let run = run_gemini_scan_setup_with(
            0,
            &mcp_path,
            Some(&exe),
            &[cfg_dir.as_path()],
            || {
                status_calls += 1;
                gemini_relay::status_with(&cfg_dir, false, None)
            },
            |_| {
                install_calls += 1;
                unreachable!("relay install must not run when ready == 0")
            },
            |_| {
                refresh_calls += 1;
                unreachable!("relay refresh must not run when ready == 0")
            },
        );

        assert_eq!(status_calls, 0);
        assert_eq!(install_calls, 0);
        assert_eq!(refresh_calls, 0);
        assert!(!mcp_path.exists(), "mcp_config.json must not be created");
        assert!(!default_path.exists(), "always-relay file must not be created");
        assert_eq!(run, GeminiScanSetupRun::default());
        let (line, is_err) = format_gemini_scan_summary(0, 2, 0, run.setup.as_ref());
        assert!(!is_err);
        assert_eq!(line, "프로필 2개 확인됨 · 정상 0 · 로그인 필요 2");
    }

    #[test]
    fn gemini_scan_zero_ready_prunes_stale_relay_model_shortcuts_when_installed() {
        let dir = unique_temp_dir("gemini-scan-zero-ready-prune");
        let _guard = TempDirGuard(dir.clone());
        let cfg_dir = dir.join("config");
        let exe = dir.join("bin").join("teamproxy");
        let models = sample_scan_models();
        let runner = FakeAgyRunner::new(false, false);

        // Pre-install relay with 2 model shortcuts.
        let installed = gemini_relay::install_with_models(&cfg_dir, &exe, &runner, &models).unwrap();
        assert_eq!(installed.model_commands.len(), 2);

        // Scan returns ready == 0 (empty model union): stale /gemini-web-<model> commands must be pruned.
        let run = refresh_installed_relay_on_zero_ready(Some(&exe), &[], |exe_path| {
            gemini_relay::refresh_if_installed_with(&cfg_dir, exe_path, &runner, &[])
        });
        let refreshed = run.relay.expect("installed relay must be refreshed when ready == 0");
        assert!(refreshed.installed);
        assert!(
            refreshed.model_commands.is_empty(),
            "stale model shortcuts must be pruned, got: {:?}",
            refreshed.model_commands
        );
        assert!(run.registration.is_none());
        assert!(run.setup.is_none());

        // When relay is NOT installed, zero-ready refresh is a no-op (never installs).
        let not_installed_runner = FakeAgyRunner::new(false, false);
        let run_uninstalled = refresh_installed_relay_on_zero_ready(Some(&exe), &[], |exe_path| {
            gemini_relay::refresh_if_installed_with(&cfg_dir, exe_path, &not_installed_runner, &[])
        });
        assert_eq!(run_uninstalled, GeminiScanSetupRun::default());
        assert_eq!(not_installed_runner.count_cmd("install"), 0);
    }

    /// A scan without a ready account that could not refresh the installed relay says so, as CLI
    /// `accounts scan` does — without paths or secrets, and still registering nothing.
    #[test]
    fn gemini_scan_zero_ready_tells_that_the_relay_refresh_failed() {
        let dir = unique_temp_dir("gemini-scan-zero-ready-fail");
        let _guard = TempDirGuard(dir.clone());
        let cfg_dir = dir.join("config");
        let plugin_dir = gemini_relay::plugin_dir(&cfg_dir);
        let exe = dir.join("bin").join("teamproxy");
        let runner = FakeAgyRunner::new(false, false);
        gemini_relay::install_with_models(&cfg_dir, &exe, &runner, &sample_scan_models()).unwrap();
        runner.state.lock().unwrap().fail_install = Some(format!(
            "failed at {} with sk-ant-api03-secretvalue1234567890",
            plugin_dir.display()
        ));

        let run = refresh_installed_relay_on_zero_ready(Some(&exe), &[plugin_dir.as_path()], |exe_path| {
            gemini_relay::refresh_if_installed_with(&cfg_dir, exe_path, &runner, &[])
        });
        assert!(run.registration.is_none(), "MCP registration is never touched");
        let (line, is_err) = format_gemini_scan_summary(0, 2, 0, run.setup.as_ref());
        assert!(is_err, "{line}");
        assert!(
            line.starts_with(
                "프로필 2개 확인됨 · 정상 0 · 로그인 필요 2 · 중계 플러그인 모델 목록 갱신에 실패했습니다: "
            ),
            "{line}"
        );
        assert!(!line.contains(&dir.display().to_string()) && !line.contains("secretvalue"), "{line}");
    }

    #[test]
    fn gemini_scan_setup_stops_before_relay_on_mcp_conflict_broken_json_symlink_or_missing_cli() {
        let dir = unique_temp_dir("gemini-scan-mcp-fail");
        let _guard = TempDirGuard(dir.clone());
        let cfg_dir = dir.join("config");
        let exe = dir.join("bin").join("teamproxy");
        let default_path = gemini_relay::relay_default_path(&cfg_dir);

        // 1) Foreign same-name MCP entry -> refused, file untouched, relay never attempted.
        let conflict_path = dir.join("conflict").join("mcp_config.json");
        std::fs::create_dir_all(conflict_path.parent().unwrap()).unwrap();
        let foreign = format!(
            r#"{{"mcpServers":{{"{}":{{"command":"/usr/bin/foreign","args":[]}}}}}}"#,
            gemini_registration::SERVER_NAME
        );
        std::fs::write(&conflict_path, &foreign).unwrap();
        let relay_touched = std::cell::Cell::new(0usize);
        let run = run_gemini_scan_setup_with(
            3,
            &conflict_path,
            Some(&exe),
            &[cfg_dir.as_path()],
            || {
                relay_touched.set(relay_touched.get() + 1);
                gemini_relay::status_with(&cfg_dir, true, None)
            },
            |_| {
                relay_touched.set(relay_touched.get() + 1);
                unreachable!("relay install must not run after MCP failure")
            },
            |_| {
                relay_touched.set(relay_touched.get() + 1);
                unreachable!("relay refresh must not run after MCP failure")
            },
        );
        assert_eq!(relay_touched.get(), 0);
        assert_eq!(std::fs::read_to_string(&conflict_path).unwrap(), foreign);
        assert!(matches!(
            run.registration,
            Some(Ok(Some(Registration::Conflict { .. })))
        ));
        assert!(run.relay.is_none());
        let setup = run.setup.expect("setup outcome present");
        assert!(setup.relay.is_none());
        assert!(setup.has_error());
        let (line, is_err) = format_gemini_scan_summary(3, 0, 0, Some(&setup));
        assert!(is_err);
        assert!(
            line.starts_with("계정 3개 · MCP 등록 실패: ") && line.contains("바꾸거나 지우지 않았습니다"),
            "{line}"
        );

        // 2) Broken JSON -> refused, file untouched, local path scrubbed, relay never attempted.
        let broken_path = dir.join("broken").join("mcp_config.json");
        std::fs::create_dir_all(broken_path.parent().unwrap()).unwrap();
        std::fs::write(&broken_path, "{\"mcpServers\": {").unwrap();
        let run_broken = run_gemini_scan_setup_with(
            1,
            &broken_path,
            Some(&exe),
            &[cfg_dir.as_path()],
            || {
                relay_touched.set(relay_touched.get() + 1);
                gemini_relay::status_with(&cfg_dir, true, None)
            },
            |_| unreachable!(),
            |_| unreachable!(),
        );
        assert_eq!(relay_touched.get(), 0);
        assert_eq!(std::fs::read_to_string(&broken_path).unwrap(), "{\"mcpServers\": {");
        let (broken_line, is_err) = format_gemini_scan_summary(1, 0, 0, run_broken.setup.as_ref());
        assert!(is_err);
        assert!(broken_line.contains("MCP 등록 실패:"), "{broken_line}");
        assert!(
            !broken_line.contains(&broken_path.display().to_string()),
            "raw mcp path leaked: {broken_line}"
        );

        // 3) Symlinked mcp_config.json -> refused without following, local path scrubbed.
        let real_file = dir.join("real-mcp.json");
        std::fs::write(&real_file, "{}").unwrap();
        let sym_dir = dir.join("sym");
        let sym_path = create_multicall_link(&real_file, &sym_dir, "mcp_config.json").unwrap();
        if std::fs::symlink_metadata(&sym_path).is_ok_and(|m| m.file_type().is_symlink()) {
            let run_sym = run_gemini_scan_setup_with(
                1,
                &sym_path,
                Some(&exe),
                &[cfg_dir.as_path()],
                || {
                    relay_touched.set(relay_touched.get() + 1);
                    gemini_relay::status_with(&cfg_dir, true, None)
                },
                |_| unreachable!(),
                |_| unreachable!(),
            );
            assert_eq!(relay_touched.get(), 0);
            assert_eq!(std::fs::read_to_string(&real_file).unwrap(), "{}");
            let (sym_line, is_err) = format_gemini_scan_summary(1, 0, 0, run_sym.setup.as_ref());
            assert!(is_err);
            assert!(sym_line.contains("심볼릭 링크"), "{sym_line}");
            assert!(
                !sym_line.contains(&sym_path.display().to_string()),
                "symlink path leaked: {sym_line}"
            );
        }

        // 4) Missing TeamProxy CLI -> fails MCP step without attempting relay.
        let missing_cli_path = dir.join("no-cli").join("mcp_config.json");
        let run_no_cli = run_gemini_scan_setup_with(
            1,
            &missing_cli_path,
            None,
            &[cfg_dir.as_path()],
            || {
                relay_touched.set(relay_touched.get() + 1);
                gemini_relay::status_with(&cfg_dir, true, None)
            },
            |_| unreachable!(),
            |_| unreachable!(),
        );
        assert_eq!(relay_touched.get(), 0);
        assert_eq!(run_no_cli.registration, Some(Ok(None)));
        let (no_cli_line, is_err) =
            format_gemini_scan_summary(1, 0, 0, run_no_cli.setup.as_ref());
        assert!(is_err);
        assert!(
            no_cli_line.contains("MCP 등록 실패:") && no_cli_line.contains("TeamProxy CLI"),
            "{no_cli_line}"
        );
        assert!(!default_path.exists());
    }

    #[test]
    fn gemini_scan_setup_disabled_in_antigravity_preserves_entry_and_continues_relay() {
        let dir = unique_temp_dir("gemini-scan-disabled-in-agy");
        let _guard = TempDirGuard(dir.clone());
        let cfg_dir = dir.join("config");
        let exe = dir.join("bin").join("teamproxy");
        let models = sample_scan_models();
        let default_path = gemini_relay::relay_default_path(&cfg_dir);

        let disabled_path = dir.join("disabled").join("mcp_config.json");
        std::fs::create_dir_all(disabled_path.parent().unwrap()).unwrap();
        let disabled_sentinel = format!(
            "{}   \n",
            serde_json::json!({
                "mcpServers": {
                    gemini_registration::SERVER_NAME: {
                        "command": exe.to_str().unwrap(),
                        "args": gemini_registration::SERVE_ARGS,
                        "disabled": true,
                        "env": { "KEEP": "1" },
                    }
                }
            })
        );
        std::fs::write(&disabled_path, &disabled_sentinel).unwrap();

        // 1) Relay already installed & enabled: keeps disabled MCP untouched and refreshes relay.
        let runner = FakeAgyRunner::new(false, false);
        gemini_relay::install_with_models(&cfg_dir, &exe, &runner, &models).unwrap();
        let mut install_calls = 0usize;
        let mut refresh_calls = 0usize;
        let run = run_gemini_scan_setup_with(
            2,
            &disabled_path,
            Some(&exe),
            &[cfg_dir.as_path()],
            || gemini_relay::status_with(&cfg_dir, true, Some(&runner)),
            |exe_path| {
                install_calls += 1;
                gemini_relay::install_with_models(&cfg_dir, exe_path, &runner, &models)
            },
            |exe_path| {
                refresh_calls += 1;
                gemini_relay::refresh_if_installed_with(&cfg_dir, exe_path, &runner, &models)
            },
        );
        assert_eq!(install_calls, 0);
        assert_eq!(refresh_calls, 1, "relay refresh must continue when MCP is disabled in Antigravity");
        assert_eq!(
            std::fs::read_to_string(&disabled_path).unwrap(),
            disabled_sentinel,
            "disabled MCP config must stay byte-for-byte unchanged"
        );
        assert_eq!(
            run.registration,
            Some(Ok(Some(Registration::Registered {
                current: true,
                disabled: true,
            })))
        );
        let setup = run.setup.as_ref().expect("setup outcome present");
        assert!(!setup.has_error(), "disabled MCP must not be reported as error: {setup:?}");
        assert_eq!(
            *setup,
            GeminiScanSetupOutcome {
                mcp: ScanMcpSetup::DisabledInAntigravity,
                relay: Some(ScanRelaySetup::Refreshed { model_commands: 2 }),
            }
        );
        let (line, is_err) = format_gemini_scan_summary(2, 0, 0, Some(setup));
        assert!(!is_err, "summary must not be an error: {line}");
        assert!(!line.contains("실패"), "summary must not mention failure: {line}");
        assert_eq!(
            line,
            "계정 2개 · MCP는 Antigravity에서 꺼 둠(직접 켜기 필요) · 명령 갱신(2개)"
        );

        // 2) Relay not installed yet: keeps disabled MCP untouched and installs relay.
        let cfg_dir_fresh = dir.join("config-fresh");
        let runner_fresh = FakeAgyRunner::new(false, false);
        let mut fresh_install_calls = 0usize;
        let mut fresh_refresh_calls = 0usize;
        let run_install = run_gemini_scan_setup_with(
            2,
            &disabled_path,
            Some(&exe),
            &[cfg_dir_fresh.as_path()],
            || gemini_relay::status_with(&cfg_dir_fresh, true, Some(&runner_fresh)),
            |exe_path| {
                fresh_install_calls += 1;
                gemini_relay::install_with_models(&cfg_dir_fresh, exe_path, &runner_fresh, &models)
            },
            |exe_path| {
                fresh_refresh_calls += 1;
                gemini_relay::refresh_if_installed_with(&cfg_dir_fresh, exe_path, &runner_fresh, &models)
            },
        );
        assert_eq!(fresh_install_calls, 1, "relay install must continue when MCP is disabled in Antigravity");
        assert_eq!(fresh_refresh_calls, 0);
        assert_eq!(
            std::fs::read_to_string(&disabled_path).unwrap(),
            disabled_sentinel,
            "disabled MCP config must stay byte-for-byte unchanged"
        );
        let setup_install = run_install.setup.as_ref().expect("setup outcome present");
        assert!(!setup_install.has_error());
        assert_eq!(
            *setup_install,
            GeminiScanSetupOutcome {
                mcp: ScanMcpSetup::DisabledInAntigravity,
                relay: Some(ScanRelaySetup::Installed { model_commands: 2 }),
            }
        );
        let (install_line, is_err) = format_gemini_scan_summary(2, 0, 0, Some(setup_install));
        assert!(!is_err);
        assert_eq!(
            install_line,
            "계정 2개 · MCP는 Antigravity에서 꺼 둠(직접 켜기 필요) · 중계 설치함(명령 2개)"
        );

        // 3) Relay refresh failure while MCP is disabled: still reports the relay error accurately.
        let run_relay_err = run_gemini_scan_setup_with(
            2,
            &disabled_path,
            Some(&exe),
            &[cfg_dir.as_path()],
            || gemini_relay::status_with(&cfg_dir, true, Some(&runner)),
            |_| unreachable!("installed relay must refresh rather than install"),
            |_| anyhow::bail!("agy plugin refresh failed"),
        );
        let setup_relay_err = run_relay_err.setup.as_ref().expect("setup outcome present");
        assert!(setup_relay_err.has_error());
        assert_eq!(setup_relay_err.mcp, ScanMcpSetup::DisabledInAntigravity);
        let (err_line, is_err) = format_gemini_scan_summary(2, 0, 0, Some(setup_relay_err));
        assert!(is_err);
        assert!(
            err_line.contains("MCP는 Antigravity에서 꺼 둠(직접 켜기 필요)")
                && err_line.contains("중계 명령 갱신 실패:"),
            "{err_line}"
        );
        assert!(!default_path.exists());
    }

    #[test]
    fn gemini_scan_setup_without_agy_registers_mcp_and_skips_relay_with_notice() {
        let dir = unique_temp_dir("gemini-scan-no-agy");
        let _guard = TempDirGuard(dir.clone());
        let mcp_path = dir.join(".gemini").join("config").join("mcp_config.json");
        let cfg_dir = dir.join("config");
        let exe = dir.join("bin").join("teamproxy");
        let default_path = gemini_relay::relay_default_path(&cfg_dir);

        let mut install_calls = 0usize;
        let mut refresh_calls = 0usize;
        let run = run_gemini_scan_setup_with(
            3,
            &mcp_path,
            Some(&exe),
            &[cfg_dir.as_path()],
            || gemini_relay::status_with(&cfg_dir, false, None),
            |_| {
                install_calls += 1;
                unreachable!("relay install must not run without agy")
            },
            |_| {
                refresh_calls += 1;
                unreachable!("relay refresh must not run without agy")
            },
        );

        assert_eq!(install_calls, 0);
        assert_eq!(refresh_calls, 0);
        assert_eq!(
            read_gemini_registration(&mcp_path, Some(&exe)),
            Ok(Some(Registration::Registered {
                current: true,
                disabled: false,
            }))
        );
        assert_eq!(
            run.setup,
            Some(GeminiScanSetupOutcome {
                mcp: ScanMcpSetup::Registered,
                relay: Some(ScanRelaySetup::SkippedNoAgy),
            })
        );
        assert!(run.relay.is_some_and(|r| !r.agy_available));
        let (line, is_err) = format_gemini_scan_summary(3, 0, 0, run.setup.as_ref());
        assert!(!is_err);
        assert_eq!(
            line,
            "계정 3개 · MCP 등록함 · Antigravity가 없어 중계 설치를 건너뜀"
        );
        assert!(!default_path.exists());
    }

    #[test]
    fn gemini_scan_setup_scrubs_paths_and_secrets_when_relay_install_fails() {
        let dir = unique_temp_dir("gemini-scan-relay-fail");
        let _guard = TempDirGuard(dir.clone());
        let mcp_path = dir.join(".gemini").join("config").join("mcp_config.json");
        let cfg_dir = dir.join("config");
        let plugin_dir = gemini_relay::plugin_dir(&cfg_dir);
        let exe = dir.join("bin").join("teamproxy");
        let models = sample_scan_models();
        let runner = FakeAgyRunner::new(false, false);
        runner.state.lock().unwrap().fail_install = Some(format!(
            "failed at {} with sk-ant-api03-secretvalue1234567890",
            plugin_dir.display()
        ));

        let run = run_gemini_scan_setup_with(
            2,
            &mcp_path,
            Some(&exe),
            &[plugin_dir.as_path()],
            || gemini_relay::status_with(&cfg_dir, true, Some(&runner)),
            |exe_path| gemini_relay::install_with_models(&cfg_dir, exe_path, &runner, &models),
            |_| unreachable!(),
        );

        assert_eq!(
            read_gemini_registration(&mcp_path, Some(&exe)),
            Ok(Some(Registration::Registered {
                current: true,
                disabled: false,
            }))
        );
        let (line, is_err) = format_gemini_scan_summary(2, 0, 0, run.setup.as_ref());
        assert!(is_err);
        assert!(
            line.starts_with("계정 2개 · MCP 등록함 · 중계 설치 실패: "),
            "{line}"
        );
        assert!(
            !line.contains(&plugin_dir.display().to_string()),
            "plugin dir path leaked: {line}"
        );
        assert!(
            !line.contains("sk-ant-api03-secretvalue1234567890"),
            "secret leaked: {line}"
        );
        assert!(!runner.calls().is_empty());
    }

    #[test]
    fn gemini_scan_setup_does_not_reinstall_when_relay_status_query_fails() {
        struct FailingListRunner;
        impl gemini_relay::AgyPluginRunner for FailingListRunner {
            fn run(&self, _args: &[&str]) -> anyhow::Result<gemini_relay::AgyCmdOutput> {
                anyhow::bail!("agy plugin list timed out")
            }
        }
        let dir = unique_temp_dir("gemini-scan-status-fail");
        let _guard = TempDirGuard(dir.clone());
        let mcp_path = dir.join(".gemini").join("config").join("mcp_config.json");
        let cfg_dir = dir.join("config");
        let exe = dir.join("bin").join("teamproxy");
        let runner = FailingListRunner;
        let run = run_gemini_scan_setup_with(
            1,
            &mcp_path,
            Some(&exe),
            &[],
            || gemini_relay::status_with(&cfg_dir, true, Some(&runner)),
            |_| panic!("must not reinstall when relay status query failed"),
            |_| panic!("must not refresh when relay status query failed"),
        );
        assert!(matches!(
            run.setup.as_ref().and_then(|s| s.relay.as_ref()),
            Some(ScanRelaySetup::RefreshFailed(_))
        ));
    }

    #[test]
    fn gemini_relay_default_read_is_read_only_and_fail_open() {
        let dir = unique_temp_dir("gemini-relay-default-read");
        let _guard = TempDirGuard(dir.clone());
        let cfg = dir.join("missing-config");
        let path = gemini_relay::relay_default_path(&cfg);

        // Missing path reads as OFF without creating any file or folder.
        let missing = read_gemini_relay_default_at(&cfg);
        assert_eq!(missing, RelaySessionState::default());
        assert!(!missing.enabled);
        assert!(!path.exists() && !cfg.exists());

        // Broken JSON reads as OFF (fail-open).
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{broken json").unwrap();
        let broken = read_gemini_relay_default_at(&cfg);
        assert_eq!(broken, RelaySessionState::default());
        assert!(!broken.enabled);
    }

    #[test]
    fn gemini_relay_default_toggle_preserves_options_and_refuses_symlinks_without_path_leak() {
        let dir = unique_temp_dir("gemini-relay-default-write");
        let _guard = TempDirGuard(dir.clone());
        let cfg = dir.join("cfg");
        let seed = RelaySessionState {
            enabled: true,
            account: Some("Profile A".to_string()),
            model: Some("gemini-3-pro".to_string()),
            effort: Some("high".to_string()),
            thread: None,
            updated_at_ms: 1_700_000_000_000,
        };
        gemini_relay::write_default_state(&cfg, &seed).unwrap();

        let off = set_gemini_relay_default_enabled_at(&cfg, false).unwrap();
        assert!(!off.enabled);
        assert_eq!(off.account.as_deref(), Some("Profile A"));
        assert_eq!(off.model.as_deref(), Some("gemini-3-pro"));
        assert_eq!(off.effort.as_deref(), Some("high"));
        assert!(off.updated_at_ms > 0);
        assert_eq!(read_gemini_relay_default_at(&cfg), off);

        let on = set_gemini_relay_default_enabled_at(&cfg, true).unwrap();
        assert!(on.enabled);
        assert_eq!(on.account.as_deref(), Some("Profile A"));
        assert_eq!(on.model.as_deref(), Some("gemini-3-pro"));
        assert_eq!(on.effort.as_deref(), Some("high"));
        assert!(on.updated_at_ms > 0);
        assert_eq!(read_gemini_relay_default_at(&cfg), on);

        // Symlinked default file is refused and the error never leaks local paths.
        let real_target = dir.join("outside-default.json");
        std::fs::write(&real_target, r#"{"enabled":true}"#).unwrap();
        let sym_cfg = dir.join("sym-cfg");
        let sym_tp = sym_cfg.join("teamproxy");
        std::fs::create_dir_all(&sym_tp).unwrap();
        let linked = create_multicall_link(
            &real_target,
            &sym_tp,
            gemini_relay::RELAY_DEFAULT_FILENAME,
        )
        .unwrap();
        if std::fs::symlink_metadata(&linked).is_ok_and(|m| m.file_type().is_symlink()) {
            let err = set_gemini_relay_default_enabled_at(&sym_cfg, false).unwrap_err();
            assert!(err.contains("심볼릭 링크"), "{err}");
            assert!(
                !err.contains(&dir.display().to_string()),
                "symlink error leaked local path: {err}"
            );
            assert!(
                !err.contains(&linked.display().to_string()),
                "symlink error leaked default path: {err}"
            );
            assert_eq!(
                std::fs::read_to_string(&real_target).unwrap(),
                r#"{"enabled":true}"#
            );
        }

        // Tray toggle helper flips on-disk value when `target` is None and preserves options.
        let flipped_off = toggle_gemini_relay_default_at(&cfg, None).unwrap();
        assert!(!flipped_off.enabled);
        assert_eq!(flipped_off.account.as_deref(), Some("Profile A"));
        assert_eq!(flipped_off.model.as_deref(), Some("gemini-3-pro"));
        let flipped_on = toggle_gemini_relay_default_at(&cfg, None).unwrap();
        assert!(flipped_on.enabled);
        assert_eq!(flipped_on.effort.as_deref(), Some("high"));

        // Corrupt JSON is never overwritten with blank account/model/effort; returns scrubbed Err.
        let broken_cfg = dir.join("broken-cfg");
        let broken_path = gemini_relay::relay_default_path(&broken_cfg);
        std::fs::create_dir_all(broken_path.parent().unwrap()).unwrap();
        std::fs::write(&broken_path, "{broken json").unwrap();
        let err = set_gemini_relay_default_enabled_at(&broken_cfg, false).unwrap_err();
        assert!(!err.contains(&dir.display().to_string()), "path leaked: {err}");
        assert_eq!(std::fs::read_to_string(&broken_path).unwrap(), "{broken json");
        let err_tray = toggle_gemini_relay_default_at(&broken_cfg, None).unwrap_err();
        assert!(!err_tray.contains(&dir.display().to_string()), "path leaked: {err_tray}");
        assert_eq!(std::fs::read_to_string(&broken_path).unwrap(), "{broken json");
    }

    #[test]
    fn gemini_usage_refresh_outcome_maps_done_unavailable_failed_and_scrubs() {
        let done = usage_refresh_outcome_from_result(Ok(UsageRefreshResult {
            registry: AccountsRegistry::default(),
            total: 2,
            updated: 1,
            failed: 1,
            results: Vec::new(),
        }));
        assert_eq!(
            done,
            GeminiUsageRefreshOutcome::Done {
                accounts: Vec::new(),
                total: 2,
                updated: 1,
                failed: 1,
            }
        );

        let unavailable = usage_refresh_outcome_from_result(Err(GeminiError::EgoUnavailable));
        assert!(matches!(unavailable, GeminiUsageRefreshOutcome::Unavailable(_)));

        let accounts_path = gemini_accounts::accounts_path();
        let leaked = format!(
            "읽기 실패 {} Bearer secret-token-1234567890",
            accounts_path.display()
        );
        let failed = usage_refresh_outcome_from_result(Err(GeminiError::InvalidRequest(leaked)));
        match failed {
            GeminiUsageRefreshOutcome::Failed(msg) => {
                assert!(
                    !msg.contains(&accounts_path.display().to_string()),
                    "accounts path leaked: {msg}"
                );
                assert!(
                    !msg.contains("secret-token-1234567890"),
                    "bearer token leaked: {msg}"
                );
                assert!(msg.contains("계정 등록부"), "expected scrubbed placeholder: {msg}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn format_gemini_usage_refresh_summary_covers_all_counts() {
        assert_eq!(
            format_gemini_usage_refresh_summary(0, 0, 0),
            ("사용량을 확인할 등록 계정이 없습니다.".to_string(), false)
        );
        assert_eq!(
            format_gemini_usage_refresh_summary(2, 2, 0),
            ("사용량 새로고침 완료 · 2/2개 갱신".to_string(), false)
        );
        assert_eq!(
            format_gemini_usage_refresh_summary(3, 2, 1),
            ("사용량 일부 갱신 · 성공 2/3 · 실패 1".to_string(), true)
        );
        assert_eq!(
            format_gemini_usage_refresh_summary(2, 0, 2),
            ("사용량을 읽지 못함 · 실패 2/2개".to_string(), true)
        );
    }

    #[test]
    fn pending_upgrade_is_parsed_from_status_json_and_ignores_empty() {
        assert_eq!(
            parse_pending_upgrade(&json!({ "pendingUpgrade": "2.0.41" })).as_deref(),
            Some("2.0.41")
        );
        assert_eq!(
            parse_pending_upgrade(&json!({ "pendingUpgrade": " v2.0.41 " })).as_deref(),
            Some("2.0.41")
        );
        for raw in [
            json!({}),
            json!({ "pendingUpgrade": null }),
            json!({ "pendingUpgrade": "" }),
            json!({ "pendingUpgrade": "   " }),
            json!({ "pendingUpgrade": "v" }),
            json!({ "pendingUpgrade": " v " }),
        ] {
            assert_eq!(parse_pending_upgrade(&raw), None, "{raw}");
        }

        let live_with_upgrade = build_live_pool_overview(
            PoolKind::Anthropic,
            3456,
            &json!({ "accounts": [], "pendingUpgrade": "2.0.41" }),
            None,
            false,
        );
        assert_eq!(live_with_upgrade.pending_upgrade.as_deref(), Some("2.0.41"));

        let live_empty_upgrade = build_live_pool_overview(
            PoolKind::Anthropic,
            3456,
            &json!({ "accounts": [], "pendingUpgrade": "" }),
            None,
            false,
        );
        assert_eq!(live_empty_upgrade.pending_upgrade, None);
    }

    #[test]
    fn remote_pool_overview_ignores_remote_pending_upgrade() {
        let payload = json!({ "accounts": [], "pendingUpgrade": "2.0.41" });
        let local_ov = build_live_pool_overview(PoolKind::Anthropic, 3456, &payload, None, false);
        assert_eq!(local_ov.pending_upgrade.as_deref(), Some("2.0.41"));

        let remote_ov = build_live_pool_overview(PoolKind::Anthropic, 3456, &payload, None, true);
        assert_eq!(
            remote_ov.pending_upgrade, None,
            "remote client pool must not surface remote server pendingUpgrade as local restart notice"
        );
    }
}
