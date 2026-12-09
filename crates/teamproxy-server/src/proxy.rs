//! Async HTTP/1.1 + Cursor h2c proxy server built on `tokio` + `hyper` 1.x + pure-Rust TLS.
//!
//! Enforces:
//! - origin-form target check (400)
//! - localhost vs remote API key & Tailscale serve fences
//! - BYOK surface (`/byok/v1/...`) with auto-key generation + structural isolation
//! - `/v1/oauth/token` untouched raw relay
//! - non-idempotent POST no-replay rule (`replaySafe`)
//! - deferred-header `SseFramer` + synthetic `overloaded_error` recovery
//! - 429 exhaustion vs non-exhaustion classification + fleet fail-fast + Codex-native 429 + reset credits
//! - 401 evidence rule + circuit breaker
//! - local/remote/GUI control APIs (`/teamclaude/*`, `/teamproxy/*`, `/teamproxy/byok/*`)
//! - graceful drain & `.server.json` lifecycle management.

use crate::cursor_h2::{
    handle_cursor_openai_http, is_h2_preface_head, serve_cursor_h2_connection, CursorH2Context,
    PrefixedStream,
};
use crate::remote::{
    apply_account_action_to_config, build_teamproxy_status, is_cross_site, is_loopback_host,
    is_loopback_ip, is_serve_request, parse_priority, presented_keys, remote_verdict,
    strip_serve_headers, tied_with, RemoteVerdict, HUD_HTML,
};
use crate::warmup::WarmupController;
use anyhow::{anyhow, Result};
use bytes::Bytes;
use chrono::Utc;
use futures_util::StreamExt;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use teamproxy_core::account_manager::{
    AccountManager, TokenRefreshEvent, ANTHROPIC_MODEL_NOT_FOUND_TTL_MS,
    CODEX_MODEL_UNSUPPORTED_TTL_MS,
};
use teamproxy_core::byok::{
    admit_byok, apply_byok_request, clear_shared_byok_basic_auth, constant_time_key_matches,
    disable_byok, enable_byok, ensure_shared_byok_config, format_byok_base_url,
    is_allowed_byok_upstream_path, match_byok_surface, normalize_byok_config_with_shared,
    normalize_prefix, rotate_byok_key, rotate_shared_byok_key, scrub_byok_headers_only,
    set_shared_byok_basic_auth, set_shared_byok_enabled, should_auto_fill_byok_key,
    verify_byok_request_auth, NormalizedByokConfig, SharedByokConfig, CLIENT_CREDENTIAL_PATHS,
    DEFAULT_BYOK_PREFIX, PREFLIGHT_HEADERS,
};
use teamproxy_core::codex_reset_credits::{
    classify_reset_credit_outcome, consume_codex_reset_credit, CodexResetCreditsConfig,
    ResetCreditOutcomeKind,
};
use teamproxy_core::config::{
    apply_oauth_tokens, atomic_config_update, clear_server_state, find_account_index_by_identity,
    get_quota_cache_path, load_config, now_ms, parse_json_text, persist_refreshed_tokens,
    redact_log_line, stored_oauth_tokens, write_server_state, PersistedTokens, PoolKind,
    ServerStateFile, TeamProxyConfig,
};
use teamproxy_core::metrics::HostTracker;
use teamproxy_core::providers::agy::{
    agy_affinity_key, agy_auth_error_body, agy_exhausted_body, agy_model_group, classify_agy_429,
    is_agy_fetch_models_path, is_agy_inference_path, rewrite_agy_project, AgyModelCatalog,
    AGY_DEFAULT_USER_AGENT, AGY_EXHAUSTED_FALLBACK_MS, AGY_MODEL_CATALOG_TTL_MS,
};
use teamproxy_core::providers::gateway::{
    is_openrouter_target, join_gateway_upstream_url, resolve_account_base_url,
    DEFAULT_OPENROUTER_REFERER, DEFAULT_OPENROUTER_TITLE,
};
use teamproxy_core::providers::anthropic::{is_anthropic_model_not_found, model_quota_label};
use teamproxy_core::providers::codex::{codex_usage_limit_body, is_codex_overload_code};
use teamproxy_core::providers::cursor::{
    is_cursor_agent_path, is_cursor_lane_path, is_cursor_openai_path, CURSOR_DEFAULT_AGENT_UPSTREAM,
};
use teamproxy_core::providers::grok::{
    grok_affinity_key, grok_exhausted_body, is_grok_inference_path, rewrite_grok_identity_headers,
    GROK_DEFAULT_CLIENT_VERSION, GROK_EXHAUSTED_FALLBACK_MS,
};
use teamproxy_core::sse::{is_event_stream, sse_error_event, SseFramer};
use teamproxy_core::tls::build_http_client;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};
use url::Url;
use uuid::Uuid;

pub const TEAMPROXY_VERSION: &str = env!("CARGO_PKG_VERSION");

type BoxBody = http_body_util::combinators::BoxBody<Bytes, Infallible>;

fn full_body(bytes: impl Into<Bytes>) -> BoxBody {
    Full::new(bytes.into()).boxed()
}

/// Normalize pool-specific local control prefixes (`/teamclaude/*`, `/teamcodex/*`,
/// `/teamagy/*`, `/teamgrok/*`, `/teamcursor/*`, `/teambuild/*`, `/teamgateway/*`)
/// onto `/teamclaude/*` so local apps (including Suya AI Studio) can query any pool's
/// status/control surface without leaking to upstream.
fn normalize_local_control_path(path: &str) -> Option<String> {
    for prefix in [
        "/teamclaude/",
        "/teamcodex/",
        "/teamagy/",
        "/teamgrok/",
        "/teamcursor/",
        "/teambuild/",
        "/teamgateway/",
    ] {
        if let Some(rest) = path.strip_prefix(prefix) {
            return Some(format!("/teamclaude/{rest}"));
        }
    }
    None
}

fn json_response(status: StatusCode, body: Value) -> Response<BoxBody> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("x-teamproxy-remote", "1")
        .body(full_body(body.to_string()))
        .unwrap()
}

fn json_response_with_retry(status: StatusCode, body: Value, retry_after_secs: u64) -> Response<BoxBody> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("retry-after", retry_after_secs.to_string())
        .header("x-teamproxy-remote", "1")
        .body(full_body(body.to_string()))
        .unwrap()
}

/// Strict origin-form target check: must start with `/` and NOT `//`.
pub fn is_origin_form_target(target: &str) -> bool {
    target.starts_with('/') && !target.starts_with("//")
}

fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "host"
            | "connection"
            | "keep-alive"
            | "transfer-encoding"
            | "te"
            | "trailer"
            | "upgrade"
            | "proxy-connection"
            | "proxy-authorization"
            | "proxy-authenticate"
    )
}

fn parse_retry_after_secs(headers: &HeaderMap, default_secs: u64, max_secs: u64) -> u64 {
    let raw = headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    if let Some(s) = raw {
        if let Ok(n) = s.parse::<u64>() {
            return n.clamp(1, max_secs);
        }
    }
    default_secs.clamp(1, max_secs)
}

#[derive(Default)]
struct ByokStats {
    inflight: AtomicUsize,
    admitted: AtomicUsize,
    rejected: AtomicUsize,
    injected: AtomicUsize,
}

impl ByokStats {
    fn snapshot(&self, cfg: &NormalizedByokConfig, port: u16) -> Value {
        if !cfg.enabled {
            return Value::Null;
        }
        json!({
            "enabled": true,
            "prefix": cfg.prefix,
            "baseUrl": format_byok_base_url(port, &cfg.prefix),
            "sharedEnabled": cfg.shared_enabled,
            "hasSharedKey": !cfg.shared_api_key.is_empty(),
            "basicAuthEnabled": cfg.basic_auth_enabled,
            "username": if cfg.basic_auth_enabled { cfg.username.as_str() } else { "" },
            "allowLocalWithoutKey": cfg.allow_local_without_key,
            "minUsableAccounts": cfg.min_usable_accounts,
            "maxConcurrent": cfg.max_concurrent,
            "inflight": self.inflight.load(Ordering::Relaxed),
            "admitted": self.admitted.load(Ordering::Relaxed),
            "rejected": self.rejected.load(Ordering::Relaxed),
            "injected": self.injected.load(Ordering::Relaxed),
        })
    }
}

struct SharedByokCache {
    last_bytes: Option<Vec<u8>>,
    parsed: Option<SharedByokConfig>,
}

fn parse_shared_byok_bytes(bytes: &[u8]) -> Option<SharedByokConfig> {
    let text = std::str::from_utf8(bytes).ok()?;
    parse_json_text::<SharedByokConfig>(text).ok()
}

struct ServerShared {
    config: RwLock<TeamProxyConfig>,
    byok_cfg: RwLock<NormalizedByokConfig>,
    shared_byok_path: PathBuf,
    shared_byok_cache: Mutex<SharedByokCache>,
    byok_stats: ByokStats,
    config_path: Option<PathBuf>,
    account_manager: AccountManager,
    warmup: WarmupController,
    host_tracker: HostTracker,
    http_client: reqwest::Client,
    active_requests: Arc<AtomicUsize>,
    draining: Arc<AtomicBool>,
    lifecycle_id: String,
    shared_cooldown_until: Mutex<i64>,
    agy_model_catalog: Mutex<AgyModelCatalog>,
}

impl ServerShared {
    /// Resolve the latest BYOK configuration by comparing raw bytes of the shared BYOK file
    /// against the in-memory cache (deterministic zero-restart hot reload across all pools).
    fn resolve_byok_config(&self) -> (NormalizedByokConfig, Option<SharedByokConfig>) {
        let disk_bytes = match std::fs::read(&self.shared_byok_path) {
            Ok(bytes) => Some(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => {
                let cached = self.shared_byok_cache.lock().unwrap().parsed.clone();
                let pool_byok = self.config.read().unwrap().byok.clone();
                let norm =
                    normalize_byok_config_with_shared(pool_byok.as_ref(), cached.as_ref());
                return (norm, cached);
            }
        };

        let (shared_cfg, changed) = {
            let mut cache = self.shared_byok_cache.lock().unwrap();
            if cache.last_bytes == disk_bytes {
                (cache.parsed.clone(), false)
            } else {
                let parsed = disk_bytes.as_deref().and_then(parse_shared_byok_bytes);
                cache.last_bytes = disk_bytes;
                cache.parsed = parsed.clone();
                (parsed, true)
            }
        };

        let pool_byok = self.config.read().unwrap().byok.clone();
        let norm = normalize_byok_config_with_shared(pool_byok.as_ref(), shared_cfg.as_ref());
        if changed {
            *self.byok_cfg.write().unwrap() = norm.clone();
        }
        (norm, shared_cfg)
    }

    fn refresh_shared_byok_cache(&self, updated: &SharedByokConfig) -> NormalizedByokConfig {
        let disk_bytes = std::fs::read(&self.shared_byok_path).ok();
        {
            let mut cache = self.shared_byok_cache.lock().unwrap();
            cache.last_bytes = disk_bytes;
            cache.parsed = Some(updated.clone());
        }
        let pool_byok = self.config.read().unwrap().byok.clone();
        let norm = normalize_byok_config_with_shared(pool_byok.as_ref(), Some(updated));
        *self.byok_cfg.write().unwrap() = norm.clone();
        norm
    }
}

/// Handle to a running `ProxyServer` (used by CLI `server` command and integration tests).
pub struct ProxyHandle {
    pub addr: SocketAddr,
    pub port: u16,
    pub account_manager: AccountManager,
    config_path: Option<PathBuf>,
    active_requests: Arc<AtomicUsize>,
    draining: Arc<AtomicBool>,
    shutdown_tx: watch::Sender<bool>,
    join_handles: Vec<tokio::task::JoinHandle<()>>,
    token_saves_pending: Arc<AtomicUsize>,
}

/// Delay before retrying a refreshed-token save that failed.
const TOKEN_SAVE_RETRY_MS: u64 = 60_000;
/// How long shutdown waits for in-flight refreshed-token saves (the config lock times out at 30s).
const TOKEN_SAVE_SHUTDOWN_WAIT: Duration = Duration::from_secs(35);

/// Persists every successful OAuth refresh to the config file. Rotating providers (xAI, Codex)
/// revoke the previous refresh token on each refresh, so a refresh kept only in memory leaves a
/// spent refresh token on disk that fails with `invalid_grant` after the next restart.
#[derive(Clone)]
struct TokenPersister {
    pool: PoolKind,
    config_path: PathBuf,
    shared: std::sync::Weak<ServerShared>,
    /// Serializes this server's saves so an older refresh never lands after a newer one.
    persist_lock: Arc<tokio::sync::Mutex<()>>,
    pending: Arc<AtomicUsize>,
    shut_rx: watch::Receiver<bool>,
    runtime: tokio::runtime::Handle,
}

struct PendingSave(Arc<AtomicUsize>);

impl Drop for PendingSave {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl TokenPersister {
    /// Called synchronously from the refresh hook; counts the save as pending before it is spawned
    /// so `ProxyHandle::shutdown` cannot miss it.
    fn schedule(&self, event: TokenRefreshEvent) {
        self.pending.fetch_add(1, Ordering::AcqRel);
        let pending = PendingSave(self.pending.clone());
        let this = self.clone();
        self.runtime.spawn(async move {
            let _pending = pending;
            this.run(event).await;
        });
    }

    async fn run(mut self, event: TokenRefreshEvent) {
        let mut last_attempt = false;
        loop {
            match self.save_once(&event).await {
                Ok(()) => return,
                Err(err) => warn!(
                    "[{}] Failed to save refreshed token for account \"{}\": {}",
                    self.pool.display_title(),
                    event.name,
                    redact_log_line(&format!("{err:#}"))
                ),
            }
            if last_attempt || *self.shut_rx.borrow() {
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(TOKEN_SAVE_RETRY_MS)) => {}
                // Shutting down: make one last attempt now instead of losing a rotated token.
                _ = self.shut_rx.changed() => last_attempt = true,
            }
            // A later refresh or import replaced the credential (and saves its own), or the
            // account is gone: nothing of ours is left to save.
            let still_ours = self.shared.upgrade().is_none_or(|s| {
                s.account_manager.still_holds_tokens(
                    event.account_id,
                    &event.new_tokens.access_token,
                    event.new_tokens.refresh_token.as_deref(),
                )
            });
            if !still_ours {
                return;
            }
        }
    }

    async fn save_once(&self, event: &TokenRefreshEvent) -> Result<()> {
        let _order = self.persist_lock.lock().await;
        let path = self.config_path.clone();
        let ev = event.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            persist_refreshed_tokens(
                &path,
                ev.account_uuid.as_deref(),
                &ev.name,
                &ev.previous_access_token,
                ev.previous_refresh_token.as_deref(),
                &ev.new_tokens,
            )
        })
        .await
        .map_err(|e| anyhow!("token save task failed: {e}"))??;
        let Some(PersistedTokens { account: disk, conflict }) = outcome else {
            return Ok(());
        };
        let Some(shared) = self.shared.upgrade() else {
            return Ok(());
        };
        // The just-written (or newer, kept) disk value is authoritative for the long-lived config copy.
        if let Some(tokens) = stored_oauth_tokens(&disk) {
            let mut cfg = shared.config.write().unwrap();
            if let Some(i) = find_account_index_by_identity(
                &cfg.accounts,
                event.account_uuid.as_deref(),
                &event.name,
            ) {
                apply_oauth_tokens(&mut cfg.accounts[i], &tokens);
            }
        }
        if conflict && disk.access_token.as_deref().is_some_and(|s| !s.is_empty()) {
            shared.account_manager.adopt_disk_tokens(event.account_id, &disk);
        }
        Ok(())
    }
}

impl ProxyHandle {
    pub fn active_requests(&self) -> usize {
        self.active_requests.load(Ordering::Relaxed)
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Gracefully drain active requests (up to `drain_timeout`) and stop all listeners.
    pub async fn shutdown(mut self, drain_timeout: Duration) {
        self.draining.store(true, Ordering::Relaxed);
        let deadline = tokio::time::Instant::now() + drain_timeout;
        while self.active_requests.load(Ordering::Relaxed) > 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let _ = self.shutdown_tx.send(true);
        for h in self.join_handles.drain(..) {
            let _ = h.await;
        }
        // A refreshed token rotated just before shutdown must reach disk before a restart reloads it.
        let save_deadline = tokio::time::Instant::now() + TOKEN_SAVE_SHUTDOWN_WAIT;
        while self.token_saves_pending.load(Ordering::Acquire) > 0
            && tokio::time::Instant::now() < save_deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if let Some(ref p) = self.config_path {
            clear_server_state(p);
        }
    }
}

/// Start the async proxy server for `config`. Pass `port = 0` to let the OS assign an ephemeral port.
pub async fn start_proxy_server(
    mut config: TeamProxyConfig,
    config_path: Option<PathBuf>,
    write_state_files: bool,
) -> Result<ProxyHandle> {
    config.assert_safe_for_server()?;
    let pool = config.pool_kind();
    let allow_empty = config.proxy.allow_no_accounts == Some(true);
    if config.accounts.is_empty() && !allow_empty {
        return Err(anyhow!(
            "No accounts configured. Run `{} login` or set proxy.allowNoAccounts: true.",
            pool.cli_name()
        ));
    }

    let am = AccountManager::from_config(&config);
    let warmup = WarmupController::new(am.clone(), &config, config_path.clone());

    // Restore persisted quota snapshot if available.
    if let Some(ref cfg_path) = config_path {
        let qpath = get_quota_cache_path(cfg_path);
        if let Ok(text) = std::fs::read_to_string(&qpath) {
            if let Ok(snap) = teamproxy_core::config::parse_json_text::<
                teamproxy_core::account_manager::QuotaSnapshot,
            >(&text)
            {
                am.import_quota_snapshot(&snap);
                if let Some(ref pt) = snap.probe_template {
                    warmup.restore_probe_template(pt);
                }
            }
        }
    }
    am.apply_startup_priority();

    let host_str = config.proxy.host.as_deref().unwrap_or("0.0.0.0");
    let bind_ip: IpAddr = match host_str {
        "" | "0.0.0.0" => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        "127.0.0.1" | "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        "::1" | "[::1]" => IpAddr::V6(Ipv6Addr::LOCALHOST),
        "::" => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        other => other
            .parse()
            .map_err(|_| anyhow!("invalid proxy.host: {other}"))?,
    };
    let requested_port = config.proxy.port;
    let listener = TcpListener::bind(SocketAddr::new(bind_ip, requested_port)).await?;
    let local_addr = listener.local_addr()?;
    let bound_port = local_addr.port();
    config.proxy.port = bound_port;

    // Cursor mode: if bound to IPv4 loopback, also bind IPv6 `[::1]` on the same port
    // because cursor-agent connects to `::1` first for `http://localhost:<port>`.
    let v6_listener = if pool == PoolKind::Cursor && bind_ip == IpAddr::V4(Ipv4Addr::LOCALHOST) {
        TcpListener::bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), bound_port))
            .await
            .ok()
    } else {
        None
    };

    let shared_byok_path = config.effective_shared_byok_path();
    let ensured_shared = ensure_shared_byok_config(&shared_byok_path).ok();
    let initial_shared_bytes = std::fs::read(&shared_byok_path).ok();
    let shared_byok = initial_shared_bytes
        .as_deref()
        .and_then(parse_shared_byok_bytes)
        .or(ensured_shared);
    let byok_norm = normalize_byok_config_with_shared(config.byok.as_ref(), shared_byok.as_ref());
    let lifecycle_id = Uuid::new_v4().to_string();
    let active_requests = Arc::new(AtomicUsize::new(0));
    let draining = Arc::new(AtomicBool::new(false));
    let http_client = build_http_client(
        Some(Duration::from_millis(
            config.upstream_response_timeout_ms.unwrap_or(300_000),
        )),
        false,
    )?;

    if write_state_files {
        if let Some(ref cfg_path) = config_path {
            let state = ServerStateFile {
                pid: std::process::id(),
                port: bound_port,
                provider: pool.as_provider_str().to_string(),
                started_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                start_token: teamproxy_platform::process_start_token(std::process::id()),
                lifecycle_id: Some(lifecycle_id.clone()),
                config_path: Some(cfg_path.to_string_lossy().to_string()),
            };
            let _ = write_server_state(cfg_path, &state);
        }
    }

    let token_refresh_ms = config.token_refresh_interval_ms.unwrap_or(300_000);
    let shared = Arc::new(ServerShared {
        config: RwLock::new(config),
        byok_cfg: RwLock::new(byok_norm),
        shared_byok_path,
        shared_byok_cache: Mutex::new(SharedByokCache {
            last_bytes: initial_shared_bytes,
            parsed: shared_byok,
        }),
        byok_stats: ByokStats::default(),
        config_path: config_path.clone(),
        account_manager: am.clone(),
        warmup: warmup.clone(),
        host_tracker: HostTracker::new(),
        http_client,
        active_requests: active_requests.clone(),
        draining: draining.clone(),
        lifecycle_id,
        shared_cooldown_until: Mutex::new(0),
        agy_model_catalog: Mutex::new(AgyModelCatalog::default()),
    });

    let (shut_tx, shut_rx) = watch::channel(false);
    let token_saves_pending = Arc::new(AtomicUsize::new(0));
    if let Some(ref cfg_path) = config_path {
        let persister = TokenPersister {
            pool,
            config_path: cfg_path.clone(),
            shared: Arc::downgrade(&shared),
            persist_lock: Arc::new(tokio::sync::Mutex::new(())),
            pending: token_saves_pending.clone(),
            shut_rx: shut_rx.clone(),
            runtime: tokio::runtime::Handle::current(),
        };
        am.on_token_refresh(move |event| persister.schedule(event));
    }
    warmup.spawn_background(token_refresh_ms, write_state_files, shut_rx.clone());

    let mut join_handles = Vec::new();
    join_handles.push(spawn_accept_loop(listener, shared.clone(), shut_rx.clone()));
    if let Some(v6) = v6_listener {
        join_handles.push(spawn_accept_loop(v6, shared.clone(), shut_rx));
    }

    info!(
        "[{}] Listening on http://{}:{} ({} accounts)",
        pool.display_title(),
        local_addr.ip(),
        bound_port,
        am.account_count()
    );

    Ok(ProxyHandle {
        addr: local_addr,
        port: bound_port,
        account_manager: am,
        config_path,
        active_requests,
        draining,
        shutdown_tx: shut_tx,
        join_handles,
        token_saves_pending,
    })
}

fn spawn_accept_loop(
    listener: TcpListener,
    shared: Arc<ServerShared>,
    mut shut_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shut_rx.changed() => break,
                res = listener.accept() => {
                    let Ok((stream, peer)) = res else { break; };
                    let shared = shared.clone();
                    tokio::spawn(async move {
                        handle_tcp_connection(stream, peer, shared).await;
                    });
                }
            }
        }
    })
}

async fn handle_tcp_connection(mut stream: TcpStream, peer: SocketAddr, shared: Arc<ServerShared>) {
    let pool = shared.account_manager.pool_kind();
    let conn_id = format!("conn:{}:{}", peer, Uuid::new_v4());

    if pool == PoolKind::Cursor {
        // Sniff the first 4 bytes to distinguish HTTP/2 prior-knowledge (`PRI `) from HTTP/1.1.
        let mut head = [0u8; 4];
        if let Ok(Ok(_)) =
            tokio::time::timeout(Duration::from_secs(30), stream.read_exact(&mut head)).await
        {
            let prefixed = PrefixedStream::new(head.to_vec(), stream);
            if is_h2_preface_head(&head) {
                let cfg = shared.config.read().unwrap().clone();
                let h2_ctx = CursorH2Context {
                    account_manager: shared.account_manager.clone(),
                    api_upstream: cfg.effective_upstream(),
                    agent_upstream: cfg
                        .cursor_agent_upstream
                        .unwrap_or_else(|| CURSOR_DEFAULT_AGENT_UPSTREAM.to_string()),
                    active_streams: shared.active_requests.clone(),
                    draining: shared.draining.clone(),
                    max_request_bytes: cfg.max_request_bytes.unwrap_or(33_554_432),
                    rate_limit_failovers: cfg.rate_limit_failovers.unwrap_or(1),
                    queue_timeout_ms: cfg.overflow_queue_timeout_ms.unwrap_or(15_000),
                };
                serve_cursor_h2_connection(prefixed, peer, h2_ctx).await;
                return;
            }
            serve_http1_stream(TokioIo::new(prefixed), peer, conn_id, shared).await;
        }
    } else {
        serve_http1_stream(TokioIo::new(stream), peer, conn_id, shared).await;
    }
}

async fn serve_http1_stream<IO>(io: IO, peer: SocketAddr, conn_id: String, shared: Arc<ServerShared>)
where
    IO: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let svc = service_fn(move |req: Request<Incoming>| {
        let shared = shared.clone();
        let conn_id = conn_id.clone();
        async move { Ok::<_, Infallible>(handle_http_request(req, peer, &conn_id, shared).await) }
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .keep_alive(true)
        .serve_connection(io, svc)
        .await;
}

struct ActiveReqGuard(Arc<AtomicUsize>);
impl Drop for ActiveReqGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct ByokInflightGuard(Arc<ServerShared>);
impl Drop for ByokInflightGuard {
    fn drop(&mut self) {
        self.0.byok_stats.inflight.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn handle_http_request(
    req: Request<Incoming>,
    peer: SocketAddr,
    conn_id: &str,
    shared: Arc<ServerShared>,
) -> Response<BoxBody> {
    let raw_target = req.uri().to_string();
    if !is_origin_form_target(&raw_target) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": { "type": "invalid_request_error", "message": "Request target must be origin-form." } }),
        );
    }

    let method = req.method().clone();
    let mut headers = req.headers().clone();
    let peer_is_loopback = is_loopback_ip(peer.ip());
    let serve_req = is_serve_request(&headers);
    let path_only = raw_target.split('?').next().unwrap_or("/");

    // 1. Tailscale serve fence: reject forged serve headers from non-loopback peers.
    if serve_req && !peer_is_loopback {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({ "error": { "type": "permission_error", "message": "Forged Tailscale serve headers from non-loopback peer." } }),
        );
    }

    let is_remote_serve = serve_req && peer_is_loopback;
    if is_remote_serve {
        let remote_cfg = shared.config.read().unwrap().remote.clone();
        let shell_only = method == Method::GET && path_only == "/teamproxy/hud";
        match remote_verdict(&headers, remote_cfg.as_ref(), shell_only) {
            RemoteVerdict::Allow => {
                // Strip serve markers and remote token so they never leak upstream.
                strip_serve_headers(&mut headers);
                if !shell_only {
                    headers.remove("x-api-key");
                    headers.remove("authorization");
                }
            }
            RemoteVerdict::Deny {
                status,
                error_type,
                message,
            } => {
                return json_response(
                    StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN),
                    json!({ "error": { "type": error_type, "message": message } }),
                );
            }
        }
    }

    // 2. Local / remote `/teamproxy/*` control plane.
    if path_only.starts_with("/teamproxy/") {
        if !is_remote_serve {
            if !peer_is_loopback || !is_loopback_host(headers.get("host").and_then(|v| v.to_str().ok())) {
                return json_response(
                    StatusCode::FORBIDDEN,
                    json!({ "error": { "type": "permission_error", "message": "Local /teamproxy/* requires loopback host." } }),
                );
            }
            if method == Method::POST && is_cross_site(&headers) {
                return json_response(
                    StatusCode::FORBIDDEN,
                    json!({ "error": { "type": "permission_error", "message": "Cross-site POST to /teamproxy/* is refused." } }),
                );
            }
        }
        return handle_teamproxy_control(req, method, path_only, headers, is_remote_serve, shared)
            .await;
    }

    // 3. Proxy API key gate for direct non-loopback callers (not serve, not loopback).
    let proxy_api_key = shared
        .config
        .read()
        .unwrap()
        .proxy
        .api_key
        .clone()
        .unwrap_or_default();
    let keys = presented_keys(&headers);
    let proxy_key_ok = !proxy_api_key.is_empty()
        && keys
            .iter()
            .any(|k| constant_time_key_matches(k.as_deref(), &proxy_api_key));

    // Control paths under `/teamclaude/*`, `/teamcodex/*`, `/teamagy/*`, `/teamgrok/*`, `/teamcursor/*`, `/teambuild/*`, `/teamgateway/*`
    if let Some(ctrl_path) = normalize_local_control_path(path_only) {
        if is_remote_serve {
            return json_response(
                StatusCode::FORBIDDEN,
                json!({ "error": { "type": "permission_error", "message": "Control endpoint is local-only." } }),
            );
        }
        if !peer_is_loopback && !proxy_key_ok {
            return json_response(
                StatusCode::UNAUTHORIZED,
                json!({ "error": { "type": "authentication_error", "message": "Invalid proxy API key." } }),
            );
        }
        return handle_teamclaude_control(req, method, &ctrl_path, &headers, peer_is_loopback, proxy_key_ok, shared)
            .await;
    }

    // 4. BYOK surface handling (`/byok/...` — structurally isolated from `/v1/...`).
    let (byok_cfg, shared_byok_opt) = shared.resolve_byok_config();
    let pool = shared.account_manager.pool_kind();

    // Check if a Tailscale-admitted remote request hits `/byok/...` while BYOK is disabled -> 409 byok_off.
    if is_remote_serve && !byok_cfg.enabled {
        let pool_prefix = shared
            .config
            .read()
            .unwrap()
            .byok
            .as_ref()
            .and_then(|b| b.prefix.as_deref())
            .and_then(|p| normalize_prefix(Some(p)));
        let shared_prefix = shared_byok_opt
            .as_ref()
            .and_then(|s| normalize_prefix(Some(s.prefix.as_str())));
        let configured_prefix = pool_prefix
            .or(shared_prefix)
            .unwrap_or_else(|| DEFAULT_BYOK_PREFIX.to_string());
        if match_byok_surface(&raw_target, &configured_prefix).is_some() {
            return json_response(
                StatusCode::CONFLICT,
                json!({ "error": { "type": "byok_off", "message": "BYOK surface is disabled on this proxy." } }),
            );
        }
    }

    let byok_match = if byok_cfg.enabled {
        match_byok_surface(&raw_target, &byok_cfg.prefix)
    } else {
        None
    };

    if let Some(ref canonical_path) = byok_match {
        // Local OPTIONS preflight answered directly (never relayed upstream).
        if method == Method::OPTIONS {
            let mut builder = Response::builder().status(StatusCode::NO_CONTENT);
            for (k, v) in PREFLIGHT_HEADERS {
                builder = builder.header(*k, *v);
            }
            return builder.body(full_body(Bytes::new())).unwrap();
        }
        // Strict allow-list: only `/v1/...` plain API paths (plus `/v1internal:<rpc>` for Agy),
        // no control planes/OAuth/dot-segments.
        if !is_allowed_byok_upstream_path(canonical_path, pool) {
            return json_response(
                StatusCode::NOT_FOUND,
                json!({ "error": { "type": "not_found_error", "message": "Path is not reachable on the BYOK surface." } }),
            );
        }
        // Auto-fill BYOK key:
        // - Tailscale-authenticated remote callers already passed login allowlist + remote token
        //   auth (which stripped `x-api-key`/`authorization`), so fill the effective BYOK key on
        //   any allowlisted BYOK endpoint when no client key header remains.
        // - Loopback `allowLocalWithoutKey` stays strictly gated by `should_auto_fill_byok_key`.
        let auto_fill_remote = is_remote_serve
            && !headers.contains_key("x-api-key")
            && !headers.contains_key("authorization");
        let auto_fill_local = peer_is_loopback
            && byok_cfg.allow_local_without_key
            && should_auto_fill_byok_key(method.as_str(), &raw_target, &headers, &byok_cfg);
        if auto_fill_remote || auto_fill_local {
            let fill_key = if !byok_cfg.api_key.is_empty() {
                &byok_cfg.api_key
            } else {
                &byok_cfg.shared_api_key
            };
            if !fill_key.is_empty() {
                if let Ok(hv) = HeaderValue::from_str(fill_key) {
                    headers.insert("x-api-key", hv);
                }
            }
        }
        // Constant-time BYOK verification: shared master key, pool key, or HTTP Basic Auth
        // (does NOT inherit localhost auth bypass).
        if !verify_byok_request_auth(&headers, &byok_cfg) {
            shared.byok_stats.rejected.fetch_add(1, Ordering::Relaxed);
            return json_response(
                StatusCode::UNAUTHORIZED,
                json!({ "error": { "type": "authentication_error", "message": "Invalid BYOK API key." } }),
            );
        }
        // BYOK admission gate: yield when pool headroom is thin or BYOK concurrency is full.
        let usable = shared.account_manager.usable_count();
        let inflight = shared.byok_stats.inflight.load(Ordering::Relaxed);
        let adm = admit_byok(usable, inflight, &byok_cfg);
        if !adm.ok {
            shared.byok_stats.rejected.fetch_add(1, Ordering::Relaxed);
            return json_response_with_retry(
                StatusCode::TOO_MANY_REQUESTS,
                json!({
                    "error": {
                        "type": "rate_limit_error",
                        "message": format!("BYOK request deferred ({})", adm.reason.unwrap_or("limit")),
                    }
                }),
                adm.retry_after,
            );
        }
    } else if !peer_is_loopback && !is_remote_serve && !proxy_key_ok {
        return json_response(
            StatusCode::UNAUTHORIZED,
            json!({ "error": { "type": "authentication_error", "message": "Invalid proxy API key." } }),
        );
    }

    // Cursor lane fence: lane paths are loopback-only.
    if pool == PoolKind::Cursor && is_cursor_lane_path(path_only) && (!peer_is_loopback || is_remote_serve) {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({ "error": { "type": "permission_error", "message": "Cursor lane is local-only." } }),
        );
    }

    // Bare GET/HEAD / on non-Anthropic pools returns local 404.
    if pool != PoolKind::Anthropic
        && (method == Method::GET || method == Method::HEAD)
        && path_only == "/"
    {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": { "message": "Not an API path. Pool status: GET /teamclaude/status" } }),
        );
    }

    // 5. Admission capacity check before buffering body.
    let capacity = shared.account_manager.total_capacity().max(1);
    let current_active = shared.active_requests.fetch_add(1, Ordering::Relaxed);
    let _active_guard = ActiveReqGuard(shared.active_requests.clone());
    if current_active >= capacity {
        if byok_match.is_some() {
            shared.byok_stats.rejected.fetch_add(1, Ordering::Relaxed);
        }
        return json_response_with_retry(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "error": { "type": "rate_limit_error", "message": "Proxy capacity reached; retry shortly." } }),
            5,
        );
    }

    let _byok_guard = if byok_match.is_some() {
        shared.byok_stats.inflight.fetch_add(1, Ordering::Relaxed);
        shared.byok_stats.admitted.fetch_add(1, Ordering::Relaxed);
        Some(ByokInflightGuard(shared.clone()))
    } else {
        None
    };

    // 6. Buffer request body under maxRequestBytes (413 if exceeded).
    let max_req_bytes = shared
        .config
        .read()
        .unwrap()
        .max_request_bytes
        .unwrap_or(33_554_432);
    let mut body_bytes = match read_bounded_body(req.into_body(), max_req_bytes).await {
        Ok(b) => b,
        Err(BodyReadError::TooLarge) => {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({ "error": { "type": "invalid_request_error", "message": "Request body exceeds maxRequestBytes." } }),
            );
        }
        Err(BodyReadError::Io(e)) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({ "error": { "type": "invalid_request_error", "message": format!("Failed reading body: {e}") } }),
            );
        }
    };

    // 7. Compute effective upstream target and apply BYOK header/body policy.
    //    - Anthropic BYOK injects Claude Code `system` marker + scrubs browser headers.
    //    - Non-Anthropic BYOK (Codex/Agy/Grok/Cursor/Gateway) ONLY scrubs browser headers
    //      and preserves request body bytes untouched!
    let effective_target = byok_match.clone().unwrap_or_else(|| raw_target.clone());
    let effective_pathname = effective_target.split('?').next().unwrap_or("/");
    let is_byok = byok_match.is_some();
    if is_byok {
        if pool == PoolKind::Anthropic {
            let applied = apply_byok_request(&mut headers, body_bytes);
            if applied.injected {
                shared.byok_stats.injected.fetch_add(1, Ordering::Relaxed);
            }
            body_bytes = applied.body;
        } else {
            let _ = scrub_byok_headers_only(&mut headers);
        }
    }

    // Cursor OpenAI-compatible HTTP surface (`/v1/models`, `/v1/chat/completions`, `/openai/v1/*`,
    // and `/byok/v1/models`, `/byok/v1/chat/completions`).
    if pool == PoolKind::Cursor && is_cursor_openai_path(effective_pathname) {
        return handle_cursor_openai_http(
            &method,
            &effective_target,
            &body_bytes,
            &shared.account_manager,
        )
        .await
        .map(Full::boxed);
    }

    // 8. Anthropic untouched raw relays (`POST /v1/oauth/token` & `CLIENT_CREDENTIAL_PATHS`).
    if pool == PoolKind::Anthropic
        && byok_match.is_none()
        && ((method == Method::POST && effective_pathname == "/v1/oauth/token")
            || CLIENT_CREDENTIAL_PATHS
                .iter()
                .any(|p| effective_pathname.starts_with(p)))
    {
        return relay_raw(&shared, method, &effective_target, &headers, body_bytes).await;
    }

    // Record provider client metadata (User-Agent for agy, client version for grok).
    if pool == PoolKind::Agy {
        if let Some(ua) = headers.get("user-agent").and_then(|v| v.to_str().ok()) {
            shared.warmup.record_agy_user_agent(ua);
        }
    } else if pool == PoolKind::Grok {
        // Only the real Grok CLI (`grok-shell/…`) teaches the version other clients borrow. Its
        // `x-grok-client-version` header is the upstream-facing value; the User-Agent build
        // number is a different version and is only the fallback when that header is absent.
        if let Some(ua_ver) = headers
            .get("user-agent")
            .and_then(|v| v.to_str().ok())
            .and_then(|ua| ua.strip_prefix("grok-shell/"))
        {
            let header_ver = headers
                .get("x-grok-client-version")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(ver) = header_ver.or_else(|| ua_ver.split_whitespace().next()) {
                shared.warmup.record_grok_client_version(ver);
            }
        }
    }

    // 9. Zero-account pool returns 503 with guidance.
    if shared.account_manager.account_count() == 0 {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": { "type": "service_unavailable", "message": "계정이 없습니다. 로그인하세요." } }),
        );
    }

    forward_request(
        shared,
        method,
        effective_target,
        headers,
        body_bytes,
        conn_id,
        is_byok,
    )
    .await
}

enum BodyReadError {
    TooLarge,
    Io(String),
}

async fn read_bounded_body(mut body: Incoming, max_bytes: usize) -> std::result::Result<Vec<u8>, BodyReadError> {
    let mut out = Vec::new();
    while let Some(frame_res) = body.frame().await {
        match frame_res {
            Ok(frame) => {
                if let Ok(data) = frame.into_data() {
                    if out.len() + data.len() > max_bytes {
                        return Err(BodyReadError::TooLarge);
                    }
                    out.extend_from_slice(&data);
                }
            }
            Err(e) => return Err(BodyReadError::Io(e.to_string())),
        }
    }
    Ok(out)
}

// ── Control plane: `/teamclaude/*` ───────────────────────────────────────

async fn handle_teamclaude_control(
    req: Request<Incoming>,
    method: Method,
    path: &str,
    headers: &HeaderMap,
    peer_is_loopback: bool,
    proxy_key_ok: bool,
    shared: Arc<ServerShared>,
) -> Response<BoxBody> {
    if method == Method::GET && path == "/teamclaude/status" {
        let include_identity = peer_is_loopback
            && proxy_key_ok
            && headers
                .get("x-teamcodex-status-identity")
                .and_then(|v| v.to_str().ok())
                == Some("1");
        let mut status = shared.account_manager.get_status(include_identity);
        let host = serde_json::to_value(shared.host_tracker.sample()).unwrap_or(Value::Null);
        let (byok_cfg, _) = shared.resolve_byok_config();
        let cfg = shared.config.read().unwrap().clone();
        let pool = cfg.pool_kind();
        if let Some(obj) = status.as_object_mut() {
            obj.insert("host".to_string(), host);
            obj.insert("accountsSync".to_string(), json!(true));
            obj.insert(
                "byok".to_string(),
                shared.byok_stats.snapshot(&byok_cfg, cfg.effective_port()),
            );
            if include_identity {
                obj.insert("lifecycleId".to_string(), json!(shared.lifecycle_id));
            }
            if pool == PoolKind::Codex {
                let rc = CodexResetCreditsConfig::from_config(&cfg);
                obj.insert(
                    "resetCredits".to_string(),
                    json!({
                        "enabled": rc.enabled,
                        "policy": rc.policy,
                        "cooldownMs": rc.cooldown_ms,
                        "reserve": rc.reserve,
                    }),
                );
            }
        }
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .header("x-teamproxy-remote", "1")
            .header(
                "x-teamcodex-active-requests",
                shared.active_requests.load(Ordering::Relaxed).to_string(),
            )
            .body(full_body(serde_json::to_string_pretty(&status).unwrap()))
            .unwrap();
    }

    if !peer_is_loopback {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({ "error": { "type": "permission_error", "message": "Loopback only." } }),
        );
    }
    if !proxy_key_ok {
        return json_response(
            StatusCode::UNAUTHORIZED,
            json!({ "error": { "type": "authentication_error", "message": "Invalid proxy API key." } }),
        );
    }

    if method == Method::POST && path == "/teamclaude/accounts/sync" {
        if let Some(ref cfg_path) = shared.config_path {
            match load_config(cfg_path) {
                Ok(Some(disk)) => {
                    shared.account_manager.sync_accounts_from_disk(&disk);
                    *shared.config.write().unwrap() = disk;
                    let (norm, _) = shared.resolve_byok_config();
                    *shared.byok_cfg.write().unwrap() = norm;
                    return json_response(
                        StatusCode::OK,
                        json!({ "ok": true, "total": shared.account_manager.account_count() }),
                    );
                }
                Ok(None) => {
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": { "type": "account_sync_failed", "message": "Config file missing." } }),
                    );
                }
                Err(e) => {
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": { "type": "account_sync_failed", "message": e.to_string() } }),
                    );
                }
            }
        }
        return json_response(
            StatusCode::OK,
            json!({ "ok": true, "total": shared.account_manager.account_count() }),
        );
    }

    if method == Method::POST && path == "/teamclaude/rotate" {
        let body = read_bounded_body(req.into_body(), 16 * 1024).await.unwrap_or_default();
        let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let model = parsed.get("model").and_then(|v| v.as_str());
        let failed_uuid = parsed.get("failedAccountUuid").and_then(|v| v.as_str());
        let res = shared
            .account_manager
            .rotate_active_account(model, failed_uuid);
        return json_response(StatusCode::OK, res);
    }

    if method == Method::POST && path == "/teamclaude/reload" {
        let res = shared.warmup.refresh_quota_all().await;
        if res.get("unavailable").and_then(|v| v.as_bool()) == Some(true) {
            return json_response(
                StatusCode::CONFLICT,
                json!({ "error": { "type": "quota_reload_unavailable", "message": "No request has flowed through the proxy yet." } }),
            );
        }
        return json_response(StatusCode::OK, res);
    }

    if method == Method::POST && path == "/teamclaude/codex/reset-credit" {
        let query = req.uri().query().unwrap_or("");
        let target_name = query
            .split('&')
            .find_map(|pair| pair.strip_prefix("account="))
            .map(str::to_string);
        let cfg = shared.config.read().unwrap().clone();
        if cfg.pool_kind() != PoolKind::Codex {
            return json_response(
                StatusCode::NOT_FOUND,
                json!({ "error": { "type": "not_found_error", "message": "Codex pool only." } }),
            );
        }
        let accts = shared.account_manager.list_all_accounts();
        let target = match target_name {
            Some(ref n) => accts.into_iter().find(|a| a.name == *n),
            None => accts.into_iter().next(),
        };
        let Some(acct) = target else {
            return json_response(
                StatusCode::NOT_FOUND,
                json!({ "error": { "type": "not_found_error", "message": "Account not found." } }),
            );
        };
        let rc_cfg = CodexResetCreditsConfig::from_config(&cfg);
        shared.account_manager.mark_reset_credit_pending(acct.id);
        shared.warmup.save_quota_snapshot_now();
        let outcome = consume_codex_reset_credit(
            &acct.credential,
            acct.account_id.as_deref(),
            &cfg.effective_upstream(),
            rc_cfg.timeout_ms,
            None,
        )
        .await;
        let reset_applied = shared
            .account_manager
            .apply_reset_credit_outcome(acct.id, &outcome);
        shared.warmup.save_quota_snapshot_now();
        return json_response(
            StatusCode::OK,
            json!({
                "ok": outcome.ok,
                "account": acct.name,
                "resetApplied": reset_applied,
                "outcome": outcome,
            }),
        );
    }

    json_response(
        StatusCode::NOT_FOUND,
        json!({ "error": { "type": "not_found_error", "message": "Unknown /teamclaude resource." } }),
    )
}

// ── Control plane: `/teamproxy/*` (local, GUI & remote) ──────────────────

async fn handle_teamproxy_control(
    req: Request<Incoming>,
    method: Method,
    path: &str,
    _headers: HeaderMap,
    _is_remote_serve: bool,
    shared: Arc<ServerShared>,
) -> Response<BoxBody> {
    let pool = shared.account_manager.pool_kind();

    if method == Method::GET && path == "/teamproxy/hud" {
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/html; charset=utf-8")
            .header("cache-control", "no-store")
            .header("referrer-policy", "no-referrer")
            .header("x-content-type-options", "nosniff")
            .header("content-security-policy", "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'")
            .body(full_body(HUD_HTML))
            .unwrap();
    }

    if method == Method::GET && path == "/teamproxy/status" {
        let snapshot = shared.account_manager.get_status(true);
        let (byok_cfg, _) = shared.resolve_byok_config();
        let port = shared.config.read().unwrap().effective_port();
        let host = serde_json::to_value(shared.host_tracker.sample()).unwrap_or(Value::Null);
        let body = build_teamproxy_status(
            &snapshot,
            pool,
            TEAMPROXY_VERSION,
            shared.byok_stats.snapshot(&byok_cfg, port),
            host,
        );
        return json_response(StatusCode::OK, body);
    }

    // BYOK management endpoints (`/teamproxy/byok/status|enable|disable|rotate` & `/teamproxy/byok/shared/*`)
    if method == Method::GET && path == "/teamproxy/byok/status" {
        let (byok_norm, _) = shared.resolve_byok_config();
        let cfg = shared.config.read().unwrap().clone();
        let port = cfg.effective_port();
        let stored_key = cfg
            .byok
            .as_ref()
            .and_then(|b| b.api_key.clone())
            .unwrap_or_default();
        return json_response(
            StatusCode::OK,
            json!({
                "ok": true,
                "enabled": byok_norm.enabled,
                "prefix": byok_norm.prefix,
                "baseUrl": format_byok_base_url(port, &byok_norm.prefix),
                "hasKey": !stored_key.is_empty() || !byok_norm.api_key.is_empty(),
                "apiKey": if byok_norm.enabled && !byok_norm.api_key.is_empty() {
                    Value::String(byok_norm.api_key.clone())
                } else {
                    Value::Null
                },
                "sharedEnabled": byok_norm.shared_enabled,
                "hasSharedKey": !byok_norm.shared_api_key.is_empty(),
                "sharedApiKey": if !byok_norm.shared_api_key.is_empty() {
                    Value::String(byok_norm.shared_api_key.clone())
                } else {
                    Value::Null
                },
                "basicAuthEnabled": byok_norm.basic_auth_enabled,
                "username": if byok_norm.basic_auth_enabled { byok_norm.username.as_str() } else { "" },
                "allowLocalWithoutKey": byok_norm.allow_local_without_key,
                "minUsableAccounts": byok_norm.min_usable_accounts,
                "maxConcurrent": byok_norm.max_concurrent,
                "error": byok_norm.error,
                "stats": shared.byok_stats.snapshot(&byok_norm, port),
            }),
        );
    }

    if method == Method::GET && path == "/teamproxy/byok/shared/status" {
        let (_, shared_opt) = shared.resolve_byok_config();
        let shared_cfg = shared_opt.unwrap_or(SharedByokConfig {
            enabled: false,
            ..SharedByokConfig::default()
        });
        let norm_prefix = normalize_prefix(Some(&shared_cfg.prefix))
            .unwrap_or_else(|| DEFAULT_BYOK_PREFIX.to_string());
        let port = shared.config.read().unwrap().effective_port();
        return json_response(
            StatusCode::OK,
            json!({
                "ok": true,
                "enabled": shared_cfg.enabled,
                "sharedEnabled": shared_cfg.enabled,
                "hasSharedKey": shared_cfg.has_valid_key(),
                "apiKey": if shared_cfg.has_valid_key() {
                    Value::String(shared_cfg.api_key.clone())
                } else {
                    Value::Null
                },
                "basicAuthEnabled": shared_cfg.has_basic_auth(),
                "username": if shared_cfg.has_basic_auth() { shared_cfg.username.as_str() } else { "" },
                "prefix": norm_prefix,
                "minUsableAccounts": shared_cfg.min_usable_accounts,
                "maxConcurrent": shared_cfg.max_concurrent,
                "baseUrl": format_byok_base_url(port, &norm_prefix),
            }),
        );
    }

    if method != Method::POST {
        let status = if matches!(
            path,
            "/teamproxy/status"
                | "/teamproxy/hud"
                | "/teamproxy/byok/status"
                | "/teamproxy/byok/shared/status"
        ) {
            StatusCode::METHOD_NOT_ALLOWED
        } else {
            StatusCode::NOT_FOUND
        };
        return json_response(
            status,
            json!({ "error": { "type": "not_found_error", "message": "Unknown teamproxy resource." } }),
        );
    }

    if path == "/teamproxy/byok/shared/rotate" {
        match rotate_shared_byok_key(&shared.shared_byok_path) {
            Ok(updated) => {
                shared.refresh_shared_byok_cache(&updated);
                return json_response(
                    StatusCode::OK,
                    json!({
                        "ok": true,
                        "apiKey": updated.api_key,
                        "sharedEnabled": updated.enabled,
                        "hasSharedKey": updated.has_valid_key(),
                        "basicAuthEnabled": updated.has_basic_auth(),
                        "username": if updated.has_basic_auth() { updated.username.as_str() } else { "" },
                    }),
                );
            }
            Err(e) => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": { "type": "byok_shared_rotate_failed", "message": e.to_string() } }),
                );
            }
        }
    }

    if path == "/teamproxy/byok/shared/auth" {
        let body_raw = read_bounded_body(req.into_body(), 16 * 1024)
            .await
            .unwrap_or_default();
        let body_json: Value = match serde_json::from_slice::<Value>(&body_raw) {
            Ok(v) if v.is_object() => v,
            _ => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": { "type": "invalid_request_error", "message": "Invalid JSON body." } }),
                );
            }
        };
        let clear = body_json
            .get("clear")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let enabled_opt = body_json.get("enabled").and_then(|v| v.as_bool());
        let username_opt = body_json.get("username").and_then(|v| v.as_str());
        let password_opt = body_json.get("password").and_then(|v| v.as_str());

        let should_clear = clear
            || (username_opt.is_some_and(|u| u.trim().is_empty())
                && password_opt.is_none_or(str::is_empty));
        let set_creds = if should_clear {
            None
        } else {
            match (username_opt, password_opt) {
                (Some(u), Some(p)) => {
                    let trimmed_u = u.trim();
                    if trimmed_u.is_empty() || trimmed_u.contains(':') || p.is_empty() {
                        return json_response(
                            StatusCode::BAD_REQUEST,
                            json!({ "error": { "type": "invalid_request_error", "message": "Invalid Basic Auth username or password." } }),
                        );
                    }
                    Some((trimmed_u, p))
                }
                (Some(_), None) | (None, Some(_)) => {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": { "type": "invalid_request_error", "message": "Both username and password are required to set Basic Auth." } }),
                    );
                }
                (None, None) => None,
            }
        };

        if enabled_opt.is_none() && !should_clear && set_creds.is_none() {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({ "error": { "type": "invalid_request_error", "message": "Specify enabled, clear, or username and password." } }),
            );
        }

        let mut updated_opt: Option<SharedByokConfig> = None;
        if let Some(en) = enabled_opt {
            match set_shared_byok_enabled(&shared.shared_byok_path, en) {
                Ok(u) => updated_opt = Some(u),
                Err(e) => {
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": { "type": "byok_shared_auth_failed", "message": e.to_string() } }),
                    );
                }
            }
        }
        if should_clear {
            match clear_shared_byok_basic_auth(&shared.shared_byok_path) {
                Ok(u) => updated_opt = Some(u),
                Err(e) => {
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": { "type": "byok_shared_auth_failed", "message": e.to_string() } }),
                    );
                }
            }
        } else if let Some((u, p)) = set_creds {
            match set_shared_byok_basic_auth(&shared.shared_byok_path, u, p) {
                Ok(updated) => updated_opt = Some(updated),
                Err(e) => {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": { "type": "invalid_request_error", "message": e.to_string() } }),
                    );
                }
            }
        }

        let updated = updated_opt.expect("at least one shared BYOK auth action executed");
        shared.refresh_shared_byok_cache(&updated);
        return json_response(
            StatusCode::OK,
            json!({
                "ok": true,
                "sharedEnabled": updated.enabled,
                "hasSharedKey": updated.has_valid_key(),
                "basicAuthEnabled": updated.has_basic_auth(),
                "username": if updated.has_basic_auth() { updated.username.as_str() } else { "" },
            }),
        );
    }

    if path == "/teamproxy/byok/enable" {
        let body_raw = read_bounded_body(req.into_body(), 16 * 1024).await.unwrap_or_default();
        let body_json: Value = serde_json::from_slice(&body_raw).unwrap_or(Value::Null);
        let allow_local = body_json
            .get("allowLocalWithoutKey")
            .and_then(|v| v.as_bool());
        let mut res_opt = None;
        let update_res = if let Some(ref cfg_path) = shared.config_path {
            atomic_config_update(cfg_path, pool, |cfg| {
                if let Some(al) = allow_local {
                    cfg.byok
                        .get_or_insert_with(Default::default)
                        .allow_local_without_key = Some(al);
                }
                res_opt = Some(enable_byok(cfg));
                Ok(())
            })
        } else {
            let mut cfg = shared.config.read().unwrap().clone();
            if let Some(al) = allow_local {
                cfg.byok
                    .get_or_insert_with(Default::default)
                    .allow_local_without_key = Some(al);
            }
            res_opt = Some(enable_byok(&mut cfg));
            Ok(cfg)
        };
        match update_res {
            Ok(updated_cfg) => {
                *shared.config.write().unwrap() = updated_cfg;
                let (norm, _) = shared.resolve_byok_config();
                *shared.byok_cfg.write().unwrap() = norm;
                let enabled_res = res_opt.unwrap();
                return json_response(
                    StatusCode::OK,
                    json!({
                        "ok": true,
                        "enabled": enabled_res.enabled,
                        "generated": enabled_res.generated,
                        "apiKey": enabled_res.api_key,
                        "prefix": enabled_res.prefix,
                        "baseUrl": enabled_res.base_url,
                        "allowLocalWithoutKey": enabled_res.allow_local_without_key,
                        "minUsableAccounts": enabled_res.min_usable_accounts,
                        "maxConcurrent": enabled_res.max_concurrent,
                    }),
                );
            }
            Err(e) => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": { "type": "byok_enable_failed", "message": e.to_string() } }),
                );
            }
        }
    }

    if path == "/teamproxy/byok/disable" {
        let update_res = if let Some(ref cfg_path) = shared.config_path {
            atomic_config_update(cfg_path, pool, |cfg| {
                disable_byok(cfg);
                Ok(())
            })
        } else {
            let mut cfg = shared.config.read().unwrap().clone();
            disable_byok(&mut cfg);
            Ok(cfg)
        };
        match update_res {
            Ok(updated_cfg) => {
                *shared.config.write().unwrap() = updated_cfg;
                let (norm, _) = shared.resolve_byok_config();
                *shared.byok_cfg.write().unwrap() = norm;
                return json_response(StatusCode::OK, json!({ "ok": true, "enabled": false }));
            }
            Err(e) => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": { "type": "byok_disable_failed", "message": e.to_string() } }),
                );
            }
        }
    }

    if path == "/teamproxy/byok/rotate" {
        let mut fresh_key = String::new();
        let update_res = if let Some(ref cfg_path) = shared.config_path {
            atomic_config_update(cfg_path, pool, |cfg| {
                fresh_key = rotate_byok_key(cfg);
                Ok(())
            })
        } else {
            let mut cfg = shared.config.read().unwrap().clone();
            fresh_key = rotate_byok_key(&mut cfg);
            Ok(cfg)
        };
        match update_res {
            Ok(updated_cfg) => {
                *shared.config.write().unwrap() = updated_cfg;
                let (norm, _) = shared.resolve_byok_config();
                *shared.byok_cfg.write().unwrap() = norm;
                return json_response(
                    StatusCode::OK,
                    json!({ "ok": true, "apiKey": fresh_key }),
                );
            }
            Err(e) => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": { "type": "byok_rotate_failed", "message": e.to_string() } }),
                );
            }
        }
    }

    if path == "/teamproxy/reload" {
        let res = shared.warmup.refresh_quota_all().await;
        if res.get("unavailable").and_then(|v| v.as_bool()) == Some(true) {
            return json_response(
                StatusCode::CONFLICT,
                json!({ "error": { "type": "quota_reload_unavailable", "message": "No request has flowed through the proxy yet." } }),
            );
        }
        return json_response(StatusCode::OK, res);
    }

    if path == "/teamproxy/use/auto" {
        let released = shared.account_manager.release_manual();
        let status = shared.account_manager.get_status(true);
        let current = status.get("currentAccount").cloned().unwrap_or(Value::Null);
        return json_response(
            StatusCode::OK,
            json!({ "ok": true, "released": released, "current": current }),
        );
    }

    // Parse `/teamproxy/accounts/<n>/{enable|disable|priority|use|remove}`
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    if parts.len() != 4 || parts[0] != "teamproxy" || parts[1] != "accounts" {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": { "type": "not_found_error", "message": "Unknown teamproxy resource." } }),
        );
    }
    let Ok(n) = parts[2].parse::<usize>() else {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": { "type": "not_found_error", "message": "Invalid account number." } }),
        );
    };
    let action = parts[3];
    if !matches!(action, "enable" | "disable" | "priority" | "use" | "remove") || n == 0 {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": { "type": "not_found_error", "message": "Unknown teamproxy action." } }),
        );
    }

    let all = shared.account_manager.list_all_accounts();
    let Some(acct) = all.get(n - 1).cloned() else {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": { "type": "not_found_error", "message": format!("No account number {n}.") } }),
        );
    };

    let raw_body = read_bounded_body(req.into_body(), 16 * 1024).await.unwrap_or_default();
    let body_json: Value = if raw_body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice(&raw_body) {
            Ok(v) => v,
            Err(_) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": { "type": "invalid_request_error", "message": "Invalid JSON body." } }),
                );
            }
        }
    };

    // Guard stale UI selections via `name` -> 409 account_changed.
    if let Some(expected_name) = body_json.get("name").and_then(|v| v.as_str()) {
        if expected_name != acct.name {
            return json_response(
                StatusCode::CONFLICT,
                json!({ "error": "account_changed", "n": n, "name": acct.name }),
            );
        }
    }

    if action == "use" {
        let verdict = shared.account_manager.use_account(&acct.name);
        if !verdict.ok {
            return json_response(
                StatusCode::CONFLICT,
                json!({
                    "error": "account_unusable",
                    "n": n,
                    "name": acct.name,
                    "reason": verdict.reason,
                }),
            );
        }
        return json_response(
            StatusCode::OK,
            json!({ "ok": true, "n": n, "name": acct.name, "manual": true }),
        );
    }

    let prio_edit = if action == "priority" {
        let Some(p_val) = body_json.get("priority") else {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({ "error": { "type": "invalid_request_error", "message": "Send {\"priority\": <number|\"top\"|\"auto\">}." } }),
            );
        };
        let Some(parsed) = parse_priority(p_val) else {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({ "error": { "type": "invalid_request_error", "message": "Invalid priority value." } }),
            );
        };
        Some(parsed)
    } else {
        None
    };

    let mut tied_names = Vec::new();
    let mut after_enabled = None;
    let mut after_priority = None;
    let update_res = if let Some(ref cfg_path) = shared.config_path {
        atomic_config_update(cfg_path, pool, |cfg| {
            let Some(idx) = cfg.accounts.iter().position(|a| a.name == acct.name) else {
                return Err(anyhow!("Account \"{}\" is not in the config.", acct.name));
            };
            if action == "remove" {
                cfg.accounts.remove(idx);
            } else {
                apply_account_action_to_config(&mut cfg.accounts, idx, action, prio_edit.as_ref());
                tied_names = tied_with(&cfg.accounts, idx);
                after_enabled = Some(cfg.accounts[idx].enabled != Some(false));
                after_priority = cfg.accounts[idx].priority;
            }
            Ok(())
        })
    } else {
        let mut cfg = shared.config.read().unwrap().clone();
        if let Some(idx) = cfg.accounts.iter().position(|a| a.name == acct.name) {
            if action == "remove" {
                cfg.accounts.remove(idx);
            } else {
                apply_account_action_to_config(&mut cfg.accounts, idx, action, prio_edit.as_ref());
                tied_names = tied_with(&cfg.accounts, idx);
                after_enabled = Some(cfg.accounts[idx].enabled != Some(false));
                after_priority = cfg.accounts[idx].priority;
            }
        }
        Ok(cfg)
    };

    match update_res {
        Ok(updated_cfg) => {
            shared.account_manager.sync_accounts_from_disk(&updated_cfg);
            *shared.config.write().unwrap() = updated_cfg;
            json_response(
                StatusCode::OK,
                json!({
                    "ok": true,
                    "n": n,
                    "name": acct.name,
                    "enabled": after_enabled,
                    "priority": after_priority,
                    "tiedWith": tied_names,
                }),
            )
        }
        Err(e) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": { "type": "account_action_failed", "message": e.to_string() } }),
        ),
    }
}

// ── Untouched raw relay (`/v1/oauth/token`) ──────────────────────────────

async fn relay_raw(
    shared: &ServerShared,
    method: Method,
    target: &str,
    headers: &HeaderMap,
    body: Vec<u8>,
) -> Response<BoxBody> {
    let upstream = shared.config.read().unwrap().effective_upstream();
    let url = format!("{}{}", upstream.trim_end_matches('/'), target);
    let mut req = shared.http_client.request(method, &url);
    for (k, v) in headers {
        let lower = k.as_str();
        if is_hop_by_hop(lower) || lower == "accept-encoding" || lower == "content-length" {
            continue;
        }
        req = req.header(k, v);
    }
    if !body.is_empty() {
        req = req.body(body);
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let mut builder = Response::builder().status(status);
            for (k, v) in resp.headers() {
                let lower = k.as_str();
                if is_hop_by_hop(lower) || lower == "content-encoding" || lower == "content-length" {
                    continue;
                }
                builder = builder.header(k, v);
            }
            let bytes = resp.bytes().await.unwrap_or_default();
            builder.body(full_body(bytes)).unwrap()
        }
        Err(e) => json_response(
            StatusCode::BAD_GATEWAY,
            json!({ "error": { "type": "api_error", "message": format!("OAuth relay failed: {e}") } }),
        ),
    }
}

// ── Main proxied request forwarding loop ─────────────────────────────────

async fn forward_request(
    shared: Arc<ServerShared>,
    method: Method,
    target: String,
    orig_headers: HeaderMap,
    orig_body: Vec<u8>,
    conn_id: &str,
    is_byok: bool,
) -> Response<BoxBody> {
    let cfg = shared.config.read().unwrap().clone();
    let pool = cfg.pool_kind();
    let replay_safe = matches!(method, Method::GET | Method::HEAD | Method::OPTIONS);
    let queue_timeout_ms = cfg.overflow_queue_timeout_ms.unwrap_or(15_000);
    let rate_limit_failovers = cfg.rate_limit_failovers.unwrap_or(1);
    let stream_recovery = cfg.stream_recovery.unwrap_or(pool == PoolKind::Anthropic)
        && pool == PoolKind::Anthropic;
    let continuity_enabled = cfg.continuity_mode.unwrap_or(pool == PoolKind::Codex) && !is_byok;
    let continuity_max_wait_ms = cfg.continuity_max_wait_ms.unwrap_or(900_000);
    let continuity_max_sleep_ms = cfg.continuity_max_sleep_ms.unwrap_or(30_000);
    let reset_credits_cfg = CodexResetCreditsConfig::from_config(&cfg);
    let session_affinity = cfg.session_affinity.unwrap_or(true);

    // Extract requested model from JSON body (if any) and plan fallback queue.
    let mut current_body = orig_body;
    let mut current_model: Option<String> = serde_json::from_slice::<Value>(&current_body)
        .ok()
        .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(str::to_string));
    let mut fallback_queue: Vec<String> = current_model
        .as_deref()
        .map(|m| AccountManager::resolve_model_fallbacks(cfg.model_fallbacks.as_ref(), m))
        .unwrap_or_default();

    let affinity_key = if !session_affinity {
        None
    } else {
        match pool {
            PoolKind::Agy => agy_affinity_key(&target, &current_body)
                .or_else(|| Some(conn_id.to_string())),
            PoolKind::Grok => grok_affinity_key(&target, &orig_headers)
                .or_else(|| Some(conn_id.to_string())),
            _ => Some(conn_id.to_string()),
        }
    };

    let continuity_deadline = if continuity_enabled && continuity_max_wait_ms > 0 {
        Some(now_ms() + continuity_max_wait_ms as i64)
    } else {
        None
    };

    let mut exclude = HashSet::<u64>::new();
    let mut tried_non_exhaustion_429 = 0usize;
    let mut tried_capacity = HashSet::<u64>::new();
    let mut auth401 = HashMap::<u64, i64>::new();
    let mut reset_credit_pass_spent = false;
    let mut last_429: Option<(StatusCode, HeaderMap, Bytes)> = None;
    let max_loops = (shared.account_manager.account_count().max(1) * 4) + 8;

    for _ in 0..max_loops {
        let mut eff_exclude = exclude.clone();
        eff_exclude.extend(&tried_capacity);
        let ex_opt = (!eff_exclude.is_empty()).then_some(&eff_exclude);

        // AGY metadata endpoints (`fetchAvailableModels`, `loadCodeAssist`) carry no `model`
        // field; prefer a Gemini-usable account so clients see healthy quota & catalog, and
        // fall back to any non-errored account if every account's Gemini quota is exhausted
        // (preserving 3p Claude/GPT sessions).
        let agy_meta_prefer_gemini =
            pool == PoolKind::Agy && current_model.is_none() && !is_agy_inference_path(&target);
        let primary_model = if agy_meta_prefer_gemini {
            Some("gemini")
        } else {
            current_model.as_deref()
        };
        let mut acquired = shared
            .account_manager
            .acquire_account(
                ex_opt,
                queue_timeout_ms,
                affinity_key.as_deref(),
                primary_model,
                None,
            )
            .await;
        if acquired.is_none() && agy_meta_prefer_gemini {
            acquired = shared
                .account_manager
                .acquire_account(
                    ex_opt,
                    queue_timeout_ms,
                    affinity_key.as_deref(),
                    None,
                    None,
                )
                .await;
        }

        let Some(acct) = acquired else {
            // 1. Codex automatic reset-credit redemption (fleet policy) before fallback / fail-fast.
            if pool == PoolKind::Codex && reset_credits_cfg.enabled && !reset_credit_pass_spent {
                let cands = shared
                    .account_manager
                    .rank_codex_reset_credit_candidates(&reset_credits_cfg, current_model.as_deref());
                if !cands.is_empty() {
                    reset_credit_pass_spent = true;
                    let mut redeemed = false;
                    for cand in cands {
                        shared.account_manager.mark_reset_credit_pending(cand.id);
                        shared.warmup.save_quota_snapshot_now();
                        let outcome = consume_codex_reset_credit(
                            &cand.credential,
                            cand.account_id.as_deref(),
                            &cfg.effective_upstream(),
                            reset_credits_cfg.timeout_ms,
                            None,
                        )
                        .await;
                        let kind = classify_reset_credit_outcome(&outcome);
                        let applied = shared
                            .account_manager
                            .apply_reset_credit_outcome(cand.id, &outcome);
                        shared.warmup.save_quota_snapshot_now();
                        if applied {
                            exclude.remove(&cand.id);
                            redeemed = true;
                            break;
                        }
                        if kind != ResetCreditOutcomeKind::NoSpend {
                            break;
                        }
                    }
                    if redeemed {
                        continue;
                    }
                }
            }

            // 2. Model fallback chain if every account is blocked for current_model.
            if !fallback_queue.is_empty() {
                let next_model = fallback_queue.remove(0);
                if let Ok(mut json_body) = serde_json::from_slice::<Value>(&current_body) {
                    if let Some(obj) = json_body.as_object_mut() {
                        obj.insert("model".to_string(), Value::String(next_model.clone()));
                        if let Ok(rewritten) = serde_json::to_vec(&json_body) {
                            current_body = rewritten;
                            current_model = Some(next_model);
                            exclude.clear();
                            continue;
                        }
                    }
                }
            }

            // 3. Continuity sleep vs fleet-wide fail-fast.
            if let Some(deadline) = continuity_deadline {
                let remaining_ms = deadline - now_ms();
                let recovery = shared
                    .account_manager
                    .soonest_recovery_ms(current_model.as_deref());
                let fail_fast = recovery.as_ref().is_some_and(|&(rec_ms, _)| rec_ms > remaining_ms);
                if !fail_fast && remaining_ms > 0 {
                    let sleep_ms = recovery
                        .map(|(ms, _)| ms.clamp(200, continuity_max_sleep_ms as i64))
                        .unwrap_or(1000)
                        .min(remaining_ms) as u64;
                    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                    exclude.clear();
                    continue;
                }
            }

            // 4. Dead end: replay saved upstream 429, else format pool-native 429/401.
            if let Some((st, hdrs, bytes)) = last_429 {
                let mut builder = Response::builder().status(st);
                for (k, v) in &hdrs {
                    if !is_hop_by_hop(k.as_str())
                        && k.as_str() != "content-encoding"
                        && k.as_str() != "content-length"
                    {
                        builder = builder.header(k, v);
                    }
                }
                return builder.body(full_body(bytes)).unwrap();
            }
            if !auth401.is_empty() {
                return match pool {
                    PoolKind::Agy => json_response(
                        StatusCode::UNAUTHORIZED,
                        agy_auth_error_body("TeamAgy: every account failed authentication."),
                    ),
                    _ => json_response(
                        StatusCode::UNAUTHORIZED,
                        json!({ "error": { "type": "authentication_error", "message": "Every pooled account failed authentication." } }),
                    ),
                };
            }
            let (rec_ms, plan_type) = shared
                .account_manager
                .soonest_recovery_ms(current_model.as_deref())
                .unwrap_or((60_000, None));
            let retry_secs = ((rec_ms + 999) / 1000).max(1) as u64;
            return match pool {
                PoolKind::Codex => {
                    let resets_at = (now_ms() + rec_ms) / 1000;
                    json_response_with_retry(
                        StatusCode::TOO_MANY_REQUESTS,
                        codex_usage_limit_body(
                            &format!("You've hit your usage limit. Try again in {retry_secs}s."),
                            plan_type.as_deref(),
                            Some(resets_at),
                        ),
                        retry_secs,
                    )
                }
                PoolKind::Agy => {
                    let agy_secs = shared
                        .account_manager
                        .agy_recovery_ms(current_model.as_deref())
                        .map(|ms| ((ms + 999) / 1000).max(1) as u64)
                        .unwrap_or(retry_secs);
                    json_response_with_retry(
                        StatusCode::TOO_MANY_REQUESTS,
                        agy_exhausted_body(agy_secs),
                        agy_secs,
                    )
                }
                PoolKind::Grok => json_response_with_retry(
                    StatusCode::TOO_MANY_REQUESTS,
                    grok_exhausted_body(retry_secs),
                    retry_secs,
                ),
                _ => json_response_with_retry(
                    StatusCode::TOO_MANY_REQUESTS,
                    json!({
                        "error": {
                            "type": "rate_limit_error",
                            "message": format!("All accounts exhausted. Retry after {retry_secs}s.")
                        }
                    }),
                    retry_secs,
                ),
            };
        };

        // Ensure OAuth token is fresh before dispatching.
        let _ = shared.account_manager.ensure_token_fresh(acct.id, false).await;
        let mut live_cred = shared
            .account_manager
            .list_all_accounts()
            .into_iter()
            .find(|a| a.id == acct.id)
            .map(|a| a.credential)
            .unwrap_or_else(|| acct.credential.clone());

        // Same-account 401 refresh retry loop (keeps slot).
        let mut refreshed_on_401 = false;
        let outcome = loop {
            let dispatched_at = now_ms();
            let attempt_body = if pool == PoolKind::Agy {
                rewrite_agy_project(
                    current_body.clone(),
                    acct.project_id.as_deref(),
                    is_agy_inference_path(&target),
                )
            } else {
                current_body.clone()
            };

            let send_res = send_upstream_request(
                &shared,
                &cfg,
                pool,
                &method,
                &target,
                &orig_headers,
                attempt_body,
                &acct,
                &live_cred,
            )
            .await;

            match send_res {
                Err(err) => break AttemptOutcome::NetworkError(err.to_string()),
                Ok(resp) => {
                    let status = resp.status();
                    let resp_headers = resp.headers().clone();

                    // 401 handling: one forced refresh retry (unless refresh_unhelpful), then evidence rule.
                    if status == StatusCode::UNAUTHORIZED {
                        let body_bytes = resp.bytes().await.unwrap_or_default();
                        if !refreshed_on_401
                            && acct.account_type == "oauth"
                            && pool != PoolKind::Cursor
                            && !shared.account_manager.is_refresh_unhelpful(acct.id)
                        {
                            refreshed_on_401 = true;
                            if let Ok(Some(new_toks)) =
                                shared.account_manager.ensure_token_fresh(acct.id, true).await
                            {
                                live_cred = new_toks.access_token;
                                continue;
                            }
                        }
                        if refreshed_on_401 {
                            shared.account_manager.mark_refresh_unhelpful(acct.id);
                        }
                        if pool == PoolKind::Codex {
                            shared.account_manager.end_if_cancellation_passed(acct.id);
                        }
                        break AttemptOutcome::Auth401 {
                            dispatched_at,
                            headers: resp_headers,
                            body: body_bytes,
                        };
                    }

                    // 429 handling
                    if status == StatusCode::TOO_MANY_REQUESTS {
                        let body_bytes = resp.bytes().await.unwrap_or_default();
                        break AttemptOutcome::RateLimited429 {
                            headers: resp_headers,
                            body: body_bytes,
                        };
                    }

                    // 404 model entitlement check (Anthropic)
                    if status == StatusCode::NOT_FOUND && pool == PoolKind::Anthropic {
                        let body_bytes = resp.bytes().await.unwrap_or_default();
                        let text = String::from_utf8_lossy(&body_bytes);
                        if is_anthropic_model_not_found(&text, current_model.as_deref()) {
                            break AttemptOutcome::ModelNotFound404 {
                                headers: resp_headers,
                                body: body_bytes,
                            };
                        }
                        break AttemptOutcome::BufferedPassThrough {
                            status,
                            headers: resp_headers,
                            body: body_bytes,
                        };
                    }

                    // 400 Codex unsupported model quarantine (fail closed — never replay original POST).
                    if status == StatusCode::BAD_REQUEST && pool == PoolKind::Codex {
                        let body_bytes = resp.bytes().await.unwrap_or_default();
                        let text = String::from_utf8_lossy(&body_bytes);
                        if text.contains("model_not_found") || text.contains("not supported") {
                            if let Some(ref m) = current_model {
                                shared.account_manager.mark_model_unsupported(
                                    acct.id,
                                    m,
                                    CODEX_MODEL_UNSUPPORTED_TTL_MS,
                                );
                            }
                        }
                        break AttemptOutcome::BufferedPassThrough {
                            status,
                            headers: resp_headers,
                            body: body_bytes,
                        };
                    }

                    // 5xx handling (check Codex explicit overload 503 before no-replay rule).
                    if status.is_server_error() {
                        let body_bytes = resp.bytes().await.unwrap_or_default();
                        if pool == PoolKind::Codex && status == StatusCode::SERVICE_UNAVAILABLE {
                            let code = serde_json::from_slice::<Value>(&body_bytes)
                                .ok()
                                .and_then(|v| {
                                    v.get("error")
                                        .and_then(|e| e.get("code"))
                                        .and_then(|c| c.as_str())
                                        .map(str::to_string)
                                });
                            if is_codex_overload_code(code.as_deref()) {
                                break AttemptOutcome::ExplicitCapacity503 {
                                    headers: resp_headers,
                                    body: body_bytes,
                                };
                            }
                        }
                        break AttemptOutcome::ServerError5xx {
                            status,
                            headers: resp_headers,
                            body: body_bytes,
                        };
                    }

                    // Success (or other 4xx pass-through)
                    if status.is_success() {
                        if !auth401.is_empty() {
                            shared.account_manager.note_auth_accepted(acct.id, &auth401);
                        }
                        shared.account_manager.mark_account_success(acct.id);
                    }
                    shared
                        .account_manager
                        .update_quota(acct.id, &resp_headers, Some(status.as_u16()));

                    // Commit Anthropic warmup template on genuine POST /v1/messages (never BYOK).
                    if status.is_success()
                        && pool == PoolKind::Anthropic
                        && !is_byok
                        && method == Method::POST
                        && target.split('?').next() == Some("/v1/messages")
                    {
                        if let Some(ref model) = current_model {
                            let ver = orig_headers
                                .get("anthropic-version")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("2023-06-01");
                            let beta = orig_headers
                                .get("anthropic-beta")
                                .and_then(|v| v.to_str().ok());
                            let sys = serde_json::from_slice::<Value>(&current_body)
                                .ok()
                                .and_then(|v| v.get("system").cloned());
                            let elicits_mw = resp_headers
                                .keys()
                                .any(|k| k.as_str().starts_with("anthropic-ratelimit-unified-7d_"));
                            shared.warmup.commit_probe_template(model, ver, beta, sys, elicits_mw);
                        }
                    }

                    let ct = resp_headers
                        .get("content-type")
                        .and_then(|v| v.to_str().ok());
                    if is_event_stream(ct) {
                        break AttemptOutcome::StreamResponse {
                            status,
                            headers: resp_headers,
                            response: resp,
                        };
                    } else {
                        match resp.bytes().await {
                            Ok(bytes) => {
                                break AttemptOutcome::BufferedPassThrough {
                                    status,
                                    headers: resp_headers,
                                    body: bytes,
                                }
                            }
                            Err(e) => break AttemptOutcome::NetworkError(e.to_string()),
                        }
                    }
                }
            }
        };

        // Release slot before handling failover or returning buffered response.
        // For streaming responses, we pass slot release into the stream task so inflight stays accurate!
        match outcome {
            AttemptOutcome::StreamResponse {
                status,
                headers,
                response,
            } => {
                if !stream_recovery {
                    // Direct raw SSE passthrough (Codex / Agy / Grok / streamRecovery=false).
                    let (tx, rx) = mpsc::channel::<std::result::Result<Frame<Bytes>, Infallible>>(32);
                    let am = shared.account_manager.clone();
                    let warmup = shared.warmup.clone();
                    let acct_id = acct.id;
                    let refresh_agy_on_end = status.is_success()
                        && pool == PoolKind::Agy
                        && is_agy_inference_path(&target);
                    tokio::spawn(async move {
                        let mut stream = response.bytes_stream();
                        while let Some(item) = stream.next().await {
                            match item {
                                Ok(chunk) => {
                                    if tx.send(Ok(Frame::data(chunk))).await.is_err() {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        am.release_account(acct_id);
                        if refresh_agy_on_end {
                            warmup.maybe_refresh_agy_quota(acct_id);
                        }
                    });
                    return build_stream_response(status, &headers, rx);
                }

                // Anthropic streamRecovery: deferred headers until first complete SSE frame!
                let mut stream = response.bytes_stream();
                let mut framer = SseFramer::default();
                let mut first_frame: Option<Vec<u8>> = None;
                let mut pre_stream_err = false;
                while let Some(item) = stream.next().await {
                    match item {
                        Ok(chunk) => {
                            if let Some(frame) = framer.push(&chunk) {
                                first_frame = Some(frame);
                                break;
                            }
                        }
                        Err(_) => {
                            pre_stream_err = true;
                            break;
                        }
                    }
                }
                let Some(initial_bytes) = first_frame else {
                    shared.account_manager.release_account(acct.id);
                    if pre_stream_err || !framer.saw_terminal {
                        if replay_safe {
                            exclude.insert(acct.id);
                            continue;
                        }
                        return json_response_with_retry(
                            StatusCode::from_u16(529).unwrap(),
                            json!({
                                "type": "error",
                                "error": {
                                    "type": "overloaded_error",
                                    "message": "Upstream stream failed after dispatch. Request was not replayed; please retry."
                                }
                            }),
                            5,
                        );
                    }
                    // Empty clean stream
                    return build_buffered_response(status, &headers, Bytes::from(framer.take_pending()));
                };

                let (tx, rx) = mpsc::channel::<std::result::Result<Frame<Bytes>, Infallible>>(32);
                let am = shared.account_manager.clone();
                let acct_id = acct.id;
                tokio::spawn(async move {
                    if tx.send(Ok(Frame::data(Bytes::from(initial_bytes)))).await.is_err() {
                        am.release_account(acct_id);
                        return;
                    }
                    let mut stream_err = false;
                    while let Some(item) = stream.next().await {
                        match item {
                            Ok(chunk) => {
                                if let Some(out) = framer.push(&chunk) {
                                    if tx.send(Ok(Frame::data(Bytes::from(out)))).await.is_err() {
                                        am.release_account(acct_id);
                                        return;
                                    }
                                }
                            }
                            Err(_) => {
                                stream_err = true;
                                break;
                            }
                        }
                    }
                    if stream_err || !framer.saw_terminal {
                        let synth = sse_error_event(if stream_err {
                            "Upstream stream interrupted mid-response."
                        } else {
                            "Upstream stream ended before terminal event."
                        });
                        let _ = tx.send(Ok(Frame::data(Bytes::from(synth)))).await;
                    }
                    am.release_account(acct_id);
                });
                return build_stream_response(status, &headers, rx);
            }
            AttemptOutcome::BufferedPassThrough {
                status,
                headers,
                body,
            } => {
                shared.account_manager.release_account(acct.id);
                if status.is_success() && pool == PoolKind::Agy && is_agy_inference_path(&target) {
                    shared.warmup.maybe_refresh_agy_quota(acct.id);
                }
                let body = if pool == PoolKind::Agy
                    && status.is_success()
                    && is_agy_fetch_models_path(&target)
                {
                    let preserved = shared.agy_model_catalog.lock().unwrap().preserve_response(
                        &body,
                        now_ms(),
                        AGY_MODEL_CATALOG_TTL_MS,
                    );
                    if let Some((merged_bytes, restored)) = preserved {
                        tracing::warn!(
                            "[TeamAgy] fetchAvailableModels 응답에서 누락된 모델 {restored}개를 직전 정상 카탈로그에서 보전했습니다."
                        );
                        Bytes::from(merged_bytes)
                    } else {
                        body
                    }
                } else {
                    body
                };
                return build_buffered_response(status, &headers, body);
            }
            AttemptOutcome::Auth401 {
                dispatched_at,
                headers,
                body,
            } => {
                shared.account_manager.release_account(acct.id);
                exclude.insert(acct.id);
                auth401.insert(acct.id, dispatched_at);
                // If no other accounts remain, loop exits cleanly; also save last 401 if needed.
                if shared.account_manager.account_count() <= exclude.len() {
                    return build_buffered_response(StatusCode::UNAUTHORIZED, &headers, body);
                }
                continue;
            }
            AttemptOutcome::ModelNotFound404 { headers, body } => {
                shared.account_manager.release_account(acct.id);
                if let Some(ref m) = current_model {
                    shared.account_manager.mark_model_unsupported(
                        acct.id,
                        m,
                        ANTHROPIC_MODEL_NOT_FOUND_TTL_MS,
                    );
                }
                exclude.insert(acct.id);
                if shared.account_manager.account_count() <= exclude.len() && fallback_queue.is_empty() {
                    return build_buffered_response(StatusCode::NOT_FOUND, &headers, body);
                }
                continue;
            }
            AttemptOutcome::ExplicitCapacity503 { headers, body } => {
                shared.account_manager.release_account(acct.id);
                tried_capacity.insert(acct.id);
                if let Some(ref m) = current_model {
                    shared.account_manager.mark_capacity_cooldown(acct.id, m, 30_000);
                }
                if shared.account_manager.account_count() <= tried_capacity.len() {
                    return build_buffered_response(StatusCode::SERVICE_UNAVAILABLE, &headers, body);
                }
                continue;
            }
            AttemptOutcome::RateLimited429 { headers, body } => {
                shared.account_manager.release_account(acct.id);
                shared
                    .account_manager
                    .update_quota(acct.id, &headers, Some(429));
                last_429 = Some((StatusCode::TOO_MANY_REQUESTS, headers.clone(), body.clone()));

                if pool == PoolKind::Agy {
                    let cls = classify_agy_429(&body);
                    let grp = agy_model_group(current_model.as_deref());
                    let near_limit = grp
                        .is_some_and(|g| shared.account_manager.agy_group_near_limit(acct.id, g));
                    let exhausted =
                        grp.is_some() && is_agy_inference_path(&target) && (!cls.capacity || near_limit);
                    if exhausted {
                        if let Some(g) = grp {
                            if cls.capacity && near_limit {
                                let _ = shared.account_manager.block_agy_group_until_reset(
                                    acct.id,
                                    g,
                                );
                            }
                            let ms = cls
                                .retry_delay_ms
                                .unwrap_or(AGY_EXHAUSTED_FALLBACK_MS)
                                .clamp(1000, 7 * 24 * 60 * 60 * 1000);
                            shared.account_manager.block_agy_group(acct.id, g, ms);
                            shared.warmup.save_quota_snapshot_now();
                            shared
                                .warmup
                                .refresh_agy_account_in_background(acct.id, Some(g.to_string()));
                        }
                        exclude.insert(acct.id);
                        continue;
                    }
                    tried_non_exhaustion_429 += 1;
                    if tried_non_exhaustion_429 <= rate_limit_failovers {
                        exclude.insert(acct.id);
                        continue;
                    }
                    return build_buffered_response(StatusCode::TOO_MANY_REQUESTS, &headers, body);
                }

                if pool == PoolKind::Grok {
                    if is_grok_inference_path(&target) {
                        let secs = parse_retry_after_secs(
                            &headers,
                            (GROK_EXHAUSTED_FALLBACK_MS / 1000) as u64,
                            7 * 24 * 3600,
                        );
                        shared.account_manager.mark_rate_limited(acct.id, secs);
                        exclude.insert(acct.id);
                        continue;
                    }
                    return build_buffered_response(StatusCode::TOO_MANY_REQUESTS, &headers, body);
                }

                if pool == PoolKind::Gateway {
                    let secs = parse_retry_after_secs(&headers, 30, 300);
                    shared.account_manager.mark_rate_limited(acct.id, secs);
                    exclude.insert(acct.id);
                    continue;
                }

                // Anthropic & Codex 429 classification
                let model_exhausted =
                    shared
                        .account_manager
                        .is_model_exhausted(acct.id, current_model.as_deref());
                let exhausted = shared.account_manager.is_exhausted(acct.id);

                if model_exhausted && !exhausted {
                    // Model-scoped weekly limit (7d_oi): fail over without globally throttling account.
                    exclude.insert(acct.id);
                    continue;
                }

                if exhausted {
                    let retry_secs = parse_retry_after_secs(&headers, 60, 300);
                    shared.account_manager.mark_rate_limited(acct.id, retry_secs);

                    // Codex account-policy reset credit: redeem and retry same account once.
                    if pool == PoolKind::Codex
                        && reset_credits_cfg.enabled
                        && reset_credits_cfg.policy == "account"
                        && !reset_credit_pass_spent
                    {
                        reset_credit_pass_spent = true;
                        shared.account_manager.mark_reset_credit_pending(acct.id);
                        shared.warmup.save_quota_snapshot_now();
                        let outcome = consume_codex_reset_credit(
                            &live_cred,
                            acct.account_id.as_deref(),
                            &cfg.effective_upstream(),
                            reset_credits_cfg.timeout_ms,
                            None,
                        )
                        .await;
                        let applied = shared
                            .account_manager
                            .apply_reset_credit_outcome(acct.id, &outcome);
                        shared.warmup.save_quota_snapshot_now();
                        if applied {
                            continue;
                        }
                    }

                    exclude.insert(acct.id);
                    continue;
                }

                // Non-exhaustion 429: try up to `rateLimitFailovers` alternate accounts, do not poison account.
                tried_non_exhaustion_429 += 1;
                if tried_non_exhaustion_429 <= rate_limit_failovers {
                    exclude.insert(acct.id);
                    continue;
                }
                if !is_byok {
                    let cd_secs = parse_retry_after_secs(&headers, 5, 30);
                    let mut cd = shared.shared_cooldown_until.lock().unwrap();
                    *cd = (*cd).max(now_ms() + cd_secs as i64 * 1000);
                }
                return build_buffered_response(StatusCode::TOO_MANY_REQUESTS, &headers, body);
            }
            AttemptOutcome::ServerError5xx {
                status,
                headers,
                body,
            } => {
                shared.account_manager.release_account(acct.id);
                if replay_safe {
                    exclude.insert(acct.id);
                    if shared.account_manager.account_count() > exclude.len() {
                        continue;
                    }
                    return build_buffered_response(status, &headers, body);
                }
                // Non-idempotent POST: NEVER replay 5xx! Return complete overloaded_error.
                return json_response(
                    status,
                    json!({
                        "type": "error",
                        "error": {
                            "type": "overloaded_error",
                            "message": format!("Upstream overloaded (HTTP {}). Request was not replayed.", status.as_u16())
                        }
                    }),
                );
            }
            AttemptOutcome::NetworkError(msg) => {
                shared.account_manager.release_account(acct.id);
                if replay_safe {
                    exclude.insert(acct.id);
                    if shared.account_manager.account_count() > exclude.len() {
                        continue;
                    }
                }
                return json_response(
                    StatusCode::BAD_GATEWAY,
                    json!({
                        "type": "error",
                        "error": {
                            "type": "api_error",
                            "message": format!("Upstream connection failed after dispatch. Request was not replayed. ({msg})")
                        }
                    }),
                );
            }
        }
    }

    json_response_with_retry(
        StatusCode::TOO_MANY_REQUESTS,
        json!({ "error": { "type": "rate_limit_error", "message": "No eligible account available." } }),
        5,
    )
}

enum AttemptOutcome {
    StreamResponse {
        status: StatusCode,
        headers: HeaderMap,
        response: reqwest::Response,
    },
    BufferedPassThrough {
        status: StatusCode,
        headers: HeaderMap,
        body: Bytes,
    },
    Auth401 {
        dispatched_at: i64,
        headers: HeaderMap,
        body: Bytes,
    },
    ModelNotFound404 {
        headers: HeaderMap,
        body: Bytes,
    },
    ExplicitCapacity503 {
        headers: HeaderMap,
        body: Bytes,
    },
    RateLimited429 {
        headers: HeaderMap,
        body: Bytes,
    },
    ServerError5xx {
        status: StatusCode,
        headers: HeaderMap,
        body: Bytes,
    },
    NetworkError(String),
}

#[allow(clippy::too_many_arguments)]
async fn send_upstream_request(
    shared: &ServerShared,
    cfg: &TeamProxyConfig,
    pool: PoolKind,
    method: &Method,
    target: &str,
    orig_headers: &HeaderMap,
    body: Vec<u8>,
    acct: &teamproxy_core::account_manager::AcquiredAccount,
    credential: &str,
) -> Result<reqwest::Response> {
    let full_url = if pool == PoolKind::Gateway {
        let acct_base = resolve_account_base_url(
            acct.base_url.as_deref(),
            acct.gateway_preset.as_deref(),
            &cfg.effective_upstream(),
        );
        join_gateway_upstream_url(&acct_base, target)?
    } else {
        let base = if pool == PoolKind::Cursor
            && is_cursor_agent_path(target.split('?').next().unwrap_or(""))
        {
            cfg.cursor_agent_upstream
                .as_deref()
                .unwrap_or(CURSOR_DEFAULT_AGENT_UPSTREAM)
                .trim_end_matches('/')
                .to_string()
        } else {
            cfg.effective_upstream()
        };

        // Codex CLI calls `/codex/responses` and BYOK clients call `/v1/responses` or `/v1/models`;
        // strip leading `/codex` and `/v1` at segment boundaries when base already ends with `/codex`.
        let rel_target = if pool == PoolKind::Codex && base.ends_with("/codex") {
            normalize_codex_upstream_target(target)
        } else {
            target
        };
        format!("{base}{rel_target}")
    };
    let parsed = Url::parse(&full_url)?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(anyhow!("upstream URL must not carry credentials"));
    }

    let mut out_headers = HeaderMap::new();
    for (k, v) in orig_headers {
        let lower = k.as_str();
        if is_hop_by_hop(lower)
            || lower == "accept-encoding"
            || lower == "content-length"
            || lower == "x-api-key"
            || lower == "authorization"
            || (pool == PoolKind::Gateway && lower == "anthropic-api-key")
        {
            continue;
        }
        if pool == PoolKind::Codex && lower == "chatgpt-account-id" {
            continue;
        }
        if pool == PoolKind::Agy
            && matches!(lower, "x-goog-api-key" | "x-goog-user-project")
        {
            continue;
        }
        if matches!(pool, PoolKind::Grok | PoolKind::Cursor) && lower == "cookie" {
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(lower.as_bytes()),
            HeaderValue::from_bytes(v.as_bytes()),
        ) {
            out_headers.insert(hn, hv);
        }
    }

    // Provider-specific auth & identity header injection.
    match pool {
        PoolKind::Anthropic => {
            if acct.account_type == "oauth" {
                out_headers.insert(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&format!("Bearer {credential}"))?,
                );
            } else {
                out_headers.insert(
                    HeaderName::from_static("x-api-key"),
                    HeaderValue::from_str(credential)?,
                );
            }
        }
        PoolKind::Codex => {
            out_headers.insert(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {credential}"))?,
            );
            if let Some(ref aid) = acct.account_id {
                out_headers.insert(
                    HeaderName::from_static("chatgpt-account-id"),
                    HeaderValue::from_str(aid)?,
                );
            }
        }
        PoolKind::Agy => {
            out_headers.insert(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {credential}"))?,
            );
            // Google Cloud Code Assist requires an `antigravity/...` User-Agent (returns 403 otherwise).
            let has_agy_ua = out_headers
                .get(http::header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ua| ua.trim().to_ascii_lowercase().starts_with("antigravity/"));
            if !has_agy_ua {
                let ua = shared
                    .warmup
                    .latest_agy_user_agent()
                    .unwrap_or_else(|| AGY_DEFAULT_USER_AGENT.to_string());
                if let Ok(hv) = HeaderValue::from_str(&ua) {
                    out_headers.insert(http::header::USER_AGENT, hv);
                }
            }
        }
        PoolKind::Cursor => {
            out_headers.insert(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {credential}"))?,
            );
        }
        PoolKind::Grok => {
            out_headers.insert(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {credential}"))?,
            );
            rewrite_grok_identity_headers(
                &mut out_headers,
                acct.account_uuid.as_deref(),
                acct.email.as_deref(),
                acct.team_id.as_deref(),
            );
            if !out_headers.contains_key("x-grok-client-version") {
                let ver = shared
                    .warmup
                    .latest_grok_client_version()
                    .or_else(|| cfg.grok_client_version.clone())
                    .unwrap_or_else(|| GROK_DEFAULT_CLIENT_VERSION.to_string());
                if let Ok(hv) = HeaderValue::from_str(&ver) {
                    out_headers.insert(HeaderName::from_static("x-grok-client-version"), hv);
                }
            }
        }
        PoolKind::Gateway => {
            out_headers.insert(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {credential}"))?,
            );
            if is_openrouter_target(acct.gateway_preset.as_deref(), acct.base_url.as_deref()) {
                if !out_headers.contains_key("http-referer") {
                    let referer = acct
                        .http_referer
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(DEFAULT_OPENROUTER_REFERER);
                    if let Ok(hv) = HeaderValue::from_str(referer) {
                        out_headers.insert(HeaderName::from_static("http-referer"), hv);
                    }
                }
                if !out_headers.contains_key("x-title") {
                    let title = acct
                        .x_title
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(DEFAULT_OPENROUTER_TITLE);
                    if let Ok(hv) = HeaderValue::from_str(title) {
                        out_headers.insert(HeaderName::from_static("x-title"), hv);
                    }
                }
            }
        }
    }

    let mut req = shared.http_client.request(method.clone(), full_url);
    for (k, v) in &out_headers {
        req = req.header(k, v);
    }
    if !body.is_empty() {
        req = req.body(body);
    }
    Ok(req.send().await?)
}

fn build_buffered_response(status: StatusCode, headers: &HeaderMap, body: Bytes) -> Response<BoxBody> {
    let mut builder = Response::builder().status(status);
    for (k, v) in headers {
        let lower = k.as_str();
        if is_hop_by_hop(lower) || lower == "content-encoding" || lower == "content-length" {
            continue;
        }
        builder = builder.header(k, v);
    }
    builder.body(full_body(body)).unwrap()
}

fn build_stream_response(
    status: StatusCode,
    headers: &HeaderMap,
    rx: mpsc::Receiver<std::result::Result<Frame<Bytes>, Infallible>>,
) -> Response<BoxBody> {
    let mut builder = Response::builder().status(status);
    for (k, v) in headers {
        let lower = k.as_str();
        if is_hop_by_hop(lower) || lower == "content-encoding" || lower == "content-length" {
            continue;
        }
        builder = builder.header(k, v);
    }
    let stream = tokio_stream_from_rx(rx);
    let body = BodyExt::boxed(StreamBody::new(stream));
    builder.body(body).unwrap()
}

fn tokio_stream_from_rx(
    rx: mpsc::Receiver<std::result::Result<Frame<Bytes>, Infallible>>,
) -> impl futures_util::Stream<Item = std::result::Result<Frame<Bytes>, Infallible>> {
    futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}

/// Helper to confirm `model_quota_label` is wired cleanly across server + core.
pub fn server_model_quota_label(model: Option<&str>) -> Option<&'static str> {
    model_quota_label(model)
}

fn strip_leading_segment<'a>(target: &'a str, segment: &str) -> &'a str {
    let Some(rest) = target.strip_prefix(segment) else {
        return target;
    };
    if rest.is_empty() || rest.starts_with('/') || rest.starts_with('?') {
        rest
    } else {
        target
    }
}

/// Normalize a Codex upstream target when the configured upstream base already ends with `/codex`:
/// 1. Strip a leading `/codex` segment (if present).
/// 2. Strip a leading `/v1` segment (if present) without touching `/v10` or `/v1beta`.
fn normalize_codex_upstream_target(target: &str) -> &str {
    let after_codex = strip_leading_segment(target, "/codex");
    strip_leading_segment(after_codex, "/v1")
}

#[cfg(test)]
mod tests {
    use super::normalize_codex_upstream_target;

    #[test]
    fn codex_upstream_target_strips_codex_and_v1_at_segment_boundaries() {
        assert_eq!(normalize_codex_upstream_target("/v1/responses"), "/responses");
        assert_eq!(normalize_codex_upstream_target("/v1/models"), "/models");
        assert_eq!(
            normalize_codex_upstream_target("/codex/responses"),
            "/responses"
        );
        assert_eq!(
            normalize_codex_upstream_target("/codex/v1/responses?foo=1"),
            "/responses?foo=1"
        );
        assert_eq!(
            normalize_codex_upstream_target("/v1/responses?a=1"),
            "/responses?a=1"
        );
        assert_eq!(normalize_codex_upstream_target("/codex"), "");
        assert_eq!(normalize_codex_upstream_target("/codex?x=1"), "?x=1");
        assert_eq!(normalize_codex_upstream_target("/v1"), "");
        assert_eq!(normalize_codex_upstream_target("/v1?x=1"), "?x=1");
        assert_eq!(
            normalize_codex_upstream_target("/v10/responses"),
            "/v10/responses"
        );
        assert_eq!(
            normalize_codex_upstream_target("/v1beta/models"),
            "/v1beta/models"
        );
        assert_eq!(
            normalize_codex_upstream_target("/codex2/responses"),
            "/codex2/responses"
        );
        assert_eq!(normalize_codex_upstream_target("/responses"), "/responses");
    }
}
