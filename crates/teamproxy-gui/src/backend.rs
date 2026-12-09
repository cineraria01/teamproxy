//! Backend adapter for TeamProxy GUI — talks to running proxy control APIs
//! (`/teamproxy/*`, `/teamclaude/*`) and falls back directly to `teamproxy-core`
//! config files & `teamproxy-platform` OS services when a pool server is stopped.

use anyhow::{anyhow, Result};
use futures_util::Stream;
use http::Method;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use teamproxy_core::app_json::mask_email;
use teamproxy_core::byok::{
    clear_shared_byok_basic_auth, disable_byok, enable_byok, ensure_shared_byok_config,
    format_byok_base_url, get_shared_byok_path, normalize_byok_config_with_shared,
    rotate_byok_key, rotate_shared_byok_key, set_shared_byok_basic_auth, SharedByokConfig,
    DEFAULT_BYOK_PREFIX, DEFAULT_MAX_CONCURRENT, DEFAULT_MIN_USABLE_ACCOUNTS,
};
use teamproxy_core::config::{
    atomic_config_update, clear_server_state, get_config_path, get_quota_cache_path,
    get_server_state_path, load_config, load_or_create_config, now_ms, plan_oauth_import,
    pool_config_path, read_server_state, AccountConfig, OAuthImportInput, PoolKind,
    RemoteClientConfig, RemoteConfig, ServerStateFile, TeamProxyConfig,
};
use teamproxy_core::subscription::normalize_subscription_cancellation;
use teamproxy_core::metrics::HostTracker;
use teamproxy_core::providers::agy::{
    load_agy_code_assist, login_agy_oauth, parse_agy_credentials, parse_agy_stored_login,
    read_agy_keychain_login, resolve_agy_bin, resolve_agy_oauth_client,
};
use teamproxy_core::providers::anthropic::{
    fetch_profile, import_credentials as import_claude_credentials,
    login_anthropic_oauth_with_manual,
};
use teamproxy_core::providers::codex::{
    import_codex_credentials, resolve_codex_cli_bin, revoke_codex_refresh_token,
};
use teamproxy_core::providers::cursor::{
    fetch_cursor_me, login_cursor_browser, read_cursor_local_login,
};
use teamproxy_core::providers::enrich::enrich_oauth_input;
use teamproxy_core::providers::gateway::{
    join_gateway_upstream_url, resolve_account_base_url, GatewayPreset,
};
use teamproxy_core::providers::grok::{
    fetch_grok_user, login_grok_device, read_grok_auth_file,
};
use teamproxy_core::tls::build_http_client;
use teamproxy_platform::{
    autostart_disable, autostart_enable, autostart_status, create_multicall_link, default_bin_dir,
    default_config_dir, default_log_dir, default_tailscale_bin, detect_legacy_services,
    expand_tilde, is_process_alive, open_browser, platform_name, process_identity_matches,
    remove_multicall_link, resolve_binary_in_path, restart_legacy_services,
    retire_legacy_services, send_sighup, stop_legacy_services,
    service_install, service_start, service_status, service_stop, service_uninstall,
    terminate_verified_process, write_atomic_file, LegacyService, ProcessIdentity, ServiceConfig,
};
use teamproxy_server::remote::{
    new_remote_token, normalize_client_url, remote_call, valid_remote_token,
};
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
}

#[derive(Debug, Clone)]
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
    pub error_message: Option<String>,
    pub gauges: Vec<GaugeVm>,
    pub weekly_reset_ms: Option<i64>,
    pub session_reset_ms: Option<i64>,
    pub reset_credits: Option<u64>,
    pub gateway_preset: Option<String>,
    pub base_url: Option<String>,
    pub default_model: Option<String>,
    pub can_reauth: bool,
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
    }
}

fn load_shared_byok_raw() -> Option<SharedByokConfig> {
    ensure_shared_byok_config(&get_shared_byok_path()).ok()
}

pub fn load_shared_byok_view_state() -> SharedByokViewState {
    load_shared_byok_raw()
        .as_ref()
        .map(shared_byok_view_from_config)
        .unwrap_or_default()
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
            port: 8443,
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
    pub service_installed: bool,
    pub service_running: bool,
    pub config_exists: bool,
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
    pub active_account: Option<String>,
    pub manual_account: Option<String>,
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
            active_account: None,
            manual_account: None,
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
    pub install: Option<InstallViewState>,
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

/// Persisted GUI preferences (`~/.config/teamproxy-gui.json`).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuiPreferences {
    #[serde(default)]
    pub always_on: bool,
}

fn gui_prefs_path() -> PathBuf {
    default_config_dir().join("teamproxy-gui.json")
}

pub fn load_gui_preferences() -> GuiPreferences {
    let stored: GuiPreferences = std::fs::read_to_string(gui_prefs_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    sync_preferences_with_os(stored, autostart_status())
}

/// The OS login-autostart registration is the source of truth for Always-On: a stale
/// `alwaysOn: true` left in the prefs file after the OS entry was removed must read as off,
/// and an OS entry registered elsewhere (CLI, previous install) must read as on.
fn sync_preferences_with_os(mut prefs: GuiPreferences, os_autostart_active: bool) -> GuiPreferences {
    prefs.always_on = os_autostart_active;
    prefs
}

pub fn save_gui_preferences(prefs: &GuiPreferences) -> Result<()> {
    let text = serde_json::to_string_pretty(prefs)?;
    write_atomic_file(&gui_prefs_path(), format!("{text}\n").as_bytes(), false)
}

/// One-click Always-On activation:
/// 1) register OS login autostart (`--minimized`)
/// 2) install all 6 CLI multicall links
/// 3) start proxy servers for every pool that has >= 1 configured account
/// 4) persist `alwaysOn: true` in `~/.config/teamproxy-gui.json`
pub async fn enable_always_on_mode() -> Result<String, String> {
    let gui_exe = std::env::current_exe()
        .map_err(|e| format!("GUI 실행 경로를 확인하지 못했습니다: {e}"))?;
    autostart_enable(&gui_exe).map_err(|e| format!("OS 자동 실행 등록 실패: {e}"))?;
    let _ = install_cli_and_services(false).await;
    let started = autostart_active_pool_servers().await?;
    save_gui_preferences(&GuiPreferences { always_on: true })
        .map_err(|e| format!("GUI 설정 저장 실패: {e}"))?;
    Ok(format!(
        "항상 켜두기를 활성화했습니다 (로그인 자동 실행 등록 · CLI 6종 설치 · {started})."
    ))
}

pub async fn disable_always_on_mode() -> Result<String, String> {
    autostart_disable().map_err(|e| format!("OS 자동 실행 해제 실패: {e}"))?;
    save_gui_preferences(&GuiPreferences { always_on: false })
        .map_err(|e| format!("GUI 설정 저장 실패: {e}"))?;
    Ok("항상 켜두기를 껐습니다 (로그인 시 자동 실행 해제 · 창을 닫으면 트레이에 남고, 트레이 메뉴 「종료」로 완전히 끝낼 수 있습니다).".to_string())
}

/// Start proxy servers for every pool that has at least 1 configured account.
pub async fn autostart_active_pool_servers() -> Result<String, String> {
    let mut started_pools = Vec::new();
    for pool in PoolKind::ALL {
        let cfg_path = get_config_path(Some(pool));
        if let Ok(Some(cfg)) = load_config(&cfg_path) {
            if !cfg.accounts.is_empty() && server_start(pool).await.is_ok() {
                started_pools.push(pool_display_label(pool));
            }
        }
    }
    if started_pools.is_empty() {
        Ok("활성 풀 대기 중".to_string())
    } else {
        Ok(format!("활성 풀 {}개 자동 실행 ({})", started_pools.len(), started_pools.join(", ")))
    }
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

    let synced = notify_running_server_sync(&cfg_path, &updated).await;
    Ok(if synced {
        format!(
            "{} 계정 \"{saved_name}\"을 추가하고 실행 중 서버에 즉시 반영했습니다.",
            preset.display_name()
        )
    } else {
        format!("{} 계정 \"{saved_name}\"을 추가했습니다.", preset.display_name())
    })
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
    if let Some(st) = read_server_state(config_path) {
        if st.pid > 0 && is_process_alive(st.pid) && st.port > 0 {
            return st.port;
        }
    }
    cfg.effective_port()
}

#[derive(Debug, Clone)]
struct PoolControlEndpoint {
    base_url: String,
    api_key: Option<String>,
    is_remote: bool,
}

fn resolve_pool_endpoint(config_path: &Path, cfg: &TeamProxyConfig) -> PoolControlEndpoint {
    pool_endpoint_for_port(cfg, pool_effective_port(config_path, cfg))
}

/// Control endpoint for an already-resolved local `port` (callers that also need the port use
/// this so `.server.json` is read and its PID probed only once).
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
        api_key: cfg.proxy.api_key.clone(),
        is_remote: false,
    }
}

async fn probe_pool_live(
    client: &reqwest::Client,
    endpoint: &PoolControlEndpoint,
    detailed: bool,
) -> Option<(Value, Option<Value>)> {
    let tp_url = format!("{}/teamproxy/status", endpoint.base_url);
    if detailed && !endpoint.is_remote {
        let tc_url = format!("{}/teamclaude/status", endpoint.base_url);
        let tp_fut = apply_control_auth(client.get(&tp_url), endpoint.api_key.as_deref()).send();
        let tc_fut = apply_control_auth(client.get(&tc_url), endpoint.api_key.as_deref())
            .header("x-teamcodex-status-identity", "1")
            .send();
        let (tp_res, tc_res) = tokio::join!(tp_fut, tc_fut);
        let tp_resp = tp_res.ok()?;
        if !tp_resp.status().is_success() {
            return None;
        }
        let tp_json: Value = tp_resp.json().await.ok()?;
        let tc_json = match tc_res {
            Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
            _ => None,
        };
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
    let mut active_name: Option<String> = tc_json
        .and_then(|v| v.get("currentAccount"))
        .and_then(|v| v.as_str())
        .map(str::to_string);

    // Build lookup map from `/teamclaude/status` accounts for inflight/error/resetCredits.
    let mut tc_by_name: HashMap<String, &Value> = HashMap::new();
    if let Some(arr) = tc_json
        .and_then(|v| v.get("accounts"))
        .and_then(|v| v.as_array())
    {
        for a in arr {
            if let Some(name) = a.get("name").and_then(|v| v.as_str()) {
                tc_by_name.insert(name.to_string(), a);
            }
        }
    }
    let cfg_by_name: HashMap<String, &AccountConfig> =
        cfg.accounts.iter().map(|a| (a.name.clone(), a)).collect();

    let raw_accounts = tp_json
        .get("accounts")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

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
        let is_active = a.get("active").and_then(|v| v.as_bool()).unwrap_or(false);
        if is_active && active_name.is_none() {
            active_name = Some(name.clone());
        }
        let is_manual = manual.as_deref() == Some(name.as_str());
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

        let tc_acct = tc_by_name.get(&name).copied();
        let cfg_acct = cfg_by_name.get(&name).copied();

        let inflight = tc_acct
            .and_then(|v| v.get("inflight"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        total_reqs += inflight;

        // `errorReason` is the server contract on both `/teamproxy/status` (local and remote)
        // and `/teamclaude/status`; the bare `error` key is only a legacy fallback.
        let error_message = live_error_reason(a)
            .or_else(|| tc_acct.and_then(live_error_reason))
            .map(describe_error_reason);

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
                let usage = c.get("usage").and_then(|v| v.as_f64());
                let limit = c.get("limit").and_then(|v| v.as_f64());
                let rem = c.get("limitRemaining").and_then(|v| v.as_f64());
                let pct = ratio_to_pct(c.get("utilization").and_then(|v| v.as_f64()));
                let summary = match (usage, limit, rem) {
                    (Some(u), Some(l), Some(r)) => {
                        format!("사용 ${u:.2} / 한도 ${l:.2} (잔여 ${r:.2})")
                    }
                    (Some(u), Some(l), None) => format!("사용 ${u:.2} / 한도 ${l:.2}"),
                    (Some(u), None, _) => format!("누적 사용 ${u:.2} (한도 무제한)"),
                    _ => "잔액 정보 확인됨".to_string(),
                };
                gauges.push(GaugeVm {
                    label: "게이트웨이 크레딧".to_string(),
                    percent: pct,
                    reset_text: summary.clone(),
                    note: pct.is_none().then_some(summary),
                });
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
            let five_hour_window = a.get("fiveHourWindow").and_then(|v| v.as_bool());
            if five_hour_window == Some(false) {
                gauges.push(GaugeVm {
                    label: "5시간(Ses)".to_string(),
                    percent: None,
                    reset_text: String::new(),
                    note: Some("5시간 제한 없음 (Ultra)".to_string()),
                });
            } else if let Some(ses) = a.get("session").filter(|v| !v.is_null()) {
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
                    label: "5시간(Ses)".to_string(),
                    percent: pct,
                    reset_text,
                    note: None,
                });
            } else if !matches!(pool, PoolKind::Cursor) {
                gauges.push(GaugeVm {
                    label: "5시간(Ses)".to_string(),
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
            gauges,
            weekly_reset_ms,
            session_reset_ms,
            reset_credits,
            gateway_preset,
            base_url,
            default_model,
            can_reauth,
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

fn live_error_reason(account: &Value) -> Option<&str> {
    account
        .get("errorReason")
        .or_else(|| account.get("error"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Korean description for a server `errorReason` code, keeping the raw code for support/search.
fn describe_error_reason(reason: &str) -> String {
    let korean = match reason {
        "auth-revoked" => "인증이 취소되었습니다 — 재인증(재로그인)이 필요합니다",
        "refresh-failed" => "토큰 갱신에 실패했습니다 — 재인증이 필요할 수 있습니다",
        "subscription-disabled" => "조직 구독 접근이 거부되었습니다",
        "subscription-ended" => "구독이 종료되었습니다",
        _ => return reason.to_string(),
    };
    format!("{korean} ({reason})")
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
    let quota_cache: HashMap<String, CachedQuotaEntry> =
        std::fs::read_to_string(get_quota_cache_path(config_path))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .map(|v| parse_quota_cache_map(&v))
            .unwrap_or_default();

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
            if pool == PoolKind::Gateway {
                gauges.push(GaugeVm {
                    label: "게이트웨이 상태".to_string(),
                    percent: None,
                    reset_text: String::new(),
                    note: Some("서버 중지됨".to_string()),
                });
            } else {
                let sws = q
                    .and_then(|v| v.get("sessionWindowStated"))
                    .and_then(|v| v.as_bool());
                let agy_gemini = (pool == PoolKind::Agy)
                    .then(|| q.and_then(|v| v.get("agyGroups")).and_then(|g| g.get("gemini")))
                    .flatten();
                if sws == Some(false) {
                    gauges.push(GaugeVm {
                        label: "5시간(Ses)".to_string(),
                        percent: None,
                        reset_text: String::new(),
                        note: Some("5시간 제한 없음 (Ultra)".to_string()),
                    });
                } else if !matches!(pool, PoolKind::Cursor) {
                    let u5 = q
                        .and_then(|v| v.get("unified5h"))
                        .and_then(|v| v.as_f64())
                        .or_else(|| {
                            agy_gemini
                                .and_then(|gm| gm.get("fiveHour"))
                                .and_then(|w| w.get("utilization"))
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
                        });
                    session_reset_ms = parse_reset_ms(r_val);
                    let reset_text = format_reset_remaining(r_val, now);
                    gauges.push(GaugeVm {
                        label: "5시간(Ses)".to_string(),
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
            AccountCardVm {
                n: idx + 1,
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
                error_message: subscription_reason.map(describe_error_reason),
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

fn collect_install_status() -> InstallViewState {
    let bin_dir = default_bin_dir();
    let cfg_dir = default_config_dir();
    let teamproxy_bin = find_teamproxy_cli_bin().map(|p| p.to_string_lossy().to_string());
    let is_win = platform_name() == "windows";

    // Probe all 6 OS services concurrently so Windows `schtasks` calls don't serialize 6x.
    let pools = std::thread::scope(|s| {
        let handles: Vec<_> = PoolKind::ALL
            .iter()
            .map(|&pool| {
                let bin_dir = &bin_dir;
                let cfg_dir = &cfg_dir;
                s.spawn(move || {
                    let cli_name = pool.cli_name().to_string();
                    let link_path = if is_win {
                        bin_dir.join(format!("{cli_name}.cmd"))
                    } else {
                        bin_dir.join(&cli_name)
                    };
                    let link_installed = link_path.symlink_metadata().is_ok() || link_path.exists();
                    let label = ServiceConfig::default_label(pool.pool_key());
                    let svc = service_status(&label).ok();
                    let cfg_exists = pool_config_path(cfg_dir, pool).exists();
                    InstallPoolStatus {
                        pool,
                        cli_name,
                        link_installed,
                        service_label: label,
                        service_installed: svc.as_ref().is_some_and(|s| s.installed),
                        service_running: svc.as_ref().is_some_and(|s| s.running),
                        config_exists: cfg_exists,
                        legacy_services: detect_legacy_services(pool.pool_key()),
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect()
    });

    InstallViewState {
        bin_dir: bin_dir.to_string_lossy().to_string(),
        config_dir: cfg_dir.to_string_lossy().to_string(),
        teamproxy_bin,
        pools,
    }
}

/// Async off-thread wrapper for install/service status (invoked only on boot and Install tab).
pub async fn fetch_install_status() -> InstallViewState {
    tokio::task::spawn_blocking(collect_install_status)
        .await
        .unwrap_or_default()
}

/// Build an instant (<1ms) offline preview from local config + cached `.quota.json` so switching
/// to an uncached pool never flashes a blank empty screen while live probing runs.
pub fn build_instant_offline_detail(pool: PoolKind) -> PoolDetailSnapshot {
    let now = now_ms();
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_config(&cfg_path)
        .ok()
        .flatten()
        .unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let port = cfg.effective_port();
    let (accounts, usable_cnt) = build_accounts_from_offline_config(pool, &cfg_path, &cfg, now);
    let shared_opt = load_shared_byok_raw();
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
        active_account: None,
        manual_account: None,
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

async fn probe_single_pool(
    pool: PoolKind,
    detailed: bool,
    now: i64,
    shared: Option<&SharedByokConfig>,
) -> (PoolOverview, Option<PoolDetailSnapshot>) {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_config(&cfg_path)
        .ok()
        .flatten()
        .unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let port = pool_effective_port(&cfg_path, &cfg);
    let endpoint = pool_endpoint_for_port(&cfg, port);
    let local_c = shared_local_client();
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
        let local_fut = async {
            if let Some(c) = local_c {
                let local_ep = PoolControlEndpoint {
                    base_url: format!("http://127.0.0.1:{port}"),
                    api_key: cfg.proxy.api_key.clone(),
                    is_remote: false,
                };
                probe_pool_live(c, &local_ep, false).await.is_some()
            } else {
                false
            }
        };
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

    let local_running = if endpoint.is_remote {
        local_running_remote
    } else {
        live.is_some()
    };

    if let Some((tp_json, tc_json)) = live {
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

        let overview = PoolOverview {
            pool,
            port,
            running: true,
            usable,
            total,
            active_account: active,
            manual_account: manual,
        };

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
                active_account,
                manual_account,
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
        let overview = PoolOverview {
            pool,
            port,
            running: false,
            usable: usable_cnt,
            total,
            active_account: None,
            manual_account: None,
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
                running: false,
                local_running,
                pid: if local_running {
                    read_server_state(&cfg_path).map(|s| s.pid)
                } else {
                    None
                },
                config_path: cfg_path.to_string_lossy().to_string(),
                active_account: None,
                manual_account: None,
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
    let shared_raw = load_shared_byok_raw();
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
    let shared_raw = load_shared_byok_raw();
    let shared_byok = shared_raw
        .as_ref()
        .map(shared_byok_view_from_config)
        .unwrap_or_default();
    let futs = PoolKind::ALL.iter().map(|&pool| {
        probe_single_pool(pool, pool == selected_pool, now, shared_raw.as_ref())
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
        install: None,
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

pub fn find_teamproxy_cli_bin() -> Option<PathBuf> {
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
        .find_map(|candidate| resolve_real_cli_binary(&candidate))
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
    let mut cfg = load_or_create_config(&cfg_path, pool).map_err(|e| e.to_string())?;
    if needs_allow_no_accounts(&cfg) {
        // Locked read-modify-write: a concurrent CLI/GUI writer must not lose its change.
        cfg = atomic_config_update(&cfg_path, pool, |c| {
            if needs_allow_no_accounts(c) {
                c.proxy.allow_no_accounts = Some(true);
            }
            Ok(())
        })
        .map_err(|e| format!("설정 저장 실패({}): {e}", cfg_path.display()))?;
    }
    let port = cfg.effective_port();

    // Already running? Judged by the verified `.server.json` process or the open port — never by
    // `/teamproxy/status` alone (a relay forwards it to the remote, so a down remote would look
    // like "not running" and a second server would be spawned onto the busy port).
    let local = probe_local_server(&cfg_path, port).await;
    if local.verified_state.is_some() {
        return Ok(format!("{} 서버가 이미 포트 {port}에서 실행 중입니다.", pool_display_label(pool)));
    }
    if local.port_open {
        // Port taken without our state file: a pool server answers its status, anything else
        // is a foreign process the new server could not bind next to.
        let local_ep = PoolControlEndpoint {
            base_url: format!("http://127.0.0.1:{port}"),
            api_key: cfg.proxy.api_key.clone(),
            is_remote: false,
        };
        let answers = match local_http_client(600) {
            Some(client) => probe_pool_live(&client, &local_ep, false).await.is_some(),
            None => false,
        };
        return if answers {
            Ok(format!("{} 서버가 이미 포트 {port}에서 실행 중입니다.", pool_display_label(pool)))
        } else {
            Err(format!(
                "포트 {port}를 다른 프로세스가 쓰고 있어 {} 서버를 시작할 수 없습니다.",
                pool_display_label(pool)
            ))
        };
    }

    // Prefer installed AND enabled OS service if available; if the OS service is
    // disabled (e.g. Windows ScheduledTask in Disabled state) or fails to start,
    // seamlessly fall back to launching the hidden local background daemon directly.
    let label = ServiceConfig::default_label(pool.pool_key());
    if let Ok(st) = service_status(&label) {
        if st.installed
            && st.enabled
            && service_start(&label).is_ok()
            && wait_until_port_open(port, Duration::from_secs(6)).await.is_ok()
        {
            return Ok(format!(
                "{} OS 서비스를 시작했습니다 (포트 {port}).",
                pool_display_label(pool)
            ));
        }
    }

    // Spawn local background daemon via `teamproxy <pool> server`.
    let bin = find_teamproxy_cli_bin()
        .ok_or_else(|| "teamproxy CLI 바이너리를 찾을 수 없습니다. 같은 폴더나 PATH에 배치하세요.".to_string())?;
    let log_dir = default_log_dir();
    let _ = std::fs::create_dir_all(&log_dir);
    let log_file = log_dir.join(format!("{}.log", pool.pool_key()));
    let stdout_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_file)
        .map_err(|e| format!("로그 파일 열기 실패: {e}"))?;
    let stderr_file = stdout_file
        .try_clone()
        .map_err(|e| format!("로그 파일 복제 실패: {e}"))?;

    let mut cmd = Command::new(&bin);
    teamproxy_platform::configure_hidden_command(&mut cmd);
    let mut child = cmd
        .args([
            pool.pool_key(),
            "server",
            "--config",
            &cfg_path.to_string_lossy(),
        ])
        .env("TEAMCLAUDE_PROVIDER", pool.as_provider_str())
        .env("TEAMCLAUDE_CONFIG", &cfg_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .map_err(|e| format!("프록시 서버 실행 실패({}): {e}", bin.display()))?;

    // Ready = the child is still alive and its port accepts connections (a relay to a down
    // remote is up even though its `/teamproxy/status` cannot answer).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let outcome = loop {
        if port_accepts_tcp(port).await {
            break Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            break Err(format!(
                "프록시 서버가 시작 직후 종료되었습니다 ({status}). 로그: {}",
                log_file.display()
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            break Err(format!("서버가 포트 {port}에서 6초 내에 응답하지 않았습니다."));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    // The daemon outlives this call; wait on it off-thread so its exit is reaped (no zombie).
    reap_child_in_background(child);
    outcome?;
    Ok(format!(
        "{} 프록시 서버를 시작했습니다 (포트 {port}).",
        pool_display_label(pool)
    ))
}

/// A config with no accounts needs `proxy.allowNoAccounts` before a local server will start;
/// a remote-client config (`client`) relays to the remote pool and never gets that flag.
fn needs_allow_no_accounts(cfg: &TeamProxyConfig) -> bool {
    cfg.accounts.is_empty() && cfg.client.is_none() && cfg.proxy.allow_no_accounts != Some(true)
}

fn reap_child_in_background(mut child: std::process::Child) {
    let _ = std::thread::Builder::new()
        .name("teamproxy-server-reaper".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
}

async fn wait_until_port_open(port: u16, timeout: Duration) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if port_accepts_tcp(port).await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(format!(
        "서버가 포트 {port}에서 {}초 내에 응답하지 않았습니다.",
        timeout.as_secs()
    ))
}

// ── Local server liveness (process / port, never `/teamproxy/*` HTTP) ────

const PORT_CONNECT_TIMEOUT: Duration = Duration::from_millis(300);

/// `127.0.0.1:<port>` accepts a TCP connection (a pool server and a relay both listen there).
async fn port_accepts_tcp(port: u16) -> bool {
    matches!(
        tokio::time::timeout(
            PORT_CONNECT_TIMEOUT,
            tokio::net::TcpStream::connect(("127.0.0.1", port))
        )
        .await,
        Ok(Ok(_))
    )
}

fn port_accepts_tcp_blocking(port: u16) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    std::net::TcpStream::connect_timeout(&addr, PORT_CONNECT_TIMEOUT).is_ok()
}

/// What is known about the local server of a pool, from the OS rather than its HTTP API: a relay
/// (`client` mode) forwards `/teamproxy/*` to the remote, so HTTP only answers "does the pool
/// answer", not "is a local server running".
#[derive(Debug, Clone)]
struct LocalServerProbe {
    /// `.server.json` whose process passed the shared identity check (token + `team` command).
    verified_state: Option<ServerStateFile>,
    /// The pool's local port accepts TCP connections.
    port_open: bool,
}

impl LocalServerProbe {
    /// A local server (pool or relay) is up and must be stopped/restarted for a mode change.
    fn running(&self) -> bool {
        self.verified_state.is_some() || self.port_open
    }

    /// SIGHUP target, same condition as the CLI: only the verified `.server.json` process, and
    /// only while its port is up (a process that is still starting or already draining is not
    /// signalled).
    fn sighup_target(&self) -> Option<u32> {
        if self.port_open {
            self.verified_state.as_ref().map(|s| s.pid)
        } else {
            None
        }
    }
}

async fn probe_local_server(config_path: &Path, port: u16) -> LocalServerProbe {
    let state = read_server_state(config_path);
    let verified_state = tokio::task::spawn_blocking(move || {
        state.filter(server_state_identity_verified)
    })
    .await
    .ok()
    .flatten();
    LocalServerProbe {
        verified_state,
        port_open: port_accepts_tcp(port).await,
    }
}

pub async fn server_stop(pool: PoolKind) -> Result<String, String> {
    tokio::task::spawn_blocking(move || stop_pool_server_blocking(pool))
        .await
        .map_err(|e| format!("서버 중지 작업 오류: {e}"))?
}

/// Stop everything that serves `pool` locally for this session: the OS service, a loaded legacy
/// (`com.hyeongsu.team*`) service (only `bootout` — its definition stays, so it starts again at
/// the next login; retiring it permanently is install's job), and the process recorded in
/// `.server.json` (verified by the shared token + `team` command-line rule).
fn stop_pool_server_blocking(pool: PoolKind) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    // Resolved before `.server.json` is cleared below.
    let port = load_config(&cfg_path)
        .ok()
        .flatten()
        .map(|c| pool_effective_port(&cfg_path, &c))
        .unwrap_or_else(|| pool.default_port());
    let label = ServiceConfig::default_label(pool.pool_key());
    let mut done: Vec<String> = Vec::new();

    if let Ok(st) = service_status(&label) {
        if st.installed && st.running {
            service_stop(&label).map_err(|e| format!("OS 서비스 중지 실패: {e}"))?;
            done.push("OS 서비스 중지".to_string());
        }
    }

    if legacy_stop_needed(&detect_legacy_services(pool.pool_key())) {
        let stopped = stop_legacy_services(pool.pool_key())
            .map_err(|e| format!("레거시 서비스 중지 실패: {e}"))?;
        if !stopped.is_empty() {
            let labels: Vec<&str> = stopped.iter().map(|l| l.label.as_str()).collect();
            done.push(format!("레거시 서비스 중지({}, 다음 로그인 때 다시 시작)", labels.join(", ")));
        }
    }

    if let Some(state) = read_server_state(&cfg_path) {
        let alive = state.pid > 0 && is_process_alive(state.pid);
        match server_process_identity(&state, alive) {
            Some(ident) => {
                if terminate_verified_process(&ident).map_err(|e| e.to_string())? {
                    done.push(format!("서버 PID {} 중지", state.pid));
                }
                clear_server_state(&cfg_path);
            }
            // The recorded process is gone: the state file is stale.
            None => clear_server_state(&cfg_path),
        }
    }

    if let Some(err) = stop_unowned_port_error(pool, !done.is_empty(), port, || {
        port_accepts_tcp_blocking(port)
    }) {
        return Err(err);
    }

    Ok(if done.is_empty() {
        format!("{} 실행 중인 서버가 없습니다.", pool_display_label(pool))
    } else {
        format!("{} 서버를 중지했습니다 ({}).", pool_display_label(pool), done.join(" · "))
    })
}

/// A legacy service needs a session stop when it is loaded or running.
fn legacy_stop_needed(legacy: &[LegacyService]) -> bool {
    legacy.iter().any(|l| l.loaded || l.running)
}

/// Same rule as the CLI: when nothing we own was stopped but the pool port is still served, the
/// server is unknown to us (no `.server.json`) — report it instead of claiming "no server".
fn stop_unowned_port_error(
    pool: PoolKind,
    stopped_anything: bool,
    port: u16,
    port_open: impl FnOnce() -> bool,
) -> Option<String> {
    (!stopped_anything && port_open()).then(|| {
        format!(
            "{} 포트 {port}에 서버가 떠 있지만 상태 파일(.server.json)이 없어 안전하게 중지할 수 없습니다. 해당 프로세스를 직접 종료하세요.",
            pool_display_label(pool)
        )
    })
}

/// How `restart` brings the pool server back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestartPlan {
    /// A legacy `com.hyeongsu.team*` service owns the server: `kickstart` it so it keeps running
    /// under its own (login-persistent) definition instead of being replaced by a daemon.
    Legacy,
    /// Stop whatever runs, wait for the port to close, start again.
    StopStart,
}

/// `server_pid`: the verified `.server.json` process, if any. A running legacy service owns the
/// server when its PID is that process (or either PID is unknown); a loaded but idle legacy
/// service owns the pool when no other server is recorded.
fn plan_restart(legacy: &[LegacyService], server_pid: Option<u32>) -> RestartPlan {
    let owns = legacy.iter().any(|l| match (l.running, l.pid, server_pid) {
        (true, Some(lp), Some(sp)) => lp == sp,
        (true, _, _) => true,
        (false, _, None) => l.loaded,
        (false, _, Some(_)) => false,
    });
    if owns {
        RestartPlan::Legacy
    } else {
        RestartPlan::StopStart
    }
}

/// Install with a service retires legacy services (permanently): they would fight the new
/// service for the same port. A links-only install leaves them alone.
fn legacy_retire_needed(register_service: bool, legacy: &[LegacyService]) -> bool {
    register_service && !legacy.is_empty()
}

/// Text every multicall name shares (`teamproxy`, `teamclaude`, `teamagy`, … → `team`), derived
/// from the pool CLI names so a server's command line is recognised whichever alias started it.
/// Same rule as the CLI's `multicall_command_needle`.
fn multicall_command_needle() -> String {
    let mut names = PoolKind::ALL
        .iter()
        .map(|p| p.cli_name())
        .chain(["teamproxy", "teamcursor"]);
    let first = names.next().unwrap_or_default();
    let common = names.fold(first.len(), |len, n| {
        first
            .bytes()
            .zip(n.bytes())
            .take(len)
            .take_while(|(a, b)| a == b)
            .count()
    });
    first[..common].to_string()
}

/// Identity a `.server.json` process must prove before it is signalled (stop or SIGHUP), the
/// rule shared with the CLI: a recorded start token must match the live one, and the command
/// line must always contain the multicall prefix. An old record without a token is accepted on
/// the command-line check alone. `None` when the process is gone (stale state file).
fn server_process_identity(state: &ServerStateFile, alive: bool) -> Option<ProcessIdentity> {
    alive.then(|| ProcessIdentity {
        pid: state.pid,
        start_token: state
            .start_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string),
        command_contains: Some(multicall_command_needle()),
    })
}

/// True when `.server.json` still describes a live teamproxy server process (same rule as stop).
fn server_state_identity_verified(state: &ServerStateFile) -> bool {
    state.pid > 0
        && server_process_identity(state, is_process_alive(state.pid))
            .is_some_and(|ident| process_identity_matches(&ident))
}

pub async fn server_restart(pool: PoolKind) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_config(&cfg_path)
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    // Resolve the bound port before stopping (`.server.json` is cleared by the stop).
    let port = pool_effective_port(&cfg_path, &cfg);
    let local = probe_local_server(&cfg_path, port).await;
    let server_pid = local.verified_state.as_ref().map(|s| s.pid);
    let legacy = tokio::task::spawn_blocking(move || detect_legacy_services(pool.pool_key()))
        .await
        .map_err(|e| format!("레거시 서비스 확인 작업 오류: {e}"))?;
    if plan_restart(&legacy, server_pid) == RestartPlan::Legacy {
        let restarted = tokio::task::spawn_blocking(move || restart_legacy_services(pool.pool_key()))
            .await
            .map_err(|e| format!("레거시 서비스 재시작 작업 오류: {e}"))?
            .map_err(|e| format!("레거시 서비스 재시작 실패: {e}"))?;
        wait_until_port_open(port, Duration::from_secs(6)).await?;
        let labels: Vec<&str> = restarted.iter().map(|l| l.label.as_str()).collect();
        return Ok(format!(
            "{} 레거시 서비스를 재시작했습니다 ({}, 포트 {port}).",
            pool_display_label(pool),
            labels.join(", ")
        ));
    }
    server_stop(pool).await?;
    wait_until_server_down(&cfg_path, port, Duration::from_secs(6)).await?;
    server_start(pool).await
}

/// Wait until no local server is left: neither a verified `.server.json` process nor an open
/// port. A draining (503) or key-mismatched (401) server still counts as running.
async fn wait_until_server_down(
    config_path: &Path,
    port: u16,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if !probe_local_server(config_path, port).await.running() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "포트 {port}의 서버가 {}초 안에 종료되지 않아 재시작을 중단했습니다.",
                timeout.as_secs()
            ));
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

// ── Helper: notify running server to sync from disk ──────────────────────

/// Make a running local server re-read its config (accounts, BYOK, remote, proxy key). The HTTP
/// `/teamclaude/accounts/sync` call is synchronous; when it is unavailable, `SIGHUP` to the
/// verified `.server.json` process whose port is up triggers the same `reload_from_disk`
/// (the CLI's condition, see [`LocalServerProbe::sighup_target`]).
async fn notify_running_server_sync(config_path: &Path, cfg: &TeamProxyConfig) -> bool {
    let port = pool_effective_port(config_path, cfg);
    if let Some(client) = local_http_client(1500) {
        let url = format!("http://127.0.0.1:{port}/teamclaude/accounts/sync");
        if matches!(
            apply_control_auth(client.post(&url), cfg.proxy.api_key.as_deref())
                .send()
                .await,
            Ok(r) if r.status().is_success()
        ) {
            return true;
        }
    }
    let Some(pid) = probe_local_server(config_path, port).await.sighup_target() else {
        return false;
    };
    tokio::task::spawn_blocking(move || send_sighup(pid).unwrap_or(false))
        .await
        .unwrap_or(false)
}

// ── Account Operations ───────────────────────────────────────────────────

pub async fn account_use(pool: PoolKind, n: usize, name: String) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_config(&cfg_path)
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let ep = resolve_pool_endpoint(&cfg_path, &cfg);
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

fn saved_suffix(synced: bool) -> &'static str {
    if synced {
        "설정 저장 · 실행 중 서버 반영"
    } else {
        "설정 저장됨"
    }
}

pub async fn account_use_auto(pool: PoolKind) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_config(&cfg_path)
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let ep = resolve_pool_endpoint(&cfg_path, &cfg);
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
    let ep = resolve_pool_endpoint(&cfg_path, &cfg);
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
    let synced = notify_running_server_sync(&cfg_path, &updated).await;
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
    let ep = resolve_pool_endpoint(&cfg_path, &cfg);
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
    let synced = notify_running_server_sync(&cfg_path, &updated).await;
    Ok(match priority {
        Some(v) => format!("계정 \"{name}\" 우선순위를 #{v}로 바꿨습니다 ({}).", saved_suffix(synced)),
        None => format!("계정 \"{name}\" 우선순위를 해제했습니다 ({}).", saved_suffix(synced)),
    })
}

pub async fn account_remove(pool: PoolKind, n: usize, name: String) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_config(&cfg_path)
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let ep = resolve_pool_endpoint(&cfg_path, &cfg);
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
    let synced = notify_running_server_sync(&cfg_path, &updated).await;
    Ok(format!("계정 \"{name}\"을 제거했습니다 ({}).", saved_suffix(synced)))
}

pub async fn reload_pool(pool: PoolKind) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_config(&cfg_path)
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let ep = resolve_pool_endpoint(&cfg_path, &cfg);
    let client = local_http_client(8000).ok_or_else(|| "HTTP 클라이언트 생성 실패".to_string())?;
    let resp = apply_control_auth(
        client.post(format!("{}/teamproxy/reload", ep.base_url)),
        ep.api_key.as_deref(),
    )
    .send()
    .await;
    match resp {
        Ok(r) if r.status().is_success() => Ok("사용량·쿼터를 새로고침했습니다.".to_string()),
        Ok(r) if r.status().as_u16() == 409 => {
            if !ep.is_remote {
                let _ = notify_running_server_sync(&cfg_path, &cfg).await;
            }
            Ok("설정 동기화를 완료했습니다 (첫 요청 이후 쿼터 워밍업이 활성화됩니다).".to_string())
        }
        _ => Ok("오프라인 설정에서 상태를 다시 읽었습니다.".to_string()),
    }
}

// ── Shared BYOK Operations (All 6 Pools Unified) ─────────────────────────

pub async fn shared_byok_rotate() -> Result<SharedByokViewState, String> {
    let cfg = rotate_shared_byok_key(&get_shared_byok_path())
        .map_err(|e| format!("전 풀 공통 BYOK 마스터 키 재발급 실패: {e}"))?;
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
        set_shared_byok_basic_auth(&get_shared_byok_path(), &user_owned, &password)
    })
    .await
    .map_err(|e| format!("Basic Auth 설정 작업 오류: {e}"))?
    .map_err(|e| format!("Basic Auth 설정 저장 실패: {e}"))?;
    Ok(shared_byok_view_from_config(&cfg))
}

pub async fn shared_byok_clear_auth() -> Result<SharedByokViewState, String> {
    let cfg = clear_shared_byok_basic_auth(&get_shared_byok_path())
        .map_err(|e| format!("Basic Auth 해제 실패: {e}"))?;
    Ok(shared_byok_view_from_config(&cfg))
}

// ── BYOK Operations (One-click Auto Fixed Key) ───────────────────────────

pub async fn byok_enable_auto(pool: PoolKind) -> Result<ByokActionOutcome, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_or_create_config(&cfg_path, pool).map_err(|e| e.to_string())?;
    let port = pool_effective_port(&cfg_path, &cfg);
    let endpoint = pool_endpoint_for_port(&cfg, port);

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
                    message: msg.to_string(),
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
        outcome_opt = Some(enable_byok(c));
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let _ = notify_running_server_sync(&cfg_path, &updated).await;
    let res = outcome_opt.ok_or_else(|| "BYOK 설정 갱신 결과를 받지 못했습니다.".to_string())?;
    let msg = if res.generated {
        "새 고정 API 키를 자동 생성해 저장하고 BYOK를 켰습니다."
    } else {
        "보존된 고정 API 키로 BYOK를 켰습니다."
    };
    Ok(ByokActionOutcome {
        enabled: true,
        generated: res.generated,
        api_key: res.api_key,
        base_url: res.base_url,
        message: msg.to_string(),
    })
}

pub async fn byok_disable_keep_key(pool: PoolKind) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_or_create_config(&cfg_path, pool).map_err(|e| e.to_string())?;
    let endpoint = resolve_pool_endpoint(&cfg_path, &cfg);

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
    let _ = notify_running_server_sync(&cfg_path, &updated).await;
    Ok("BYOK를 껐습니다 (기존 고정키는 보존됩니다).".to_string())
}

pub async fn byok_rotate(pool: PoolKind) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let cfg = load_or_create_config(&cfg_path, pool).map_err(|e| e.to_string())?;
    let endpoint = resolve_pool_endpoint(&cfg_path, &cfg);

    if let Some(client) = local_http_client(if endpoint.is_remote { 6000 } else { 2500 }) {
        if let Ok(resp) = apply_control_auth(
            client.post(format!("{}/teamproxy/byok/rotate", endpoint.base_url)),
            endpoint.api_key.as_deref(),
        )
        .send()
        .await
        {
            if resp.status().is_success() {
                return Ok(if endpoint.is_remote {
                    "원격 서버의 BYOK 고정 API 키를 재발급했습니다.".to_string()
                } else {
                    "새 고정 API 키로 재발급하고 실행 중 서버에 즉시 반영했습니다.".to_string()
                });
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
    let synced = notify_running_server_sync(&cfg_path, &updated).await;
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
    let endpoint = resolve_pool_endpoint(&cfg_path, &existing_cfg);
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
    let synced = notify_running_server_sync(&cfg_path, &updated).await;
    let applied = if synced { " (실행 중 서버 즉시 반영)" } else { "" };
    Ok(if allow {
        format!("로컬(127.0.0.1) 무키 접속을 허용했습니다{applied}.")
    } else {
        format!("로컬 접속에도 고정 API 키 검증을 적용합니다{applied}.")
    })
}

// ── Remote Tailscale Operations ──────────────────────────────────────────

pub async fn remote_set_enabled(pool: PoolKind, enable: bool) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let current = load_or_create_config(&cfg_path, pool).map_err(|e| e.to_string())?;
    let remote_port = current
        .remote
        .as_ref()
        .and_then(|r| r.port)
        .unwrap_or_else(|| pool.default_remote_port());
    let local_port = current.effective_port();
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

    // Turning on: Tailscale must accept the route before the config claims remote access is on.
    if enable {
        run_tailscale(&serve_args).await?;
    }
    let updated = atomic_config_update(&cfg_path, pool, |cfg| {
        let rem = cfg.remote.get_or_insert_with(RemoteConfig::default);
        rem.enabled = enable;
        if enable && rem.token.as_deref().unwrap_or("").is_empty() {
            rem.token = Some(new_remote_token());
        }
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let _ = notify_running_server_sync(&cfg_path, &updated).await;
    // Turning off: the config is off first (the server stops accepting remote calls), then the
    // Tailscale route is removed; a failure there is reported rather than hidden.
    if !enable {
        run_tailscale(&serve_args).await.map_err(|e| {
            format!("원격 접속 설정은 껐지만 Tailscale 경로 해제에 실패했습니다: {e}")
        })?;
    }
    Ok(if enable {
        format!("Tailscale 원격 접속(HTTPS {remote_port} → 127.0.0.1:{local_port})을 켰습니다.")
    } else {
        "Tailscale 원격 접속을 껐습니다.".to_string()
    })
}

/// Run `tailscale <args>` off the UI thread and turn a spawn failure or non-zero exit into an error.
async fn run_tailscale(args: &[String]) -> Result<(), String> {
    let args = args.to_vec();
    let ts = default_tailscale_bin();
    let ts_for_task = ts.clone();
    let output = tokio::task::spawn_blocking(move || {
        let mut cmd = Command::new(&ts_for_task);
        teamproxy_platform::configure_hidden_command(&mut cmd);
        cmd.args(&args).stdin(Stdio::null()).output()
    })
    .await
    .map_err(|e| format!("tailscale 실행 작업 오류: {e}"))?
    .map_err(|e| format!("tailscale 실행 실패({}): {e}", ts.display()))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = [stderr.trim(), stdout.trim()]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or("출력 없음");
    Err(format!("tailscale serve 실패 ({}): {detail}", output.status))
}

pub async fn remote_rotate_token(pool: PoolKind) -> Result<String, String> {
    let cfg_path = get_config_path(Some(pool));
    let updated = atomic_config_update(&cfg_path, pool, |cfg| {
        let rem = cfg.remote.get_or_insert_with(RemoteConfig::default);
        rem.token = Some(new_remote_token());
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let _ = notify_running_server_sync(&cfg_path, &updated).await;
    Ok("원격 접속 토큰을 새로 발급했습니다.".to_string())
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
    let cli_bin = find_teamproxy_cli_bin()
        .ok_or_else(|| "teamproxy CLI 바이너리를 찾을 수 없습니다.".to_string())?;
    tokio::task::spawn_blocking(move || install_cli_and_services_blocking(&cli_bin, register_service))
        .await
        .map_err(|e| format!("설치 작업 오류: {e}"))?
}

fn install_cli_and_services_blocking(cli_bin: &Path, register_service: bool) -> Result<String, String> {
    let bin_dir = default_bin_dir();
    let cfg_dir = default_config_dir();
    let mut retired_labels: Vec<String> = Vec::new();

    for pool in PoolKind::ALL {
        create_multicall_link(cli_bin, &bin_dir, pool.cli_name())
            .map_err(|e| format!("심볼릭 링크 생성 실패({}): {e}", pool.cli_name()))?;
        if pool == PoolKind::Cursor {
            let _ = create_multicall_link(cli_bin, &bin_dir, "teamcursor");
        }
        let cfg_path = pool_config_path(&cfg_dir, pool);
        // Same rule as `teamproxy install`: only a registered server needs a config before login.
        // Locked read-modify-write, and a remote-client config never gets `allowNoAccounts`.
        if register_service && !cfg_path.exists() {
            atomic_config_update(&cfg_path, pool, |c| {
                if needs_allow_no_accounts(c) {
                    c.proxy.allow_no_accounts = Some(true);
                }
                Ok(())
            })
            .map_err(|e| format!("기본 설정 생성 실패({}): {e}", cfg_path.display()))?;
        }
        if register_service {
            // A legacy `com.hyeongsu.team*` service serves the same port; registering the new
            // service next to it would leave two daemons fighting, so it is retired first.
            if legacy_retire_needed(register_service, &detect_legacy_services(pool.pool_key())) {
                let retired = retire_legacy_services(pool.pool_key()).map_err(|e| {
                    format!("{} 레거시 서비스 정리 실패: {e}", pool_display_label(pool))
                })?;
                retired_labels.extend(retired.into_iter().map(|l| l.label));
            }
            let label = ServiceConfig::default_label(pool.pool_key());
            let svc_cfg = ServiceConfig {
                pool: pool.pool_key().to_string(),
                label,
                program: cli_bin.to_path_buf(),
                args: vec![
                    pool.as_provider_str().to_string(),
                    "server".to_string(),
                    "--config".to_string(),
                    cfg_path.to_string_lossy().to_string(),
                ],
                env: vec![
                    (
                        "TEAMCLAUDE_CONFIG".to_string(),
                        cfg_path.to_string_lossy().to_string(),
                    ),
                    (
                        "TEAMCLAUDE_PROVIDER".to_string(),
                        pool.as_provider_str().to_string(),
                    ),
                ],
                log_path: default_log_dir().join(format!("{}.log", pool.pool_key())),
            };
            service_install(&svc_cfg)
                .map_err(|e| format!("{} 자동 시작 서비스 등록 실패: {e}", pool_display_label(pool)))?;
        }
    }
    let pool_count = PoolKind::ALL.len();
    let retired_note = if retired_labels.is_empty() {
        String::new()
    } else {
        format!(" · 레거시 서비스 정리(백업): {}", retired_labels.join(", "))
    };
    Ok(if register_service {
        format!(
            "{pool_count}개 풀 CLI 명령({}) 및 OS 자동 시작 서비스 설치를 완료했습니다{retired_note}.",
            bin_dir.display()
        )
    } else {
        format!(
            "{pool_count}개 풀 CLI 명령 링크를 {}에 설치했습니다.",
            bin_dir.display()
        )
    })
}

pub async fn uninstall_cli_and_services(purge: bool) -> Result<String, String> {
    let bin_dir = default_bin_dir();
    let cfg_dir = default_config_dir();
    for pool in PoolKind::ALL {
        let label = ServiceConfig::default_label(pool.pool_key());
        let _ = service_stop(&label);
        let _ = service_uninstall(&label);
        let _ = remove_multicall_link(&bin_dir, pool.cli_name());
        if pool == PoolKind::Cursor {
            let _ = remove_multicall_link(&bin_dir, "teamcursor");
        }
        if purge {
            let cfg_path = pool_config_path(&cfg_dir, pool);
            let _ = std::fs::remove_file(&cfg_path);
            let _ = std::fs::remove_file(get_server_state_path(&cfg_path));
            let _ = std::fs::remove_file(get_quota_cache_path(&cfg_path));
        }
    }
    Ok(if purge {
        "CLI 심볼릭 링크와 OS 자동 시작 서비스를 제거하고, 풀 설정·상태·쿼터 캐시 파일도 삭제했습니다."
            .to_string()
    } else {
        "CLI 심볼릭 링크와 OS 자동 시작 서비스를 제거했습니다 (계정 설정 파일은 유지됩니다).".to_string()
    })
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

/// Removes a private temp directory on every exit path, including task cancellation.
struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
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

    let import_input: OAuthImportInput = match pool {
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
            let _ = tx.send(LoginStreamEvent::Status("계정 프로필을 조회하는 중...".to_string()));
            let profile = fetch_profile(&tokens.access_token, None).await;
            OAuthImportInput {
                preferred_name: clean_name,
                provider: PoolKind::Anthropic,
                source: "login".to_string(),
                account_uuid: profile.account_uuid,
                account_id: None,
                email: profile.email,
                team_id: None,
                plan_type: if profile.has_claude_max == Some(true) {
                    Some("max".to_string())
                } else if profile.has_claude_pro == Some(true) {
                    Some("pro".to_string())
                } else {
                    None
                },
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
                source: "login".to_string(),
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
            let ca = load_agy_code_assist(&creds.access_token, &cfg.effective_upstream(), None)
                .await
                .ok();
            let _ = atomic_config_update(&cfg_path, pool, |c| {
                c.agy_oauth_client_id = Some(resolved.client_id.clone());
                c.agy_oauth_client_secret = Some(resolved.client_secret.clone());
                Ok(())
            });
            OAuthImportInput {
                preferred_name: clean_name,
                provider: PoolKind::Agy,
                source: "login".to_string(),
                account_uuid: Some(creds.account_uuid),
                account_id: None,
                email: creds.email,
                team_id: None,
                plan_type: ca.as_ref().and_then(|x| x.tier_id.clone()),
                tier_id: ca.as_ref().and_then(|x| x.tier_id.clone()),
                project_id: ca.as_ref().and_then(|x| x.project_id.clone()),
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
            let user = fetch_grok_user(
                &creds.access_token,
                &cfg.effective_upstream(),
                cfg.grok_client_version.as_deref(),
            )
            .await
            .ok();
            OAuthImportInput {
                preferred_name: clean_name,
                provider: PoolKind::Grok,
                source: "login".to_string(),
                account_uuid: user.as_ref().and_then(|u| u.user_id.clone()).or(creds.account_uuid),
                account_id: None,
                email: user.as_ref().and_then(|u| u.email.clone()).or(creds.email),
                team_id: user.as_ref().and_then(|u| u.team_id.clone()).or(creds.team_id),
                plan_type: user.as_ref().and_then(|u| u.tier.clone()),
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
            let me = fetch_cursor_me(&creds.access_token, &cfg.effective_upstream())
                .await
                .ok();
            OAuthImportInput {
                preferred_name: clean_name,
                provider: PoolKind::Cursor,
                source: "login".to_string(),
                account_uuid: me.as_ref().and_then(|m| m.user_id.clone()).or(creds.account_uuid),
                account_id: None,
                email: me.as_ref().and_then(|m| m.email.clone()),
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

    let mut saved_name = String::new();
    let mut old_codex_rt: Option<String> = None;
    let updated_cfg = atomic_config_update(&cfg_path, pool, |c| {
        let (name, prev_rt) =
            apply_oauth_import(&mut c.accounts, import_input.clone(), reauth_target.as_deref())?;
        saved_name = name;
        old_codex_rt = prev_rt;
        Ok(())
    })
    .map_err(|e| e.to_string())?;

    if pool == PoolKind::Codex {
        if let Some(prev_rt) = old_codex_rt {
            if Some(prev_rt.as_str()) != import_input.refresh_token.as_deref() {
                let _ = revoke_codex_refresh_token(&prev_rt, updated_cfg.codex_revoke_url.as_deref())
                    .await;
            }
        }
    }

    let synced = notify_running_server_sync(&cfg_path, &updated_cfg).await;
    Ok(if synced {
        format!("계정 \"{saved_name}\"을 저장하고 실행 중 서버에 즉시 반영했습니다.")
    } else {
        format!("계정 \"{saved_name}\"을 저장했습니다.")
    })
}

async fn run_codex_cli_login(
    device_auth: bool,
    tx: &mpsc::UnboundedSender<LoginStreamEvent>,
) -> Result<teamproxy_core::providers::codex::CodexCredentials, String> {
    let codex_bin = resolve_codex_cli_bin();
    let tmp_dir = std::env::temp_dir().join(format!(
        "teamcodex-gui-login-{}-{}",
        std::process::id(),
        now_ms()
    ));
    std::fs::create_dir_all(&tmp_dir).map_err(|e| e.to_string())?;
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
/// Returns the saved account name and the replaced refresh token (for Codex revocation).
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
    let planned = plan_oauth_import(accounts, input);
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

/// Same rule as CLI `reauth`: when the target has a UUID the new login's UUID must equal it;
/// only a target without UUID is matched by email (or by its name when it never stored one).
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
    let non_empty = |v: Option<&str>| v.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let mismatch = || anyhow!("로그인한 계정이 재인증 대상 \"{target}\"과 일치하지 않아 저장하지 않았습니다.");
    // CLI rule: a target with a UUID is matched by UUID only — a login without (or with another)
    // UUID never passes on email.
    if let Some(want) = non_empty(acct.account_uuid.as_deref()) {
        return if non_empty(input.account_uuid.as_deref()).as_deref() == Some(want.as_str()) {
            Ok(())
        } else {
            Err(mismatch())
        };
    }
    let want_email = non_empty(acct.email.as_deref()).unwrap_or_else(|| acct.name.trim().to_string());
    match non_empty(input.email.as_deref()) {
        Some(got) if got.eq_ignore_ascii_case(&want_email) => Ok(()),
        Some(_) => Err(mismatch()),
        None => Err(anyhow!(
            "로그인한 계정의 신원(UUID·이메일)을 확인할 수 없어 \"{target}\" 재인증을 중단했습니다."
        )),
    }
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

fn extract_https_url(line: &str) -> Option<String> {
    for tok in line.split_whitespace() {
        let cleaned = tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '"' | '\'' | ','));
        if cleaned.starts_with("https://") || cleaned.starts_with("http://localhost") {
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
            let src = file.as_deref().unwrap_or("~/.claude/.credentials.json");
            let creds = import_claude_credentials(src).map_err(|e| e.to_string())?;
            let profile = fetch_profile(&creds.access_token, None).await;
            OAuthImportInput {
                preferred_name: clean_name,
                provider: PoolKind::Anthropic,
                source: "import".to_string(),
                account_uuid: profile.account_uuid,
                account_id: None,
                email: profile.email,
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
                source: "import".to_string(),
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
                source: "import".to_string(),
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
                source: "import".to_string(),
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
                source: "import".to_string(),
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

    let synced = notify_running_server_sync(&cfg_path, &updated).await;
    Ok(if synced {
        format!("기존 CLI 계정 \"{saved_name}\"을 가져와 서버에 즉시 반영했습니다.")
    } else {
        format!("기존 CLI 계정 \"{saved_name}\"을 가져왔습니다.")
    })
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
    let synced = notify_running_server_sync(&cfg_path, &updated).await;
    Ok(if synced {
        format!("API 키 계정 \"{name}\"을 추가하고 실행 중 서버에 반영했습니다.")
    } else {
        format!("API 키 계정 \"{name}\"을 추가했습니다.")
    })
}

pub fn default_import_hint(pool: PoolKind) -> &'static str {
    match pool {
        PoolKind::Anthropic => "~/.claude/.credentials.json",
        PoolKind::Codex => "~/.codex/auth.json",
        PoolKind::Agy => "시스템 키체인(Antigravity) 또는 JSON 파일",
        PoolKind::Grok => "~/.grok/auth.json",
        PoolKind::Cursor => "시스템 키체인(Cursor) 또는 auth.json",
        PoolKind::Gateway => "게이트웨이 풀은 프리셋 + API 키로 직접 추가합니다",
    }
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
        // Usable accounts first (sorted by soonest reset time), unusable accounts below.
        assert_eq!(cards[0].name, "lt-1 [cine]");
        assert_eq!(cards[0].status_label, "수동");
        assert!(cards[0].gauges[1].reset_text.contains("2일"));
        assert_eq!(cards[1].name, "lt-2 [kimron]");
        assert_eq!(cards[1].status_label, "한도");
        assert!(cards[1].gauges[1].reset_text.contains("2시간"));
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
        let ep = resolve_pool_endpoint(Path::new("/tmp/nonexistent-tp.json"), &cfg);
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

    #[test]
    fn stop_identity_uses_start_token_not_command_name() {
        let state = |token: Option<&str>| ServerStateFile {
            pid: 4242,
            port: 3457,
            provider: "codex".to_string(),
            started_at: "2026-12-10T00:00:00Z".to_string(),
            start_token: token.map(str::to_string),
            lifecycle_id: None,
            config_path: None,
        };
        // Every multicall alias shares the `team` prefix, which is what the command line must hold.
        assert_eq!(multicall_command_needle(), "team");
        for alias in PoolKind::ALL.iter().map(|p| p.cli_name()).chain(["teamproxy", "teamcursor"]) {
            assert!(alias.contains(&multicall_command_needle()), "{alias}");
        }
        // Recorded token -> must match, plus the command-line check (CLI rule).
        let ident = server_process_identity(&state(Some("tok-1")), true).unwrap();
        assert_eq!(ident.pid, 4242);
        assert_eq!(ident.start_token.as_deref(), Some("tok-1"));
        assert_eq!(ident.command_contains.as_deref(), Some("team"));
        // Old record without a token: not refused, verified by the command line alone.
        let legacy = server_process_identity(&state(None), true).unwrap();
        assert_eq!(legacy.start_token, None);
        assert_eq!(legacy.command_contains.as_deref(), Some("team"));
        assert_eq!(server_process_identity(&state(Some("  ")), true).unwrap().start_token, None);
        // Dead process -> stale state, nothing to signal.
        assert!(server_process_identity(&state(None), false).is_none());

        // SIGHUP fallback uses the same rule. This test binary (`teamproxy_gui-…`) carries the
        // `team` prefix, so a tokenless record of it verifies; a wrong token never does.
        let own = std::process::id();
        let mut me = state(None);
        me.pid = own;
        assert!(server_state_identity_verified(&me));
        me.start_token = Some("definitely-not-the-token".to_string());
        assert!(!server_state_identity_verified(&me));
        if let Some(tok) = teamproxy_platform::process_start_token(own) {
            me.start_token = Some(tok);
            assert!(server_state_identity_verified(&me));
        }
        // A live process whose command line lacks the prefix is never signalled.
        let foreign = ProcessIdentity {
            pid: own,
            start_token: None,
            command_contains: Some("definitely-not-in-this-command-line".to_string()),
        };
        assert!(!process_identity_matches(&foreign));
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
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        drop(closed);
        assert_eq!(
            post_account_action(&local(closed_port), "/teamproxy/accounts/1/enable", json!({}), "x").await,
            Ok(false)
        );

        assert!(describe_control_error(409, &json!({"error":"account_unusable","reason":"limit"})).contains("limit"));
        assert_eq!(describe_control_error(502, &Value::Null), "HTTP 502");
    }

    #[tokio::test]
    async fn restart_waits_until_the_old_server_port_is_closed() {
        let no_state = unique_temp_dir("wait-down").join("teamclaude.json");
        // A draining/unauthorized server (non-2xx) is still running: HTTP failure ≠ down.
        let (port, handle) = spawn_fixed_http("503 Service Unavailable", r#"{"error":"draining"}"#).await;
        let err = wait_until_server_down(&no_state, port, Duration::from_millis(400))
            .await
            .unwrap_err();
        assert!(err.contains("재시작을 중단"), "{err}");
        handle.abort();
        let _ = handle.await;
        assert!(wait_until_server_down(&no_state, port, Duration::from_secs(2)).await.is_ok());
        if let Some(dir) = no_state.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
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
    fn sighup_fallback_only_for_a_verified_process_with_its_port_up() {
        let state = ServerStateFile {
            pid: 4242,
            port: 3456,
            provider: "claude".to_string(),
            started_at: "2026-12-10T00:00:00Z".to_string(),
            start_token: Some("tok".to_string()),
            lifecycle_id: None,
            config_path: None,
        };
        let probe = |verified: bool, port_open: bool| LocalServerProbe {
            verified_state: verified.then(|| state.clone()),
            port_open,
        };
        assert_eq!(probe(true, true).sighup_target(), Some(4242));
        assert_eq!(probe(true, false).sighup_target(), None);
        assert_eq!(probe(false, true).sighup_target(), None);
        assert_eq!(probe(false, false).sighup_target(), None);
        assert!(probe(true, false).running());
        assert!(probe(false, true).running());
        assert!(!probe(false, false).running());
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
        assert!(
            tokio::time::timeout(Duration::from_secs(2), alive_rx).await.is_ok(),
            "login task still alive after the stream was dropped"
        );
        assert!(!dir.exists(), "temp dir left behind: {}", dir.display());

        // TempDirGuard also cleans up on a normal exit path.
        let dir2 = unique_temp_dir("login-tmp-normal");
        drop(TempDirGuard(dir2.clone()));
        assert!(!dir2.exists());
    }

    #[test]
    fn legacy_services_are_stopped_on_stop_kickstarted_on_restart_retired_only_on_install() {
        let svc = |running: bool, loaded: bool, pid: Option<u32>| LegacyService {
            label: "com.hyeongsu.teamclaude".to_string(),
            path: Some(PathBuf::from("/tmp/com.hyeongsu.teamclaude.plist")),
            loaded,
            running,
            pid,
        };
        // Install: retire only when registering the new service and a legacy one exists.
        assert!(legacy_retire_needed(true, &[svc(false, false, None)]));
        assert!(!legacy_retire_needed(false, &[svc(true, true, Some(1))]));
        assert!(!legacy_retire_needed(true, &[]));

        // Stop: a loaded/running legacy service gets a session stop (never retired by stop).
        assert!(legacy_stop_needed(&[svc(true, true, Some(7))]));
        assert!(legacy_stop_needed(&[svc(false, true, None)]));
        assert!(!legacy_stop_needed(&[svc(false, false, None)]));
        assert!(!legacy_stop_needed(&[]));

        // Restart: the legacy service is kickstarted when it owns the pool server.
        assert_eq!(plan_restart(&[svc(true, true, Some(7))], Some(7)), RestartPlan::Legacy);
        assert_eq!(plan_restart(&[svc(true, true, Some(7))], None), RestartPlan::Legacy);
        assert_eq!(plan_restart(&[svc(true, true, None)], Some(9)), RestartPlan::Legacy);
        assert_eq!(plan_restart(&[svc(false, true, None)], None), RestartPlan::Legacy);
        assert_eq!(plan_restart(&[svc(true, true, Some(7))], Some(9)), RestartPlan::StopStart);
        assert_eq!(plan_restart(&[svc(false, true, None)], Some(9)), RestartPlan::StopStart);
        assert_eq!(plan_restart(&[svc(false, false, None)], None), RestartPlan::StopStart);
        assert_eq!(plan_restart(&[], Some(9)), RestartPlan::StopStart);
    }

    #[test]
    fn stop_reports_a_served_port_without_state_file() {
        let err = stop_unowned_port_error(PoolKind::Codex, false, 3457, || true).unwrap();
        assert!(err.contains("3457") && err.contains(".server.json"), "{err}");
        assert!(stop_unowned_port_error(PoolKind::Codex, false, 3457, || false).is_none());
        // Something we own was stopped: the port may still be closing -> no error, no probe.
        assert!(stop_unowned_port_error(PoolKind::Codex, true, 3457, || {
            panic!("port must not be probed after a stop")
        })
        .is_none());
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
    fn always_on_follows_os_autostart_and_allow_no_accounts_skips_remote_clients() {
        let stored_on = GuiPreferences { always_on: true };
        assert!(!sync_preferences_with_os(stored_on, false).always_on);
        let stored_off = GuiPreferences { always_on: false };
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
            gauges: Vec::new(),
            weekly_reset_ms: None,
            session_reset_ms: None,
            reset_credits: None,
            gateway_preset: None,
            base_url: None,
            default_model: None,
            can_reauth: false,
        };
        let existing = vec![card("openrouter-1"), card("openrouter-3")];
        assert_eq!(suggest_account_name_with_prefix("openrouter", &existing), "openrouter-2");
        assert_eq!(suggest_account_name_with_prefix("custom", &existing), "custom-1");
        assert_eq!(suggest_next_account_name(PoolKind::Anthropic, &[]), "claude-1");
    }
}
