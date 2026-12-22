//! End-to-end scenes for the v2.0.21 TeamAgy 429 hardening (B-1 … B-6): a real proxy started on an
//! ephemeral loopback port against a fake Agy upstream (`agyUpstream`, `agyTokenUrl` hooks) — never
//! the real pool ports, never the network. Every proxy and fake upstream is shut down at the end
//! of its test.
//!
//! The fake upstream answers in the shapes the existing integration tests use for
//! `retrieveUserQuotaSummary` (`groups[].buckets[]` with `bucketId`/`remainingFraction`/
//! `resetTime`) and Agy 429s (`google.rpc.ErrorInfo` + `RetryInfo`).

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use teamproxy_core::byok::ensure_shared_byok_config;
use teamproxy_core::config::{now_ms, AccountConfig, PoolKind, TeamProxyConfig};
use teamproxy_core::providers::agy::{AgyGroupQuota, AgyGroups, AgyWindow};
use teamproxy_core::tls::build_http_client;
use teamproxy_server::{start_proxy_server, ProxyHandle};
use teamproxy_testkit::{wait_until, HANG_GUARD};
use tokio::net::TcpListener;

const PROXY_KEY: &str = "tc-agy-hardening-key-1234567890";
const QUOTA_PATH: &str = "/v1internal:retrieveUserQuotaSummary";
const GENERATE_PATH: &str = "/v1internal:generateContent";
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

// ── Fake Agy upstream ─────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct Seen {
    path: String,
    auth: Option<String>,
}

type Reply = Pin<Box<dyn Future<Output = Response<Full<Bytes>>> + Send>>;

struct Upstream {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Upstream {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn count(&self, path: &str, token: &str) -> usize {
        let bearer = format!("Bearer {token}");
        self.seen()
            .iter()
            .filter(|s| s.path == path && s.auth.as_deref() == Some(bearer.as_str()))
            .count()
    }
}

async fn spawn_upstream<F>(handler: F) -> Upstream
where
    F: Fn(Seen) -> Reply + Send + Sync + 'static,
{
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_task = seen.clone();
    let handler = Arc::new(handler);
    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let seen = seen_task.clone();
            let handler = handler.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let seen = seen.clone();
                    let handler = handler.clone();
                    async move {
                        let rec = Seen {
                            path: req.uri().path().to_string(),
                            auth: req
                                .headers()
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string),
                        };
                        let _ = req.into_body().collect().await;
                        seen.lock().unwrap().push(rec.clone());
                        Ok::<_, hyper::Error>(handler(rec).await)
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    Upstream { port, seen, handle }
}

fn reply(status: StatusCode, body: Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

fn now_reply(status: StatusCode, body: Value) -> Reply {
    let r = reply(status, body);
    Box::pin(async move { r })
}

fn ok_echo(seen: &Seen) -> Response<Full<Bytes>> {
    reply(StatusCode::OK, json!({ "ok": true, "auth": seen.auth }))
}

fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Whole seconds so the reset survives the RFC 3339 round trip exactly.
fn reset_in(ms: i64) -> i64 {
    (now_ms() + ms) / 1000 * 1000
}

/// One `retrieveUserQuotaSummary` bucket. `remaining: None` omits `remainingFraction` (proto3
/// drops a `0.0`).
fn bucket(id: &str, remaining: Option<f64>, reset_ms: i64) -> Value {
    let mut b = json!({ "bucketId": id, "resetTime": iso(reset_ms) });
    if let Some(r) = remaining {
        b["remainingFraction"] = json!(r);
    }
    b
}

fn quota_summary(buckets: Vec<Value>) -> Value {
    json!({ "groups": [{ "displayName": "Quota", "buckets": buckets }] })
}

fn agy_error(code: u16, status: &str, reason: Option<&str>, retry_delay: Option<&str>) -> Value {
    let mut details = Vec::new();
    if let Some(r) = reason {
        details.push(json!({ "@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": r, "domain": "cloudcode-pa.googleapis.com" }));
    }
    if let Some(d) = retry_delay {
        details.push(json!({ "@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": d }));
    }
    json!({ "error": { "code": code, "message": format!("{status} from fake upstream"), "status": status, "details": details } })
}

// ── Proxy config ─────────────────────────────────────────────────────────────

fn account(name: &str, token: &str, priority: i64) -> AccountConfig {
    AccountConfig {
        name: name.to_string(),
        account_type: "oauth".to_string(),
        provider: Some("agy".to_string()),
        access_token: Some(token.to_string()),
        expires_at: Some(9_999_999_999_999),
        enabled: Some(true),
        priority: Some(priority),
        ..Default::default()
    }
}

/// An Agy pool on an ephemeral loopback port whose upstream, token endpoint and OAuth client are
/// all the fake (no binary scan, no Google), BYOK config isolated in `dir`, warm-up off.
fn agy_config(up: &Upstream, dir: &tempfile::TempDir, accounts: Vec<AccountConfig>) -> TeamProxyConfig {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
    cfg.proxy.port = 0;
    cfg.proxy.host = Some("127.0.0.1".to_string());
    cfg.proxy.api_key = Some(PROXY_KEY.to_string());
    cfg.agy_upstream = Some(format!("http://127.0.0.1:{}", up.port));
    cfg.agy_token_url = Some(format!("http://127.0.0.1:{}/token", up.port));
    cfg.agy_oauth_client_id = Some("test-agy-client-id".to_string());
    cfg.agy_oauth_client_secret = Some("test-agy-client-secret".to_string());
    cfg.shared_byok_config = Some(dir.path().join("teamproxy-byok.json").to_string_lossy().to_string());
    cfg.active_warmup = Some(false);
    cfg.switch_threshold = Some(0.99);
    cfg.accounts = accounts;
    cfg
}

fn client() -> reqwest::Client {
    build_http_client(Some(HANG_GUARD), false).unwrap()
}

async fn generate(proxy: &ProxyHandle, body: &str) -> (StatusCode, http::HeaderMap, Value) {
    let resp = client()
        .post(format!("{}{GENERATE_PATH}", proxy.base_url()))
        .header("content-type", "application/json")
        .header("user-agent", "antigravity/cli/1.5.26")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.json::<Value>().await.unwrap_or(Value::Null);
    (status, headers, body)
}

async fn control(proxy: &ProxyHandle, method: reqwest::Method, path: &str) -> Value {
    client()
        .request(method, format!("{}{path}", proxy.base_url()))
        .header("x-api-key", PROXY_KEY)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

fn account_id(proxy: &ProxyHandle, name: &str) -> u64 {
    proxy
        .account_manager
        .list_all_accounts()
        .iter()
        .find(|a| a.name == name)
        .unwrap()
        .id
}

/// The account's entry in the account manager's own status (`/teamclaude/status` shape).
fn live(proxy: &ProxyHandle, name: &str) -> Value {
    proxy.account_manager.get_status(true)["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == name)
        .cloned()
        .unwrap()
}

fn gemini_blocked_until(acct: &Value) -> Option<i64> {
    acct["quota"]["agyGroups"]["gemini"]["blockedUntil"].as_i64()
}

fn cooling_until(acct: &Value) -> Option<i64> {
    acct["capacityCooling"].as_object()?.values().filter_map(Value::as_i64).max()
}

fn window(util: f64, reset: i64) -> AgyWindow {
    AgyWindow { utilization: Some(util), reset: Some(reset) }
}

fn groups(gemini_5h: AgyWindow, gemini_weekly: AgyWindow, third_party: AgyGroupQuota) -> AgyGroups {
    AgyGroups {
        gemini: AgyGroupQuota { five_hour: gemini_5h, weekly: gemini_weekly, ..Default::default() },
        third_party,
    }
}

/// Seconds a client is told to wait: the `Retry-After` header and every `RetryInfo.retryDelay`.
fn advertised_waits(headers: &http::HeaderMap, body: &Value) -> Vec<f64> {
    let mut waits: Vec<f64> = headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
        .into_iter()
        .collect();
    if let Some(details) = body["error"]["details"].as_array() {
        waits.extend(details.iter().filter_map(|d| {
            d["retryDelay"].as_str()?.trim().trim_end_matches('s').parse::<f64>().ok()
        }));
    }
    waits
}

async fn finish(proxy: ProxyHandle, up: Upstream) {
    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

// ── B-1: dead-end causes are told apart ───────────────────────────────────────

/// The only usable account is busy at `maxConcurrent` while the other account's weekly window
/// resets days away: the client must be told to retry in seconds, never in the other account's
/// reset (the `Retry in 182348s` incident), and status must show the account saturated.
#[tokio::test]
async fn b1_all_capped_answers_short_retry_not_another_accounts_weekly_reset() {
    let far_reset = reset_in(5 * DAY_MS);
    let near_reset = reset_in(4 * HOUR_MS);
    let (release, hold) = tokio::sync::watch::channel(false);
    let up = spawn_upstream(move |seen| {
        let mut hold = hold.clone();
        Box::pin(async move {
            if seen.path == QUOTA_PATH {
                let body = if seen.auth.as_deref() == Some("Bearer tok-free") {
                    quota_summary(vec![
                        bucket("gemini-5h", Some(0.96), near_reset),
                        bucket("gemini-weekly", Some(0.18), far_reset),
                    ])
                } else {
                    quota_summary(vec![
                        bucket("gemini-5h", Some(0.5), near_reset),
                        bucket("gemini-weekly", Some(0.0), far_reset),
                    ])
                };
                return reply(StatusCode::OK, body);
            }
            if seen.path == GENERATE_PATH {
                // Hold every inference until the test lets go (the in-flight request owns the slot).
                let _ = hold.wait_for(|go| *go).await;
            }
            ok_echo(&seen)
        })
    })
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut free = account("agy-free", "tok-free", 1);
    free.max_concurrent = Some(1);
    let mut cfg = agy_config(&up, &dir, vec![free, account("agy-spent", "tok-spent", 2)]);
    cfg.overflow_queue_timeout_ms = Some(300);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();

    let spent = account_id(&proxy, "agy-spent");
    let free_id = account_id(&proxy, "agy-free");
    proxy.account_manager.update_agy_quota(
        free_id,
        groups(window(0.04, near_reset), window(0.82, far_reset), AgyGroupQuota::default()),
        None,
    );
    proxy.account_manager.update_agy_quota(
        spent,
        groups(window(0.5, near_reset), window(1.0, far_reset), AgyGroupQuota::default()),
        Some("gemini"),
    );
    assert_eq!(live(&proxy, "agy-spent")["usable"], false, "precondition: the other account is spent");

    let base = proxy.base_url();
    let first = tokio::spawn(async move {
        client()
            .post(format!("{base}{GENERATE_PATH}"))
            .header("content-type", "application/json")
            .header("user-agent", "antigravity/cli/1.5.26")
            .body(r#"{"model":"gemini-3-pro","request":{}}"#)
            .send()
            .await
            .unwrap()
            .status()
    });
    wait_until("the first request to hold the only free slot", || {
        up.count(GENERATE_PATH, "tok-free") == 1
    })
    .await;

    // Status shows the busy account as saturated (AM snapshot and the `/teamproxy/status` schema).
    let snap = live(&proxy, "agy-free");
    assert_eq!(snap["saturated"], true, "{snap}");
    assert_eq!((snap["inflight"].clone(), snap["maxConcurrent"].clone()), (json!(1), json!(1)));
    let tp = control(&proxy, reqwest::Method::GET, "/teamproxy/status").await;
    let tp_free = tp["accounts"].as_array().unwrap().iter().find(|a| a["name"] == "agy-free").unwrap().clone();
    assert_eq!(tp_free["saturated"], true, "{tp_free}");
    assert_eq!(tp_free["maxConcurrent"], 1, "{tp_free}");
    assert_eq!(tp_free["usable"], true, "a full account keeps its quota verdict: {tp_free}");
    let tp_spent = tp["accounts"].as_array().unwrap().iter().find(|a| a["name"] == "agy-spent").unwrap().clone();
    assert_eq!(tp_spent["saturated"], false, "{tp_spent}");

    let (status, headers, body) = generate(&proxy, r#"{"model":"gemini-3-pro","request":{}}"#).await;
    assert!(
        status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE,
        "saturation answers 429/503, got {status}: {body}"
    );
    assert!(headers.contains_key("retry-after"), "a saturation answer carries Retry-After: {headers:?}");
    let waits = advertised_waits(&headers, &body);
    assert!(
        !waits.is_empty() && waits.iter().all(|w| *w <= 60.0),
        "retry must be seconds, not the spent account's reset ({}s away): waits={waits:?} body={body}",
        (far_reset - now_ms()) / 1000
    );
    assert_eq!(up.count(GENERATE_PATH, "tok-spent"), 0, "the spent account is never dispatched");

    release.send(true).unwrap();
    assert_eq!(first.await.unwrap(), StatusCode::OK);
    finish(proxy, up).await;
}

/// No enabled account at all is a configuration state, not a quota: 401 (every pool's one rule for
/// "somebody has to sign in or turn an account on"), never `pool exhausted`.
#[tokio::test]
async fn b1_no_enabled_accounts_answers_401_not_pool_exhausted() {
    let up = spawn_upstream(|seen| now_reply(StatusCode::OK, json!({ "ok": true, "auth": seen.auth }))).await;
    let dir = tempfile::tempdir().unwrap();
    let mut a = account("agy-1", "tok-1", 1);
    a.enabled = Some(false);
    let mut b = account("agy-2", "tok-2", 2);
    b.enabled = Some(false);
    let proxy = start_proxy_server(agy_config(&up, &dir, vec![a, b]), None, false).await.unwrap();

    let (status, _, body) = generate(&proxy, r#"{"model":"gemini-3-pro","request":{}}"#).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let msg = body["error"]["message"].as_str().unwrap_or_default().to_ascii_lowercase();
    assert!(!msg.contains("pool exhausted"), "not a quota answer: {body}");
    assert!(up.seen().iter().all(|s| s.path != GENERATE_PATH));
    finish(proxy, up).await;
}

/// Every enabled account parked in an auth error is an authentication outage: 401, not 429.
#[tokio::test]
async fn b1_all_accounts_in_auth_error_answer_401_not_pool_exhausted() {
    let up = spawn_upstream(|seen| now_reply(StatusCode::OK, json!({ "ok": true, "auth": seen.auth }))).await;
    let dir = tempfile::tempdir().unwrap();
    let proxy = start_proxy_server(
        agy_config(&up, &dir, vec![account("agy-1", "tok-1", 1), account("agy-2", "tok-2", 2)]),
        None,
        false,
    )
    .await
    .unwrap();
    for name in ["agy-1", "agy-2"] {
        proxy.account_manager.mark_authentication_error(account_id(&proxy, name), "auth-revoked");
    }

    let (status, _, body) = generate(&proxy, r#"{"model":"gemini-3-pro","request":{}}"#).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"]["status"], "UNAUTHENTICATED", "{body}");
    assert!(up.seen().iter().all(|s| s.path != GENERATE_PATH));
    finish(proxy, up).await;
}

// ── B-2: a hard block heals on a fresh reading with headroom ─────────────────

/// A real-exhaustion block (`blockedReason: null`) must lift once a quota reading taken after the
/// block shows headroom in a new window — not stay stuck until the old reset.
#[tokio::test]
async fn b2_hard_block_lifts_when_a_later_quota_reading_shows_headroom() {
    let old_reset = reset_in(3 * HOUR_MS);
    let new_reset = reset_in(5 * HOUR_MS);
    let weekly_reset = reset_in(5 * DAY_MS);
    let healed = Arc::new(AtomicBool::new(false));
    let flag = healed.clone();
    let up = spawn_upstream(move |seen| {
        let healed = flag.load(Ordering::Acquire);
        if seen.path == QUOTA_PATH {
            let five = if healed {
                bucket("gemini-5h", Some(0.9), new_reset)
            } else {
                bucket("gemini-5h", Some(0.0), old_reset)
            };
            return now_reply(
                StatusCode::OK,
                quota_summary(vec![five, bucket("gemini-weekly", Some(0.6), weekly_reset)]),
            );
        }
        now_reply(StatusCode::OK, json!({ "ok": true, "auth": seen.auth }))
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let proxy = start_proxy_server(agy_config(&up, &dir, vec![account("agy-1", "tok-1", 1)]), None, false)
        .await
        .unwrap();
    let id = account_id(&proxy, "agy-1");

    // The incident state: 5h spent, confirmed by a post-429 reading → hard block, no reason.
    proxy.account_manager.update_agy_quota(
        id,
        groups(window(1.0, old_reset), window(0.4, weekly_reset), AgyGroupQuota::default()),
        Some("gemini"),
    );
    let blocked = live(&proxy, "agy-1");
    assert!(gemini_blocked_until(&blocked).is_some_and(|b| b >= old_reset), "precondition: {blocked}");
    assert!(blocked["quota"]["agyGroups"]["gemini"]["blockedReason"].is_null(), "precondition: {blocked}");
    let (status, _, _) = generate(&proxy, r#"{"model":"gemini-3-pro","request":{}}"#).await;
    assert_ne!(status, StatusCode::OK, "precondition: the block holds before any new reading");

    // The healing reading must be stamped after the block (millisecond clock), not in its millisecond.
    let blocked_at = now_ms();
    wait_until("the clock to pass the block's millisecond", || now_ms() > blocked_at).await;
    healed.store(true, Ordering::Release);
    let reload = control(&proxy, reqwest::Method::POST, "/teamproxy/reload").await;
    assert_eq!(reload["measured"], 1, "reload: {reload}");

    let after = live(&proxy, "agy-1");
    assert_eq!(after["usable"], true, "the fresh headroom reading lifts the hard block: {after}");
    assert!(
        gemini_blocked_until(&after).is_none_or(|b| b <= now_ms()),
        "no block left after the healing reading: {after}"
    );
    let (status, _, body) = generate(&proxy, r#"{"model":"gemini-3-pro","request":{}}"#).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["auth"], "Bearer tok-1");
    finish(proxy, up).await;
}

// ── B-3: proto3 omitted `remainingFraction` is a spent window ─────────────────

/// A live bucket (future reset) without `remainingFraction` means `0.0` remaining: a periodic
/// reading must keep the account unusable — never revive a 99% account as 0% usable.
#[tokio::test]
async fn b3_omitted_remaining_fraction_with_future_reset_keeps_account_unusable() {
    let reset_5h = reset_in(2 * HOUR_MS);
    let weekly_reset = reset_in(5 * DAY_MS);
    let up = spawn_upstream(move |seen| {
        if seen.path == QUOTA_PATH {
            return now_reply(
                StatusCode::OK,
                quota_summary(vec![
                    bucket("gemini-5h", None, reset_5h),
                    bucket("gemini-weekly", Some(0.5), weekly_reset),
                ]),
            );
        }
        now_reply(StatusCode::OK, json!({ "ok": true, "auth": seen.auth }))
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let proxy = start_proxy_server(agy_config(&up, &dir, vec![account("agy-1", "tok-1", 1)]), None, false)
        .await
        .unwrap();
    let id = account_id(&proxy, "agy-1");
    // Last known reading: 99% (at the switch threshold).
    proxy.account_manager.update_agy_quota(
        id,
        groups(window(0.99, reset_5h), window(0.5, weekly_reset), AgyGroupQuota::default()),
        None,
    );

    let reload = control(&proxy, reqwest::Method::POST, "/teamproxy/reload").await;
    assert_eq!(reload["measured"], 1, "reload: {reload}");

    let acct = live(&proxy, "agy-1");
    assert_eq!(acct["usable"], false, "omitted remainingFraction + future reset is spent: {acct}");
    assert!(
        acct["quota"]["unified5h"].as_f64().is_some_and(|u| u >= 0.99),
        "5h stays at/above the threshold, not 0%: {acct}"
    );
    let tp = control(&proxy, reqwest::Method::GET, "/teamproxy/status").await;
    assert_eq!(tp["accounts"][0]["usable"], false, "{tp}");
    let (status, _, body) = generate(&proxy, r#"{"model":"gemini-3-pro","request":{}}"#).await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert_eq!(up.count(GENERATE_PATH, "tok-1"), 0, "a spent account is not dispatched");
    finish(proxy, up).await;
}

// ── B-4: transient 429 / capacity / 503 handling ─────────────────────────────

fn healthy_quota(reset_5h: i64, weekly_reset: i64) -> Value {
    quota_summary(vec![
        bucket("gemini-5h", Some(0.8), reset_5h),
        bucket("gemini-weekly", Some(0.8), weekly_reset),
    ])
}

/// `RATE_LIMIT_EXCEEDED` is a short-lived limit: fail over, cool the account briefly
/// (`capacityCooling`), and never record a quota block.
#[tokio::test]
async fn b4_rate_limit_exceeded_429_cools_briefly_and_never_blocks_quota() {
    let reset_5h = reset_in(4 * HOUR_MS);
    let weekly_reset = reset_in(5 * DAY_MS);
    let up = spawn_upstream(move |seen| {
        if seen.path == QUOTA_PATH {
            return now_reply(StatusCode::OK, healthy_quota(reset_5h, weekly_reset));
        }
        if seen.path == GENERATE_PATH && seen.auth.as_deref() == Some("Bearer tok-1") {
            let r = Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("content-type", "application/json")
                .header("retry-after", "7")
                .body(Full::new(Bytes::from(
                    agy_error(429, "RESOURCE_EXHAUSTED", Some("RATE_LIMIT_EXCEEDED"), Some("7s")).to_string(),
                )))
                .unwrap();
            return Box::pin(async move { r });
        }
        now_reply(StatusCode::OK, json!({ "ok": true, "auth": seen.auth }))
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let proxy = start_proxy_server(
        agy_config(&up, &dir, vec![account("agy-1", "tok-1", 1), account("agy-2", "tok-2", 2)]),
        None,
        false,
    )
    .await
    .unwrap();
    for name in ["agy-1", "agy-2"] {
        proxy.account_manager.update_agy_quota(
            account_id(&proxy, name),
            groups(window(0.2, reset_5h), window(0.2, weekly_reset), AgyGroupQuota::default()),
            None,
        );
    }

    let before = now_ms();
    let (status, _, body) = generate(&proxy, r#"{"model":"gemini-3-pro","request":{}}"#).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["auth"], "Bearer tok-2", "failed over to the other account");

    let a1 = live(&proxy, "agy-1");
    let cool = cooling_until(&a1);
    assert!(
        cool.is_some_and(|c| c > before && c <= now_ms() + 60_000),
        "a short capacity cooldown is recorded: {a1}"
    );
    assert!(gemini_blocked_until(&a1).is_none(), "a transient 429 is not a quota block: {a1}");
    assert!(a1["quota"]["agyGroups"]["gemini"]["blockedReason"].is_null(), "{a1}");
    finish(proxy, up).await;
}

/// One `MODEL_CAPACITY_EXHAUSTED` on an account whose weekly window sits near the threshold must
/// not become a days-long weekly block: short cooldown first, and the post-429 reading (still
/// under the threshold) keeps the account out of any weekly block.
#[tokio::test]
async fn b4_single_model_capacity_429_near_weekly_floor_is_not_a_weekly_block() {
    let reset_5h = reset_in(4 * HOUR_MS);
    let weekly_reset = reset_in(5 * DAY_MS);
    let up = spawn_upstream(move |seen| {
        if seen.path == QUOTA_PATH {
            let body = if seen.auth.as_deref() == Some("Bearer tok-1") {
                quota_summary(vec![
                    bucket("gemini-5h", Some(0.8), reset_5h),
                    bucket("gemini-weekly", Some(0.015), weekly_reset),
                ])
            } else {
                healthy_quota(reset_5h, weekly_reset)
            };
            return now_reply(StatusCode::OK, body);
        }
        if seen.path == GENERATE_PATH && seen.auth.as_deref() == Some("Bearer tok-1") {
            return now_reply(
                StatusCode::TOO_MANY_REQUESTS,
                agy_error(429, "RESOURCE_EXHAUSTED", Some("MODEL_CAPACITY_EXHAUSTED"), Some("5s")),
            );
        }
        now_reply(StatusCode::OK, json!({ "ok": true, "auth": seen.auth }))
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let proxy = start_proxy_server(
        agy_config(&up, &dir, vec![account("agy-1", "tok-1", 1), account("agy-2", "tok-2", 2)]),
        None,
        false,
    )
    .await
    .unwrap();
    // agy-1: 5h 20%, weekly 98.5% (inside the near band below the 99% threshold), read a minute
    // ago so the background reading's stamp is told apart from this one.
    let a1_id = account_id(&proxy, "agy-1");
    let seeded_at = now_ms() - 60_000;
    proxy.account_manager.update_agy_quota_at(
        a1_id,
        groups(window(0.2, reset_5h), window(0.985, weekly_reset), AgyGroupQuota::default()),
        None,
        seeded_at,
    );
    proxy.account_manager.update_agy_quota(
        account_id(&proxy, "agy-2"),
        groups(window(0.2, reset_5h), window(0.2, weekly_reset), AgyGroupQuota::default()),
        None,
    );
    let readings_before = up.count(QUOTA_PATH, "tok-1");

    let (status, _, body) = generate(&proxy, r#"{"model":"gemini-3-pro","request":{}}"#).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["auth"], "Bearer tok-2");

    let a1 = live(&proxy, "agy-1");
    assert!(
        gemini_blocked_until(&a1).is_none_or(|b| b < now_ms() + DAY_MS),
        "one capacity 429 must not block until the weekly reset ({weekly_reset}): {a1}"
    );
    assert!(cooling_until(&a1).is_some_and(|c| c > now_ms()), "short capacity cooldown: {a1}");

    // The background reading confirms the real usage (98.5% < 99%): still no weekly block.
    wait_until("the post-429 quota reading for agy-1", || up.count(QUOTA_PATH, "tok-1") > readings_before).await;
    wait_until("the post-429 reading to land in agy-1's quota", || {
        proxy.account_manager.agy_quota_at(a1_id).is_some_and(|t| t > seeded_at)
    })
    .await;
    let a1 = live(&proxy, "agy-1");
    assert!(
        gemini_blocked_until(&a1).is_none_or(|b| b < now_ms() + DAY_MS),
        "the measured weekly 98.5% is under the threshold: {a1}"
    );
    finish(proxy, up).await;
}

/// A POST inference that meets `503 UNAVAILABLE` before any response byte is relayed fails over
/// to another account (with a short cooldown on the first) instead of surfacing the 503.
#[tokio::test]
async fn b4_post_inference_pre_response_503_unavailable_fails_over() {
    let reset_5h = reset_in(4 * HOUR_MS);
    let weekly_reset = reset_in(5 * DAY_MS);
    let up = spawn_upstream(move |seen| {
        if seen.path == QUOTA_PATH {
            return now_reply(StatusCode::OK, healthy_quota(reset_5h, weekly_reset));
        }
        if seen.path == GENERATE_PATH && seen.auth.as_deref() == Some("Bearer tok-1") {
            return now_reply(StatusCode::SERVICE_UNAVAILABLE, agy_error(503, "UNAVAILABLE", None, None));
        }
        now_reply(StatusCode::OK, json!({ "ok": true, "auth": seen.auth }))
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let proxy = start_proxy_server(
        agy_config(&up, &dir, vec![account("agy-1", "tok-1", 1), account("agy-2", "tok-2", 2)]),
        None,
        false,
    )
    .await
    .unwrap();
    for name in ["agy-1", "agy-2"] {
        proxy.account_manager.update_agy_quota(
            account_id(&proxy, name),
            groups(window(0.2, reset_5h), window(0.2, weekly_reset), AgyGroupQuota::default()),
            None,
        );
    }

    let (status, _, body) = generate(&proxy, r#"{"model":"gemini-3-pro","request":{}}"#).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["auth"], "Bearer tok-2");
    assert_eq!(up.count(GENERATE_PATH, "tok-1"), 1, "the 503 account was tried exactly once");
    let a1 = live(&proxy, "agy-1");
    assert!(cooling_until(&a1).is_some_and(|c| c > now_ms()), "short capacity cooldown: {a1}");
    assert!(gemini_blocked_until(&a1).is_none(), "a 503 is not a quota block: {a1}");
    finish(proxy, up).await;
}

// ── B-5: 3p models are judged by the 3p quota ────────────────────────────────

/// Gemini spent, 3p (Claude/GPT) quota nearly untouched: vendor-prefixed and nested
/// `request.model` 3p requests are served (direct and through BYOK), a Gemini request is not.
#[tokio::test]
async fn b5_prefixed_and_nested_3p_models_use_the_3p_quota() {
    let reset_5h = reset_in(4 * HOUR_MS);
    let weekly_reset = reset_in(5 * DAY_MS);
    let up = spawn_upstream(move |seen| {
        if seen.path == QUOTA_PATH {
            return now_reply(
                StatusCode::OK,
                quota_summary(vec![
                    bucket("gemini-5h", Some(0.0), reset_5h),
                    bucket("gemini-weekly", Some(0.3), weekly_reset),
                    bucket("3p-5h", Some(0.9), reset_5h),
                    bucket("3p-weekly", Some(0.9), weekly_reset),
                ]),
            );
        }
        now_reply(StatusCode::OK, json!({ "ok": true, "auth": seen.auth }))
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let byok_path = dir.path().join("teamproxy-byok.json");
    let master_key = ensure_shared_byok_config(&byok_path).unwrap().api_key;
    let proxy = start_proxy_server(agy_config(&up, &dir, vec![account("agy-1", "tok-1", 1)]), None, false)
        .await
        .unwrap();
    proxy.account_manager.update_agy_quota(
        account_id(&proxy, "agy-1"),
        groups(
            window(1.0, reset_5h),
            window(0.7, weekly_reset),
            AgyGroupQuota {
                five_hour: window(0.1, reset_5h),
                weekly: window(0.1, weekly_reset),
                ..Default::default()
            },
        ),
        None,
    );

    let (status, _, body) = generate(&proxy, r#"{"model":"gemini-3-pro","request":{}}"#).await;
    assert_ne!(status, StatusCode::OK, "precondition: the Gemini group is spent ({body})");

    for req in [
        r#"{"model":"anthropic/claude-sonnet-4-5","request":{}}"#,
        r#"{"model":" models/claude-opus-4-1 ","request":{}}"#,
        r#"{"project":"p","request":{"model":"anthropic/claude-sonnet-4-5","contents":[]}}"#,
        r#"{"project":"p","request":{"model":"openai/gpt-5","contents":[]}}"#,
    ] {
        let (status, _, body) = generate(&proxy, req).await;
        assert_eq!(status, StatusCode::OK, "3p request {req} must use the 3p quota: {body}");
        assert_eq!(body["auth"], "Bearer tok-1");
    }

    // BYOK admission counts accounts usable for the requested model's group.
    let resp = client()
        .post(format!("{}/byok/v1/v1internal:generateContent", proxy.base_url()))
        .header("authorization", format!("Bearer {master_key}"))
        .header("content-type", "application/json")
        .body(r#"{"model":"anthropic/claude-sonnet-4-5","request":{}}"#)
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    assert_eq!(status, StatusCode::OK, "BYOK 3p request admitted on 3p headroom: {body}");
    assert_eq!(body["auth"], "Bearer tok-1");
    finish(proxy, up).await;
}

// ── B-6: an expired credential is never dispatched ───────────────────────────

fn expired_account(name: &str, token: &str, priority: i64) -> AccountConfig {
    AccountConfig {
        refresh_token: Some(format!("{token}-rt")),
        expires_at: Some(1_000),
        ..account(name, token, priority)
    }
}

/// The token endpoint fails transiently while the access token is expired: the expired token
/// must never reach the upstream; the request moves to a healthy account, and the account is not
/// pushed toward `auth-revoked`.
#[tokio::test]
async fn b6_expired_token_with_failing_refresh_is_never_dispatched() {
    let up = spawn_upstream(|seen| {
        if seen.path == "/token" {
            return now_reply(StatusCode::SERVICE_UNAVAILABLE, json!({ "error": "temporarily_unavailable" }));
        }
        if seen.auth.as_deref() == Some("Bearer tok-expired") {
            // Google would refuse an expired credential.
            return now_reply(StatusCode::UNAUTHORIZED, json!({ "error": { "code": 401, "status": "UNAUTHENTICATED" } }));
        }
        now_reply(StatusCode::OK, json!({ "ok": true, "auth": seen.auth }))
    })
    .await;

    // Two accounts: the request is served by the healthy one.
    let dir = tempfile::tempdir().unwrap();
    let proxy = start_proxy_server(
        agy_config(&up, &dir, vec![expired_account("agy-expired", "tok-expired", 1), account("agy-ok", "tok-ok", 2)]),
        None,
        false,
    )
    .await
    .unwrap();
    for _ in 0..2 {
        let (status, _, body) = generate(&proxy, r#"{"model":"gemini-3-pro","request":{}}"#).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["auth"], "Bearer tok-ok");
    }
    let expired = live(&proxy, "agy-expired");
    assert_ne!(expired["errorReason"], "auth-revoked", "a refresh outage is not a revoked login: {expired}");
    proxy.shutdown(Duration::from_secs(2)).await;

    // Alone: no account can serve, the answer comes from the proxy, still without the expired token.
    let dir_solo = tempfile::tempdir().unwrap();
    let solo = start_proxy_server(
        agy_config(&up, &dir_solo, vec![expired_account("agy-expired", "tok-expired", 1)]),
        None,
        false,
    )
    .await
    .unwrap();
    for _ in 0..2 {
        let (status, _, body) = generate(&solo, r#"{"model":"gemini-3-pro","request":{}}"#).await;
        assert!(
            status == StatusCode::SERVICE_UNAVAILABLE || status == StatusCode::UNAUTHORIZED,
            "a lone account whose refresh failed answers 503/401, got {status}: {body}"
        );
    }
    let expired = live(&solo, "agy-expired");
    assert_ne!(expired["errorReason"], "auth-revoked", "{expired}");

    let leaked: Vec<Seen> = up
        .seen()
        .into_iter()
        .filter(|s| s.path.contains("enerateContent") && s.auth.as_deref() == Some("Bearer tok-expired"))
        .collect();
    assert!(leaked.is_empty(), "the expired token reached the upstream: {leaked:?}");
    finish(solo, up).await;
}
