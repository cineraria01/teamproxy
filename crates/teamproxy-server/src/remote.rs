//! Remote Tailscale serve verification, `/teamproxy/status` shaping, `/teamproxy/hud`
//! embedded mobile UI, shared account-action helpers, and client-mode local loopback relay.

use anyhow::{anyhow, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use bytes::Bytes;
use chrono::{TimeZone, Utc};
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::ffi::OsStr;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use teamproxy_core::account_manager::threshold_consistent_pct;
use teamproxy_core::byok::{canonical_byok_pathname, constant_time_key_matches, has_unsafe_segments};
use teamproxy_core::config::{
    AccountConfig, PoolKind, RemoteClientConfig, RemoteConfig, TeamProxyConfig,
    DEFAULT_CONTINUITY_MAX_WAIT_MS, DEFAULT_STREAM_IDLE_TIMEOUT_MS,
    DEFAULT_SWITCH_THRESHOLD, DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_MS,
};
use teamproxy_core::config::{redact_log_line, DEFAULT_MAX_REQUEST_BYTES};
use teamproxy_core::tls::{build_http_client_with_timeouts, HttpTimeouts};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use url::Url;

/// Relay response body. Its error type is `io::Error` so an upstream failure mid-stream aborts
/// the client connection (the client sees a truncated chunked body) instead of a clean EOF.
type RelayBoxBody = http_body_util::combinators::BoxBody<Bytes, std::io::Error>;

/// TCP/TLS connect bound for the client-mode relay's upstream connection.
const RELAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Deadlines of the client-mode relay. Connect is bounded separately ([`RELAY_CONNECT_TIMEOUT`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayTimeouts {
    /// Reading the local client's request body.
    pub request_body: Duration,
    /// From sending upstream until the response head arrives. The remote pool may hold a request
    /// before its head for as long as it legitimately waits: the continuity wait for an exhausted
    /// pool (`continuityMaxWaitMs`), then one upstream answer (`upstreamResponseTimeoutMs`), plus
    /// one connect bound for its own upstream connection.
    pub response_headers: Duration,
    /// Longest silence between two response-body chunks (SSE streams run for minutes, but
    /// never go quiet this long).
    pub stream_idle: Duration,
}

impl RelayTimeouts {
    /// The relay deadlines for a config, from the same keys and defaults the server uses
    /// (`continuityMaxWaitMs`, `upstreamResponseTimeoutMs`, `streamIdleTimeoutMs`).
    pub fn from_config(cfg: &TeamProxyConfig) -> Self {
        Self::from_settings(
            cfg.continuity_max_wait_ms,
            cfg.upstream_response_timeout_ms,
            cfg.stream_idle_timeout_ms,
        )
    }

    fn from_settings(
        continuity_max_wait_ms: Option<u64>,
        upstream_response_timeout_ms: Option<u64>,
        stream_idle_timeout_ms: Option<u64>,
    ) -> Self {
        // An unset continuity wait is the default one; `0` turns the wait off. The response and
        // idle bounds treat non-positive values as unset, like the server's `IoLimits`.
        let continuity = continuity_max_wait_ms.unwrap_or(DEFAULT_CONTINUITY_MAX_WAIT_MS);
        let upstream = upstream_response_timeout_ms
            .filter(|&ms| ms > 0)
            .unwrap_or(DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_MS);
        let idle = stream_idle_timeout_ms
            .filter(|&ms| ms > 0)
            .unwrap_or(DEFAULT_STREAM_IDLE_TIMEOUT_MS);
        Self {
            request_body: Duration::from_secs(30),
            response_headers: Duration::from_millis(continuity.saturating_add(upstream))
                .saturating_add(RELAY_CONNECT_TIMEOUT),
            stream_idle: Duration::from_millis(idle),
        }
    }
}

impl Default for RelayTimeouts {
    fn default() -> Self {
        Self::from_settings(None, None, None)
    }
}

/// Largest remote `/teamproxy/status` body the relay buffers to reshape it for a pool status path.
pub const RELAY_STATUS_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Hop-by-hop headers never relayed in either direction (`HOP_BY_HOP` in `src/remote-client.js`).
const RELAY_HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "host",
];

pub const SERVE_HEADERS: &[&str] = &[
    "tailscale-user-login",
    "tailscale-user-name",
    "tailscale-user-profile-pic",
    "tailscale-headers-info",
    "tailscale-app-capabilities",
    "x-forwarded-for",
    "x-forwarded-proto",
    "x-forwarded-host",
];

pub fn new_remote_token() -> String {
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    URL_SAFE_NO_PAD.encode(raw)
}

pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

pub fn is_serve_request(headers: &HeaderMap) -> bool {
    headers.keys().any(|name| {
        let lower = name.as_str();
        SERVE_HEADERS.contains(&lower) || lower.starts_with("tailscale-")
    })
}

pub fn strip_serve_headers(headers: &mut HeaderMap) {
    let keys: Vec<_> = headers
        .keys()
        .filter(|name| {
            let lower = name.as_str();
            SERVE_HEADERS.contains(&lower) || lower.starts_with("tailscale-")
        })
        .cloned()
        .collect();
    for k in keys {
        headers.remove(&k);
    }
}

/// The single value of header `name`: `Ok(None)` when absent, `Err(())` when it repeats or is not
/// visible ASCII (an ambiguous or binary value never passes a security check).
fn single_header_str<'a>(headers: &'a HeaderMap, name: &str) -> std::result::Result<Option<&'a str>, ()> {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    first.to_str().map(Some).map_err(|_| ())
}

pub fn is_loopback_host(host: Option<&str>) -> bool {
    let Some(h) = host else { return false };
    let name = if h.starts_with('[') {
        h.find(']').map(|i| &h[..=i]).unwrap_or(h)
    } else {
        h.split(':').next().unwrap_or(h)
    };
    matches!(
        name.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "[::1]" | "::1"
    )
}

/// Fail-closed browser cross-site check: `true` (block) for a `Sec-Fetch-Site` other than
/// `same-origin`/`none`, an `Origin` whose host:port is not the request `Host`, and for any of
/// those headers repeated or carrying non-ASCII bytes.
pub fn is_cross_site(headers: &HeaderMap) -> bool {
    match single_header_str(headers, "sec-fetch-site") {
        Err(()) => return true,
        Ok(Some(site)) if site != "same-origin" && site != "none" => return true,
        Ok(_) => {}
    }
    let origin = match single_header_str(headers, "origin") {
        Err(()) => return true,
        Ok(None) => return false,
        Ok(Some(origin)) => origin,
    };
    let host = match single_header_str(headers, "host") {
        Err(()) => return true,
        Ok(host) => host.unwrap_or(""),
    };
    let Ok(parsed) = Url::parse(origin) else {
        return true;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return true;
    }
    let origin_host = match parsed.port() {
        Some(p) => format!("{}:{p}", parsed.host_str().unwrap_or("")),
        None => parsed.host_str().unwrap_or("").to_string(),
    };
    !origin_host.eq_ignore_ascii_case(host)
}

/// The credentials a request presents: `[x-api-key, Authorization: Bearer <token>]`. The scheme
/// is matched case-insensitively; a header sent more than once yields `None` for its slot (an
/// ambiguous credential never authenticates).
pub fn presented_keys(headers: &HeaderMap) -> [Option<String>; 2] {
    let api_key = single_header_str(headers, "x-api-key")
        .ok()
        .flatten()
        .filter(|k| !k.is_empty())
        .map(str::to_string);
    let bearer = single_header_str(headers, "authorization")
        .ok()
        .flatten()
        .and_then(teamproxy_core::byok::bearer_credential)
        .map(str::to_string);
    [api_key, bearer]
}

#[derive(Debug, Clone)]
pub enum RemoteVerdict {
    Allow,
    Deny {
        status: u16,
        error_type: &'static str,
        message: &'static str,
    },
}

/// Evaluate a Tailscale serve request against `config.remote`.
pub fn remote_verdict(
    headers: &HeaderMap,
    remote: Option<&RemoteConfig>,
    shell_only: bool,
) -> RemoteVerdict {
    let Some(cfg) = remote.filter(|r| r.enabled) else {
        return RemoteVerdict::Deny {
            status: 403,
            error_type: "permission_error",
            message: "Remote access is off on this proxy.",
        };
    };
    let Some(expected_token) = cfg.token.as_deref().filter(|t| !t.is_empty()) else {
        return RemoteVerdict::Deny {
            status: 403,
            error_type: "permission_error",
            message: "Remote access is off on this proxy.",
        };
    };
    let login = headers
        .get("tailscale-user-login")
        .and_then(|v| v.to_str().ok());
    // Tailscale login names are email-like: the GUI stores them lowercased, Tailscale may send
    // another case, so the case of an ASCII letter never decides access.
    let login_ok = login.is_some_and(|l| {
        cfg.allow_logins
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(l))
    });
    if !login_ok {
        return RemoteVerdict::Deny {
            status: 403,
            error_type: "permission_error",
            message: "This Tailscale login is not allowed.",
        };
    }
    if shell_only {
        return RemoteVerdict::Allow;
    }
    let keys = presented_keys(headers);
    if !keys
        .iter()
        .any(|k| constant_time_key_matches(k.as_deref(), expected_token))
    {
        return RemoteVerdict::Deny {
            status: 401,
            error_type: "authentication_error",
            message: "Invalid remote token",
        };
    }
    RemoteVerdict::Allow
}

// ── Shared priority & account action logic ───────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PriorityEdit {
    Clear,
    Top,
    Value(i64),
}

pub fn parse_priority(raw: &Value) -> Option<PriorityEdit> {
    match raw {
        Value::Null => Some(PriorityEdit::Clear),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.floor() as i64)).map(PriorityEdit::Value),
        Value::String(s) => {
            let trimmed = s.trim();
            match trimmed {
                "auto" | "clear" | "none" | "null" => Some(PriorityEdit::Clear),
                "top" => Some(PriorityEdit::Top),
                "" => None,
                other => other.parse::<i64>().ok().map(PriorityEdit::Value),
            }
        }
        _ => None,
    }
}

pub fn apply_account_action_to_config(
    accounts: &mut [AccountConfig],
    target_idx: usize,
    action: &str,
    priority: Option<&PriorityEdit>,
) {
    match action {
        "enable" => accounts[target_idx].enabled = Some(true),
        "disable" => accounts[target_idx].enabled = Some(false),
        "priority" => match priority {
            Some(PriorityEdit::Clear) => accounts[target_idx].priority = None,
            Some(PriorityEdit::Top) => {
                let min_other = accounts
                    .iter()
                    .enumerate()
                    .filter(|&(i, _)| i != target_idx)
                    .filter_map(|(_, a)| a.priority)
                    .min();
                accounts[target_idx].priority = Some(min_other.map_or(0, |m| m - 1));
            }
            Some(PriorityEdit::Value(v)) => accounts[target_idx].priority = Some(*v),
            None => {}
        },
        _ => {}
    }
}

pub fn tied_with(accounts: &[AccountConfig], target_idx: usize) -> Vec<String> {
    let Some(p) = accounts.get(target_idx).and_then(|a| a.priority) else {
        return Vec::new();
    };
    accounts
        .iter()
        .enumerate()
        .filter(|&(i, a)| i != target_idx && a.priority == Some(p))
        .map(|(_, a)| a.name.clone())
        .collect()
}

// ── `/teamproxy/status` shaping ──────────────────────────────────────────

fn iso_opt(val: Option<&Value>) -> Option<String> {
    let v = val?;
    if let Some(ms) = v.as_i64() {
        if ms > 0 {
            return Utc
                .timestamp_millis_opt(ms)
                .single()
                .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        }
    }
    if let Some(s) = v.as_str() {
        if !s.is_empty() {
            return Some(s.to_string());
        }
    }
    None
}

fn gauge(util: Option<f64>, reset: Option<&Value>, switch_threshold: f64) -> Value {
    match util.filter(|u| u.is_finite()) {
        Some(u) => json!({
            "pct": threshold_consistent_pct(u, switch_threshold),
            "resetsAt": iso_opt(reset),
        }),
        None => Value::Null,
    }
}

pub fn account_state(account: &Value, now_ms: i64) -> &'static str {
    if account.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
        return "off";
    }
    if account.get("status").and_then(|v| v.as_str()) == Some("error") {
        return "error";
    }
    if let Some(until) = account
        .get("rateLimitedUntil")
        .and_then(|v| v.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp_millis())
    {
        if until > now_ms {
            return "wait";
        }
    }
    if let Some(cooling) = account.get("capacityCooling").and_then(|v| v.as_object()) {
        if cooling.values().any(|v| v.as_i64().unwrap_or(0) > now_ms) {
            return "cool";
        }
    }
    if account.get("inflight").and_then(|v| v.as_u64()).unwrap_or(0) > 0 {
        return "busy";
    }
    if account.get("usable").and_then(|v| v.as_bool()) == Some(false) {
        return "limit";
    }
    if let Some(rec) = account.get("capacityRecovered").and_then(|v| v.as_object()) {
        if rec
            .values()
            .any(|v| v.as_i64().is_some_and(|t| now_ms - 600_000 <= t && t <= now_ms))
        {
            return "back";
        }
    }
    "ready"
}

/// The cumulative usage counters only (allow-list), so nothing else an account manager may add
/// to `usage` reaches a remote status; no `usage` in the snapshot reads as `null`.
fn usage_counters(usage: Option<&Value>) -> Value {
    match usage.and_then(|u| u.as_object()) {
        Some(u) => {
            let field = |k: &str| u.get(k).cloned().unwrap_or(Value::Null);
            json!({
                "totalRequests": field("totalRequests"),
                "totalInputTokens": field("totalInputTokens"),
                "totalOutputTokens": field("totalOutputTokens"),
                "lastUsed": field("lastUsed"),
            })
        }
        None => Value::Null,
    }
}

pub fn build_teamproxy_status(
    snapshot: &Value,
    pool: PoolKind,
    version: &str,
    byok_summary: Value,
    host_metrics: Value,
    server_active_requests: u64,
) -> Value {
    let now_ms = teamproxy_core::config::now_ms();
    let switch_threshold = snapshot
        .get("switchThreshold")
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v > 0.0 && *v <= 1.0)
        .unwrap_or(DEFAULT_SWITCH_THRESHOLD);
    let pool_key = pool.pool_key();
    let current = snapshot
        .get("currentAccount")
        .and_then(|v| v.as_str());
    let empty_vec = Vec::new();
    let raw_accounts = snapshot
        .get("accounts")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty_vec);

    let mut account_inflight_sum: u64 = 0;
    let accounts: Vec<Value> = raw_accounts
        .iter()
        .enumerate()
        .map(|(idx, a)| {
            let inflight = a.get("inflight").and_then(|v| v.as_u64()).unwrap_or(0);
            account_inflight_sum = account_inflight_sum.saturating_add(inflight);
            let q = a.get("quota").unwrap_or(&Value::Null);
            let name = a.get("name").and_then(|v| v.as_str());
            let fable = if pool == PoolKind::Anthropic {
                q.get("modelWeekly").and_then(|mw| mw.get("7d_oi"))
            } else {
                None
            };
            let third = if pool == PoolKind::Agy {
                q.get("agyGroups")
                    .and_then(|g| g.get("3p"))
                    .and_then(|g3| {
                        let fh = g3.get("fiveHour");
                        let wk = g3.get("weekly");
                        [fh, wk]
                            .into_iter()
                            .flatten()
                            .filter(|w| w.get("utilization").and_then(|v| v.as_f64()).is_some())
                            .max_by(|x, y| {
                                let ux = x.get("utilization").and_then(|v| v.as_f64()).unwrap_or(0.0);
                                let uy = y.get("utilization").and_then(|v| v.as_f64()).unwrap_or(0.0);
                                ux.partial_cmp(&uy).unwrap_or(std::cmp::Ordering::Equal)
                            })
                    })
            } else {
                None
            };
            let sws = q.get("sessionWindowStated").and_then(|v| v.as_bool());
            let session = if sws == Some(false) {
                Value::Null
            } else {
                gauge(
                    q.get("unified5h").and_then(|v| v.as_f64()),
                    q.get("unified5hReset"),
                    switch_threshold,
                )
            };
            let weekly = if matches!(pool, PoolKind::Grok | PoolKind::Cursor) {
                Value::Null
            } else {
                gauge(
                    q.get("unified7d").and_then(|v| v.as_f64()),
                    q.get("unified7dReset"),
                    switch_threshold,
                )
            };
            json!({
                "n": idx + 1,
                "id": a.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                "name": name,
                "tag": a.get("planType").and_then(|v| v.as_str()),
                "enabled": a.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true),
                "active": current.is_some() && current == name,
                "priority": a.get("priority").cloned().unwrap_or(Value::Null),
                "order": a.get("order").cloned().unwrap_or(Value::Null),
                "rank": a.get("rank").cloned().unwrap_or(Value::Null),
                "state": account_state(a, now_ms),
                "usable": a.get("usable").and_then(|v| v.as_bool()).unwrap_or(true),
                // Concurrency slots as the account manager reports them (`saturated` is its
                // `inflight >= maxConcurrent` verdict), so a remote status can show a full account.
                "inflight": inflight,
                "maxConcurrent": a.get("maxConcurrent").cloned().unwrap_or(Value::Null),
                "saturated": a.get("saturated").and_then(|v| v.as_bool()).unwrap_or(false),
                "session": session,
                "fiveHourWindow": sws,
                "weekly": weekly,
                "fable": fable.map(|f| gauge(f.get("utilization").and_then(|v| v.as_f64()), f.get("reset"), switch_threshold)).unwrap_or(Value::Null),
                "thirdParty": third.map(|t| gauge(t.get("utilization").and_then(|v| v.as_f64()), t.get("reset"), switch_threshold)).unwrap_or(Value::Null),
                "end": if matches!(pool, PoolKind::Anthropic | PoolKind::Codex) {
                    iso_opt(a.get("subscription").and_then(|s| s.get("endsAt")))
                } else {
                    None
                },
                "gatewayPreset": a.get("gatewayPreset").cloned().unwrap_or(Value::Null),
                "baseUrl": a.get("baseUrl").cloned().unwrap_or(Value::Null),
                "defaultModel": a.get("defaultModel").cloned().unwrap_or(Value::Null),
                "routePrefixes": a.get("routePrefixes").cloned().unwrap_or_else(|| json!([])),
                "gatewayCredit": q.get("gatewayCredit").cloned().unwrap_or(Value::Null),
                "stale": a.get("quotaStale").and_then(|v| v.as_bool()).unwrap_or(false),
                // Why an `error`-state account is out (`auth-revoked`, `refresh-failed`, …), so a
                // remote GUI/CLI can show the cause instead of a bare "오류".
                "errorReason": a.get("errorReason").cloned().unwrap_or(Value::Null),
                "usage": usage_counters(a.get("usage")),
            })
        })
        .collect();

    let active_requests = account_inflight_sum.max(server_active_requests);
    json!({
        "pool": pool_key,
        "version": version,
        "accounts": accounts,
        "modelRoutes": snapshot.get("modelRoutes").cloned().unwrap_or_else(|| json!([])),
        "modelFailures": snapshot.get("modelFailures").cloned().unwrap_or_else(|| json!([])),
        "switchThreshold": switch_threshold,
        "manualAccount": snapshot.get("manualAccount").cloned().unwrap_or(Value::Null),
        "byok": byok_summary,
        "host": host_metrics,
        "requests": { "active": active_requests },
        "updatedAt": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    })
}

// ── The Tailscale CLI ────────────────────────────────────────────────────

/// How long one `tailscale` call may take. Each is a request to the Tailscale daemon on this
/// computer, except that `serve` waits for as long as the tailnet still has to approve Serve in
/// a browser.
const TAILSCALE_TIMEOUT: Duration = Duration::from_secs(20);

/// The limit every real [`run_tailscale`] call gets.
pub fn tailscale_limit() -> tokio::time::Sleep {
    tokio::time::sleep(TAILSCALE_TIMEOUT)
}

/// Run `<ts> <args>` — the one way the CLI and the app run `tailscale`. Stdout on success; a spawn
/// failure, a non-zero exit, or a call still running at `limit` ([`tailscale_limit`]) is an error
/// with what it printed: for `serve` that is where to approve it.
pub async fn run_tailscale<A: AsRef<OsStr>>(
    ts: &Path,
    args: &[A],
    limit: impl Future<Output = ()>,
) -> std::result::Result<String, String> {
    let what = args.first().map(|a| a.as_ref().to_string_lossy()).unwrap_or_default();
    let failed = |e: std::io::Error| format!("tailscale 실행 실패({}): {e}", ts.display());
    let mut cmd = tokio::process::Command::new(ts);
    teamproxy_platform::configure_hidden_tokio_command(&mut cmd);
    let mut child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(failed)?;
    let stdout = PipeText::read(child.stdout.take());
    let stderr = PipeText::read(child.stderr.take());
    let status = tokio::select! {
        status = child.wait() => Some(status.map_err(failed)?),
        () = limit => {
            // Stopped and reaped here: nothing of this call is left running behind the error.
            child.kill().await.map_err(failed)?;
            None
        }
    };
    let (stdout, stderr) = tokio::join!(stdout.finish(), stderr.finish());
    if status.is_some_and(|s| s.success()) {
        return Ok(stdout);
    }
    let detail: Vec<&str> = [stderr.trim(), stdout.trim()].into_iter().filter(|s| !s.is_empty()).collect();
    Err(match status {
        Some(status) => format!(
            "tailscale {what} 실패 ({status}, {}): {}",
            ts.display(),
            detail.first().unwrap_or(&"출력 없음")
        ),
        None => format!(
            "tailscale {what} 명령이 {}초 안에 끝나지 않아 중단했습니다. 아래에 승인 주소가 있으면 브라우저에서 승인한 뒤 다시 시도하세요: {}",
            TAILSCALE_TIMEOUT.as_secs(),
            if detail.is_empty() { "출력 없음".to_string() } else { detail.join("\n") }
        ),
    })
}

/// What a child process writes to one pipe, readable even when the pipe never closes.
struct PipeText {
    text: Arc<Mutex<Vec<u8>>>,
    /// The reading task; ended with this value.
    reader: JoinSet<()>,
}

impl PipeText {
    /// How long [`PipeText::finish`] waits for the pipe to close once the process has ended; only
    /// something else that still holds the pipe open can use it up.
    const CLOSE_GRACE: Duration = Duration::from_secs(1);

    fn read(pipe: Option<impl AsyncRead + Unpin + Send + 'static>) -> Self {
        let text = Arc::new(Mutex::new(Vec::new()));
        let mut reader = JoinSet::new();
        if let Some(mut pipe) = pipe {
            let sink = text.clone();
            reader.spawn(async move {
                let mut chunk = [0u8; 4096];
                while let Ok(n @ 1..) = pipe.read(&mut chunk).await {
                    sink.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&chunk[..n]);
                }
            });
        }
        Self { text, reader }
    }

    async fn finish(mut self) -> String {
        let _ = tokio::time::timeout(Self::CLOSE_GRACE, self.reader.join_next()).await;
        let bytes = self.text.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

// ── Remote client HTTP calls & local streaming relay ─────────────────────

pub fn valid_remote_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 4096
        && token.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

pub fn normalize_client_url(raw: &str, pool: PoolKind) -> Result<String> {
    normalize_remote_origin(raw, &pool.default_remote_port().to_string())
}

/// Validate a remote pool address as a bare origin: `https://…`, or plain `http://` only on
/// loopback, with no userinfo, path, query or fragment. `port_hint` only shapes the message.
fn normalize_remote_origin(raw: &str, port_hint: &str) -> Result<String> {
    let port = port_hint;
    let url = Url::parse(raw.trim()).map_err(|_| {
        anyhow!("주소가 아닙니다(https://<기계>.<tailnet>.ts.net:{port} 꼴).")
    })?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(anyhow!("주소에 사용자 이름·비밀번호를 넣지 마세요."));
    }
    let is_loopback = matches!(
        url.host_str(),
        Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
    );
    if url.scheme() != "https" && !(url.scheme() == "http" && is_loopback) {
        return Err(anyhow!("주소는 https:// 여야 합니다(평문 http는 루프백만 허용)."));
    }
    if (url.path() != "/" && !url.path().is_empty()) || url.query().is_some() || url.fragment().is_some()
    {
        return Err(anyhow!("주소에는 경로 없이 오리진만 넣습니다."));
    }
    Ok(url.origin().ascii_serialization())
}

/// Default `remote_call` deadline (`remoteCall` `timeoutMs = 10_000` in `src/remote-client.js`).
pub const REMOTE_CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// `/teamproxy/reload` re-measures every account on the pool, so it gets the longer deadline the
/// JS client passes for it (`timeoutMs: 120_000`).
pub const REMOTE_RELOAD_TIMEOUT: Duration = Duration::from_secs(120);

/// The deadline `remote_call` uses for `path`.
pub fn remote_call_timeout_for(path: &str) -> Duration {
    if path.split('?').next() == Some("/teamproxy/reload") {
        REMOTE_RELOAD_TIMEOUT
    } else {
        REMOTE_CALL_TIMEOUT
    }
}

/// What a `200` of `/teamproxy/reload` says — the one rule of the CLI and the app: the pass ran,
/// but it may have measured only some of its accounts, or none (`measured` / `targets` /
/// `unmeasured`), or have broken off (`error`). `Err` = nothing was measured though there was
/// something to measure; a pool with no account to measure is no failure.
pub fn describe_reload(body: &Value) -> std::result::Result<String, String> {
    let failed = |why: &str| Err(redact_log_line(&format!("사용량 새로고침 실패: {why}")));
    if let Some(error) = body.get("error").filter(|e| !e.is_null()) {
        return failed(&error.as_str().map_or_else(|| error.to_string(), str::to_string));
    }
    let count = |key: &str| body.get(key).and_then(Value::as_u64);
    let (Some(measured), Some(targets)) = (count("measured"), count("targets")) else {
        return failed("서버의 응답을 읽을 수 없습니다.");
    };
    if targets == 0 {
        return Ok("지금 사용량을 잴 수 있는 계정이 없습니다.".to_string());
    }
    let reasons: Vec<String> = body
        .get("unmeasured")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|u| {
            let text = |key: &str| u.get(key).and_then(Value::as_str).unwrap_or("?");
            format!("{}: {}", text("name"), text("reason"))
        })
        .collect();
    let missed = match targets.saturating_sub(measured) {
        0 => String::new(),
        n if reasons.is_empty() => format!(" · 못 잰 계정 {n}개"),
        n => format!(" · 못 잰 계정 {n}개 — {}", reasons.join(", ")),
    };
    if measured == 0 {
        return failed(&format!("{targets}개 계정을 하나도 재지 못했습니다{missed}"));
    }
    Ok(redact_log_line(&format!("사용량·쿼터를 새로고침했습니다 ({measured}/{targets} 계정){missed}")))
}

/// One call to the remote pool surface with the per-path default deadline
/// (see [`remote_call_timeout_for`]).
pub async fn remote_call(
    client_cfg: &RemoteClientConfig,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> Result<Value> {
    remote_call_with_timeout(client_cfg, method, path, body, remote_call_timeout_for(path)).await
}

/// One call to the remote pool surface. Fails with a one-line Korean cause on transport errors,
/// timeouts, non-2xx answers, and 2xx answers whose body is not a JSON object/array.
pub async fn remote_call_with_timeout(
    client_cfg: &RemoteClientConfig,
    method: Method,
    path: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<Value> {
    if !valid_remote_token(&client_cfg.token) {
        return Err(anyhow!("설정의 원격 토큰이 올바르지 않습니다."));
    }
    let http_client = build_http_client_with_timeouts(
        HttpTimeouts {
            connect: Some(timeout.min(REMOTE_CALL_TIMEOUT)),
            read: None,
            total: Some(timeout),
        },
        false,
    )?;
    let url = format!("{}{}", client_cfg.url.trim_end_matches('/'), path);
    let mut req = http_client
        .request(method, &url)
        .header("x-api-key", &client_cfg.token);
    if let Some(b) = body {
        req = req.json(b);
    }
    let resp = req.send().await.map_err(|e| {
        // Only the cause, never the full error text (it could quote request details).
        let cause = if e.is_timeout() {
            format!("{}초 안에 답이 없음", timeout.as_secs_f64())
        } else if e.is_connect() {
            "연결 실패".to_string()
        } else if e.is_redirect() {
            "리디렉션 거부".to_string()
        } else {
            "요청 실패".to_string()
        };
        anyhow!("원격 풀에 못 닿습니다({}): {cause}", client_cfg.url)
    })?;
    let status = resp.status().as_u16();
    let data: Value = match resp.bytes().await {
        Ok(raw) => serde_json::from_slice(&raw).unwrap_or(Value::Null),
        Err(e) if e.is_timeout() => {
            return Err(anyhow!(
                "원격 풀에 못 닿습니다({}): {}초 안에 답이 없음",
                client_cfg.url,
                timeout.as_secs_f64()
            ))
        }
        Err(_) => Value::Null,
    };
    if status == 409 && data.get("error").and_then(|v| v.as_str()) == Some("account_changed") {
        return Err(anyhow!(
            "account_changed: {}번은 지금 {}",
            data.get("n").and_then(|v| v.as_u64()).unwrap_or(0),
            data.get("name").and_then(|v| v.as_str()).unwrap_or("?")
        ));
    }
    if status == 409 && data.get("error").and_then(|v| v.as_str()) == Some("account_unusable") {
        return Err(anyhow!(
            "account_unusable: {} ({})",
            data.get("name").and_then(|v| v.as_str()).unwrap_or("?"),
            data.get("reason").and_then(|v| v.as_str()).unwrap_or("?")
        ));
    }
    if !(200..300).contains(&status) {
        let msg = data
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        return Err(anyhow!("원격 오류 HTTP {status}: {msg}"));
    }
    if !(data.is_object() || data.is_array()) {
        return Err(anyhow!("원격 응답을 읽을 수 없습니다(HTTP {status})."));
    }
    Ok(data)
}

/// Ephemeral loopback relay for client-mode Codex/Agy/Grok runs: listens on `127.0.0.1:0`,
/// strips local auth & hop-by-hop headers, injects `x-api-key: <token>`, and streams responses back.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteRelayHandle {
    pub port: u16,
}

pub async fn start_remote_relay(
    remote_url: String,
    remote_token: String,
) -> Result<(u16, watch::Sender<bool>)> {
    start_remote_relay_on_port(0, remote_url, remote_token).await
}

/// Bind a local streaming HTTP/1.1 relay on `127.0.0.1:<bind_port>` (or ephemeral when `0`)
/// forwarding requests to a remote Tailscale TeamProxy server with `x-api-key` auth.
pub async fn start_remote_relay_on_port(
    bind_port: u16,
    remote_url: String,
    remote_token: String,
) -> Result<(u16, watch::Sender<bool>)> {
    start_remote_relay_with_timeouts(bind_port, remote_url, remote_token, RelayTimeouts::default())
        .await
}

/// [`start_remote_relay_on_port`] with explicit relay deadlines.
pub async fn start_remote_relay_with_timeouts(
    bind_port: u16,
    remote_url: String,
    remote_token: String,
    timeouts: RelayTimeouts,
) -> Result<(u16, watch::Sender<bool>)> {
    let (port, shut_tx, _) = start_remote_relay_tracked(bind_port, remote_url, remote_token, timeouts).await?;
    Ok((port, shut_tx))
}

/// [`start_remote_relay_with_timeouts`] that also returns the number of open client
/// connections (`0` = idle; the binary upgrade watcher drains the relay only then).
pub async fn start_remote_relay_tracked(
    bind_port: u16,
    remote_url: String,
    remote_token: String,
    timeouts: RelayTimeouts,
) -> Result<(u16, watch::Sender<bool>, Arc<AtomicUsize>)> {
    // The relay injects the token into every request, so both are checked before listening:
    // a malformed origin or a token with non-printable bytes must not reach the wire.
    if !valid_remote_token(&remote_token) {
        return Err(anyhow!("설정의 원격 토큰이 올바르지 않습니다."));
    }
    let origin = normalize_remote_origin(&remote_url, "<포트>")?;
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], bind_port))).await?;
    let port = listener.local_addr()?.port();
    let (shut_tx, shut_rx) = watch::channel(false);
    // Clone a receiver template rather than `shut_tx` so dropping the returned sender
    // still terminates both the accept loop and every open connection task.
    let conn_shut_base = shut_rx.clone();
    let target_base = Arc::new(origin);
    let token = Arc::new(remote_token);
    // Connect is bounded here; the response head and body silences by `timeouts` per request.
    let client = Arc::new(build_http_client_with_timeouts(
        HttpTimeouts {
            connect: Some(RELAY_CONNECT_TIMEOUT),
            read: None,
            total: None,
        },
        false,
    )?);
    let open_connections = Arc::new(AtomicUsize::new(0));
    let counter = open_connections.clone();

    tokio::spawn(async move {
        crate::run_accept_loop(
            "remote-relay",
            shut_rx,
            || listener.accept(),
            |(stream, _)| {
                let target_base = target_base.clone();
                let token = token.clone();
                let client = client.clone();
                let mut conn_shut_rx = conn_shut_base.clone();
                counter.fetch_add(1, Ordering::AcqRel);
                let open = OpenConnection(counter.clone());
                tokio::spawn(async move {
                    let _open = open;
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let target_base = target_base.clone();
                        let token = token.clone();
                        let client = client.clone();
                        async move {
                            Ok::<_, hyper::Error>(
                                relay_one(req, &target_base, &token, &client, timeouts).await,
                            )
                        }
                    });
                    let conn = crate::http1_server()
                        .serve_connection(io, svc);
                    tokio::pin!(conn);
                    tokio::select! {
                        _ = &mut conn => {}
                        _ = wait_for_relay_shutdown(&mut conn_shut_rx) => {
                            conn.as_mut().graceful_shutdown();
                            let _ = conn.await;
                        }
                    }
                });
            },
        )
        .await;
    });

    Ok((port, shut_tx, open_connections))
}

async fn wait_for_relay_shutdown(shut_rx: &mut watch::Receiver<bool>) {
    while !*shut_rx.borrow_and_update() {
        if shut_rx.changed().await.is_err() {
            break;
        }
    }
}

/// One open relay connection; dropping it (connection closed or its task cancelled) releases it.
struct OpenConnection(Arc<AtomicUsize>);

impl Drop for OpenConnection {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn relay_full_body(bytes: impl Into<Bytes>) -> RelayBoxBody {
    BodyExt::boxed(Full::new(bytes.into()).map_err(|never: Infallible| match never {}))
}

fn relay_error(status: StatusCode, message: &str) -> Response<RelayBoxBody> {
    let error_type = match status {
        StatusCode::BAD_REQUEST | StatusCode::PAYLOAD_TOO_LARGE | StatusCode::REQUEST_TIMEOUT => {
            "invalid_request_error"
        }
        StatusCode::FORBIDDEN => "permission_error",
        _ => "remote_error",
    };
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(relay_full_body(Bytes::from(
            json!({ "type": "error", "error": { "type": error_type, "message": message } }).to_string(),
        )))
        .unwrap()
}

/// A request target the relay may append to the remote origin: origin-form only (`/path`), never
/// `//host/...` (which would re-point the URL authority), absolute-form, or `*`.
pub fn is_origin_form_target(target: &str) -> bool {
    target.starts_with('/') && !target.starts_with("//")
}

/// Header names listed in `Connection` (dynamic hop-by-hop headers), lowercased.
fn connection_listed_headers(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(http::header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|n| n.trim().to_ascii_lowercase())
        .filter(|n| !n.is_empty())
        .collect()
}

/// Copy `headers` minus hop-by-hop, `Connection`-listed, and the extra `drop` names.
fn relayable_headers<'a>(
    headers: &'a HeaderMap,
    drop: &'a [&'a str],
) -> impl Iterator<Item = (&'a http::HeaderName, &'a http::HeaderValue)> + 'a {
    let listed = connection_listed_headers(headers);
    headers.iter().filter(move |(name, _)| {
        let lower = name.as_str();
        !RELAY_HOP_BY_HOP.contains(&lower)
            && !drop.contains(&lower)
            && !listed.iter().any(|l| l == lower)
    })
}

/// Per-pool local status paths the relay answers from the remote `/teamproxy/status`.
const LOCAL_POOL_STATUS_PATHS: &[&str] = &[
    "/teamclaude/status",
    "/teamcodex/status",
    "/teamagy/status",
    "/teamgrok/status",
    "/teamcursor/status",
    "/teambuild/status",
    "/teamgateway/status",
];

/// First path segments that address the proxy's own control surface (`/teamproxy/*` and the
/// per-pool `/team<pool>/*` aliases the server folds onto `/teamclaude/*`).
const CONTROL_SEGMENTS: &[&str] = &[
    "teamproxy",
    "teamclaude",
    "teamcodex",
    "teamagy",
    "teamgrok",
    "teamcursor",
    "teambuild",
    "teamgateway",
];

fn is_local_pool_status_path(path_and_query: &str) -> bool {
    let path_only = path_and_query.split('?').next().unwrap_or("");
    LOCAL_POOL_STATUS_PATHS.contains(&path_only)
}

/// Why the relay refuses a request target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelayRefusal {
    /// The target is not a URL the relay can build (answer 400).
    Malformed,
    /// The target reaches, or could be re-read as reaching, the control surface (answer 403).
    Forbidden,
}

/// The exact URL the relay sends for `method path_and_query`, and whether the answer is reshaped
/// as a pool status. The relay injects the remote token, so any local caller would otherwise drive
/// the remote pool's control surface.
///
/// The check runs on the URL that is sent, never on a second reading of the raw target:
/// - a target with a `.`/`..` segment, `\`, or an encoded `.`/`/`/`\` (`%2e`, `%2f`, `%5c`) —
///   anything a URL parser or the remote could re-resolve — is refused outright
///   (`teamproxy_core::byok::has_unsafe_segments`, the BYOK path rule);
/// - on the built URL's path, only the read-only `GET /teamproxy/status`, `GET /teamproxy/hud`
///   and `GET /<pool>/status`, spelled exactly, pass on the `/teamproxy/*` / `/team<pool>/*`
///   surface.
fn relay_outbound_url(
    target_base: &str,
    method: &Method,
    path_and_query: &str,
) -> std::result::Result<(Url, bool), RelayRefusal> {
    if has_unsafe_segments(path_and_query) {
        return Err(RelayRefusal::Forbidden);
    }
    let translate_status = *method == Method::GET && is_local_pool_status_path(path_and_query);
    let effective = if translate_status {
        "/teamproxy/status"
    } else {
        path_and_query
    };
    let url = Url::parse(&format!("{target_base}{effective}")).map_err(|_| RelayRefusal::Malformed)?;
    let sent_path = url.path();
    // Decoded and slash-collapsed, so `/%74eamproxy/…` or `//teamproxy/…` still reads as control.
    let decoded = canonical_byok_pathname(sent_path).ok_or(RelayRefusal::Forbidden)?;
    let is_control = decoded
        .split('/')
        .find(|s| !s.is_empty())
        .is_some_and(|first| CONTROL_SEGMENTS.iter().any(|c| c.eq_ignore_ascii_case(first)));
    let allowed = !is_control
        || (*method == Method::GET && matches!(sent_path, "/teamproxy/status" | "/teamproxy/hud"));
    if !allowed {
        return Err(RelayRefusal::Forbidden);
    }
    Ok((url, translate_status))
}

/// Read a response body into memory, at most `limit` bytes, with `idle` as the longest silence.
async fn read_body_capped(
    resp: &mut reqwest::Response,
    limit: usize,
    idle: Duration,
) -> std::result::Result<Bytes, &'static str> {
    let mut buf = bytes::BytesMut::new();
    loop {
        match tokio::time::timeout(idle, resp.chunk()).await {
            Err(_) => return Err("timeout"),
            Ok(Err(_)) => return Err("stream error"),
            Ok(Ok(None)) => return Ok(buf.freeze()),
            Ok(Ok(Some(chunk))) => {
                if buf.len() + chunk.len() > limit {
                    return Err("too large");
                }
                buf.extend_from_slice(&chunk);
            }
        }
    }
}

/// Add `totalCount` / `usableCount` / `currentAccount` to a remote `/teamproxy/status` body (the
/// shape a local `/<pool>/status` caller expects); a non-JSON body passes through.
fn reshape_pool_status(raw_bytes: Bytes) -> Bytes {
    let Ok(mut val) = serde_json::from_slice::<Value>(&raw_bytes) else {
        return raw_bytes;
    };
    if let Some(obj) = val.as_object_mut() {
        let accts = obj
            .get("accounts")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let total = accts.len();
        let usable = accts
            .iter()
            .filter(|a| {
                a.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true)
                    && a.get("usable").and_then(|v| v.as_bool()).unwrap_or(false)
            })
            .count();
        let current = accts
            .iter()
            .find(|a| a.get("active").and_then(|v| v.as_bool()) == Some(true))
            .and_then(|a| a.get("name").and_then(|v| v.as_str()))
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null);
        obj.insert("totalCount".to_string(), json!(total));
        obj.insert("usableCount".to_string(), json!(usable));
        obj.insert("currentAccount".to_string(), current);
    }
    Bytes::from(val.to_string())
}

async fn relay_one(
    req: Request<Incoming>,
    target_base: &str,
    token: &str,
    client: &reqwest::Client,
    timeouts: RelayTimeouts,
) -> Response<RelayBoxBody> {
    let method = req.method().clone();
    // Only origin-form targets are appended to the remote origin; absolute-form (`http://x/…`),
    // `//authority/…` or `*` would let a local caller re-point the request (and the token).
    let raw_target = req.uri().to_string();
    if req.uri().scheme().is_some() || req.uri().authority().is_some() || !is_origin_form_target(&raw_target) {
        return relay_error(
            StatusCode::BAD_REQUEST,
            "Request target must be a path beginning with a single /.",
        );
    }
    // The relay listens on loopback and adds the remote token: a page reaching it through DNS
    // rebinding (foreign `Host`) or a cross-site browser request must not ride that token.
    let host_ok = matches!(single_header_str(req.headers(), "host"), Ok(host) if is_loopback_host(host));
    if !host_ok {
        return relay_error(StatusCode::FORBIDDEN, "Host must be a loopback address.");
    }
    if is_cross_site(req.headers()) {
        return relay_error(StatusCode::FORBIDDEN, "Cross-site requests are refused.");
    }
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    // The URL checked is the URL sent: no later parse can re-resolve it onto another path.
    let (url, translate_status) = match relay_outbound_url(target_base, &method, path_and_query) {
        Ok(out) => out,
        Err(RelayRefusal::Forbidden) => {
            return relay_error(
                StatusCode::FORBIDDEN,
                "Control endpoints are not relayed to the remote pool.",
            )
        }
        Err(RelayRefusal::Malformed) => {
            return relay_error(StatusCode::BAD_REQUEST, "Request target is not a valid path.")
        }
    };
    let mut outbound = client.request(method, url);
    // The client's own credentials are dropped (the remote pool injects its account's), and
    // `accept-encoding` is left to reqwest: it then negotiates only codecs it decodes itself, so
    // the relayed body is always identity (a client-requested `zstd` would otherwise arrive
    // undecoded with its `content-encoding` stripped below).
    for (name, val) in relayable_headers(
        req.headers(),
        &["authorization", "x-api-key", "content-length", "accept-encoding"],
    ) {
        outbound = outbound.header(name, val);
    }
    outbound = outbound.header("x-api-key", token);
    let collected = tokio::time::timeout(
        timeouts.request_body,
        http_body_util::Limited::new(req.into_body(), DEFAULT_MAX_REQUEST_BYTES).collect(),
    )
    .await;
    let body_bytes = match collected {
        Err(_) => {
            return relay_error(
                StatusCode::REQUEST_TIMEOUT,
                &format!(
                    "Request body was not received within {}s.",
                    timeouts.request_body.as_secs_f64()
                ),
            )
        }
        Ok(Ok(b)) => b.to_bytes(),
        Ok(Err(err)) => {
            return if err.is::<http_body_util::LengthLimitError>() {
                relay_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    &format!("Request body exceeds {DEFAULT_MAX_REQUEST_BYTES} bytes."),
                )
            } else {
                relay_error(StatusCode::BAD_REQUEST, "Request body could not be read.")
            };
        }
    };
    if !body_bytes.is_empty() {
        outbound = outbound.body(body_bytes);
    }
    let sent = match tokio::time::timeout(timeouts.response_headers, outbound.send()).await {
        Ok(sent) => sent,
        Err(_) => {
            return relay_error(StatusCode::GATEWAY_TIMEOUT, "원격 풀 연결 오류: timeout");
        }
    };
    match sent {
        Ok(mut resp) => {
            let status = resp.status();
            if translate_status && status.is_success() {
                let raw_bytes =
                    match read_body_capped(&mut resp, RELAY_STATUS_MAX_BYTES, timeouts.stream_idle).await {
                        Ok(b) => b,
                        Err(cause) => {
                            return relay_error(
                                StatusCode::BAD_GATEWAY,
                                &format!("원격 상태 응답 오류: {cause}"),
                            )
                        }
                    };
                return Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(relay_full_body(reshape_pool_status(raw_bytes)))
                    .unwrap();
            }
            let mut builder = Response::builder().status(status);
            // reqwest already decoded the body, so its length/encoding headers no longer apply.
            for (name, val) in relayable_headers(resp.headers(), &["content-length", "content-encoding"]) {
                builder = builder.header(name, val);
            }
            let stream_idle = timeouts.stream_idle;
            let (tx, rx) = mpsc::channel::<std::result::Result<Frame<Bytes>, std::io::Error>>(32);
            tokio::spawn(async move {
                loop {
                    let next = tokio::select! {
                        // The local client went away: stop reading (and drop) the upstream body.
                        _ = tx.closed() => break,
                        next = tokio::time::timeout(stream_idle, resp.chunk()) => next,
                    };
                    let failure = match next {
                        Ok(Ok(Some(chunk))) => {
                            if chunk.is_empty() {
                                continue;
                            }
                            if tx.send(Ok(Frame::data(chunk))).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        Ok(Ok(None)) => break,
                        Err(_) => "idle timeout",
                        Ok(Err(err)) if err.is_timeout() => "timeout",
                        Ok(Err(_)) => "stream error",
                    };
                    // Propagate: hyper aborts the response so the client sees truncation.
                    let _ = tx
                        .send(Err(std::io::Error::other(format!(
                            "remote relay upstream body failed: {failure}"
                        ))))
                        .await;
                    break;
                }
            });
            let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            builder
                .body(BodyExt::boxed(StreamBody::new(stream)))
                .unwrap()
        }
        Err(err) => {
            // Only the cause: reqwest's text could quote request details.
            let cause = if err.is_timeout() {
                "timeout"
            } else if err.is_connect() {
                "connect"
            } else {
                "request"
            };
            relay_error(
                StatusCode::BAD_GATEWAY,
                &format!("원격 풀 연결 오류: {cause}"),
            )
        }
    }
}

/// Embedded lightweight Korean mobile/remote status page (`GET /teamproxy/hud`).
pub const HUD_HTML: &str = r#"<!doctype html>
<html lang="ko"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover">
<meta name="referrer" content="no-referrer">
<title>Teamproxy 상태</title>
<style>
:root{--bg:#f6f7f9;--card:#fff;--fg:#16181d;--dim:#6b7280;--line:#e5e7eb;--ok:#16a34a;--warn:#d97706;--bad:#dc2626;--track:#e5e7eb;--accent:#2563eb}
@media (prefers-color-scheme:dark){:root{--bg:#0f1115;--card:#181b21;--fg:#e8eaed;--dim:#9aa0a6;--line:#2a2e36;--track:#2a2e36;--accent:#60a5fa}}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--fg);font:15px/1.4 -apple-system,system-ui,sans-serif;padding:16px;padding-bottom:calc(16px + env(safe-area-inset-bottom))}
header{display:flex;justify-content:space-between;align-items:baseline;gap:8px;flex-wrap:wrap}h1{font-size:18px;margin:0}
.dim{color:var(--dim);font-size:13px}.card{background:var(--card);border:1px solid var(--line);border-radius:12px;padding:12px;margin-top:12px}
.row{display:flex;justify-content:space-between;gap:8px;align-items:center}.name{font-weight:600;overflow-wrap:anywhere}
.badge{font-size:12px;padding:2px 8px;border-radius:999px;border:1px solid var(--line);color:var(--dim)}.badge.on{color:var(--accent);border-color:var(--accent)}
.g{display:grid;grid-template-columns:44px 1fr auto;gap:6px;align-items:center;margin-top:6px;font-size:13px}
.bar{height:10px;background:var(--track);border-radius:5px;overflow:hidden}.bar i{display:block;height:100%}
.btns{display:flex;gap:8px;flex-wrap:wrap;margin-top:10px}button{font:inherit;font-size:14px;padding:8px 12px;border-radius:8px;border:1px solid var(--line);background:var(--bg);color:var(--fg);min-height:40px}
button.primary{background:var(--accent);color:#fff;border-color:var(--accent)}input{font:inherit;width:100%;padding:10px;border-radius:8px;border:1px solid var(--line);background:var(--bg);color:var(--fg);margin:8px 0}
#msg{min-height:20px;margin-top:8px}.err{color:var(--bad)}
</style></head><body>
<header><h1 id="title">Teamproxy</h1><span class="dim" id="meta"></span></header>
<div id="login" class="card" hidden><div>원격 토큰을 넣으세요. 프록시가 도는 PC에서 <code id="cmd">teamclaude remote token</code>으로 봅니다. 이 브라우저에만 저장됩니다.</div>
<input id="token" type="password" autocomplete="off" placeholder="원격 토큰"><button class="primary" id="save">저장</button></div>
<div id="tools" class="btns" hidden><button id="reload">사용량 다시 불러오기</button><button id="forget">토큰 지우기</button></div>
<div id="msg" class="dim"></div><main id="list"></main>
<script>
(function(){
var KEY='teamproxy-token';
function token(){try{return localStorage.getItem(KEY)||''}catch(e){return''}}
function setToken(v){try{v?localStorage.setItem(KEY,v):localStorage.removeItem(KEY)}catch(e){}}
function $(id){return document.getElementById(id)}
function el(tag,cls,text){var e=document.createElement(tag);if(cls)e.className=cls;if(text!=null)e.textContent=text;return e}
function msg(t,bad){$('msg').textContent=t||'';$('msg').className=bad?'err':'dim'}
function left(at){if(!at)return'';var s=(Date.parse(at)-Date.now())/1000;if(!(s>0))return'곧';var m=Math.floor(s/60),d=Math.floor(m/1440),h=Math.floor(m%1440/60);return d?d+'일 '+h+'시간':h?h+'시간 '+m%60+'분':Math.max(1,m)+'분'}
function gauge(label,g){var w=el('div','g');w.appendChild(el('span','dim',label));var b=el('div','bar'),f=el('i');if(g){f.style.width=g.pct+'%';f.style.background=g.pct<70?'var(--ok)':g.pct<90?'var(--warn)':'var(--bad)'}b.appendChild(f);w.appendChild(b);w.appendChild(el('span','dim',g?g.pct+'% '+left(g.resetsAt):'-'));return w}
var STATE={ready:'대기',busy:'사용 중',off:'꺼짐',error:'오류',wait:'한도 대기',cool:'식는 중',limit:'한도',back:'복구됨'};
var UNUSABLE={disabled:'꺼진 계정(먼저 켜세요)',error:'오류 상태',throttled:'잠시 막힘',cooling:'모델 용량 대기 중',limit:'한도(방금 다시 쟀음)',removed:'풀에 없음'};
function hasSession(d,a){return d.pool!=='claude'||a.fiveHourWindow===true}
function byOrder(x,y){return (x.order==null?1e9:x.order)-(y.order==null?1e9:y.order)||x.n-y.n}
function call(method,path,body){var h={'x-api-key':token()};if(body)h['content-type']='application/json';return fetch(path,{method:method,headers:h,body:body?JSON.stringify(body):undefined,cache:'no-store'})}
function needLogin(){$('login').hidden=false;$('tools').hidden=true;$('list').textContent=''}
function act(path,body,done){msg('보내는 중…');call('POST',path,body).then(function(r){return r.json().catch(function(){return{}}).then(function(j){if(r.status===401){needLogin();msg('토큰이 맞지 않습니다.',true);return}if(r.status===409&&j.error==='account_changed'){msg('계정 목록이 바뀌었습니다('+j.n+'번은 지금 '+j.name+') — 다시 고르세요.',true);load();return}if(r.status===409&&j.error==='account_unusable'){msg(j.name+': 지금 쓸 수 없습니다 — '+(UNUSABLE[j.reason]||j.reason),true);load();return}if(!r.ok){msg((j.error&&j.error.message)||('실패: HTTP '+r.status),true);return}msg(done);load()})}).catch(function(){msg('연결 실패',true)})}
function render(d){$('title').textContent='Teamproxy · '+d.pool;$('meta').textContent='요청 '+d.requests.active+'개 · '+new Date(d.updatedAt).toLocaleTimeString('ko-KR')+(d.version?' · '+d.version:'');$('cmd').textContent='team'+d.pool+' remote token';var list=$('list');list.textContent='';
if(!d.accounts.length){list.appendChild(el('div','card','계정이 없습니다.'))}
d.accounts.slice().sort(byOrder).forEach(function(a){var manual=!!d.manualAccount&&d.manualAccount.name===a.name;var c=el('div','card'),top=el('div','row');top.appendChild(el('span','name',a.n+'. '+(a.name||'-')+(a.tag?' · '+a.tag:'')));var s=el('span','badge'+(a.active?' on':''),(a.active?'선택 · ':'')+(manual?'수동 · ':'')+(STATE[a.state]||a.state)+(a.rank!=null?' · 순번 #'+a.rank:''));top.appendChild(s);c.appendChild(top);
if(hasSession(d,a))c.appendChild(gauge(d.pool==='grok'?'RL':d.pool==='cursor'?'사용':'5h',a.session));if(d.pool!=='grok'&&d.pool!=='cursor')c.appendChild(gauge('7d',a.weekly));if(d.pool==='claude')c.appendChild(gauge('Fable',a.fable));if(d.pool==='agy')c.appendChild(gauge('3p',a.thirdParty));
if(a.end)c.appendChild(el('div','dim','구독 끝 '+new Date(a.end).toLocaleDateString('ko-KR')));if(a.stale)c.appendChild(el('div','dim','오래된 값 — 다시 재는 중'));
var b=el('div','btns'),t=el('button',null,a.enabled?'끄기':'켜기');t.onclick=function(){act('/teamproxy/accounts/'+a.n+'/'+(a.enabled?'disable':'enable'),{name:a.name},a.name+(a.enabled?' 끔':' 켬'))};b.appendChild(t);
var p=manual?el('button',null,'자동으로'):el('button',null,'이 계정 쓰기');p.onclick=manual?function(){act('/teamproxy/use/auto',null,'자동 순서로 돌아갔습니다.')}:function(){act('/teamproxy/accounts/'+a.n+'/use',{name:a.name},a.name+' 사용 — 순서는 그대로')};b.appendChild(p);c.appendChild(b);list.appendChild(c)})}
function load(){if(!token()){needLogin();return}call('GET','/teamproxy/status').then(function(r){if(r.status===401){needLogin();msg('토큰이 맞지 않습니다.',true);return}if(!r.ok){msg('상태를 못 읽었습니다: HTTP '+r.status,true);return}return r.json().then(function(d){$('login').hidden=true;$('tools').hidden=false;render(d)})}).catch(function(){msg('연결 실패',true)})}
$('save').onclick=function(){setToken($('token').value.trim());$('token').value='';msg('');load()};
$('forget').onclick=function(){setToken('');needLogin();msg('토큰을 지웠습니다.')};
$('reload').onclick=function(){act('/teamproxy/reload',null,'다시 불러왔습니다.')};
load();setInterval(function(){if(!document.hidden)load()},10000);
document.addEventListener('visibilitychange',function(){if(!document.hidden)load()});
})();
</script></body></html>"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use teamproxy_testkit::{raw_http, within};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    const TOKEN: &str = "remote-relay-token-0123456789";

    fn hm(pairs: &[(&str, &[u8])]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(
                http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                http::HeaderValue::from_bytes(v).unwrap(),
            );
        }
        h
    }

    /// Not a test of its own: the `tailscale` of the test below, see [`teamproxy_testkit::StandIn`].
    #[test]
    fn stand_in_tailscale_serve_waiting_for_approval() {
        teamproxy_testkit::StandIn::print_and_wait(
            "Serve is not enabled on your tailnet.\nTo enable, visit:\n\n\thttps://login.tailscale.com/f/serve?node=nABC",
        );
    }

    /// `tailscale serve` can wait for an approval nobody was asked for: the call ends at its
    /// limit, the process is gone, and what it printed (the approval address) is in the error.
    #[tokio::test]
    async fn a_tailscale_call_that_never_ends_is_stopped_and_shows_its_output() {
        let serve = teamproxy_testkit::StandIn::new("remote::tests::stand_in_tailscale_serve_waiting_for_approval");
        let err = run_tailscale(&serve.program, &serve.args, serve.has_printed()).await.unwrap_err();
        assert!(err.contains("https://login.tailscale.com/f/serve?node=nABC"), "{err}");
        let shown = teamproxy_core::config::redact_log_line(&err);
        assert!(shown.contains("https://login.tailscale.com/f/serve?node=nABC"), "{shown}");
        assert!(!teamproxy_platform::is_process_alive(serve.pid()), "left running: {err}");
    }

    /// The page follows the server's 5h answer: a Claude card without a live window gets no 5h
    /// gauge, and nothing else on the page draws that gauge.
    #[test]
    fn hud_page_draws_the_session_gauge_only_through_the_five_hour_window_check() {
        assert!(HUD_HTML.contains(
            "function hasSession(d,a){return d.pool!=='claude'||a.fiveHourWindow===true}"
        ));
        assert!(HUD_HTML.contains("if(hasSession(d,a))c.appendChild(gauge(d.pool==='grok'?"));
        assert_eq!(HUD_HTML.matches("'5h'").count(), 1);
        assert_eq!(HUD_HTML.matches("a.session").count(), 1, "one gauge draws the session");
    }

    #[test]
    fn is_cross_site_fails_closed_on_repeated_non_ascii_and_foreign_values() {
        // Allowed: no browser headers, same-origin fetch, matching Origin (host case-insensitive).
        assert!(!is_cross_site(&hm(&[])));
        assert!(!is_cross_site(&hm(&[("sec-fetch-site", b"same-origin")])));
        assert!(!is_cross_site(&hm(&[("sec-fetch-site", b"none")])));
        assert!(!is_cross_site(&hm(&[
            ("host", b"LocalHost:3456"),
            ("origin", b"http://localhost:3456"),
        ])));
        // Blocked: cross-site fetch, a foreign/`null`/non-http Origin, no Host to compare.
        assert!(is_cross_site(&hm(&[("sec-fetch-site", b"cross-site")])));
        assert!(is_cross_site(&hm(&[("sec-fetch-site", b"same-site")])));
        assert!(is_cross_site(&hm(&[("host", b"127.0.0.1:3456"), ("origin", b"https://evil.example")])));
        assert!(is_cross_site(&hm(&[("host", b"127.0.0.1:3456"), ("origin", b"null")])));
        assert!(is_cross_site(&hm(&[("host", b"127.0.0.1:3456"), ("origin", b"file://127.0.0.1:3456")])));
        assert!(is_cross_site(&hm(&[("origin", b"http://127.0.0.1:3456")])));
        // Repeated values: the second one used to be ignored.
        assert!(is_cross_site(&hm(&[
            ("sec-fetch-site", b"same-origin"),
            ("sec-fetch-site", b"cross-site"),
        ])));
        assert!(is_cross_site(&hm(&[
            ("host", b"127.0.0.1:3456"),
            ("origin", b"http://127.0.0.1:3456"),
            ("origin", b"https://evil.example"),
        ])));
        assert!(is_cross_site(&hm(&[
            ("host", b"127.0.0.1:3456"),
            ("host", b"evil.example"),
            ("origin", b"http://127.0.0.1:3456"),
        ])));
        // Non-ASCII bytes used to make the header "absent" and pass.
        assert!(is_cross_site(&hm(&[("sec-fetch-site", b"cross-site\xff")])));
        assert!(is_cross_site(&hm(&[("host", b"127.0.0.1:3456"), ("origin", b"http://\xc3\xa9vil")])));
    }

    #[test]
    fn remote_verdict_matches_allowed_logins_ignoring_ascii_case() {
        let cfg = RemoteConfig {
            enabled: true,
            token: Some(TOKEN.to_string()),
            port: None,
            allow_logins: vec!["alice@example.com".to_string()],
            extra: Default::default(),
        };
        let bearer = format!("Bearer {TOKEN}");
        for login in ["alice@example.com", "Alice@Example.COM", "ALICE@EXAMPLE.COM"] {
            let h = hm(&[
                ("tailscale-user-login", login.as_bytes()),
                ("authorization", bearer.as_bytes()),
            ]);
            assert!(
                matches!(remote_verdict(&h, Some(&cfg), false), RemoteVerdict::Allow),
                "{login} must be allowed"
            );
            assert!(matches!(remote_verdict(&h, Some(&cfg), true), RemoteVerdict::Allow));
        }
        // An uppercase stored entry (older config) matches a lowercase login as well.
        let upper = RemoteConfig {
            allow_logins: vec!["Alice@Example.com".to_string()],
            ..cfg.clone()
        };
        let h = hm(&[("tailscale-user-login", b"alice@example.com")]);
        assert!(matches!(remote_verdict(&h, Some(&upper), true), RemoteVerdict::Allow));
        // Another login is still refused.
        for login in ["mallory@example.com", "alice@example.com.evil", ""] {
            let h = hm(&[
                ("tailscale-user-login", login.as_bytes()),
                ("authorization", bearer.as_bytes()),
            ]);
            assert!(
                matches!(
                    remote_verdict(&h, Some(&cfg), false),
                    RemoteVerdict::Deny { status: 403, .. }
                ),
                "{login:?} must be refused"
            );
        }
    }

    #[test]
    fn presented_keys_bearer_scheme_is_case_insensitive_and_repeats_are_refused() {
        for auth in ["Bearer tok-1", "bearer tok-1", "BEARER   tok-1  ", "BeArEr\ttok-1"] {
            let h = hm(&[("authorization", auth.as_bytes())]);
            assert_eq!(presented_keys(&h), [None, Some("tok-1".to_string())], "{auth}");
        }
        assert_eq!(presented_keys(&hm(&[("authorization", b"Basic dXNlcjpwdw==")]))[1], None);
        assert_eq!(presented_keys(&hm(&[("authorization", b"Bearer")]))[1], None);
        assert_eq!(presented_keys(&hm(&[("authorization", b"Bearer ")]))[1], None);
        assert_eq!(
            presented_keys(&hm(&[("x-api-key", b"k-1"), ("authorization", b"bearer b-1")])),
            [Some("k-1".to_string()), Some("b-1".to_string())]
        );
        // A repeated credential header is ambiguous: its slot is empty.
        assert_eq!(
            presented_keys(&hm(&[("authorization", b"Bearer a"), ("authorization", b"Bearer b")]))[1],
            None
        );
        assert_eq!(presented_keys(&hm(&[("x-api-key", b"a"), ("x-api-key", b"b")]))[0], None);
        assert_eq!(presented_keys(&hm(&[("x-api-key", b"\xffbin")]))[0], None);
    }

    /// The audit's bypass shapes (atpssco-9u7awp H1): `%2f` + `..` that a decoding check reads as
    /// a plain path while the URL parser resolves only the raw `..` onto the control surface.
    const ENCODED_SLASH_DOT_DOT_BYPASSES: &[(Method, &str)] = &[
        (Method::POST, "/teamproxy/a%2f..%2f..%2f..%2fv1/../reload"),
        (Method::POST, "/teamproxy/accounts/1/a%2f..%2f..%2f..%2f..%2fv1/../use"),
        (Method::GET, "/teamproxy/byok/x%2f..%2f..%2f..%2fv1/../status"),
        (Method::POST, "/teamclaude/x%2f..%2f..%2fv1/../reload"),
    ];

    fn sent(method: &Method, path: &str) -> std::result::Result<(String, bool), RelayRefusal> {
        relay_outbound_url("https://h.ts.net:8456", method, path).map(|(url, t)| (url.to_string(), t))
    }

    #[test]
    fn relay_target_allows_only_exact_read_only_status_paths_on_the_control_surface() {
        for (path, expect) in [
            ("/teamproxy/status", "/teamproxy/status"),
            ("/teamproxy/status?x=1", "/teamproxy/status?x=1"),
            ("/teamproxy/hud", "/teamproxy/hud"),
            ("/teamclaude/status", "/teamproxy/status"),
            ("/teamcodex/status", "/teamproxy/status"),
            ("/teamagy/status", "/teamproxy/status"),
            ("/teamgrok/status", "/teamproxy/status"),
            ("/teambuild/status", "/teamproxy/status"),
            ("/teamcursor/status", "/teamproxy/status"),
            ("/teamgateway/status", "/teamproxy/status"),
            // Not the control surface: inference and BYOK traffic.
            ("/v1/messages?beta=true", "/v1/messages?beta=true"),
            ("/byok/v1/models", "/byok/v1/models"),
            ("/v1internal:streamGenerateContent?alt=sse", "/v1internal:streamGenerateContent?alt=sse"),
            ("/backend-api/codex/responses", "/backend-api/codex/responses"),
            ("/", "/"),
        ] {
            let (url, _) = sent(&Method::GET, path).unwrap_or_else(|e| panic!("GET {path}: {e:?}"));
            assert_eq!(url, format!("https://h.ts.net:8456{expect}"), "GET {path}");
        }
        assert!(sent(&Method::GET, "/teamgrok/status").unwrap().1, "reshaped as pool status");
        assert!(!sent(&Method::GET, "/teamproxy/status").unwrap().1);
        assert!(sent(&Method::POST, "/v1/messages").is_ok());
        for (method, path) in ENCODED_SLASH_DOT_DOT_BYPASSES {
            assert_eq!(sent(method, path), Err(RelayRefusal::Forbidden), "{method} {path}");
        }
        for (method, path) in [
            // Any encoded separator / dot, or a dot segment, is refused even off the control surface.
            (Method::POST, "/v1/a%2fb"),
            (Method::POST, "/v1/a%2Fb"),
            (Method::POST, "/v1/a%5cb"),
            (Method::POST, "/v1/%2e/messages"),
            (Method::POST, "/v1/./messages"),
            (Method::POST, "/v1/x/../messages"),
            (Method::POST, "/v1\\messages"),
            (Method::POST, "/teamproxy/status"),
            (Method::HEAD, "/teamproxy/status"),
            (Method::POST, "/teamclaude/status"),
            (Method::GET, "/teamproxy/byok/status"),
            (Method::GET, "/teamproxy/byok/shared/status"),
            (Method::POST, "/teamproxy/byok/shared/rotate"),
            (Method::POST, "/teamproxy/accounts/1/use"),
            (Method::POST, "/teamproxy/reload"),
            (Method::POST, "/teamproxy/use/auto"),
            (Method::POST, "/teamclaude/reload"),
            (Method::POST, "/teamclaude/accounts/sync"),
            (Method::POST, "/teamcodex/rotate"),
            (Method::GET, "/teamproxy"),
            (Method::GET, "/teamproxy/"),
            // Spelling tricks a lenient router could fold back onto the control surface.
            (Method::GET, "/TeamProxy/status"),
            (Method::GET, "/TEAMPROXY/byok/status"),
            (Method::GET, "/%74eamproxy/byok/status"),
            (Method::GET, "/%2574eamproxy/byok/status"),
            (Method::GET, "/teamproxy%2fbyok%2fstatus"),
            (Method::GET, "/v1/../teamproxy/reload"),
            (Method::GET, "/v1/%2e%2e/teamproxy/reload"),
            (Method::GET, "/./teamproxy/byok/status"),
            (Method::GET, "/teamproxy/status/../byok/status"),
            (Method::GET, "/teamproxy;x=1/byok/status"),
            (Method::GET, "/teamproxy\\byok\\status"),
            (Method::GET, "/teamproxy//status"),
            (Method::GET, "/teamproxy/status/"),
            // Layered encodings are refused outright.
            (Method::GET, "/%2525252574eamproxy/status"),
        ] {
            assert_eq!(sent(&method, path), Err(RelayRefusal::Forbidden), "{method} {path}");
        }
    }

    struct Upstream {
        base: String,
        heads: Arc<Mutex<Vec<String>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Upstream {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    /// Loopback upstream that records each request head and answers with `response` (or, when
    /// `answers` is false, never answers), then holds the connection open until the relay closes
    /// it. No external traffic; aborted on drop.
    async fn upstream(response: Vec<u8>, answers: bool) -> Upstream {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let heads = Arc::new(Mutex::new(Vec::new()));
        let seen = heads.clone();
        let response = Arc::new(response);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen = seen.clone();
                let response = response.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    seen.lock().unwrap().push(String::from_utf8_lossy(&buf).to_string());
                    if !answers {
                        return std::future::pending().await;
                    }
                    let _ = stream.write_all(&response).await;
                    let _ = stream.flush().await;
                    // A stalled chunked body stays stalled while the connection is held.
                    while matches!(stream.read(&mut chunk).await, Ok(n) if n > 0) {}
                });
            }
        });
        Upstream { base, heads, task }
    }

    async fn relay(base: &str, timeouts: RelayTimeouts) -> (u16, watch::Sender<bool>) {
        start_remote_relay_with_timeouts(0, base.to_string(), TOKEN.to_string(), timeouts)
            .await
            .unwrap()
    }

    const OK_JSON: &[u8] =
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";

    #[tokio::test]
    async fn relay_refuses_foreign_host_cross_site_and_control_paths_before_upstream() {
        let up = upstream(OK_JSON.to_vec(), true).await;
        let (port, shut) = relay(&up.base, RelayTimeouts::default()).await;
        for request in [
            // DNS rebinding: a page on evil.example resolved to 127.0.0.1.
            "GET /v1/models HTTP/1.1\r\nHost: evil.example:3456\r\nConnection: close\r\n\r\n".to_string(),
            "GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n"
                .to_string(),
            "GET /v1/models HTTP/1.0\r\n\r\n".to_string(),
            // Cross-site browser requests with a loopback Host.
            format!("POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
            format!("GET /teamproxy/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Site: cross-site\r\nConnection: close\r\n\r\n"),
            // Control-surface writes and secret reads.
            format!("POST /teamproxy/accounts/1/use HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
            format!("GET /teamproxy/byok/shared/status HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"),
            format!("POST /teamclaude/reload HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
            format!("GET /%74eamproxy/byok/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
            format!("GET /v1/../teamproxy/reload HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        ] {
            let resp = raw_http(port, request.as_bytes()).await;
            assert!(resp.starts_with("HTTP/1.1 403") || resp.starts_with("HTTP/1.0 403"), "{request:?} -> {resp}");
            assert!(resp.contains("permission_error"), "{resp}");
        }
        assert!(up.heads.lock().unwrap().is_empty(), "upstream was contacted");

        // Allowed: read-only status on a loopback Host, and plain inference paths.
        for (path, host) in [
            ("/teamproxy/status", format!("127.0.0.1:{port}")),
            ("/teamproxy/hud", format!("localhost:{port}")),
            ("/teamcodex/status", format!("[::1]:{port}")),
            ("/v1/models", format!("127.0.0.1:{port}")),
        ] {
            let resp = raw_http(
                port,
                format!(
                    "GET {path} HTTP/1.1\r\nHost: {host}\r\nSec-Fetch-Site: same-origin\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await;
            assert!(resp.starts_with("HTTP/1.1 200"), "{path}: {resp}");
        }
        let heads = up.heads.lock().unwrap().clone();
        assert_eq!(heads.len(), 4, "{heads:?}");
        assert!(heads[2].starts_with("GET /teamproxy/status "), "{}", heads[2]);
        let _ = shut.send(true);
    }

    #[tokio::test]
    async fn relay_refuses_encoded_slash_dot_dot_control_bypasses_before_upstream() {
        let up = upstream(OK_JSON.to_vec(), true).await;
        let (port, shut) = relay(&up.base, RelayTimeouts::default()).await;
        for (method, path) in ENCODED_SLASH_DOT_DOT_BYPASSES {
            let resp = raw_http(
                port,
                format!(
                    "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await;
            assert!(resp.starts_with("HTTP/1.1 403"), "{method} {path} -> {resp}");
            assert!(resp.contains("permission_error"), "{resp}");
        }
        assert!(up.heads.lock().unwrap().is_empty(), "a bypass reached the remote pool");
        let _ = shut.send(true);
    }

    #[test]
    fn relay_header_bound_covers_the_remote_continuity_wait() {
        // Defaults: the remote may wait 15 min for an exhausted pool before its head, then one
        // upstream answer — the relay must not cut that off at 5 min.
        let d = RelayTimeouts::default();
        assert!(d.response_headers >= Duration::from_millis(DEFAULT_CONTINUITY_MAX_WAIT_MS));
        assert!(d.response_headers >= Duration::from_secs(15 * 60));
        assert_eq!(
            d.response_headers,
            Duration::from_millis(DEFAULT_CONTINUITY_MAX_WAIT_MS + DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_MS)
                + RELAY_CONNECT_TIMEOUT
        );
        assert_eq!(d.request_body, Duration::from_secs(30));
        assert_eq!(d.stream_idle, Duration::from_secs(300));

        // The same config keys the server reads move the bound.
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        cfg.continuity_max_wait_ms = Some(60_000);
        cfg.upstream_response_timeout_ms = Some(600_000);
        cfg.stream_idle_timeout_ms = Some(120_000);
        let t = RelayTimeouts::from_config(&cfg);
        assert_eq!(t.response_headers, Duration::from_millis(660_000) + RELAY_CONNECT_TIMEOUT);
        assert_eq!(t.stream_idle, Duration::from_millis(120_000));
        // Continuity off: one upstream answer (+ connect); non-positive response bound = default.
        cfg.continuity_max_wait_ms = Some(0);
        cfg.upstream_response_timeout_ms = Some(0);
        assert_eq!(
            RelayTimeouts::from_config(&cfg).response_headers,
            Duration::from_millis(DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_MS) + RELAY_CONNECT_TIMEOUT
        );
    }

    #[tokio::test]
    async fn relay_times_out_waiting_for_the_response_head() {
        // The upstream never answers: only the relay's own head deadline can end the request.
        let up = upstream(OK_JSON.to_vec(), false).await;
        let timeouts = RelayTimeouts {
            response_headers: Duration::from_millis(200),
            ..RelayTimeouts::default()
        };
        let (port, shut) = relay(&up.base, timeouts).await;
        let resp = raw_http(
            port,
            format!("GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 504"), "{resp}");
        let _ = shut.send(true);
    }

    #[tokio::test]
    async fn relay_times_out_a_silent_request_body() {
        let up = upstream(OK_JSON.to_vec(), true).await;
        let timeouts = RelayTimeouts {
            request_body: Duration::from_millis(200),
            ..RelayTimeouts::default()
        };
        let (port, shut) = relay(&up.base, timeouts).await;
        // Announces 10 bytes, sends 2, then goes quiet.
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(
                format!("POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 10\r\n\r\n{{}}")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut out = vec![0u8; 1024];
        let n = within("the relay's answer", stream.read(&mut out)).await.unwrap();
        let resp = String::from_utf8_lossy(&out[..n]).to_string();
        assert!(resp.starts_with("HTTP/1.1 408"), "{resp}");
        assert!(up.heads.lock().unwrap().is_empty());
        let _ = shut.send(true);
    }

    #[tokio::test]
    async fn relay_truncates_a_stream_that_goes_idle() {
        // One chunk, then silence: the mock holds the connection open until the relay closes it,
        // so only the relay's idle deadline can end the stream.
        let up = upstream(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nhello\n\r\n"
                .to_vec(),
            true,
        )
        .await;
        let timeouts = RelayTimeouts {
            stream_idle: Duration::from_millis(300),
            ..RelayTimeouts::default()
        };
        let (port, shut) = relay(&up.base, timeouts).await;
        let resp = raw_http(
            port,
            format!("GET /v1/stream HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(resp.contains("hello"), "{resp}");
        // No terminating chunk: the client sees truncation.
        assert!(!resp.contains("\r\n0\r\n\r\n"), "{resp}");
        let _ = shut.send(true);
    }

    #[tokio::test]
    async fn relay_reshapes_pool_status_and_caps_its_size() {
        let body = br#"{"accounts":[{"name":"a","active":true,"usable":true},{"name":"b","usable":false}]}"#;
        let mut ok = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        ok.extend_from_slice(body);
        let up = upstream(ok, true).await;
        let (port, shut) = relay(&up.base, RelayTimeouts::default()).await;
        let resp = raw_http(
            port,
            format!("GET /teamclaude/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        let json_start = resp.find("\r\n\r\n").unwrap() + 4;
        let val: Value = serde_json::from_str(&resp[json_start..]).unwrap();
        assert_eq!(val["totalCount"], 2);
        assert_eq!(val["usableCount"], 1);
        assert_eq!(val["currentAccount"], "a");
        assert!(up.heads.lock().unwrap()[0].starts_with("GET /teamproxy/status "));
        let _ = shut.send(true);

        // A status body past the cap is refused, not buffered.
        let huge = vec![b' '; RELAY_STATUS_MAX_BYTES + 1];
        let mut big = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            huge.len()
        )
        .into_bytes();
        big.extend_from_slice(&huge);
        let up = upstream(big, true).await;
        let (port, shut) = relay(&up.base, RelayTimeouts::default()).await;
        let resp = raw_http(
            port,
            format!("GET /teamgrok/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 502"), "{}", &resp[..resp.len().min(200)]);
        assert!(resp.contains("too large"), "{}", &resp[..resp.len().min(300)]);
        let _ = shut.send(true);
    }

    #[test]
    fn teamproxy_status_active_requests_reflects_server_active_count_above_account_inflight() {
        let zero_inflight = json!({
            "accounts": [
                { "name": "a", "inflight": 0, "enabled": true, "usable": true },
                { "name": "b", "inflight": 0, "enabled": true, "usable": true },
            ]
        });
        let status = build_teamproxy_status(&zero_inflight, PoolKind::Anthropic, "2.0.20", Value::Null, Value::Null, 3);
        assert_eq!(status["requests"]["active"], 3);

        let with_inflight = json!({
            "accounts": [
                { "name": "a", "inflight": 2, "enabled": true, "usable": true },
                { "name": "b", "inflight": 1, "enabled": true, "usable": true },
            ]
        });
        let status_max = build_teamproxy_status(&with_inflight, PoolKind::Anthropic, "2.0.20", Value::Null, Value::Null, 1);
        assert_eq!(status_max["requests"]["active"], 3);
        // A snapshot without them still answers both fields.
        assert_eq!(status_max["switchThreshold"], DEFAULT_SWITCH_THRESHOLD);
        assert_eq!(status_max["modelFailures"], json!([]));
    }

    #[test]
    fn teamproxy_status_accounts_carry_concurrency_slots_and_saturation() {
        let snap = json!({
            "accounts": [
                { "name": "a", "inflight": 1, "maxConcurrent": 1, "saturated": true, "enabled": true, "usable": true },
                { "name": "b", "inflight": 0, "maxConcurrent": 2, "saturated": false, "enabled": true, "usable": false },
                { "name": "c", "enabled": true, "usable": true },
            ]
        });
        let st = build_teamproxy_status(&snap, PoolKind::Agy, "2.0.21", Value::Null, Value::Null, 0);
        let a = &st["accounts"][0];
        assert_eq!((a["inflight"].clone(), a["maxConcurrent"].clone(), a["saturated"].clone()), (json!(1), json!(1), json!(true)));
        // Existing consumer fields stay as they were.
        assert_eq!(a["state"], "busy");
        assert_eq!(a["usable"], true);
        assert_eq!(st["accounts"][1]["saturated"], false);
        assert_eq!(st["accounts"][1]["state"], "limit");
        // A snapshot without slot data (older account manager) reads as not saturated.
        assert_eq!(st["accounts"][2]["saturated"], false);
        assert!(st["accounts"][2]["maxConcurrent"].is_null());
    }

    #[test]
    fn teamproxy_status_accounts_carry_only_the_four_usage_counters() {
        let big = u64::MAX - 1;
        let snap = json!({
            "accounts": [
                { "id": "acc_a", "name": "a", "enabled": true, "email": "a@x.com",
                  "subscription": { "endsAt": "2026-12-31T00:00:00Z" },
                  "usage": { "totalRequests": 12, "totalInputTokens": big, "totalOutputTokens": 34,
                             "lastUsed": "2026-12-13T10:00:00.000Z", "secretish": "x" } },
                { "id": "acc_b", "name": "b", "enabled": true },
                { "id": "acc_c", "name": "c", "enabled": true, "usage": null },
            ]
        });
        let st = build_teamproxy_status(&snap, PoolKind::Cursor, "2.0.27", Value::Null, Value::Null, 0);
        let u = &st["accounts"][0]["usage"];
        assert_eq!(
            *u,
            json!({ "totalRequests": 12, "totalInputTokens": big, "totalOutputTokens": 34,
                    "lastUsed": "2026-12-13T10:00:00.000Z" })
        );
        assert_eq!(u["totalInputTokens"].as_u64(), Some(big), "u64 survives unchanged");
        assert!(st["accounts"][1]["usage"].is_null(), "no usage → null");
        assert!(st["accounts"][2]["usage"].is_null(), "null usage → null");
        // Identity/subscription fields never ride along with usage.
        let text = st.to_string();
        assert!(!text.contains("a@x.com") && !text.contains("secretish"), "{text}");
        assert_eq!(st["accounts"][0]["id"], "acc_a");
        assert_eq!(st["accounts"][2]["n"], 3, "account order unchanged");
    }

    #[tokio::test]
    async fn relay_shutdown_handles_pre_signalled_watch_and_sender_drop() {
        let (_tx_true, mut rx_true) = watch::channel(true);
        within("pre-signalled shutdown watch returns immediately", wait_for_relay_shutdown(&mut rx_true)).await;

        let (tx_drop, mut rx_drop) = watch::channel(false);
        drop(tx_drop);
        within("dropped shutdown sender returns immediately", wait_for_relay_shutdown(&mut rx_drop)).await;

        // Dropping `shut_tx` without `send(true)` must still close idle keep-alive connections
        // (proving the accept loop does not retain a cloned Sender).
        let up = upstream(OK_JSON.to_vec(), true).await;
        let (port, shut_tx, open_connections) = start_remote_relay_tracked(
            0,
            up.base.clone(),
            TOKEN.to_string(),
            RelayTimeouts::default(),
        )
        .await
        .unwrap();

        let mut conn = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        conn.write_all(
            format!("GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: keep-alive\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = within("read relay response", conn.read(&mut chunk)).await.unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&chunk[..n]);
            if let Some(head_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                if buf[head_end + 4..].ends_with(b"0\r\n\r\n") {
                    break;
                }
            }
        }
        assert_eq!(open_connections.load(Ordering::Acquire), 1);

        drop(shut_tx);
        teamproxy_testkit::wait_until("idle keep-alive connection closes on shut_tx drop", || {
            open_connections.load(Ordering::Acquire) == 0
        })
        .await;
    }
}
