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
    is_h2_preface_head, serve_cursor_h2_connection, CursorH2Context, PrefixedStream,
};
use crate::cursor_lane::{answer_cursor_lane_http, CursorLane, CursorLaneOptions};
use crate::dot_adapter::{handle_dot_control_endpoint, DotController};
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
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use teamproxy_core::account_manager::{
    AccountManager, AccountMetaChange, AccountMetaEvent, AcquireFailureReason, AgyOAuthClientPair,
    ResetCreditEligibility, ResetCreditRedeemResult, TokenSavePlan, TokenSaveRound,
    ANTHROPIC_MODEL_NOT_FOUND_TTL_MS, CODEX_MODEL_UNSUPPORTED_TTL_MS,
};
use teamproxy_core::byok::{
    admit_byok, apply_byok_request, canonical_byok_pathname, clear_shared_byok_basic_auth,
    constant_time_key_matches,
    disable_byok, enable_byok, ensure_shared_byok_config, format_byok_base_url,
    is_allowed_byok_upstream_path, match_byok_surface, normalize_byok_config_with_shared,
    normalize_prefix, rotate_byok_key, rotate_shared_byok_key, scrub_byok_headers_only,
    set_shared_byok_basic_auth, set_shared_byok_enabled, should_auto_fill_byok_key,
    verify_byok_request_auth_limited, ByokAuthOutcome, NormalizedByokConfig, SharedByokConfig,
    CLIENT_CREDENTIAL_PATHS,
    DEFAULT_BYOK_PREFIX, PREFLIGHT_HEADERS,
};
use teamproxy_core::codex_reset_credits::{
    consume_codex_reset_credit, CodexResetCreditsConfig, ResetCreditOutcomeKind,
};
use teamproxy_core::config::{
    apply_oauth_tokens, atomic_config_update, clear_server_state, find_account_index_by_identity,
    get_quota_cache_path, load_config, now_ms, parse_json_text, persist_refreshed_tokens,
    read_server_state, redact_log_line, stored_oauth_tokens, write_server_state, PersistedTokens,
    PoolKind, RemoteConfig, ServerStateFile, ServerSupervision, TeamProxyConfig,
};
use teamproxy_core::metrics::HostTracker;
use teamproxy_core::providers::agy::{
    agy_affinity_key, agy_auth_error_body, agy_exhausted_body, agy_model_group, classify_agy_429,
    is_agy_fetch_models_path, is_agy_inference_path, resolve_agy_bin, resolve_agy_oauth_client,
    rewrite_agy_project, AgyModelCatalog, ResolvedAgyClient, AGY_DEFAULT_USER_AGENT,
    AGY_EXHAUSTED_FALLBACK_MS, AGY_MODEL_CATALOG_TTL_MS,
};
use teamproxy_core::providers::gateway::{
    check_gateway_request_target, is_openrouter_target, join_gateway_upstream_url,
    resolve_account_base_url,
    DEFAULT_OPENROUTER_REFERER, DEFAULT_OPENROUTER_TITLE,
};
use teamproxy_core::providers::anthropic::{
    is_anthropic_inference_path, is_anthropic_model_not_found, model_quota_label,
};
use teamproxy_core::providers::codex::{
    codex_usage_limit_body, is_codex_inference_path, is_codex_overload_code,
    normalize_codex_request_body, CODEX_ACTOR_AUTHORIZATION_HEADER,
};

/// Marker header the `teamcodex` wrapper sets on its own Codex invocations: local only, never
/// forwarded upstream (canonical `CODEX_INVOCATION_HEADER`).
const CODEX_INVOCATION_HEADER: &str = "x-teamcodex-invocation";
use teamproxy_core::providers::cursor::{
    classify_cursor_failure, is_cursor_agent_path, is_cursor_lane_path, is_cursor_openai_path,
    peek_connect_frame, strip_cursor_lane, ConnectFramePeek, CURSOR_DEFAULT_AGENT_UPSTREAM,
    CURSOR_EXHAUSTED_FALLBACK_MS,
};

/// A first Connect envelope larger than this is not inspected (passed on as data).
const CONNECT_FIRST_FRAME_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Retry hint (s) for a pool answer that clears within seconds on its own — every account at its
/// concurrency limit, or a token refresh that just failed — so a client never sleeps through
/// another account's 7-day reset for it.
const SHORT_RETRY_SECS: u64 = 5;
/// Per-account, per-model cooldown after an Agy capacity / transient refusal (`MODEL_CAPACITY*`,
/// `RATE_LIMIT_EXCEEDED`, pre-response 503 or connect failure) that names no retry delay: long
/// enough for selection and session affinity to move to a healthy account, short enough never
/// to look like a quota block.
const AGY_CAPACITY_COOLDOWN_MS: i64 = 10_000;
/// Upper bound of any Agy block / cooldown taken from an upstream delay (one weekly window).
const AGY_BLOCK_MAX_MS: i64 = 7 * 24 * 60 * 60 * 1000;
use teamproxy_core::providers::grok::{
    grok_affinity_key, grok_exhausted_body, is_grok_inference_path, rewrite_grok_identity_headers,
    GROK_DEFAULT_CLIENT_VERSION, GROK_EXHAUSTED_FALLBACK_MS,
};
use teamproxy_core::server_identity::{
    identity_proof, is_valid_identity_nonce, IDENTITY_PATH, IDENTITY_PROOF_VERSION,
};
use teamproxy_core::sse::{is_event_stream, sse_error_event, SseFramer};
use teamproxy_core::tls::{build_http_client_with_timeouts, HttpTimeouts};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};
use url::Url;
use uuid::Uuid;

pub const TEAMPROXY_VERSION: &str = env!("CARGO_PKG_VERSION");

/// TCP/TLS handshake bound for upstream connections.
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Cursor h2c: TCP + TLS + h2 handshake bound per upstream attempt (no config knob exists for
/// it; a stalled handshake must fail over to the next account well before the response bound).
const CURSOR_H2_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Defaults mirroring the canonical server (`DEFAULT_*` in `src/server.js` / `src/index.js`).
const DEFAULT_MAX_REQUEST_BYTES: usize = 33_554_432;
const DEFAULT_MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_MS: u64 = 5 * 60 * 1000;
const DEFAULT_STREAM_IDLE_TIMEOUT_MS: u64 = 5 * 60 * 1000;
const DEFAULT_REQUEST_BODY_TIMEOUT_MS: u64 = 30_000;
/// Small JSON control bodies (`/teamclaude/*`, `/teamproxy/*`).
const CONTROL_BODY_MAX_BYTES: usize = 16 * 1024;

/// Per-request I/O bounds resolved from the config (non-positive values fall back to defaults).
#[derive(Clone, Copy)]
struct IoLimits {
    max_request_bytes: usize,
    max_response_bytes: usize,
    upstream_response_timeout: Duration,
    stream_idle_timeout: Duration,
    stream_total_timeout: Option<Duration>,
    request_body_timeout: Duration,
}

impl IoLimits {
    fn from_config(cfg: &TeamProxyConfig) -> Self {
        let ms = |v: Option<u64>, d: u64| Duration::from_millis(v.filter(|&n| n > 0).unwrap_or(d));
        Self {
            max_request_bytes: cfg
                .max_request_bytes
                .filter(|&n| n > 0)
                .unwrap_or(DEFAULT_MAX_REQUEST_BYTES),
            max_response_bytes: cfg
                .max_response_bytes
                .filter(|&n| n > 0)
                .unwrap_or(DEFAULT_MAX_RESPONSE_BYTES),
            upstream_response_timeout: ms(
                cfg.upstream_response_timeout_ms,
                DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_MS,
            ),
            stream_idle_timeout: ms(cfg.stream_idle_timeout_ms, DEFAULT_STREAM_IDLE_TIMEOUT_MS),
            stream_total_timeout: cfg
                .stream_total_timeout_ms
                .filter(|&n| n > 0)
                .map(Duration::from_millis),
            request_body_timeout: ms(cfg.request_body_timeout_ms, DEFAULT_REQUEST_BODY_TIMEOUT_MS),
        }
    }
}

/// Response body type. The error side is a real `io::Error` so a relayed stream that breaks
/// mid-response can abort the client connection (truncation is visible, never a clean end).
type BoxBody = http_body_util::combinators::BoxBody<Bytes, std::io::Error>;

/// Channel item feeding a streamed response body.
type StreamItem = std::result::Result<Frame<Bytes>, std::io::Error>;

fn full_body(bytes: impl Into<Bytes>) -> BoxBody {
    Full::new(bytes.into())
        .map_err(|never: Infallible| match never {})
        .boxed()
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

fn draining_response() -> Response<BoxBody> {
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header("content-type", "application/json")
        .header("retry-after", "1")
        .header(http::header::CONNECTION, "close")
        .body(full_body(
            json!({ "error": { "type": "overloaded_error", "message": "Proxy is draining for shutdown." } })
                .to_string(),
        ))
        .unwrap()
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

/// Header names listed in a `Connection` header (RFC 9110 §7.6.1): hop-by-hop for this message.
fn connection_header_names(headers: &HeaderMap) -> HashSet<String> {
    headers
        .get_all(http::header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect()
}

/// Static hop-by-hop list plus the names a `Connection` header made hop-by-hop.
fn is_hop_header(name: &str, dynamic: &HashSet<String>) -> bool {
    is_hop_by_hop(name) || dynamic.contains(name)
}

/// The longest wait an upstream may name (agy's weekly window is the longest real one).
const UPSTREAM_WAIT_CAP_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// `Retry-After` as milliseconds: delta-seconds or an HTTP-date (`0` when absent/unparsable/past),
/// capped at [`UPSTREAM_WAIT_CAP_MS`] (mirrors `parseRetryAfterMs`).
fn parse_retry_after_ms(headers: &HeaderMap, now: i64) -> u64 {
    let Some(raw) = headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return 0;
    };
    let ms: i64 = if let Ok(secs) = raw.parse::<f64>() {
        if secs.is_finite() {
            (secs * 1000.0) as i64
        } else {
            0
        }
    } else if let Ok(date) = chrono::DateTime::parse_from_rfc2822(raw) {
        date.timestamp_millis() - now
    } else {
        0
    };
    (ms.max(0) as u64).min(UPSTREAM_WAIT_CAP_MS)
}

/// `Retry-After` in whole seconds clamped to `[1, max_secs]`, `default_secs` when absent.
fn parse_retry_after_secs(headers: &HeaderMap, default_secs: u64, max_secs: u64) -> u64 {
    let ms = parse_retry_after_ms(headers, now_ms());
    if ms == 0 {
        return default_secs.clamp(1, max_secs);
    }
    ms.div_ceil(1000).clamp(1, max_secs)
}

#[derive(Default)]
struct ByokStats {
    inflight: AtomicUsize,
    admitted: AtomicUsize,
    rejected: AtomicUsize,
    injected: AtomicUsize,
}

impl ByokStats {
    /// Atomically reserve one BYOK in-flight slot through the admission gate (CAS loop), so a
    /// burst cannot all read the same `inflight` and overshoot `maxConcurrent`.
    fn try_reserve(
        &self,
        usable: usize,
        cfg: &NormalizedByokConfig,
    ) -> std::result::Result<(), teamproxy_core::byok::ByokAdmission> {
        let mut rejected = None;
        let res = self
            .inflight
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let adm = admit_byok(usable, cur, cfg);
                if adm.ok {
                    Some(cur + 1)
                } else {
                    rejected = Some(adm);
                    None
                }
            });
        match res {
            Ok(_) => Ok(()),
            Err(_) => Err(rejected.expect("admission verdict recorded on rejection")),
        }
    }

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
    parse_error: Option<String>,
}

fn parse_shared_byok_bytes(bytes: &[u8]) -> std::result::Result<SharedByokConfig, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| redact_log_line(&format!("teamproxy-byok.json UTF-8 error: {e}")))?;
    parse_json_text::<SharedByokConfig>(text)
        .map_err(|e| redact_log_line(&format!("teamproxy-byok.json parse error: {e}")))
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
    /// The port this server is bound to (the one `.server.json` advertises), signed into
    /// `/teamproxy/identity` proofs so an answer relayed from another port never verifies.
    bound_port: u16,
    shared_cooldown_until: Mutex<i64>,
    agy_model_catalog: Mutex<AgyModelCatalog>,
    /// `remote` settings re-read whenever the config file's mtime changes, so
    /// `remote on|off|token --rotate` applies without a restart.
    remote_cache: Mutex<RemoteCache>,
    /// Consecutive counted remote-auth failures (drives [`failure_delay_ms`]).
    remote_failures: AtomicU32,
    /// Cursor pool: the isolated OpenAI lane (`cursorOpenAI.enabled: false` → `None`).
    cursor_lane: Option<Arc<CursorLane>>,
    /// Codex pool: ChatGPT Dot bridge & official `tunnel-client` supervisor (`None` on other pools).
    dot_controller: Option<Arc<DotController>>,
    /// The listener is bound to a loopback address (`proxy.host` 127.0.0.1 / ::1 / localhost):
    /// every caller is local, so the loopback `Host` fence applies to all of them.
    bind_is_loopback: bool,
    /// Newer version a swapped binary is waiting with (`BinaryUpgradeWatcher`), for `/teamproxy/status`.
    pending_upgrade: Mutex<Option<String>>,
    /// Measured supervision mode of this server process, exposed in `/teamproxy/status`.
    supervision: ServerSupervision,
    /// Serializes [`TokenPersister`] write rounds with disk reloads/edits so no writer round
    /// settles — and clears the rotation chain in [`AccountManager`] — between a disk read and
    /// [`ServerShared::sync_accounts_from`].
    token_persist_lock: Arc<tokio::sync::Mutex<()>>,
}

struct RemoteCache {
    mtime: Option<std::time::SystemTime>,
    remote: Option<RemoteConfig>,
}

/// Consecutive remote-auth failures slow the answer down: 250 ms, 500 ms, … capped at 5 s.
fn failure_delay_ms(consecutive_failures: u32) -> u64 {
    (250 * u64::from(consecutive_failures.max(1))).min(5000)
}

fn file_mtime(path: &std::path::Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

impl ServerShared {
    /// Current remote-access settings. The config file is re-read only when its mtime changed
    /// (lightweight per-request check); an unreadable/mid-write file keeps the last good value.
    fn current_remote(&self) -> Option<RemoteConfig> {
        let Some(path) = self.config_path.as_deref() else {
            return self.config.read().unwrap().remote.clone();
        };
        let mtime = file_mtime(path);
        let mut cache = self.remote_cache.lock().unwrap();
        if mtime.is_some() && mtime != cache.mtime {
            if let Ok(Some(disk)) = load_config(path) {
                cache.mtime = mtime;
                cache.remote = disk.remote;
            }
        }
        cache.remote.clone()
    }

    /// Replace the long-lived config copy, re-deriving the BYOK view, the remote cache and the
    /// warm-up controller's own settings copy (one install path for every reload and edit).
    /// The runtime-bound port (`proxy.port`, possibly an OS-assigned ephemeral port) is kept:
    /// the disk value is the configured port, not the socket this process actually owns.
    fn install_config(&self, mut next: TeamProxyConfig) {
        self.warmup.apply_config(&next);
        {
            let mut cfg = self.config.write().unwrap();
            next.proxy.port = cfg.proxy.port;
            *cfg = next;
        }
        if let Some(path) = self.config_path.as_deref() {
            let mut cache = self.remote_cache.lock().unwrap();
            cache.mtime = file_mtime(path);
            cache.remote = self.config.read().unwrap().remote.clone();
        }
        let (norm, _) = self.resolve_byok_config();
        *self.byok_cfg.write().unwrap() = norm;
    }

    /// Resolve the latest BYOK configuration by comparing raw bytes of the shared BYOK file
    /// against the in-memory cache (deterministic zero-restart hot reload across all pools).
    fn resolve_byok_config(&self) -> (NormalizedByokConfig, Option<SharedByokConfig>) {
        let (norm, shared_cfg, _) = self.resolve_byok_config_with_error();
        (norm, shared_cfg)
    }

    /// Like [`Self::resolve_byok_config`], also returning any read/parse error from
    /// `teamproxy-byok.json` so control status surfaces never silently hide broken JSON.
    fn resolve_byok_config_with_error(
        &self,
    ) -> (NormalizedByokConfig, Option<SharedByokConfig>, Option<String>) {
        let disk_bytes = match std::fs::read(&self.shared_byok_path) {
            Ok(bytes) => Some(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                let cached = self.shared_byok_cache.lock().unwrap().parsed.clone();
                let pool_byok = self.config.read().unwrap().byok.clone();
                let norm =
                    normalize_byok_config_with_shared(pool_byok.as_ref(), cached.as_ref());
                let read_err = redact_log_line(&format!("teamproxy-byok.json read error: {err}"));
                return (norm, cached, Some(read_err));
            }
        };

        let (shared_cfg, parse_error, changed) = {
            let mut cache = self.shared_byok_cache.lock().unwrap();
            if cache.last_bytes == disk_bytes {
                (cache.parsed.clone(), cache.parse_error.clone(), false)
            } else {
                let (parsed, parse_error) = match disk_bytes.as_deref() {
                    Some(bytes) => match parse_shared_byok_bytes(bytes) {
                        Ok(cfg) => (Some(cfg), None),
                        Err(err) => (None, Some(err)),
                    },
                    None => (None, None),
                };
                cache.last_bytes = disk_bytes;
                cache.parsed = parsed.clone();
                cache.parse_error = parse_error.clone();
                (parsed, parse_error, true)
            }
        };

        let pool_byok = self.config.read().unwrap().byok.clone();
        let norm = normalize_byok_config_with_shared(pool_byok.as_ref(), shared_cfg.as_ref());
        if changed {
            *self.byok_cfg.write().unwrap() = norm.clone();
        }
        (norm, shared_cfg, parse_error)
    }

    /// Takes a config read from disk into the live accounts. [`AccountManager`] judges the disk
    /// credential directly against its own unsaved rotation chain: a link we wrote or refreshed
    /// past is never adopted; any other credential (a re-login, another server) is. Hold
    /// `token_persist_lock` from the disk read on, so no writer round settles — and clears the
    /// chain the read value belongs to — between the read and this sync.
    fn sync_accounts_from(&self, disk: &TeamProxyConfig) -> usize {
        self.account_manager.sync_accounts_from_disk(disk)
    }

    fn refresh_shared_byok_cache(&self, updated: &SharedByokConfig) -> NormalizedByokConfig {
        let disk_bytes = std::fs::read(&self.shared_byok_path).ok();
        {
            let mut cache = self.shared_byok_cache.lock().unwrap();
            cache.last_bytes = disk_bytes;
            cache.parsed = Some(updated.clone());
            cache.parse_error = None;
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
    shared: Arc<ServerShared>,
    /// True only when this process wrote `.server.json` itself; only then may shutdown remove it.
    owns_state_file: bool,
}

/// Delay before retrying a refreshed-token save that failed.
const TOKEN_SAVE_RETRY_MS: u64 = 60_000;
/// How long shutdown waits, once requests are drained, for running token refreshes and
/// reset-credit redemptions and their saves together (the config lock times out at 30s).
pub const TOKEN_SAVE_SHUTDOWN_WAIT: Duration = Duration::from_secs(35);

/// Persists every successful OAuth refresh to the config file. Rotating providers (xAI, Codex)
/// revoke the previous refresh token on each refresh, so a refresh kept only in memory leaves a
/// spent refresh token on disk that fails with `invalid_grant` after the next restart.
///
/// The rotation chain itself lives exclusively in [`AccountManager`]; this type only schedules
/// one async writer task per account, serializes disk writes against reloads via `persist_lock`,
/// and reports write/conflict outcomes back to [`AccountManager`].
#[derive(Clone)]
struct TokenPersister {
    pool: PoolKind,
    config_path: PathBuf,
    shared: std::sync::Weak<ServerShared>,
    /// Serializes this server's file writes (one writer round at a time) with disk reloads.
    persist_lock: Arc<tokio::sync::Mutex<()>>,
    /// Active writer tasks by account id (scheduling/wakeup only — holds no credentials).
    writers: Arc<Mutex<HashMap<u64, ActiveWriter>>>,
    /// Hands out [`ActiveWriter::id`] values.
    next_writer: Arc<AtomicU64>,
    pending: Arc<AtomicUsize>,
    shut_rx: watch::Receiver<bool>,
    runtime: tokio::runtime::Handle,
    /// Test-only: pauses the next writer that finishes a `Done` round right before it releases
    /// its slot (taken once), so a test can land a refresh in that window.
    #[cfg(test)]
    release_gate: Arc<Mutex<Option<tests::ReleaseGate>>>,
}

struct ActiveWriter {
    id: u64,
    joined: Arc<tokio::sync::Notify>,
}

/// What a writer does after a round.
#[derive(Debug, PartialEq, Eq)]
enum SaveRound {
    /// A refresh joined during the round: write again.
    Again,
    /// Nothing left to save: the chain in [`AccountManager`] is cleared.
    Done,
    /// The write failed: retry later (the chain in [`AccountManager`] is kept).
    Retry,
}

/// Removes the writer's scheduling slot when its task exits (normally, on shutdown, or cancelled).
struct WriterRelease {
    writers: Arc<Mutex<HashMap<u64, ActiveWriter>>>,
    account_id: u64,
    writer: u64,
}

impl Drop for WriterRelease {
    fn drop(&mut self) {
        let mut writers = self.writers.lock().unwrap_or_else(|e| e.into_inner());
        if writers
            .get(&self.account_id)
            .is_some_and(|w| w.id == self.writer)
        {
            writers.remove(&self.account_id);
        }
    }
}

struct PendingSave(Arc<AtomicUsize>);

impl Drop for PendingSave {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl TokenPersister {
    /// Called synchronously from the refresh hook (after [`AccountManager`] has already recorded
    /// the rotation in its own state). If a writer is already running for `account_id`, wakes it;
    /// otherwise claims the slot, counts it pending under the writers lock, and spawns one writer.
    fn schedule(&self, account_id: u64) {
        let Some((writer, joined, pending)) = self.claim_writer(account_id) else {
            return;
        };
        let release = WriterRelease {
            writers: self.writers.clone(),
            account_id,
            writer,
        };
        let this = self.clone();
        self.runtime.spawn(async move {
            let _pending = pending;
            let _release = release;
            this.run(account_id, writer, joined).await;
        });
    }

    /// Registers a writer for `account_id` if none is running (incrementing `pending` while
    /// holding the `writers` lock so a concurrently exiting writer cannot let `pending` hit 0),
    /// or notifies the running writer and returns `None`.
    fn claim_writer(
        &self,
        account_id: u64,
    ) -> Option<(u64, Arc<tokio::sync::Notify>, PendingSave)> {
        let mut writers = self.writers.lock().unwrap();
        if let Some(active) = writers.get(&account_id) {
            active.joined.notify_one();
            return None;
        }
        let id = self.next_writer.fetch_add(1, Ordering::Relaxed);
        let joined = Arc::new(tokio::sync::Notify::new());
        writers.insert(
            account_id,
            ActiveWriter {
                id,
                joined: joined.clone(),
            },
        );
        self.pending.fetch_add(1, Ordering::AcqRel);
        Some((id, joined, PendingSave(self.pending.clone())))
    }

    /// Test-only: waits at the [`tests::ReleaseGate`] when one is set (once).
    #[cfg(test)]
    async fn pause_before_release(&self) {
        let gate = self.release_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.reached.send(());
            let _ = gate.resume.await;
        }
    }

    fn release_writer(&self, account_id: u64, writer: u64) {
        let mut writers = self.writers.lock().unwrap();
        if writers.get(&account_id).is_some_and(|w| w.id == writer) {
            writers.remove(&account_id);
        }
    }

    fn reclaim_writer(
        &self,
        account_id: u64,
        writer: u64,
        joined: &Arc<tokio::sync::Notify>,
    ) -> bool {
        let mut writers = self.writers.lock().unwrap();
        if writers.contains_key(&account_id) {
            return false;
        }
        writers.insert(
            account_id,
            ActiveWriter {
                id: writer,
                joined: joined.clone(),
            },
        );
        true
    }

    /// Removed accounts (`AccountManager::on_accounts_removed`): their chain was already dropped
    /// with the account; drop the writer slot and wake any writer waiting in its retry backoff.
    fn forget_accounts(&self, removed: &[u64]) {
        let mut writers = self.writers.lock().unwrap();
        for id in removed {
            if let Some(active) = writers.remove(id) {
                active.joined.notify_one();
            }
        }
    }

    fn should_wake_retry(&self, account_id: u64) -> bool {
        self.shared
            .upgrade()
            .is_none_or(|s| s.account_manager.token_save_needs_wake(account_id))
    }

    async fn run(mut self, account_id: u64, writer: u64, joined: Arc<tokio::sync::Notify>) {
        let mut last_attempt = false;
        loop {
            match self.save_round(account_id).await {
                SaveRound::Done => {
                    // Release our slot in `writers` BEFORE checking `AccountManager` for a
                    // refresh that landed between `settle_token_save` and here (Dekker order:
                    // refresh writes `ManagerState` then checks `writers`; we remove from
                    // `writers` then read `ManagerState` — neither can miss the other).
                    #[cfg(test)]
                    self.pause_before_release().await;
                    self.release_writer(account_id, writer);
                    let more = self
                        .shared
                        .upgrade()
                        .is_some_and(|s| s.account_manager.has_pending_token_save(account_id));
                    if !more {
                        return;
                    }
                    if self.reclaim_writer(account_id, writer, &joined) {
                        continue;
                    }
                    return;
                }
                SaveRound::Again => continue,
                SaveRound::Retry => {}
            }
            if last_attempt || *self.shut_rx.borrow() {
                return;
            }
            // Wait out the retry delay — unless a refresh joins (or joined during the failed
            // round), or the account/chain is gone: try at once instead of waiting a minute.
            let retry = tokio::time::sleep(Duration::from_millis(TOKEN_SAVE_RETRY_MS));
            tokio::pin!(retry);
            while !self.should_wake_retry(account_id) {
                tokio::select! {
                    _ = &mut retry => break,
                    _ = joined.notified() => {}
                    // Shutting down: make one last attempt now instead of losing a rotated token.
                    _ = self.shut_rx.changed() => {
                        last_attempt = true;
                        break;
                    }
                }
            }
        }
    }

    /// One writer round under the save lock: take what to write, write it, settle the outcome.
    async fn save_round(&self, account_id: u64) -> SaveRound {
        let _order = self.persist_lock.lock().await;
        let Some(plan) = self.take_plan(account_id) else {
            return SaveRound::Done;
        };
        match self.write_plan(&plan).await {
            Ok(outcome) => self.settle(account_id, &plan, outcome),
            Err(err) => {
                warn!(
                    "[{}] Failed to save refreshed token for account \"{}\": {}",
                    self.pool.display_title(),
                    plan.event.name,
                    redact_log_line(&format!("{err:#}"))
                );
                SaveRound::Retry
            }
        }
    }

    /// The writer's next round, taken directly from [`AccountManager`]'s rotation chain.
    fn take_plan(&self, account_id: u64) -> Option<TokenSavePlan> {
        self.shared
            .upgrade()?
            .account_manager
            .take_token_save_plan(account_id)
    }

    /// Writes the plan's tokens over any link of its chain (`None` when nothing of ours is left
    /// to write, or the file or account is missing).
    async fn write_plan(&self, plan: &TokenSavePlan) -> Result<Option<PersistedTokens>> {
        if !plan.ours {
            return Ok(None);
        }
        let path = self.config_path.clone();
        let links = plan.links.clone();
        let ev = plan.event.clone();
        tokio::task::spawn_blocking(move || {
            persist_refreshed_tokens(
                &path,
                Some(ev.config_id.as_str()),
                ev.account_uuid.as_deref(),
                &ev.name,
                &links,
                &ev.new_tokens,
            )
        })
        .await
        .map_err(|e| anyhow!("token save task failed: {e}"))?
    }

    /// Applies a round's outcome to the cached config copy and notifies [`AccountManager`] so it
    /// can trim/clear its rotation chain or adopt the conflicting disk credential.
    fn settle(
        &self,
        account_id: u64,
        plan: &TokenSavePlan,
        outcome: Option<PersistedTokens>,
    ) -> SaveRound {
        if let Some(PersistedTokens {
            ref account,
            conflict,
        }) = outcome
        {
            info!(
                "[{}] {} for account \"{}\"",
                self.pool.display_title(),
                if conflict {
                    "Kept another writer's disk credential instead of the refreshed token"
                } else {
                    "Saved the refreshed token to disk"
                },
                plan.event.name
            );
            if let Some(shared) = self.shared.upgrade() {
                // The disk value is authoritative for the long-lived config copy.
                if let Some(tokens) = stored_oauth_tokens(account) {
                    let mut cfg = shared.config.write().unwrap();
                    if let Some(i) = find_account_index_by_identity(
                        &cfg.accounts,
                        Some(plan.event.config_id.as_str()),
                        plan.event.account_uuid.as_deref(),
                        &plan.event.name,
                    ) {
                        apply_oauth_tokens(&mut cfg.accounts[i], &tokens);
                    }
                }
            }
        }
        let Some(shared) = self.shared.upgrade() else {
            return SaveRound::Done;
        };
        match shared
            .account_manager
            .settle_token_save(account_id, plan.links.len(), outcome.as_ref())
        {
            TokenSaveRound::Again => SaveRound::Again,
            TokenSaveRound::Done => SaveRound::Done,
        }
    }
}

/// Persists account flags the account manager changes at runtime (`on_account_meta_change`).
///
/// Events enter a single FIFO channel and are drained sequentially by one writer task so an
/// older transition can never overtake and overwrite a newer one.
#[derive(Clone)]
struct MetaPersister {
    tx: tokio::sync::mpsc::UnboundedSender<(AccountMetaEvent, PendingSave)>,
    pending: Arc<AtomicUsize>,
}

impl MetaPersister {
    fn new(
        pool: PoolKind,
        config_path: PathBuf,
        shared: std::sync::Weak<ServerShared>,
        pending: Arc<AtomicUsize>,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        let (tx, mut rx) =
            tokio::sync::mpsc::unbounded_channel::<(AccountMetaEvent, PendingSave)>();
        runtime.spawn(async move {
            while let Some((event, _pending)) = rx.recv().await {
                persist_account_meta(pool, &config_path, &shared, &event).await;
            }
        });
        Self { tx, pending }
    }

    fn schedule(&self, event: AccountMetaEvent) {
        self.pending.fetch_add(1, Ordering::AcqRel);
        let pending = PendingSave(self.pending.clone());
        let _ = self.tx.send((event, pending));
    }
}

async fn persist_account_meta(
    pool: PoolKind,
    config_path: &std::path::Path,
    shared: &std::sync::Weak<ServerShared>,
    event: &AccountMetaEvent,
) {
    let path = config_path.to_path_buf();
    let ev = event.clone();
    let saved = run_blocking(move || {
        // A flag is mirrored into an existing config only: a deleted config file (the
        // operator removed the pool) is never recreated holding just this account flag.
        if !path.exists() {
            return Err(anyhow!("config file {} no longer exists", path.display()));
        }
        atomic_config_update(&path, pool, |cfg| {
            let Some(i) = find_account_index_by_identity(
                &cfg.accounts,
                Some(ev.config_id.as_str()),
                ev.account_uuid.as_deref(),
                &ev.name,
            ) else {
                return Ok(());
            };
            apply_account_meta(&mut cfg.accounts[i], &ev.change);
            Ok(())
        })
    })
    .await;
    match saved {
        Ok(_) => {
            if let Some(shared) = shared.upgrade() {
                let mut cfg = shared.config.write().unwrap();
                if let Some(i) = find_account_index_by_identity(
                    &cfg.accounts,
                    Some(event.config_id.as_str()),
                    event.account_uuid.as_deref(),
                    &event.name,
                ) {
                    apply_account_meta(&mut cfg.accounts[i], &event.change);
                }
            }
        }
        Err(err) => warn!(
            "[{}] Failed to persist account state for \"{}\": {}",
            pool.display_title(),
            event.name,
            redact_log_line(&format!("{err:#}"))
        ),
    }
}

fn apply_account_meta(account: &mut teamproxy_core::config::AccountConfig, change: &AccountMetaChange) {
    match change {
        AccountMetaChange::SubscriptionCancellation(c) => account.subscription_cancellation = c.clone(),
        AccountMetaChange::SubscriptionDisabled(d) => {
            account.subscription_disabled = d.then_some(true);
        }
    }
}

fn agy_oauth_client_configured(config: &TeamProxyConfig) -> bool {
    let set = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
    set(&config.agy_oauth_client_id) && set(&config.agy_oauth_client_secret)
}

/// The agy OAuth client (`ensureAgyOAuthClient`): config override, else the installed binary's
/// candidates verified against the token endpoint. A probed (not configured) client is cached
/// in the 0600 config file — never in the repository. `rejected_secret` is never reused.
async fn ensure_agy_oauth_client(
    config: &TeamProxyConfig,
    config_path: Option<&std::path::Path>,
    rejected_secret: Option<&str>,
) -> Result<ResolvedAgyClient> {
    let bin = resolve_agy_bin();
    let bin = bin.is_file().then_some(bin);
    let client = resolve_agy_oauth_client(config, None, bin.as_deref(), rejected_secret).await?;
    if client.source != "config" {
        if let Some(path) = config_path.map(std::path::Path::to_path_buf) {
            let (id, secret) = (client.client_id.clone(), client.client_secret.clone());
            let cached = run_blocking(move || {
                atomic_config_update(&path, PoolKind::Agy, |cfg| {
                    if cfg.pool_kind() != PoolKind::Agy {
                        return Err(anyhow!("not an Antigravity (agy) config — not writing to it"));
                    }
                    cfg.agy_oauth_client_id = Some(id);
                    cfg.agy_oauth_client_secret = Some(secret);
                    Ok(())
                })
            })
            .await;
            // The client was verified against the token endpoint: a cache that cannot be
            // written only costs a re-probe after a restart, never this run's refreshes.
            match cached {
                Ok(_) => info!(
                    "[{}] Cached the verified OAuth client ({}) in the config file.",
                    PoolKind::Agy.display_title(),
                    client.source
                ),
                Err(e) => warn!(
                    "[{}] Verified OAuth client could not be cached in the config file: {}",
                    PoolKind::Agy.display_title(),
                    redact_log_line(&format!("{e:#}"))
                ),
            }
        }
    }
    Ok(client)
}

impl ProxyHandle {
    pub fn active_requests(&self) -> usize {
        self.active_requests.load(Ordering::Acquire)
    }

    /// Atomically arm draining for an upgrade only when zero requests are currently in flight.
    /// If a request raced in before draining became visible, rolls back draining and returns
    /// `false` so the watcher can return to idle waiting instead of forcing a mid-stream drain.
    pub fn try_begin_upgrade_drain(&self) -> bool {
        self.draining.store(true, Ordering::SeqCst);
        if self.active_requests.load(Ordering::SeqCst) == 0 {
            true
        } else {
            self.draining.store(false, Ordering::SeqCst);
            false
        }
    }

    /// Disarm draining (e.g. if a pre-shutdown binary probe fails and the server stays up).
    pub fn cancel_upgrade_drain(&self) {
        self.draining.store(false, Ordering::SeqCst);
    }

    /// Show (or clear) the version a swapped binary is waiting with as `pendingUpgrade`.
    pub fn set_pending_upgrade(&self, version: Option<String>) {
        *self.shared.pending_upgrade.lock().unwrap() = version;
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Lifecycle id this server wrote into `.server.json` (identity of this process's run).
    pub fn lifecycle_id(&self) -> &str {
        &self.shared.lifecycle_id
    }

    /// Re-read the config file and apply it live: accounts (`sync_accounts_from_disk`), the
    /// long-lived config copy, the BYOK view and the remote settings, in one step. The bound
    /// port is preserved (the disk port may be `0` or differ from the socket actually owned).
    /// Returns the account count after the sync.
    pub async fn reload_from_disk(&self) -> Result<usize> {
        reload_shared_from_disk(&self.shared).await
    }

    /// Gracefully drain active requests (up to `drain_timeout`) and stop all listeners.
    /// While draining, new requests are answered `503` with `Connection: close`.
    pub async fn shutdown(mut self, drain_timeout: Duration) {
        self.draining.store(true, Ordering::Release);
        let deadline = tokio::time::Instant::now() + drain_timeout;
        while self.active_requests.load(Ordering::Relaxed) > 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let _ = self.shutdown_tx.send(true);
        if let Some(lane) = self.shared.cursor_lane.as_ref() {
            lane.kill_live_agents();
        }
        // One limit for everything after the drain, so the whole shutdown stays inside the grace
        // whoever stops this process gives it (`crate::lifecycle::SERVER_STOP_GRACE`).
        let save_deadline = tokio::time::Instant::now() + TOKEN_SAVE_SHUTDOWN_WAIT;
        for h in self.join_handles.drain(..) {
            let _ = tokio::time::timeout_at(save_deadline, h).await;
        }
        // A token rotated by a refresh that is still running, or not on disk yet, must reach disk
        // before a restart reloads it. Read the running work first: a refresh schedules its save
        // before it leaves that count.
        while (self.account_manager.running_work() > 0
            || self.token_saves_pending.load(Ordering::Acquire) > 0)
            && tokio::time::Instant::now() < save_deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The background loop wrote its last snapshot when it stopped: keep the ledger of a
        // reset credit redeemed since.
        self.shared.warmup.flush_quota_snapshot().await;
        // Only the process that claimed the state file may remove it, and only while it is still
        // ours: a server that lost the port race, or one whose file a newer run already replaced,
        // must not strip the live server's discovery record.
        if self.owns_state_file {
            if let Some(ref p) = self.config_path {
                let still_ours = read_server_state(p).is_some_and(|s| {
                    s.lifecycle_id.as_deref() == Some(self.shared.lifecycle_id.as_str())
                });
                if still_ours {
                    clear_server_state(p);
                }
            }
        }
    }
}

/// Load the config from disk and install it (see [`ProxyHandle::reload_from_disk`]).
async fn reload_shared_from_disk(shared: &Arc<ServerShared>) -> Result<usize> {
    let Some(path) = shared.config_path.clone() else {
        return Ok(shared.account_manager.account_count());
    };
    let _order = shared.token_persist_lock.lock().await;
    let disk = tokio::task::spawn_blocking(move || load_config(&path))
        .await
        .map_err(|e| anyhow!("config load task failed: {e}"))??
        .ok_or_else(|| anyhow!("Config file missing."))?;
    disk.assert_safe_for_server()?;
    shared.sync_accounts_from(&disk);
    shared.install_config(disk);
    Ok(shared.account_manager.account_count())
}

/// Apply an account change to the config file ([`update_config`]) and install the result live,
/// accounts included (the account control API), judged like a reload
/// ([`ServerShared::sync_accounts_from`]).
async fn update_accounts_config<T, F>(shared: &ServerShared, mutate: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&mut TeamProxyConfig) -> Result<T> + Send + 'static,
{
    let _order = shared.token_persist_lock.lock().await;
    let (updated, out) = update_config(shared, mutate).await?;
    shared.sync_accounts_from(&updated);
    shared.install_config(updated);
    Ok(out)
}

/// Run blocking file/lock/CPU work (config lock, atomic write, PBKDF2) on the blocking pool.
async fn run_blocking<T, F>(work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| anyhow!("blocking task failed: {e}"))?
}

/// Apply a config mutation and return the updated config plus the mutation's own result.
/// With a config file this is the locked atomic file update, run on the blocking pool (the
/// lock wait and the write never stall an async worker); without one the in-memory copy is
/// edited (tests / ephemeral servers).
async fn update_config<T, F>(shared: &ServerShared, mutate: F) -> Result<(TeamProxyConfig, T)>
where
    T: Send + 'static,
    F: FnOnce(&mut TeamProxyConfig) -> Result<T> + Send + 'static,
{
    let pool = shared.account_manager.pool_kind();
    let Some(path) = shared.config_path.clone() else {
        let mut cfg = shared.config.read().unwrap().clone();
        let out = mutate(&mut cfg)?;
        return Ok((cfg, out));
    };
    tokio::task::spawn_blocking(move || {
        let mut out = None;
        let cfg = atomic_config_update(&path, pool, |c| {
            out = Some(mutate(c)?);
            Ok(())
        })?;
        let out = out.ok_or_else(|| anyhow!("config update produced no result"))?;
        Ok((cfg, out))
    })
    .await
    .map_err(|e| anyhow!("config update task failed: {e}"))?
}

/// Start the async proxy server for `config`. Pass `port = 0` to let the OS assign an ephemeral port.
pub async fn start_proxy_server(
    mut config: TeamProxyConfig,
    config_path: Option<PathBuf>,
    write_state_files: bool,
) -> Result<ProxyHandle> {
    config.assert_safe_for_server()?;
    let pool = config.pool_kind();
    let dot_controller = (pool == PoolKind::Codex)
        .then(|| DotController::new(&config, config_path.as_deref()));
    let dot_enabled = dot_controller.as_ref().is_some_and(|d| d.is_enabled());
    let allow_empty = config.proxy.allow_no_accounts == Some(true) || dot_enabled;
    if config.accounts.is_empty() && !allow_empty {
        return Err(anyhow!(
            "No accounts configured. Run `{} login` or set proxy.allowNoAccounts: true.",
            pool.cli_name()
        ));
    }

    // agy: without a configured OAuth client, discover it now (binary scan verified against the
    // token endpoint, then cached in the 0600 config) so token refresh works from the start.
    if pool == PoolKind::Agy && !agy_oauth_client_configured(&config) {
        match ensure_agy_oauth_client(&config, config_path.as_deref(), None).await {
            Ok(client) => {
                config.agy_oauth_client_id = Some(client.client_id);
                config.agy_oauth_client_secret = Some(client.client_secret);
            }
            Err(e) => warn!(
                "[{}] {} Token refresh is unavailable until it is configured.",
                pool.display_title(),
                redact_log_line(&format!("{e:#}"))
            ),
        }
    }

    let am = AccountManager::from_config(&config);
    if pool == PoolKind::Agy {
        // invalid_client on a refresh: resolve the client again (a hand-edited secret on disk
        // wins over a fresh binary probe; the rejected secret is never reused). The account
        // manager single-flights this, pauses it after a failure and retries the refresh once.
        let recover_cfg = config.clone();
        let recover_path = config_path.clone();
        am.set_agy_oauth_recover(move |rejected: Option<String>| {
            let mut base = recover_cfg.clone();
            let path = recover_path.clone();
            async move {
                if let Some(p) = path.clone() {
                    let disk = tokio::task::spawn_blocking(move || load_config(&p)).await;
                    if let Ok(Ok(Some(disk))) = disk {
                        if disk.pool_kind() == PoolKind::Agy {
                            base.agy_oauth_client_id = disk.agy_oauth_client_id;
                            base.agy_oauth_client_secret = disk.agy_oauth_client_secret;
                        }
                    }
                }
                let client = ensure_agy_oauth_client(&base, path.as_deref(), rejected.as_deref()).await?;
                Ok(AgyOAuthClientPair {
                    client_id: client.client_id,
                    client_secret: client.client_secret,
                })
            }
        });
    }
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

    // Cursor mode: when bound to IPv4 (loopback or all IPv4 interfaces), also bind IPv6 `[::1]`
    // on the same port because cursor-agent connects to `::1` first for `http://localhost:<port>`
    // (an IPv4 `0.0.0.0` socket never listens on `::1`).
    let v6_listener = if pool == PoolKind::Cursor
        && matches!(bind_ip, IpAddr::V4(v4) if v4.is_loopback() || v4.is_unspecified())
    {
        TcpListener::bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), bound_port))
            .await
            .ok()
    } else {
        None
    };

    let shared_byok_path = config.effective_shared_byok_path();
    let ensured_shared = ensure_shared_byok_config(&shared_byok_path);
    let initial_shared_bytes = std::fs::read(&shared_byok_path).ok();
    let (shared_byok, initial_shared_error) = match initial_shared_bytes.as_deref() {
        Some(bytes) => match parse_shared_byok_bytes(bytes) {
            Ok(cfg) => (Some(cfg), None),
            Err(err) => (None, Some(err)),
        },
        None => match ensured_shared {
            Ok(cfg) => (Some(cfg), None),
            Err(err) => (None, Some(redact_log_line(&format!("{err:#}")))),
        },
    };
    let byok_norm = normalize_byok_config_with_shared(config.byok.as_ref(), shared_byok.as_ref());
    let lifecycle_id = Uuid::new_v4().to_string();
    let active_requests = Arc::new(AtomicUsize::new(0));
    let draining = Arc::new(AtomicBool::new(false));
    // No client-wide total timeout: a healthy SSE stream must never be cut at a fixed
    // wall-clock deadline. Response headers are bounded per request
    // (`upstreamResponseTimeoutMs`), stream chunks by `streamIdleTimeoutMs` /
    // `streamTotalTimeoutMs`, buffered bodies by `maxResponseBytes`.
    let http_client = build_http_client_with_timeouts(
        HttpTimeouts {
            connect: Some(UPSTREAM_CONNECT_TIMEOUT),
            read: None,
            total: None,
        },
        false,
    )?;

    let supervision = crate::upgrade_watcher::current_process_supervision(pool).to_server_supervision();
    let mut owns_state_file = false;
    if write_state_files {
        if let Some(ref cfg_path) = config_path {
            let (start_token, start_token_utc) = teamproxy_core::config::server_start_tokens(std::process::id());
            let state = ServerStateFile {
                pid: std::process::id(),
                port: bound_port,
                provider: pool.as_provider_str().to_string(),
                started_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                start_token,
                start_token_utc,
                lifecycle_id: Some(lifecycle_id.clone()),
                config_path: Some(cfg_path.to_string_lossy().to_string()),
                supervision: Some(supervision),
                identity_proof: Some(IDENTITY_PROOF_VERSION),
            };
            match write_server_state(cfg_path, &state) {
                Ok(()) => owns_state_file = true,
                Err(e) => warn!(
                    "[{}] Failed to write server state file: {}",
                    pool.display_title(),
                    redact_log_line(&format!("{e:#}"))
                ),
            }
        }
    }
    let remote_cache = RemoteCache {
        mtime: config_path.as_deref().and_then(file_mtime),
        remote: config.remote.clone(),
    };
    // The lane's cursor-agent children dial this pool's own (bound) port.
    let cursor_lane = CursorLaneOptions::from_config(&config, config_path.as_deref(), bound_port)
        .map(CursorLane::new);

    let token_refresh_ms = config.token_refresh_interval_ms.unwrap_or(300_000);
    let shared = Arc::new(ServerShared {
        config: RwLock::new(config),
        byok_cfg: RwLock::new(byok_norm),
        shared_byok_path,
        shared_byok_cache: Mutex::new(SharedByokCache {
            last_bytes: initial_shared_bytes,
            parsed: shared_byok,
            parse_error: initial_shared_error,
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
        bound_port,
        shared_cooldown_until: Mutex::new(0),
        agy_model_catalog: Mutex::new(AgyModelCatalog::default()),
        remote_cache: Mutex::new(remote_cache),
        remote_failures: AtomicU32::new(0),
        cursor_lane,
        dot_controller,
        bind_is_loopback: bind_ip.is_loopback(),
        pending_upgrade: Mutex::new(None),
        supervision,
        token_persist_lock: Arc::new(tokio::sync::Mutex::new(())),
    });

    let (shut_tx, shut_rx) = watch::channel(false);
    let token_saves_pending = Arc::new(AtomicUsize::new(0));
    if let Some(ref cfg_path) = config_path {
        let persister = TokenPersister {
            pool,
            config_path: cfg_path.clone(),
            shared: Arc::downgrade(&shared),
            persist_lock: shared.token_persist_lock.clone(),
            writers: Arc::default(),
            next_writer: Arc::new(AtomicU64::new(0)),
            pending: token_saves_pending.clone(),
            shut_rx: shut_rx.clone(),
            runtime: tokio::runtime::Handle::current(),
            #[cfg(test)]
            release_gate: Arc::default(),
        };
        let forget = persister.clone();
        am.on_accounts_removed(move |removed| forget.forget_accounts(removed));
        am.on_token_refresh(move |event| persister.schedule(event.account_id));

        // Account flags the account manager changes at runtime (Codex subscription
        // cancellation "scheduled" ⇄ "ended", Anthropic subscription-disabled) are mirrored
        // into the config so a restart keeps them.
        let meta = MetaPersister::new(
            pool,
            cfg_path.clone(),
            Arc::downgrade(&shared),
            token_saves_pending.clone(),
            tokio::runtime::Handle::current(),
        );
        am.on_account_meta_change(move |event| meta.schedule(event));
    }
    let mut join_handles = Vec::new();
    // Joined on shutdown: the background loop writes its final quota snapshot before exiting.
    join_handles.push(warmup.spawn_background(token_refresh_ms, write_state_files, shut_rx.clone()));
    if let Some(ref dot) = shared.dot_controller {
        join_handles.push(dot.spawn_supervisor(shut_rx.clone()));
    }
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
        shared,
        owns_state_file,
    })
}

fn spawn_accept_loop(
    listener: TcpListener,
    shared: Arc<ServerShared>,
    shut_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        crate::run_accept_loop(
            "proxy",
            shut_rx,
            || listener.accept(),
            |(stream, peer)| {
                let shared = shared.clone();
                tokio::spawn(async move {
                    handle_tcp_connection(stream, peer, shared).await;
                });
            },
        )
        .await;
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
                // The same request/response bounds as the HTTP/1.1 path (one `IoLimits` rule).
                let limits = IoLimits::from_config(&cfg);
                let h2_ctx = CursorH2Context {
                    account_manager: shared.account_manager.clone(),
                    api_upstream: cfg.effective_upstream(),
                    agent_upstream: cfg
                        .cursor_agent_upstream
                        .unwrap_or_else(|| CURSOR_DEFAULT_AGENT_UPSTREAM.to_string()),
                    active_streams: shared.active_requests.clone(),
                    draining: shared.draining.clone(),
                    max_request_bytes: limits.max_request_bytes,
                    queue_timeout_ms: cfg.overflow_queue_timeout_ms.unwrap_or(15_000),
                    connect_timeout: CURSOR_H2_CONNECT_TIMEOUT,
                    response_timeout: limits.upstream_response_timeout,
                    stream_idle_timeout: limits.stream_idle_timeout,
                    warmup: Some(shared.warmup.clone()),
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
    let am = shared.account_manager.clone();
    let conn_key = conn_id.clone();
    let svc = service_fn(move |req: Request<Incoming>| {
        let shared = shared.clone();
        let conn_id = conn_id.clone();
        async move { Ok::<_, Infallible>(handle_http_request(req, peer, &conn_id, shared).await) }
    });
    let _ = crate::http1_server()
        .keep_alive(true)
        .serve_connection(io, svc)
        .await;
    // The connection-scoped affinity key dies with the connection.
    am.forget_affinity(&conn_key);
}

struct ActiveReqGuard(Arc<AtomicUsize>);
impl Drop for ActiveReqGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The 429 a BYOK request gets when the admission gate defers it.
fn byok_deferred_response(adm: teamproxy_core::byok::ByokAdmission) -> Response<BoxBody> {
    json_response_with_retry(
        StatusCode::TOO_MANY_REQUESTS,
        json!({
            "error": {
                "type": "rate_limit_error",
                "message": format!("BYOK request deferred ({})", adm.reason.unwrap_or("limit")),
            }
        }),
        adm.retry_after,
    )
}

/// Holds one reserved BYOK in-flight slot (see [`ByokStats::try_reserve`]).
struct ByokInflightGuard(Arc<ServerShared>);
impl Drop for ByokInflightGuard {
    fn drop(&mut self) {
        self.0.byok_stats.inflight.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Request-lifetime counters. A streamed response moves them into its relay task so the
/// active-request count (drain) and BYOK in-flight count cover the whole stream, not just
/// the time until the headers went out.
struct RequestGuards {
    _active: ActiveReqGuard,
    _byok: Option<ByokInflightGuard>,
}

/// One per-account concurrency slot from `acquire_account`. Dropping it releases the slot,
/// so every exit path (buffered return, failover `continue`, stream end, client disconnect,
/// task panic) gives the slot back exactly once.
struct AccountSlotGuard {
    am: AccountManager,
    id: u64,
}

impl AccountSlotGuard {
    fn new(am: &AccountManager, id: u64) -> Self {
        Self { am: am.clone(), id }
    }
}

impl Drop for AccountSlotGuard {
    fn drop(&mut self) {
        self.am.release_account(self.id);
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
    let is_local = peer_is_loopback && !serve_req;
    let host_fence =
        loopback_host_fence_applies(is_remote_serve, shared.bind_is_loopback, peer_is_loopback);

    // Draining (graceful shutdown): refuse new work and close the connection so the client
    // reconnects to the next server. The status probe and a local Cursor lane call (it belongs
    // to a completion that is already admitted) still pass.
    if shared.draining.load(Ordering::SeqCst)
        && !(method == Method::GET && path_only == "/teamclaude/status")
        && !(is_local && is_cursor_lane_path(path_only))
    {
        return draining_response();
    }

    if is_remote_serve {
        if let Some(denied) = admit_serve_request(&shared, &method, path_only, &mut headers).await {
            return denied;
        }
    }

    // 2. Local / remote `/teamproxy/*` control plane.
    if path_only.starts_with("/teamproxy/") {
        if !is_remote_serve {
            if !peer_is_loopback {
                return json_response(
                    StatusCode::FORBIDDEN,
                    json!({ "error": { "type": "permission_error", "message": "Teamproxy remote surface is served through tailscale serve only." } }),
                );
            }
            if let Some(denied) = admit_local_teamproxy(&shared, &method, path_only, &headers) {
                return denied;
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
    let proxy_key_matches = !proxy_api_key.is_empty()
        && keys
            .iter()
            .any(|k| constant_time_key_matches(k.as_deref(), &proxy_api_key));
    // Loopback callers need the key only when one is configured; a direct non-loopback caller
    // always needs a matching key (an unset key never opens the pool beyond this machine).
    let proxy_key_ok = proxy_key_matches || (peer_is_loopback && proxy_api_key.is_empty());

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
        if host_fence {
            if let Some(denied) = loopback_request_fence(&headers) {
                return denied;
            }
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

    let mut byok_guard: Option<ByokInflightGuard> = None;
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
        // (does NOT inherit localhost auth bypass). A Basic Auth check needs one of the few
        // process-wide PBKDF2 slots and runs off the async workers; with every slot busy the
        // request is deferred (429), so a Basic Auth flood cannot pin the CPU or the reactor.
        match verify_byok_request_auth_limited(&headers, &byok_cfg).await {
            ByokAuthOutcome::Authorized => {}
            ByokAuthOutcome::Busy => {
                shared.byok_stats.rejected.fetch_add(1, Ordering::Relaxed);
                return json_response_with_retry(
                    StatusCode::TOO_MANY_REQUESTS,
                    json!({ "error": { "type": "rate_limit_error", "message": "BYOK Basic Auth verification is busy; retry shortly." } }),
                    1,
                );
            }
            ByokAuthOutcome::Denied => {
                shared.byok_stats.rejected.fetch_add(1, Ordering::Relaxed);
                return json_response(
                    StatusCode::UNAUTHORIZED,
                    json!({ "error": { "type": "authentication_error", "message": "Invalid BYOK API key." } }),
                );
            }
        }
        // BYOK concurrency: the in-flight slot is reserved atomically here (CAS), before the
        // body is buffered, and held by a guard from now on. The pool-headroom half of the gate
        // waits for the body (below): it weighs the requested model's headroom.
        if let Err(adm) = shared.byok_stats.try_reserve(usize::MAX, &byok_cfg) {
            shared.byok_stats.rejected.fetch_add(1, Ordering::Relaxed);
            return byok_deferred_response(adm);
        }
        byok_guard = Some(ByokInflightGuard(shared.clone()));
    } else {
        if !peer_is_loopback && !is_remote_serve && !proxy_key_ok {
            return json_response(
                StatusCode::UNAUTHORIZED,
                json!({ "error": { "type": "authentication_error", "message": "Invalid proxy API key." } }),
            );
        }
        // Inference, Cursor OpenAI and lane paths ride the pool's credentials: a rebound or
        // cross-site browser page must not reach them through the loopback trust path.
        if host_fence {
            if let Some(denied) = loopback_request_fence(&headers) {
                return denied;
            }
        }
    }

    // Cursor lane fence: lane paths are loopback-only (whatever the pool — meaningless elsewhere).
    if is_cursor_lane_path(path_only) && !is_local {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({ "error": { "type": "permission_error", "message": "The TeamBuild lane is local-only." } }),
        );
    }
    // The lane's cursor-agent children dial `/teamcursor-lane/...`: the prefix is stripped, the
    // API-key exchange and the emptied RPCs are answered here, the rest goes upstream bare.
    let mut lane_target: Option<String> = None;
    if pool == PoolKind::Cursor && shared.cursor_lane.is_some() {
        let (stripped, is_lane) = strip_cursor_lane(&raw_target);
        if is_lane {
            let lane_pathname = stripped.split('?').next().unwrap_or("/");
            if let Some(resp) = answer_cursor_lane_http(&method, lane_pathname, &headers) {
                return resp.map(|b| b.map_err(|never: Infallible| match never {}).boxed());
            }
            lane_target = Some(stripped);
        }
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
    // Increment `active_requests` with `SeqCst` before re-checking `draining` (Dekker pair with
    // `ProxyHandle::try_begin_upgrade_drain`) so no request can slip in after an idle upgrade
    // drain is armed.
    let codex_dot_active = pool == PoolKind::Codex
        && shared
            .dot_controller
            .as_ref()
            .is_some_and(|d| d.is_enabled());
    let capacity = if codex_dot_active {
        shared.account_manager.total_capacity().max(8)
    } else {
        shared.account_manager.total_capacity().max(1)
    };
    let current_active = shared.active_requests.fetch_add(1, Ordering::SeqCst);
    let active_guard = ActiveReqGuard(shared.active_requests.clone());
    if shared.draining.load(Ordering::SeqCst) && !(is_local && is_cursor_lane_path(path_only)) {
        return draining_response();
    }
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
    let guards = RequestGuards {
        _active: active_guard,
        _byok: byok_guard,
    };

    // 6. Buffer request body under maxRequestBytes (413 too large / 408 timed out / 400 broken).
    let limits = IoLimits::from_config(&shared.config.read().unwrap());
    let mut body_bytes = match read_bounded_body(
        req.into_body(),
        limits.max_request_bytes,
        limits.request_body_timeout,
    )
    .await
    {
        Ok(b) => b,
        Err(e) => return body_read_error_response(e),
    };

    // BYOK headroom gate: yield when the requested model's pool headroom is thin (an Agy `3p`
    // request must not be judged by `gemini`). Its concurrency slot is already held.
    if byok_match.is_some() {
        let model = (pool == PoolKind::Agy)
            .then(|| request_model(&body_bytes, true))
            .flatten();
        let usable = if codex_dot_active {
            shared
                .account_manager
                .usable_count_for_model(model.as_deref())
                .max(byok_cfg.min_usable_accounts.max(1))
        } else {
            shared.account_manager.usable_count_for_model(model.as_deref())
        };
        // In-flight 0: the concurrency half was decided when the slot was reserved.
        let adm = admit_byok(usable, 0, &byok_cfg);
        if !adm.ok {
            shared.byok_stats.rejected.fetch_add(1, Ordering::Relaxed);
            return byok_deferred_response(adm);
        }
        shared.byok_stats.admitted.fetch_add(1, Ordering::Relaxed);
    }

    // 7. Compute effective upstream target and apply BYOK header/body policy.
    //    - Anthropic BYOK injects Claude Code `system` marker + scrubs browser headers.
    //    - Non-Anthropic BYOK (Codex/Agy/Grok/Cursor/Gateway) ONLY scrubs browser headers
    //      and preserves request body bytes untouched!
    //    A BYOK request goes upstream on the pathname the allow-list judged (decoded, collapsed,
    //    trailing-slash trimmed) plus its original query — never the still-encoded spelling,
    //    which the upstream could decode into a path the allow-list never saw.
    let byok_target = match byok_match.as_deref() {
        Some(matched) => {
            let (path, query) = matched.split_at(matched.find('?').unwrap_or(matched.len()));
            let Some(canonical) = canonical_byok_pathname(path) else {
                return json_response(
                    StatusCode::NOT_FOUND,
                    json!({ "error": { "type": "not_found_error", "message": "Path is not reachable on the BYOK surface." } }),
                );
            };
            Some(format!("{canonical}{query}"))
        }
        None => None,
    };
    let effective_target = byok_target
        .clone()
        .or_else(|| lane_target.clone())
        .unwrap_or_else(|| raw_target.clone());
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

    // Codex ChatGPT Dot mode: when enabled, 100% of Codex traffic (`/codex/responses`,
    // `/v1/responses`, `/v1/chat/completions`, `/v1/models`, and BYOK equivalents) is handled
    // exclusively by the local Dot bridge — zero requests ever go to Codex upstream accounts.
    if codex_dot_active {
        if let Some(ref dot) = shared.dot_controller {
            return dot
                .handle_inference_http(&method, &effective_target, &headers, &body_bytes)
                .await;
        }
    }

    // Cursor OpenAI-compatible HTTP surface (`/v1/models`, `/v1/chat/completions`, `/openai/v1/*`,
    // and the unified BYOK `/byok/v1/models`, `/byok/v1/chat/completions`) runs on the isolated
    // lane (cursor-agent children). Dropping this future (client gone) kills the child. Without a
    // lane (`cursorOpenAI.enabled: false`) these paths are ordinary upstream paths.
    if pool == PoolKind::Cursor && lane_target.is_none() && is_cursor_openai_path(effective_pathname) {
        if let Some(lane) = shared.cursor_lane.clone() {
            return lane
                .handle_openai(&method, &effective_target, &headers, &body_bytes, &shared.account_manager)
                .await
                .map(|b| b.map_err(|never: Infallible| match never {}).boxed());
        }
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
        guards,
    )
    .await
}

/// A request through `tailscale serve` (loopback peer + serve headers): allowed login + remote
/// token (mirrors `admitServeRequest`). On success the serve markers are stripped, and the
/// `x-api-key` / `Authorization: Bearer` header is removed only when it IS the remote token, so
/// a separate credential (e.g. BYOK HTTP Basic Auth) survives. Counted failures are answered
/// after an increasing delay. Returns the rejection response, if any.
async fn admit_serve_request(
    shared: &ServerShared,
    method: &Method,
    path_only: &str,
    headers: &mut HeaderMap,
) -> Option<Response<BoxBody>> {
    let remote = shared.current_remote();
    let shell_only = *method == Method::GET && path_only == "/teamproxy/hud";
    match remote_verdict(headers, remote.as_ref(), shell_only) {
        RemoteVerdict::Allow => {
            if !shell_only {
                shared.remote_failures.store(0, Ordering::Release);
            }
            strip_serve_headers(headers);
            let token = remote
                .as_ref()
                .and_then(|r| r.token.as_deref())
                .unwrap_or_default();
            let [api_key, bearer] = presented_keys(headers);
            if !token.is_empty() && constant_time_key_matches(api_key.as_deref(), token) {
                headers.remove("x-api-key");
            }
            if !token.is_empty() && constant_time_key_matches(bearer.as_deref(), token) {
                headers.remove(http::header::AUTHORIZATION);
            }
            None
        }
        RemoteVerdict::Deny {
            status,
            error_type,
            message,
        } => {
            // "Remote access is off" is a configuration answer, not a guess: never slowed down.
            let remote_on = remote
                .as_ref()
                .is_some_and(|r| r.enabled && r.token.as_deref().is_some_and(|t| !t.is_empty()));
            if remote_on {
                let failures = shared.remote_failures.fetch_add(1, Ordering::AcqRel) + 1;
                tokio::time::sleep(Duration::from_millis(failure_delay_ms(failures))).await;
            }
            Some(json_response(
                StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN),
                json!({ "type": "error", "error": { "type": error_type, "message": message } }),
            ))
        }
    }
}

/// Local `/teamproxy/*` admission (mirrors `admitLocalTeamproxy`): loopback `Host` only, no
/// cross-site non-GET, and — whenever `proxy.apiKey` or `remote.token` is configured — one of
/// them presented as `x-api-key` / `Authorization: Bearer` (constant-time). Only the static HUD
/// shell (`GET /teamproxy/hud`) and the identity challenge (`GET /teamproxy/identity`) are open
/// without a key. Returns the rejection response, if any.
fn admit_local_teamproxy(
    shared: &ServerShared,
    method: &Method,
    path_only: &str,
    headers: &HeaderMap,
) -> Option<Response<BoxBody>> {
    let host_ok = is_loopback_host(headers.get("host").and_then(|v| v.to_str().ok()));
    if !host_ok || (*method != Method::GET && is_cross_site(headers)) {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            json!({ "type": "error", "error": { "type": "permission_error", "message": "Cross-site or non-loopback-host request to the teamproxy surface." } }),
        ));
    }
    // The identity challenge is open without a key: its whole point is to let a client check
    // the server before it sends the key (it reveals only an HMAC under that key).
    if *method == Method::GET && (path_only == "/teamproxy/hud" || path_only == IDENTITY_PATH) {
        return None;
    }
    let proxy_key = shared
        .config
        .read()
        .unwrap()
        .proxy
        .api_key
        .clone()
        .filter(|k| !k.is_empty());
    // A token left behind by `remote off` is not a live credential: only an enabled remote
    // surface lends its token to the local control plane.
    let remote_token = shared
        .current_remote()
        .filter(|r| r.enabled)
        .and_then(|r| r.token)
        .filter(|t| !t.is_empty());
    if proxy_key.is_none() && remote_token.is_none() {
        return None;
    }
    let presented = presented_keys(headers);
    let accepted = presented.iter().any(|k| {
        proxy_key
            .as_deref()
            .is_some_and(|pk| constant_time_key_matches(k.as_deref(), pk))
            || remote_token
                .as_deref()
                .is_some_and(|rt| constant_time_key_matches(k.as_deref(), rt))
    });
    if accepted {
        return None;
    }
    Some(json_response(
        StatusCode::UNAUTHORIZED,
        json!({ "type": "error", "error": { "type": "authentication_error", "message": "The teamproxy surface needs the proxy API key or the remote token." } }),
    ))
}

/// Whether a non-BYOK request rides the loopback trust path and so must carry a loopback `Host`
/// (DNS-rebinding fence). True when the listener itself is loopback-bound or the peer is a
/// loopback socket — not for a Tailscale-served request (its `Host` is the tailnet name), and not
/// for a direct non-loopback peer of an all-interfaces bind (a Docker container dialing
/// `host.docker.internal` with the proxy API key: authenticated by that key, not by locality).
fn loopback_host_fence_applies(is_remote_serve: bool, bind_is_loopback: bool, peer_is_loopback: bool) -> bool {
    !is_remote_serve && (bind_is_loopback || peer_is_loopback)
}

/// DNS-rebinding / CSRF fence for a non-BYOK request on the loopback trust path: the `Host`
/// must name a loopback address and the request must not carry browser cross-site markers.
/// A missing `Host` passes: every browser sends one (a page cannot remove it), so a request
/// without it is a local raw client (HTTP/1.0), not a rebound page; a repeated `Host`, a
/// non-text one or a non-loopback name is refused.
fn loopback_request_fence(headers: &HeaderMap) -> Option<Response<BoxBody>> {
    let mut hosts = headers.get_all(http::header::HOST).iter();
    let host_ok = match (hosts.next(), hosts.next()) {
        (None, _) => true,
        (Some(h), None) => is_loopback_host(h.to_str().ok().map(str::trim)),
        (Some(_), Some(_)) => false,
    };
    if !host_ok || is_cross_site(headers) {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            json!({ "type": "error", "error": { "type": "permission_error", "message": "Cross-site or non-loopback-host request to a local proxy surface." } }),
        ));
    }
    None
}

enum BodyReadError {
    TooLarge,
    TimedOut,
    Io(String),
}

/// Buffer a client request body under `max_bytes` within `timeout` (slow-loris bound).
async fn read_bounded_body(
    mut body: Incoming,
    max_bytes: usize,
    timeout: Duration,
) -> std::result::Result<Vec<u8>, BodyReadError> {
    let read = async {
        let mut out = Vec::new();
        while let Some(frame_res) = body.frame().await {
            match frame_res {
                Ok(frame) => {
                    if let Ok(data) = frame.into_data() {
                        if out.len().saturating_add(data.len()) > max_bytes {
                            return Err(BodyReadError::TooLarge);
                        }
                        out.extend_from_slice(&data);
                    }
                }
                Err(e) => return Err(BodyReadError::Io(e.to_string())),
            }
        }
        Ok(out)
    };
    match tokio::time::timeout(timeout, read).await {
        Ok(res) => res,
        Err(_) => Err(BodyReadError::TimedOut),
    }
}

/// The explicit client error for a body that could not be buffered: 413 too large,
/// 408 timed out, 400 broken stream. The connection is closed (the rest of the body is unread).
fn body_read_error_response(err: BodyReadError) -> Response<BoxBody> {
    let (status, message) = match err {
        BodyReadError::TooLarge => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "Request body too large".to_string(),
        ),
        BodyReadError::TimedOut => (
            StatusCode::REQUEST_TIMEOUT,
            "Request body timed out".to_string(),
        ),
        BodyReadError::Io(e) => (
            StatusCode::BAD_REQUEST,
            format!("Failed reading request body: {}", redact_log_line(&e)),
        ),
    };
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header(http::header::CONNECTION, "close")
        .body(full_body(
            json!({ "type": "error", "error": { "type": "invalid_request_error", "message": message } })
                .to_string(),
        ))
        .unwrap()
}

/// Read a small JSON control body. `Ok(Value::Null)` for an empty body; `Err` carries the
/// 413/408/400 (too large, timed out, broken, or not JSON) to answer with. A non-empty body must
/// be declared `application/json` (415 otherwise): a browser can send a "simple" cross-site
/// `text/plain` POST without a CORS preflight, and that body must never reach a control action.
async fn read_control_json(
    req: Request<Incoming>,
    timeout: Duration,
) -> std::result::Result<Value, Response<BoxBody>> {
    let json_declared = teamproxy_core::byok::is_json_content_type(req.headers());
    let raw = read_bounded_body(req.into_body(), CONTROL_BODY_MAX_BYTES, timeout)
        .await
        .map_err(body_read_error_response)?;
    if raw.is_empty() {
        return Ok(Value::Null);
    }
    if !json_declared {
        return Err(json_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            json!({ "error": { "type": "invalid_request_error", "message": "Control request bodies must be sent as Content-Type: application/json." } }),
        ));
    }
    serde_json::from_slice(&raw).map_err(|_| {
        json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": { "type": "invalid_request_error", "message": "Invalid JSON body." } }),
        )
    })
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

    let body_timeout = IoLimits::from_config(&shared.config.read().unwrap()).request_body_timeout;

    if method == Method::POST && path == "/teamclaude/accounts/sync" {
        return match reload_shared_from_disk(&shared).await {
            Ok(total) => json_response(StatusCode::OK, json!({ "ok": true, "total": total })),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": { "type": "account_sync_failed", "message": redact_log_line(&e.to_string()) } }),
            ),
        };
    }

    if method == Method::POST && path == "/teamclaude/rotate" {
        let parsed = match read_control_json(req, body_timeout).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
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
        let cfg = shared.config.read().unwrap().clone();
        if cfg.pool_kind() != PoolKind::Codex {
            return json_response(
                StatusCode::NOT_FOUND,
                json!({ "error": { "type": "not_found_error", "message": "Codex pool only." } }),
            );
        }
        // Body-free operator trigger naming its account explicitly (`?account=<name>`,
        // URL-decoded) — never "whichever account happens to be first".
        let body_free = req
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .is_none_or(|v| v.as_bytes() == b"0")
            && !req.headers().contains_key(http::header::TRANSFER_ENCODING);
        if !body_free {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({ "type": "error", "error": { "type": "invalid_request_error", "message": "Reset credit redemption does not accept a body; pass ?account=<name>." } }),
            );
        }
        let requested = req.uri().query().and_then(|q| {
            url::form_urlencoded::parse(q.as_bytes())
                .find(|(k, _)| k == "account")
                .map(|(_, v)| v.into_owned())
        });
        let target = requested.filter(|n| !n.is_empty()).and_then(|n| {
            shared
                .account_manager
                .list_all_accounts()
                .into_iter()
                .find(|a| a.name == n)
        });
        let Some(acct) = target else {
            return json_response(
                StatusCode::NOT_FOUND,
                json!({ "type": "error", "error": { "type": "not_found_error", "message": "Unknown Codex account; pass ?account=<name>." } }),
            );
        };
        // Explicit operator intent bypasses the automatic eligibility (cooldown, reserve,
        // exhaustion) but keeps the per-account single flight; the token is refreshed first.
        let result = redeem_reset_credit(&shared, &cfg, acct.id, None).await;
        let reset = result.as_ref().is_some_and(|r| r.reset);
        return json_response(
            if reset { StatusCode::OK } else { StatusCode::CONFLICT },
            json!({
                "ok": reset,
                "account": acct.name,
                "reset": reset,
                "resetApplied": reset,
                "joined": result.as_ref().is_some_and(|r| r.joined),
                "outcome": result.as_ref().map(|r| serde_json::to_value(&r.outcome).unwrap_or(Value::Null)),
            }),
        );
    }

    json_response(
        StatusCode::NOT_FOUND,
        json!({ "error": { "type": "not_found_error", "message": "Unknown /teamclaude resource." } }),
    )
}

// ── Control plane: `/teamproxy/*` (local, GUI & remote) ──────────────────

/// The one rule for a BYOK key in a `/teamproxy/byok/*` answer (status, enable, rotate): the
/// plaintext goes to the local operator only. A Tailscale-served caller gets `null` (the answer's
/// `hasKey` / `hasSharedKey` says whether one exists) — it may manage BYOK remotely, but a key
/// never travels over the remote surface. An empty key is `null` for everyone.
fn byok_key_for_caller(key: &str, is_remote_serve: bool) -> Value {
    if is_remote_serve || key.is_empty() {
        Value::Null
    } else {
        Value::String(key.to_string())
    }
}

/// `GET /teamproxy/identity?nonce=<hex>` (loopback only, no key): proves this server holds
/// `proxy.apiKey` by answering `{lifecycleId, proof}` (see `teamproxy_core::server_identity`).
fn identity_response(
    req: &Request<Incoming>,
    is_remote_serve: bool,
    shared: &ServerShared,
) -> Response<BoxBody> {
    if is_remote_serve {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({ "type": "error", "error": { "type": "permission_error", "message": "The identity challenge is local-only." } }),
        );
    }
    let nonce = req.uri().query().and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "nonce")
            .map(|(_, v)| v.into_owned())
    });
    let Some(nonce) = nonce.filter(|n| is_valid_identity_nonce(n)) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "type": "error", "error": { "type": "invalid_request_error", "message": "Pass ?nonce=<32-128 hex characters>." } }),
        );
    };
    // Never empty: startup and every reload refuse a config without `proxy.apiKey`
    // (`assert_safe_for_server`), and an empty-key proof never verifies on the client.
    let api_key = shared
        .config
        .read()
        .unwrap()
        .proxy
        .api_key
        .clone()
        .unwrap_or_default();
    json_response(
        StatusCode::OK,
        json!({
            "lifecycleId": shared.lifecycle_id,
            "proof": identity_proof(&api_key, &nonce, &shared.lifecycle_id, shared.bound_port),
        }),
    )
}

async fn handle_teamproxy_control(
    req: Request<Incoming>,
    method: Method,
    path: &str,
    _headers: HeaderMap,
    is_remote_serve: bool,
    shared: Arc<ServerShared>,
) -> Response<BoxBody> {
    let pool = shared.account_manager.pool_kind();
    let body_timeout = IoLimits::from_config(&shared.config.read().unwrap()).request_body_timeout;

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

    if method == Method::GET && path == IDENTITY_PATH {
        return identity_response(&req, is_remote_serve, &shared);
    }

    if method == Method::GET && path == "/teamproxy/status" {
        let snapshot = shared.account_manager.get_status(true);
        let (byok_cfg, _) = shared.resolve_byok_config();
        let port = shared.config.read().unwrap().effective_port();
        let host = serde_json::to_value(shared.host_tracker.sample()).unwrap_or(Value::Null);
        let active_requests = shared.active_requests.load(Ordering::Relaxed) as u64;
        let mut body = build_teamproxy_status(
            &snapshot,
            pool,
            TEAMPROXY_VERSION,
            shared.byok_stats.snapshot(&byok_cfg, port),
            host,
            active_requests,
        );
        if let Some(obj) = body.as_object_mut() {
            let pending = shared.pending_upgrade.lock().unwrap().clone();
            obj.insert("pendingUpgrade".into(), json!(pending));
            obj.insert("supervision".into(), json!(shared.supervision));
            obj.insert(
                "autoUpdate".into(),
                json!(
                    teamproxy_core::auto_update::load_auto_update_enabled()
                        && !teamproxy_core::auto_update::auto_update_disabled_by_env()
                ),
            );
            if let Some(ref dot) = shared.dot_controller {
                obj.insert(
                    "dot".into(),
                    serde_json::to_value(dot.status_snapshot()).unwrap_or(Value::Null),
                );
            }
        }
        return json_response(StatusCode::OK, body);
    }

    if path == "/teamproxy/dot" || path.starts_with("/teamproxy/dot/") {
        let ctrl_body = if method == Method::POST {
            match read_bounded_body(req.into_body(), CONTROL_BODY_MAX_BYTES, body_timeout).await {
                Ok(b) => b,
                Err(e) => return body_read_error_response(e),
            }
        } else {
            Vec::new()
        };
        return handle_dot_control_endpoint(
            &method,
            path,
            &ctrl_body,
            is_remote_serve,
            shared.dot_controller.as_ref(),
        )
        .await;
    }

    // The shared BYOK master key and its Basic Auth unlock every pool on this machine: reading or
    // changing them is a local operator action, never one a Tailscale-served caller may take.
    if is_remote_serve
        && (path == "/teamproxy/byok/shared" || path.starts_with("/teamproxy/byok/shared/"))
    {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({ "error": { "type": "permission_error", "message": "Shared BYOK settings are local-only." } }),
        );
    }

    // BYOK management endpoints (`/teamproxy/byok/status|enable|disable|rotate` & `/teamproxy/byok/shared/*`)
    if method == Method::GET && path == "/teamproxy/byok/status" {
        let (byok_norm, _, shared_err) = shared.resolve_byok_config_with_error();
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
                "apiKey": byok_key_for_caller(
                    if byok_norm.enabled { &byok_norm.api_key } else { "" },
                    is_remote_serve,
                ),
                "sharedEnabled": byok_norm.shared_enabled,
                "hasSharedKey": !byok_norm.shared_api_key.is_empty(),
                "sharedApiKey": byok_key_for_caller(&byok_norm.shared_api_key, is_remote_serve),
                "basicAuthEnabled": byok_norm.basic_auth_enabled,
                "username": if byok_norm.basic_auth_enabled { byok_norm.username.as_str() } else { "" },
                "allowLocalWithoutKey": byok_norm.allow_local_without_key,
                "minUsableAccounts": byok_norm.min_usable_accounts,
                "maxConcurrent": byok_norm.max_concurrent,
                "error": byok_norm.error,
                "sharedError": shared_err,
                "stats": shared.byok_stats.snapshot(&byok_norm, port),
            }),
        );
    }

    if method == Method::GET && path == "/teamproxy/byok/shared/status" {
        let (_, shared_opt, shared_err) = shared.resolve_byok_config_with_error();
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
                "apiKey": byok_key_for_caller(
                    if shared_cfg.has_valid_key() { &shared_cfg.api_key } else { "" },
                    is_remote_serve,
                ),
                "basicAuthEnabled": shared_cfg.has_basic_auth(),
                "username": if shared_cfg.has_basic_auth() { shared_cfg.username.as_str() } else { "" },
                "prefix": norm_prefix,
                "minUsableAccounts": shared_cfg.min_usable_accounts,
                "maxConcurrent": shared_cfg.max_concurrent,
                "baseUrl": format_byok_base_url(port, &norm_prefix),
                "sharedError": shared_err,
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
        let p = shared.shared_byok_path.clone();
        match run_blocking(move || rotate_shared_byok_key(&p)).await {
            Ok(updated) => {
                shared.refresh_shared_byok_cache(&updated);
                return json_response(
                    StatusCode::OK,
                    json!({
                        "ok": true,
                        "apiKey": byok_key_for_caller(&updated.api_key, is_remote_serve),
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
                    json!({ "error": { "type": "byok_shared_rotate_failed", "message": redact_log_line(&e.to_string()) } }),
                );
            }
        }
    }

    if path == "/teamproxy/byok/shared/auth" {
        let body_json: Value = match read_control_json(req, body_timeout).await {
            Ok(v) if v.is_object() => v,
            Err(resp) => return resp,
            Ok(_) => {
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
        let byok_path = shared.shared_byok_path.clone();
        if let Some(en) = enabled_opt {
            let p = byok_path.clone();
            match run_blocking(move || set_shared_byok_enabled(&p, en)).await {
                Ok(u) => updated_opt = Some(u),
                Err(e) => {
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": { "type": "byok_shared_auth_failed", "message": redact_log_line(&e.to_string()) } }),
                    );
                }
            }
        }
        if should_clear {
            let p = byok_path.clone();
            match run_blocking(move || clear_shared_byok_basic_auth(&p)).await {
                Ok(u) => updated_opt = Some(u),
                Err(e) => {
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": { "type": "byok_shared_auth_failed", "message": redact_log_line(&e.to_string()) } }),
                    );
                }
            }
        } else if let Some((u, p)) = set_creds {
            let (u, p, path) = (u.to_string(), p.to_string(), byok_path.clone());
            // PBKDF2 hashing is CPU-bound: keep it off the async workers.
            match run_blocking(move || set_shared_byok_basic_auth(&path, &u, &p)).await {
                Ok(updated) => updated_opt = Some(updated),
                Err(e) => {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": { "type": "invalid_request_error", "message": redact_log_line(&e.to_string()) } }),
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
        let body_json = match read_control_json(req, body_timeout).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        // `allowLocalWithoutKey` opens BYOK to every local process without a key: a local
        // operator decision a remote caller may not make (refused, not silently ignored).
        if is_remote_serve && body_json.get("allowLocalWithoutKey").is_some() {
            return json_response(
                StatusCode::FORBIDDEN,
                json!({ "error": { "type": "permission_error", "message": "allowLocalWithoutKey can only be changed locally." } }),
            );
        }
        let allow_local = body_json
            .get("allowLocalWithoutKey")
            .and_then(|v| v.as_bool());
        let (_, shared_byok) = shared.resolve_byok_config();
        let update_res = update_config(&shared, move |cfg| {
            if let Some(al) = allow_local {
                cfg.byok
                    .get_or_insert_with(Default::default)
                    .allow_local_without_key = Some(al);
            }
            Ok(enable_byok(cfg, shared_byok.as_ref()))
        })
        .await;
        match update_res {
            Ok((updated_cfg, enabled_res)) => {
                shared.install_config(updated_cfg);
                return json_response(
                    StatusCode::OK,
                    json!({
                        "ok": true,
                        "enabled": enabled_res.enabled,
                        "generated": enabled_res.generated,
                        "hasKey": !enabled_res.api_key.is_empty(),
                        "apiKey": byok_key_for_caller(&enabled_res.api_key, is_remote_serve),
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
                    json!({ "error": { "type": "byok_enable_failed", "message": redact_log_line(&e.to_string()) } }),
                );
            }
        }
    }

    if path == "/teamproxy/byok/disable" {
        let update_res = update_config(&shared, |cfg| {
            disable_byok(cfg);
            Ok(())
        })
        .await;
        match update_res {
            Ok((updated_cfg, ())) => {
                shared.install_config(updated_cfg);
                return json_response(StatusCode::OK, json!({ "ok": true, "enabled": false }));
            }
            Err(e) => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": { "type": "byok_disable_failed", "message": redact_log_line(&e.to_string()) } }),
                );
            }
        }
    }

    if path == "/teamproxy/byok/rotate" {
        let update_res = update_config(&shared, |cfg| Ok(rotate_byok_key(cfg))).await;
        match update_res {
            Ok((updated_cfg, fresh_key)) => {
                shared.install_config(updated_cfg);
                return json_response(
                    StatusCode::OK,
                    json!({
                        "ok": true,
                        "hasKey": !fresh_key.is_empty(),
                        "apiKey": byok_key_for_caller(&fresh_key, is_remote_serve),
                    }),
                );
            }
            Err(e) => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": { "type": "byok_rotate_failed", "message": redact_log_line(&e.to_string()) } }),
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
    // The remote surface offers the account actions of the canonical server only
    // (enable/disable/priority/use); deleting an account is a local operator action.
    if is_remote_serve && action == "remove" {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({ "error": { "type": "permission_error", "message": "Account removal is local-only." } }),
        );
    }

    let all = shared.account_manager.list_all_accounts();
    let Some(acct) = all.get(n - 1).cloned() else {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": { "type": "not_found_error", "message": format!("No account number {n}.") } }),
        );
    };

    let body_json = match read_control_json(req, body_timeout).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // Guard stale UI selections via `id` / `name` -> 409 account_changed.
    if let Some(expected_id) = body_json
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if expected_id != acct.config_id {
            return json_response(
                StatusCode::CONFLICT,
                json!({
                    "error": "account_changed",
                    "n": n,
                    "id": acct.config_id,
                    "name": acct.name,
                }),
            );
        }
    }
    if let Some(expected_name) = body_json.get("name").and_then(|v| v.as_str()) {
        if expected_name != acct.name {
            return json_response(
                StatusCode::CONFLICT,
                json!({
                    "error": "account_changed",
                    "n": n,
                    "id": acct.config_id,
                    "name": acct.name,
                }),
            );
        }
    }

    if action == "use" {
        // Manual switchover (useAccountNow): an account blocked only by its limit is measured once
        // first — the operator may just have reset it upstream, which local numbers cannot know.
        let use_target = if acct.config_id.is_empty() {
            acct.name.as_str()
        } else {
            acct.config_id.as_str()
        };
        let mut verdict = shared.account_manager.use_account(use_target);
        if !verdict.ok && verdict.reason == Some("limit") {
            shared.warmup.remeasure_account(acct.id).await;
            verdict = shared.account_manager.use_account(use_target);
        }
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

    let acct_config_id = acct.config_id.clone();
    let acct_uuid = acct.account_uuid.clone();
    let acct_name = acct.name.clone();
    let action_owned = action.to_string();
    let update_res = update_accounts_config(&shared, move |cfg| {
        let Some(idx) = find_account_index_by_identity(
            &cfg.accounts,
            Some(acct_config_id.as_str()),
            acct_uuid.as_deref(),
            &acct_name,
        ) else {
            return Err(anyhow!("Account \"{}\" is not in the config.", acct_name));
        };
        if action_owned == "remove" {
            cfg.accounts.remove(idx);
            return Ok((Vec::new(), None, None));
        }
        apply_account_action_to_config(&mut cfg.accounts, idx, &action_owned, prio_edit.as_ref());
        Ok((
            tied_with(&cfg.accounts, idx),
            Some(cfg.accounts[idx].enabled != Some(false)),
            cfg.accounts[idx].priority,
        ))
    })
    .await;

    match update_res {
        Ok((tied_names, after_enabled, after_priority)) => {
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
            json!({ "error": { "type": "account_action_failed", "message": redact_log_line(&e.to_string()) } }),
        ),
    }
}

// ── Untouched raw relay (`/v1/oauth/token`) ──────────────────────────────

/// The one `Bearer` rule shared with BYOK auth and `remote::presented_keys`.
use teamproxy_core::byok::bearer_credential;

async fn relay_raw(
    shared: &ServerShared,
    method: Method,
    target: &str,
    headers: &HeaderMap,
    body: Vec<u8>,
) -> Response<BoxBody> {
    let (upstream, proxy_key, limits) = {
        let cfg = shared.config.read().unwrap();
        (
            cfg.effective_upstream(),
            cfg.proxy.api_key.clone().filter(|k| !k.is_empty()),
            IoLimits::from_config(&cfg),
        )
    };
    let url = format!("{}{}", upstream.trim_end_matches('/'), target);
    let conn_names = connection_header_names(headers);
    let mut out = HeaderMap::new();
    for (k, v) in headers {
        let lower = k.as_str();
        if is_hop_header(lower, &conn_names)
            || lower == "accept-encoding"
            || lower == "content-length"
            // The local proxy key never leaves this machine.
            || lower == "x-api-key"
        {
            continue;
        }
        // Every `Authorization` value is judged (the map iterates repeated headers one by one),
        // and the scheme is case-insensitive (RFC 9110 §11.1): `bearer <proxy key>` stays home too.
        if k == http::header::AUTHORIZATION {
            let bearer = v.to_str().ok().and_then(bearer_credential);
            if proxy_key
                .as_deref()
                .is_some_and(|pk| constant_time_key_matches(bearer, pk))
            {
                continue;
            }
        }
        out.append(k.clone(), v.clone());
    }
    for (name, default) in [
        (http::header::CONTENT_TYPE, "application/json"),
        (http::header::ACCEPT, "application/json"),
        (http::header::USER_AGENT, "node"),
    ] {
        if !out.contains_key(&name) {
            out.insert(name, HeaderValue::from_static(default));
        }
    }
    let mut req = shared.http_client.request(method, &url).headers(out);
    if !body.is_empty() {
        req = req.body(body);
    }
    let deadline = tokio::time::Instant::now() + limits.upstream_response_timeout;
    let resp = match tokio::time::timeout_at(deadline, req.send()).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(e)) => {
            warn!(
                "[{}] Raw relay error: {}",
                shared.account_manager.pool_kind().display_title(),
                redact_log_line(&e.without_url().to_string())
            );
            return proxy_error_response(StatusCode::BAD_GATEWAY, "Upstream unreachable");
        }
        Err(_) => return proxy_error_response(StatusCode::BAD_GATEWAY, "Upstream response timed out."),
    };
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    match read_response_bounded(resp, limits.max_response_bytes, Some(deadline)).await {
        Ok(bytes) => build_buffered_response(status, &resp_headers, bytes),
        Err(ResponseReadError::TooLarge) => proxy_error_response(
            StatusCode::BAD_GATEWAY,
            "Upstream response exceeded the proxy limit.",
        ),
        Err(ResponseReadError::TimedOut) => {
            proxy_error_response(StatusCode::BAD_GATEWAY, "Upstream response timed out.")
        }
        Err(ResponseReadError::Io(_)) => {
            proxy_error_response(StatusCode::BAD_GATEWAY, "Upstream unreachable")
        }
    }
}

fn proxy_error_response(status: StatusCode, message: &str) -> Response<BoxBody> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(full_body(
            json!({ "type": "error", "error": { "type": "proxy_error", "message": message } })
                .to_string(),
        ))
        .unwrap()
}

enum ResponseReadError {
    TooLarge,
    TimedOut,
    Io(String),
}

/// Read an upstream (non-SSE) response body under `max_bytes`, optionally by `deadline`.
/// The upstream body is dropped (connection aborted) as soon as the cap is crossed.
async fn read_response_bounded(
    resp: reqwest::Response,
    max_bytes: usize,
    deadline: Option<tokio::time::Instant>,
) -> std::result::Result<Bytes, ResponseReadError> {
    if resp
        .content_length()
        .is_some_and(|n| n > max_bytes as u64)
    {
        return Err(ResponseReadError::TooLarge);
    }
    let read = async move {
        let mut stream = resp.bytes_stream();
        let mut out = bytes::BytesMut::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| ResponseReadError::Io(e.without_url().to_string()))?;
            if out.len().saturating_add(chunk.len()) > max_bytes {
                return Err(ResponseReadError::TooLarge);
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out.freeze())
    };
    match deadline {
        Some(d) => tokio::time::timeout_at(d, read)
            .await
            .unwrap_or(Err(ResponseReadError::TimedOut)),
        None => read.await,
    }
}

// ── Main proxied request forwarding loop ─────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn forward_request(
    shared: Arc<ServerShared>,
    method: Method,
    target: String,
    orig_headers: HeaderMap,
    orig_body: Vec<u8>,
    conn_id: &str,
    is_byok: bool,
    guards: RequestGuards,
) -> Response<BoxBody> {
    // Moved into a stream relay task when the answer is streamed; dropped on return otherwise.
    let mut guards = Some(guards);
    let cfg = shared.config.read().unwrap().clone();
    let pool = cfg.pool_kind();
    if pool == PoolKind::Gateway {
        // A path that would climb out of the gateway base is the client's fault: refuse it before
        // any account is spent instead of reporting it as an upstream connection failure.
        if let Err(err) = check_gateway_request_target(&target) {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({
                    "type": "error",
                    "error": { "type": "invalid_request_error", "message": err.to_string() }
                }),
            );
        }
    }
    let limits = IoLimits::from_config(&cfg);
    // Codex runtimes can keep a deprecated field after a model upgrade (normalizeCodexRequestBody).
    let orig_body = if pool == PoolKind::Codex {
        normalize_codex_request_body(&orig_body).unwrap_or(orig_body)
    } else {
        orig_body
    };
    // Only an inference answer carries the account's quota headers; the other pools are not
    // measured through their responses.
    let measures_quota = match pool {
        PoolKind::Anthropic => method == Method::POST && is_anthropic_inference_path(&target),
        PoolKind::Codex => method == Method::POST && is_codex_inference_path(&target),
        _ => true,
    };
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
    let mut current_model = request_model(&current_body, pool == PoolKind::Agy);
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
    // Accounts that answered a retryable 5xx / pre-stream failure to THIS request.
    let mut tried_5xx = HashSet::<u64>::new();
    let mut overload_retries = 0u32;
    let mut auth401 = HashMap::<u64, i64>::new();
    // Accounts skipped for THIS request: their token expired and the refresh just failed.
    let mut stale_credential = HashSet::<u64>::new();
    let mut reset_credit_pass_spent = false;
    // Accounts already redeemed+retried once by the account policy in this request.
    let mut reset_credit_retried = HashSet::<u64>::new();
    let mut last_429: Option<(StatusCode, HeaderMap, Bytes)> = None;
    // 429s dispatched before a reset credit landed, retried without excluding the account.
    let mut stale_429_retries = 0usize;
    // Last retryable upstream 5xx, answered if the defensive guard below ever trips.
    let mut last_5xx: Option<(StatusCode, HeaderMap, Bytes)> = None;

    // Termination: every `continue` below spends a bounded budget — an exclusion (at most the
    // pool size), the overload retry count, the continuity deadline (every wait is cut at it),
    // the model fallback chain, the single reset-credit pass, `reset_credit_retried`, or
    // `stale_429_retries` — and each budget runs out into a real answer (last 5xx / saved 429 /
    // pool-native 429 or 401). The guard below is only a backstop against a future branch that
    // forgets to spend one: it counts passes since the last timed wait (a continuity request
    // may legitimately wait many times inside its deadline) and is sized so no budgeted path
    // reaches it.
    // Each fallback model restarts the exclusions, so every model in the chain may walk the
    // whole pool again: the guard grows by one pool walk per fallback model.
    let n_accounts = shared.account_manager.account_count().max(1);
    let overload = overload_policy(&cfg);
    let loop_guard = n_accounts * (overload.max_retries as usize + 2) + fallback_queue.len() * n_accounts + 16;
    let mut passes_since_wait = 0usize;
    loop {
        // A global (non-exhaustion) 429 opened the shared cooldown: wait it out inside the
        // continuity budget before selecting (canonical `continuity.waitGlobal`).
        if continuity_enabled && wait_shared_cooldown(&shared, continuity_deadline).await {
            passes_since_wait = 0;
        }
        passes_since_wait += 1;
        if passes_since_wait > loop_guard {
            warn!(
                "[{}] Request retry loop hit its defensive guard ({loop_guard} passes without a wait); answering with the last upstream error",
                pool.display_title()
            );
            if let Some((st, hdrs, bytes)) = last_5xx.take().or_else(|| last_429.take()) {
                return build_buffered_response(st, &hdrs, bytes);
            }
            return proxy_error_response(
                StatusCode::BAD_GATEWAY,
                "Proxy retry budget exhausted without an upstream answer.",
            );
        }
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
            .acquire_account_for(
                ex_opt,
                queue_timeout_ms,
                affinity_key.as_deref(),
                primary_model,
                None,
                measures_quota,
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
            // 0. Every account this request could still use refused its authentication (or is
            //    parked): that is an auth problem, answered before any reset-credit spend, model
            //    fallback or continuity wait would turn it into a quota answer.
            if !auth401.is_empty() {
                let live = shared.account_manager.enabled_non_error_account_ids();
                if live.iter().all(|id| auth401.contains_key(id)) {
                    return pool_auth_error(
                        pool,
                        "every account rejected this request's authentication; the accounts stay in rotation.",
                    );
                }
            }

            // 1. Codex automatic reset-credit redemption (fleet policy) before fallback / fail-fast.
            //    One pass per request; a walk that found no eligible candidate leaves the pass
            //    for a later account-policy redemption.
            if pool == PoolKind::Codex && reset_credits_cfg.enabled && !reset_credit_pass_spent {
                let cands = shared
                    .account_manager
                    .rank_codex_reset_credit_candidates(&reset_credits_cfg, current_model.as_deref());
                let mut redeemed = false;
                for cand in cands {
                    let Some(r) = redeem_reset_credit(
                        &shared,
                        &cfg,
                        cand.id,
                        Some(ResetCreditEligibility {
                            cfg: &reset_credits_cfg,
                            model: current_model.as_deref(),
                        }),
                    )
                    .await
                    else {
                        continue;
                    };
                    if r.reset {
                        reset_credit_pass_spent = true;
                        exclude.remove(&cand.id);
                        redeemed = true;
                        break;
                    }
                    if r.kind != ResetCreditOutcomeKind::NoSpend {
                        reset_credit_pass_spent = true;
                        break;
                    }
                }
                if redeemed {
                    continue;
                }
            }

            // 2. Model fallback chain if every account is blocked for current_model.
            if !fallback_queue.is_empty() {
                let next_model = fallback_queue.remove(0);
                if let Ok(mut json_body) = serde_json::from_slice::<Value>(&current_body) {
                    // The model is rewritten where the request named it (Agy: maybe `request.model`).
                    let slot = request_model_pointer(&json_body, pool == PoolKind::Agy)
                        .and_then(|p| json_body.pointer_mut(p));
                    if let Some(slot) = slot {
                        *slot = Value::String(next_model.clone());
                        if let Ok(rewritten) = serde_json::to_vec(&json_body) {
                            current_body = rewritten;
                            current_model = Some(next_model);
                            reset_exclusions(&mut exclude, &auth401);
                            continue;
                        }
                    }
                }
            }

            // 3. An account skipped only for a failed refresh of its expired token can serve
            //    again once the refresh goes through: a short retryable answer. Checked first: it
            //    is this request's own evidence, the reason below is the pool's.
            if stale_credential.iter().any(|id| exclude.contains(id)) {
                return pool_short_retry(pool, "an account's token expired and could not be refreshed.");
            }

            // 4. Why nothing could be acquired, judged from live state by one rule for every pool.
            //    A request that has excluded every account is judged on the pool as a whole, minus
            //    the accounts that refused its authentication: those have room but cannot serve it.
            let live = shared.account_manager.enabled_non_error_account_ids();
            let all_tried = live.iter().all(|id| eff_exclude.contains(id));
            if all_tried {
                eff_exclude.retain(|id| auth401.contains_key(id));
            }
            let reason = shared
                .account_manager
                .acquire_failure_reason(Some(&eff_exclude), current_model.as_deref());
            match reason {
                // Waiting heals neither: answered at once.
                AcquireFailureReason::NoEnabledAccounts => {
                    let cli = pool.cli_name();
                    let message = if shared.account_manager.account_count() == 0 {
                        format!("no account is signed in. Sign in with `{cli} login`.")
                    } else {
                        format!("every account is turned off. Turn one on (`{cli} enable <n>`) or sign in with `{cli} login`.")
                    };
                    return pool_auth_error(pool, &message);
                }
                AcquireFailureReason::AllAuthError => {
                    let cli = pool.cli_name();
                    return pool_auth_error(
                        pool,
                        &format!("no enabled account has a working login. Sign in again with `{cli} login` (see `{cli} status`)."),
                    );
                }
                // A slot frees within seconds: never another account's reset, never a long wait.
                AcquireFailureReason::AllCapped => {
                    // An account this request already tried still has a free slot: nothing is busy,
                    // the upstream refused. Its last 429 is the answer (not for Agy, whose saved 429
                    // may carry another account's quota reset days away).
                    if all_tried
                        && pool != PoolKind::Agy
                        && shared
                            .account_manager
                            .any_usable(Some(&eff_exclude), current_model.as_deref())
                    {
                        if let Some((st, hdrs, bytes)) = last_429 {
                            return build_buffered_response(st, &hdrs, bytes);
                        }
                    }
                    return pool_short_retry(pool, "every account is busy (at its concurrency limit).");
                }
                AcquireFailureReason::SwitchDraining
                | AcquireFailureReason::ShortCooldown { .. }
                | AcquireFailureReason::QuotaExhausted => {}
            }

            // 5. Continuity sleep vs fleet-wide fail-fast: only for a limit that lifts by itself,
            //    or for the switch away from a limited account.
            if let Some(deadline) = continuity_deadline {
                let remaining_ms = deadline - now_ms();
                let recovery = match reason {
                    AcquireFailureReason::SwitchDraining => None,
                    AcquireFailureReason::ShortCooldown { retry_ms } => Some((retry_ms, None)),
                    _ => shared
                        .account_manager
                        .soonest_recovery_ms(current_model.as_deref()),
                };
                let fail_fast = recovery.as_ref().is_some_and(|&(rec_ms, _)| rec_ms > remaining_ms);
                if !fail_fast && remaining_ms > 0 {
                    let sleep_ms = recovery
                        .map(|(ms, _)| ms.clamp(200, (continuity_max_sleep_ms as i64).max(200)))
                        .unwrap_or(1000)
                        .min(remaining_ms) as u64;
                    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                    passes_since_wait = 0;
                    reset_exclusions(&mut exclude, &auth401);
                    tried_capacity.clear();
                    continue;
                }
            }

            // 6. Dead end: replay saved upstream 429, else format pool-native 429. An Agy pool that
            //    is only briefly cooling answers that live cause: a saved 429 may carry another
            //    account's quota reset days away.
            if reason == AcquireFailureReason::SwitchDraining {
                return pool_short_retry(pool, "switching accounts once the current one has finished its requests.");
            }
            let agy_short = match reason {
                AcquireFailureReason::ShortCooldown { retry_ms } if pool == PoolKind::Agy => Some(retry_ms),
                _ => None,
            };
            if let Some((st, hdrs, bytes)) = last_429.filter(|_| agy_short.is_none()) {
                return build_buffered_response(st, &hdrs, bytes);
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
                PoolKind::Agy => match agy_short {
                    Some(retry_ms) => {
                        let secs = ((retry_ms + 999) / 1000).max(1) as u64;
                        json_response_with_retry(
                            StatusCode::TOO_MANY_REQUESTS,
                            agy_retry_body(
                                "TeamAgy: every account is cooling down after a short upstream limit.",
                                secs,
                            ),
                            secs,
                        )
                    }
                    None => {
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
                },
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

        // The slot is owned by this guard from here on: every exit path releases it once.
        let slot = AccountSlotGuard::new(&shared.account_manager, acct.id);

        // Ensure OAuth token is fresh before dispatching.
        let refreshed = shared.account_manager.ensure_token_fresh(acct.id, false).await;
        // The refresh may have parked the account (refresh failure / revoked) or the operator
        // may have removed it meanwhile: never dispatch on a retired or errored credential.
        if !shared
            .account_manager
            .enabled_non_error_account_ids()
            .contains(&acct.id)
        {
            drop(slot);
            exclude.insert(acct.id);
            continue;
        }
        // A failed refresh of an already-expired token. Sending it would only earn 401s that
        // count as auth evidence and park a healthy account `auth-revoked`: skip it.
        if refreshed.is_err()
            && shared.account_manager.credential_expired(acct.id)
        {
            drop(slot);
            exclude.insert(acct.id);
            stale_credential.insert(acct.id);
            continue;
        }
        let mut live_cred = shared
            .account_manager
            .list_all_accounts()
            .into_iter()
            .find(|a| a.id == acct.id)
            .map(|a| a.credential)
            .unwrap_or_else(|| acct.credential.clone());
        // The reset marker as this dispatch saw it: a later reset credit changes it.
        let reset_at_dispatch = if pool == PoolKind::Codex {
            shared.account_manager.codex_reset_credit_reset_at(acct.id)
        } else {
            None
        };

        // Same-account 401 refresh retry loop (keeps slot).
        let mut forced_refresh_tried = false;
        let mut refreshed_on_401 = false;
        let outcome = loop {
            let dispatched_at = now_ms();
            let deadline = tokio::time::Instant::now() + limits.upstream_response_timeout;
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
                deadline,
            )
            .await;

            match send_res {
                Err(err) => {
                    // Only a failed connect proves nothing left: a timeout or a connection
                    // dropped after the body went out may follow a request the upstream got.
                    let not_sent = err
                        .downcast_ref::<reqwest::Error>()
                        .is_some_and(reqwest::Error::is_connect);
                    break AttemptOutcome::NetworkError {
                        msg: err.to_string(),
                        not_sent,
                    };
                }
                Ok(resp) => {
                    let status = resp.status();
                    let resp_headers = resp.headers().clone();

                    // A response to a request dispatched before this account's reset credit
                    // landed describes the pre-reset meter: its headers must not re-mark the
                    // freshly reset account, and its 429 is retried rather than throttled.
                    let stale_after_reset = pool == PoolKind::Codex && {
                        let now_reset = shared.account_manager.codex_reset_credit_reset_at(acct.id);
                        now_reset.is_some() && now_reset != reset_at_dispatch
                    };
                    // A held fold still records the request itself (usage / lastUsed).
                    let no_headers = HeaderMap::new();
                    shared.account_manager.update_quota(
                        acct.id,
                        if stale_after_reset { &no_headers } else { &resp_headers },
                        Some(status.as_u16()),
                    );

                    // 401 handling: one forced refresh retry (unless refresh_unhelpful), then evidence rule.
                    if status == StatusCode::UNAUTHORIZED {
                        let body_bytes =
                            match read_response_bounded(resp, limits.max_response_bytes, Some(deadline)).await {
                                Ok(b) => b,
                                Err(_) => Bytes::new(),
                            };
                        // A freshly refreshed token refused as well: no forced refresh on this
                        // account's 401s until it is accepted or gets new credentials.
                        if refreshed_on_401 {
                            shared.account_manager.mark_refresh_unhelpful(acct.id);
                        }
                        if !forced_refresh_tried
                            && acct.account_type == "oauth"
                            && acct.refresh_token.as_deref().is_some_and(|t| !t.is_empty())
                            && pool != PoolKind::Cursor
                            && !shared.account_manager.is_refresh_unhelpful(acct.id)
                        {
                            forced_refresh_tried = true;
                            // Refresh only if the refused token is still the account's: when N
                            // concurrent requests hit the same 401, the first one rotates and the
                            // rest retry on its token — a rotating provider (Grok, Codex) is never
                            // spun N times, revoking each refresh token it just issued.
                            if let Ok(Some(new_toks)) = shared
                                .account_manager
                                .ensure_token_fresh_if_matching(acct.id, &live_cred)
                                .await
                            {
                                refreshed_on_401 = true;
                                live_cred = new_toks.access_token;
                                continue;
                            }
                        }
                        break AttemptOutcome::Auth401 {
                            dispatched_at,
                            headers: resp_headers,
                            body: body_bytes,
                        };
                    }

                    // Every other status is read here as a bounded buffered body, except a
                    // success/pass-through event stream (relayed chunk by chunk below).
                    let ct = resp_headers
                        .get("content-type")
                        .and_then(|v| v.to_str().ok());
                    let codex_implicit_stream = ct.is_none()
                        && pool == PoolKind::Codex
                        && method == Method::POST
                        && status.is_success()
                        && serde_json::from_slice::<Value>(&current_body)
                            .ok()
                            .and_then(|v| v.get("stream").and_then(Value::as_bool))
                            == Some(true);
                    // Cursor agent RPCs over HTTP/1.1 (`useHttp1ForAgent`) answer a Connect
                    // server stream: relayed live, never buffered whole.
                    let connect_stream = pool == PoolKind::Cursor
                        && ct.is_some_and(|c| c.starts_with("application/connect+"));
                    let streaming = (is_event_stream(ct) || codex_implicit_stream || connect_stream)
                        && status != StatusCode::TOO_MANY_REQUESTS
                        && !status.is_server_error()
                        && !(status == StatusCode::NOT_FOUND && pool == PoolKind::Anthropic)
                        && !(status == StatusCode::BAD_REQUEST && pool == PoolKind::Codex)
                        && !(status == StatusCode::FORBIDDEN && pool == PoolKind::Anthropic);
                    if streaming {
                        // A Connect stream is judged by its first envelope (below), not its status.
                        if status.is_success() && !connect_stream {
                            on_upstream_success(&shared, pool, acct.id, &auth401);
                            commit_anthropic_template(
                                &shared, pool, is_byok, &method, &target, &orig_headers,
                                &current_body, current_model.as_deref(), status, &resp_headers,
                            );
                        }
                        break AttemptOutcome::StreamResponse {
                            status,
                            headers: resp_headers,
                            response: resp,
                        };
                    }
                    let body_bytes =
                        match read_response_bounded(resp, limits.max_response_bytes, Some(deadline)).await {
                            Ok(b) => b,
                            Err(ResponseReadError::TooLarge) => {
                                break AttemptOutcome::ResponseTooLarge { status }
                            }
                            Err(ResponseReadError::TimedOut) => {
                                break AttemptOutcome::NetworkError {
                                    msg: "Upstream response timed out".to_string(),
                                    not_sent: false,
                                }
                            }
                            Err(ResponseReadError::Io(e)) => {
                                break AttemptOutcome::NetworkError {
                                    msg: e,
                                    not_sent: false,
                                }
                            }
                        };

                    // 429 handling
                    if status == StatusCode::TOO_MANY_REQUESTS {
                        break AttemptOutcome::RateLimited429 {
                            headers: resp_headers,
                            body: body_bytes,
                            stale_after_reset,
                        };
                    }

                    // Anthropic 403 "subscription access disabled" on an OAuth account: park +
                    // persist the account and replay elsewhere (the upstream rejected the request
                    // before doing work). Any other 403 passes through untouched.
                    if status == StatusCode::FORBIDDEN
                        && pool == PoolKind::Anthropic
                        && acct.account_type == "oauth"
                    {
                        if is_claude_subscription_access_disabled(&body_bytes) {
                            shared.account_manager.set_subscription_disabled(acct.id, true);
                            break AttemptOutcome::SubscriptionDisabled403 {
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

                    // 404 model entitlement check (Anthropic)
                    if status == StatusCode::NOT_FOUND && pool == PoolKind::Anthropic {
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

                    // 400 Codex unsupported model quarantine (exact upstream sentence, OAuth
                    // accounts only; fail closed — never replay the original POST).
                    if status == StatusCode::BAD_REQUEST
                        && pool == PoolKind::Codex
                        && acct.account_type == "oauth"
                    {
                        if let Some(ref m) = current_model {
                            if is_codex_chatgpt_model_unsupported(&body_bytes, m) {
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
                        // Agy inference `503 UNAVAILABLE` (or a bodiless 503): refused before any
                        // generation, so it fails over like Codex's capacity 503. Any other 503
                        // falls to the no-replay rule below.
                        if pool == PoolKind::Agy
                            && status == StatusCode::SERVICE_UNAVAILABLE
                            && is_agy_inference_path(&target)
                            && (body_bytes.iter().all(u8::is_ascii_whitespace)
                                || serde_json::from_slice::<Value>(&body_bytes).is_ok_and(|v| {
                                    v.pointer("/error/status").and_then(Value::as_str)
                                        == Some("UNAVAILABLE")
                                }))
                        {
                            break AttemptOutcome::ExplicitCapacity503 {
                                headers: resp_headers,
                                body: body_bytes,
                            };
                        }
                        break AttemptOutcome::ServerError5xx {
                            status,
                            headers: resp_headers,
                            body: body_bytes,
                        };
                    }

                    // Success (or other 4xx pass-through)
                    if status.is_success() {
                        on_upstream_success(&shared, pool, acct.id, &auth401);
                        if let Some((input, output)) = usage_from_body(&body_bytes) {
                            shared.account_manager.update_usage(acct.id, input, output);
                        }
                        commit_anthropic_template(
                            &shared, pool, is_byok, &method, &target, &orig_headers,
                            &current_body, current_model.as_deref(), status, &resp_headers,
                        );
                    }
                    break AttemptOutcome::BufferedPassThrough {
                        status,
                        headers: resp_headers,
                        body: body_bytes,
                    };
                }
            }
        };
        // Every non-stream arm below drops `slot` (the slot is released before any failover or
        // buffered answer); a streamed answer moves it into its relay task.
        match outcome {
            AttemptOutcome::StreamResponse {
                status,
                headers,
                response,
            } => {
                let total_deadline = limits
                    .stream_total_timeout
                    .map(|t| tokio::time::Instant::now() + t);
                let mut stream = Box::pin(response.bytes_stream());
                let relay = StreamRelay {
                    am: shared.account_manager.clone(),
                    warmup: shared.warmup.clone(),
                    acct_id: acct.id,
                    acct_name: acct.name.clone(),
                    refresh_on_end: status
                        .is_success()
                        .then(|| UsageRefresh::after(pool, &target))
                        .flatten(),
                    parse_usage: status.is_success() && !has_content_coding(&headers),
                    idle: limits.stream_idle_timeout,
                    total_deadline,
                    slot,
                    guards: None,
                };

                // Cursor agent stream over HTTP/1.1: the first Connect envelope decides, like the
                // h2 path — an end-of-stream `resource_exhausted` / `unauthenticated` before any
                // data is an account answer (throttle / record the refusal) and fails over.
                let target_path = target.split('?').next().unwrap_or("");
                let connect_ct = headers
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|c| c.starts_with("application/connect+"));
                if pool == PoolKind::Cursor
                    && status == StatusCode::OK
                    && connect_ct
                    && is_cursor_agent_path(target_path)
                {
                    let encoding = headers
                        .get("connect-content-encoding")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let mut held: Vec<u8> = Vec::new();
                    let first = loop {
                        match next_chunk(&mut stream, relay.idle, relay.total_deadline).await {
                            ChunkRead::Data(chunk) => {
                                held.extend_from_slice(&chunk);
                                match peek_connect_frame(&held, &encoding) {
                                    Some(ConnectFramePeek::EndStream { error_code }) => {
                                        break Some(error_code)
                                    }
                                    Some(ConnectFramePeek::DataMessage) => break Some(None),
                                    None if held.len() > CONNECT_FIRST_FRAME_MAX_BYTES => {
                                        break Some(None)
                                    }
                                    None => {}
                                }
                            }
                            ChunkRead::End | ChunkRead::Failed(_) => break None,
                        }
                    };
                    let Some(end_code) = first else {
                        // Ended before a readable envelope: a 200 without an end frame would
                        // hang cursor-agent — treat it as a lost upstream.
                        drop(relay);
                        exclude.insert(acct.id);
                        if shared
                            .account_manager
                            .has_candidate(Some(&exclude), current_model.as_deref())
                        {
                            continue;
                        }
                        return proxy_error_response(StatusCode::BAD_GATEWAY, "Upstream stream lost before its first frame.");
                    };
                    let failure = classify_cursor_failure(status.as_u16(), end_code.as_deref());
                    if failure.is_none() {
                        on_upstream_success(&shared, pool, acct.id, &auth401);
                    }
                    match failure {
                        Some("exhausted") => {
                            let wait_ms = match parse_retry_after_ms(&headers, now_ms()) {
                                0 => CURSOR_EXHAUSTED_FALLBACK_MS as u64,
                                ms => ms,
                            };
                            shared
                                .account_manager
                                .mark_rate_limited(acct.id, wait_ms.div_ceil(1000).max(1));
                            exclude.insert(acct.id);
                            if shared
                                .account_manager
                                .has_candidate(Some(&exclude), current_model.as_deref())
                            {
                                drop(relay);
                                continue;
                            }
                        }
                        Some("auth") => {
                            if shared
                                .account_manager
                                .enabled_non_error_account_ids()
                                .contains(&acct.id)
                            {
                                auth401.insert(acct.id, now_ms());
                            }
                            exclude.insert(acct.id);
                            if shared
                                .account_manager
                                .has_candidate(Some(&exclude), current_model.as_deref())
                            {
                                drop(relay);
                                continue;
                            }
                        }
                        _ => {}
                    }
                    let (client, rx) = ClientStream::new(&relay);
                    let relay = StreamRelay {
                        guards: guards.take(),
                        parse_usage: false,
                        ..relay
                    };
                    let prefixed = futures_util::stream::iter([Ok(Bytes::from(held))]).chain(stream);
                    tokio::spawn(relay_passthrough(prefixed, client, relay));
                    return build_stream_response(status, &headers, rx);
                }

                if !stream_recovery {
                    // Direct raw SSE passthrough (Codex / Agy / Grok / Cursor / streamRecovery=false).
                    let (client, rx) = ClientStream::new(&relay);
                    let relay = StreamRelay {
                        guards: guards.take(),
                        ..relay
                    };
                    tokio::spawn(relay_passthrough(stream, client, relay));
                    return build_stream_response(status, &headers, rx);
                }

                // Anthropic streamRecovery: deferred headers until the first complete SSE frame,
                // so an upstream that dies before producing anything stays replayable.
                let mut framer = SseFramer::default();
                let mut first_frame: Option<Vec<u8>> = None;
                let mut pre_stream_err = false;
                loop {
                    match next_chunk(&mut stream, relay.idle, relay.total_deadline).await {
                        ChunkRead::Data(chunk) => {
                            if let Some(frame) = framer.push(&chunk) {
                                first_frame = Some(frame);
                                break;
                            }
                        }
                        ChunkRead::End => break,
                        ChunkRead::Failed(_) => {
                            pre_stream_err = true;
                            break;
                        }
                    }
                }
                let Some(initial_bytes) = first_frame else {
                    drop(relay);
                    if pre_stream_err || !framer.saw_terminal {
                        if replay_safe {
                            exclude.insert(acct.id);
                            tried_5xx.insert(acct.id);
                            if shared
                                .account_manager
                                .has_candidate(Some(&exclude), current_model.as_deref())
                            {
                                continue;
                            }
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

                let (client, rx) = ClientStream::new(&relay);
                let relay = StreamRelay {
                    guards: guards.take(),
                    ..relay
                };
                tokio::spawn(relay_recovered(stream, framer, initial_bytes, client, relay));
                return build_stream_response(status, &headers, rx);
            }
            AttemptOutcome::ResponseTooLarge { status } => {
                drop(slot);
                warn!(
                    "[{}] Upstream HTTP {} response exceeded maxResponseBytes ({} bytes)",
                    pool.display_title(),
                    status.as_u16(),
                    limits.max_response_bytes
                );
                return proxy_error_response(
                    StatusCode::BAD_GATEWAY,
                    &format!(
                        "Upstream response exceeded the {}-byte response limit.",
                        limits.max_response_bytes
                    ),
                );
            }
            AttemptOutcome::BufferedPassThrough {
                status,
                headers,
                body,
            } => {
                drop(slot);
                if status.is_success() {
                    if let Some(refresh) = UsageRefresh::after(pool, &target) {
                        refresh.run(&shared.warmup, acct.id);
                    }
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
                            "[{}] fetchAvailableModels 응답에서 누락된 모델 {restored}개를 직전 정상 카탈로그에서 보전했습니다.",
                            pool.display_title()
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
                drop(slot);
                exclude.insert(acct.id);
                // A refusal parks nobody (401 evidence rule): it is recorded for this request and
                // judged only if another account accepts it. An account that is already parked,
                // or a Codex account past its declared cancellation date, is not a refuser.
                let still_live = shared
                    .account_manager
                    .enabled_non_error_account_ids()
                    .contains(&acct.id);
                let ended =
                    pool == PoolKind::Codex && shared.account_manager.end_if_cancellation_passed(acct.id);
                if still_live && !ended {
                    auth401.insert(acct.id, dispatched_at);
                }
                let switching = shared
                    .account_manager
                    .has_candidate(Some(&exclude), current_model.as_deref());
                warn!(
                    "[{}] HTTP 401 from account \"{}\"{}{} — {}",
                    pool.display_title(),
                    acct.name,
                    if forced_refresh_tried { " after a token refresh" } else { "" },
                    if ended { " (subscription cancellation passed)" } else { "" },
                    if switching { "switching to another account" } else { "no other account left" }
                );
                if switching {
                    continue;
                }
                return build_buffered_response(StatusCode::UNAUTHORIZED, &headers, body);
            }
            AttemptOutcome::SubscriptionDisabled403 { headers, body } => {
                drop(slot);
                warn!(
                    "[{}] 403 subscription access disabled on \"{}\" — marking account error and switching",
                    pool.display_title(),
                    acct.name
                );
                exclude.insert(acct.id);
                if shared
                    .account_manager
                    .has_candidate(Some(&exclude), current_model.as_deref())
                {
                    continue;
                }
                return build_buffered_response(StatusCode::FORBIDDEN, &headers, body);
            }
            AttemptOutcome::ModelNotFound404 { headers, body } => {
                drop(slot);
                if let Some(ref m) = current_model {
                    shared.account_manager.mark_model_unsupported(
                        acct.id,
                        m,
                        ANTHROPIC_MODEL_NOT_FOUND_TTL_MS,
                    );
                }
                exclude.insert(acct.id);
                // Replay only while an account may still serve the model, or a configured
                // fallback model remains; otherwise the real 404 passes through (never a 429).
                if shared
                    .account_manager
                    .has_candidate(Some(&exclude), current_model.as_deref())
                    || !fallback_queue.is_empty()
                {
                    continue;
                }
                return build_buffered_response(StatusCode::NOT_FOUND, &headers, body);
            }
            AttemptOutcome::ExplicitCapacity503 { headers, body } => {
                drop(slot);
                tried_capacity.insert(acct.id);
                if let Some(ref m) = current_model {
                    let cooldown_ms = if pool == PoolKind::Agy { AGY_CAPACITY_COOLDOWN_MS } else { 30_000 };
                    shared.account_manager.mark_capacity_cooldown(acct.id, m, cooldown_ms);
                }
                let mut tried = exclude.clone();
                tried.extend(&tried_capacity);
                if shared
                    .account_manager
                    .has_candidate(Some(&tried), current_model.as_deref())
                {
                    continue;
                }
                return build_buffered_response(StatusCode::SERVICE_UNAVAILABLE, &headers, body);
            }
            AttemptOutcome::RateLimited429 {
                mut headers,
                body,
                stale_after_reset,
            } => {
                drop(slot);
                info!(
                    "[{}] HTTP 429 from account \"{}\" (model {}, retry-after {}ms{}) — judging exhaustion and failover",
                    pool.display_title(),
                    acct.name,
                    current_model.as_deref().unwrap_or("-"),
                    parse_retry_after_ms(&headers, now_ms()),
                    if stale_after_reset { ", dispatched before a reset credit" } else { "" }
                );
                if matches!(pool, PoolKind::Anthropic | PoolKind::Codex)
                    && !headers.contains_key("retry-after")
                {
                    let secs = parse_retry_after_secs(&headers, 60, 300);
                    if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
                        headers.insert("retry-after", v);
                    }
                }
                last_429 = Some((StatusCode::TOO_MANY_REQUESTS, headers.clone(), body.clone()));

                // A 429 dispatched before this account's reset credit landed describes the
                // pre-reset meter: retry instead of throttling the freshly reset account.
                // Bounded like the canonical retry budget (one retry per pool account).
                if stale_after_reset
                    && stale_429_retries < shared.account_manager.account_count().max(1)
                {
                    stale_429_retries += 1;
                    continue;
                }

                // Cursor (HTTP/1.1): passed through untouched, no account state.
                if pool == PoolKind::Cursor {
                    return build_buffered_response(StatusCode::TOO_MANY_REQUESTS, &headers, body);
                }

                // Agy's own retry delay (RetryInfo / quotaResetDelay / Retry-After), for the
                // shared continuity wait below.
                let mut agy_retry_ms: Option<i64> = None;
                if pool == PoolKind::Agy {
                    let cls = classify_agy_429(&body, &headers);
                    let grp = agy_model_group(current_model.as_deref());
                    let inference = is_agy_inference_path(&target);
                    // Only a quota answer blocks the group: capacity and transient limits are
                    // short-lived and never turn into a multi-day block.
                    if let Some(g) = grp.filter(|_| inference && !cls.capacity && !cls.transient) {
                        let ms = cls
                            .retry_delay_ms
                            .unwrap_or(AGY_EXHAUSTED_FALLBACK_MS)
                            .clamp(1000, AGY_BLOCK_MAX_MS);
                        shared.account_manager.block_agy_group(acct.id, g, ms);
                        shared.warmup.save_quota_snapshot_now();
                        shared
                            .warmup
                            .refresh_agy_account_in_background(acct.id, Some(g.to_string()));
                        exclude.insert(acct.id);
                        continue;
                    }
                    agy_retry_ms = cls.retry_delay_ms;
                    if inference {
                        // Steer this request, later ones and session affinity off the account.
                        if let Some(ref m) = current_model {
                            let ms = cls
                                .retry_delay_ms
                                .unwrap_or(AGY_CAPACITY_COOLDOWN_MS)
                                .clamp(1000, AGY_BLOCK_MAX_MS);
                            shared.account_manager.mark_capacity_cooldown(acct.id, m, ms);
                        }
                        tried_capacity.insert(acct.id);
                        // Near the limit such a 429 may really be the quota running out:
                        // re-measure (the account manager blocks until reset only on a reading
                        // at the threshold) instead of guessing a multi-day block from it.
                        if grp.is_some_and(|g| shared.account_manager.agy_group_near_limit(acct.id, g)) {
                            shared.warmup.refresh_agy_account_in_background(acct.id, None);
                        }
                    }
                    // Falls through to the shared non-exhaustion failover / continuity wait.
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

                // Anthropic credits_required: this account's model allowance (Fable/Mythos) is
                // used up with usage credits off. Nothing was generated: mark the account for
                // the model and replay elsewhere; with none left the real 429 passes through.
                if pool == PoolKind::Anthropic {
                    if let Some(ref m) = current_model {
                        if is_anthropic_credits_required(&body, &headers, m) {
                            shared.account_manager.mark_model_unsupported(
                                acct.id,
                                m,
                                credits_mark_ttl_ms(&headers, m),
                            );
                            exclude.insert(acct.id);
                            // Replay while an account may still serve the model, or a
                            // configured fallback model remains (like the 404 entitlement case).
                            if shared.account_manager.has_candidate(Some(&exclude), Some(m))
                                || !fallback_queue.is_empty()
                            {
                                continue;
                            }
                            return build_buffered_response(StatusCode::TOO_MANY_REQUESTS, &headers, body);
                        }
                    }
                }

                // A model-scoped exhaustion (`7d_<label>`) only excludes this account for that
                // model; throttling the whole account would remove its healthy capacity for
                // every other model. (Agy judged its 429 per model group above: its account-wide
                // mirror of `gemini` must not throttle a `3p` request's account.)
                if pool != PoolKind::Agy
                    && shared
                        .account_manager
                        .is_model_exhausted(acct.id, current_model.as_deref())
                {
                    exclude.insert(acct.id);
                    continue;
                }

                if pool != PoolKind::Agy && shared.account_manager.is_exhausted(acct.id) {
                    // Codex account policy: redeem a reset credit on THIS account and retry it,
                    // before throttling/switching (once per account, within the request's pass).
                    if pool == PoolKind::Codex
                        && reset_credits_cfg.enabled
                        && reset_credits_cfg.policy == "account"
                        && !reset_credit_pass_spent
                        && !reset_credit_retried.contains(&acct.id)
                    {
                        let attempt = redeem_reset_credit(
                            &shared,
                            &cfg,
                            acct.id,
                            Some(ResetCreditEligibility {
                                cfg: &reset_credits_cfg,
                                model: current_model.as_deref(),
                            }),
                        )
                        .await;
                        if let Some(r) = attempt {
                            if r.kind != ResetCreditOutcomeKind::NoSpend {
                                reset_credit_pass_spent = true;
                            }
                            if r.reset {
                                reset_credit_retried.insert(acct.id);
                                continue;
                            }
                        }
                    }
                    let retry_secs = parse_retry_after_secs(&headers, 60, 300);
                    shared.account_manager.mark_rate_limited(acct.id, retry_secs);
                    exclude.insert(acct.id);
                    continue;
                }

                // Non-exhaustion 429: try up to `rateLimitFailovers` alternate accounts without
                // poisoning the account.
                tried_non_exhaustion_429 += 1;
                let mut tried = exclude.clone();
                tried.insert(acct.id);
                tried.extend(&tried_capacity);
                if tried_non_exhaustion_429 <= rate_limit_failovers
                    && shared
                        .account_manager
                        .has_candidate(Some(&tried), current_model.as_deref())
                {
                    exclude.insert(acct.id);
                    continue;
                }
                // Failover budget spent: a continuity request cools down internally (the shared
                // cooldown every continuity request waits on at the top of the loop) and retries
                // the fleet. BYOK never opens it — that would stall every other client.
                let policy = &overload;
                let deadline_open = continuity_deadline.is_some_and(|d| now_ms() < d);
                let legacy_open = continuity_deadline.is_none() && overload_retries < policy.max_retries;
                if continuity_enabled && !is_byok && (deadline_open || legacy_open) {
                    // Canonical: the upstream retry-after (default 60 s, clamped to 1 s..5 min),
                    // but one shared-cooldown sleep never exceeds `continuityMaxSleepMs`: a long
                    // retry-after is re-checked in bounded steps like the exhaustion sleep, never
                    // one wait that stalls every continuity request on this proxy for minutes.
                    let retry_ms = agy_retry_ms
                        .map(|ms| ms.max(0) as u64)
                        .unwrap_or_else(|| parse_retry_after_secs(&headers, 60, 300) * 1000);
                    let wait_ms = retry_ms
                        .max(policy.backoff_ms(overload_retries))
                        .clamp(CONTINUITY_MIN_SLEEP_MS, continuity_max_sleep_ms.max(CONTINUITY_MIN_SLEEP_MS));
                    overload_retries += 1;
                    {
                        let mut cd = shared.shared_cooldown_until.lock().unwrap();
                        *cd = (*cd).max(now_ms() + wait_ms as i64);
                    }
                    reset_exclusions(&mut exclude, &auth401);
                    tried_5xx.clear();
                    // Capacity refusals are retried after the wait too; their per-model
                    // cooldowns in the account manager still govern selection.
                    tried_capacity.clear();
                    tried_non_exhaustion_429 = 0;
                    continue;
                }
                return build_buffered_response(StatusCode::TOO_MANY_REQUESTS, &headers, body);
            }
            AttemptOutcome::ServerError5xx {
                status,
                headers,
                body,
            } => {
                drop(slot);
                if !replay_safe {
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
                // (1) Fail this request over to an account not yet 5xx'd for it.
                last_5xx = Some((status, headers.clone(), body.clone()));
                exclude.insert(acct.id);
                tried_5xx.insert(acct.id);
                if shared
                    .account_manager
                    .has_candidate(Some(&exclude), current_model.as_deref())
                {
                    continue;
                }
                // (2) Every account 5xx'd: upstream overload. Back off and retry the fleet — unless
                // the upstream names a wait past the backoff cap, which is the client's to take.
                let policy = &overload;
                let retry_ms = parse_retry_after_ms(&headers, now_ms());
                if overload_retries < policy.max_retries && retry_ms <= policy.cap_ms {
                    let wait_ms = retry_ms.max(policy.backoff_ms(overload_retries));
                    overload_retries += 1;
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                    passes_since_wait = 0;
                    for id in tried_5xx.drain() {
                        exclude.remove(&id);
                    }
                    continue;
                }
                // (3) No backoff left to take: surface the 5xx (and the wait it names) rather than
                // hold the client.
                let _ = body;
                let answer = json!({
                    "type": "error",
                    "error": {
                        "type": "overloaded_error",
                        "message": format!("Upstream overloaded (HTTP {}). Retried {}x.", status.as_u16(), overload_retries)
                    }
                });
                return match retry_ms {
                    0 => json_response(status, answer),
                    ms => json_response_with_retry(status, answer, ms.div_ceil(1000)),
                };
            }
            AttemptOutcome::NetworkError { msg, not_sent } => {
                drop(slot);
                // Agy inference whose connect failed never reached the upstream, so it fails
                // over like a capacity refusal. Anything else (timeout, a drop after the body
                // went out, a local error) may follow a generation: never replayed.
                let agy_failover = pool == PoolKind::Agy && not_sent && is_agy_inference_path(&target);
                if agy_failover {
                    if let Some(ref m) = current_model {
                        shared
                            .account_manager
                            .mark_capacity_cooldown(acct.id, m, AGY_CAPACITY_COOLDOWN_MS);
                    }
                    tried_capacity.insert(acct.id);
                }
                if replay_safe || agy_failover {
                    exclude.insert(acct.id);
                    let mut tried = exclude.clone();
                    tried.extend(&tried_capacity);
                    if shared
                        .account_manager
                        .has_candidate(Some(&tried), current_model.as_deref())
                    {
                        continue;
                    }
                }
                let message = if replay_safe || agy_failover {
                    format!("Upstream connection failed; no other account is left to try. ({})", redact_log_line(&msg))
                } else {
                    format!("Upstream request failed. Request was not replayed. ({})", redact_log_line(&msg))
                };
                return json_response(
                    StatusCode::BAD_GATEWAY,
                    json!({ "type": "error", "error": { "type": "api_error", "message": message } }),
                );
            }
        }
    }
}

/// Shortest shared-cooldown sleep a continuity 429 opens (a zero wait would spin the loop).
const CONTINUITY_MIN_SLEEP_MS: u64 = 10;

/// Start a fresh selection pass (after a wait or a model fallback): per-attempt exclusions are
/// forgotten, but an account that refused THIS request's authentication stays excluded for it.
fn reset_exclusions(exclude: &mut HashSet<u64>, auth401: &HashMap<u64, i64>) {
    exclude.clear();
    exclude.extend(auth401.keys().copied());
}

/// JSON pointer to the model a request names: top-level `model`, or with `agy` also the
/// wrapped `request.model` of Antigravity's `{ project, request: { model, .. } }` shape.
fn request_model_pointer(body: &Value, agy: bool) -> Option<&'static str> {
    let candidates: &[&'static str] = if agy { &["/model", "/request/model"] } else { &["/model"] };
    candidates
        .iter()
        .copied()
        .find(|p| body.pointer(p).is_some_and(Value::is_string))
}

/// The model a JSON request body names (see [`request_model_pointer`]).
fn request_model(body: &[u8], agy: bool) -> Option<String> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let p = request_model_pointer(&v, agy)?;
    v.pointer(p).and_then(Value::as_str).map(str::to_string)
}

/// A TeamAgy `RESOURCE_EXHAUSTED` 429 (the shape Antigravity clients retry on) carrying a
/// pool answer other than quota exhaustion.
fn agy_retry_body(message: &str, retry_secs: u64) -> Value {
    let mut body = agy_exhausted_body(retry_secs);
    body["error"]["message"] = Value::String(format!("{message} Retry in {retry_secs}s."));
    body
}

/// The proxy's own 401 (`message` without the pool's name), in the error shape the pool's
/// clients read: somebody has to sign in or turn an account on.
fn pool_auth_error(pool: PoolKind, message: &str) -> Response<BoxBody> {
    let message = format!("{}: {message}", pool.display_title());
    let body = match pool {
        PoolKind::Agy => agy_auth_error_body(&message),
        PoolKind::Grok => json!({ "error": message }),
        _ => json!({ "type": "error", "error": { "type": "authentication_error", "message": message } }),
    };
    json_response(StatusCode::UNAUTHORIZED, body)
}

/// The proxy's own 503 for a cause that clears within seconds, in the error shape the pool's
/// clients read, telling them to retry in [`SHORT_RETRY_SECS`].
fn pool_short_retry(pool: PoolKind, message: &str) -> Response<BoxBody> {
    let message = format!("{}: {message} Retry in {SHORT_RETRY_SECS}s.", pool.display_title());
    let body = match pool {
        PoolKind::Agy => json!({ "error": { "code": 503, "message": message, "status": "UNAVAILABLE" } }),
        PoolKind::Grok => json!({ "error": message }),
        _ => json!({ "type": "error", "error": { "type": "overloaded_error", "message": message } }),
    };
    json_response_with_retry(StatusCode::SERVICE_UNAVAILABLE, body, SHORT_RETRY_SECS)
}

/// Sleep until the shared (global 429) cooldown ends, bounded by the continuity deadline.
/// Returns whether it actually waited.
async fn wait_shared_cooldown(shared: &ServerShared, continuity_deadline: Option<i64>) -> bool {
    let until = *shared.shared_cooldown_until.lock().unwrap();
    let now = now_ms();
    let mut wait = until - now;
    if let Some(d) = continuity_deadline {
        wait = wait.min(d - now);
    }
    if wait > 0 {
        tokio::time::sleep(Duration::from_millis(wait as u64)).await;
        return true;
    }
    false
}

/// One Codex reset-credit redemption through the account manager's single helper (per-account
/// single flight, atomic eligibility + `pending` claim, token refresh first, ledger persisted
/// before and after the consume POST). `eligibility = None` is the operator's manual route.
async fn redeem_reset_credit(
    shared: &ServerShared,
    cfg: &TeamProxyConfig,
    account_id: u64,
    eligibility: Option<ResetCreditEligibility<'_>>,
) -> Option<ResetCreditRedeemResult> {
    let upstream = cfg.effective_upstream();
    let timeout_ms = CodexResetCreditsConfig::from_config(cfg).timeout_ms;
    let warmup = shared.warmup.clone();
    shared
        .account_manager
        .redeem_codex_reset_credit(
            account_id,
            eligibility,
            move |acct| async move {
                consume_codex_reset_credit(
                    &acct.credential,
                    acct.account_id.as_deref(),
                    &upstream,
                    timeout_ms,
                    None,
                )
                .await
            },
            move || warmup.save_quota_snapshot_now(),
        )
        .await
}

/// Bookkeeping for an accepted (2xx) upstream answer: the 401 evidence rule judges this
/// request's refusals, the account's error state clears, and a 2xx is live proof that a
/// lapsed Anthropic subscription serves again.
fn on_upstream_success(shared: &ServerShared, pool: PoolKind, account_id: u64, auth401: &HashMap<u64, i64>) {
    let am = &shared.account_manager;
    if !auth401.is_empty() {
        am.note_auth_accepted(account_id, auth401);
    }
    am.mark_account_success(account_id);
    if pool == PoolKind::Anthropic {
        am.set_subscription_disabled(account_id, false);
    }
}

/// Commit the Anthropic warm-up template on a genuine `POST /v1/messages` (never BYOK).
#[allow(clippy::too_many_arguments)]
fn commit_anthropic_template(
    shared: &ServerShared,
    pool: PoolKind,
    is_byok: bool,
    method: &Method,
    target: &str,
    orig_headers: &HeaderMap,
    body: &[u8],
    model: Option<&str>,
    status: StatusCode,
    resp_headers: &HeaderMap,
) {
    if !status.is_success()
        || pool != PoolKind::Anthropic
        || is_byok
        || *method != Method::POST
        || target.split('?').next() != Some("/v1/messages")
    {
        return;
    }
    let Some(model) = model else { return };
    let ver = orig_headers
        .get("anthropic-version")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("2023-06-01");
    let beta = orig_headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok());
    let sys = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("system").cloned());
    let elicits_mw = resp_headers
        .keys()
        .any(|k| k.as_str().starts_with("anthropic-ratelimit-unified-7d_"));
    shared.warmup.commit_probe_template(model, ver, beta, sys, elicits_mw);
}

/// Anthropic 403 for an OAuth account whose organization disabled Claude Code subscription access.
fn is_claude_subscription_access_disabled(body: &[u8]) -> bool {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let err = &v["error"];
    err["type"] == "permission_error"
        && err["details"]["error_code"] == "oauth_not_allowed_for_organization"
}

/// The exact Codex 400 for a model a ChatGPT-account login cannot use (`isCodexChatGptModelUnsupported`).
fn is_codex_chatgpt_model_unsupported(body: &[u8], model: &str) -> bool {
    let model_ok = (1..=128).contains(&model.len())
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'));
    if !model_ok {
        return false;
    }
    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    obj.len() == 1
        && obj.get("detail").and_then(Value::as_str)
            == Some(
                format!("The '{model}' model is not supported when using Codex with a ChatGPT account.")
                    .as_str(),
            )
}

/// Anthropic 429 `credits_required` for a model on its own window (Fable/Mythos) with usage
/// credits off; the long-context variant (same code) is about the request, not the account.
fn is_anthropic_credits_required(body: &[u8], headers: &HeaderMap, model: &str) -> bool {
    if model_quota_label(Some(model)).is_none() {
        return false;
    }
    let claim = headers
        .get("anthropic-ratelimit-unified-representative-claim")
        .and_then(|v| v.to_str().ok());
    if claim.is_some_and(|c| c != "overage") {
        return false;
    }
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let err = &v["error"];
    err["details"]["error_code"] == "credits_required"
        && !err["message"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("long context")
}

/// Until the model window's reset when the 429 names one (at most a week), else 6 h.
fn credits_mark_ttl_ms(headers: &HeaderMap, model: &str) -> i64 {
    let Some(label) = model_quota_label(Some(model)) else {
        return ANTHROPIC_MODEL_NOT_FOUND_TTL_MS;
    };
    let reset_ms = headers
        .get(format!("anthropic-ratelimit-unified-{label}-reset").as_str())
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite())
        .map(|secs| (secs * 1000.0) as i64);
    let ttl = reset_ms.map(|r| r - now_ms()).unwrap_or(0);
    if ttl > 0 && ttl <= UPSTREAM_WAIT_CAP_MS as i64 {
        ttl
    } else {
        ANTHROPIC_MODEL_NOT_FOUND_TTL_MS
    }
}

/// Upstream-overload backoff (canonical defaults 6 retries, 1 s base doubling, 10 s cap). The
/// base and cap come from the config (`overloadBackoffBaseMs` / `overloadBackoffCapMs`) when set,
/// else from the `TEAMCLAUDE_OVERLOAD_*` environment knobs; the retry count from the environment.
struct OverloadPolicy {
    max_retries: u32,
    base_ms: u64,
    cap_ms: u64,
}

impl OverloadPolicy {
    fn backoff_ms(&self, attempt: u32) -> u64 {
        self.base_ms
            .saturating_mul(1u64 << attempt.min(30))
            .min(self.cap_ms)
    }
}

fn overload_policy(cfg: &TeamProxyConfig) -> OverloadPolicy {
    let env_int = |name: &str, default: i64| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(default)
    };
    let knob = |configured: Option<u64>, env: &str, default: i64| {
        configured.unwrap_or_else(|| env_int(env, default).max(0) as u64)
    };
    let base_ms = knob(cfg.overload_backoff_base_ms, "TEAMCLAUDE_OVERLOAD_BACKOFF_BASE_MS", 1000).max(50);
    OverloadPolicy {
        max_retries: env_int("TEAMCLAUDE_OVERLOAD_RETRIES", 6).clamp(0, i64::from(u32::MAX)) as u32,
        base_ms,
        cap_ms: knob(cfg.overload_backoff_cap_ms, "TEAMCLAUDE_OVERLOAD_BACKOFF_CAP_MS", 10_000).max(base_ms),
    }
}

/// True when the upstream applied a content coding (the relayed bytes are not plain SSE text).
fn has_content_coding(headers: &HeaderMap) -> bool {
    headers
        .get_all(http::header::CONTENT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|e| !e.is_empty() && !e.eq_ignore_ascii_case("identity"))
}

// ── Token usage accounting (`parseSSEUsage` / `extractUsageFromBody`) ─────

/// Anthropic splits the prompt into three input families; fold all of them.
fn sum_input_tokens(usage: &Value) -> u64 {
    ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"]
        .iter()
        .map(|k| usage.get(k).and_then(Value::as_u64).unwrap_or(0))
        .sum()
}

/// Agy (Gemini) usage from a finished `response` object (`agyUsageFromResponse`).
fn agy_usage_from_response(response: &Value) -> Option<(u64, u64)> {
    let usage = response.get("usageMetadata")?.as_object()?;
    let finished = response
        .get("candidates")?
        .as_array()?
        .iter()
        .any(|c| c.get("finishReason").is_some_and(|f| f.as_str().is_some_and(|s| !s.is_empty())));
    if !finished {
        return None;
    }
    let total = usage.get("totalTokenCount").and_then(Value::as_f64)?;
    if !total.is_finite() || total <= 0.0 {
        return None;
    }
    let prompt = usage
        .get("promptTokenCount")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .unwrap_or(0.0);
    let input = prompt.max(0.0).min(total);
    Some((input as u64, (total - input) as u64))
}

/// `(input, output)` from one finished `usage` object in either family: Anthropic / Responses
/// (`input_tokens` family + `output_tokens`) or OpenAI Chat Completions (`prompt_tokens` +
/// `completion_tokens`). A family's own fields win, so a payload carrying both is never
/// counted twice.
fn usage_pair(usage: &Value) -> (u64, u64) {
    let field = |k: &str| usage.get(k).and_then(Value::as_u64);
    let has_input_family = ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"]
        .iter()
        .any(|k| field(k).is_some());
    let input = if has_input_family {
        sum_input_tokens(usage)
    } else {
        field("prompt_tokens").unwrap_or(0)
    };
    let output = field("output_tokens")
        .or_else(|| field("completion_tokens"))
        .unwrap_or(0);
    (input, output)
}

fn usage_from_event_json(data: &Value) -> Option<(u64, u64)> {
    match data.get("type").and_then(Value::as_str) {
        Some("message_start") => {
            let usage = data.get("message")?.get("usage")?;
            Some((sum_input_tokens(usage), 0))
        }
        Some("message_delta") => {
            let out = data.get("usage")?.get("output_tokens")?.as_u64()?;
            Some((0, out))
        }
        Some("response.completed") => Some(usage_pair(data.get("response")?.get("usage")?)),
        _ => {
            // OpenAI Chat Completions streams carry `usage: null` on every chunk but the final
            // one (`stream_options.include_usage`), which holds the request's totals.
            if let Some(usage) = data.get("usage").filter(|u| u.is_object()) {
                return Some(usage_pair(usage));
            }
            agy_usage_from_response(data.get("response")?)
        }
    }
}

/// Usage carried by one SSE event (its first `data:` line; the space after the colon is
/// optional and may be a tab, as the SSE grammar allows any client to send).
fn usage_from_sse_event(event: &[u8]) -> Option<(u64, u64)> {
    let text = String::from_utf8_lossy(event);
    let payload = text.split('\n').find_map(|l| l.strip_prefix("data:"))?;
    let data: Value = serde_json::from_str(payload.trim_start_matches([' ', '\t']).trim_end_matches('\r')).ok()?;
    usage_from_event_json(&data)
}

/// Usage carried by a buffered JSON response body.
fn usage_from_body(body: &[u8]) -> Option<(u64, u64)> {
    let json: Value = serde_json::from_slice(body).ok()?;
    if let Some(usage) = json.get("usage").filter(|u| u.is_object()) {
        return Some(usage_pair(usage));
    }
    agy_usage_from_response(json.get("response")?)
}

/// Side buffer splitting relayed SSE bytes on event boundaries (raw bytes, so a split never
/// lands inside a UTF-8 sequence) for usage accounting. Bounded: an event larger than the cap
/// is dropped from accounting, never from the relay.
#[derive(Default)]
struct UsageScanner {
    buf: Vec<u8>,
}

impl UsageScanner {
    const MAX_EVENT_BYTES: usize = 1 << 20;

    fn feed(&mut self, chunk: &[u8], am: &AccountManager, account_id: u64) {
        self.buf.extend_from_slice(chunk);
        while let Some((end, sep)) = find_event_boundary(&self.buf) {
            if let Some((input, output)) = usage_from_sse_event(&self.buf[..end]) {
                am.update_usage(account_id, input, output);
            }
            self.buf.drain(..end + sep);
        }
        if self.buf.len() > Self::MAX_EVENT_BYTES {
            self.buf.clear();
        }
    }

    fn finish(&mut self, am: &AccountManager, account_id: u64) {
        if !self.buf.iter().all(u8::is_ascii_whitespace) {
            if let Some((input, output)) = usage_from_sse_event(&self.buf) {
                am.update_usage(account_id, input, output);
            }
        }
        self.buf.clear();
    }
}

/// Earliest SSE event boundary: `(event_end, separator_len)` for `\n\n` or `\r\n\r\n`.
fn find_event_boundary(buf: &[u8]) -> Option<(usize, usize)> {
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|p| (p, 2));
    let crlf = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| (p, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

// ── Streamed response relay ───────────────────────────────────────────────

enum ChunkRead {
    Data(Bytes),
    End,
    Failed(String),
}

/// Next upstream body chunk, bounded by the idle timeout and the (optional) total deadline.
async fn next_chunk<S>(stream: &mut S, idle: Duration, total_deadline: Option<tokio::time::Instant>) -> ChunkRead
where
    S: futures_util::Stream<Item = reqwest::Result<Bytes>> + Unpin,
{
    let (wait, total_sooner) = match total_deadline {
        Some(d) => {
            let left = d.saturating_duration_since(tokio::time::Instant::now());
            (left.min(idle), left <= idle)
        }
        None => (idle, false),
    };
    match tokio::time::timeout(wait.max(Duration::from_millis(1)), stream.next()).await {
        Err(_) => ChunkRead::Failed(if total_sooner {
            "Upstream SSE total timeout".to_string()
        } else {
            format!("Upstream SSE idle timeout after {}ms", idle.as_millis())
        }),
        Ok(None) => ChunkRead::End,
        Ok(Some(Ok(b))) => ChunkRead::Data(b),
        Ok(Some(Err(e))) => ChunkRead::Failed(e.without_url().to_string()),
    }
}

/// The client side of a stream relay. A client that keeps its connection but stops reading is
/// given the same time limits as a silent upstream: past them the stream is cut, so the account
/// slot and the request counters never stay held by a suspended process.
struct ClientStream {
    tx: mpsc::Sender<StreamItem>,
    /// A slot of its own for the final error: a cut stream must not look like a complete one, and
    /// the channel is full exactly when it is needed.
    cut: Option<mpsc::OwnedPermit<StreamItem>>,
    idle: Duration,
    total_deadline: Option<tokio::time::Instant>,
}

impl ClientStream {
    fn new(relay: &StreamRelay) -> (Self, mpsc::Receiver<StreamItem>) {
        let (tx, rx) = mpsc::channel::<StreamItem>(33);
        let cut = tx.clone().try_reserve_owned().ok();
        (Self { tx, cut, idle: relay.idle, total_deadline: relay.total_deadline }, rx)
    }

    /// Send relayed bytes, bounded by the idle timeout and the stream's total deadline. `false`
    /// when the client is gone or was cut off.
    async fn send(&mut self, bytes: Bytes) -> bool {
        let idle_end = tokio::time::Instant::now() + self.idle;
        let deadline = self.total_deadline.map_or(idle_end, |d| d.min(idle_end));
        self.send_by(Ok(Frame::data(bytes)), deadline).await
    }

    /// Send the stream's closing item. The total deadline may be what ends the stream, so only
    /// the idle timeout bounds it.
    async fn send_last(&mut self, item: StreamItem) -> bool {
        self.send_by(item, tokio::time::Instant::now() + self.idle).await
    }

    async fn send_by(&mut self, item: StreamItem, deadline: tokio::time::Instant) -> bool {
        match tokio::time::timeout_at(deadline, self.tx.send(item)).await {
            Ok(sent) => sent.is_ok(),
            Err(_) => {
                warn!("Client stopped reading its stream: cut off to free the account slot");
                if let Some(cut) = self.cut.take() {
                    cut.send(Err(std::io::Error::other("client stopped reading the stream")));
                }
                false
            }
        }
    }
}

/// Everything a stream relay task owns for the lifetime of the streamed answer: the account
/// slot and the request counters are released only when the relay ends (completion, upstream
/// failure, or client disconnect).
struct StreamRelay {
    am: AccountManager,
    warmup: WarmupController,
    acct_id: u64,
    /// Account name for operator logs.
    acct_name: String,
    refresh_on_end: Option<UsageRefresh>,
    parse_usage: bool,
    idle: Duration,
    total_deadline: Option<tokio::time::Instant>,
    slot: AccountSlotGuard,
    guards: Option<RequestGuards>,
}

impl StreamRelay {
    fn finish(self) {
        let StreamRelay {
            warmup,
            acct_id,
            refresh_on_end,
            slot,
            guards,
            ..
        } = self;
        drop(slot);
        drop(guards);
        if let Some(refresh) = refresh_on_end {
            refresh.run(&warmup, acct_id);
        }
    }
}

/// Live quota/usage re-measure after a completed request (each paced and single-flighted
/// inside the warm-up controller): agy quota after an inference call, Codex `/wham/usage`,
/// Cursor usage.
#[derive(Clone, Copy)]
enum UsageRefresh {
    Agy,
    Codex,
    Cursor,
}

impl UsageRefresh {
    fn after(pool: PoolKind, target: &str) -> Option<Self> {
        match pool {
            PoolKind::Agy if is_agy_inference_path(target) => Some(Self::Agy),
            PoolKind::Codex => Some(Self::Codex),
            PoolKind::Cursor => Some(Self::Cursor),
            _ => None,
        }
    }

    fn run(self, warmup: &WarmupController, account_id: u64) {
        match self {
            Self::Agy => warmup.maybe_refresh_agy_quota(account_id),
            Self::Codex => warmup.maybe_refresh_codex_usage(account_id),
            Self::Cursor => warmup.maybe_refresh_cursor_usage(account_id),
        }
    }
}

/// Raw SSE passthrough (no framing). A client disconnect stops reading upstream at once; an
/// upstream failure (error, idle/total timeout) aborts the client body so the truncation is
/// visible instead of looking like a clean end.
async fn relay_passthrough<S>(mut stream: S, mut client: ClientStream, relay: StreamRelay)
where
    S: futures_util::Stream<Item = reqwest::Result<Bytes>> + Unpin + Send + 'static,
{
    let mut usage = UsageScanner::default();
    loop {
        let next = tokio::select! {
            _ = client.tx.closed() => None,
            r = next_chunk(&mut stream, relay.idle, relay.total_deadline) => Some(r),
        };
        let Some(next) = next else { break };
        match next {
            ChunkRead::Data(chunk) => {
                if relay.parse_usage {
                    usage.feed(&chunk, &relay.am, relay.acct_id);
                }
                if !client.send(chunk).await {
                    break;
                }
            }
            ChunkRead::End => {
                if relay.parse_usage {
                    usage.finish(&relay.am, relay.acct_id);
                }
                break;
            }
            ChunkRead::Failed(msg) => {
                warn!(
                    "[{}] Upstream stream failed mid-response on \"{}\": {}",
                    relay.am.pool_kind().display_title(),
                    relay.acct_name,
                    redact_log_line(&msg)
                );
                client.send_last(Err(std::io::Error::other(msg))).await;
                break;
            }
        }
    }
    relay.finish();
}

/// Anthropic `streamRecovery` relay: whole SSE frames only; a stream that dies (or times out,
/// or ends) before its terminal event gets a clean retryable `overloaded_error` event — unless
/// framing degraded to passthrough (oversized frame), where an injection could corrupt the
/// parse and the stream ends plainly.
async fn relay_recovered<S>(
    mut stream: S,
    mut framer: SseFramer,
    initial: Vec<u8>,
    mut client: ClientStream,
    relay: StreamRelay,
) where
    S: futures_util::Stream<Item = reqwest::Result<Bytes>> + Unpin + Send + 'static,
{
    let mut usage = UsageScanner::default();
    if relay.parse_usage {
        usage.feed(&initial, &relay.am, relay.acct_id);
    }
    if !client.send(Bytes::from(initial)).await {
        relay.finish();
        return;
    }
    let mut failure: Option<String> = None;
    loop {
        let next = tokio::select! {
            _ = client.tx.closed() => None,
            r = next_chunk(&mut stream, relay.idle, relay.total_deadline) => Some(r),
        };
        let Some(next) = next else {
            relay.finish();
            return;
        };
        match next {
            ChunkRead::Data(chunk) => {
                if let Some(out) = framer.push(&chunk) {
                    if relay.parse_usage {
                        usage.feed(&out, &relay.am, relay.acct_id);
                    }
                    if !client.send(Bytes::from(out)).await {
                        relay.finish();
                        return;
                    }
                }
            }
            ChunkRead::End => break,
            ChunkRead::Failed(msg) => {
                failure = Some(msg);
                break;
            }
        }
    }
    if framer.saw_terminal {
        // Complete stream: trailing bytes after the terminal event, for byte fidelity.
        let pending = framer.take_pending();
        if !pending.is_empty() {
            client.send_last(Ok(Frame::data(Bytes::from(pending)))).await;
        }
    } else if !framer.passthrough {
        if let Some(ref msg) = failure {
            warn!(
                "[{}] Upstream stream failed mid-response on \"{}\": {}",
                relay.am.pool_kind().display_title(),
                relay.acct_name,
                redact_log_line(msg)
            );
        }
        let synth = sse_error_event(if failure.is_some() {
            "Upstream stream interrupted mid-response."
        } else {
            "Upstream stream ended before terminal event."
        });
        client.send_last(Ok(Frame::data(Bytes::from(synth)))).await;
    } else if let Some(msg) = failure {
        // Framing degraded to passthrough (an oversized frame): no synthetic event can be
        // injected safely, so the failure aborts the client body — a truncation the client
        // sees, never a clean end of stream.
        warn!(
            "[{}] Upstream stream failed mid-response on \"{}\" (passthrough framing): {}",
            relay.am.pool_kind().display_title(),
            relay.acct_name,
            redact_log_line(&msg)
        );
        client.send_last(Err(std::io::Error::other(msg))).await;
    }
    if relay.parse_usage {
        usage.finish(&relay.am, relay.acct_id);
    }
    relay.finish();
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
    /// Anthropic 403 `oauth_not_allowed_for_organization`: the account was parked.
    SubscriptionDisabled403 {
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
        /// Dispatched before this account's reset credit landed (Codex).
        stale_after_reset: bool,
    },
    /// A buffered (non-SSE) upstream body crossed `maxResponseBytes`.
    ResponseTooLarge {
        status: StatusCode,
    },
    ServerError5xx {
        status: StatusCode,
        headers: HeaderMap,
        body: Bytes,
    },
    /// The upstream exchange failed; `not_sent` = the connect itself failed, so the request
    /// provably never reached the upstream.
    NetworkError { msg: String, not_sent: bool },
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
    deadline: tokio::time::Instant,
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

    let conn_names = connection_header_names(orig_headers);
    let mut out_headers = HeaderMap::new();
    for (k, v) in orig_headers {
        let lower = k.as_str();
        if is_hop_header(lower, &conn_names)
            || lower == "accept-encoding"
            || lower == "content-length"
            || lower == "x-api-key"
            || lower == "authorization"
            || lower == "chatgpt-account-id"
            || lower == CODEX_INVOCATION_HEADER
            || lower == CODEX_ACTOR_AUTHORIZATION_HEADER
            || (pool == PoolKind::Gateway && lower == "anthropic-api-key")
        {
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
        // `append`: repeated request headers (e.g. several `anthropic-beta`) all reach upstream.
        out_headers.append(k.clone(), v.clone());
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
            if is_openrouter_target(
                acct.gateway_preset.as_deref(),
                acct.base_url.as_deref(),
                &cfg.effective_upstream(),
            ) {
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

    let mut req = shared
        .http_client
        .request(method.clone(), full_url)
        .headers(out_headers);
    if !body.is_empty() {
        req = req.body(body);
    }
    // Only the response HEAD is bounded here (`upstreamResponseTimeoutMs`); a streamed body is
    // bounded per chunk by the relay, a buffered body by the same deadline in the caller.
    match tokio::time::timeout_at(deadline, req.send()).await {
        // `without_url`: the upstream URL can carry secrets (a Gateway base_url query) and this
        // message reaches the client in the 502 body.
        // `Error::from` keeps the `reqwest::Error` downcastable (the caller reads `is_connect`).
        Ok(res) => res.map_err(|e| anyhow::Error::from(e.without_url())),
        Err(_) => Err(anyhow!("Upstream response timed out")),
    }
}

/// Copy upstream response headers onto a client response: hop-by-hop (static and
/// `Connection`-listed) and the re-framed `content-encoding`/`content-length` are dropped;
/// repeated headers (e.g. several `set-cookie`) are all kept.
fn copy_response_headers(
    mut builder: http::response::Builder,
    headers: &HeaderMap,
) -> http::response::Builder {
    let conn_names = connection_header_names(headers);
    for (k, v) in headers {
        let lower = k.as_str();
        if is_hop_header(lower, &conn_names) || lower == "content-encoding" || lower == "content-length" {
            continue;
        }
        builder = builder.header(k, v);
    }
    builder
}

fn build_buffered_response(status: StatusCode, headers: &HeaderMap, body: Bytes) -> Response<BoxBody> {
    copy_response_headers(Response::builder().status(status), headers)
        .body(full_body(body))
        .unwrap()
}

fn build_stream_response(
    status: StatusCode,
    headers: &HeaderMap,
    rx: mpsc::Receiver<StreamItem>,
) -> Response<BoxBody> {
    let stream = tokio_stream_from_rx(rx);
    let body = BodyExt::boxed(StreamBody::new(stream));
    copy_response_headers(Response::builder().status(status), headers)
        .body(body)
        .unwrap()
}

fn tokio_stream_from_rx(
    rx: mpsc::Receiver<StreamItem>,
) -> impl futures_util::Stream<Item = StreamItem> {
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
    use super::*;
    use teamproxy_testkit::{closed_port, never_finishes, wait_until, within, HANG_GUARD};

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn retry_after_reads_delta_seconds_and_http_dates_with_a_cap() {
        let now = 1_700_000_000_000;
        assert_eq!(parse_retry_after_ms(&headers(&[("retry-after", "30")]), now), 30_000);
        let in_90s = chrono::DateTime::from_timestamp_millis(now + 90_000)
            .unwrap()
            .to_rfc2822()
            .replace("+0000", "GMT");
        assert_eq!(parse_retry_after_ms(&headers(&[("retry-after", &in_90s)]), now), 90_000);
        let past = chrono::DateTime::from_timestamp_millis(now - 5_000).unwrap().to_rfc2822();
        assert_eq!(parse_retry_after_ms(&headers(&[("retry-after", &past)]), now), 0);
        assert_eq!(parse_retry_after_ms(&headers(&[("retry-after", "garbage")]), now), 0);
        assert_eq!(
            parse_retry_after_ms(&headers(&[("retry-after", "99999999")]), now),
            UPSTREAM_WAIT_CAP_MS
        );
        assert_eq!(parse_retry_after_ms(&HeaderMap::new(), now), 0);
        assert_eq!(parse_retry_after_secs(&HeaderMap::new(), 60, 300), 60);
        assert_eq!(parse_retry_after_secs(&headers(&[("retry-after", "1.2")]), 60, 300), 2);
    }

    #[test]
    fn connection_listed_names_are_hop_by_hop_for_that_message() {
        let h = headers(&[("connection", "close, X-Drop"), ("connection", " keep-alive ,x-two")]);
        let names = connection_header_names(&h);
        assert!(is_hop_header("x-drop", &names));
        assert!(is_hop_header("x-two", &names));
        assert!(is_hop_header("transfer-encoding", &names));
        assert!(!is_hop_header("x-keep", &names));
    }

    #[test]
    fn usage_is_read_from_sse_events_and_buffered_bodies() {
        let am_free = |ev: &[u8]| usage_from_sse_event(ev);
        assert_eq!(
            am_free(b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":4,\"cache_creation_input_tokens\":2,\"cache_read_input_tokens\":1}}}"),
            Some((7, 0))
        );
        assert_eq!(
            am_free(b"data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":9}}"),
            Some((0, 9))
        );
        assert_eq!(
            am_free(b"data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":5}}}"),
            Some((3, 5))
        );
        assert_eq!(
            am_free(b"data: {\"response\":{\"usageMetadata\":{\"totalTokenCount\":10,\"promptTokenCount\":6},\"candidates\":[{\"finishReason\":\"STOP\"}]}}"),
            Some((6, 4))
        );
        // An unfinished agy candidate carries running totals: not counted yet.
        assert_eq!(
            am_free(b"data: {\"response\":{\"usageMetadata\":{\"totalTokenCount\":10},\"candidates\":[{}]}}"),
            None
        );
        assert_eq!(usage_from_body(br#"{"usage":{"input_tokens":2,"output_tokens":3}}"#), Some((2, 3)));
        assert_eq!(usage_from_body(b"not json"), None);
        assert_eq!(find_event_boundary(b"a\r\n\r\nb\n\nc"), Some((1, 4)));
        assert_eq!(find_event_boundary(b"a\n\nb\r\n\r\n"), Some((1, 2)));
        assert_eq!(find_event_boundary(b"partial"), None);
    }

    #[test]
    fn codex_unsupported_model_needs_the_exact_single_key_sentence() {
        let body = br#"{"detail":"The 'gpt-5.9' model is not supported when using Codex with a ChatGPT account."}"#;
        assert!(is_codex_chatgpt_model_unsupported(body, "gpt-5.9"));
        assert!(!is_codex_chatgpt_model_unsupported(body, "gpt-5"));
        assert!(!is_codex_chatgpt_model_unsupported(
            br#"{"detail":"The 'gpt-5.9' model is not supported when using Codex with a ChatGPT account.","x":1}"#,
            "gpt-5.9"
        ));
        assert!(!is_codex_chatgpt_model_unsupported(br#"{"error":"model_not_found"}"#, "gpt-5.9"));
        assert!(!is_codex_chatgpt_model_unsupported(body, "bad model"));
    }

    #[test]
    fn credits_required_is_a_model_window_answer_not_a_long_context_one() {
        let body = br#"{"type":"error","error":{"type":"rate_limit_error","message":"out","details":{"error_code":"credits_required"}}}"#;
        assert!(is_anthropic_credits_required(body, &HeaderMap::new(), "claude-fable-5"));
        assert!(!is_anthropic_credits_required(body, &HeaderMap::new(), "claude-sonnet-4"));
        let long = br#"{"error":{"message":"Long context needs credits","details":{"error_code":"credits_required"}}}"#;
        assert!(!is_anthropic_credits_required(long, &HeaderMap::new(), "claude-fable-5"));
        let five_hour_claim = headers(&[("anthropic-ratelimit-unified-representative-claim", "five_hour")]);
        assert!(!is_anthropic_credits_required(body, &five_hour_claim, "claude-fable-5"));
        let reset = now_ms() / 1000 + 3600;
        let h = headers(&[("anthropic-ratelimit-unified-7d_oi-reset", &reset.to_string())]);
        let ttl = credits_mark_ttl_ms(&h, "claude-fable-5");
        assert!(ttl > 3_500_000 && ttl <= 3_600_000, "{ttl}");
        assert_eq!(credits_mark_ttl_ms(&HeaderMap::new(), "claude-fable-5"), ANTHROPIC_MODEL_NOT_FOUND_TTL_MS);
    }

    #[test]
    fn subscription_disabled_403_is_matched_narrowly() {
        assert!(is_claude_subscription_access_disabled(
            br#"{"error":{"type":"permission_error","details":{"error_code":"oauth_not_allowed_for_organization"}}}"#
        ));
        assert!(!is_claude_subscription_access_disabled(br#"{"error":{"type":"permission_error"}}"#));
        assert!(!is_claude_subscription_access_disabled(b"<html>"));
    }

    #[test]
    fn remote_failure_delay_and_overload_backoff_grow_to_their_caps() {
        assert_eq!(failure_delay_ms(0), 250);
        assert_eq!(failure_delay_ms(3), 750);
        assert_eq!(failure_delay_ms(1000), 5000);
        let p = OverloadPolicy {
            max_retries: 6,
            base_ms: 1000,
            cap_ms: 10_000,
        };
        assert_eq!(p.backoff_ms(0), 1000);
        assert_eq!(p.backoff_ms(2), 4000);
        assert_eq!(p.backoff_ms(40), 10_000);
    }

    #[test]
    fn loopback_host_fence_applies_to_the_loopback_trust_path_only() {
        // (is_remote_serve, bind_is_loopback, peer_is_loopback)
        assert!(loopback_host_fence_applies(false, true, true), "loopback bind");
        assert!(loopback_host_fence_applies(false, false, true), "all-interfaces bind, loopback peer");
        assert!(
            !loopback_host_fence_applies(false, false, false),
            "all-interfaces bind, Docker / LAN peer: judged by the proxy API key, not the Host"
        );
        assert!(!loopback_host_fence_applies(true, false, true), "Tailscale serve");
        assert!(!loopback_host_fence_applies(true, true, true), "Tailscale serve on a loopback bind");
    }

    #[test]
    fn loopback_request_fence_refuses_rebound_hosts_and_cross_site_markers() {
        let ok = |pairs: &[(&str, &str)]| loopback_request_fence(&headers(pairs)).is_none();
        assert!(ok(&[("host", "127.0.0.1:3456")]));
        assert!(ok(&[("host", "localhost:3457")]));
        assert!(ok(&[("host", "LOCALHOST")]));
        assert!(ok(&[("host", "[::1]:3460")]));
        // No Host at all: a local raw (HTTP/1.0) client — a browser always sends one.
        assert!(ok(&[]));
        assert!(ok(&[("host", "127.0.0.1:3456"), ("sec-fetch-site", "same-origin")]));
        assert!(ok(&[("host", "127.0.0.1:3456"), ("origin", "http://127.0.0.1:3456")]));

        assert!(!ok(&[("host", "evil.example:3456")]), "DNS-rebound name");
        assert!(!ok(&[("host", "host.docker.internal:3456")]), "non-loopback name on a loopback peer");
        assert!(!ok(&[("host", "127.0.0.1.evil.example")]));
        assert!(!ok(&[("host", "")]));
        assert!(!ok(&[("host", "127.0.0.1:3456"), ("host", "evil.example")]), "repeated Host");
        assert!(!ok(&[("host", "127.0.0.1:3456"), ("sec-fetch-site", "cross-site")]));
        assert!(!ok(&[("host", "127.0.0.1:3456"), ("origin", "https://evil.example")]));
        let mut non_ascii = HeaderMap::new();
        non_ascii.insert(http::header::HOST, HeaderValue::from_bytes(b"127.0.0.1\xff").unwrap());
        assert!(loopback_request_fence(&non_ascii).is_some(), "non-text Host");
    }

    #[test]
    fn bearer_credentials_match_the_scheme_case_insensitively() {
        assert_eq!(bearer_credential("Bearer abc"), Some("abc"));
        assert_eq!(bearer_credential("bearer abc"), Some("abc"));
        assert_eq!(bearer_credential("BEARER  abc "), Some("abc"));
        assert_eq!(bearer_credential("Bearer\tabc"), Some("abc"));
        assert_eq!(bearer_credential(" bearer\t abc"), Some("abc"));
        assert_eq!(bearer_credential("Basic abc"), None);
        assert_eq!(bearer_credential("Bearer"), None);
        assert_eq!(bearer_credential("Bearer   "), None);
    }

    #[test]
    fn openai_usage_and_data_lines_without_a_space_are_counted() {
        // Chat Completions body.
        assert_eq!(
            usage_from_body(br#"{"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":4,"total_tokens":15}}"#),
            Some((11, 4))
        );
        // Chat Completions stream: `usage: null` on content chunks, totals on the final chunk.
        assert_eq!(
            usage_from_sse_event(br#"data: {"choices":[{"delta":{"content":"hi"}}],"usage":null}"#),
            None
        );
        assert_eq!(
            usage_from_sse_event(br#"data: {"choices":[],"usage":{"prompt_tokens":9,"completion_tokens":2}}"#),
            Some((9, 2))
        );
        // `data:` with no space, and with a tab.
        assert_eq!(
            usage_from_sse_event(br#"data:{"usage":{"prompt_tokens":1,"completion_tokens":1}}"#),
            Some((1, 1))
        );
        assert_eq!(
            usage_from_sse_event(b"data:\t{\"type\":\"message_delta\",\"usage\":{\"output_tokens\":5}}"),
            Some((0, 5))
        );
        // A payload naming both families is counted once, by its own (Anthropic/Responses) fields.
        assert_eq!(
            usage_from_body(br#"{"usage":{"input_tokens":3,"output_tokens":2,"prompt_tokens":3,"completion_tokens":2}}"#),
            Some((3, 2))
        );
        // Responses API `response.created` carries `usage: null`: nothing counted.
        assert_eq!(
            usage_from_sse_event(br#"data: {"type":"response.created","response":{"usage":null}}"#),
            None
        );
        assert_eq!(usage_from_sse_event(b"data: [DONE]"), None);
    }

    #[test]
    fn overload_backoff_prefers_the_config_over_the_environment_defaults() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.overload_backoff_base_ms = Some(120);
        cfg.overload_backoff_cap_ms = Some(300);
        let p = overload_policy(&cfg);
        assert_eq!((p.base_ms, p.cap_ms), (120, 300));
        assert_eq!(p.backoff_ms(0), 120);
        assert_eq!(p.backoff_ms(1), 240);
        assert_eq!(p.backoff_ms(5), 300);
        // The floor and the cap-above-base rule hold for configured values too.
        cfg.overload_backoff_base_ms = Some(1);
        cfg.overload_backoff_cap_ms = Some(0);
        let p = overload_policy(&cfg);
        assert_eq!((p.base_ms, p.cap_ms), (50, 50));
    }

    /// Lives in the library's unit-test binary (its own process): holding every process-wide
    /// PBKDF2 slot here cannot starve the Basic Auth tests of the integration binary.
    #[tokio::test]
    async fn byok_basic_auth_is_deferred_with_429_while_every_pbkdf2_slot_is_busy() {
        use teamproxy_core::byok::{
            ensure_shared_byok_config, set_shared_byok_basic_auth, try_acquire_pbkdf2_permit,
            PBKDF2_MAX_CONCURRENT_VERIFIES,
        };
        let tmp = tempfile::tempdir().unwrap();
        let byok_path = tmp.path().join("teamproxy-byok.json");
        let master = ensure_shared_byok_config(&byok_path).unwrap().api_key;
        set_shared_byok_basic_auth(&byok_path, "teamuser", "Right-Pass-1").unwrap();
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.shared_byok_config = Some(byok_path.to_string_lossy().to_string());
        cfg.proxy.port = 0;
        cfg.proxy.host = Some("127.0.0.1".to_string());
        // A closed loopback port: an admitted request fails upstream (502), never leaves the host.
        cfg.upstream = Some("http://127.0.0.1:9".to_string());
        cfg.active_warmup = Some(false);
        cfg.accounts = vec![teamproxy_core::config::AccountConfig {
            name: "a".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("anthropic".to_string()),
            access_token: Some("tok-a".to_string()),
            ..Default::default()
        }];
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();
        let client = teamproxy_core::tls::build_http_client(Some(HANG_GUARD), false).unwrap();
        let basic = |pass: &str| {
            use base64::Engine;
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("teamuser:{pass}"))
            )
        };
        let call = |name: &'static str, value: String| {
            client
                .post(format!("{}/byok/v1/messages", proxy.base_url()))
                .header(name, value)
                .header("content-type", "application/json")
                .body(r#"{"model":"claude-sonnet-4","messages":[]}"#)
                .send()
        };

        let held: Vec<_> = (0..PBKDF2_MAX_CONCURRENT_VERIFIES)
            .map(|_| try_acquire_pbkdf2_permit().expect("a free PBKDF2 slot"))
            .collect();
        let busy = call("authorization", basic("Right-Pass-1")).await.unwrap();
        assert_eq!(busy.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(busy.headers().contains_key("retry-after"));
        // An API key never needs a PBKDF2 slot.
        let keyed = call("x-api-key", master.clone()).await.unwrap();
        assert_ne!(keyed.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_ne!(keyed.status(), StatusCode::UNAUTHORIZED);
        drop(held);

        let wrong = call("authorization", basic("wrong")).await.unwrap();
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
        let right = call("authorization", basic("Right-Pass-1")).await.unwrap();
        assert_ne!(right.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_ne!(right.status(), StatusCode::UNAUTHORIZED);

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    #[test]
    fn content_coding_detection_ignores_identity() {
        assert!(!has_content_coding(&HeaderMap::new()));
        assert!(!has_content_coding(&headers(&[("content-encoding", "identity")])));
        assert!(has_content_coding(&headers(&[("content-encoding", "gzip")])));
    }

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

    /// Loopback token server answering each refresh with the next queued `(access, refresh)` pair
    /// (unknown expiry `None`, so `disk_is_staler` cannot distinguish credentials — only the
    /// rotation chain in [`AccountManager`] can).
    struct RotatingTokenServer {
        url: String,
        queue: Arc<Mutex<std::collections::VecDeque<(String, String)>>>,
        _upstream: AgyUpstream,
    }

    impl RotatingTokenServer {
        async fn start() -> Self {
            let queue = Arc::new(Mutex::new(std::collections::VecDeque::<(String, String)>::new()));
            let q = queue.clone();
            let upstream = agy_upstream(move |_req, _n| {
                let (at, rt) = q
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("unexpected token refresh request");
                AgyReply(
                    200,
                    format!(r#"{{"access_token":"{at}","refresh_token":"{rt}"}}"#),
                )
            })
            .await;
            Self {
                url: format!("http://127.0.0.1:{}/oauth2/token", upstream.port),
                queue,
                _upstream: upstream,
            }
        }

        async fn rotate(&self, am: &AccountManager, id: u64, new: &str) {
            self.queue
                .lock()
                .unwrap()
                .push_back((format!("at-{new}"), format!("rt-{new}")));
            am.ensure_token_fresh(id, true).await.unwrap().unwrap();
        }
    }

    fn persister_for(
        config_path: PathBuf,
        shared: std::sync::Weak<ServerShared>,
    ) -> (TokenPersister, watch::Sender<bool>) {
        let (shut_tx, shut_rx) = watch::channel(false);
        // A server's persister shares its save lock with the server (as `start_proxy_server` wires).
        let persist_lock = shared
            .upgrade()
            .map_or_else(Arc::default, |s| s.token_persist_lock.clone());
        let persister = TokenPersister {
            pool: PoolKind::Grok,
            config_path,
            shared,
            persist_lock,
            writers: Arc::default(),
            next_writer: Arc::new(AtomicU64::new(0)),
            pending: Arc::new(AtomicUsize::new(0)),
            shut_rx,
            runtime: tokio::runtime::Handle::current(),
            release_gate: Arc::default(),
        };
        (persister, shut_tx)
    }

    /// Pauses a writer between its `Done` round (settled) and releasing its slot: the writer
    /// signals `reached` and waits for `resume` (or for the sender to be dropped).
    pub(super) struct ReleaseGate {
        pub(super) reached: tokio::sync::oneshot::Sender<()>,
        pub(super) resume: tokio::sync::oneshot::Receiver<()>,
    }

    /// Arms `p`'s release gate; returns (reached, resume) for the test side.
    fn arm_release_gate(
        p: &TokenPersister,
    ) -> (tokio::sync::oneshot::Receiver<()>, tokio::sync::oneshot::Sender<()>) {
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        *p.release_gate.lock().unwrap() = Some(ReleaseGate {
            reached: reached_tx,
            resume: resume_rx,
        });
        (reached_rx, resume_tx)
    }

    fn pair(n: &str) -> teamproxy_core::config::CredentialPair {
        (format!("at-{n}"), Some(format!("rt-{n}")))
    }

    /// Waits for the saves' completion signal under the one hang guard, and a save left to the
    /// retry delay never passes: it ends no sooner than `TOKEN_SAVE_RETRY_MS` (or trips the guard),
    /// while a cold first run of a fresh test binary ends long before.
    async fn wait_saves_done(p: &TokenPersister) {
        let started = std::time::Instant::now();
        wait_until("the token saves", || p.pending.load(Ordering::Acquire) == 0).await;
        assert!(
            started.elapsed() < Duration::from_millis(TOKEN_SAVE_RETRY_MS),
            "a token save was left to the retry delay"
        );
    }

    #[tokio::test]
    async fn token_persister_drops_the_newest_credential_once_no_save_is_left() {
        let tmp = tempfile::tempdir().unwrap();
        let tokens = RotatingTokenServer::start().await;
        // Missing config file on disk: each save finishes at once with nothing to write.
        let cfg_path = tmp.path().join("teamgrok.json");
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Grok);
        cfg.grok_token_url = Some(tokens.url.clone());
        cfg.accounts = vec![teamproxy_core::config::AccountConfig {
            id: "cfg-1".to_string(),
            name: "acct-1".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("grok".to_string()),
            access_token: Some("at-1".to_string()),
            refresh_token: Some("rt-1".to_string()),
            enabled: Some(true),
            ..Default::default()
        }];
        let shared = test_shared(cfg, cfg_path.clone(), tmp.path());
        let am = &shared.account_manager;
        let id = am.list_all_accounts()[0].id;
        let (p, _shut_tx) = persister_for(cfg_path, Arc::downgrade(&shared));
        let p_hook = p.clone();
        am.on_token_refresh(move |event| p_hook.schedule(event.account_id));

        // One save: the rotation chain is held while it runs and dropped when it ends.
        let order = p.persist_lock.clone().lock_owned().await;
        tokens.rotate(am, id, "2").await;
        assert!(am.has_pending_token_save(id));
        assert_eq!(
            am.token_rotation_chain_newest_access_token(id).as_deref(),
            Some("at-2")
        );
        assert!(p.writers.lock().unwrap().contains_key(&id));
        drop(order);
        wait_saves_done(&p).await;
        assert!(!am.has_pending_token_save(id), "no secret left after the save");
        assert!(
            am.token_rotation_chain_newest_access_token(id).is_none(),
            "no secret left after the save"
        );
        assert!(p.writers.lock().unwrap().is_empty());

        // Two refreshes while the writer waits: the second joins the first one's writer and chain.
        let order = p.persist_lock.clone().lock_owned().await;
        tokens.rotate(am, id, "3").await;
        tokens.rotate(am, id, "4").await;
        assert_eq!(p.pending.load(Ordering::Acquire), 1, "one writer per account");
        assert_eq!(
            am.token_rotation_chain_links(id),
            Some(vec![pair("2"), pair("3"), pair("4")])
        );
        assert_eq!(
            am.token_rotation_chain_newest_access_token(id).as_deref(),
            Some("at-4")
        );
        assert!(am.token_save_needs_wake(id));
        drop(order);
        wait_saves_done(&p).await;
        assert!(!am.has_pending_token_save(id));
        assert!(am.token_rotation_chain_newest_access_token(id).is_none());
        assert!(p.writers.lock().unwrap().is_empty());
    }

    /// A server's shared state over `config` (no listener, no background tasks), for driving a
    /// [`TokenPersister`] against a real account manager and config file.
    fn test_shared(config: TeamProxyConfig, config_path: PathBuf, dir: &std::path::Path) -> Arc<ServerShared> {
        let am = AccountManager::from_config(&config);
        let warmup = WarmupController::new(am.clone(), &config, Some(config_path.clone()));
        Arc::new(ServerShared {
            byok_cfg: RwLock::new(normalize_byok_config_with_shared(config.byok.as_ref(), None)),
            config: RwLock::new(config),
            shared_byok_path: dir.join("teamproxy-byok.json"),
            shared_byok_cache: Mutex::new(SharedByokCache {
                last_bytes: None,
                parsed: None,
                parse_error: None,
            }),
            byok_stats: ByokStats::default(),
            config_path: Some(config_path),
            account_manager: am,
            warmup,
            host_tracker: HostTracker::new(),
            http_client: build_http_client_with_timeouts(
                HttpTimeouts {
                    connect: None,
                    read: None,
                    total: None,
                },
                false,
            )
            .unwrap(),
            active_requests: Arc::new(AtomicUsize::new(0)),
            draining: Arc::new(AtomicBool::new(false)),
            lifecycle_id: "test".to_string(),
            bound_port: 0,
            shared_cooldown_until: Mutex::new(0),
            agy_model_catalog: Mutex::new(AgyModelCatalog::default()),
            remote_cache: Mutex::new(RemoteCache {
                mtime: None,
                remote: None,
            }),
            remote_failures: AtomicU32::new(0),
            cursor_lane: None,
            dot_controller: None,
            bind_is_loopback: true,
            pending_upgrade: Mutex::new(None),
            supervision: ServerSupervision::Unsupervised,
            token_persist_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    /// Audit atpw8lp-9g8gy4 (low 1): a refresh lands after an earlier save already carried the
    /// newest-at-the-time token (at-4) to disk on its own CAS base, but before the next save
    /// decides what to write. That save (event at-3→at-4) must not take the disk's at-4 — a link
    /// of our own rotation chain whose refresh token is already spent — as "a newer disk
    /// credential": the account has to stay on at-5 and at-5 has to reach the disk.
    ///
    /// The writer's rounds are driven step by step (plan → write → settle, as one save-locked
    /// round runs them) and the refresh is applied between the write and the settle, so the
    /// interleaving is fixed without sleeps or load. Expiries are unset, as with same-second
    /// refreshes: `disk_is_staler` cannot tell the tokens apart.
    #[tokio::test]
    async fn a_refresh_between_saves_never_rolls_the_account_back_to_a_spent_chain_link() {
        let tmp = tempfile::tempdir().unwrap();
        let tokens = RotatingTokenServer::start().await;
        let (mut cfg, cfg_path) = grok_disk_config(tmp.path(), "at-2", "rt-2");
        cfg.grok_token_url = Some(tokens.url.clone());
        let shared = test_shared(cfg, cfg_path.clone(), tmp.path());
        let am = &shared.account_manager;
        let id = am.list_all_accounts()[0].id;
        let (p, _shut_tx) = persister_for(cfg_path.clone(), Arc::downgrade(&shared));
        // The server's refresh hook is wired: the writer it spawns waits on the save lock this
        // test holds while it drives the rounds itself.
        let p_hook = p.clone();
        am.on_token_refresh(move |event| p_hook.schedule(event.account_id));
        let order = p.persist_lock.clone().lock_owned().await;

        // at-2 → at-3 → at-4 before the writer's first round: one chain in `AccountManager`.
        tokens.rotate(am, id, "3").await;
        tokens.rotate(am, id, "4").await;
        // Round 1 writes at-4 over the disk's at-2 (a link of the chain).
        let plan = p.take_plan(id).unwrap();
        let outcome = p.write_plan(&plan).await.unwrap();
        assert_eq!(disk_access(&cfg_path), "at-4");
        // at-4 → at-5 lands before the round settles.
        tokens.rotate(am, id, "5").await;
        // Joining mid-round wakes the account's one writer and never spawns a second.
        assert_eq!(p.pending.load(Ordering::Acquire), 1, "one writer per account");
        assert_eq!(p.writers.lock().unwrap().len(), 1, "one writer per account");
        assert_eq!(p.settle(id, &plan, outcome), SaveRound::Again);
        // Round 2: the disk's at-4 is a spent link of our own chain — overwritten, never adopted.
        let plan = p.take_plan(id).unwrap();
        assert_eq!(plan.links, vec![pair("4"), pair("5")]);
        let outcome = p.write_plan(&plan).await.unwrap();
        assert_eq!(p.settle(id, &plan, outcome), SaveRound::Done);

        let live = am.list_all_accounts()[0].clone();
        assert_eq!(live.credential, "at-5", "the account rolled back to a spent chain link");
        assert_eq!(live.refresh_token.as_deref(), Some("rt-5"));
        let disk = load_config(&cfg_path).unwrap().unwrap().accounts[0].clone();
        assert_eq!(disk.access_token.as_deref(), Some("at-5"), "the newest token is on disk");
        assert_eq!(disk.refresh_token.as_deref(), Some("rt-5"));
        assert!(!am.has_pending_token_save(id), "no secret left after the writer");

        // The hooked writer then finds nothing left to save and exits.
        drop(order);
        wait_saves_done(&p).await;
        assert!(p.writers.lock().unwrap().is_empty());
        assert_eq!(disk_access(&cfg_path), "at-5");
    }

    /// Audit tp-token-chain-review-1219 (low 1): a refresh lands after the writer's last round
    /// settled `Done` but before it releases its slot in `writers`. `schedule` still sees the
    /// slot and only wakes the writer, so the writer must notice the new chain itself (release,
    /// then re-check `AccountManager`, then reclaim) and carry the token to disk — or it stays
    /// in memory only and the disk keeps a refresh token the provider has already revoked.
    #[tokio::test]
    async fn a_refresh_between_settle_and_slot_release_still_reaches_the_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let tokens = RotatingTokenServer::start().await;
        let (mut cfg, cfg_path) = grok_disk_config(tmp.path(), "at-2", "rt-2");
        cfg.grok_token_url = Some(tokens.url.clone());
        let shared = test_shared(cfg, cfg_path.clone(), tmp.path());
        let am = &shared.account_manager;
        let id = am.list_all_accounts()[0].id;
        let (p, _shut_tx) = persister_for(cfg_path.clone(), Arc::downgrade(&shared));
        let p_hook = p.clone();
        am.on_token_refresh(move |event| p_hook.schedule(event.account_id));
        let (reached, resume) = arm_release_gate(&p);

        // at-2 → at-3: the writer saves at-3, settles `Done` and stops before releasing its slot.
        tokens.rotate(am, id, "3").await;
        within("the writer's settled round", reached).await.unwrap();
        assert_eq!(disk_access(&cfg_path), "at-3");
        assert!(!am.has_pending_token_save(id), "the round settled with nothing left");
        assert!(p.writers.lock().unwrap().contains_key(&id), "the slot is not released yet");

        // at-3 → at-4 lands in that window: the hook finds the slot taken and starts no writer.
        tokens.rotate(am, id, "4").await;
        assert!(am.has_pending_token_save(id));
        assert_eq!(p.pending.load(Ordering::Acquire), 1, "no second writer");
        resume.send(()).unwrap();

        wait_saves_done(&p).await;
        assert_eq!(disk_access(&cfg_path), "at-4", "the refresh in the window reached the disk");
        let disk = load_config(&cfg_path).unwrap().unwrap().accounts[0].clone();
        assert_eq!(disk.refresh_token.as_deref(), Some("rt-4"));
        assert!(!am.has_pending_token_save(id), "no secret left after the writer");
        assert!(p.writers.lock().unwrap().is_empty());
    }

    fn disk_access(cfg_path: &std::path::Path) -> String {
        load_config(cfg_path).unwrap().unwrap().accounts[0]
            .access_token
            .clone()
            .unwrap_or_default()
    }

    fn grok_disk_config(dir: &std::path::Path, at: &str, rt: &str) -> (TeamProxyConfig, PathBuf) {
        let cfg_path = dir.join("teamgrok.json");
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Grok);
        cfg.accounts = vec![teamproxy_core::config::AccountConfig {
            id: "cfg-grok".to_string(),
            name: "grok-1".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("grok".to_string()),
            access_token: Some(at.to_string()),
            refresh_token: Some(rt.to_string()),
            enabled: Some(true),
            ..Default::default()
        }];
        teamproxy_core::config::save_config_atomic(&cfg_path, &cfg).unwrap();
        (cfg, cfg_path)
    }

    /// Another writer (a CLI re-login, another server) replaced the disk credential with one
    /// outside our chain, at the same (unknown) expiry: the writer keeps it, the account adopts it
    /// and the chain restarts there. The refresh that joined meanwhile is ours no more.
    #[tokio::test]
    async fn a_credential_from_another_writer_is_adopted_and_ends_our_chain() {
        let tmp = tempfile::tempdir().unwrap();
        let tokens = RotatingTokenServer::start().await;
        let (mut cfg, cfg_path) = grok_disk_config(tmp.path(), "at-1", "rt-1");
        cfg.grok_token_url = Some(tokens.url.clone());
        let shared = test_shared(cfg, cfg_path.clone(), tmp.path());
        let am = &shared.account_manager;
        let id = am.list_all_accounts()[0].id;
        let (p, _shut_tx) = persister_for(cfg_path.clone(), Arc::downgrade(&shared));

        tokens.rotate(am, id, "2").await;
        let plan = p.take_plan(id).unwrap();
        // The other writer lands before our write.
        let (other, _) = grok_disk_config(tmp.path(), "at-relogin", "rt-relogin");
        drop(other);
        let outcome = p.write_plan(&plan).await.unwrap();
        assert!(outcome.as_ref().is_some_and(|o| o.conflict));
        tokens.rotate(am, id, "3").await;
        assert_eq!(p.settle(id, &plan, outcome), SaveRound::Again);
        assert_eq!(am.list_all_accounts()[0].credential, "at-relogin", "adopted");
        // The joined refresh (at-3) is no longer what the account holds: nothing to write.
        let plan = p.take_plan(id).unwrap();
        assert!(!plan.ours);
        let outcome = p.write_plan(&plan).await.unwrap();
        assert!(outcome.is_none());
        assert_eq!(p.settle(id, &plan, outcome), SaveRound::Done);
        assert_eq!(disk_access(&cfg_path), "at-relogin", "the other writer's credential is kept");
        assert_eq!(am.list_all_accounts()[0].refresh_token.as_deref(), Some("rt-relogin"));
        assert!(!am.has_pending_token_save(id));
    }

    /// Brings the account to at-5 with our chain in `AccountManager` at [at-4, at-5] and at-4 on
    /// disk: the writer's round wrote at-4 and the refresh at-4 → at-5 joined before it settled.
    async fn chain_in_flight(
        dir: &std::path::Path,
    ) -> (Arc<ServerShared>, TokenPersister, RotatingTokenServer, watch::Sender<bool>, u64) {
        let tokens = RotatingTokenServer::start().await;
        let (mut cfg, cfg_path) = grok_disk_config(dir, "at-2", "rt-2");
        cfg.grok_token_url = Some(tokens.url.clone());
        let shared = test_shared(cfg, cfg_path.clone(), dir);
        let id = shared.account_manager.list_all_accounts()[0].id;
        let (p, shut_tx) = persister_for(cfg_path.clone(), Arc::downgrade(&shared));
        let am = &shared.account_manager;
        tokens.rotate(am, id, "3").await;
        tokens.rotate(am, id, "4").await;
        let plan = p.take_plan(id).unwrap();
        let outcome = p.write_plan(&plan).await.unwrap();
        tokens.rotate(am, id, "5").await;
        assert_eq!(p.settle(id, &plan, outcome), SaveRound::Again);
        assert_eq!(disk_access(&cfg_path), "at-4");
        assert_eq!(
            am.token_rotation_chain_links(id),
            Some(vec![pair("4"), pair("5")])
        );
        (shared, p, tokens, shut_tx, id)
    }

    fn disable_first_account(cfg: &mut TeamProxyConfig) -> Result<()> {
        apply_account_action_to_config(&mut cfg.accounts, 0, "disable", None);
        Ok(())
    }

    /// Audit atpwa8g-p8s86k (low 2): a disk reload (`reload_from_disk`) or an account control
    /// action (enable/disable/priority) re-reads the disk while our writer has written at-4 and
    /// the account already holds at-5, not yet saved. The disk's at-4 is a link of our own chain
    /// (its refresh token spent), never "a newer disk credential": the account stays on at-5 and
    /// the writer still carries at-5 to disk. Expiries are unset, as with same-second refreshes.
    #[tokio::test]
    async fn a_reload_never_rolls_the_account_back_to_our_own_chain_link() {
        let tmp = tempfile::tempdir().unwrap();
        let (shared, p, _tokens, _shut_tx, id) = chain_in_flight(tmp.path()).await;
        reload_shared_from_disk(&shared).await.unwrap();
        stays_on_at5_and_saves_it(&shared, &p, id).await;
    }

    #[tokio::test]
    async fn an_account_action_never_rolls_the_account_back_to_our_own_chain_link() {
        let tmp = tempfile::tempdir().unwrap();
        let (shared, p, _tokens, _shut_tx, id) = chain_in_flight(tmp.path()).await;
        update_accounts_config(&shared, disable_first_account).await.unwrap();
        let cfg_path = shared.config_path.clone().unwrap();
        assert_eq!(load_config(&cfg_path).unwrap().unwrap().accounts[0].enabled, Some(false));
        stays_on_at5_and_saves_it(&shared, &p, id).await;
    }

    async fn stays_on_at5_and_saves_it(shared: &Arc<ServerShared>, p: &TokenPersister, id: u64) {
        let cfg_path = shared.config_path.clone().unwrap();
        let live = shared.account_manager.list_all_accounts()[0].clone();
        assert_eq!(live.credential, "at-5", "the account rolled back to our own chain link");
        assert_eq!(live.refresh_token.as_deref(), Some("rt-5"));

        let plan = p.take_plan(id).unwrap();
        assert!(plan.ours, "at-5 is still ours to write");
        let outcome = p.write_plan(&plan).await.unwrap();
        assert_eq!(p.settle(id, &plan, outcome), SaveRound::Done);
        assert_eq!(disk_access(&cfg_path), "at-5", "the newest token is on disk");
    }

    /// The other side of the same rule: a credential outside our chain (a CLI re-login, another
    /// server) is taken by a reload while our chain is in flight, and by an account action.
    #[tokio::test]
    async fn a_reload_or_account_action_adopts_a_credential_from_outside_our_chain() {
        let tmp = tempfile::tempdir().unwrap();
        let (shared, _p, _tokens, _shut_tx, _id) = chain_in_flight(tmp.path()).await;
        let am = &shared.account_manager;

        grok_disk_config(tmp.path(), "at-relogin", "rt-relogin");
        reload_shared_from_disk(&shared).await.unwrap();
        let live = am.list_all_accounts()[0].clone();
        assert_eq!(live.credential, "at-relogin");
        assert_eq!(live.refresh_token.as_deref(), Some("rt-relogin"));

        grok_disk_config(tmp.path(), "at-other", "rt-other");
        update_accounts_config(&shared, disable_first_account).await.unwrap();
        let live = am.list_all_accounts()[0].clone();
        assert_eq!(live.credential, "at-other");
        assert_eq!(live.refresh_token.as_deref(), Some("rt-other"));
    }

    #[tokio::test]
    async fn reload_shared_from_disk_waits_for_token_persist_lock_before_reading_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let (cfg, cfg_path) = grok_disk_config(tmp.path(), "at-before-lock", "rt-before-lock");
        let shared = test_shared(cfg, cfg_path.clone(), tmp.path());

        let hold = shared.token_persist_lock.lock().await;
        let shared_in = shared.clone();
        let mut reload_task = tokio::spawn(async move { reload_shared_from_disk(&shared_in).await });

        never_finishes("reload_shared_from_disk blocked on token_persist_lock", &mut reload_task)
            .await;

        // While the save lock is held, the writer finishes landing the newer credential on disk.
        grok_disk_config(tmp.path(), "at-after-lock", "rt-after-lock");
        drop(hold);

        within("reload_shared_from_disk after lock release", reload_task)
            .await
            .unwrap()
            .unwrap();
        let live = shared.account_manager.list_all_accounts()[0].clone();
        assert_eq!(live.credential, "at-after-lock");
        assert_eq!(live.refresh_token.as_deref(), Some("rt-after-lock"));
    }

    #[tokio::test]
    async fn update_accounts_config_waits_for_token_persist_lock_before_mutating_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let (cfg, cfg_path) = grok_disk_config(tmp.path(), "at-before-update", "rt-before-update");
        let shared = test_shared(cfg, cfg_path.clone(), tmp.path());

        let hold = shared.token_persist_lock.lock().await;
        let shared_in = shared.clone();
        let mut update_task =
            tokio::spawn(async move { update_accounts_config(&shared_in, disable_first_account).await });

        never_finishes(
            "update_accounts_config blocked on token_persist_lock",
            &mut update_task,
        )
        .await;
        assert_ne!(
            load_config(&cfg_path).unwrap().unwrap().accounts[0].enabled,
            Some(false),
            "disk config must not be mutated while token_persist_lock is held"
        );

        grok_disk_config(tmp.path(), "at-after-update", "rt-after-update");
        drop(hold);

        within("update_accounts_config after lock release", update_task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            load_config(&cfg_path).unwrap().unwrap().accounts[0].enabled,
            Some(false)
        );
        let live = shared.account_manager.list_all_accounts()[0].clone();
        assert_eq!(live.credential, "at-after-update");
        assert_eq!(live.refresh_token.as_deref(), Some("rt-after-update"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn meta_persister_applies_rapid_transitions_in_strict_schedule_order() {
        let tmp = tempfile::tempdir().unwrap();
        let (cfg, cfg_path) = grok_disk_config(tmp.path(), "at-1", "rt-1");
        let shared = test_shared(cfg, cfg_path.clone(), tmp.path());
        let acct = shared.account_manager.list_all_accounts()[0].clone();
        let pending = Arc::new(AtomicUsize::new(0));
        let meta = MetaPersister::new(
            PoolKind::Grok,
            cfg_path.clone(),
            Arc::downgrade(&shared),
            pending.clone(),
            tokio::runtime::Handle::current(),
        );

        let ev = |disabled: bool| AccountMetaEvent {
            account_id: acct.id,
            config_id: acct.config_id.clone(),
            account_uuid: acct.account_uuid.clone(),
            name: acct.name.clone(),
            change: AccountMetaChange::SubscriptionDisabled(disabled),
        };

        for round in 0..8 {
            let final_disabled = round % 2 == 1;
            // Enqueue a burst of alternating transitions ending in `final_disabled`.
            for step in 0..6 {
                let val = if step == 5 { final_disabled } else { !final_disabled };
                meta.schedule(ev(val));
            }
            wait_until("meta saves drained", || {
                pending.load(Ordering::Acquire) == 0
            })
            .await;
            let expected = final_disabled.then_some(true);
            assert_eq!(
                load_config(&cfg_path).unwrap().unwrap().accounts[0].subscription_disabled,
                expected,
                "round {round}: older transition overwrote newer transition on disk"
            );
            assert_eq!(
                shared.config.read().unwrap().accounts[0].subscription_disabled,
                expected,
                "round {round}: older transition overwrote newer transition in memory"
            );
        }
    }

    /// Audit atpwa8g-p8s86k (low 1): a save failed and its writer waits to retry
    /// (`TOKEN_SAVE_RETRY_MS`, a minute). A refresh that joins meanwhile is saved at once — a
    /// crash inside that wait would otherwise lose the new token while the disk keeps one whose
    /// refresh token is spent (`invalid_grant` after the restart).
    ///
    /// The order is fixed by the save lock: the writer's failed round took its plan (the chain is
    /// no longer dirty) under the lock, so once the test holds the lock that round has ended.
    #[tokio::test]
    async fn a_refresh_joining_a_failed_save_is_saved_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let tokens = RotatingTokenServer::start().await;
        let (mut cfg, cfg_path) = grok_disk_config(tmp.path(), "at-1", "rt-1");
        cfg.grok_token_url = Some(tokens.url.clone());
        let shared = test_shared(cfg, cfg_path.clone(), tmp.path());
        let am = &shared.account_manager;
        let id = am.list_all_accounts()[0].id;
        let (p, _shut_tx) = persister_for(cfg_path.clone(), Arc::downgrade(&shared));
        let p_hook = p.clone();
        am.on_token_refresh(move |event| p_hook.schedule(event.account_id));

        // An unreadable config file: the first round fails.
        std::fs::write(&cfg_path, "{ not json").unwrap();
        tokens.rotate(am, id, "2").await;
        wait_until("the writer's first plan", || !am.token_save_needs_wake(id)).await;
        let order = p.persist_lock.lock().await;
        assert!(am.has_pending_token_save(id), "a failed save keeps its chain");
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), "{ not json");

        // The file is readable again and a refresh joins the waiting writer.
        grok_disk_config(tmp.path(), "at-1", "rt-1");
        tokens.rotate(am, id, "3").await;
        assert_eq!(p.pending.load(Ordering::Acquire), 1, "the refresh joined the waiting writer");
        drop(order);
        wait_saves_done(&p).await;
        assert_eq!(disk_access(&cfg_path), "at-3", "the joined refresh reached disk at once");
        assert!(!am.has_pending_token_save(id));
    }

    #[tokio::test]
    async fn token_persister_forgets_removed_accounts_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let tokens = RotatingTokenServer::start().await;
        let cfg_path = tmp.path().join("teamgrok.json");
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Grok);
        cfg.grok_token_url = Some(tokens.url.clone());
        cfg.accounts = vec![
            teamproxy_core::config::AccountConfig {
                id: "cfg-1".to_string(),
                name: "g1".to_string(),
                account_type: "oauth".to_string(),
                provider: Some("grok".to_string()),
                access_token: Some("at-1".to_string()),
                refresh_token: Some("rt-1".to_string()),
                enabled: Some(true),
                ..Default::default()
            },
            teamproxy_core::config::AccountConfig {
                id: "cfg-2".to_string(),
                name: "g2".to_string(),
                account_type: "oauth".to_string(),
                provider: Some("grok".to_string()),
                access_token: Some("at-1".to_string()),
                refresh_token: Some("rt-1".to_string()),
                enabled: Some(true),
                ..Default::default()
            },
        ];
        let shared = test_shared(cfg, cfg_path.clone(), tmp.path());
        let am = &shared.account_manager;
        let ids: Vec<u64> = am.list_all_accounts().iter().map(|a| a.id).collect();
        let (id1, id2) = (ids[0], ids[1]);
        let (p, _shut_tx) = persister_for(cfg_path, Arc::downgrade(&shared));
        let forget = p.clone();
        am.on_accounts_removed(move |removed| forget.forget_accounts(removed));
        let p_hook = p.clone();
        am.on_token_refresh(move |event| p_hook.schedule(event.account_id));

        let order = p.persist_lock.clone().lock_owned().await;
        tokens.rotate(am, id1, "2").await;
        tokens.rotate(am, id2, "2").await;
        assert!(am.remove_account_by_index(0));
        assert!(!am.has_pending_token_save(id1), "the removed account's credential is dropped");
        assert!(am.has_pending_token_save(id2), "other accounts keep theirs");
        assert!(!p.writers.lock().unwrap().contains_key(&id1));
        assert!(p.writers.lock().unwrap().contains_key(&id2));
        drop(order);
        wait_saves_done(&p).await;
        assert!(!am.has_pending_token_save(id2));
        assert!(p.writers.lock().unwrap().is_empty());
    }

    /// Issue #65: deterministically inject `sync_accounts_from` in the gap after
    /// `ensure_token_fresh` unlocks `ManagerState` and BEFORE `TokenPersister::schedule` runs.
    /// With unknown expiry (`None`), the account must stay on the rotated credential and the
    /// persister must still write it to disk.
    #[tokio::test]
    async fn sync_between_refresh_unlock_and_persister_schedule_never_rolls_back_or_drops_save() {
        let up = agy_upstream(|_req, _n| {
            AgyReply(
                200,
                r#"{"access_token":"at-2","refresh_token":"rt-2"}"#.to_string(),
            )
        })
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let (mut cfg, cfg_path) = grok_disk_config(tmp.path(), "at-1", "rt-1");
        cfg.grok_token_url = Some(format!("http://127.0.0.1:{}/oauth2/token", up.port));
        teamproxy_core::config::save_config_atomic(&cfg_path, &cfg).unwrap();

        let shared = test_shared(cfg.clone(), cfg_path.clone(), tmp.path());
        let am = &shared.account_manager;
        let id = am.list_all_accounts()[0].id;
        let (p, _shut_tx) = persister_for(cfg_path.clone(), Arc::downgrade(&shared));

        let shared_hook = shared.clone();
        let disk_before_save = cfg.clone();
        let p_hook = p.clone();
        am.on_token_refresh(move |event| {
            // Exact #65 gap: disk sync lands before the persister sees the refresh event.
            shared_hook.sync_accounts_from(&disk_before_save);
            p_hook.schedule(event.account_id);
        });

        am.ensure_token_fresh(id, true).await.unwrap().unwrap();
        wait_saves_done(&p).await;

        let live = am.list_all_accounts()[0].clone();
        assert_eq!(
            live.credential, "at-2",
            "disk sync before persister::schedule rolled live account back to spent at-1"
        );
        assert_eq!(live.refresh_token.as_deref(), Some("rt-2"));
        assert_eq!(
            disk_access(&cfg_path),
            "at-2",
            "persister dropped the rotated token after the pre-schedule rollback"
        );
        assert!(!am.has_pending_token_save(id));
    }

    // ── TeamAgy dead-end causes, short-lived refusals and stale credentials (v2.0.21) ──

    #[derive(Clone)]
    struct AgySeen {
        path: String,
        auth: String,
    }

    /// `status == 0` drops the connection before any response header.
    struct AgyReply(u16, String);

    struct AgyUpstream {
        port: u16,
        seen: Arc<Mutex<Vec<AgySeen>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for AgyUpstream {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl AgyUpstream {
        fn hits(&self, path: &str, auth: &str) -> usize {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|s| s.path == path && s.auth == auth)
                .count()
        }
    }

    /// Loopback HTTP/1.1 stand-in for the Agy upstream + token endpoint (aborted on drop).
    async fn agy_upstream<F>(handler: F) -> AgyUpstream
    where
        F: Fn(&AgySeen, usize) -> AgyReply + Send + Sync + 'static,
    {
        use tokio::io::AsyncWriteExt;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::<AgySeen>::new()));
        let (handler, seen2) = (Arc::new(handler), seen.clone());
        let task = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let (handler, seen) = (handler.clone(), seen2.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let head_end = loop {
                        let Ok(n) = s.read(&mut chunk).await else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
                    let header = |name: &str| {
                        head.lines()
                            .find_map(|l| l.strip_prefix(name).map(|v| v.trim().to_string()))
                            .unwrap_or_default()
                    };
                    let len: usize = header("content-length:").parse().unwrap_or(0);
                    while buf.len() < head_end + len {
                        match s.read(&mut chunk).await {
                            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                            _ => break,
                        }
                    }
                    let req = AgySeen {
                        path: String::from_utf8_lossy(&buf[..head_end])
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_string(),
                        auth: header("authorization:"),
                    };
                    let nth = {
                        let mut all = seen.lock().unwrap();
                        all.push(req.clone());
                        all.iter().filter(|r| r.path == req.path && r.auth == req.auth).count()
                    };
                    let AgyReply(status, body) = handler(&req, nth);
                    if status == 0 {
                        return;
                    }
                    let out = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(out.as_bytes()).await;
                    let _ = s.shutdown().await;
                });
            }
        });
        AgyUpstream { port, seen, task }
    }

    const GEN: &str = "/v1internal:generateContent";

    fn agy_account(n: u32) -> teamproxy_core::config::AccountConfig {
        teamproxy_core::config::AccountConfig {
            name: format!("agy-{n}"),
            account_type: "oauth".to_string(),
            provider: Some("agy".to_string()),
            access_token: Some(format!("agy-tok-{n}")),
            refresh_token: Some(format!("agy-rt-{n}")),
            expires_at: Some(9_999_999_999_999),
            enabled: Some(true),
            priority: Some(n as i64),
            ..Default::default()
        }
    }

    fn agy_cfg(port: u16, accounts: u32, byok_dir: &std::path::Path) -> TeamProxyConfig {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
        cfg.proxy.port = 0;
        cfg.proxy.host = Some("127.0.0.1".to_string());
        cfg.shared_byok_config =
            Some(byok_dir.join("teamproxy-byok.json").to_string_lossy().to_string());
        cfg.agy_upstream = Some(format!("http://127.0.0.1:{port}"));
        cfg.agy_token_url = Some(format!("http://127.0.0.1:{port}/token"));
        cfg.agy_oauth_client_id = Some("test-agy-client-id".to_string());
        cfg.agy_oauth_client_secret = Some("test-agy-client-secret".to_string());
        cfg.active_warmup = Some(false);
        cfg.switch_threshold = Some(0.99);
        cfg.accounts = (1..=accounts).map(agy_account).collect();
        cfg
    }

    fn agy_429(reason: &str, retry: &str) -> AgyReply {
        AgyReply(
            429,
            json!({ "error": { "code": 429, "message": "limited", "status": "RESOURCE_EXHAUSTED", "details": [
                { "@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": reason },
                { "@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": retry }
            ] } })
            .to_string(),
        )
    }

    fn ok_reply(seen: &AgySeen) -> AgyReply {
        AgyReply(200, json!({ "ok": true, "auth": seen.auth }).to_string())
    }

    fn id_named(proxy: &ProxyHandle, name: &str) -> u64 {
        proxy
            .account_manager
            .list_all_accounts()
            .into_iter()
            .find(|a| a.name == name)
            .unwrap()
            .id
    }

    async fn agy_generate(proxy: &ProxyHandle, body: &str) -> (StatusCode, Option<String>, Value) {
        let client = teamproxy_core::tls::build_http_client(Some(HANG_GUARD), false).unwrap();
        let resp = client
            .post(format!("{}{GEN}", proxy.base_url()))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let retry = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        (status, retry, resp.json().await.unwrap_or(Value::Null))
    }

    const GEMINI_BODY: &str = r#"{"model":"gemini-3-pro","request":{}}"#;

    #[test]
    fn agy_request_model_reads_the_nested_request_model_and_rewrites_it_in_place() {
        assert_eq!(
            request_model(br#"{"project":"p","request":{"model":"claude-x"}}"#, true).as_deref(),
            Some("claude-x")
        );
        // Only Agy reads the wrapped shape; the top-level `model` wins when both are present.
        assert_eq!(request_model(br#"{"request":{"model":"claude-x"}}"#, false), None);
        assert_eq!(
            request_model(br#"{"model":"gemini-3-pro","request":{"model":"claude-x"}}"#, true).as_deref(),
            Some("gemini-3-pro")
        );
        assert_eq!(request_model(br#"{"request":{"model":7}}"#, true), None);

        let mut v: Value = serde_json::from_str(r#"{"request":{"model":"a","contents":[]}}"#).unwrap();
        let p = request_model_pointer(&v, true).unwrap();
        *v.pointer_mut(p).unwrap() = Value::String("b".to_string());
        assert_eq!(v, json!({ "request": { "model": "b", "contents": [] } }));
    }

    #[tokio::test]
    async fn agy_all_capped_dead_end_answers_a_short_retry_not_another_accounts_weekly_reset() {
        let up = agy_upstream(|s, _| ok_reply(s)).await;
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = agy_cfg(up.port, 2, tmp.path());
        cfg.overflow_queue_timeout_ms = Some(50);
        for a in &mut cfg.accounts {
            a.max_concurrent = Some(1);
        }
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();
        let am = proxy.account_manager.clone();
        // agy-2's gemini quota is spent until a reset days away; agy-1 is healthy but busy.
        let far_reset = now_ms() + 3 * 24 * 3600 * 1000;
        let spent = teamproxy_core::providers::agy::AgyWindow {
            utilization: Some(1.0),
            reset: Some(far_reset),
        };
        am.update_agy_quota(
            id_named(&proxy, "agy-2"),
            teamproxy_core::providers::agy::AgyGroups {
                gemini: teamproxy_core::providers::agy::AgyGroupQuota {
                    five_hour: spent.clone(),
                    weekly: spent,
                    ..Default::default()
                },
                ..Default::default()
            },
            None,
        );
        let held = am
            .acquire_account(None, HANG_GUARD.as_millis() as u64, None, Some("gemini-3-pro"), None)
            .await
            .expect("agy-1 has a free slot");
        assert_eq!(held.name, "agy-1");

        let (status, retry, body) = agy_generate(&proxy, GEMINI_BODY).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        let secs: u64 = retry.unwrap().parse().unwrap();
        assert_eq!(secs, SHORT_RETRY_SECS);
        assert_eq!(body["error"]["status"], "UNAVAILABLE");
        assert!(body["error"]["message"].as_str().unwrap().contains("concurrency limit"));
        assert_eq!(up.hits(GEN, "bearer agy-tok-1"), 0);

        am.release_account(held.id);
        proxy.shutdown(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn agy_dead_end_tells_no_enabled_account_and_all_auth_errors_apart() {
        let up = agy_upstream(|s, _| ok_reply(s)).await;
        let tmp = tempfile::tempdir().unwrap();
        let proxy = start_proxy_server(agy_cfg(up.port, 2, tmp.path()), None, false)
            .await
            .unwrap();
        let am = proxy.account_manager.clone();

        for n in ["agy-1", "agy-2"] {
            am.mark_authentication_error(id_named(&proxy, n), "auth-revoked");
        }
        let (status, _, body) = agy_generate(&proxy, GEMINI_BODY).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"]["status"], "UNAUTHENTICATED");

        for n in ["agy-1", "agy-2"] {
            assert!(am.set_enabled(n, false));
        }
        let (status, retry, body) = agy_generate(&proxy, GEMINI_BODY).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert!(body["error"]["message"].as_str().unwrap().contains("turned off"), "{body}");
        assert!(retry.is_none());
        assert_eq!(up.seen.lock().unwrap().len(), 0, "nothing reaches the upstream");

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn agy_transient_429_cools_the_account_down_and_fails_over_without_a_quota_block() {
        let up = agy_upstream(|s, _| {
            if s.path == GEN && s.auth == "bearer agy-tok-1" {
                return agy_429("RATE_LIMIT_EXCEEDED", "3s");
            }
            ok_reply(s)
        })
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let proxy = start_proxy_server(agy_cfg(up.port, 2, tmp.path()), None, false)
            .await
            .unwrap();

        let (status, _, body) = agy_generate(&proxy, GEMINI_BODY).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["auth"], "bearer agy-tok-2");
        // The cooldown steers the next request straight to agy-2 (agy-1 has the better priority).
        let (status, _, body) = agy_generate(&proxy, GEMINI_BODY).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["auth"], "bearer agy-tok-2");
        assert_eq!(up.hits(GEN, "bearer agy-tok-1"), 1);
        let st = proxy.account_manager.get_status(true);
        let a1 = st["accounts"].as_array().unwrap().iter().find(|a| a["name"] == "agy-1").unwrap();
        assert!(a1["quota"]["agyGroups"]["gemini"]["blockedUntil"].is_null(), "{a1}");

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn agy_capacity_429_near_the_limit_measures_instead_of_blocking_for_days() {
        let reset = now_ms() + 4 * 24 * 3600 * 1000;
        let reset_iso = chrono::DateTime::<Utc>::from_timestamp_millis(reset)
            .unwrap()
            .to_rfc3339();
        let up = agy_upstream(move |s, _| {
            if s.path == "/v1internal:retrieveUserQuotaSummary" {
                // The real meter: weekly 98.5 % used — near, but below the 99 % threshold.
                return agy_quota_reply(&reset_iso, 0.015);
            }
            if s.path == GEN && s.auth == "bearer agy-tok-1" {
                return agy_429("MODEL_CAPACITY_EXHAUSTED", "2s");
            }
            ok_reply(s)
        })
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let proxy = start_proxy_server(agy_cfg(up.port, 2, tmp.path()), None, false)
            .await
            .unwrap();
        let am = proxy.account_manager.clone();
        let id1 = id_named(&proxy, "agy-1");
        let held_5h_reset = now_ms() + 3_600_000;
        am.update_agy_quota(
            id1,
            teamproxy_core::providers::agy::AgyGroups {
                gemini: teamproxy_core::providers::agy::AgyGroupQuota {
                    five_hour: teamproxy_core::providers::agy::AgyWindow {
                        utilization: Some(0.20),
                        reset: Some(held_5h_reset),
                    },
                    weekly: teamproxy_core::providers::agy::AgyWindow {
                        utilization: Some(0.985),
                        reset: Some(reset),
                    },
                    ..Default::default()
                },
                ..Default::default()
            },
            None,
        );

        let (status, _, body) = agy_generate(&proxy, GEMINI_BODY).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["auth"], "bearer agy-tok-2");
        let gemini = |am: &AccountManager| {
            let st = am.get_status(true);
            st["accounts"].as_array().unwrap().iter().find(|a| a["name"] == "agy-1").unwrap()["quota"]
                ["agyGroups"]["gemini"]
                .clone()
        };
        let blocked = |am: &AccountManager| gemini(am)["blockedUntil"].as_i64();
        assert_eq!(blocked(&am), None, "a single capacity 429 is not a weekly block");
        // The re-read has landed once its 5 h window (reset days away) replaced the held one.
        wait_until("the post-429 quota re-read to land", || {
            gemini(&am)["fiveHour"]["reset"].as_i64() != Some(held_5h_reset)
        })
        .await;
        assert_eq!(up.hits("/v1internal:retrieveUserQuotaSummary", "bearer agy-tok-1"), 1);
        assert!(
            blocked(&am).is_none_or(|b| b < reset),
            "the measured meter below the threshold never blocks until the weekly reset"
        );

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    /// A `retrieveUserQuotaSummary` reply: gemini 5h 20 % used, weekly `remaining` left.
    fn agy_quota_reply(reset_iso: &str, remaining: f64) -> AgyReply {
        AgyReply(
            200,
            json!({ "groups": [{ "displayName": "Gemini", "buckets": [
                { "bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.8, "resetTime": reset_iso },
                { "bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": remaining, "resetTime": reset_iso }
            ] }] })
            .to_string(),
        )
    }

    #[tokio::test]
    async fn agy_429_past_the_failover_budget_waits_on_the_continuity_cooldown_then_succeeds() {
        let up = agy_upstream(|s, nth| {
            if s.path == GEN && nth == 1 {
                return agy_429("RATE_LIMIT_EXCEEDED", "1s");
            }
            ok_reply(s)
        })
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = agy_cfg(up.port, 1, tmp.path());
        cfg.continuity_mode = Some(true);
        cfg.rate_limit_failovers = Some(0);
        cfg.continuity_max_sleep_ms = Some(2_000);
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();

        let started = std::time::Instant::now();
        let (status, _, body) = agy_generate(&proxy, GEMINI_BODY).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(up.hits(GEN, "bearer agy-tok-1"), 2);
        assert!(started.elapsed() >= Duration::from_millis(900), "it waited out the cooldown");

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn agy_inference_fails_over_on_a_pre_response_503_unavailable_or_bodiless_503() {
        let up = agy_upstream(|s, _| match s.auth.as_str() {
            "bearer agy-tok-1" => AgyReply(
                503,
                json!({ "error": { "code": 503, "message": "busy", "status": "UNAVAILABLE" } }).to_string(),
            ),
            "bearer agy-tok-2" => AgyReply(503, String::new()),
            _ => ok_reply(s),
        })
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let proxy = start_proxy_server(agy_cfg(up.port, 3, tmp.path()), None, false)
            .await
            .unwrap();

        let (status, _, body) = agy_generate(&proxy, GEMINI_BODY).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["auth"], "bearer agy-tok-3");
        assert_eq!(up.hits(GEN, "bearer agy-tok-1"), 1);
        assert_eq!(up.hits(GEN, "bearer agy-tok-2"), 1);

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn agy_inference_503_that_is_not_unavailable_is_never_replayed() {
        let up = agy_upstream(|s, _| match s.auth.as_str() {
            "bearer agy-tok-1" => AgyReply(
                503,
                json!({ "error": { "code": 503, "message": "broke", "status": "INTERNAL" } }).to_string(),
            ),
            _ => ok_reply(s),
        })
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let proxy = start_proxy_server(agy_cfg(up.port, 2, tmp.path()), None, false)
            .await
            .unwrap();

        let (status, _, body) = agy_generate(&proxy, GEMINI_BODY).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(up.hits(GEN, "bearer agy-tok-1"), 1);
        assert_eq!(up.hits(GEN, "bearer agy-tok-2"), 0, "a generic 503 is not replayed");

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn agy_inference_fails_over_when_the_connection_was_never_made() {
        // A port nobody listens on: every connect is refused, so nothing was ever sent.
        let port = closed_port();
        let tmp = tempfile::tempdir().unwrap();
        let proxy = start_proxy_server(agy_cfg(port, 2, tmp.path()), None, false)
            .await
            .unwrap();

        let (status, _, body) = agy_generate(&proxy, GEMINI_BODY).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        let msg = body["error"]["message"].as_str().unwrap();
        assert!(!msg.contains("not replayed"), "both accounts were tried: {msg}");
        // Both accounts were dialled (each cooled down after its refused connect).
        assert!(!proxy.account_manager.has_candidate(None, Some("gemini-3-pro")));

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn agy_inference_dropped_after_the_body_was_sent_is_never_replayed() {
        // The stand-in reads the whole request, then hangs up: the upstream may have generated.
        let up = agy_upstream(|s, _| match s.auth.as_str() {
            "bearer agy-tok-1" => AgyReply(0, String::new()),
            _ => ok_reply(s),
        })
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let proxy = start_proxy_server(agy_cfg(up.port, 2, tmp.path()), None, false)
            .await
            .unwrap();

        let (status, _, body) = agy_generate(&proxy, GEMINI_BODY).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert!(body["error"]["message"].as_str().unwrap().contains("not replayed"), "{body}");
        assert_eq!(up.hits(GEN, "bearer agy-tok-1"), 1);
        assert_eq!(up.hits(GEN, "bearer agy-tok-2"), 0, "the second account never saw it");
        assert!(proxy.account_manager.has_candidate(None, Some("gemini-3-pro")), "no cooldown");

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn agy_inference_config_error_neither_fails_over_nor_cools_the_pool_down() {
        let up = agy_upstream(|s, _| ok_reply(s)).await;
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = agy_cfg(up.port, 2, tmp.path());
        cfg.agy_upstream = Some(format!("http://user:pw@127.0.0.1:{}", up.port));
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();

        let (status, _, body) = agy_generate(&proxy, GEMINI_BODY).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert!(proxy.account_manager.has_candidate(None, Some("gemini-3-pro")), "no cooldown");
        assert_eq!(up.seen.lock().unwrap().len(), 0);

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn agy_capped_dead_end_after_another_accounts_quota_429_still_answers_a_short_retry() {
        let up = agy_upstream(|s, _| {
            if s.path == GEN && s.auth == "bearer agy-tok-2" {
                return agy_429("QUOTA_EXHAUSTED", "182348s");
            }
            ok_reply(s)
        })
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = agy_cfg(up.port, 2, tmp.path());
        cfg.overflow_queue_timeout_ms = Some(50);
        for a in &mut cfg.accounts {
            a.max_concurrent = Some(1);
        }
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();
        let am = proxy.account_manager.clone();
        // agy-1 is healthy but its only slot is busy; agy-2's quota state is not known yet.
        let held = am
            .acquire_account(None, HANG_GUARD.as_millis() as u64, None, Some("gemini-3-pro"), None)
            .await
            .expect("agy-1 has a free slot");
        assert_eq!(held.name, "agy-1");

        let (status, retry, body) = agy_generate(&proxy, GEMINI_BODY).await;
        assert_eq!(up.hits(GEN, "bearer agy-tok-2"), 1, "agy-2 answered its quota 429");
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(retry.as_deref(), Some(SHORT_RETRY_SECS.to_string().as_str()));
        assert_eq!(body["error"]["status"], "UNAVAILABLE");

        am.release_account(held.id);
        proxy.shutdown(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn agy_continuity_answers_an_all_auth_error_dead_end_without_waiting() {
        let up = agy_upstream(|s, _| ok_reply(s)).await;
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = agy_cfg(up.port, 2, tmp.path());
        cfg.continuity_mode = Some(true);
        // Long enough that a request which did wait could never pass the bound below.
        let max_wait = Duration::from_secs(30);
        cfg.continuity_max_wait_ms = Some(max_wait.as_millis() as u64);
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();
        for n in ["agy-1", "agy-2"] {
            proxy
                .account_manager
                .mark_authentication_error(id_named(&proxy, n), "auth-revoked");
        }

        let started = std::time::Instant::now();
        let (status, _, body) = agy_generate(&proxy, GEMINI_BODY).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert!(started.elapsed() < max_wait, "no continuity wait");

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn byok_concurrency_slot_is_reserved_before_the_body_is_buffered() {
        use tokio::io::AsyncWriteExt;
        let tmp = tempfile::tempdir().unwrap();
        let byok_path = tmp.path().join("teamproxy-byok.json");
        let master = teamproxy_core::byok::ensure_shared_byok_config(&byok_path).unwrap().api_key;
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.shared_byok_config = Some(byok_path.to_string_lossy().to_string());
        cfg.byok = Some(teamproxy_core::config::ByokConfig {
            max_concurrent: Some(1),
            ..Default::default()
        });
        cfg.proxy.port = 0;
        cfg.proxy.host = Some("127.0.0.1".to_string());
        // A closed loopback port: an admitted request fails upstream (502), never leaves the host.
        cfg.upstream = Some("http://127.0.0.1:9".to_string());
        cfg.active_warmup = Some(false);
        cfg.accounts = (0..4)
            .map(|n| teamproxy_core::config::AccountConfig {
                name: format!("a{n}"),
                account_type: "oauth".to_string(),
                provider: Some("anthropic".to_string()),
                access_token: Some(format!("tok-{n}")),
                ..Default::default()
            })
            .collect();
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();

        // The first BYOK request announces a body it never sends: it holds the only slot.
        let mut slow = tokio::net::TcpStream::connect(proxy.base_url().trim_start_matches("http://"))
            .await
            .unwrap();
        slow.write_all(
            format!(
                "POST /byok/v1/messages HTTP/1.1\r\nhost: 127.0.0.1\r\nx-api-key: {master}\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();

        wait_until("the first BYOK request to hold the slot", || {
            proxy.shared.byok_stats.inflight.load(Ordering::Acquire) == 1
        })
        .await;

        let client = teamproxy_core::tls::build_http_client(Some(HANG_GUARD), false).unwrap();
        let resp = client
            .post(format!("{}/byok/v1/messages", proxy.base_url()))
            .header("x-api-key", master.clone())
            .header("content-type", "application/json")
            .body(r#"{"model":"claude-sonnet-4","messages":[]}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS, "deferred while the first buffers");
        let deferred = resp.text().await.unwrap();
        assert!(deferred.contains("concurrency"), "{deferred}");

        drop(slow);
        proxy.shutdown(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn agy_expired_token_whose_refresh_fails_is_never_sent_upstream() {
        let up = agy_upstream(|s, _| {
            if s.path == "/token" {
                return AgyReply(500, r#"{"error":"backend_error"}"#.to_string());
            }
            ok_reply(s)
        })
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = agy_cfg(up.port, 2, tmp.path());
        cfg.accounts[0].expires_at = Some(now_ms() - 60_000);
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();

        let (status, _, body) = agy_generate(&proxy, GEMINI_BODY).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["auth"], "bearer agy-tok-2");
        assert!(up.hits("/token", "") >= 1, "the refresh was tried");

        assert!(proxy.account_manager.set_enabled("agy-2", false));
        let (status, retry, body) = agy_generate(&proxy, GEMINI_BODY).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(retry.as_deref(), Some(SHORT_RETRY_SECS.to_string().as_str()));
        assert_eq!(up.hits(GEN, "bearer agy-tok-1"), 0, "the expired token never left");
        let st = proxy.account_manager.get_status(true);
        let a1 = st["accounts"].as_array().unwrap().iter().find(|a| a["name"] == "agy-1").unwrap();
        assert_ne!(a1["errorReason"], "auth-revoked", "{a1}");

        proxy.shutdown(Duration::from_secs(2)).await;
    }
}
