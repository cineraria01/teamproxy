//! A refresh that has reached the token endpoint always runs to its end: rotating providers
//! (Grok, Codex) have already revoked the old refresh token by then, so an answer dropped with the
//! caller (client hang-up, server shutdown) logs the account out. Everything is loopback; the
//! fake token endpoint holds its answer until the test releases it.

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use teamproxy_core::account_manager::AccountManager;
use teamproxy_core::codex_reset_credits::ResetCreditOutcome;
use teamproxy_core::config::{
    get_quota_cache_path, load_config, now_ms, save_config_atomic, AccountConfig, PoolKind, TeamProxyConfig,
};
use teamproxy_core::tls::build_http_client;
use teamproxy_server::start_proxy_server;
use teamproxy_testkit::{never_finishes, wait_until, within, HANG_GUARD};
use tokio::sync::{Notify, Semaphore};

/// Upstream and rotating token endpoint in one. `rt-N` is spent the moment it is presented; the
/// `at-(N+1)`/`rt-(N+1)` answer waits for a permit of `gate`.
struct RotatingUpstream {
    port: u16,
    gate: Arc<Semaphore>,
    presented: Arc<Mutex<Vec<String>>>,
    /// Signalled when the caller of a held token answer hangs up on the endpoint.
    cut_off: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
}

/// Signals `cut_off` unless the token answer was handed over (hyper drops the handler when its
/// client goes away).
struct HeldAnswer(Option<Arc<Notify>>);

impl Drop for HeldAnswer {
    fn drop(&mut self) {
        if let Some(cut_off) = self.0.take() {
            cut_off.notify_one();
        }
    }
}

impl RotatingUpstream {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let gate = Arc::new(Semaphore::new(0));
        let presented = Arc::new(Mutex::new(Vec::new()));
        let cut_off = Arc::new(Notify::new());
        let current = Arc::new(AtomicUsize::new(1));
        let (gate2, presented2, cut_off2) = (gate.clone(), presented.clone(), cut_off.clone());
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (gate, presented, current, cut_off) =
                    (gate2.clone(), presented2.clone(), current.clone(), cut_off2.clone());
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let (gate, presented, current, cut_off) =
                            (gate.clone(), presented.clone(), current.clone(), cut_off.clone());
                        async move { Ok::<_, hyper::Error>(answer(req, &gate, &presented, &current, cut_off).await) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        Self { port, gate, presented, cut_off, task }
    }

    fn token_url(&self) -> String {
        format!("http://127.0.0.1:{}/oauth2/token", self.port)
    }

    fn presented(&self) -> Vec<String> {
        self.presented.lock().unwrap().clone()
    }

    async fn first_refresh_reached_the_endpoint(&self) {
        wait_until("the refresh reaching the token endpoint", || !self.presented().is_empty()).await;
    }

    /// Let every held and later token answer through.
    fn release(&self) {
        self.gate.add_permits(100);
    }
}

impl Drop for RotatingUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn answer(
    req: Request<Incoming>,
    gate: &Semaphore,
    presented: &Mutex<Vec<String>>,
    current: &AtomicUsize,
    cut_off: Arc<Notify>,
) -> Response<Full<Bytes>> {
    let is_token = req.uri().path() == "/oauth2/token";
    let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).map(str::to_string);
    let body = req.into_body().collect().await.map(|b| b.to_bytes()).unwrap_or_default();
    if !is_token {
        let live = format!("Bearer at-{}", current.load(Ordering::SeqCst));
        return if auth.as_deref() == Some(live.as_str()) {
            reply(StatusCode::OK, json!({ "ok": true }))
        } else {
            reply(StatusCode::UNAUTHORIZED, json!({ "error": "stale token" }))
        };
    }
    let body = String::from_utf8_lossy(&body).to_string();
    // Grok posts a form, Codex JSON.
    let rt = body
        .split('&')
        .find_map(|kv| kv.strip_prefix("refresh_token="))
        .map(str::to_string)
        .or_else(|| {
            serde_json::from_str::<Value>(&body).ok()?.get("refresh_token")?.as_str().map(str::to_string)
        })
        .unwrap_or_default();
    presented.lock().unwrap().push(rt.clone());
    let n = current.load(Ordering::SeqCst);
    if rt != format!("rt-{n}") {
        return reply(StatusCode::BAD_REQUEST, json!({ "error": "invalid_grant" }));
    }
    let next = n + 1;
    current.store(next, Ordering::SeqCst);
    let mut held = HeldAnswer(Some(cut_off));
    let _permit = gate.acquire().await.unwrap();
    held.0 = None;
    reply(
        StatusCode::OK,
        json!({
            "access_token": format!("at-{next}"),
            "refresh_token": format!("rt-{next}"),
            "expires_in": 3600,
            "token_type": "Bearer",
        }),
    )
}

fn reply(status: StatusCode, body: Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

fn account(provider: &str, expires_at: i64) -> AccountConfig {
    AccountConfig {
        name: "acct-1".to_string(),
        account_type: "oauth".to_string(),
        provider: Some(provider.to_string()),
        access_token: Some("at-1".to_string()),
        refresh_token: Some("rt-1".to_string()),
        expires_at: Some(expires_at),
        enabled: Some(true),
        ..Default::default()
    }
}

/// A one-account Grok pool whose token is inside the 5-minute refresh window but not lapsed (so
/// only a request refreshes it, never the startup sweep), stored in `<dir>/teamgrok.json`.
fn grok_pool(up: &RotatingUpstream, dir: &Path) -> (TeamProxyConfig, PathBuf) {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Grok);
    cfg.shared_byok_config = Some(dir.join("teamproxy-byok.json").to_string_lossy().to_string());
    cfg.proxy.port = 0;
    cfg.proxy.host = Some("127.0.0.1".to_string());
    cfg.grok_upstream = Some(format!("http://127.0.0.1:{}", up.port));
    cfg.grok_token_url = Some(up.token_url());
    cfg.active_warmup = Some(false);
    cfg.accounts = vec![account("grok", now_ms() + 120_000)];
    let path = dir.join("teamgrok.json");
    save_config_atomic(&path, &cfg).unwrap();
    (cfg, path)
}

fn disk_refresh_token(path: &Path) -> Option<String> {
    load_config(path).unwrap().unwrap().accounts[0].refresh_token.clone()
}

fn post(base_url: String) -> impl std::future::Future<Output = reqwest::Result<reqwest::Response>> {
    build_http_client(Some(HANG_GUARD), false)
        .unwrap()
        .post(format!("{base_url}/v1/responses"))
        .header("content-type", "application/json")
        .body(r#"{"model":"grok-test","input":"hi"}"#)
        .send()
}

#[tokio::test]
async fn a_client_hanging_up_mid_refresh_never_loses_the_rotated_token() {
    let up = RotatingUpstream::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (cfg, path) = grok_pool(&up, dir.path());
    let proxy = start_proxy_server(cfg, Some(path.clone()), false).await.unwrap();

    // The client gives up while the token answer is held; its refresh must not go with it.
    let client = tokio::spawn(post(proxy.base_url()));
    up.first_refresh_reached_the_endpoint().await;
    client.abort();
    never_finishes("the refresh cut off by its client's hang-up", up.cut_off.notified()).await;
    up.release();

    let next = within("the next request", post(proxy.base_url())).await.unwrap();
    assert_eq!(next.status(), StatusCode::OK, "the account must stay signed in");
    assert_eq!(up.presented(), ["rt-1"], "the spent refresh token is never presented again");
    wait_until("the rotated refresh token on disk", || disk_refresh_token(&path).as_deref() == Some("rt-2")).await;
    proxy.shutdown(Duration::ZERO).await;
}

#[tokio::test]
async fn shutdown_waits_for_a_running_refresh_and_saves_its_token() {
    let up = RotatingUpstream::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (cfg, path) = grok_pool(&up, dir.path());
    let proxy = start_proxy_server(cfg, Some(path.clone()), false).await.unwrap();
    let client = tokio::spawn(post(proxy.base_url()));
    up.first_refresh_reached_the_endpoint().await;

    let mut shutdown = tokio::spawn(proxy.shutdown(Duration::ZERO));
    never_finishes("shutdown while a refresh is running", &mut shutdown).await;
    up.release();
    within("shutdown after the refresh ended", shutdown).await.unwrap();
    assert_eq!(disk_refresh_token(&path).as_deref(), Some("rt-2"));
    client.abort();
}

/// A credit spent while the server stops is on disk when it has stopped: the next run must not
/// spend another one on the same account.
#[tokio::test]
async fn shutdown_waits_for_a_running_redemption_and_saves_its_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
    cfg.shared_byok_config = Some(dir.path().join("teamproxy-byok.json").to_string_lossy().to_string());
    cfg.proxy.port = 0;
    cfg.proxy.host = Some("127.0.0.1".to_string());
    cfg.active_warmup = Some(false);
    cfg.accounts = vec![account("codex", now_ms() + 24 * 3_600_000)];
    let path = dir.path().join("teamcodex.json");
    save_config_atomic(&path, &cfg).unwrap();
    let proxy = start_proxy_server(cfg, Some(path.clone()), false).await.unwrap();
    let am = proxy.account_manager.clone();
    let id = am.list_all_accounts()[0].id;
    let gate = Arc::new(Semaphore::new(0));
    let held = gate.clone();
    let consume = move |_| async move {
        let _permit = held.acquire().await.unwrap();
        ResetCreditOutcome {
            ok: true,
            code: "reset".to_string(),
            windows_reset: Some(1),
            status: Some(200),
            redeem_request_id: "r-1".to_string(),
            error: None,
        }
    };
    never_finishes("a redemption behind a held answer", am.redeem_codex_reset_credit(id, None, consume, || {})).await;

    let mut shutdown = tokio::spawn(proxy.shutdown(Duration::ZERO));
    never_finishes("shutdown while a redemption is running", &mut shutdown).await;
    gate.add_permits(1);
    within("shutdown after the redemption ended", shutdown).await.unwrap();
    let saved: Value = serde_json::from_slice(&std::fs::read(get_quota_cache_path(&path)).unwrap()).unwrap();
    assert_eq!(saved["accounts"][0]["quota"]["codexResetCreditLastOutcome"], "reset", "{saved}");
}

#[tokio::test]
async fn a_dropped_caller_never_drops_the_refresh_itself() {
    let up = RotatingUpstream::start().await;
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Grok);
    cfg.grok_token_url = Some(up.token_url());
    cfg.accounts = vec![account("grok", now_ms() + 120_000)];
    let am = AccountManager::from_config(&cfg);
    let id = am.list_all_accounts()[0].id;

    never_finishes("a refresh behind a held token answer", am.ensure_token_fresh(id, false)).await;
    // A second caller joins the running refresh instead of presenting the spent token.
    never_finishes("a joined refresh", am.ensure_token_fresh_if_matching(id, "at-1")).await;
    up.release();
    wait_until("the refreshed credential in memory", || am.list_all_accounts()[0].credential == "at-2").await;
    assert_eq!(am.list_all_accounts()[0].refresh_token.as_deref(), Some("rt-2"));
    assert_eq!(up.presented(), ["rt-1"]);
}

#[tokio::test]
async fn a_dropped_caller_never_drops_a_reset_credit_redemption() {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
    cfg.accounts = vec![account("codex", now_ms() + 24 * 3_600_000)];
    let am = AccountManager::from_config(&cfg);
    let id = am.list_all_accounts()[0].id;
    let gate = Arc::new(Semaphore::new(0));
    let held = gate.clone();

    never_finishes(
        "a redemption behind a held answer",
        am.redeem_codex_reset_credit(
            id,
            None,
            move |_| async move {
                let _permit = held.acquire().await.unwrap();
                ResetCreditOutcome {
                    ok: true,
                    code: "reset".to_string(),
                    windows_reset: Some(1),
                    status: Some(200),
                    redeem_request_id: "r-1".to_string(),
                    error: None,
                }
            },
            || {},
        ),
    )
    .await;
    assert_eq!(am.codex_reset_credit_reset_at(id), None);
    gate.add_permits(1);
    wait_until("the redemption's outcome", || am.codex_reset_credit_reset_at(id).is_some()).await;
}
