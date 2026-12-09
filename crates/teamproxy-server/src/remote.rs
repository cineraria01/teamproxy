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
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use teamproxy_core::account_manager::threshold_consistent_pct;
use teamproxy_core::byok::constant_time_key_matches;
use teamproxy_core::config::{
    AccountConfig, PoolKind, RemoteClientConfig, RemoteConfig, DEFAULT_SWITCH_THRESHOLD,
};
use teamproxy_core::config::DEFAULT_MAX_REQUEST_BYTES;
use teamproxy_core::tls::{build_http_client_with_timeouts, HttpTimeouts};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use url::Url;

/// Relay response body. Its error type is `io::Error` so an upstream failure mid-stream aborts
/// the client connection (the client sees a truncated chunked body) instead of a clean EOF.
type RelayBoxBody = http_body_util::combinators::BoxBody<Bytes, std::io::Error>;

/// TCP/TLS connect bound for the client-mode relay's upstream connection.
const RELAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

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

pub fn is_cross_site(headers: &HeaderMap) -> bool {
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        if site != "same-origin" && site != "none" {
            return true;
        }
    }
    if let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) {
        let host = headers.get("host").and_then(|v| v.to_str().ok()).unwrap_or("");
        match Url::parse(origin) {
            Ok(parsed) => {
                let origin_host = match parsed.port() {
                    Some(p) => format!("{}:{p}", parsed.host_str().unwrap_or("")),
                    None => parsed.host_str().unwrap_or("").to_string(),
                };
                return origin_host != host;
            }
            Err(_) => return true,
        }
    }
    false
}

pub fn presented_keys(headers: &HeaderMap) -> [Option<String>; 2] {
    let api_key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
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
    let login_ok = login.is_some_and(|l| cfg.allow_logins.iter().any(|allowed| allowed == l));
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

pub fn build_teamproxy_status(
    snapshot: &Value,
    pool: PoolKind,
    version: &str,
    byok_summary: Value,
    host_metrics: Value,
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

    let mut active_requests: u64 = 0;
    let accounts: Vec<Value> = raw_accounts
        .iter()
        .enumerate()
        .map(|(idx, a)| {
            let inflight = a.get("inflight").and_then(|v| v.as_u64()).unwrap_or(0);
            active_requests += inflight;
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
                "name": name,
                "tag": a.get("planType").and_then(|v| v.as_str()),
                "enabled": a.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true),
                "active": current.is_some() && current == name,
                "priority": a.get("priority").cloned().unwrap_or(Value::Null),
                "order": a.get("order").cloned().unwrap_or(Value::Null),
                "rank": a.get("rank").cloned().unwrap_or(Value::Null),
                "state": account_state(a, now_ms),
                "usable": a.get("usable").and_then(|v| v.as_bool()).unwrap_or(true),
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
                "gatewayCredit": q.get("gatewayCredit").cloned().unwrap_or(Value::Null),
                "stale": a.get("quotaStale").and_then(|v| v.as_bool()).unwrap_or(false),
                // Why an `error`-state account is out (`auth-revoked`, `refresh-failed`, …), so a
                // remote GUI/CLI can show the cause instead of a bare "오류".
                "errorReason": a.get("errorReason").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();

    json!({
        "pool": pool_key,
        "version": version,
        "accounts": accounts,
        "modelRoutes": snapshot.get("modelRoutes").cloned().unwrap_or_else(|| json!([])),
        "manualAccount": snapshot.get("manualAccount").cloned().unwrap_or(Value::Null),
        "byok": byok_summary,
        "host": host_metrics,
        "requests": { "active": active_requests },
        "updatedAt": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    })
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
    // The relay injects the token into every request, so both are checked before listening:
    // a malformed origin or a token with non-printable bytes must not reach the wire.
    if !valid_remote_token(&remote_token) {
        return Err(anyhow!("설정의 원격 토큰이 올바르지 않습니다."));
    }
    let origin = normalize_remote_origin(&remote_url, "<포트>")?;
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], bind_port))).await?;
    let port = listener.local_addr()?.port();
    let (shut_tx, mut shut_rx) = watch::channel(false);
    let target_base = Arc::new(origin);
    let token = Arc::new(remote_token);
    // Connect is bounded; the response side has no deadline (SSE streams run for minutes).
    let client = Arc::new(build_http_client_with_timeouts(
        HttpTimeouts {
            connect: Some(RELAY_CONNECT_TIMEOUT),
            read: None,
            total: None,
        },
        false,
    )?);

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shut_rx.changed() => break,
                res = listener.accept() => {
                    let Ok((stream, _)) = res else { break; };
                    let target_base = target_base.clone();
                    let token = token.clone();
                    let client = client.clone();
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |req: Request<Incoming>| {
                            let target_base = target_base.clone();
                            let token = token.clone();
                            let client = client.clone();
                            async move {
                                Ok::<_, hyper::Error>(relay_one(req, &target_base, &token, &client).await)
                            }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(io, svc)
                            .await;
                    });
                }
            }
        }
    });

    Ok((port, shut_tx))
}

fn relay_full_body(bytes: impl Into<Bytes>) -> RelayBoxBody {
    BodyExt::boxed(Full::new(bytes.into()).map_err(|never: Infallible| match never {}))
}

fn relay_error(status: StatusCode, message: &str) -> Response<RelayBoxBody> {
    let error_type = if status == StatusCode::BAD_REQUEST || status == StatusCode::PAYLOAD_TOO_LARGE {
        "invalid_request_error"
    } else {
        "remote_error"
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

fn is_local_pool_status_path(path_and_query: &str) -> bool {
    let path_only = path_and_query.split('?').next().unwrap_or("");
    matches!(
        path_only,
        "/teamclaude/status"
            | "/teamcodex/status"
            | "/teamagy/status"
            | "/teamgrok/status"
            | "/teamcursor/status"
            | "/teambuild/status"
            | "/teamgateway/status"
    )
}

async fn relay_one(
    req: Request<Incoming>,
    target_base: &str,
    token: &str,
    client: &reqwest::Client,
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
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let translate_status = method == Method::GET && is_local_pool_status_path(path_and_query);
    let effective_path = if translate_status {
        "/teamproxy/status"
    } else {
        path_and_query
    };
    let url = format!("{target_base}{effective_path}");
    let mut outbound = client.request(method, &url);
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
    let body_bytes = match http_body_util::Limited::new(req.into_body(), DEFAULT_MAX_REQUEST_BYTES)
        .collect()
        .await
    {
        Ok(b) => b.to_bytes(),
        Err(err) => {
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
    match outbound.send().await {
        Ok(mut resp) => {
            let status = resp.status();
            if translate_status && status.is_success() {
                let raw_bytes = resp.bytes().await.unwrap_or_default();
                let out_bytes = if let Ok(mut val) = serde_json::from_slice::<Value>(&raw_bytes) {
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
                } else {
                    raw_bytes
                };
                return Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(relay_full_body(out_bytes))
                    .unwrap();
            }
            let mut builder = Response::builder().status(status);
            // reqwest already decoded the body, so its length/encoding headers no longer apply.
            for (name, val) in relayable_headers(resp.headers(), &["content-length", "content-encoding"]) {
                builder = builder.header(name, val);
            }
            let (tx, rx) = mpsc::channel::<std::result::Result<Frame<Bytes>, std::io::Error>>(32);
            tokio::spawn(async move {
                loop {
                    let next = tokio::select! {
                        // The local client went away: stop reading (and drop) the upstream body.
                        _ = tx.closed() => break,
                        next = resp.chunk() => next,
                    };
                    match next {
                        Ok(Some(chunk)) => {
                            if chunk.is_empty() {
                                continue;
                            }
                            if tx.send(Ok(Frame::data(chunk))).await.is_err() {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            // Propagate: hyper aborts the response so the client sees truncation.
                            let _ = tx
                                .send(Err(std::io::Error::other(format!(
                                    "remote relay upstream body failed: {}",
                                    if err.is_timeout() { "timeout" } else { "stream error" }
                                ))))
                                .await;
                            break;
                        }
                    }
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
function byOrder(x,y){return (x.order==null?1e9:x.order)-(y.order==null?1e9:y.order)||x.n-y.n}
function call(method,path,body){var h={'x-api-key':token()};if(body)h['content-type']='application/json';return fetch(path,{method:method,headers:h,body:body?JSON.stringify(body):undefined,cache:'no-store'})}
function needLogin(){$('login').hidden=false;$('tools').hidden=true;$('list').textContent=''}
function act(path,body,done){msg('보내는 중…');call('POST',path,body).then(function(r){return r.json().catch(function(){return{}}).then(function(j){if(r.status===401){needLogin();msg('토큰이 맞지 않습니다.',true);return}if(r.status===409&&j.error==='account_changed'){msg('계정 목록이 바뀌었습니다('+j.n+'번은 지금 '+j.name+') — 다시 고르세요.',true);load();return}if(r.status===409&&j.error==='account_unusable'){msg(j.name+': 지금 쓸 수 없습니다 — '+(UNUSABLE[j.reason]||j.reason),true);load();return}if(!r.ok){msg((j.error&&j.error.message)||('실패: HTTP '+r.status),true);return}msg(done);load()})}).catch(function(){msg('연결 실패',true)})}
function render(d){$('title').textContent='Teamproxy · '+d.pool;$('meta').textContent='요청 '+d.requests.active+'개 · '+new Date(d.updatedAt).toLocaleTimeString('ko-KR')+(d.version?' · '+d.version:'');$('cmd').textContent='team'+d.pool+' remote token';var list=$('list');list.textContent='';
if(!d.accounts.length){list.appendChild(el('div','card','계정이 없습니다.'))}
d.accounts.slice().sort(byOrder).forEach(function(a){var manual=!!d.manualAccount&&d.manualAccount.name===a.name;var c=el('div','card'),top=el('div','row');top.appendChild(el('span','name',a.n+'. '+(a.name||'-')+(a.tag?' · '+a.tag:'')));var s=el('span','badge'+(a.active?' on':''),(a.active?'선택 · ':'')+(manual?'수동 · ':'')+(STATE[a.state]||a.state)+(a.rank!=null?' · 순번 #'+a.rank:''));top.appendChild(s);c.appendChild(top);
c.appendChild(gauge(d.pool==='grok'?'RL':d.pool==='cursor'?'사용':'5h',a.session));if(d.pool!=='grok'&&d.pool!=='cursor')c.appendChild(gauge('7d',a.weekly));if(d.pool==='claude')c.appendChild(gauge('Fable',a.fable));if(d.pool==='agy')c.appendChild(gauge('3p',a.thirdParty));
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
