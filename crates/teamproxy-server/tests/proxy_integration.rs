//! End-to-end integration tests for `teamproxy-server` against fake local HTTP/1.1 and h2c upstreams:
//! - 429 exhaustion failover across accounts
//! - Non-idempotent POST 5xx / network disconnect MUST NOT replay (GET DOES fail over)
//! - Mid-stream Korean SSE truncation recovery (framed UTF-8 + synthetic `overloaded_error`)
//! - `/v1/oauth/token` untouched raw relay
//! - BYOK surface isolation, auto-key gen via `/teamproxy/byok/enable`, Claude Code direct byte identity
//! - Control plane (`/teamclaude/status`, `/teamproxy/status`, `/teamproxy/accounts/<n>/*` + 409 `account_changed`)
//! - Tailscale serve remote auth/rejection + header stripping + `409 byok_off` + `start_remote_relay`
//! - Cursor `h2c` prior-knowledge bidirectional stream failover

use base64::Engine;
use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use teamproxy_core::byok::{
    ensure_shared_byok_config, set_shared_byok_basic_auth, CLAUDE_CODE_SYSTEM_MARKER,
};
use teamproxy_core::config::{
    atomic_config_update, load_config, now_ms, save_config_atomic, AccountConfig, ByokConfig, PoolKind, RemoteConfig,
    TeamProxyConfig,
};
use teamproxy_core::providers::cursor::{connect_error_frame, peek_connect_frame, ConnectFramePeek};
use teamproxy_core::server_identity::{
    new_identity_nonce, verify_identity_proof, IDENTITY_PATH, IDENTITY_PROOF_VERSION,
};
use teamproxy_core::tls::build_http_client;
use teamproxy_server::remote::start_remote_relay;
use teamproxy_server::start_proxy_server;
use teamproxy_testkit::{closed_port, never_finishes, raw_http, wait_until, wait_until_async, within, HANG_GUARD};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone)]
struct CapturedReq {
    path: String,
    auth: Option<String>,
    tailscale_seen: bool,
    origin_seen: bool,
    referer: Option<String>,
    x_title: Option<String>,
    user_agent: Option<String>,
    grok_client_version: Option<String>,
    body: Vec<u8>,
}

type FakeReply = std::pin::Pin<Box<dyn std::future::Future<Output = Response<Full<Bytes>>> + Send>>;

async fn spawn_fake_upstream<F>(
    handler: F,
) -> (u16, Arc<Mutex<Vec<CapturedReq>>>, tokio::task::JoinHandle<()>)
where
    F: Fn(&CapturedReq) -> Response<Full<Bytes>> + Send + Sync + 'static,
{
    spawn_fake_upstream_async(move |rec: &CapturedReq| -> FakeReply {
        let reply = handler(rec);
        Box::pin(async move { reply })
    })
    .await
}

/// [`spawn_fake_upstream`] whose handler may await before answering (a request recorded in
/// `captured` first, then held — e.g. until a set of requests has arrived).
async fn spawn_fake_upstream_async<F>(
    handler: F,
) -> (u16, Arc<Mutex<Vec<CapturedReq>>>, tokio::task::JoinHandle<()>)
where
    F: Fn(&CapturedReq) -> FakeReply + Send + Sync + 'static,
{
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = captured.clone();
    let handler = Arc::new(handler);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let cap = cap_clone.clone();
            let handler = handler.clone();
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let cap = cap.clone();
                    let handler = handler.clone();
                    async move {
                        let path = req
                            .uri()
                            .path_and_query()
                            .map(|pq| pq.as_str().to_string())
                            .unwrap_or_else(|| "/".to_string());
                        let auth = req
                            .headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let tailscale_seen = req
                            .headers()
                            .keys()
                            .any(|k| k.as_str().starts_with("tailscale-") || k.as_str() == "x-forwarded-for");
                        let origin_seen = req.headers().contains_key("origin");
                        let referer = req
                            .headers()
                            .get("http-referer")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let x_title = req
                            .headers()
                            .get("x-title")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let user_agent = req
                            .headers()
                            .get("user-agent")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let grok_client_version = req
                            .headers()
                            .get("x-grok-client-version")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let body = req
                            .into_body()
                            .collect()
                            .await
                            .map(|b| b.to_bytes().to_vec())
                            .unwrap_or_default();
                        let rec = CapturedReq {
                            path,
                            auth,
                            tailscale_seen,
                            origin_seen,
                            referer,
                            x_title,
                            user_agent,
                            grok_client_version,
                            body,
                        };
                        cap.lock().unwrap().push(rec.clone());
                        Ok::<_, hyper::Error>(handler(&rec).await)
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    (port, captured, handle)
}

fn isolate_shared_byok(cfg: &mut TeamProxyConfig, dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("teamproxy-byok.json");
    cfg.shared_byok_config = Some(path.to_string_lossy().to_string());
    path
}

/// Control-plane client: the local `/teamproxy/*` surface needs the proxy API key (or the remote
/// token) whenever one is configured (canonical `admitLocalTeamproxy`), so every control call
/// made with this client presents the config's `proxy.apiKey`.
fn control_client(cfg: &TeamProxyConfig) -> reqwest::Client {
    let mut headers = http::HeaderMap::new();
    if let Some(key) = cfg.proxy.api_key.as_deref() {
        headers.insert("x-api-key", key.parse().unwrap());
    }
    reqwest::Client::builder()
        .use_preconfigured_tls(teamproxy_core::tls::build_rustls_client_config(&[b"http/1.1"]))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(HANG_GUARD)
        .default_headers(headers)
        .build()
        .unwrap()
}

/// The Cursor OpenAI lane never spawns a real cursor-agent in tests (a missing binary) and keeps
/// its lane home inside the test's temp dir.
fn hermetic_cursor_lane(cfg: &mut TeamProxyConfig, dir: &tempfile::TempDir) {
    cfg.extra.insert(
        "cursorOpenAI".to_string(),
        json!({
            "bin": dir.path().join("no-such-cursor-agent").to_string_lossy(),
            "dir": dir.path().join("cursor-lane").to_string_lossy(),
        }),
    );
}

fn basic_auth_header(user: &str, pass: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
    format!("Basic {encoded}")
}

fn two_account_anthropic_config(upstream_port: u16) -> TeamProxyConfig {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.proxy.port = 0;
    cfg.proxy.host = Some("127.0.0.1".to_string());
    cfg.proxy.api_key = Some("tc-test-proxy-key-1234567890".to_string());
    cfg.upstream = Some(format!("http://127.0.0.1:{upstream_port}"));
    cfg.active_warmup = Some(false);
    cfg.continuity_mode = Some(false);
    cfg.accounts = vec![
        AccountConfig {
            name: "acct-1".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("anthropic".to_string()),
            account_uuid: Some("uuid-1".to_string()),
            access_token: Some("token-1".to_string()),
            refresh_token: Some("rt-1".to_string()),
            priority: Some(1),
            ..Default::default()
        },
        AccountConfig {
            name: "acct-2".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("anthropic".to_string()),
            account_uuid: Some("uuid-2".to_string()),
            access_token: Some("token-2".to_string()),
            refresh_token: Some("rt-2".to_string()),
            priority: Some(2),
            ..Default::default()
        },
    ];
    cfg
}

#[tokio::test]
async fn exhaustion_429_fails_over_and_post_5xx_never_replays() {
    let (up_port, captured, up_handle) = spawn_fake_upstream(|req| {
        if req.path == "/v1/messages" && req.auth.as_deref() == Some("Bearer token-1") {
            return Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("content-type", "application/json")
                .header("retry-after", "60")
                .header("anthropic-ratelimit-unified-status", "rejected")
                .header("anthropic-ratelimit-unified-5h-utilization", "1.0")
                .body(Full::new(Bytes::from(r#"{"error":{"type":"rate_limit_error"}}"#)))
                .unwrap();
        }
        if req.path == "/v1/boom" {
            return Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(r#"{"error":"boom"}"#)))
                .unwrap();
        }
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(
                json!({ "ok": true, "auth": req.auth }).to_string(),
            )))
            .unwrap()
    })
    .await;

    let tmp_dir = tempfile::tempdir().unwrap();
    let mut cfg = two_account_anthropic_config(up_port);
    isolate_shared_byok(&mut cfg, &tmp_dir);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    // 1. 429 exhaustion on acct-1 fails over cleanly to acct-2 -> 200!
    let resp = client
        .post(format!("{}/v1/messages", proxy.base_url()))
        .header("content-type", "application/json")
        .body(r#"{"model":"claude-sonnet-4","messages":[]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["auth"], "Bearer token-2");

    // 2. Non-idempotent POST hitting 500 MUST NOT replay (strictly 1 upstream hit)!
    captured.lock().unwrap().clear();
    let post_500 = client
        .post(format!("{}/v1/boom", proxy.base_url()))
        .header("content-type", "application/json")
        .body(r#"{"side_effect":true}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(post_500.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let err_json: Value = post_500.json().await.unwrap();
    assert_eq!(err_json["error"]["type"], "overloaded_error");
    assert!(err_json["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Request was not replayed"));
    assert_eq!(captured.lock().unwrap().len(), 1);

    // 3. Untouched `/v1/oauth/token` relay preserves exact body & client auth!
    captured.lock().unwrap().clear();
    let oauth_resp = client
        .post(format!("{}/v1/oauth/token", proxy.base_url()))
        .header("content-type", "application/json")
        .header("authorization", "Bearer client-own-token")
        .body(r#"{"grant_type":"refresh_token","refresh_token":"client-rt"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(oauth_resp.status(), StatusCode::OK);
    {
        let cap_oauth = captured.lock().unwrap();
        assert_eq!(cap_oauth.len(), 1);
        assert_eq!(cap_oauth[0].path, "/v1/oauth/token");
        assert_eq!(cap_oauth[0].auth.as_deref(), Some("Bearer client-own-token"));
        assert_eq!(
            cap_oauth[0].body,
            br#"{"grant_type":"refresh_token","refresh_token":"client-rt"}"#
        );
    }

    proxy.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

#[tokio::test]
async fn midstream_korean_sse_truncation_injects_synthetic_overloaded_error() {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let up_port = listener.local_addr().unwrap().port();
    let up_handle = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut req_buf = vec![0u8; 4096];
        let _ = sock.read(&mut req_buf).await;
        // Send 1 complete Korean SSE frame + half of a second frame, then close without message_stop!
        let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        let _ = sock.write_all(headers.as_bytes()).await;
        let payload = "event: content_block_delta\ndata: {\"text\":\"한글 스트림 테스트\"}\n\nevent: content_block_delta\ndata: {\"half\":";
        let _ = sock.write_all(payload.as_bytes()).await;
        let _ = sock.shutdown().await;
    });

    let tmp_dir = tempfile::tempdir().unwrap();
    let mut cfg = two_account_anthropic_config(up_port);
    isolate_shared_byok(&mut cfg, &tmp_dir);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    let resp = client
        .post(format!("{}/v1/messages", proxy.base_url()))
        .header("content-type", "application/json")
        .body(r#"{"model":"claude-sonnet-4","stream":true}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let text = resp.text().await.unwrap();
    assert!(text.contains("한글 스트림 테스트"));
    // Half frame must NOT leak; synthetic retryable overloaded_error MUST be appended!
    assert!(!text.contains("{\"half\":"));
    assert!(text.contains("event: error\n"));
    assert!(text.contains("\"overloaded_error\""));

    proxy.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

#[tokio::test]
async fn byok_auto_key_control_api_isolation_and_direct_claude_byte_identity() {
    let (up_port, captured, up_handle) = spawn_fake_upstream(|req| {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(
                json!({
                    "path": req.path,
                    "originSeen": req.origin_seen,
                    "body": String::from_utf8_lossy(&req.body),
                })
                .to_string(),
            )))
            .unwrap()
    })
    .await;

    let tmp_dir = tempfile::tempdir().unwrap();
    let cfg_path = tmp_dir.path().join("teamclaude.json");
    let mut cfg = two_account_anthropic_config(up_port);
    isolate_shared_byok(&mut cfg, &tmp_dir);
    teamproxy_core::config::save_config_atomic(&cfg_path, &cfg).unwrap();
    let ctl = control_client(&cfg);

    let proxy = start_proxy_server(cfg, Some(cfg_path.clone()), false)
        .await
        .unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    // The local control surface refuses a caller without the configured proxy key.
    let keyless = client
        .post(format!("{}/teamproxy/byok/enable", proxy.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(keyless.status(), StatusCode::UNAUTHORIZED);

    // 1. Enable BYOK via `/teamproxy/byok/enable` -> auto-generates strong 69-char fixed key!
    let enable_resp: Value = ctl
        .post(format!("{}/teamproxy/byok/enable", proxy.base_url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(enable_resp["ok"], true);
    assert_eq!(enable_resp["enabled"], true);
    assert_eq!(enable_resp["generated"], true);
    let byok_key = enable_resp["apiKey"].as_str().unwrap().to_string();
    assert!(byok_key.starts_with("byok-"));
    assert_eq!(byok_key.len(), 69);

    // 2. Wrong BYOK key -> 401; control plane via BYOK -> 404; OPTIONS preflight -> 204!
    let unauth = client
        .post(format!("{}/byok/v1/messages", proxy.base_url()))
        .header("x-api-key", "wrong-key")
        .body(r#"{"model":"claude-sonnet-4"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let blocked_ctrl = client
        .get(format!("{}/byok//teamclaude/status", proxy.base_url()))
        .header("x-api-key", &byok_key)
        .send()
        .await
        .unwrap();
    assert_eq!(blocked_ctrl.status(), StatusCode::NOT_FOUND);

    let preflight = client
        .request(
            http::Method::OPTIONS,
            format!("{}/byok/v1/messages", proxy.base_url()),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        preflight.headers().get("access-control-allow-origin").unwrap(),
        "*"
    );

    // 3. Valid BYOK request injects Claude Code marker & strips Origin header!
    let byok_ok: Value = client
        .post(format!("{}/byok/v1/messages", proxy.base_url()))
        .header("x-api-key", &byok_key)
        .header("origin", "https://app.example")
        .header("content-type", "application/json")
        .body(r#"{"model":"claude-sonnet-4","system":"Custom user prompt"}"#)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(byok_ok["path"], "/v1/messages");
    assert_eq!(byok_ok["originSeen"], false);
    let forwarded_byok: Value = serde_json::from_str(byok_ok["body"].as_str().unwrap()).unwrap();
    assert_eq!(forwarded_byok["system"][0]["text"], CLAUDE_CODE_SYSTEM_MARKER);
    assert_eq!(forwarded_byok["system"][1]["text"], "Custom user prompt");

    // 3b. Unified `/byok/v1` used by Anthropic SDK (`/byok/v1/v1/messages`) AND bare `/byok/messages` both normalize to `/v1/messages`!
    for alt_path in ["/byok/v1/v1/messages", "/byok/messages"] {
        let alt_ok: Value = client
            .post(format!("{}{alt_path}", proxy.base_url()))
            .header("x-api-key", &byok_key)
            .header("content-type", "application/json")
            .body(r#"{"model":"claude-sonnet-4","system":"Unified test"}"#)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(alt_ok["path"], "/v1/messages", "failed for {alt_path}");
    }

    // 4. Direct Claude Code `/v1/messages` request arrives BYTE-FOR-BYTE IDENTICAL!
    captured.lock().unwrap().clear();
    let exact_raw = br#"{"model":"claude-sonnet-4",  "customSpacing" : 123, "system":"raw"}"#;
    let direct_resp = client
        .post(format!("{}/v1/messages", proxy.base_url()))
        .header("content-type", "application/json")
        .body(exact_raw.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(direct_resp.status(), StatusCode::OK);
    assert_eq!(captured.lock().unwrap()[0].body, exact_raw);

    // 5. Control plane: stale `name` on `/teamproxy/accounts/1/disable` -> 409 `account_changed`;
    //    matching `name` succeeds!
    let stale_resp = ctl
        .post(format!("{}/teamproxy/accounts/1/disable", proxy.base_url()))
        .json(&json!({ "name": "wrong-name" }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_resp.status(), StatusCode::CONFLICT);
    let stale_json: Value = stale_resp.json().await.unwrap();
    assert_eq!(stale_json["error"], "account_changed");

    let disable_ok: Value = ctl
        .post(format!("{}/teamproxy/accounts/1/disable", proxy.base_url()))
        .json(&json!({ "name": "acct-1" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(disable_ok["ok"], true);
    assert_eq!(disable_ok["enabled"], false);

    // Rotate & disable BYOK via control plane.
    let rot: Value = ctl
        .post(format!("{}/teamproxy/byok/rotate", proxy.base_url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(rot["apiKey"].as_str().unwrap(), byok_key);

    let off: Value = ctl
        .post(format!("{}/teamproxy/byok/disable", proxy.base_url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(off["enabled"], false);

    proxy.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

#[tokio::test]
async fn remote_tailscale_auth_stripping_byok_off_and_local_relay() {
    let (up_port, captured, up_handle) = spawn_fake_upstream(|req| {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(
                json!({ "tailscaleSeen": req.tailscale_seen, "auth": req.auth }).to_string(),
            )))
            .unwrap()
    })
    .await;

    let tmp_dir = tempfile::tempdir().unwrap();
    let mut cfg = two_account_anthropic_config(up_port);
    isolate_shared_byok(&mut cfg, &tmp_dir);
    cfg.byok = Some(ByokConfig {
        enabled: Some(false),
        ..Default::default()
    });
    cfg.remote = Some(RemoteConfig {
        enabled: true,
        token: Some("remote-secret-token-abcdef123456".to_string()),
        port: Some(8456),
        allow_logins: vec!["alice@example.com".to_string()],
        extra: Default::default(),
    });
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    // Disallowed Tailscale login -> 403
    let r_403 = client
        .get(format!("{}/teamproxy/status", proxy.base_url()))
        .header("tailscale-user-login", "mallory@evil.com")
        .header("x-api-key", "remote-secret-token-abcdef123456")
        .send()
        .await
        .unwrap();
    assert_eq!(r_403.status(), StatusCode::FORBIDDEN);

    // Allowed login + wrong token -> 401
    let r_401 = client
        .get(format!("{}/teamproxy/status", proxy.base_url()))
        .header("tailscale-user-login", "alice@example.com")
        .header("x-api-key", "bad-token")
        .send()
        .await
        .unwrap();
    assert_eq!(r_401.status(), StatusCode::UNAUTHORIZED);

    // Allowed login + valid token -> 200 on `/teamproxy/status`
    let r_ok = client
        .get(format!("{}/teamproxy/status", proxy.base_url()))
        .header("tailscale-user-login", "alice@example.com")
        .header("x-api-key", "remote-secret-token-abcdef123456")
        .send()
        .await
        .unwrap();
    assert_eq!(r_ok.status(), StatusCode::OK);

    // Remote call to `/byok/v1/messages` when BYOK is off -> 409 `byok_off`
    let r_byok_off = client
        .post(format!("{}/byok/v1/messages", proxy.base_url()))
        .header("tailscale-user-login", "alice@example.com")
        .header("x-api-key", "remote-secret-token-abcdef123456")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r_byok_off.status(), StatusCode::CONFLICT);

    // Remote upstream request strips all Tailscale headers before forwarding!
    captured.lock().unwrap().clear();
    let r_fwd: Value = client
        .post(format!("{}/v1/messages", proxy.base_url()))
        .header("tailscale-user-login", "alice@example.com")
        .header("x-forwarded-for", "100.64.0.1")
        .header("x-api-key", "remote-secret-token-abcdef123456")
        .body(r#"{"model":"claude-sonnet-4"}"#)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r_fwd["tailscaleSeen"], false);

    // Test client-mode local relay (`start_remote_relay`) forwarding to proxy `/teamproxy/status`
    let (relay_port, relay_shut) = start_remote_relay(
        proxy.base_url(),
        "remote-secret-token-abcdef123456".to_string(),
    )
    .await
    .unwrap();
    let relay_status = client
        .get(format!("http://127.0.0.1:{relay_port}/teamproxy/status"))
        .header("tailscale-user-login", "alice@example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(relay_status.status(), StatusCode::OK);
    let _ = relay_shut.send(true);

    proxy.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

#[tokio::test]
async fn cursor_h2c_prior_knowledge_connect_stream_failover() {
    // Fake local h2c upstream server: returns Connect resource_exhausted for token-1,
    // and a real Connect data frame for token-2!
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let h2_up_port = listener.local_addr().unwrap().port();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = attempts.clone();

    let up_handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let attempts = attempts_clone.clone();
            tokio::spawn(async move {
                let Ok(mut conn) = h2::server::handshake(stream).await else {
                    return;
                };
                while let Some(Ok((req, mut respond))) = conn.accept().await {
                    attempts.fetch_add(1, Ordering::Relaxed);
                    let auth = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let resp = Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/connect+proto")
                        .body(())
                        .unwrap();
                    let mut send = respond.send_response(resp, false).unwrap();
                    if auth == "Bearer cur-tok-1" {
                        let err = connect_error_frame("resource_exhausted", "cursor quota full");
                        let _ = send.send_data(Bytes::from(err), true);
                    } else {
                        // Connect data frame: flags=0x00, 4-byte BE len, payload
                        let msg = b"hello-from-cursor-2";
                        let mut frame = Vec::with_capacity(5 + msg.len());
                        frame.push(0x00);
                        frame.extend_from_slice(&(msg.len() as u32).to_be_bytes());
                        frame.extend_from_slice(msg);
                        let _ = send.send_data(Bytes::from(frame), true);
                    }
                }
            });
        }
    });

    let tmp_dir = tempfile::tempdir().unwrap();
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Cursor);
    isolate_shared_byok(&mut cfg, &tmp_dir);
    hermetic_cursor_lane(&mut cfg, &tmp_dir);
    cfg.proxy.port = 0;
    cfg.proxy.host = Some("127.0.0.1".to_string());
    cfg.proxy.api_key = Some("tc-cursor-key-1234567890".to_string());
    cfg.upstream = Some(format!("http://127.0.0.1:{h2_up_port}"));
    cfg.cursor_agent_upstream = Some(format!("http://127.0.0.1:{h2_up_port}"));
    cfg.accounts = vec![
        AccountConfig {
            name: "cursor-1".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("cursor".to_string()),
            account_uuid: Some("cu-1".to_string()),
            access_token: Some("cur-tok-1".to_string()),
            priority: Some(1),
            ..Default::default()
        },
        AccountConfig {
            name: "cursor-2".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("cursor".to_string()),
            account_uuid: Some("cu-2".to_string()),
            access_token: Some("cur-tok-2".to_string()),
            priority: Some(2),
            ..Default::default()
        },
    ];

    let proxy = start_proxy_server(cfg, None, false).await.unwrap();

    // Connect with raw HTTP/2 prior knowledge (`PRI * HTTP/2.0...`) directly to proxy port!
    let tcp = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], proxy.port)))
        .await
        .unwrap();
    let (mut h2_client, h2_conn) = h2::client::handshake(tcp).await.unwrap();
    let conn_task = tokio::spawn(async move {
        let _ = h2_conn.await;
    });

    let req = Request::builder()
        .method(http::Method::POST)
        .uri(format!(
            "http://localhost:{}/agent.v1.AgentService/Run",
            proxy.port
        ))
        .header("content-type", "application/connect+proto")
        .body(())
        .unwrap();
    let (resp_fut, mut send_stream) = h2_client.send_request(req, false).unwrap();
    send_stream
        .send_data(Bytes::from_static(b"\x00\x00\x00\x00\x02{}"), true)
        .unwrap();

    let resp = resp_fut.await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut recv = resp.into_body();
    let mut all = Vec::new();
    while let Some(Ok(chunk)) = recv.data().await {
        all.extend_from_slice(&chunk);
    }
    assert_eq!(peek_connect_frame(&all, "gzip"), Some(ConnectFramePeek::DataMessage));
    assert!(String::from_utf8_lossy(&all).contains("hello-from-cursor-2"));
    assert_eq!(attempts.load(Ordering::Relaxed), 2);

    conn_task.abort();
    proxy.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

#[tokio::test]
async fn gateway_pool_presets_url_join_openrouter_quota_and_429_failover() {
    let (up_port, captured, up_handle) = spawn_fake_upstream(|req| {
        if req.path == "/api/v1/key" {
            let body = if req.auth.as_deref() == Some("Bearer or-key-1") {
                r#"{"data":{"label":"or-1","usage":15.0,"limit":50.0,"limit_remaining":35.0,"is_free_tier":false}}"#
            } else {
                r#"{"data":{"label":"or-2","usage":5.0,"limit":100.0,"limit_remaining":95.0,"is_free_tier":false}}"#
            };
            return Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(body)))
                .unwrap();
        }
        if req.auth.as_deref() == Some("Bearer or-key-1") {
            return Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("retry-after", "60")
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from_static(
                    br#"{"error":{"message":"rate limited on key 1"}}"#,
                )))
                .unwrap();
        }
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from_static(
                br#"{"id":"chatcmpl-gw","choices":[{"message":{"content":"ok-gw"}}]}"#,
            )))
            .unwrap()
    })
    .await;

    let tmp_dir = tempfile::tempdir().unwrap();
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Gateway);
    isolate_shared_byok(&mut cfg, &tmp_dir);
    cfg.proxy.port = 0;
    cfg.openrouter_key_url = Some(format!("http://127.0.0.1:{up_port}/api/v1/key"));
    cfg.accounts = vec![
        AccountConfig {
            name: "or-1".to_string(),
            account_type: "apikey".to_string(),
            provider: Some("gateway".to_string()),
            api_key: Some("or-key-1".to_string()),
            enabled: Some(true),
            priority: Some(1),
            gateway_preset: Some("openrouter".to_string()),
            // Ends with `/api/v1` — MUST NOT become `/api/v1/v1/chat/completions`!
            base_url: Some(format!("http://127.0.0.1:{up_port}/api/v1")),
            http_referer: Some("https://suyalabs.com".to_string()),
            x_title: Some("TeamProxyTest".to_string()),
            ..Default::default()
        },
        AccountConfig {
            name: "og-2".to_string(),
            account_type: "apikey".to_string(),
            provider: Some("gateway".to_string()),
            api_key: Some("og-key-2".to_string()),
            enabled: Some(true),
            priority: Some(2),
            gateway_preset: Some("opengateway".to_string()),
            base_url: Some(format!("http://127.0.0.1:{up_port}")),
            ..Default::default()
        },
    ];

    let ctl = control_client(&cfg);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    // 1. POST /v1/chat/completions hits or-1 (429) -> immediately fails over to og-2 (200).
    let resp = client
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", proxy.port))
        .header("content-type", "application/json")
        .header("authorization", "Bearer client-dummy")
        .body(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.text().await.unwrap().contains("ok-gw"));

    {
        let caps = captured.lock().unwrap();
        let chat_reqs: Vec<&CapturedReq> = caps.iter().filter(|r| r.path != "/api/v1/key").collect();
        assert_eq!(chat_reqs.len(), 2);
        // Key #1: OpenRouter `/api/v1` + `/v1/chat/completions` -> `/api/v1/chat/completions` (NO `/v1/v1`!)
        assert_eq!(chat_reqs[0].path, "/api/v1/chat/completions");
        assert_eq!(chat_reqs[0].auth.as_deref(), Some("Bearer or-key-1"));
        assert_eq!(chat_reqs[0].referer.as_deref(), Some("https://suyalabs.com"));
        assert_eq!(chat_reqs[0].x_title.as_deref(), Some("TeamProxyTest"));
        // Key #2: OpenGateway base + `/v1/chat/completions` -> `/v1/chat/completions`
        assert_eq!(chat_reqs[1].path, "/v1/chat/completions");
        assert_eq!(chat_reqs[1].auth.as_deref(), Some("Bearer og-key-2"));
        assert!(chat_reqs[1].referer.is_none());
    }

    // 2. Reload polls OpenRouter `/api/v1/key` and populates `gatewayCredit` + `weekly` utilization.
    let reload = ctl
        .post(format!("http://127.0.0.1:{}/teamproxy/reload", proxy.port))
        .send()
        .await
        .unwrap();
    assert_eq!(reload.status(), StatusCode::OK);

    let st: Value = ctl
        .get(format!("http://127.0.0.1:{}/teamproxy/status", proxy.port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["pool"], "gateway");
    assert_eq!(st["accounts"][0]["gatewayPreset"], "openrouter");
    assert_eq!(st["accounts"][0]["gatewayCredit"]["usage"], 15.0);
    assert_eq!(st["accounts"][0]["gatewayCredit"]["limit"], 50.0);
    assert_eq!(st["accounts"][0]["gatewayCredit"]["limitRemaining"], 35.0);
    assert_eq!(st["accounts"][0]["weekly"]["pct"], 30);

    proxy.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

#[tokio::test]
async fn non_anthropic_byok_preserves_body_bytes_without_claude_marker() {
    let (up_port, captured, up_handle) = spawn_fake_upstream(|_| {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from_static(br#"{"ok":true}"#)))
            .unwrap()
    })
    .await;

    // Test both Gateway (single-account default minUsable=1) and Codex (2 accounts).
    let mut gw_cfg = TeamProxyConfig::create_default(PoolKind::Gateway);
    gw_cfg.proxy.port = 0;
    gw_cfg.accounts = vec![AccountConfig {
        name: "gw-1".to_string(),
        account_type: "apikey".to_string(),
        provider: Some("gateway".to_string()),
        api_key: Some("gw-secret-key".to_string()),
        enabled: Some(true),
        gateway_preset: Some("custom".to_string()),
        base_url: Some(format!("http://127.0.0.1:{up_port}/v1")),
        ..Default::default()
    }];

    let tmp_dir = tempfile::tempdir().unwrap();
    isolate_shared_byok(&mut gw_cfg, &tmp_dir);
    let cfg_path = tmp_dir.path().join("teamgateway.json");
    teamproxy_core::config::save_config_atomic(&cfg_path, &gw_cfg).unwrap();
    let ctl = control_client(&gw_cfg);

    let proxy = start_proxy_server(gw_cfg, Some(cfg_path), false)
        .await
        .unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    // 1. Enable BYOK -> auto-generates 69-char CSPRNG fixed key.
    let enable_json: Value = ctl
        .post(format!(
            "http://127.0.0.1:{}/teamproxy/byok/enable",
            proxy.port
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(enable_json["ok"], true);
    assert_eq!(enable_json["generated"], true);
    let byok_key = enable_json["apiKey"].as_str().unwrap().to_string();
    assert_eq!(byok_key.len(), 69);

    // 2. OPTIONS preflight responds 204 locally without hitting upstream.
    let preflight = client
        .request(
            http::Method::OPTIONS,
            format!("http://127.0.0.1:{}/byok/v1/chat/completions", proxy.port),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
    assert!(captured.lock().unwrap().is_empty());

    // 3. Missing BYOK key -> 401 Unauthorized.
    let unauth = client
        .post(format!(
            "http://127.0.0.1:{}/byok/v1/chat/completions",
            proxy.port
        ))
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"ping"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 4. Valid BYOK key + browser headers -> 200 OK, browser headers stripped,
    //    AND body bytes are 100% byte-identical with ZERO Claude Code marker injected!
    let raw_payload =
        br#"{"model":"gpt-4o","messages":[{"role":"user","content":"hello without claude marker"}]}"#;
    let ok_resp = client
        .post(format!(
            "http://127.0.0.1:{}/byok/v1/chat/completions",
            proxy.port
        ))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {byok_key}"))
        .header("origin", "https://external-app.example")
        .header("sec-fetch-site", "cross-site")
        .body(raw_payload.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);

    {
        let caps = captured.lock().unwrap();
        assert_eq!(caps.len(), 1);
        assert_eq!(caps[0].path, "/v1/chat/completions");
        assert!(!caps[0].origin_seen);
        assert_eq!(caps[0].body, raw_payload);
        assert!(!String::from_utf8_lossy(&caps[0].body).contains(CLAUDE_CODE_SYSTEM_MARKER));
    }

    // 5. Bare `/byok/chat/completions` and duplicate `/byok/v1/v1/chat/completions` both
    //    normalize cleanly to `/v1/chat/completions` with byte-identical payload!
    for alt_path in ["/byok/chat/completions", "/byok/v1/v1/chat/completions"] {
        captured.lock().unwrap().clear();
        let resp = client
            .post(format!("http://127.0.0.1:{}{alt_path}", proxy.port))
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {byok_key}"))
            .body(raw_payload.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "failed for {alt_path}");
        let caps = captured.lock().unwrap();
        assert_eq!(caps.len(), 1);
        assert_eq!(caps[0].path, "/v1/chat/completions", "failed for {alt_path}");
        assert_eq!(caps[0].body, raw_payload);
    }

    proxy.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

#[tokio::test]
async fn agy_reload_measures_quota_with_token_refreshed_in_same_pass() {
    let (up_port, captured, up_handle) = spawn_fake_upstream(|req| {
        let (status, body) = if req.path == "/token" {
            (StatusCode::OK, r#"{"access_token":"agy-new","expires_in":3600}"#)
        } else if req.auth.as_deref() == Some("Bearer agy-new") {
            (StatusCode::OK, r#"{"groups":[]}"#)
        } else {
            (StatusCode::UNAUTHORIZED, r#"{"error":"stale token"}"#)
        };
        Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body)))
            .unwrap()
    })
    .await;

    let tmp_dir = tempfile::tempdir().unwrap();
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
    isolate_shared_byok(&mut cfg, &tmp_dir);
    cfg.proxy.port = 0;
    hermetic_agy_client(&mut cfg, up_port);
    cfg.agy_upstream = Some(format!("http://127.0.0.1:{up_port}"));
    cfg.agy_token_url = Some(format!("http://127.0.0.1:{up_port}/token"));
    cfg.agy_oauth_client_id = Some("cid".to_string());
    cfg.agy_oauth_client_secret = Some("csec".to_string());
    cfg.accounts = vec![AccountConfig {
        name: "agy-1".to_string(),
        account_type: "oauth".to_string(),
        provider: Some("agy".to_string()),
        access_token: Some("agy-old".to_string()),
        refresh_token: Some("agy-rt".to_string()),
        expires_at: Some(1_000),
        enabled: Some(true),
        ..Default::default()
    }];

    let ctl = control_client(&cfg);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let res: Value = ctl
        .post(format!("http://127.0.0.1:{}/teamproxy/reload", proxy.port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(res["measured"], 1, "reload result: {res}");
    assert!(captured.lock().unwrap().iter().all(|r| r.auth.as_deref() != Some("Bearer agy-old")));

    proxy.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

#[tokio::test]
async fn pool_status_aliases_and_remote_byok_all_paths_and_relay_status_interop() {
    let (up_port, captured, up_handle) = spawn_fake_upstream(|req| {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(
                json!({ "ok": true, "path": req.path }).to_string(),
            )))
            .unwrap()
    })
    .await;

    let tmp_dir = tempfile::tempdir().unwrap();
    let mut cfg = two_account_anthropic_config(up_port);
    isolate_shared_byok(&mut cfg, &tmp_dir);
    cfg.remote = Some(RemoteConfig {
        enabled: true,
        token: Some("remote-token-interop-1234567890".to_string()),
        port: Some(8456),
        allow_logins: vec!["alice@example.com".to_string()],
        extra: Default::default(),
    });
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    // 1. All pool-specific local control status aliases resolve locally without hitting upstream.
    for path in [
        "/teamclaude/status",
        "/teamcodex/status",
        "/teamagy/status",
        "/teamgrok/status",
        "/teamcursor/status",
        "/teambuild/status",
        "/teamgateway/status",
    ] {
        let resp = client
            .get(format!("{}{}", proxy.base_url(), path))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "local status alias failed: {path}");
        let val: Value = resp.json().await.unwrap();
        assert_eq!(val["totalCount"], 2, "missing totalCount on {path}: {val}");
    }
    assert!(captured.lock().unwrap().is_empty());

    // 2. Enable BYOK over remote Tailscale control plane (`POST /teamproxy/byok/enable`).
    let enable_resp = client
        .post(format!("{}/teamproxy/byok/enable", proxy.base_url()))
        .header("tailscale-user-login", "alice@example.com")
        .header("x-api-key", "remote-token-interop-1234567890")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(enable_resp.status(), StatusCode::OK);
    let enable_json: Value = enable_resp.json().await.unwrap();
    assert_eq!(enable_json["enabled"], true);

    // 3. Remote relay (`start_remote_relay`) translates local `/teamclaude/status` and
    //    auto-fills BYOK key on remote server for BOTH `GET /byok/v1/models` and `POST /byok/v1/messages`.
    let (relay_port, relay_shut) = start_remote_relay(
        proxy.base_url(),
        "remote-token-interop-1234567890".to_string(),
    )
    .await
    .unwrap();

    let st_resp: Value = client
        .get(format!("http://127.0.0.1:{relay_port}/teamclaude/status"))
        .header("tailscale-user-login", "alice@example.com")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st_resp["totalCount"], 2, "relay status missing totalCount: {st_resp}");
    assert_eq!(st_resp["usableCount"], 2, "relay status missing usableCount: {st_resp}");

    let models_resp = client
        .get(format!("http://127.0.0.1:{relay_port}/byok/v1/models?limit=10"))
        .header("tailscale-user-login", "alice@example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(models_resp.status(), StatusCode::OK);
    let models_body: Value = models_resp.json().await.unwrap();
    assert_eq!(models_body["path"], "/v1/models?limit=10");

    let msg_resp = client
        .post(format!("http://127.0.0.1:{relay_port}/byok/v1/messages"))
        .header("tailscale-user-login", "alice@example.com")
        .header("content-type", "application/json")
        .body(r#"{"model":"claude-sonnet-4","messages":[]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(msg_resp.status(), StatusCode::OK);
    let msg_body: Value = msg_resp.json().await.unwrap();
    assert_eq!(msg_body["path"], "/v1/messages");

    let _ = relay_shut.send(true);
    proxy.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

#[tokio::test]
async fn agy_injects_antigravity_user_agent_for_third_party_clients() {
    let (up_port, captured, up_handle) = spawn_fake_upstream(|req| {
        let ua = req.user_agent.as_deref().unwrap_or("");
        if !ua.to_ascii_lowercase().starts_with("antigravity/") {
            return Response::builder()
                .status(StatusCode::FORBIDDEN)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(r#"{"error":{"code":403,"status":"PERMISSION_DENIED"}}"#)))
                .unwrap();
        }
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(r#"{"models":{}}"#)))
            .unwrap()
    })
    .await;

    let tmp_dir = tempfile::tempdir().unwrap();
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
    isolate_shared_byok(&mut cfg, &tmp_dir);
    cfg.proxy.port = 0;
    hermetic_agy_client(&mut cfg, up_port);
    cfg.agy_upstream = Some(format!("http://127.0.0.1:{up_port}"));
    cfg.accounts = vec![AccountConfig {
        name: "agy-1".to_string(),
        account_type: "oauth".to_string(),
        provider: Some("agy".to_string()),
        access_token: Some("agy-valid".to_string()),
        expires_at: Some(9_999_999_999_999),
        enabled: Some(true),
        ..Default::default()
    }];

    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    // Third-party client (like Suya AI Studio) sends a non-antigravity User-Agent.
    let resp = client
        .post(format!("{}/v1internal:fetchAvailableModels", proxy.base_url()))
        .header("content-type", "application/json")
        .header("user-agent", "suya-ai-studio/0.2.1")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let seen_ua = captured.lock().unwrap()[0]
        .user_agent
        .clone()
        .unwrap_or_default();
    assert!(
        seen_ua.to_ascii_lowercase().starts_with("antigravity/"),
        "expected antigravity UA, got {seen_ua}"
    );

    proxy.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

#[tokio::test]
async fn agy_metadata_prefers_usable_gemini_account_and_preserves_dropped_models() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use teamproxy_core::providers::agy::{AgyGroupQuota, AgyGroups, AgyWindow};

    let call_num = Arc::new(AtomicUsize::new(0));
    let call_num_up = call_num.clone();
    let (up_port, captured, up_handle) = spawn_fake_upstream(move |_req| {
        let n = call_num_up.fetch_add(1, Ordering::SeqCst);
        let payload = if n == 0 {
            json!({
                "models": {
                    "gemini-4-neon-high": {
                        "displayName": "Gemini 4 Neon (High)",
                        "model": "MODEL_PLACEHOLDER_M532",
                        "quotaInfo": { "remainingFraction": 0.65 }
                    },
                    "gemini-3-flash": {
                        "displayName": "Gemini 3 Flash",
                        "model": "MODEL_PLACEHOLDER_M18",
                        "quotaInfo": { "remainingFraction": 0.80 }
                    }
                }
            })
        } else {
            // Upstream transiently omits M532 while updating flash quota.
            json!({
                "models": {
                    "gemini-3-flash": {
                        "displayName": "Gemini 3 Flash",
                        "model": "MODEL_PLACEHOLDER_M18",
                        "quotaInfo": { "remainingFraction": 0.50 }
                    }
                }
            })
        };
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(payload.to_string())))
            .unwrap()
    })
    .await;

    let tmp_dir = tempfile::tempdir().unwrap();
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
    isolate_shared_byok(&mut cfg, &tmp_dir);
    cfg.proxy.port = 0;
    hermetic_agy_client(&mut cfg, up_port);
    cfg.agy_upstream = Some(format!("http://127.0.0.1:{up_port}"));
    cfg.accounts = vec![
        AccountConfig {
            name: "agy-exhausted".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("agy".to_string()),
            access_token: Some("agy-tok-1".to_string()),
            expires_at: Some(9_999_999_999_999),
            enabled: Some(true),
            ..Default::default()
        },
        AccountConfig {
            name: "agy-healthy".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("agy".to_string()),
            access_token: Some("agy-tok-2".to_string()),
            expires_at: Some(9_999_999_999_999),
            enabled: Some(true),
            ..Default::default()
        },
    ];

    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let future_reset = teamproxy_core::config::now_ms() + 3_600_000;
    let accts = proxy.account_manager.list_all_accounts();
    let id1 = accts.iter().find(|a| a.name == "agy-exhausted").unwrap().id;
    let id2 = accts.iter().find(|a| a.name == "agy-healthy").unwrap().id;

    // Account 1: Gemini weekly 99.5% exhausted (3p still free); Account 2: Gemini 20% usable.
    proxy.account_manager.update_agy_quota(
        id1,
        AgyGroups {
            gemini: AgyGroupQuota {
                five_hour: AgyWindow { utilization: Some(0.0), reset: Some(future_reset) },
                weekly: AgyWindow { utilization: Some(0.995), reset: Some(future_reset) },
                ..Default::default()
            },
            third_party: AgyGroupQuota {
                five_hour: AgyWindow::default(),
                weekly: AgyWindow { utilization: Some(0.01), reset: Some(future_reset) },
                ..Default::default()
            },
        },
        None,
    );
    proxy.account_manager.update_agy_quota(
        id2,
        AgyGroups {
            gemini: AgyGroupQuota {
                five_hour: AgyWindow { utilization: Some(0.20), reset: Some(future_reset) },
                weekly: AgyWindow { utilization: Some(0.20), reset: Some(future_reset) },
                ..Default::default()
            },
            third_party: AgyGroupQuota::default(),
        },
        None,
    );

    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    // 1. First fetchAvailableModels must route to agy-healthy (Bearer agy-tok-2), NOT exhausted acct1.
    let r1 = client
        .post(format!("{}/v1internal:fetchAvailableModels", proxy.base_url()))
        .header("content-type", "application/json")
        .header("user-agent", "antigravity/cli/1.5.26")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let b1: Value = r1.json().await.unwrap();
    assert_eq!(b1["models"]["gemini-4-neon-high"]["model"], "MODEL_PLACEHOLDER_M532");
    assert_eq!(
        captured.lock().unwrap()[0].auth.as_deref(),
        Some("Bearer agy-tok-2")
    );

    // 2. Second fetchAvailableModels drops M532 upstream; proxy must preserve it & keep fresh flash quota.
    let r2 = client
        .post(format!("{}/v1internal:fetchAvailableModels", proxy.base_url()))
        .header("content-type", "application/json")
        .header("user-agent", "antigravity/cli/1.5.26")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let b2: Value = r2.json().await.unwrap();
    assert_eq!(b2["models"]["gemini-4-neon-high"]["model"], "MODEL_PLACEHOLDER_M532");
    assert_eq!(b2["models"]["gemini-3-flash"]["quotaInfo"]["remainingFraction"], 0.50);

    // 3. Even if every account's Gemini quota is exhausted, metadata calls fall back cleanly (never 429)
    //    so 3p Claude/GPT sessions still work.
    proxy.account_manager.update_agy_quota(
        id2,
        AgyGroups {
            gemini: AgyGroupQuota {
                five_hour: AgyWindow { utilization: Some(0.0), reset: Some(future_reset) },
                weekly: AgyWindow { utilization: Some(0.995), reset: Some(future_reset) },
                ..Default::default()
            },
            third_party: AgyGroupQuota::default(),
        },
        None,
    );
    let r3 = client
        .post(format!("{}/v1internal:fetchAvailableModels", proxy.base_url()))
        .header("content-type", "application/json")
        .header("user-agent", "antigravity/cli/1.5.26")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::OK);
    let b3: Value = r3.json().await.unwrap();
    assert_eq!(b3["models"]["gemini-4-neon-high"]["model"], "MODEL_PLACEHOLDER_M532");

    proxy.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

#[tokio::test]
async fn all_six_pools_unified_byok_single_account_master_key_and_basic_auth() {
    let (up_port, captured, up_handle) = spawn_fake_upstream(|req| {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(
                json!({
                    "ok": true,
                    "path": req.path,
                    "auth": req.auth,
                    "originSeen": req.origin_seen,
                    "userAgent": req.user_agent,
                    "body": String::from_utf8_lossy(&req.body),
                })
                .to_string(),
            )))
            .unwrap()
    })
    .await;

    let tmp_dir = tempfile::tempdir().unwrap();
    let shared_path = tmp_dir.path().join("teamproxy-byok.json");
    let shared_cfg = ensure_shared_byok_config(&shared_path).unwrap();
    let master_key = shared_cfg.api_key.clone();
    set_shared_byok_basic_auth(&shared_path, "byok-user", "byok-pass-2026").unwrap();
    let basic_auth = basic_auth_header("byok-user", "byok-pass-2026");
    let shared_path_str = shared_path.to_string_lossy().to_string();

    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    // 1. Claude (Anthropic) — 1 account, marker injection + Origin strip + master key & Basic Auth
    {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.proxy.port = 0;
        cfg.proxy.host = Some("127.0.0.1".to_string());
        cfg.upstream = Some(format!("http://127.0.0.1:{up_port}"));
        cfg.active_warmup = Some(false);
        cfg.shared_byok_config = Some(shared_path_str.clone());
        cfg.accounts = vec![AccountConfig {
            name: "claude-solo".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("anthropic".to_string()),
            access_token: Some("claude-solo-tok".to_string()),
            enabled: Some(true),
            ..Default::default()
        }];
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();

        let r_key: Value = client
            .post(format!("{}/byok/v1/messages", proxy.base_url()))
            .header("x-api-key", &master_key)
            .header("origin", "https://external.example")
            .header("content-type", "application/json")
            .body(r#"{"model":"claude-sonnet-4","system":"Solo prompt"}"#)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(r_key["path"], "/v1/messages");
        assert_eq!(r_key["originSeen"], false);
        let fwd_body: Value = serde_json::from_str(r_key["body"].as_str().unwrap()).unwrap();
        assert_eq!(fwd_body["system"][0]["text"], CLAUDE_CODE_SYSTEM_MARKER);
        assert_eq!(fwd_body["system"][1]["text"], "Solo prompt");

        let r_basic = client
            .post(format!("{}/byok/v1/messages", proxy.base_url()))
            .header("authorization", &basic_auth)
            .header("content-type", "application/json")
            .body(r#"{"model":"claude-sonnet-4","messages":[]}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(r_basic.status(), StatusCode::OK);

        let r_bad = client
            .post(format!("{}/byok/v1/messages", proxy.base_url()))
            .header("x-api-key", "wrong-key")
            .body(r#"{"model":"claude-sonnet-4"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(r_bad.status(), StatusCode::UNAUTHORIZED);

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    // 2. Codex — 1 account, upstream ends with `/backend-api/codex`
    //    `/byok/v1/responses` -> `/backend-api/codex/responses` (NOT `/v1/responses`!)
    //    `/byok/v1/models` -> `/backend-api/codex/models`
    //    Direct CLI `POST /codex/responses` -> `/backend-api/codex/responses`
    {
        captured.lock().unwrap().clear();
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        cfg.proxy.port = 0;
        cfg.proxy.host = Some("127.0.0.1".to_string());
        cfg.upstream = Some(format!("http://127.0.0.1:{up_port}/backend-api/codex"));
        cfg.active_warmup = Some(false);
        cfg.continuity_mode = Some(false);
        cfg.shared_byok_config = Some(shared_path_str.clone());
        cfg.accounts = vec![AccountConfig {
            name: "codex-solo".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("codex".to_string()),
            access_token: Some("codex-solo-tok".to_string()),
            account_id: Some("acct-codex-1".to_string()),
            enabled: Some(true),
            ..Default::default()
        }];
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();

        let raw_codex = br#"{"model":"gpt-5","input":"hello codex"}"#;
        let r_resp: Value = client
            .post(format!("{}/byok/v1/responses", proxy.base_url()))
            .header("authorization", format!("Bearer {master_key}"))
            .header("content-type", "application/json")
            .body(raw_codex.to_vec())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(r_resp["path"], "/backend-api/codex/responses");
        assert_eq!(r_resp["body"].as_str().unwrap().as_bytes(), raw_codex);

        let r_models: Value = client
            .get(format!("{}/byok/v1/models", proxy.base_url()))
            .header("authorization", &basic_auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(r_models["path"], "/backend-api/codex/models");

        // Direct CLI path regression check
        let r_cli: Value = client
            .post(format!("{}/codex/responses", proxy.base_url()))
            .header("content-type", "application/json")
            .body(raw_codex.to_vec())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(r_cli["path"], "/backend-api/codex/responses");

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    // 3. Agy — 1 account, `/byok/v1/v1internal:generateContent`,
    //    `/byok/v1/v1internal:fetchAvailableModels`, `/byok/v1internal:generateContent`
    //    all normalize to `/v1internal:...`, auto-inject `antigravity/...` UA, and rewrite `project`!
    {
        captured.lock().unwrap().clear();
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
        cfg.proxy.port = 0;
        cfg.proxy.host = Some("127.0.0.1".to_string());
        hermetic_agy_client(&mut cfg, up_port);
        cfg.agy_upstream = Some(format!("http://127.0.0.1:{up_port}"));
        cfg.active_warmup = Some(false);
        cfg.shared_byok_config = Some(shared_path_str.clone());
        cfg.accounts = vec![AccountConfig {
            name: "agy-solo".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("agy".to_string()),
            access_token: Some("agy-solo-tok".to_string()),
            project_id: Some("proj-agy-rewritten".to_string()),
            expires_at: Some(9_999_999_999_999),
            enabled: Some(true),
            ..Default::default()
        }];
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();

        for (req_path, auth_hdr) in [
            ("/byok/v1/v1internal:generateContent", format!("Bearer {master_key}")),
            ("/byok/v1internal:generateContent", basic_auth.clone()),
        ] {
            let r: Value = client
                .post(format!("{}{req_path}", proxy.base_url()))
                .header("authorization", auth_hdr)
                .header("user-agent", "third-party-sdk/1.0")
                .header("content-type", "application/json")
                .body(r#"{"model":"gemini-3-flash","project":"client-proj","request":{}}"#)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(r["path"], "/v1internal:generateContent", "path={req_path}");
            assert!(
                r["userAgent"]
                    .as_str()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .starts_with("antigravity/"),
                "expected antigravity UA for {req_path}, got {}",
                r["userAgent"]
            );
            let fwd: Value = serde_json::from_str(r["body"].as_str().unwrap()).unwrap();
            assert_eq!(fwd["project"], "proj-agy-rewritten");
        }

        let r_fetch: Value = client
            .post(format!(
                "{}/byok/v1/v1internal:fetchAvailableModels",
                proxy.base_url()
            ))
            .header("x-api-key", &master_key)
            .header("user-agent", "third-party-sdk/1.0")
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(r_fetch["path"], "/v1internal:fetchAvailableModels");
        assert!(r_fetch["userAgent"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase()
            .starts_with("antigravity/"));

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    // 4. Grok — 1 account, `/byok/v1/responses` & `/byok/v1/models`, body untouched
    {
        captured.lock().unwrap().clear();
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Grok);
        cfg.proxy.port = 0;
        cfg.proxy.host = Some("127.0.0.1".to_string());
        cfg.grok_upstream = Some(format!("http://127.0.0.1:{up_port}"));
        cfg.active_warmup = Some(false);
        cfg.shared_byok_config = Some(shared_path_str.clone());
        cfg.accounts = vec![AccountConfig {
            name: "grok-solo".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("grok".to_string()),
            access_token: Some("grok-solo-tok".to_string()),
            expires_at: Some(9_999_999_999_999),
            enabled: Some(true),
            ..Default::default()
        }];
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();

        let raw_grok = br#"{"model":"grok-4",  "input":"unchanged"}"#;
        let r_resp: Value = client
            .post(format!("{}/byok/v1/responses", proxy.base_url()))
            .header("x-api-key", &master_key)
            .header("content-type", "application/json")
            .body(raw_grok.to_vec())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(r_resp["path"], "/v1/responses");
        assert_eq!(r_resp["body"].as_str().unwrap().as_bytes(), raw_grok);

        let r_models: Value = client
            .get(format!("{}/byok/v1/models", proxy.base_url()))
            .header("authorization", &basic_auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(r_models["path"], "/v1/models");

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    // 5. Cursor (Build) — 1 account, `/byok/v1/models` 200 OK, `/byok/v1/chat/completions`
    //    reaches the OpenAI lane (no cursor-agent here → 503 naming it),
    //    `/byok/teamcursor-lane` & `/byok/openai/v1/models` 404!
    {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Cursor);
        hermetic_cursor_lane(&mut cfg, &tmp_dir);
        cfg.proxy.port = 0;
        cfg.proxy.host = Some("127.0.0.1".to_string());
        cfg.upstream = Some(format!("http://127.0.0.1:{up_port}"));
        cfg.active_warmup = Some(false);
        cfg.shared_byok_config = Some(shared_path_str.clone());
        cfg.accounts = vec![AccountConfig {
            name: "cursor-solo".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("cursor".to_string()),
            access_token: Some("cursor-solo-tok".to_string()),
            enabled: Some(true),
            ..Default::default()
        }];
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();

        // The BYOK key admits the request onto the OpenAI lane; with no cursor-agent installed the
        // lane answers 503 naming it (the model list comes from `cursor-agent --list-models`).
        let r_models = client
            .get(format!("{}/byok/v1/models", proxy.base_url()))
            .header("x-api-key", &master_key)
            .send()
            .await
            .unwrap();
        assert_eq!(r_models.status(), StatusCode::SERVICE_UNAVAILABLE);
        let models_json: Value = r_models.json().await.unwrap();
        assert!(models_json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cursor-agent"));

        let r_chat = client
            .post(format!("{}/byok/v1/chat/completions", proxy.base_url()))
            .header("authorization", &basic_auth)
            .header("content-type", "application/json")
            .body(r#"{"model":"auto","messages":[{"role":"user","content":"hi"}]}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(r_chat.status(), StatusCode::SERVICE_UNAVAILABLE);
        let chat_json: Value = r_chat.json().await.unwrap();
        assert!(chat_json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cursor-agent"));

        for blocked in ["/byok/teamcursor-lane", "/byok/openai/v1/models"] {
            let r_blocked = client
                .get(format!("{}{blocked}", proxy.base_url()))
                .header("x-api-key", &master_key)
                .send()
                .await
                .unwrap();
            assert_eq!(
                r_blocked.status(),
                StatusCode::NOT_FOUND,
                "expected 404 for {blocked}"
            );
        }

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    // 6. Gateway — 1 account, `/byok/v1/chat/completions` via master key & Basic Auth
    {
        captured.lock().unwrap().clear();
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Gateway);
        cfg.proxy.port = 0;
        cfg.proxy.host = Some("127.0.0.1".to_string());
        cfg.active_warmup = Some(false);
        cfg.shared_byok_config = Some(shared_path_str.clone());
        cfg.accounts = vec![AccountConfig {
            name: "gw-solo".to_string(),
            account_type: "apikey".to_string(),
            provider: Some("gateway".to_string()),
            api_key: Some("gw-solo-key".to_string()),
            base_url: Some(format!("http://127.0.0.1:{up_port}/v1")),
            gateway_preset: Some("custom".to_string()),
            enabled: Some(true),
            ..Default::default()
        }];
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();

        let raw_gw = br#"{"model":"gpt-4o","messages":[{"role":"user","content":"gw byok"}]}"#;
        for auth_hdr in [format!("Bearer {master_key}"), basic_auth.clone()] {
            let r: Value = client
                .post(format!("{}/byok/v1/chat/completions", proxy.base_url()))
                .header("authorization", auth_hdr)
                .header("content-type", "application/json")
                .body(raw_gw.to_vec())
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(r["path"], "/v1/chat/completions");
            assert_eq!(r["body"].as_str().unwrap().as_bytes(), raw_gw);
        }

        proxy.shutdown(Duration::from_secs(2)).await;
    }

    up_handle.abort();
}

#[tokio::test]
async fn shared_byok_control_api_and_cross_pool_zero_restart_hot_reload() {
    let (up_port, _captured, up_handle) = spawn_fake_upstream(|req| {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(
                json!({ "ok": true, "path": req.path }).to_string(),
            )))
            .unwrap()
    })
    .await;

    let tmp_dir = tempfile::tempdir().unwrap();
    let shared_path = tmp_dir.path().join("teamproxy-byok.json");
    let shared_path_str = shared_path.to_string_lossy().to_string();

    // Pool A: Claude
    let mut cfg_a = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg_a.proxy.port = 0;
    cfg_a.proxy.host = Some("127.0.0.1".to_string());
    cfg_a.upstream = Some(format!("http://127.0.0.1:{up_port}"));
    cfg_a.active_warmup = Some(false);
    cfg_a.shared_byok_config = Some(shared_path_str.clone());
    cfg_a.accounts = vec![AccountConfig {
        name: "claude-a".to_string(),
        account_type: "oauth".to_string(),
        provider: Some("anthropic".to_string()),
        access_token: Some("claude-a-tok".to_string()),
        enabled: Some(true),
        ..Default::default()
    }];

    // Pool B: Codex
    let mut cfg_b = TeamProxyConfig::create_default(PoolKind::Codex);
    cfg_b.proxy.port = 0;
    cfg_b.proxy.host = Some("127.0.0.1".to_string());
    cfg_b.upstream = Some(format!("http://127.0.0.1:{up_port}/backend-api/codex"));
    cfg_b.active_warmup = Some(false);
    cfg_b.continuity_mode = Some(false);
    cfg_b.shared_byok_config = Some(shared_path_str);
    cfg_b.accounts = vec![AccountConfig {
        name: "codex-b".to_string(),
        account_type: "oauth".to_string(),
        provider: Some("codex".to_string()),
        access_token: Some("codex-b-tok".to_string()),
        enabled: Some(true),
        ..Default::default()
    }];

    let ctl_a = control_client(&cfg_a);
    let ctl_b = control_client(&cfg_b);
    let proxy_a = start_proxy_server(cfg_a, None, false).await.unwrap();
    let proxy_b = start_proxy_server(cfg_b, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    // 1. Both pools expose identical initial shared master key via `/teamproxy/byok/shared/status`.
    // Without the proxy key the shared master key is not readable locally either.
    let keyless = client
        .get(format!("{}/teamproxy/byok/shared/status", proxy_a.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(keyless.status(), StatusCode::UNAUTHORIZED);
    let keyless_text = keyless.text().await.unwrap();
    assert!(!keyless_text.contains("byok-"), "{keyless_text}");

    let st_a: Value = ctl_a
        .get(format!("{}/teamproxy/byok/shared/status", proxy_a.base_url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let st_b: Value = ctl_b
        .get(format!("{}/teamproxy/byok/shared/status", proxy_b.base_url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st_a["ok"], true);
    assert_eq!(st_a["sharedEnabled"], true);
    assert_eq!(st_a["hasSharedKey"], true);
    assert_eq!(st_a["basicAuthEnabled"], false);
    assert_eq!(st_a["apiKey"], st_b["apiKey"]);
    let key_v1 = st_a["apiKey"].as_str().unwrap().to_string();
    assert_eq!(key_v1.len(), 69);

    // Non-GET on `/teamproxy/byok/shared/status` returns 405 Method Not Allowed.
    let m405 = ctl_a
        .delete(format!("{}/teamproxy/byok/shared/status", proxy_a.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(m405.status(), StatusCode::METHOD_NOT_ALLOWED);

    // 2. Pool A sets Basic Auth -> Pool B accepts Basic Auth immediately WITHOUT restart!
    let secret_pw = "SuperSecret!Pass#2026";
    let auth_set_resp = ctl_a
        .post(format!("{}/teamproxy/byok/shared/auth", proxy_a.base_url()))
        .json(&json!({ "username": "teamadmin", "password": secret_pw }))
        .send()
        .await
        .unwrap();
    assert_eq!(auth_set_resp.status(), StatusCode::OK);
    let auth_set_text = auth_set_resp.text().await.unwrap();
    assert!(!auth_set_text.contains("passwordHash"));
    assert!(!auth_set_text.contains("pbkdf2-sha256"));
    assert!(!auth_set_text.contains(secret_pw));
    let auth_set_json: Value = serde_json::from_str(&auth_set_text).unwrap();
    assert_eq!(auth_set_json["ok"], true);
    assert_eq!(auth_set_json["basicAuthEnabled"], true);
    assert_eq!(auth_set_json["username"], "teamadmin");

    // Verify none of the status endpoints on Pool B leak password or hash.
    for ep in [
        "/teamproxy/byok/shared/status",
        "/teamproxy/byok/status",
        "/teamproxy/status",
        "/teamclaude/status",
    ] {
        let text = ctl_b
            .get(format!("{}{ep}", proxy_b.base_url()))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(!text.contains("passwordHash"), "leaked passwordHash on {ep}");
        assert!(!text.contains("pbkdf2-sha256"), "leaked hash on {ep}");
        assert!(!text.contains(secret_pw), "leaked password on {ep}");
    }

    let basic_ok = basic_auth_header("teamadmin", secret_pw);
    let b_basic_resp = client
        .post(format!("{}/byok/v1/responses", proxy_b.base_url()))
        .header("authorization", &basic_ok)
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-5","input":"hot-reload basic"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(b_basic_resp.status(), StatusCode::OK);

    // 3. Pool A rotates shared master key -> Pool B rejects old key (401) and accepts new key (200) immediately!
    let rot_text = ctl_a
        .post(format!("{}/teamproxy/byok/shared/rotate", proxy_a.base_url()))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!rot_text.contains("passwordHash"));
    assert!(!rot_text.contains(secret_pw));
    let rot_json: Value = serde_json::from_str(&rot_text).unwrap();
    assert_eq!(rot_json["ok"], true);
    let key_v2 = rot_json["apiKey"].as_str().unwrap().to_string();
    assert_eq!(key_v2.len(), 69);
    assert_ne!(key_v2, key_v1);

    let b_old_key = client
        .post(format!("{}/byok/v1/responses", proxy_b.base_url()))
        .header("x-api-key", &key_v1)
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-5","input":"old key"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(b_old_key.status(), StatusCode::UNAUTHORIZED);

    let b_new_key = client
        .post(format!("{}/byok/v1/responses", proxy_b.base_url()))
        .header("x-api-key", &key_v2)
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-5","input":"new key"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(b_new_key.status(), StatusCode::OK);

    // 4. Pool A clears Basic Auth -> Pool B rejects Basic Auth (401) immediately, new master key still works!
    let clear_json: Value = ctl_a
        .post(format!("{}/teamproxy/byok/shared/auth", proxy_a.base_url()))
        .json(&json!({ "clear": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(clear_json["ok"], true);
    assert_eq!(clear_json["basicAuthEnabled"], false);
    assert_eq!(clear_json["username"], "");

    let b_basic_after_clear = client
        .post(format!("{}/byok/v1/responses", proxy_b.base_url()))
        .header("authorization", &basic_ok)
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-5","input":"cleared basic"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(b_basic_after_clear.status(), StatusCode::UNAUTHORIZED);

    let b_new_key_still_ok = client
        .post(format!("{}/byok/v1/responses", proxy_b.base_url()))
        .header("authorization", format!("Bearer {key_v2}"))
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-5","input":"still ok"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(b_new_key_still_ok.status(), StatusCode::OK);

    // 5. Invalid `/teamproxy/byok/shared/auth` payloads return 400.
    for invalid_payload in [
        json!({}),
        json!({ "username": "bad:name", "password": "pw" }),
        json!({ "username": "onlyuser" }),
    ] {
        let r_400 = ctl_a
            .post(format!("{}/teamproxy/byok/shared/auth", proxy_a.base_url()))
            .json(&invalid_payload)
            .send()
            .await
            .unwrap();
        assert_eq!(
            r_400.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for {invalid_payload}"
        );
    }

    proxy_a.shutdown(Duration::from_secs(2)).await;
    proxy_b.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

const AGY_TEST_PROXY_KEY: &str = "tc-agy-test-key-1234567890";

/// A configured agy OAuth client keeps the server from discovering one at start (a binary scan
/// verified against Google's token endpoint) — tests never leave the machine.
fn hermetic_agy_client(cfg: &mut TeamProxyConfig, upstream_port: u16) {
    cfg.agy_oauth_client_id = Some("test-agy-client-id".to_string());
    cfg.agy_oauth_client_secret = Some("test-agy-client-secret".to_string());
    cfg.agy_token_url = Some(format!("http://127.0.0.1:{upstream_port}/token"));
}

fn two_account_agy_config(upstream_port: u16) -> TeamProxyConfig {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
    cfg.proxy.port = 0;
    cfg.proxy.host = Some("127.0.0.1".to_string());
    cfg.proxy.api_key = Some(AGY_TEST_PROXY_KEY.to_string());
    hermetic_agy_client(&mut cfg, upstream_port);
    cfg.agy_upstream = Some(format!("http://127.0.0.1:{upstream_port}"));
    cfg.active_warmup = Some(false);
    cfg.switch_threshold = Some(0.99);
    cfg.accounts = vec![
        AccountConfig {
            name: "agy-1".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("agy".to_string()),
            access_token: Some("agy-tok-1".to_string()),
            expires_at: Some(9_999_999_999_999),
            enabled: Some(true),
            priority: Some(1),
            ..Default::default()
        },
        AccountConfig {
            name: "agy-2".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("agy".to_string()),
            access_token: Some("agy-tok-2".to_string()),
            expires_at: Some(9_999_999_999_999),
            enabled: Some(true),
            priority: Some(2),
            ..Default::default()
        },
    ];
    cfg
}

#[tokio::test]
async fn agy_near_limit_capacity_429_cools_down_fails_over_and_measures_proto3_zero() {
    use teamproxy_core::providers::agy::{AgyGroupQuota, AgyGroups, AgyWindow};

    let future_reset_dt = chrono::Utc::now() + chrono::Duration::hours(1);
    let future_reset_iso = future_reset_dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let future_reset_ms = chrono::DateTime::parse_from_rfc3339(&future_reset_iso)
        .unwrap()
        .timestamp_millis();
    let reset_iso_up = future_reset_iso.clone();

    let (up_port, captured, up_handle) = spawn_fake_upstream(move |req| {
        if req.path == "/v1internal:retrieveUserQuotaSummary" {
            let payload = if req.auth.as_deref() == Some("Bearer agy-tok-1") {
                // Proto3 omits `remainingFraction` when 0.0 -> parser produces `utilization: None`.
                json!({
                    "groups": [{
                        "displayName": "Gemini",
                        "buckets": [
                            { "bucketId": "gemini-5h", "window": "5h", "resetTime": reset_iso_up },
                            { "bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.50, "resetTime": reset_iso_up }
                        ]
                    }]
                })
            } else {
                json!({
                    "groups": [{
                        "displayName": "Gemini",
                        "buckets": [
                            { "bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.80, "resetTime": reset_iso_up },
                            { "bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.80, "resetTime": reset_iso_up }
                        ]
                    }]
                })
            };
            return Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(payload.to_string())))
                .unwrap();
        }
        if req.path == "/v1internal:generateContent"
            && req.auth.as_deref() == Some("Bearer agy-tok-1")
        {
            return Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(
                    json!({
                        "error": {
                            "code": 429,
                            "message": "No capacity available for model gemini-3-pro",
                            "status": "RESOURCE_EXHAUSTED",
                            "details": [
                                { "@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "MODEL_CAPACITY_EXHAUSTED" },
                                { "@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "5s" }
                            ]
                        }
                    })
                    .to_string(),
                )))
                .unwrap();
        }
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(
                json!({ "ok": true, "auth": req.auth }).to_string(),
            )))
            .unwrap()
    })
    .await;

    let tmp_dir = tempfile::tempdir().unwrap();
    let mut cfg = two_account_agy_config(up_port);
    isolate_shared_byok(&mut cfg, &tmp_dir);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();

    let accts = proxy.account_manager.list_all_accounts();
    let id1 = accts.iter().find(|a| a.name == "agy-1").unwrap().id;
    let id2 = accts.iter().find(|a| a.name == "agy-2").unwrap().id;

    // Account 1 is at 98.82% (near 99% threshold); Account 2 is healthy at 20%.
    proxy.account_manager.update_agy_quota(
        id1,
        AgyGroups {
            gemini: AgyGroupQuota {
                five_hour: AgyWindow {
                    utilization: Some(0.9882),
                    reset: Some(future_reset_ms),
                },
                weekly: AgyWindow {
                    utilization: Some(0.40),
                    reset: Some(future_reset_ms),
                },
                ..Default::default()
            },
            third_party: AgyGroupQuota::default(),
        },
        None,
    );
    proxy.account_manager.update_agy_quota(
        id2,
        AgyGroups {
            gemini: AgyGroupQuota {
                five_hour: AgyWindow {
                    utilization: Some(0.20),
                    reset: Some(future_reset_ms),
                },
                weekly: AgyWindow {
                    utilization: Some(0.20),
                    reset: Some(future_reset_ms),
                },
                ..Default::default()
            },
            third_party: AgyGroupQuota::default(),
        },
        None,
    );

    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let resp = client
        .post(format!("{}/v1internal:generateContent", proxy.base_url()))
        .header("content-type", "application/json")
        .header("user-agent", "antigravity/cli/1.5.26")
        .body(r#"{"model":"gemini-3-pro","request":{}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["auth"], "Bearer agy-tok-2");

    // A single MODEL_CAPACITY 429 is not a quota verdict (B-4): acct-1 only cools down for the
    // model and is measured again — no block until the reset is set on the 429 alone.
    let immediate = proxy.account_manager.get_status(true);
    let imm_a1 = immediate["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "agy-1")
        .unwrap();
    assert!(
        imm_a1["capacityCooling"].get("gemini-3-pro").is_some(),
        "expected a capacity cooldown on acct-1, got {imm_a1}"
    );
    assert!(
        imm_a1["quota"]["agyGroups"]["gemini"]["blockedUntil"].is_null(),
        "a capacity 429 must not block the group until reset, got {imm_a1}"
    );

    // The post-429 `retrieveUserQuotaSummary` (proto3 omitted remainingFraction with a future
    // reset = 0% left, B-3) measures the real exhaustion: the 5h window reads 100% until reset.
    wait_until(
        "the post-429 retrieveUserQuotaSummary to measure real exhaustion (proto3 omitted remainingFraction)",
        || {
            let saw_refresh = captured.lock().unwrap().iter().any(|r| {
                r.path == "/v1internal:retrieveUserQuotaSummary"
                    && r.auth.as_deref() == Some("Bearer agy-tok-1")
            });
            let st = proxy.account_manager.get_status(true);
            let a1 = st["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["name"] == "agy-1")
                .unwrap()
                .clone();
            saw_refresh && a1["quota"]["agyGroups"]["gemini"]["fiveHour"]["utilization"].as_f64() == Some(1.0)
        },
    )
    .await;

    let st: Value = client
        .get(format!("{}/teamclaude/status", proxy.base_url()))
        .header("x-api-key", "tc-agy-test-key-1234567890")
        .header("x-teamcodex-status-identity", "1")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let a1 = st["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "agy-1")
        .unwrap();
    assert_eq!(a1["usable"], false);
    assert_eq!(
        a1["quota"]["agyGroups"]["gemini"]["fiveHour"]["reset"].as_i64(),
        Some(future_reset_ms)
    );
    assert!(a1["quota"]["agyGroups"]["gemini"]["blockedReason"].is_null());
    assert_eq!(st["currentAccount"], "agy-2");

    let tp: Value = client
        .get(format!("{}/teamproxy/status", proxy.base_url()))
        .header("x-api-key", AGY_TEST_PROXY_KEY)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tp_a1 = tp["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "agy-1")
        .unwrap();
    let tp_a2 = tp["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "agy-2")
        .unwrap();
    assert_eq!(tp_a1["usable"], false);
    // The capacity cooldown from the 429 is still running (it outranks the measured 5h limit).
    assert_eq!(tp_a1["state"], "cool");
    assert_eq!(tp_a2["usable"], true);
    assert_eq!(tp_a2["active"], true);

    proxy.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

#[tokio::test]
async fn agy_near_limit_exhaustion_429_blocks_until_reset_fails_over_and_refreshes_quota() {
    use teamproxy_core::providers::agy::{AgyGroupQuota, AgyGroups, AgyWindow};

    let future_reset_dt = chrono::Utc::now() + chrono::Duration::hours(1);
    let future_reset_iso = future_reset_dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let future_reset_ms = chrono::DateTime::parse_from_rfc3339(&future_reset_iso)
        .unwrap()
        .timestamp_millis();
    let reset_iso_up = future_reset_iso.clone();

    let (up_port, captured, up_handle) = spawn_fake_upstream(move |req| {
        if req.path == "/v1internal:retrieveUserQuotaSummary" {
            let remaining = if req.auth.as_deref() == Some("Bearer agy-tok-1") {
                0.0
            } else {
                0.80
            };
            let payload = json!({
                "groups": [{
                    "displayName": "Gemini",
                    "buckets": [
                        { "bucketId": "gemini-5h", "window": "5h", "remainingFraction": remaining, "resetTime": reset_iso_up },
                        { "bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.50, "resetTime": reset_iso_up }
                    ]
                }]
            });
            return Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(payload.to_string())))
                .unwrap();
        }
        if req.path == "/v1internal:generateContent"
            && req.auth.as_deref() == Some("Bearer agy-tok-1")
        {
            return Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(
                    json!({
                        "error": {
                            "code": 429,
                            "message": "Quota exhausted for model gemini-3-pro",
                            "status": "RESOURCE_EXHAUSTED",
                            "details": [
                                { "@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "QUOTA_EXHAUSTED" },
                                { "@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "60s" }
                            ]
                        }
                    })
                    .to_string(),
                )))
                .unwrap();
        }
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(
                json!({ "ok": true, "auth": req.auth }).to_string(),
            )))
            .unwrap()
    })
    .await;

    let tmp_dir = tempfile::tempdir().unwrap();
    let mut cfg = two_account_agy_config(up_port);
    isolate_shared_byok(&mut cfg, &tmp_dir);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();

    let accts = proxy.account_manager.list_all_accounts();
    let id1 = accts.iter().find(|a| a.name == "agy-1").unwrap().id;
    let id2 = accts.iter().find(|a| a.name == "agy-2").unwrap().id;

    proxy.account_manager.update_agy_quota(
        id1,
        AgyGroups {
            gemini: AgyGroupQuota {
                five_hour: AgyWindow {
                    utilization: Some(0.9882),
                    reset: Some(future_reset_ms),
                },
                weekly: AgyWindow {
                    utilization: Some(0.40),
                    reset: Some(future_reset_ms),
                },
                ..Default::default()
            },
            third_party: AgyGroupQuota::default(),
        },
        None,
    );
    proxy.account_manager.update_agy_quota(
        id2,
        AgyGroups {
            gemini: AgyGroupQuota {
                five_hour: AgyWindow {
                    utilization: Some(0.20),
                    reset: Some(future_reset_ms),
                },
                weekly: AgyWindow {
                    utilization: Some(0.20),
                    reset: Some(future_reset_ms),
                },
                ..Default::default()
            },
            third_party: AgyGroupQuota::default(),
        },
        None,
    );

    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let resp = client
        .post(format!("{}/v1internal:generateContent", proxy.base_url()))
        .header("content-type", "application/json")
        .header("user-agent", "antigravity/cli/1.5.26")
        .body(r#"{"model":"gemini-3-pro","request":{}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["auth"], "Bearer agy-tok-2");

    // Exhaustion 429 blocks immediately for retryDelay (60s) with real exhaustion (`blockedReason: null`),
    // then post-429 `retrieveUserQuotaSummary` confirms the exhausted window and extends to its reset.
    let immediate = proxy.account_manager.get_status(true);
    let imm_a1 = immediate["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "agy-1")
        .unwrap();
    assert_eq!(imm_a1["usable"], false);
    assert!(
        imm_a1["quota"]["agyGroups"]["gemini"]["blockedUntil"]
            .as_i64()
            .unwrap_or(0)
            > teamproxy_core::config::now_ms()
    );
    assert!(imm_a1["quota"]["agyGroups"]["gemini"]["blockedReason"].is_null());

    // Wait for background post-429 `retrieveUserQuotaSummary` call and check that `update_agy_quota`
    // confirms real exhaustion until `future_reset_ms`.
    wait_until("the post-429 retrieveUserQuotaSummary to confirm exhaustion until future_reset_ms", || {
        let saw_req = captured.lock().unwrap().iter().any(|r| {
            r.path == "/v1internal:retrieveUserQuotaSummary"
                && r.auth.as_deref() == Some("Bearer agy-tok-1")
        });
        let st_check = proxy.account_manager.get_status(true);
        let a1_check = st_check["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == "agy-1")
            .unwrap()
            .clone();
        let blocked_until = a1_check["quota"]["agyGroups"]["gemini"]["blockedUntil"]
            .as_i64()
            .unwrap_or(0);
        saw_req && blocked_until >= future_reset_ms
    })
    .await;

    let st = proxy.account_manager.get_status(true);
    let a1 = st["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "agy-1")
        .unwrap();
    assert_eq!(a1["usable"], false);
    assert!(
        a1["quota"]["agyGroups"]["gemini"]["blockedUntil"]
            .as_i64()
            .unwrap_or(0)
            >= future_reset_ms
    );
    assert!(a1["quota"]["agyGroups"]["gemini"]["blockedReason"].is_null());
    assert_eq!(st["currentAccount"], "agy-2");

    proxy.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

#[tokio::test]
async fn teamproxy_status_pct_matches_switch_threshold_boundary() {
    use teamproxy_core::providers::agy::{AgyGroupQuota, AgyGroups, AgyWindow};

    let (up_port, _captured, up_handle) = spawn_fake_upstream(|_| {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from_static(br#"{"ok":true}"#)))
            .unwrap()
    })
    .await;

    let tmp_dir = tempfile::tempdir().unwrap();
    let mut cfg = two_account_agy_config(up_port);
    isolate_shared_byok(&mut cfg, &tmp_dir);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();

    let future_reset_ms = teamproxy_core::config::now_ms() + 3_600_000;
    let accts = proxy.account_manager.list_all_accounts();
    let id1 = accts.iter().find(|a| a.name == "agy-1").unwrap().id;
    let id2 = accts.iter().find(|a| a.name == "agy-2").unwrap().id;

    proxy.account_manager.update_agy_quota(
        id1,
        AgyGroups {
            gemini: AgyGroupQuota {
                five_hour: AgyWindow {
                    utilization: Some(0.9882),
                    reset: Some(future_reset_ms),
                },
                weekly: AgyWindow {
                    utilization: Some(0.9903),
                    reset: Some(future_reset_ms),
                },
                ..Default::default()
            },
            third_party: AgyGroupQuota {
                five_hour: AgyWindow {
                    utilization: Some(0.9882),
                    reset: Some(future_reset_ms),
                },
                weekly: AgyWindow {
                    utilization: Some(0.20),
                    reset: Some(future_reset_ms),
                },
                ..Default::default()
            },
        },
        None,
    );
    proxy.account_manager.update_agy_quota(
        id2,
        AgyGroups {
            gemini: AgyGroupQuota {
                five_hour: AgyWindow {
                    utilization: Some(0.20),
                    reset: Some(future_reset_ms),
                },
                weekly: AgyWindow {
                    utilization: Some(0.9903),
                    reset: Some(future_reset_ms),
                },
                ..Default::default()
            },
            third_party: AgyGroupQuota {
                five_hour: AgyWindow {
                    utilization: Some(0.9903),
                    reset: Some(future_reset_ms),
                },
                weekly: AgyWindow {
                    utilization: Some(0.10),
                    reset: Some(future_reset_ms),
                },
                ..Default::default()
            },
        },
        None,
    );

    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let tp: Value = client
        .get(format!("{}/teamproxy/status", proxy.base_url()))
        .header("x-api-key", AGY_TEST_PROXY_KEY)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let a1 = tp["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "agy-1")
        .unwrap();
    let a2 = tp["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "agy-2")
        .unwrap();

    assert_eq!(a1["session"]["pct"], 98, "0.9882 @ 0.99 must display 98: {a1}");
    assert_eq!(a1["weekly"]["pct"], 99, "0.9903 @ 0.99 must display 99: {a1}");
    assert_eq!(
        a1["thirdParty"]["pct"], 98,
        "0.9882 @ 0.99 on 3p must display 98: {a1}"
    );
    assert_eq!(a2["session"]["pct"], 20, "0.20 must display 20: {a2}");
    assert_eq!(a2["weekly"]["pct"], 99, "0.9903 @ 0.99 must display 99: {a2}");
    assert_eq!(
        a2["thirdParty"]["pct"], 99,
        "0.9903 @ 0.99 on 3p must display 99: {a2}"
    );

    proxy.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

#[tokio::test]
async fn agy_single_flight_refresh_queues_pending_exhausted_group_without_dropping() {
    use http_body_util::BodyExt;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use teamproxy_core::providers::agy::{AgyGroupQuota, AgyGroups, AgyWindow};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    let future_reset_dt = chrono::Utc::now() + chrono::Duration::hours(2);
    let future_reset_iso = future_reset_dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let future_reset_ms = chrono::DateTime::parse_from_rfc3339(&future_reset_iso)
        .unwrap()
        .timestamp_millis();

    let first_started = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let quota_calls = Arc::new(AtomicUsize::new(0));
    let quota_inflight = Arc::new(AtomicUsize::new(0));
    let quota_max_inflight = Arc::new(AtomicUsize::new(0));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_port = listener.local_addr().unwrap().port();
    let first_started_srv = first_started.clone();
    let release_first_srv = release_first.clone();
    let quota_calls_srv = quota_calls.clone();
    let quota_inflight_srv = quota_inflight.clone();
    let quota_max_inflight_srv = quota_max_inflight.clone();
    let reset_iso_srv = future_reset_iso.clone();

    let up_handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let first_started = first_started_srv.clone();
            let release_first = release_first_srv.clone();
            let quota_calls = quota_calls_srv.clone();
            let quota_inflight = quota_inflight_srv.clone();
            let quota_max_inflight = quota_max_inflight_srv.clone();
            let reset_iso = reset_iso_srv.clone();
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let _ = http1::Builder::new()
                    .serve_connection(
                        io,
                        service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                            let first_started = first_started.clone();
                            let release_first = release_first.clone();
                            let quota_calls = quota_calls.clone();
                            let quota_inflight = quota_inflight.clone();
                            let quota_max_inflight = quota_max_inflight.clone();
                            let reset_iso = reset_iso.clone();
                            async move {
                                let path = req.uri().path().to_string();
                                let auth = req
                                    .headers()
                                    .get("authorization")
                                    .and_then(|v| v.to_str().ok())
                                    .map(str::to_string);
                                let _ = req.into_body().collect().await;

                                if path == "/v1internal:retrieveUserQuotaSummary" {
                                    let call_no = quota_calls.fetch_add(1, Ordering::SeqCst) + 1;
                                    let cur = quota_inflight.fetch_add(1, Ordering::SeqCst) + 1;
                                    quota_max_inflight.fetch_max(cur, Ordering::SeqCst);
                                    if call_no == 1 {
                                        first_started.notify_one();
                                        release_first.notified().await;
                                    }
                                    quota_inflight.fetch_sub(1, Ordering::SeqCst);
                                    let payload = json!({
                                        "groups": [
                                            {
                                                "displayName": "Gemini",
                                                "buckets": [
                                                    { "bucketId": "gemini-5h", "window": "5h", "resetTime": reset_iso },
                                                    { "bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.60, "resetTime": reset_iso }
                                                ]
                                            },
                                            {
                                                "displayName": "Claude",
                                                "buckets": [
                                                    { "bucketId": "3p-5h", "window": "5h", "resetTime": reset_iso },
                                                    { "bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0.60, "resetTime": reset_iso }
                                                ]
                                            }
                                        ]
                                    });
                                    return Ok::<_, std::convert::Infallible>(
                                        Response::builder()
                                            .status(StatusCode::OK)
                                            .header("content-type", "application/json")
                                            .body(Full::new(Bytes::from(payload.to_string())))
                                            .unwrap(),
                                    );
                                }

                                if path == "/v1internal:generateContent"
                                    && auth.as_deref() == Some("Bearer agy-tok-1")
                                {
                                    return Ok(Response::builder()
                                        .status(StatusCode::TOO_MANY_REQUESTS)
                                        .header("content-type", "application/json")
                                        .body(Full::new(Bytes::from(
                                            json!({
                                                "error": {
                                                    "code": 429,
                                                    "message": "Quota exhausted",
                                                    "status": "RESOURCE_EXHAUSTED",
                                                    "details": [
                                                        { "@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "QUOTA_EXHAUSTED" },
                                                        { "@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "60s" }
                                                    ]
                                                }
                                            })
                                            .to_string(),
                                        )))
                                        .unwrap());
                                }

                                Ok(Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(
                                        json!({ "ok": true, "auth": auth }).to_string(),
                                    )))
                                    .unwrap())
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let tmp_dir = tempfile::tempdir().unwrap();
    let mut cfg = two_account_agy_config(up_port);
    isolate_shared_byok(&mut cfg, &tmp_dir);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();

    let accts = proxy.account_manager.list_all_accounts();
    let id1 = accts.iter().find(|a| a.name == "agy-1").unwrap().id;
    let id2 = accts.iter().find(|a| a.name == "agy-2").unwrap().id;
    let init_groups_1 = AgyGroups {
        gemini: AgyGroupQuota {
            five_hour: AgyWindow {
                utilization: Some(0.50),
                reset: Some(future_reset_ms),
            },
            weekly: AgyWindow {
                utilization: Some(0.40),
                reset: Some(future_reset_ms),
            },
            ..Default::default()
        },
        third_party: AgyGroupQuota {
            five_hour: AgyWindow {
                utilization: Some(0.50),
                reset: Some(future_reset_ms),
            },
            weekly: AgyWindow {
                utilization: Some(0.40),
                reset: Some(future_reset_ms),
            },
            ..Default::default()
        },
    };
    let init_groups_2 = AgyGroups {
        gemini: AgyGroupQuota {
            five_hour: AgyWindow {
                utilization: Some(0.20),
                reset: Some(future_reset_ms),
            },
            weekly: AgyWindow {
                utilization: Some(0.20),
                reset: Some(future_reset_ms),
            },
            ..Default::default()
        },
        // Mark 3p exhausted on agy-2 so the 3p request routes to agy-1 while agy-1's first refresh is paused.
        third_party: AgyGroupQuota {
            five_hour: AgyWindow {
                utilization: Some(0.995),
                reset: Some(future_reset_ms),
            },
            weekly: AgyWindow {
                utilization: Some(0.40),
                reset: Some(future_reset_ms),
            },
            ..Default::default()
        },
    };
    proxy.account_manager.update_agy_quota(id1, init_groups_1, None);
    proxy.account_manager.update_agy_quota(id2, init_groups_2, None);

    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    // 1. Gemini exhaustion 429 on agy-1 starts the first background refresh and pauses at the upstream barrier.
    let resp1 = client
        .post(format!("{}/v1internal:generateContent", proxy.base_url()))
        .header("content-type", "application/json")
        .header("user-agent", "antigravity/cli/1.5.26")
        .body(r#"{"model":"gemini-3-pro","request":{}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    within("the first background retrieveUserQuotaSummary to start", first_started.notified()).await;

    // 2. While the first refresh is still in-flight, a 3p exhaustion 429 arrives on agy-1.
    //    `3p` is still routable on agy-1 (and exhausted on agy-2), so agy-1 is selected,
    //    gets 429, and queues `"3p"` in `agy_pending_exhausted` instead of spawning a concurrent refresh.
    let resp2 = client
        .post(format!("{}/v1internal:generateContent", proxy.base_url()))
        .header("content-type", "application/json")
        .header("user-agent", "antigravity/cli/1.5.26")
        .body(r#"{"model":"claude-sonnet-4-5","request":{}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::TOO_MANY_REQUESTS);

    // Single-flight invariant: still only 1 refresh in flight while paused.
    assert_eq!(quota_calls.load(Ordering::SeqCst), 1);
    assert_eq!(quota_max_inflight.load(Ordering::SeqCst), 1);

    // 3. Release the first refresh; the queued `"3p"` exhausted group must run sequentially next.
    release_first.notify_one();
    wait_until("the queued 3p exhaustion refresh to run sequentially after the gemini refresh", || {
        let calls = quota_calls.load(Ordering::SeqCst);
        let st = proxy.account_manager.get_status(true);
        let a1 = st["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == "agy-1")
            .unwrap()
            .clone();
        let g_until = a1["quota"]["agyGroups"]["gemini"]["blockedUntil"]
            .as_i64()
            .unwrap_or(0);
        let p_until = a1["quota"]["agyGroups"]["3p"]["blockedUntil"]
            .as_i64()
            .unwrap_or(0);
        let g_real = a1["quota"]["agyGroups"]["gemini"]["blockedReason"].is_null();
        let p_real = a1["quota"]["agyGroups"]["3p"]["blockedReason"].is_null();
        calls >= 2 && g_until >= future_reset_ms && p_until >= future_reset_ms && g_real && p_real
    })
    .await;
    assert_eq!(quota_calls.load(Ordering::SeqCst), 2);
    assert_eq!(quota_max_inflight.load(Ordering::SeqCst), 1);

    proxy.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

// ── OAuth refresh persistence (xAI rotates the refresh token on every refresh) ──

type RotateHook = Arc<dyn Fn(usize) + Send + Sync>;

/// Loopback stand-in for xAI. `/oauth2/token` rotates `rt-N` into (`at-N+1`, `rt-N+1`) and answers
/// a spent refresh token with `400 {"error":"invalid_grant"}` — exactly what xAI does. `/v1/user`
/// and inference accept only the current access token.
struct GrokMock {
    port: u16,
    captured: Arc<Mutex<Vec<CapturedReq>>>,
    handle: tokio::task::JoinHandle<()>,
    token_calls: Arc<AtomicUsize>,
    invalid_grants: Arc<AtomicUsize>,
}

/// How a [`GrokMock`] behaves.
struct GrokMockOptions {
    token_failure: Option<StatusCode>,
    on_rotate: Option<RotateHook>,
    /// `expires_in` of every issued token. The 60 s default sits inside the proxy's 5-minute
    /// proactive-refresh window, so the next request refreshes again — the restart/rotation tests
    /// rely on that; a test counting only 401-driven rotations issues a longer one.
    token_secs: u64,
    /// Holds refused (401) inference answers until the gate opens — see [`RefusalGate`].
    refusal_gate: Option<Arc<RefusalGate>>,
}

impl Default for GrokMockOptions {
    fn default() -> Self {
        Self { token_failure: None, on_rotate: None, token_secs: 60, refusal_gate: None }
    }
}

/// Explicit synchronisation for "N requests meet the 401 together": every refused inference
/// request waits here, and the `expected`-th arrival releases them all at once. No refusal reaches
/// the proxy (so no refresh starts) before every request has been sent with the stale token —
/// independent of how the machine schedules the requests.
struct RefusalGate {
    expected: usize,
    arrived: AtomicUsize,
    open: tokio::sync::watch::Sender<bool>,
}

impl RefusalGate {
    fn new(expected: usize) -> Arc<Self> {
        Arc::new(Self { expected, arrived: AtomicUsize::new(0), open: tokio::sync::watch::channel(false).0 })
    }

    async fn arrive(&self) {
        let mut open = self.open.subscribe();
        if self.arrived.fetch_add(1, Ordering::SeqCst) + 1 >= self.expected {
            self.open.send_replace(true);
        }
        let _ = open.wait_for(|o| *o).await;
    }
}

async fn spawn_grok_mock(token_failure: Option<StatusCode>, on_rotate: Option<RotateHook>) -> GrokMock {
    spawn_grok_mock_with(GrokMockOptions { token_failure, on_rotate, ..GrokMockOptions::default() }).await
}

async fn spawn_grok_mock_with(opts: GrokMockOptions) -> GrokMock {
    let GrokMockOptions { token_failure, on_rotate, token_secs, refusal_gate } = opts;
    let generation = Arc::new(AtomicUsize::new(1));
    let token_calls = Arc::new(AtomicUsize::new(0));
    let invalid_grants = Arc::new(AtomicUsize::new(0));
    let (gen, calls, invalid) = (generation.clone(), token_calls.clone(), invalid_grants.clone());
    let (port, captured, handle) = spawn_fake_upstream_async(move |req| -> FakeReply {
        let reply = |status: StatusCode, body: Value| {
            Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(body.to_string())))
                .unwrap()
        };
        let ready = |r: Response<Full<Bytes>>| -> FakeReply { Box::pin(async move { r }) };
        let current = gen.load(Ordering::SeqCst);
        if req.path == "/oauth2/token" {
            calls.fetch_add(1, Ordering::SeqCst);
            if let Some(status) = token_failure {
                return ready(reply(status, json!({ "error": "server_error" })));
            }
            let form = String::from_utf8_lossy(&req.body).to_string();
            let presented = form
                .split('&')
                .find_map(|kv| kv.strip_prefix("refresh_token="))
                .unwrap_or("")
                .to_string();
            if presented != format!("rt-{current}") {
                invalid.fetch_add(1, Ordering::SeqCst);
                return ready(reply(StatusCode::BAD_REQUEST, json!({ "error": "invalid_grant" })));
            }
            let next = current + 1;
            gen.store(next, Ordering::SeqCst);
            if let Some(ref hook) = on_rotate {
                hook(next);
            }
            return ready(reply(
                StatusCode::OK,
                json!({
                    "access_token": format!("at-{next}"),
                    "refresh_token": format!("rt-{next}"),
                    "expires_in": token_secs,
                    "token_type": "Bearer",
                }),
            ));
        }
        if req.auth.as_deref() != Some(format!("Bearer at-{current}").as_str()) {
            let refused = reply(StatusCode::UNAUTHORIZED, json!({ "error": "stale token" }));
            return match refusal_gate.clone().filter(|_| !req.path.starts_with("/v1/user")) {
                Some(gate) => Box::pin(async move {
                    gate.arrive().await;
                    refused
                }),
                None => ready(refused),
            };
        }
        if req.path.starts_with("/v1/user") {
            return ready(reply(
                StatusCode::OK,
                json!({
                    "userId": "user-1",
                    "email": "grok@example.test",
                    "teamId": "team-1",
                    "subscriptionTier": "SuperGrok",
                }),
            ));
        }
        ready(reply(StatusCode::OK, json!({ "ok": true, "path": req.path })))
    })
    .await;
    GrokMock {
        port,
        captured,
        handle,
        token_calls,
        invalid_grants,
    }
}

/// One-account Grok pool pointed at the mock, written to `<tmp>/teamgrok.json` like a real login.
fn grok_persist_config(
    mock_port: u16,
    tmp: &tempfile::TempDir,
    expires_at: i64,
) -> (TeamProxyConfig, PathBuf) {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Grok);
    isolate_shared_byok(&mut cfg, tmp);
    cfg.proxy.port = 0;
    cfg.proxy.host = Some("127.0.0.1".to_string());
    cfg.grok_upstream = Some(format!("http://127.0.0.1:{mock_port}"));
    cfg.grok_token_url = Some(format!("http://127.0.0.1:{mock_port}/oauth2/token"));
    cfg.active_warmup = Some(false);
    cfg.accounts = vec![AccountConfig {
        name: "grok-1".to_string(),
        account_type: "oauth".to_string(),
        provider: Some("grok".to_string()),
        access_token: Some("at-1".to_string()),
        refresh_token: Some("rt-1".to_string()),
        expires_at: Some(expires_at),
        enabled: Some(true),
        ..Default::default()
    }];
    let cfg_path = tmp.path().join("teamgrok.json");
    save_config_atomic(&cfg_path, &cfg).unwrap();
    (cfg, cfg_path)
}

fn disk_account(cfg_path: &std::path::Path) -> AccountConfig {
    load_config(cfg_path).unwrap().unwrap().accounts[0].clone()
}

/// `POST /teamgrok/reload` authenticated with the proxy key stored in the pool's config file.
async fn post_grok_reload(port: u16, cfg_path: &std::path::Path) -> Value {
    let key = load_config(cfg_path).unwrap().unwrap().proxy.api_key.unwrap();
    build_http_client(Some(HANG_GUARD), false)
        .unwrap()
        .post(format!("http://127.0.0.1:{port}/teamgrok/reload"))
        .header("x-api-key", key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}


#[tokio::test]
async fn grok_rotated_refresh_token_is_persisted_and_survives_restart() {
    let mock = spawn_grok_mock(None, None).await;
    let tmp = tempfile::tempdir().unwrap();
    let (cfg, cfg_path) = grok_persist_config(mock.port, &tmp, 1_000);

    let proxy = start_proxy_server(cfg, Some(cfg_path.clone()), false).await.unwrap();
    let res = post_grok_reload(proxy.port, &cfg_path).await;
    assert_eq!(res["measured"], 1, "reload result: {res}");
    // Shutdown right after the refresh: it must still wait for the rotated token to reach disk.
    proxy.shutdown(Duration::from_secs(2)).await;
    let disk = disk_account(&cfg_path);
    assert_eq!(disk.access_token.as_deref(), Some("at-2"));
    assert_eq!(disk.refresh_token.as_deref(), Some("rt-2"));
    assert!(disk.expires_at.is_some_and(|e| e > now_ms()));

    // Restart from what is on disk, as `teamgrok server` does after a reboot: the next refresh
    // must use rt-2 (rt-1 is spent upstream) and keep the account active.
    // The disk port is the pool's real one (teamgrok 3459): a test restart binds an ephemeral
    // port so it never collides with a running proxy on this machine.
    let mut reloaded = load_config(&cfg_path).unwrap().unwrap();
    reloaded.proxy.port = 0;
    let proxy2 = start_proxy_server(reloaded, Some(cfg_path.clone()), false).await.unwrap();
    let res2 = post_grok_reload(proxy2.port, &cfg_path).await;
    assert_eq!(res2["measured"], 1, "reload after restart: {res2}");
    let status = proxy2.account_manager.get_status(true);
    assert_eq!(status["accounts"][0]["status"], "active", "status: {status}");
    assert!(status["accounts"][0]["errorReason"].is_null(), "status: {status}");
    proxy2.shutdown(Duration::from_secs(2)).await;
    let disk = disk_account(&cfg_path);
    assert_eq!(disk.access_token.as_deref(), Some("at-3"));
    assert_eq!(disk.refresh_token.as_deref(), Some("rt-3"));
    assert_eq!(mock.invalid_grants.load(Ordering::SeqCst), 0, "a spent refresh token was replayed");
    assert_eq!(mock.token_calls.load(Ordering::SeqCst), 2);
    mock.handle.abort();
}

#[tokio::test]
async fn late_refresh_keeps_newer_disk_credential_and_adopts_it() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamgrok.json");
    let external_expiry = now_ms() + 10 * 60 * 60 * 1000;
    // Another process (a second server or the CLI) rotates and saves while our refresh is in flight.
    let hook_path = cfg_path.clone();
    let on_rotate: RotateHook = Arc::new(move |_| {
        let mut disk = load_config(&hook_path).unwrap().unwrap();
        disk.accounts[0].access_token = Some("at-external".to_string());
        disk.accounts[0].refresh_token = Some("rt-external".to_string());
        disk.accounts[0].expires_at = Some(external_expiry);
        save_config_atomic(&hook_path, &disk).unwrap();
    });
    let mock = spawn_grok_mock(None, Some(on_rotate)).await;
    let (cfg, cfg_path) = grok_persist_config(mock.port, &tmp, 1_000);

    let proxy = start_proxy_server(cfg, Some(cfg_path.clone()), false).await.unwrap();
    let res = post_grok_reload(proxy.port, &cfg_path).await;
    assert_eq!(res["measured"], 1, "reload result: {res}");
    let am = proxy.account_manager.clone();
    wait_until("the live account to adopt the newer disk credential", || {
        am.list_all_accounts()[0].credential == "at-external"
    })
    .await;
    assert_eq!(am.list_all_accounts()[0].refresh_token.as_deref(), Some("rt-external"));
    proxy.shutdown(Duration::from_secs(2)).await;

    let disk = disk_account(&cfg_path);
    assert_eq!(disk.access_token.as_deref(), Some("at-external"));
    assert_eq!(disk.refresh_token.as_deref(), Some("rt-external"));
    assert_eq!(disk.expires_at, Some(external_expiry));
    mock.handle.abort();
}

#[tokio::test]
async fn refresh_overwrites_disk_credential_left_staler_by_a_failed_save() {
    let mock = spawn_grok_mock(None, None).await;
    let tmp = tempfile::tempdir().unwrap();
    let (cfg, cfg_path) = grok_persist_config(mock.port, &tmp, 1_000);
    // Disk lags the live credential (an earlier save failed): different tokens, older expiry.
    let mut stale = load_config(&cfg_path).unwrap().unwrap();
    stale.accounts[0].access_token = Some("at-0".to_string());
    stale.accounts[0].refresh_token = Some("rt-0".to_string());
    stale.accounts[0].expires_at = Some(500);
    save_config_atomic(&cfg_path, &stale).unwrap();

    let proxy = start_proxy_server(cfg, Some(cfg_path.clone()), false).await.unwrap();
    let res = post_grok_reload(proxy.port, &cfg_path).await;
    assert_eq!(res["measured"], 1, "reload result: {res}");
    proxy.shutdown(Duration::from_secs(2)).await;

    let disk = disk_account(&cfg_path);
    assert_eq!(disk.access_token.as_deref(), Some("at-2"));
    assert_eq!(disk.refresh_token.as_deref(), Some("rt-2"));
    mock.handle.abort();
}

#[tokio::test]
async fn lapsed_token_sweep_honors_failed_refresh_backoff() {
    let mock = spawn_grok_mock(Some(StatusCode::INTERNAL_SERVER_ERROR), None).await;
    let tmp = tempfile::tempdir().unwrap();
    let (cfg, cfg_path) = grok_persist_config(mock.port, &tmp, 1_000);

    let proxy = start_proxy_server(cfg, Some(cfg_path.clone()), false).await.unwrap();
    assert_eq!(proxy.account_manager.refresh_lapsed_tokens().await, 1);
    assert_eq!(mock.token_calls.load(Ordering::SeqCst), 1);
    // Inside the backoff window the next sweep must not hit the token endpoint again.
    assert_eq!(proxy.account_manager.refresh_lapsed_tokens().await, 0);
    assert_eq!(mock.token_calls.load(Ordering::SeqCst), 1);
    proxy.shutdown(Duration::from_secs(2)).await;

    let disk = disk_account(&cfg_path);
    assert_eq!(disk.access_token.as_deref(), Some("at-1"));
    assert_eq!(disk.refresh_token.as_deref(), Some("rt-1"));
    mock.handle.abort();
}

#[tokio::test]
async fn grok_records_x_grok_client_version_header_over_user_agent_build() {
    let mock = spawn_grok_mock(None, None).await;
    let tmp = tempfile::tempdir().unwrap();
    let (cfg, _cfg_path) = grok_persist_config(mock.port, &tmp, 9_999_999_999_999);
    let master_key = ensure_shared_byok_config(&tmp.path().join("teamproxy-byok.json"))
        .unwrap()
        .api_key;

    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let r_cli = client
        .post(format!("{}/v1/responses", proxy.base_url()))
        .header("user-agent", "grok-shell/2.0.13 (linux)")
        .header("x-grok-client-version", "1.0.104")
        .header("content-type", "application/json")
        .body(r#"{"model":"grok-4","input":"hi"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r_cli.status(), StatusCode::OK);

    // A third-party BYOK client sends no version header: it must borrow the CLI's header value.
    let r_byok = client
        .post(format!("{}/byok/v1/responses", proxy.base_url()))
        .header("x-api-key", &master_key)
        .header("content-type", "application/json")
        .body(r#"{"model":"grok-4","input":"hi"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r_byok.status(), StatusCode::OK);
    let versions: Vec<Option<String>> = mock
        .captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/v1/responses")
        .map(|r| r.grok_client_version.clone())
        .collect();
    assert_eq!(
        versions,
        vec![Some("1.0.104".to_string()), Some("1.0.104".to_string())]
    );

    proxy.shutdown(Duration::from_secs(2)).await;
    mock.handle.abort();
}

#[tokio::test]
async fn grok_reload_refreshes_token_first_and_records_subscription_tier() {
    let mock = spawn_grok_mock(None, None).await;
    let tmp = tempfile::tempdir().unwrap();
    // Not yet expired, but inside the 5-minute refresh window.
    let (mut cfg, cfg_path) = grok_persist_config(mock.port, &tmp, now_ms() + 60_000);
    cfg.accounts.push(AccountConfig {
        name: "grok-off".to_string(),
        account_type: "oauth".to_string(),
        provider: Some("grok".to_string()),
        access_token: Some("at-off".to_string()),
        refresh_token: Some("rt-off".to_string()),
        expires_at: Some(9_999_999_999_999),
        enabled: Some(false),
        ..Default::default()
    });
    save_config_atomic(&cfg_path, &cfg).unwrap();

    let proxy = start_proxy_server(cfg, Some(cfg_path.clone()), false).await.unwrap();
    let res = post_grok_reload(proxy.port, &cfg_path).await;
    assert_eq!(res["measured"], 1, "reload result: {res}");

    let user_auths: Vec<Option<String>> = mock
        .captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path.starts_with("/v1/user"))
        .map(|r| r.auth.clone())
        .collect();
    assert_eq!(
        user_auths,
        vec![Some("Bearer at-2".to_string())],
        "the lookup must use the refreshed token and skip the disabled account"
    );
    let status = proxy.account_manager.get_status(true);
    let acct = status["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "grok-1")
        .unwrap()
        .clone();
    assert_eq!(acct["planType"], "SuperGrok", "status: {status}");
    let live = proxy
        .account_manager
        .list_all_accounts()
        .into_iter()
        .find(|a| a.name == "grok-1")
        .unwrap();
    assert_eq!(live.email.as_deref(), Some("grok@example.test"));
    assert_eq!(live.team_id.as_deref(), Some("team-1"));
    assert_eq!(live.account_uuid.as_deref(), Some("user-1"));
    proxy.shutdown(Duration::from_secs(2)).await;

    let disk = disk_account(&cfg_path);
    assert_eq!(disk.access_token.as_deref(), Some("at-2"));
    mock.handle.abort();
}

// ── Audit regressions (proxy.rs): control-plane auth, stream lifetimes, timeouts, headers ──
//
// Every upstream below is a raw loopback mock owned by the test (no traffic leaves the machine),
// and every proxy is shut down at the end of its test.

/// One scripted step of a raw upstream connection.
enum Step {
    Send(Vec<u8>),
    Sleep(u64),
    /// Write nothing until the test signals.
    WaitFor(Arc<tokio::sync::Notify>),
    /// Keep the connection open until the proxy closes it (counted in `peer_closed`).
    HoldUntilPeerClose,
}

struct RawUpstream {
    port: u16,
    heads: Arc<Mutex<Vec<String>>>,
    bodies: Arc<Mutex<Vec<Vec<u8>>>>,
    peer_closed: Arc<AtomicUsize>,
    handle: tokio::task::JoinHandle<()>,
}

/// Raw HTTP/1.1 upstream, one request per connection: `script(lowercased_head, body)` returns
/// what to write (with pauses). Every request head (lower-cased) and body is recorded.
async fn raw_upstream<F>(script: F) -> RawUpstream
where
    F: Fn(&str, &[u8]) -> Vec<Step> + Send + Sync + 'static,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let peer_closed = Arc::new(AtomicUsize::new(0));
    let script = Arc::new(script);
    let (h, b, pc) = (heads.clone(), bodies.clone(), peer_closed.clone());
    let handle = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (h, b, pc, script) = (h.clone(), b.clone(), pc.clone(), script.clone());
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match sock.read(&mut byte).await {
                        Ok(0) | Err(_) => return,
                        Ok(_) => head.push(byte[0]),
                    }
                }
                let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                let mut body = vec![0u8; len];
                if len > 0 && sock.read_exact(&mut body).await.is_err() {
                    return;
                }
                h.lock().unwrap().push(head.clone());
                b.lock().unwrap().push(body.clone());
                for step in script(&head, &body) {
                    match step {
                        Step::Send(bytes) => {
                            if sock.write_all(&bytes).await.is_err() {
                                return;
                            }
                            let _ = sock.flush().await;
                        }
                        Step::Sleep(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                        Step::WaitFor(signal) => signal.notified().await,
                        Step::HoldUntilPeerClose => {
                            let mut sink = [0u8; 256];
                            while let Ok(n) = sock.read(&mut sink).await {
                                if n == 0 {
                                    break;
                                }
                            }
                            pc.fetch_add(1, Ordering::SeqCst);
                            return;
                        }
                    }
                }
            });
        }
    });
    RawUpstream {
        port,
        heads,
        bodies,
        peer_closed,
        handle,
    }
}

fn sse_head() -> Vec<u8> {
    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n".to_vec()
}

/// A complete JSON response; `extra_headers` lines must each end with `\r\n`.
fn json_reply(status_line: &str, extra_headers: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n{body}",
        body.len()
    )
    .into_bytes()
}


/// A pool config with oauth accounts named `names` (credential `tok-<name>`, no refresh token),
/// continuity off, shared BYOK isolated in `dir`.
fn pool_config(pool: PoolKind, upstream: String, names: &[&str], dir: &tempfile::TempDir) -> TeamProxyConfig {
    let mut cfg = TeamProxyConfig::create_default(pool);
    isolate_shared_byok(&mut cfg, dir);
    cfg.proxy.port = 0;
    cfg.proxy.host = Some("127.0.0.1".to_string());
    cfg.upstream = Some(upstream);
    cfg.active_warmup = Some(false);
    cfg.continuity_mode = Some(false);
    cfg.warmup_interval_ms = Some(0);
    cfg.accounts = names
        .iter()
        .enumerate()
        .map(|(i, name)| AccountConfig {
            name: name.to_string(),
            account_type: "oauth".to_string(),
            provider: Some(pool.as_provider_str().to_string()),
            access_token: Some(format!("tok-{name}")),
            priority: Some(i as i64 + 1),
            enabled: Some(true),
            ..Default::default()
        })
        .collect();
    cfg
}

fn account_status(proxy: &teamproxy_server::ProxyHandle, name: &str) -> Value {
    proxy.account_manager.get_status(true)["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == name)
        .cloned()
        .unwrap()
}

const SSE_MESSAGE_START: &[u8] = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7,\"cache_read_input_tokens\":3}}}\n\n";
const SSE_MESSAGE_STOP: &[u8] = b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

#[tokio::test]
async fn local_teamproxy_surface_needs_key_same_site_loopback_host_and_remote_cannot_remove() {
    let up = raw_upstream(|_, _| vec![Step::Send(json_reply("200 OK", "", "{}"))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", up.port),
        &["a", "b"],
        &tmp,
    );
    let remote_token = "remote-token-for-local-surface-123456";
    cfg.remote = Some(RemoteConfig {
        enabled: true,
        token: Some(remote_token.to_string()),
        port: None,
        allow_logins: vec!["alice@example.com".to_string()],
        extra: Default::default(),
    });
    let key = cfg.proxy.api_key.clone().unwrap();
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let url = |p: &str| format!("{}{p}", proxy.base_url());

    // No key: refused (the shared BYOK master key and account removal included).
    for (method, path) in [
        ("GET", "/teamproxy/status"),
        ("GET", "/teamproxy/byok/status"),
        ("GET", "/teamproxy/byok/shared/status"),
        ("POST", "/teamproxy/accounts/2/remove"),
    ] {
        let r = client
            .request(method.parse().unwrap(), url(path))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{method} {path}");
    }
    assert_eq!(proxy.account_manager.account_count(), 2);

    // The proxy key or the remote token opens it; the static HUD shell needs neither.
    for (name, value) in [("x-api-key", key.clone()), ("authorization", format!("Bearer {remote_token}"))] {
        let r = client.get(url("/teamproxy/status")).header(name, value).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{name}");
    }
    let hud = client.get(url("/teamproxy/hud")).send().await.unwrap();
    assert_eq!(hud.status(), StatusCode::OK);

    // A keyed cross-site POST and a non-loopback Host are still refused.
    let cross = client
        .post(url("/teamproxy/use/auto"))
        .header("x-api-key", &key)
        .header("origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(cross.status(), StatusCode::FORBIDDEN);
    let rebound = raw_http(
        proxy.port,
        format!("GET /teamproxy/status HTTP/1.1\r\nHost: evil.example:{}\r\nX-Api-Key: {key}\r\nConnection: close\r\n\r\n", proxy.port).as_bytes(),
    )
    .await;
    assert!(rebound.starts_with("HTTP/1.1 403"), "{rebound}");

    // Through tailscale serve the account actions stay available, removal does not.
    let serve = |rb: reqwest::RequestBuilder| {
        rb.header("tailscale-user-login", "alice@example.com")
            .header("x-api-key", remote_token)
    };
    let removed = serve(client.post(url("/teamproxy/accounts/2/remove"))).send().await.unwrap();
    assert_eq!(removed.status(), StatusCode::FORBIDDEN);
    assert_eq!(proxy.account_manager.account_count(), 2);
    let disabled = serve(client.post(url("/teamproxy/accounts/2/disable"))).send().await.unwrap();
    assert_eq!(disabled.status(), StatusCode::OK);

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn stream_keeps_slot_and_counters_until_it_ends_and_client_disconnect_stops_upstream() {
    use futures_util::StreamExt;
    let up = raw_upstream(|_, _| {
        vec![
            Step::Send(sse_head()),
            Step::Send(SSE_MESSAGE_START.to_vec()),
            Step::HoldUntilPeerClose,
        ]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", up.port),
        &["solo"],
        &tmp,
    );
    let byok_path = std::path::PathBuf::from(cfg.shared_byok_config.clone().unwrap());
    let mut shared = ensure_shared_byok_config(&byok_path).unwrap();
    shared.max_concurrent = 1;
    shared.min_usable_accounts = 1;
    teamproxy_core::byok::save_shared_byok_config_atomic(&byok_path, &shared).unwrap();
    let master = shared.api_key.clone();
    let ctl = control_client(&cfg);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let body = r#"{"model":"claude-sonnet-4","stream":true,"messages":[]}"#;

    // 1. Plain stream: the account slot and the active-request count are held while it runs.
    let resp = client
        .post(format!("{}/v1/messages", proxy.base_url()))
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut stream = resp.bytes_stream();
    let first = stream.next().await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&first).contains("message_start"));
    assert_eq!(proxy.active_requests(), 1);
    assert_eq!(account_status(&proxy, "solo")["inflight"], 1);

    // Client goes away: the relay stops reading upstream at once and every counter is released.
    drop(stream);
    wait_until("upstream connection closed by the relay", || {
        up.peer_closed.load(Ordering::SeqCst) == 1
    })
    .await;
    wait_until("slot and active count released", || {
        proxy.active_requests() == 0 && account_status(&proxy, "solo")["inflight"] == 0
    })
    .await;
    // The relayed message_start frame was accounted (input + cache-read tokens).
    assert_eq!(account_status(&proxy, "solo")["usage"]["totalInputTokens"], 10);

    // 2. BYOK: the in-flight slot covers the whole stream, so the gate holds maxConcurrent=1.
    let byok = |c: &reqwest::Client| {
        c.post(format!("{}/byok/v1/messages", proxy.base_url()))
            .header("x-api-key", &master)
            .header("content-type", "application/json")
            .body(body)
    };
    let r1 = byok(&client).send().await.unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let mut s1 = r1.bytes_stream();
    let _ = s1.next().await.unwrap().unwrap();
    let status: Value = ctl
        .get(format!("{}/teamclaude/status", proxy.base_url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["byok"]["inflight"], 1);
    let r2 = byok(&client).send().await.unwrap();
    assert_eq!(r2.status(), StatusCode::TOO_MANY_REQUESTS);

    drop(s1);
    wait_until("second upstream closed", || up.peer_closed.load(Ordering::SeqCst) == 2).await;
    wait_until_async("the BYOK in-flight slot to be released after the stream ended", || async {
        let st: Value = ctl
            .get(format!("{}/teamclaude/status", proxy.base_url()))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        st["byok"]["inflight"] == 0
    })
    .await;
    let r3 = byok(&client).send().await.unwrap();
    assert_eq!(r3.status(), StatusCode::OK);
    drop(r3);

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn sse_outlives_the_header_timeout_while_idle_stalls_and_silent_upstreams_are_bounded() {
    let script = |_: &str, body: &[u8]| -> Vec<Step> {
        let text = String::from_utf8_lossy(body);
        if text.contains("\"long\"") {
            // 8 × 150ms: the body lasts at least 1.2s, past the 1s header timeout (a lower bound
            // only — that proxy's idle timeout is HANG_GUARD, so no pause races a deadline).
            let mut steps = vec![Step::Send(sse_head())];
            for i in 0..8 {
                steps.push(Step::Sleep(150));
                steps.push(Step::Send(format!("data: {{\"i\":{i}}}\n\n").into_bytes()));
            }
            steps
        } else if text.contains("\"stall\"") {
            vec![
                Step::Send(sse_head()),
                Step::Send(b"data: {\"i\":0}\n\n".to_vec()),
                Step::HoldUntilPeerClose,
            ]
        } else if text.contains("\"anthropic-stall\"") {
            vec![
                Step::Send(sse_head()),
                Step::Send(SSE_MESSAGE_START.to_vec()),
                Step::HoldUntilPeerClose,
            ]
        } else {
            vec![Step::HoldUntilPeerClose]
        }
    };
    let up = raw_upstream(script).await;
    let tmp = tempfile::tempdir().unwrap();
    let guard_ms = HANG_GUARD.as_millis() as u64;
    // Each proxy keeps short only the deadline its cases expect to fire (on an event that never
    // comes); a deadline a passing case must not hit is HANG_GUARD.
    let pool = |kind: PoolKind, response_ms: u64, idle_ms: u64| {
        let upstream = match kind {
            PoolKind::Codex => format!("http://127.0.0.1:{}/backend-api/codex", up.port),
            _ => format!("http://127.0.0.1:{}", up.port),
        };
        let mut cfg = pool_config(kind, upstream, &["p1"], &tmp);
        cfg.upstream_response_timeout_ms = Some(response_ms);
        cfg.stream_idle_timeout_ms = Some(idle_ms);
        cfg
    };
    let codex = start_proxy_server(pool(PoolKind::Codex, 1000, guard_ms), None, false).await.unwrap();
    let codex_idle = start_proxy_server(pool(PoolKind::Codex, guard_ms, 400), None, false).await.unwrap();
    let claude = start_proxy_server(pool(PoolKind::Anthropic, guard_ms, 400), None, false).await.unwrap();
    // No client deadline: `within` (HANG_GUARD) is the only guard, so a deadline the product
    // fails to apply ends the test instead of a client timeout passing for it.
    let client = build_http_client(None, false).unwrap();
    let post = |base: String, path: &str, input: &str| {
        client
            .post(format!("{base}{path}"))
            .header("content-type", "application/json")
            .body(json!({ "model": "gpt-5", "stream": true, "input": input }).to_string())
    };

    // 1. A healthy stream running far longer than upstreamResponseTimeoutMs is relayed in full.
    let long = within("the long stream", post(codex.base_url(), "/responses", "long").send()).await.unwrap();
    assert_eq!(long.status(), StatusCode::OK);
    let text = String::from_utf8(within("the long body", long.bytes()).await.unwrap().to_vec()).unwrap();
    for i in 0..8 {
        assert!(text.contains(&format!("{{\"i\":{i}}}")), "missing chunk {i}: {text}");
    }

    // 2. A raw (non-recovery) stream that stalls past streamIdleTimeoutMs is cut visibly.
    let stall = within("the stall head", post(codex_idle.base_url(), "/responses", "stall").send()).await.unwrap();
    assert_eq!(stall.status(), StatusCode::OK);
    assert!(within("the idle cut", stall.bytes()).await.is_err(), "a stalled stream must not end cleanly");

    // 3. An upstream that never answers is bounded by upstreamResponseTimeoutMs.
    let silent = within("the header timeout", post(codex.base_url(), "/responses", "silent").send()).await.unwrap();
    assert_eq!(silent.status(), StatusCode::BAD_GATEWAY);

    // 4. Anthropic streamRecovery: a stall after the first frame ends with a retryable error event.
    let stall = within("the anthropic head", post(claude.base_url(), "/v1/messages", "anthropic-stall").send())
        .await
        .unwrap();
    assert_eq!(stall.status(), StatusCode::OK);
    let text = String::from_utf8(within("the recovery event", stall.bytes()).await.unwrap().to_vec()).unwrap();
    assert!(text.contains("message_start"), "{text}");
    assert!(text.contains("overloaded_error"), "{text}");

    wait_until("stalled upstreams released", || up.peer_closed.load(Ordering::SeqCst) >= 3).await;
    codex.shutdown(Duration::from_secs(2)).await;
    codex_idle.shutdown(Duration::from_secs(2)).await;
    claude.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn response_size_request_size_and_slow_request_body_get_explicit_errors() {
    let big = format!("{{\"blob\":\"{}\"}}", "a".repeat(4096));
    let up = raw_upstream(move |_, _| vec![Step::Send(json_reply("200 OK", "", &big))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", up.port),
        &["a1"],
        &tmp,
    );
    cfg.max_response_bytes = Some(1024);
    cfg.max_request_bytes = Some(1024);
    cfg.request_body_timeout_ms = Some(300);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    let resp = client
        .post(format!("{}/v1/messages", proxy.base_url()))
        .header("content-type", "application/json")
        .body(r#"{"model":"claude-sonnet-4","messages":[]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    let err: Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["type"], "proxy_error");

    let oversized = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 2048\r\n\r\n{}",
        "x".repeat(2048)
    );
    let answer = raw_http(proxy.port, oversized.as_bytes()).await;
    assert!(answer.starts_with("HTTP/1.1 413"), "{answer}");

    // The rest of the body never comes: only requestBodyTimeoutMs can answer before raw_http's
    // HANG_GUARD fails the test.
    let slow = raw_http(
        proxy.port,
        b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{",
    )
    .await;
    assert!(slow.starts_with("HTTP/1.1 408"), "{slow}");

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn codex_drops_local_invocation_headers_and_prompt_cache_retention() {
    let up = raw_upstream(|_, _| vec![Step::Send(json_reply("200 OK", "", r#"{"ok":true}"#))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = pool_config(
        PoolKind::Codex,
        format!("http://127.0.0.1:{}/backend-api/codex", up.port),
        &["c1"],
        &tmp,
    );
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let resp = client
        .post(format!("{}/responses", proxy.base_url()))
        .header("content-type", "application/json")
        .header("x-openai-actor-authorization", "Bearer actor-secret")
        .header("x-teamcodex-invocation", "1")
        .body(r#"{"model":"gpt-5","prompt_cache_retention":"24h","input":"hi"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let head = up.heads.lock().unwrap()[0].clone();
    assert!(!head.contains("x-openai-actor-authorization"), "{head}");
    assert!(!head.contains("actor-secret"), "{head}");
    assert!(!head.contains("x-teamcodex-invocation"), "{head}");
    assert!(head.contains("authorization: bearer tok-c1"), "{head}");
    let sent: Value = serde_json::from_slice(&up.bodies.lock().unwrap()[0]).unwrap();
    assert!(sent.get("prompt_cache_retention").is_none(), "{sent}");
    assert_eq!(sent["input"], "hi");

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn a_request_every_account_refused_is_a_prompt_401_even_in_continuity_mode() {
    let up = raw_upstream(|_, _| {
        vec![Step::Send(json_reply(
            "401 Unauthorized",
            "",
            r#"{"error":{"type":"authentication_error"}}"#,
        ))]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = pool_config(
        PoolKind::Codex,
        format!("http://127.0.0.1:{}/backend-api/codex", up.port),
        &["c1", "c2"],
        &tmp,
    );
    cfg.continuity_mode = Some(true);
    cfg.continuity_max_wait_ms = Some(900_000);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let resp = client
        .post(format!("{}/responses", proxy.base_url()))
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-5","input":"hi"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    // Prompt, structurally: a continuity wait re-tries the fleet afterwards, so it would show as
    // more than one request per account (and a 900s wait would trip the client's HANG_GUARD).
    assert_eq!(up.heads.lock().unwrap().len(), 2);

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

/// One request each pool forwards upstream: `(pool, path, body)`.
const DEAD_END_REQUESTS: [(PoolKind, &str, &str); 5] = [
    (PoolKind::Anthropic, "/v1/messages", r#"{"model":"claude-sonnet-4","messages":[]}"#),
    (PoolKind::Codex, "/responses", r#"{"model":"gpt-5","input":"hi"}"#),
    (PoolKind::Grok, "/v1/responses", r#"{"model":"grok-4","input":"hi"}"#),
    (PoolKind::Gateway, "/v1/chat/completions", r#"{"model":"gpt-4o","messages":[]}"#),
    (PoolKind::Cursor, "/aiserver.v1.DashboardService/GetUsage", "{}"),
];

/// A pool of `names` whose upstream must never be asked, with a continuity budget no test may
/// spend (it would outlast the client's `HANG_GUARD`) and a queue that gives up at once.
fn dead_end_config(pool: PoolKind, up: &RawUpstream, names: &[&str], tmp: &tempfile::TempDir) -> TeamProxyConfig {
    let mut cfg = pool_config(pool, format!("http://127.0.0.1:{}", up.port), names, tmp);
    if pool == PoolKind::Cursor {
        hermetic_cursor_lane(&mut cfg, tmp);
    }
    cfg.continuity_mode = Some(pool == PoolKind::Codex);
    cfg.continuity_max_wait_ms = Some(900_000);
    cfg.overflow_queue_timeout_ms = Some(50);
    cfg
}

/// POST `path` and return `(status, Retry-After seconds, the error text, the body)`. Every pool's
/// error shape carries a readable text: `error` itself (Grok) or `error.message`.
async fn dead_end(
    proxy: &teamproxy_server::ProxyHandle,
    path: &str,
    body: &'static str,
) -> (StatusCode, Option<u64>, String, Value) {
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let r = client
        .post(format!("{}{path}", proxy.base_url()))
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    let status = r.status();
    let retry = r.headers().get("retry-after").and_then(|v| v.to_str().ok()?.parse().ok());
    let v: Value = r.json().await.unwrap();
    let text = v["error"].as_str().or(v["error"]["message"].as_str()).unwrap_or_default().to_string();
    (status, retry, text, v)
}

/// A pool nobody can serve until somebody signs in (or turns an account on) says so at once, in
/// every pool: never a usage limit, never a wait.
#[tokio::test]
async fn a_pool_without_a_working_account_is_a_prompt_401_naming_the_cause() {
    let up = raw_upstream(|_, _| vec![Step::Send(json_reply("200 OK", "", "{}"))]).await;
    for (pool, path, body) in DEAD_END_REQUESTS {
        let tmp = tempfile::tempdir().unwrap();
        let proxy = start_proxy_server(dead_end_config(pool, &up, &["a", "b"], &tmp), None, false).await.unwrap();
        let am = proxy.account_manager.clone();
        for (a, reason) in am.list_all_accounts().iter().zip(["auth-revoked", "refresh-failed"]) {
            am.mark_authentication_error(a.id, reason);
        }
        let (status, _, text, v) = dead_end(&proxy, path, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{pool:?}: {v}");
        assert!(text.contains(&format!("{} login", pool.cli_name())), "{pool:?}: {v}");
        assert!(!text.to_lowercase().contains("limit"), "{pool:?}: {v}");
        assert_eq!(v["error"].is_string(), pool == PoolKind::Grok, "{pool:?} error shape: {v}");

        for name in ["a", "b"] {
            assert!(am.set_enabled(name, false));
        }
        let (status, _, text, v) = dead_end(&proxy, path, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{pool:?}: {v}");
        assert!(text.contains("turned off"), "{pool:?}: {v}");
        proxy.shutdown(Duration::from_secs(2)).await;
    }
    assert!(up.heads.lock().unwrap().is_empty(), "nothing was sent upstream");
    up.handle.abort();
}

/// Every account healthy but busy: a short retry, never "exhausted" with a made-up reset time,
/// and never a continuity wait (a slot frees within seconds).
#[tokio::test]
async fn a_pool_that_is_only_busy_answers_503_with_a_short_retry() {
    let up = raw_upstream(|_, _| vec![Step::Send(json_reply("200 OK", "", "{}"))]).await;
    for (pool, path, body) in DEAD_END_REQUESTS {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = dead_end_config(pool, &up, &["a"], &tmp);
        cfg.max_concurrent_per_account = Some(1);
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();
        let held = proxy.account_manager.acquire_account(None, 0, None, None, None).await.unwrap();
        let (status, retry, text, v) = dead_end(&proxy, path, body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{pool:?}: {v}");
        assert!(retry.is_some_and(|s| s <= 5), "{pool:?}: retry-after {retry:?}");
        assert!(!text.contains("xhausted") && !text.contains("limit."), "{pool:?}: {v}");
        proxy.account_manager.release_account(held.id);
        proxy.shutdown(Duration::from_secs(2)).await;
    }
    assert!(up.heads.lock().unwrap().is_empty(), "nothing was sent upstream");
    up.handle.abort();
}

/// One account refused this request for a moment, the other is used up: nothing is busy, so the
/// answer is the upstream's own last 429, not the short "every account is busy" retry.
#[tokio::test]
async fn a_momentary_429_next_to_a_used_up_account_answers_the_upstreams_429() {
    let up = raw_upstream(|head, _| {
        if head.contains("bearer tok-brief") {
            return vec![Step::Send(json_reply(
                "429 Too Many Requests",
                "retry-after: 2\r\n",
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#,
            ))];
        }
        let reset = now_ms() / 1000 + 3600;
        vec![Step::Send(json_reply(
            "429 Too Many Requests",
            &format!(
                "retry-after: 3600\r\nanthropic-ratelimit-unified-status: rejected\r\nanthropic-ratelimit-unified-5h-utilization: 1.0\r\nanthropic-ratelimit-unified-5h-reset: {reset}\r\nx-codex-primary-used-percent: 100\r\nx-codex-primary-window-minutes: 300\r\nx-codex-primary-reset-at: {reset}\r\n"
            ),
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"used up"}}"#,
        ))]
    })
    .await;
    for (i, (pool, path, body)) in DEAD_END_REQUESTS.into_iter().take(2).enumerate() {
        let tmp = tempfile::tempdir().unwrap();
        let proxy = start_proxy_server(dead_end_config(pool, &up, &["brief", "spent"], &tmp), None, false)
            .await
            .unwrap();
        let (status, retry, text, v) = dead_end(&proxy, path, body).await;
        assert_eq!((status, text.as_str()), (StatusCode::TOO_MANY_REQUESTS, "used up"), "{pool:?}: {v}");
        assert_eq!(retry, Some(3600), "{pool:?}");
        assert_eq!(up.heads.lock().unwrap().len(), 2 * (i + 1), "{pool:?}: one try per account");
        proxy.shutdown(Duration::from_secs(2)).await;
    }
    up.handle.abort();
}

/// Logins that need a new sign-in next to an account at its limit: waiting helps, so the answer is
/// the limit (with its reset), whether the login was known bad or refused this very request.
#[tokio::test]
async fn a_pool_mixing_bad_logins_and_a_used_up_account_answers_the_limit() {
    let up = raw_upstream(|head, _| {
        if head.contains("bearer tok-bad") {
            return vec![Step::Send(json_reply("401 Unauthorized", "", r#"{"error":{"type":"authentication_error"}}"#))];
        }
        let reset = now_ms() / 1000 + 3600;
        vec![Step::Send(json_reply(
            "429 Too Many Requests",
            &format!(
                "retry-after: 3600\r\nanthropic-ratelimit-unified-status: rejected\r\nanthropic-ratelimit-unified-5h-utilization: 1.0\r\nanthropic-ratelimit-unified-5h-reset: {reset}\r\n"
            ),
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"used up"}}"#,
        ))]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = dead_end_config(PoolKind::Anthropic, &up, &["bad", "spent"], &tmp);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let (_, path, body) = DEAD_END_REQUESTS[0];
    // The bad login refuses this request, then the other account turns out to be used up.
    let (status, _, text, v) = dead_end(&proxy, path, body).await;
    assert_eq!((status, text.as_str()), (StatusCode::TOO_MANY_REQUESTS, "used up"), "{v}");
    assert_eq!(up.heads.lock().unwrap().len(), 2);

    // Both known from the start.
    let bad = proxy.account_manager.list_all_accounts()[0].id;
    proxy.account_manager.mark_authentication_error(bad, "auth-revoked");
    let (status, retry, _, v) = dead_end(&proxy, path, body).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert!(retry.is_some_and(|s| s > 60), "the account's own reset, not a guess: {retry:?}");
    assert_eq!(up.heads.lock().unwrap().len(), 2, "answered without asking upstream");
    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

/// A Codex pool leaving a used-up account waits for that account's last answer (the next one has
/// room but only one account serves at a time), as long as the continuity budget lasts.
#[tokio::test]
async fn a_codex_switch_waits_for_the_used_up_account_to_finish() {
    let up = raw_upstream(|head, _| {
        assert!(head.contains("bearer tok-b"), "{head}");
        vec![Step::Send(json_reply("200 OK", "", r#"{"ok":true}"#))]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = dead_end_config(PoolKind::Codex, &up, &["a", "b"], &tmp);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let am = proxy.account_manager.clone();
    let busy = am.acquire_account(None, 0, None, None, None).await.unwrap();
    assert_eq!(busy.name, "a");
    am.mark_rate_limited(busy.id, 3_600);
    let (_, path, body) = DEAD_END_REQUESTS[1];
    let mut waiting = Box::pin(dead_end(&proxy, path, body));
    never_finishes("a request behind a draining switch", &mut waiting).await;
    am.release_account(busy.id);
    let (status, _, _, v) = within("the request after the switch", waiting).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

/// A lapsed token whose refresh cannot reach the endpoint: the account is only skipped for this
/// request (its dead token is never sent), the answer is a short retry, and the next request
/// works as soon as the endpoint does.
#[tokio::test]
async fn a_lapsed_token_that_cannot_be_refreshed_right_now_is_a_short_retry() {
    let token_up = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reachable = token_up.clone();
    let up = raw_upstream(move |head, _| {
        if head.starts_with("post /token") {
            return vec![Step::Send(if reachable.load(Ordering::SeqCst) {
                json_reply("200 OK", "", r#"{"access_token":"tok-new","refresh_token":"rt-new","expires_in":3600}"#)
            } else {
                json_reply("503 Service Unavailable", "", "{}")
            })];
        }
        assert!(head.contains("bearer tok-new"), "a lapsed token was sent: {head}");
        vec![Step::Send(json_reply("200 OK", "", r#"{"ok":true}"#))]
    })
    .await;
    for (pool, path, body) in DEAD_END_REQUESTS.into_iter().take(3) {
        token_up.store(false, Ordering::SeqCst);
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = dead_end_config(pool, &up, &["a"], &tmp);
        let token_url = Some(format!("http://127.0.0.1:{}/token", up.port));
        cfg.anthropic_token_url = token_url.clone();
        cfg.codex_token_url = token_url.clone();
        cfg.grok_token_url = token_url;
        cfg.accounts[0].refresh_token = Some("rt-a".to_string());
        cfg.accounts[0].expires_at = Some(now_ms() - 60_000);
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();
        let (status, retry, text, v) = dead_end(&proxy, path, body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{pool:?}: {v}");
        assert!(retry.is_some_and(|s| s <= 5), "{pool:?}: retry-after {retry:?}");
        assert!(text.contains("could not be refreshed"), "{pool:?}: {v}");
        assert_eq!(account_status(&proxy, "a")["status"], "active", "{pool:?}");

        token_up.store(true, Ordering::SeqCst);
        let (status, _, _, v) = dead_end(&proxy, path, body).await;
        assert_eq!(status, StatusCode::OK, "{pool:?}: {v}");
        proxy.shutdown(Duration::from_secs(2)).await;
    }
    up.handle.abort();
}

/// `continuityMaxSleepMs` below the shortest re-check step is a legal setting, not a crash.
#[tokio::test]
async fn a_tiny_continuity_sleep_cap_never_breaks_the_request() {
    let up = raw_upstream(|_, _| vec![Step::Send(json_reply("200 OK", "", r#"{"ok":true}"#))]).await;
    for cap in [0, 100] {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = dead_end_config(PoolKind::Codex, &up, &["a"], &tmp);
        cfg.continuity_max_sleep_ms = Some(cap);
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();
        proxy.account_manager.mark_rate_limited(proxy.account_manager.list_all_accounts()[0].id, 1);
        let (_, path, body) = DEAD_END_REQUESTS[1];
        let (status, _, _, v) = dead_end(&proxy, path, body).await;
        assert_eq!(status, StatusCode::OK, "cap {cap}: {v}");
        proxy.shutdown(Duration::from_secs(2)).await;
    }
    up.handle.abort();
}

#[tokio::test]
async fn cursor_http1_429_passes_through_and_model_window_429_never_throttles_the_account() {
    let up = raw_upstream(|head, _| {
        if head.contains("bearer tok-k1") && head.contains("/v1/messages") {
            let reset = now_ms() / 1000 + 3600;
            return vec![Step::Send(json_reply(
                "429 Too Many Requests",
                &format!(
                    "retry-after: 60\r\nanthropic-ratelimit-unified-7d_oi-utilization: 1.0\r\nanthropic-ratelimit-unified-7d_oi-reset: {reset}\r\n"
                ),
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"model window"}}"#,
            ))];
        }
        if head.contains("/aiserver.v1.") {
            return vec![Step::Send(json_reply(
                "429 Too Many Requests",
                "retry-after: 30\r\n",
                r#"{"code":"resource_exhausted"}"#,
            ))];
        }
        vec![Step::Send(json_reply("200 OK", "", r#"{"ok":true}"#))]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut cursor_cfg = pool_config(
        PoolKind::Cursor,
        format!("http://127.0.0.1:{}", up.port),
        &["u1", "u2"],
        &tmp,
    );
    hermetic_cursor_lane(&mut cursor_cfg, &tmp);
    let claude_cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", up.port),
        &["k1", "k2"],
        &tmp,
    );
    let cursor = start_proxy_server(cursor_cfg, None, false).await.unwrap();
    let claude = start_proxy_server(claude_cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    // Cursor over HTTP/1.1: the upstream 429 reaches the client untouched, no failover.
    let r = client
        .post(format!("{}/aiserver.v1.DashboardService/GetUsage", cursor.base_url()))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.headers()["retry-after"], "30");
    assert_eq!(up.heads.lock().unwrap().len(), 1);
    assert!(account_status(&cursor, "u1")["rateLimitedUntil"].is_null());

    // Anthropic model-window (7d_oi) 429: fail over for that model, no account-wide throttle.
    let r = client
        .post(format!("{}/v1/messages", claude.base_url()))
        .header("content-type", "application/json")
        .body(r#"{"model":"claude-fable-5","messages":[]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(account_status(&claude, "k1")["rateLimitedUntil"].is_null());

    cursor.shutdown(Duration::from_secs(2)).await;
    claude.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn anthropic_subscription_403_parks_persists_and_fails_over_and_lone_404_stays_404() {
    let up = raw_upstream(|head, body| {
        if String::from_utf8_lossy(body).contains("claude-missing") {
            return vec![Step::Send(json_reply(
                "404 Not Found",
                "",
                r#"{"type":"error","error":{"type":"not_found_error","message":"model: claude-missing"}}"#,
            ))];
        }
        if head.contains("bearer tok-s1") {
            return vec![Step::Send(json_reply(
                "403 Forbidden",
                "",
                r#"{"type":"error","error":{"type":"permission_error","message":"no","details":{"error_code":"oauth_not_allowed_for_organization"}}}"#,
            ))];
        }
        vec![Step::Send(json_reply("200 OK", "", r#"{"ok":true}"#))]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", up.port),
        &["s1", "s2"],
        &tmp,
    );
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let proxy = start_proxy_server(cfg, Some(cfg_path.clone()), false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    let r = client
        .post(format!("{}/v1/messages", proxy.base_url()))
        .header("content-type", "application/json")
        .body(r#"{"model":"claude-sonnet-4","messages":[]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let s1 = account_status(&proxy, "s1");
    assert_eq!(s1["status"], "error");
    assert_eq!(s1["errorReason"], "subscription-disabled");
    wait_until("subscriptionDisabled persisted", || {
        load_config(&cfg_path).unwrap().unwrap().accounts[0].subscription_disabled == Some(true)
    })
    .await;

    // A model no account serves: the real 404 passes through (never a 429).
    let r = client
        .post(format!("{}/v1/messages", proxy.base_url()))
        .header("content-type", "application/json")
        .body(r#"{"model":"claude-missing","messages":[]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn repeated_headers_survive_and_connection_listed_and_local_keys_never_leave() {
    let up = raw_upstream(|_, _| {
        vec![Step::Send(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nSet-Cookie: a=1\r\nSet-Cookie: b=2\r\nConnection: close, x-up-hop\r\nX-Up-Hop: 1\r\n\r\n{}"
                .to_vec(),
        )]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", up.port),
        &["a1"],
        &tmp,
    );
    let key = cfg.proxy.api_key.clone().unwrap();
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();

    let body = r#"{"model":"claude-sonnet-4","messages":[]}"#;
    let answer = raw_http(
        proxy.port,
        format!(
            "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAnthropic-Beta: one\r\nAnthropic-Beta: two\r\nConnection: close, x-drop\r\nX-Drop: secret\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    )
    .await
    .to_ascii_lowercase();
    assert!(answer.starts_with("http/1.1 200"), "{answer}");
    assert!(answer.contains("set-cookie: a=1") && answer.contains("set-cookie: b=2"), "{answer}");
    assert!(!answer.contains("x-up-hop"), "{answer}");
    let head = up.heads.lock().unwrap()[0].clone();
    assert!(head.contains("anthropic-beta: one") && head.contains("anthropic-beta: two"), "{head}");
    assert!(!head.contains("x-drop"), "{head}");

    // The untouched OAuth relay never forwards the local proxy key.
    let oauth_body = r#"{"grant_type":"refresh_token"}"#;
    let answer = raw_http(
        proxy.port,
        format!(
            "POST /v1/oauth/token HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-Api-Key: {key}\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n{oauth_body}",
            oauth_body.len()
        )
        .as_bytes(),
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let head = up.heads.lock().unwrap()[1].clone();
    assert!(head.starts_with("post /v1/oauth/token"), "{head}");
    assert!(!head.contains(&key.to_ascii_lowercase()), "{head}");

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn serve_strips_only_the_matching_remote_token_so_byok_basic_auth_is_judged() {
    let up = raw_upstream(|_, _| vec![Step::Send(json_reply("200 OK", "", r#"{"ok":true}"#))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", up.port),
        &["a1"],
        &tmp,
    );
    let remote_token = "remote-token-basic-auth-check-123456";
    cfg.remote = Some(RemoteConfig {
        enabled: true,
        token: Some(remote_token.to_string()),
        port: None,
        allow_logins: vec!["alice@example.com".to_string()],
        extra: Default::default(),
    });
    let byok_path = std::path::PathBuf::from(cfg.shared_byok_config.clone().unwrap());
    ensure_shared_byok_config(&byok_path).unwrap();
    set_shared_byok_basic_auth(&byok_path, "teamuser", "Right-Pass-1").unwrap();
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let call = |basic: String| {
        client
            .post(format!("{}/byok/v1/messages", proxy.base_url()))
            .header("tailscale-user-login", "alice@example.com")
            .header("x-api-key", remote_token)
            .header("authorization", basic)
            .header("content-type", "application/json")
            .body(r#"{"model":"claude-sonnet-4","messages":[]}"#)
            .send()
    };
    let wrong = call(basic_auth_header("teamuser", "wrong")).await.unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    let right = call(basic_auth_header("teamuser", "Right-Pass-1")).await.unwrap();
    assert_eq!(right.status(), StatusCode::OK);

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn draining_answers_new_requests_503_with_connection_close_while_streams_finish() {
    use futures_util::{FutureExt, StreamExt};
    // The stream stays in flight until the test has seen the drain refuse a new request.
    let finish_stream = Arc::new(tokio::sync::Notify::new());
    let gate = finish_stream.clone();
    let up = raw_upstream(move |_, _| {
        vec![
            Step::Send(sse_head()),
            Step::Send(SSE_MESSAGE_START.to_vec()),
            Step::WaitFor(gate.clone()),
            Step::Send(SSE_MESSAGE_STOP.to_vec()),
        ]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", up.port),
        &["a1"],
        &tmp,
    );
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let port = proxy.port;
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let resp = client
        .post(format!("{}/v1/messages", proxy.base_url()))
        .header("content-type", "application/json")
        .body(r#"{"model":"claude-sonnet-4","stream":true,"messages":[]}"#)
        .send()
        .await
        .unwrap();
    let mut stream = resp.bytes_stream();
    let first = stream.next().await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&first).contains("message_start"));

    // The first poll of `shutdown` marks the proxy draining before it waits on the open stream
    // (whose end the drain deadline must not cut: HANG_GUARD).
    let mut shutdown = Box::pin(proxy.shutdown(HANG_GUARD));
    assert!((&mut shutdown).now_or_never().is_none(), "the drain waits for the open stream");
    let refused = raw_http(port, b"GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .to_ascii_lowercase();
    assert!(refused.starts_with("http/1.1 503"), "{refused}");
    assert!(refused.contains("connection: close"), "{refused}");

    // The in-flight stream still completes.
    finish_stream.notify_one();
    let mut rest = Vec::new();
    while let Some(chunk) = stream.next().await {
        rest.extend_from_slice(&chunk.unwrap());
    }
    assert!(String::from_utf8_lossy(&rest).contains("message_stop"));
    within("the drain to finish", shutdown).await;
    up.handle.abort();
}

#[tokio::test]
async fn server_state_file_is_removed_only_by_the_run_that_owns_it() {
    let up = raw_upstream(|_, _| vec![Step::Send(json_reply("200 OK", "", "{}"))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", up.port),
        &["a1"],
        &tmp,
    );
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let state_of = || teamproxy_core::config::read_server_state(&cfg_path);

    // 1. The owner removes its own file.
    let proxy = start_proxy_server(cfg.clone(), Some(cfg_path.clone()), true).await.unwrap();
    assert_eq!(state_of().unwrap().lifecycle_id.as_deref(), Some(proxy.lifecycle_id()));
    proxy.shutdown(Duration::from_secs(2)).await;
    assert!(state_of().is_none());

    // 2. A newer run replaced the file: the old run leaves it alone.
    let proxy = start_proxy_server(cfg.clone(), Some(cfg_path.clone()), true).await.unwrap();
    let mut newer = state_of().unwrap();
    newer.lifecycle_id = Some("newer-run".to_string());
    teamproxy_core::config::write_server_state(&cfg_path, &newer).unwrap();
    proxy.shutdown(Duration::from_secs(2)).await;
    assert_eq!(state_of().unwrap().lifecycle_id.as_deref(), Some("newer-run"));

    // 3. A run that never wrote the file never removes it.
    let proxy = start_proxy_server(cfg, Some(cfg_path.clone()), false).await.unwrap();
    proxy.shutdown(Duration::from_secs(2)).await;
    assert_eq!(state_of().unwrap().lifecycle_id.as_deref(), Some("newer-run"));
    up.handle.abort();
}

// ── Server identity proof (#126/#127): `GET /teamproxy/identity?nonce=<hex>` ──────────────

const IDENTITY_KEY: &str = "tp-identity-proxy-key-1234567890";

fn identity_config(tmp: &tempfile::TempDir) -> TeamProxyConfig {
    let mut cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", closed_port()),
        &["a1"],
        tmp,
    );
    cfg.proxy.api_key = Some(IDENTITY_KEY.to_string());
    cfg
}

async fn get_identity(client: &reqwest::Client, proxy_port: u16, nonce: &str) -> reqwest::Response {
    let url = format!("http://127.0.0.1:{proxy_port}{IDENTITY_PATH}?nonce={nonce}");
    client.get(url).send().await.unwrap()
}

async fn identity_body(client: &reqwest::Client, proxy_port: u16, nonce: &str) -> Value {
    let resp = get_identity(client, proxy_port, nonce).await;
    resp.json().await.unwrap()
}

#[tokio::test]
async fn identity_endpoint_is_loopback_only_and_needs_no_key() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = identity_config(&tmp);
    let remote_token = "remote-identity-token-1234567890ab";
    cfg.remote = Some(RemoteConfig {
        enabled: true,
        token: Some(remote_token.to_string()),
        port: Some(8456),
        allow_logins: vec!["alice@example.com".to_string()],
        extra: Default::default(),
    });
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    // A client with no key at all.
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    // Loopback, no key: answered, and the proof is bound to key, nonce, run and port.
    let nonce = new_identity_nonce();
    let resp = get_identity(&client, proxy.port, &nonce).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    let lifecycle_id = body["lifecycleId"].as_str().unwrap();
    let proof = body["proof"].as_str().unwrap();
    assert_eq!(lifecycle_id, proxy.lifecycle_id());
    let port = proxy.port;
    let verifies = |key: &str| verify_identity_proof(key, &nonce, lifecycle_id, port, proof);
    assert!(verifies(IDENTITY_KEY));
    assert!(!verifies("another-key"));
    assert!(body.get("apiKey").is_none(), "{body}");

    // A Tailscale-served caller never reaches it, even with an allowed login and a valid token.
    let served = client
        .get(format!("{}{IDENTITY_PATH}?nonce={nonce}", proxy.base_url()))
        .header("tailscale-user-login", "alice@example.com")
        .header("x-api-key", remote_token)
        .send()
        .await
        .unwrap();
    assert_eq!(served.status(), StatusCode::FORBIDDEN);

    // A rebound page (non-loopback `Host`) is refused like the rest of `/teamproxy/*`.
    let rebound = raw_http(
        proxy.port,
        format!(
            "GET {IDENTITY_PATH}?nonce={nonce} HTTP/1.1\r\nHost: evil.example:{}\r\nConnection: close\r\n\r\n",
            proxy.port
        )
        .as_bytes(),
    )
    .await
    .to_ascii_lowercase();
    assert!(rebound.starts_with("http/1.1 403"), "{rebound}");

    // A missing or malformed nonce gets no proof.
    for bad in ["", "abc", &"z".repeat(64), &"a".repeat(129)] {
        let resp = get_identity(&client, proxy.port, bad).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "nonce {bad:?}");
    }
    let no_query = client
        .get(format!("{}{IDENTITY_PATH}", proxy.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(no_query.status(), StatusCode::BAD_REQUEST);

    // Only `GET` is open without the key.
    let post = client
        .post(format!("{}{IDENTITY_PATH}?nonce={nonce}", proxy.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(post.status(), StatusCode::UNAUTHORIZED);

    // The rest of `/teamproxy/*` still needs the key.
    let status = client
        .get(format!("{}/teamproxy/status", proxy.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(status.status(), StatusCode::UNAUTHORIZED);
    proxy.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn identity_endpoint_proof_matches_server_state_lifecycle_id() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let cfg = identity_config(&tmp);
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let proxy = start_proxy_server(cfg, Some(cfg_path.clone()), true)
        .await
        .unwrap();
    let state = teamproxy_core::config::read_server_state(&cfg_path).unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    let nonce = new_identity_nonce();
    let body = identity_body(&client, state.port, &nonce).await;
    let lifecycle_id = body["lifecycleId"].as_str().unwrap();
    assert_eq!(Some(lifecycle_id), state.lifecycle_id.as_deref());
    // The proof names the port the state file advertises (the bound port).
    assert_eq!(state.port, proxy.port);
    assert!(verify_identity_proof(
        IDENTITY_KEY,
        &nonce,
        lifecycle_id,
        state.port,
        body["proof"].as_str().unwrap()
    ));
    // Each challenge gets its own answer.
    let other_nonce = new_identity_nonce();
    let other = identity_body(&client, state.port, &other_nonce).await;
    assert_ne!(other["proof"], body["proof"]);
    proxy.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn server_state_file_advertises_identity_proof() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let cfg = identity_config(&tmp);
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let proxy = start_proxy_server(cfg, Some(cfg_path.clone()), true)
        .await
        .unwrap();
    let state = teamproxy_core::config::read_server_state(&cfg_path).unwrap();
    assert_eq!(state.identity_proof, Some(IDENTITY_PROOF_VERSION));
    let state_path = teamproxy_core::config::get_server_state_path(&cfg_path);
    let raw = std::fs::read_to_string(state_path).unwrap();
    assert!(raw.contains("\"identityProof\": 1"), "{raw}");
    proxy.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn remote_settings_follow_the_config_file_and_reload_keeps_the_bound_port() {
    let up = raw_upstream(|_, _| vec![Step::Send(json_reply("200 OK", "", "{}"))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let mut cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", up.port),
        &["a1", "a2"],
        &tmp,
    );
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let ctl = control_client(&cfg);
    let proxy = start_proxy_server(cfg.clone(), Some(cfg_path.clone()), false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let remote_token = "remote-token-mtime-reload-1234567890";
    let serve_status = |token: &str| {
        client
            .get(format!("{}/teamproxy/status", proxy.base_url()))
            .header("tailscale-user-login", "alice@example.com")
            .header("x-api-key", token.to_string())
            .send()
    };

    let off = serve_status(remote_token).await.unwrap();
    assert_eq!(off.status(), StatusCode::FORBIDDEN);

    // `remote on` writes the config file: the running proxy follows it without a restart.
    let first_write = std::fs::metadata(&cfg_path).unwrap().modified().unwrap();
    cfg.remote = Some(RemoteConfig {
        enabled: true,
        token: Some(remote_token.to_string()),
        port: None,
        allow_logins: vec!["alice@example.com".to_string()],
        extra: Default::default(),
    });
    save_config_atomic(&cfg_path, &cfg).unwrap();
    // A later save carries a later mtime; set it outright so a coarse filesystem clock (both
    // saves in one tick) cannot hide the change the proxy watches for.
    std::fs::File::options()
        .write(true)
        .open(&cfg_path)
        .unwrap()
        .set_modified(first_write + Duration::from_secs(1))
        .unwrap();
    let on = serve_status(remote_token).await.unwrap();
    assert_eq!(on.status(), StatusCode::OK);

    // A wrong token is answered after a back-off delay.
    let started = std::time::Instant::now();
    let bad = serve_status("not-the-token").await.unwrap();
    assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);
    assert!(started.elapsed() >= Duration::from_millis(200));

    // Live reload and account actions keep the port this process actually bound.
    assert_eq!(proxy.reload_from_disk().await.unwrap(), 2);
    let disabled = ctl
        .post(format!("{}/teamproxy/accounts/2/disable", proxy.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(disabled.status(), StatusCode::OK);
    let byok: Value = ctl
        .get(format!("{}/teamproxy/byok/status", proxy.base_url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let base_url = byok["baseUrl"].as_str().unwrap();
    assert!(base_url.contains(&format!(":{}/", proxy.port)), "{base_url}");

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn manual_reset_credit_needs_a_named_account_and_reports_failure_as_409() {
    let up = raw_upstream(|head, _| {
        if head.contains("/wham/rate-limit-reset-credits/consume") {
            return vec![Step::Send(json_reply("500 Internal Server Error", "", r#"{"error":"x"}"#))];
        }
        vec![Step::Send(json_reply("200 OK", "", "{}"))]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = pool_config(
        PoolKind::Codex,
        format!("http://127.0.0.1:{}/backend-api/codex", up.port),
        &["c1"],
        &tmp,
    );
    let ctl = control_client(&cfg);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let route = format!("{}/teamclaude/codex/reset-credit", proxy.base_url());

    let unnamed = ctl.post(&route).send().await.unwrap();
    assert_eq!(unnamed.status(), StatusCode::NOT_FOUND);
    let unknown = ctl.post(format!("{route}?account=nope")).send().await.unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    let with_body = ctl.post(format!("{route}?account=c1")).body("{}").send().await.unwrap();
    assert_eq!(with_body.status(), StatusCode::BAD_REQUEST);
    assert!(up.heads.lock().unwrap().is_empty());

    // URL-encoded name; the consume POST fails upstream → 409 (nothing was reset).
    let failed = ctl.post(format!("{route}?account=c%31")).send().await.unwrap();
    assert_eq!(failed.status(), StatusCode::CONFLICT);
    let out: Value = failed.json().await.unwrap();
    assert_eq!(out["account"], "c1");
    assert_eq!(out["reset"], false);
    assert!(up
        .heads
        .lock()
        .unwrap()
        .iter()
        .any(|h| h.contains("/wham/rate-limit-reset-credits/consume")));

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn agy_server_start_discovers_and_caches_an_unconfigured_oauth_client() {
    // A fake agy binary carrying candidate client strings, verified against a loopback token
    // endpoint (400 invalid_grant = the pair is valid, 401 invalid_client = it is not).
    let secret_prefix = ["GOC", "SPX-"].concat();
    let good_secret = format!("{secret_prefix}ProxyStartSecret1234567890ab");
    let bad_secret = format!("{secret_prefix}ProxyWrongSecret1234567890ab");
    let good_id = format!("{}-{}.{}", "1071006060591", "proxystart01", "apps.googleusercontent.com");
    let server_secret = good_secret.clone();
    let up = raw_upstream(move |_, body| {
        if String::from_utf8_lossy(body).contains(&server_secret) {
            vec![Step::Send(json_reply("400 Bad Request", "", r#"{"error":"invalid_grant"}"#))]
        } else {
            vec![Step::Send(json_reply("401 Unauthorized", "", r#"{"error":"invalid_client"}"#))]
        }
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let fake_bin = tmp.path().join("agy");
    std::fs::write(&fake_bin, format!("ELF..{good_id}..{bad_secret}..{good_secret}TAIL")).unwrap();
    std::env::set_var("TEAMAGY_AGY_BIN", &fake_bin);

    let cfg_path = tmp.path().join("teamagy.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
    isolate_shared_byok(&mut cfg, &tmp);
    cfg.proxy.port = 0;
    cfg.proxy.host = Some("127.0.0.1".to_string());
    cfg.agy_upstream = Some(format!("http://127.0.0.1:{}", up.port));
    cfg.agy_token_url = Some(format!("http://127.0.0.1:{}/token", up.port));
    cfg.active_warmup = Some(false);
    cfg.accounts = vec![AccountConfig {
        name: "agy-1".to_string(),
        account_type: "oauth".to_string(),
        provider: Some("agy".to_string()),
        access_token: Some("agy-tok".to_string()),
        enabled: Some(true),
        ..Default::default()
    }];
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let proxy = start_proxy_server(cfg, Some(cfg_path.clone()), false).await.unwrap();
    std::env::remove_var("TEAMAGY_AGY_BIN");

    let disk = load_config(&cfg_path).unwrap().unwrap();
    assert_eq!(disk.agy_oauth_client_id.as_deref(), Some(good_id.as_str()));
    assert_eq!(disk.agy_oauth_client_secret.as_deref(), Some(good_secret.as_str()));

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn manual_use_of_an_account_at_its_limit_remeasures_it_once_first() {
    let up = raw_upstream(|head, _| {
        let reset = now_ms() / 1000 + 3600;
        if head.starts_with("get /backend-api/wham/usage") {
            let body = json!({
                "rate_limit": { "primary_window": { "window_minutes": 300, "used_percent": 5, "reset_at": reset } }
            })
            .to_string();
            return vec![Step::Send(json_reply("200 OK", "", &body))];
        }
        vec![Step::Send(json_reply(
            "200 OK",
            &format!(
                "x-codex-primary-used-percent: 100\r\nx-codex-primary-window-minutes: 300\r\nx-codex-primary-reset-at: {reset}\r\n"
            ),
            r#"{"ok":true}"#,
        ))]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = pool_config(
        PoolKind::Codex,
        format!("http://127.0.0.1:{}/backend-api/codex", up.port),
        &["c1", "c2"],
        &tmp,
    );
    let ctl = control_client(&cfg);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    // The response meter puts c1 at 100% of its 5h window.
    let r = client
        .post(format!("{}/responses", proxy.base_url()))
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-5","input":"hi"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(!account_status(&proxy, "c1")["usable"].as_bool().unwrap());

    // `use` measures it once (5% upstream) instead of refusing on the stale 100%.
    let used = ctl
        .post(format!("{}/teamproxy/accounts/1/use", proxy.base_url()))
        .json(&json!({ "name": "c1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(used.status(), StatusCode::OK);
    assert!(up
        .heads
        .lock()
        .unwrap()
        .iter()
        .any(|h| h.starts_with("get /backend-api/wham/usage")));

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn cursor_http1_agent_stream_first_frame_exhaustion_fails_over() {
    let up = raw_upstream(|head, _| {
        let mut head_bytes =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/connect+proto\r\nConnection: close\r\n\r\n".to_vec();
        if head.contains("bearer tok-u1") {
            head_bytes.extend(connect_error_frame("resource_exhausted", "out of usage"));
            return vec![Step::Send(head_bytes)];
        }
        // u2: one data envelope, then a clean end-of-stream envelope.
        head_bytes.extend([0x00, 0, 0, 0, 2]);
        head_bytes.extend(b"ok");
        head_bytes.extend([0x02, 0, 0, 0, 2]);
        head_bytes.extend(b"{}");
        vec![Step::Send(head_bytes)]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = pool_config(
        PoolKind::Cursor,
        format!("http://127.0.0.1:{}", closed_port()),
        &["u1", "u2"],
        &tmp,
    );
    hermetic_cursor_lane(&mut cfg, &tmp);
    cfg.cursor_agent_upstream = Some(format!("http://127.0.0.1:{}", up.port));
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let resp = client
        .post(format!("{}/agent.v1.AgentService/Run", proxy.base_url()))
        .header("content-type", "application/connect+proto")
        .body(vec![0u8, 0, 0, 0, 0])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.bytes().await.unwrap();
    assert_eq!(&body[5..7], b"ok", "the client sees u2's stream");
    assert!(!account_status(&proxy, "u1")["rateLimitedUntil"].is_null());
    {
        let heads = up.heads.lock().unwrap();
        let agent_heads: Vec<&String> = heads
            .iter()
            .filter(|h| h.starts_with("post /agent.v1.agentservice/run "))
            .collect();
        assert_eq!(agent_heads.len(), 2, "expected 2 agent attempts, got: {heads:?}");
        assert_eq!(heads.len(), 2, "unexpected non-agent traffic on agent upstream: {heads:?}");
    }

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

/// Short overload backoff for the 5xx / global-429 budget tests, injected through this server's
/// own config (never a process-wide env var that would leak into every concurrent test); the
/// retry count keeps its default of 6.
fn fast_overload_backoff(cfg: &mut TeamProxyConfig) {
    cfg.overload_backoff_base_ms = Some(50);
    cfg.overload_backoff_cap_ms = Some(50);
}

#[tokio::test]
async fn replay_safe_5xx_on_a_large_pool_spends_its_backoff_budget_and_stays_5xx() {
    let up = raw_upstream(|_, _| vec![Step::Send(json_reply("503 Service Unavailable", "", "{}"))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", up.port),
        &["a", "b", "c"],
        &tmp,
    );
    fast_overload_backoff(&mut cfg);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let r = client
        .get(format!("{}/v1/models", proxy.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE, "never turned into a 429");
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["error"]["type"], "overloaded_error");
    // Every account once per pass: the first pass plus 6 backoff passes.
    assert_eq!(up.heads.lock().unwrap().len(), 3 * (6 + 1));

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

/// A 5xx that names a wait longer than the overload backoff may take is the client's to wait out:
/// the 5xx goes back at once with its Retry-After, instead of a GET that sleeps for an hour.
#[tokio::test]
async fn a_replay_safe_5xx_naming_a_long_wait_is_answered_at_once_with_it() {
    let up = raw_upstream(|_, _| {
        vec![Step::Send(json_reply("503 Service Unavailable", "retry-after: 3600\r\n", "{}"))]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", up.port),
        &["a", "b"],
        &tmp,
    );
    fast_overload_backoff(&mut cfg);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let r = client.get(format!("{}/v1/models", proxy.base_url())).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers()["retry-after"], "3600");
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["error"]["type"], "overloaded_error");
    assert_eq!(up.heads.lock().unwrap().len(), 2, "each account once, no backoff pass");

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

/// A client that stops reading its stream (a suspended process, its connection left open) gives
/// the account slot back once the stream's time limit passes, and what it reads afterwards is
/// visibly cut short.
#[tokio::test]
async fn a_client_that_stops_reading_its_stream_releases_the_slot() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // More than every socket buffer on the way can hold.
    let filler = format!("event: ping\ndata: {{\"type\":\"ping\",\"pad\":\"{}\"}}\n\n", "x".repeat(1024)).repeat(1024);
    let up = raw_upstream(move |head, _| {
        if !head.starts_with("post ") {
            return vec![Step::Send(json_reply("200 OK", "", "{}"))]; // the usage poll afterwards
        }
        let mut steps = vec![Step::Send(sse_head())];
        steps.extend((0..64).map(|_| Step::Send(filler.clone().into_bytes())));
        steps.push(Step::HoldUntilPeerClose);
        steps
    })
    .await;
    let mut streams = 0;
    // Anthropic relays whole recovered frames, Codex passes the bytes through: two relays.
    for (pool, path, body) in DEAD_END_REQUESTS.into_iter().take(2) {
        for (idle_ms, total_ms) in [(1_000, None), (HANG_GUARD.as_millis() as u64, Some(1_000))] {
            let tmp = tempfile::tempdir().unwrap();
            let mut cfg = dead_end_config(pool, &up, &["a"], &tmp);
            cfg.stream_idle_timeout_ms = Some(idle_ms);
            cfg.stream_total_timeout_ms = total_ms;
            let proxy = start_proxy_server(cfg, None, false).await.unwrap();
            // A fixed small receive buffer: the kernel stops taking bytes at once.
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.set_recv_buffer_size(16 * 1024).unwrap();
            let mut client = socket.connect(SocketAddr::from(([127, 0, 0, 1], proxy.port))).await.unwrap();
            client
                .write_all(
                    format!(
                        "POST {path} HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            streams += 1;
            wait_until("the upstream to be asked", || {
                up.heads.lock().unwrap().iter().filter(|h| h.starts_with("post ")).count() == streams
            })
            .await;
            wait_until("the stalled stream to release its slot and count", || {
                account_status(&proxy, "a")["inflight"] == 0 && proxy.active_requests() == 0
            })
            .await;
            let mut got = Vec::new();
            let _ = within("the rest of the cut stream", client.read_to_end(&mut got)).await;
            assert!(got.starts_with(b"HTTP/1.1 200"), "{pool:?}");
            assert!(!got.ends_with(b"0\r\n\r\n"), "{pool:?}: the cut stream looks complete");
            proxy.shutdown(Duration::from_secs(2)).await;
        }
    }
    up.handle.abort();
}

/// A connection that never finishes its request head, or sits idle after an answer, is closed: an
/// open bind would otherwise let anyone use up the file descriptors without a key.
#[tokio::test]
async fn a_connection_without_a_whole_request_head_is_closed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let up = raw_upstream(|_, _| vec![Step::Send(json_reply("200 OK", "", "{}"))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = pool_config(PoolKind::Anthropic, format!("http://127.0.0.1:{}", up.port), &["a"], &tmp);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let (relay_port, relay_stop) =
        start_remote_relay(proxy.base_url(), "token-for-idle-connections".to_string()).await.unwrap();
    let mut open = Vec::new();
    for port in [proxy.port, relay_port] {
        for request in ["GET /v1/models HT", "GET /v1/models HTTP/1.1\r\nhost: 127.0.0.1\r\n\r\n"] {
            let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            c.write_all(request.as_bytes()).await.unwrap();
            if request.ends_with("\r\n\r\n") {
                let mut buf = [0u8; 4096];
                assert!(within("the answer", c.read(&mut buf)).await.unwrap() > 0);
            }
            open.push((port == proxy.port, request, c));
        }
    }
    // Virtual time from here on: the deadline costs nothing, and without one this waits it out.
    tokio::time::pause();
    let limit = tokio::time::Instant::now() + 10 * HANG_GUARD;
    for (own, request, mut c) in open {
        let mut rest = Vec::new();
        let closed = tokio::time::timeout_at(limit, c.read_to_end(&mut rest)).await;
        assert!(closed.is_ok(), "still open (proxy itself: {own}): {request:?}");
    }
    tokio::time::resume();
    let _ = relay_stop.send(true);
    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn continuity_global_429_waits_out_its_deadline_and_replays_the_upstream_429() {
    let up = raw_upstream(|_, _| {
        vec![Step::Send(json_reply(
            "429 Too Many Requests",
            "retry-after: 1\r\n",
            r#"{"error":{"type":"upstream_marker_429"}}"#,
        ))]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let names = ["a", "b", "c", "d", "e", "f"];
    let mut cfg = pool_config(
        PoolKind::Codex,
        format!("http://127.0.0.1:{}/backend-api/codex", up.port),
        &names,
        &tmp,
    );
    fast_overload_backoff(&mut cfg);
    cfg.continuity_mode = Some(true);
    cfg.continuity_max_wait_ms = Some(7000);
    // Every account is tried in each pass, so the old fixed cap (4n+8 = 32 loops) was reached
    // after ~5 one-second cooldowns, well inside this 7 s budget.
    cfg.rate_limit_failovers = Some(names.len() - 1);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let started = std::time::Instant::now();
    let r = client
        .post(format!("{}/responses", proxy.base_url()))
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-5","input":"hi"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["error"]["type"], "upstream_marker_429", "{body}");
    // Held for the continuity budget (many more passes than the old fixed loop cap allowed).
    assert!(started.elapsed() >= Duration::from_millis(6500));
    assert!(up.heads.lock().unwrap().len() > names.len() * 4 + 8);

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn cursor_lane_over_http1_is_local_only_answers_the_key_exchange_and_strips_its_prefix() {
    use teamproxy_server::cursor_lane::cursor_lane_api_key;
    let up = raw_upstream(|_, _| vec![Step::Send(json_reply("200 OK", "", r#"{"up":true}"#))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = pool_config(PoolKind::Cursor, format!("http://127.0.0.1:{}", up.port), &["u1"], &tmp);
    hermetic_cursor_lane(&mut cfg, &tmp);
    let remote_token = "remote-token-cursor-lane-fence-12345";
    cfg.remote = Some(RemoteConfig {
        enabled: true,
        token: Some(remote_token.to_string()),
        port: None,
        allow_logins: vec!["alice@example.com".to_string()],
        extra: Default::default(),
    });
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let lane = |p: &str| format!("{}/teamcursor-lane{p}", proxy.base_url());

    // ① Through tailscale serve (not a local caller) the lane is refused, never relayed.
    let fenced = client
        .post(lane("/aiserver.v1.AiService/Anything"))
        .header("tailscale-user-login", "alice@example.com")
        .header("x-api-key", remote_token)
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(fenced.status(), StatusCode::FORBIDDEN);
    assert!(up.heads.lock().unwrap().is_empty());

    // ② The per-process key exchange is answered locally: right key → session token, wrong → 401.
    let ok: Value = client
        .post(lane("/auth/exchange_user_api_key"))
        .header("authorization", format!("Bearer {}", cursor_lane_api_key()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ok["accessToken"].as_str().is_some_and(|t| !t.is_empty()), "{ok}");
    let bad = client
        .post(lane("/auth/exchange_user_api_key"))
        .header("authorization", "Bearer key_wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);
    // Emptied plugin/skill RPC: an empty JSON message, answered locally.
    let empty = client
        .post(lane("/aiserver.v1.DashboardService/GetEffectiveUserPlugins"))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(empty.status(), StatusCode::OK);
    assert_eq!(empty.text().await.unwrap(), "{}");
    assert!(up.heads.lock().unwrap().is_empty());

    // ③ Any other lane call goes upstream without the prefix, under the account's bearer.
    let relayed = client
        .post(lane("/aiserver.v1.AiService/Anything?x=1"))
        .header("authorization", "Bearer lane-session-token")
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(relayed.status(), StatusCode::OK);
    let head = up.heads.lock().unwrap()[0].clone();
    assert!(head.starts_with("post /aiserver.v1.aiservice/anything?x=1 http/1.1"), "{head}");
    assert!(head.contains("authorization: bearer tok-u1"), "{head}");
    assert!(!head.contains("lane-session-token"), "{head}");

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn cursor_pool_on_all_ipv4_interfaces_also_listens_on_ipv6_loopback() {
    // Skip cleanly where the host has no IPv6 loopback at all.
    if TcpListener::bind("[::1]:0").await.is_err() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let nowhere = format!("http://127.0.0.1:{}", closed_port());
    let mut cfg = pool_config(PoolKind::Cursor, nowhere, &["u1"], &tmp);
    hermetic_cursor_lane(&mut cfg, &tmp);
    cfg.proxy.host = Some("0.0.0.0".to_string());
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let v6 = TcpStream::connect(("::1", proxy.port)).await;
    assert!(v6.is_ok(), "cursor-agent dials ::1 first for localhost");
    drop(v6);
    proxy.shutdown(Duration::from_secs(2)).await;
}

// ── 2nd security hardening: control bodies, remote BYOK, DNS rebinding, BYOK paths ──

/// A tailscale-served request as the local `tailscale serve` hands it over (allowed login +
/// remote token).
fn as_served(rb: reqwest::RequestBuilder, token: &str) -> reqwest::RequestBuilder {
    rb.header("tailscale-user-login", "alice@example.com").header("x-api-key", token)
}

fn remote_on(cfg: &mut TeamProxyConfig, token: &str) {
    cfg.remote = Some(RemoteConfig {
        enabled: true,
        token: Some(token.to_string()),
        port: None,
        allow_logins: vec!["alice@example.com".to_string()],
        extra: Default::default(),
    });
}

#[tokio::test]
async fn control_bodies_need_a_json_content_type_so_simple_cross_site_posts_are_refused() {
    let up = raw_upstream(|_, _| vec![Step::Send(json_reply("200 OK", "", "{}"))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", up.port),
        &["a", "b"],
        &tmp,
    );
    let client = control_client(&cfg);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let url = |p: &str| format!("{}{p}", proxy.base_url());

    // A browser's "simple" POST (`text/plain`, no preflight) never reaches a control action.
    for ct in ["text/plain", "application/x-www-form-urlencoded", "multipart/form-data; boundary=x"] {
        let r = client
            .post(url("/teamproxy/accounts/2/priority"))
            .header("content-type", ct)
            .body(r#"{"priority":"top"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE, "{ct}");
    }
    let no_ct = client
        .post(url("/teamclaude/rotate"))
        .body(r#"{"model":"claude-sonnet-4"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(no_ct.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(account_status(&proxy, "b")["priority"], 2, "the refused body changed nothing");

    // Declared JSON (any case, with parameters) is read; an empty body needs no type.
    let ok = client
        .post(url("/teamproxy/accounts/2/priority"))
        .header("content-type", "Application/JSON; charset=utf-8")
        .body(r#"{"priority":"top"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    let empty = client.post(url("/teamproxy/accounts/2/disable")).send().await.unwrap();
    assert_eq!(empty.status(), StatusCode::OK);

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn remote_serve_cannot_read_or_change_shared_byok_or_read_plaintext_keys() {
    let up = raw_upstream(|_, _| vec![Step::Send(json_reply("200 OK", "", "{}"))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", up.port),
        &["a"],
        &tmp,
    );
    let token = "remote-token-shared-byok-fence-123456";
    remote_on(&mut cfg, token);
    let byok_path = PathBuf::from(cfg.shared_byok_config.clone().unwrap());
    let shared_before = ensure_shared_byok_config(&byok_path).unwrap();
    let local = control_client(&cfg);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let remote = build_http_client(Some(HANG_GUARD), false).unwrap();
    let url = |p: &str| format!("{}{p}", proxy.base_url());

    // The local operator enables the pool key and sees both keys in plaintext.
    let enabled: Value = local
        .post(url("/teamproxy/byok/enable"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pool_key = enabled["apiKey"].as_str().unwrap().to_string();
    let local_status: Value = local.get(url("/teamproxy/byok/status")).send().await.unwrap().json().await.unwrap();
    assert!(local_status["apiKey"].as_str().is_some_and(|k| !k.is_empty()), "{local_status}");
    assert_eq!(local_status["sharedApiKey"], shared_before.api_key.as_str());
    let local_effective_key = local_status["apiKey"].as_str().unwrap().to_string();
    let allow_local_before = local_status["allowLocalWithoutKey"].clone();

    // Remotely: existence only, never the value.
    let r = as_served(remote.get(url("/teamproxy/byok/status")), token).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let text = r.text().await.unwrap();
    let remote_status: Value = serde_json::from_str(&text).unwrap();
    assert!(remote_status["apiKey"].is_null(), "{remote_status}");
    assert!(remote_status["sharedApiKey"].is_null(), "{remote_status}");
    assert_eq!(remote_status["hasKey"], true);
    assert_eq!(remote_status["hasSharedKey"], true);
    for secret in [&pool_key, &local_effective_key, &shared_before.api_key] {
        assert!(!text.contains(secret.as_str()), "{text}");
    }

    // Every shared BYOK endpoint is local-only, read or write.
    for (method, path, body) in [
        ("GET", "/teamproxy/byok/shared/status", None),
        ("POST", "/teamproxy/byok/shared/rotate", None),
        ("POST", "/teamproxy/byok/shared/auth", Some(json!({ "username": "eve", "password": "Pwned-Pass-1" }))),
        ("POST", "/teamproxy/byok/shared/auth", Some(json!({ "enabled": false }))),
    ] {
        let mut rb = as_served(remote.request(method.parse().unwrap(), url(path)), token);
        if let Some(b) = body {
            rb = rb.json(&b);
        }
        let r = rb.send().await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{method} {path}");
        let text = r.text().await.unwrap();
        assert!(!text.contains(&shared_before.api_key), "{method} {path}: {text}");
    }
    let shared_after = ensure_shared_byok_config(&byok_path).unwrap();
    assert_eq!(shared_after.api_key, shared_before.api_key, "the master key was not rotated");
    assert_eq!(shared_after.enabled, shared_before.enabled);
    assert!(!shared_after.has_basic_auth(), "no Basic Auth was planted");

    // `allowLocalWithoutKey` is a local decision: refused remotely, not silently dropped.
    let flipped = json!(!allow_local_before.as_bool().unwrap());
    let r = as_served(remote.post(url("/teamproxy/byok/enable")), token)
        .json(&json!({ "allowLocalWithoutKey": flipped }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let local_status: Value = local.get(url("/teamproxy/byok/status")).send().await.unwrap().json().await.unwrap();
    assert_eq!(local_status["allowLocalWithoutKey"], allow_local_before);
    // Locally the same call is allowed.
    let r = local
        .post(url("/teamproxy/byok/enable"))
        .json(&json!({ "allowLocalWithoutKey": flipped }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let local_status: Value = local.get(url("/teamproxy/byok/status")).send().await.unwrap().json().await.unwrap();
    assert_eq!(local_status["allowLocalWithoutKey"], flipped);

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn loopback_requests_with_a_rebound_host_or_cross_site_markers_are_refused() {
    let up = raw_upstream(|_, _| vec![Step::Send(json_reply("200 OK", "", r#"{"ok":true}"#))]).await;
    let tmp = tempfile::tempdir().unwrap();
    // All IPv4 interfaces (like lucy), dialed from loopback: the loopback trust path applies.
    let mut cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", up.port),
        &["a"],
        &tmp,
    );
    cfg.proxy.host = Some("0.0.0.0".to_string());
    let key = cfg.proxy.api_key.clone().unwrap();
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let port = proxy.port;
    let body = r#"{"model":"claude-sonnet-4","messages":[]}"#;
    let raw_post = |host: &str| {
        format!(
            "POST /v1/messages HTTP/1.1\r\nHost: {host}\r\nX-Api-Key: {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };

    // A DNS-rebound page (its own name in `Host`) and a non-loopback name from a loopback peer.
    for host in [format!("evil.example:{port}"), format!("host.docker.internal:{port}")] {
        let r = raw_http(port, raw_post(&host).as_bytes()).await;
        assert!(r.starts_with("HTTP/1.1 403"), "{host}: {r}");
        let r = raw_http(
            port,
            format!("GET /teamclaude/status HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .await;
        assert!(r.starts_with("HTTP/1.1 403"), "pool status via {host}: {r}");
    }
    assert!(up.heads.lock().unwrap().is_empty(), "nothing reached the upstream");

    // Browser cross-site markers on a loopback Host.
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    for (name, value) in [("origin", "https://evil.example"), ("sec-fetch-site", "cross-site")] {
        let r = client
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .header("x-api-key", &key)
            .header("content-type", "application/json")
            .header(name, value)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{name}");
    }
    assert!(up.heads.lock().unwrap().is_empty(), "nothing reached the upstream");

    // Loopback names pass; so does a raw local client that sends no Host at all (HTTP/1.0).
    for host in [format!("127.0.0.1:{port}"), format!("localhost:{port}")] {
        let r = raw_http(port, raw_post(&host).as_bytes()).await;
        assert!(r.starts_with("HTTP/1.1 200"), "{host}: {r}");
    }
    let no_host = raw_http(port, b"GET /teamclaude/status HTTP/1.0\r\n\r\n").await;
    assert!(no_host.starts_with("HTTP/1.0 200") || no_host.starts_with("HTTP/1.1 200"), "{no_host}");
    assert_eq!(up.heads.lock().unwrap().len(), 2);

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn byok_double_encoding_and_matrix_params_are_refused_and_upstream_gets_the_canonical_path() {
    let (up_port, captured, up_handle) = spawn_fake_upstream(|_| {
        Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from_static(br#"{"ok":true}"#)))
            .unwrap()
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = pool_config(PoolKind::Anthropic, format!("http://127.0.0.1:{up_port}"), &["a"], &tmp);
    let byok_path = PathBuf::from(cfg.shared_byok_config.clone().unwrap());
    let master = ensure_shared_byok_config(&byok_path).unwrap().api_key;
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let call = |path: &str| {
        client
            .post(format!("{}{path}", proxy.base_url()))
            .header("x-api-key", &master)
            .header("content-type", "application/json")
            .body(r#"{"model":"claude-sonnet-4","messages":[]}"#)
            .send()
    };

    for path in [
        "/byok/v1/%252e%252e/oauth/token",
        "/byok/v1/messages%252f..%252f..%252fteamproxy",
        "/byok/v1/messages;a=1",
        "/byok/v1/oauth;x/token",
        "/byok/v1/%253b",
    ] {
        let r = call(path).await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{path}");
    }
    assert!(captured.lock().unwrap().is_empty(), "nothing reached the upstream");

    // An encoded (but single-encoded, allowed) spelling goes upstream as the decoded pathname
    // the allow-list judged, with the original query.
    let r = call("/byok/v1/%6Dessages/?beta=true").await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let seen = captured.lock().unwrap().last().unwrap().path.clone();
    assert_eq!(seen, "/v1/messages?beta=true");

    proxy.shutdown(Duration::from_secs(2)).await;
    up_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_401s_on_one_account_rotate_its_oauth_token_once() {
    const REQUESTS: usize = 5;
    // Every request is sent with the refused `at-0` before any 401 comes back (the gate releases
    // the five refusals together), so all five 401 handlers race for the same account's refresh.
    // The issued token lives an hour — far outside the 5-minute proactive-refresh window — so a
    // retry's pre-send freshness check never adds a rotation of its own. If fewer than five
    // requests ever reached the upstream the gate stays shut and the client's HANG_GUARD fails
    // the test instead of hanging it.
    let mock = spawn_grok_mock_with(GrokMockOptions {
        token_secs: 3600,
        refusal_gate: Some(RefusalGate::new(REQUESTS)),
        ..GrokMockOptions::default()
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let (mut cfg, _cfg_path) = grok_persist_config(mock.port, &tmp, now_ms() + 60 * 60 * 1000);
    // A credential the upstream already refuses (generation 1 expects `at-1`).
    cfg.accounts[0].access_token = Some("at-0".to_string());
    cfg.max_concurrent_per_account = Some(8);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let send = || {
        client
            .post(format!("{}/v1/responses", proxy.base_url()))
            .header("content-type", "application/json")
            .body(r#"{"model":"grok-4","input":"hi"}"#)
            .send()
    };
    let answers = futures_util::future::join_all((0..REQUESTS).map(|_| send())).await;
    for r in answers {
        assert_eq!(r.unwrap().status(), StatusCode::OK);
    }
    let refused = mock
        .captured
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.auth.as_deref() == Some("Bearer at-0"))
        .count();
    assert_eq!(refused, REQUESTS, "every request met the 401 before the rotation");
    assert_eq!(mock.token_calls.load(Ordering::SeqCst), 1, "one rotation for all of them");
    assert_eq!(mock.invalid_grants.load(Ordering::SeqCst), 0);

    proxy.shutdown(Duration::from_secs(2)).await;
    mock.handle.abort();
}

#[tokio::test]
async fn openai_chat_completion_usage_is_counted_buffered_and_streamed() {
    let up = raw_upstream(|_, body| {
        if String::from_utf8_lossy(body).contains("\"stream\":true") {
            let mut out = sse_head();
            out.extend_from_slice(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}],\"usage\":null}\n\n");
            out.extend_from_slice(b"data:{\"choices\":[],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":5}}\n\n");
            out.extend_from_slice(b"data: [DONE]\n\n");
            return vec![Step::Send(out)];
        }
        vec![Step::Send(json_reply(
            "200 OK",
            "",
            r#"{"choices":[{"message":{"content":"hi"}}],"usage":{"prompt_tokens":11,"completion_tokens":4,"total_tokens":15}}"#,
        ))]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = pool_config(PoolKind::Gateway, format!("http://127.0.0.1:{}", up.port), &["g"], &tmp);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    let r = client
        .post(format!("{}/v1/chat/completions", proxy.base_url()))
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-4o","messages":[]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let _ = r.bytes().await.unwrap();
    assert_eq!(account_status(&proxy, "g")["usage"]["totalInputTokens"], 11);
    assert_eq!(account_status(&proxy, "g")["usage"]["totalOutputTokens"], 4);

    let r = client
        .post(format!("{}/v1/chat/completions", proxy.base_url()))
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-4o","stream":true,"messages":[]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let _ = r.bytes().await.unwrap();
    wait_until("streamed usage counted", || {
        account_status(&proxy, "g")["usage"]["totalInputTokens"] == 31
    })
    .await;
    assert_eq!(account_status(&proxy, "g")["usage"]["totalOutputTokens"], 9);

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn gateway_escaping_paths_are_a_client_error_and_never_reach_upstream() {
    let up = raw_upstream(|_, _| vec![Step::Send(json_reply("200 OK", "", "{}"))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = pool_config(PoolKind::Gateway, format!("http://127.0.0.1:{}", up.port), &["g"], &tmp);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();

    for path in ["/v1/chat%2fcompletions", "/v1/%5cadmin", "/v1/chat%2Fcompletions"] {
        let r = client
            .post(format!("{}{path}", proxy.base_url()))
            .header("content-type", "application/json")
            .body(r#"{"model":"gpt-4o","messages":[]}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "path={path}");
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error", "path={path}");
    }
    assert!(up.heads.lock().unwrap().is_empty(), "an escaping path reached upstream");
    let status = account_status(&proxy, "g");
    assert_eq!(status["usage"]["totalRequests"], 0, "status: {status}");

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn continuity_global_cooldown_sleeps_at_most_continuity_max_sleep() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let up = raw_upstream(move |_, _| {
        // Both accounts answer a non-exhaustion 429 that names a 5-minute wait, then recover.
        if seen.fetch_add(1, Ordering::SeqCst) < 2 {
            return vec![Step::Send(json_reply("429 Too Many Requests", "retry-after: 300\r\n", r#"{"error":{"type":"busy"}}"#))];
        }
        vec![Step::Send(json_reply("200 OK", "", r#"{"ok":true}"#))]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = pool_config(
        PoolKind::Codex,
        format!("http://127.0.0.1:{}/backend-api/codex", up.port),
        &["a", "b"],
        &tmp,
    );
    fast_overload_backoff(&mut cfg);
    cfg.continuity_mode = Some(true);
    cfg.continuity_max_wait_ms = Some(20_000);
    cfg.continuity_max_sleep_ms = Some(100);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    let started = std::time::Instant::now();
    let r = client
        .post(format!("{}/responses", proxy.base_url()))
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-5","input":"hi"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    // One bounded cooldown step (100 ms), not the upstream's 300 s nor the 20 s budget (the
    // shorter of the two waits it must not take).
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn remote_byok_enable_and_rotate_manage_the_pool_key_without_ever_returning_it() {
    let up = raw_upstream(|_, _| vec![Step::Send(json_reply("200 OK", "", "{}"))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", up.port),
        &["a"],
        &tmp,
    );
    let token = "remote-token-byok-enable-rotate-123456";
    remote_on(&mut cfg, token);
    let local = control_client(&cfg);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let remote = build_http_client(Some(HANG_GUARD), false).unwrap();
    let url = |p: &str| format!("{}{p}", proxy.base_url());
    let local_key = || async {
        let v: Value = local.get(url("/teamproxy/byok/status")).send().await.unwrap().json().await.unwrap();
        v["apiKey"].as_str().unwrap().to_string()
    };
    let assert_keyless = |what: &str, text: &str, secrets: &[&str]| {
        let v: Value = serde_json::from_str(text).unwrap();
        assert!(v["apiKey"].is_null(), "{what}: {text}");
        assert_eq!(v["hasKey"], true, "{what}: {text}");
        assert!(!text.contains("byok-"), "{what}: no BYOK key material at all: {text}");
        for s in secrets {
            assert!(!text.contains(s), "{what}: {text}");
        }
    };

    // Locally the operator gets the key (that is how it is handed out).
    let enabled: Value = local
        .post(url("/teamproxy/byok/enable"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let key = enabled["apiKey"].as_str().unwrap().to_string();
    assert!(key.starts_with("byok-"), "{enabled}");
    assert_eq!(enabled["hasKey"], true);

    // Remotely: an already-enabled pool answers enable (empty body, `{}`) without its key.
    let empty = as_served(remote.post(url("/teamproxy/byok/enable")), token).send().await.unwrap();
    assert_eq!(empty.status(), StatusCode::OK);
    assert_keyless("enable (empty body)", &empty.text().await.unwrap(), &[&key]);
    let braces = as_served(remote.post(url("/teamproxy/byok/enable")), token)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(braces.status(), StatusCode::OK);
    assert_keyless("enable ({})", &braces.text().await.unwrap(), &[&key]);

    // Remote rotate stays allowed (remote management) and really rotates — the new key stays home.
    let rotated = as_served(remote.post(url("/teamproxy/byok/rotate")), token).send().await.unwrap();
    assert_eq!(rotated.status(), StatusCode::OK);
    let rotated_text = rotated.text().await.unwrap();
    let fresh = local_key().await;
    assert_ne!(fresh, key, "the remote rotate took effect");
    assert_keyless("rotate", &rotated_text, &[&key, &fresh]);

    // Local rotate still hands the new key to the operator.
    let local_rotated: Value = local.post(url("/teamproxy/byok/rotate")).send().await.unwrap().json().await.unwrap();
    let newest = local_rotated["apiKey"].as_str().unwrap();
    assert!(newest.starts_with("byok-") && newest != fresh, "{local_rotated}");
    assert_eq!(local_key().await, newest);

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

/// Two more refreshes land while the first save is still waiting for the config lock: the
/// superseded middle token is never written, yet the rotation chain on disk stays intact and the
/// account never re-adopts a spent credential. Every access token is a JWT with the same `exp`
/// (second-resolution expiries of refreshes within one second): `disk_is_staler` cannot tell old
/// from new, only the CAS chain can.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refreshes_that_outrun_their_saves_keep_the_disk_rotation_chain_intact() {
    const EXP_SECS: i64 = 2_000_000_000;
    fn jwt(n: usize) -> String {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"exp":{EXP_SECS},"n":{n}}}"#));
        format!("e30.{payload}.sig")
    }
    let generation = Arc::new(AtomicUsize::new(1));
    let invalid = Arc::new(AtomicUsize::new(0));
    let (gen, bad) = (generation.clone(), invalid.clone());
    let (port, _captured, handle) = spawn_fake_upstream(move |req| {
        let reply = |status: u16, body: Value| {
            Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(body.to_string())))
                .unwrap()
        };
        if req.path != "/oauth2/token" {
            return reply(200, json!({}));
        }
        let current = gen.load(Ordering::SeqCst);
        let form = String::from_utf8_lossy(&req.body).to_string();
        let presented = form.split('&').find_map(|kv| kv.strip_prefix("refresh_token=")).unwrap_or("");
        if presented != format!("rt-{current}") {
            bad.fetch_add(1, Ordering::SeqCst);
            return reply(400, json!({ "error": "invalid_grant" }));
        }
        let next = current + 1;
        gen.store(next, Ordering::SeqCst);
        reply(200, json!({ "access_token": jwt(next), "refresh_token": format!("rt-{next}") }))
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let (mut cfg, cfg_path) = grok_persist_config(port, &tmp, EXP_SECS * 1000);
    cfg.accounts[0].access_token = Some(jwt(1));
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let proxy = start_proxy_server(cfg, Some(cfg_path.clone()), false).await.unwrap();
    let id = proxy.account_manager.list_all_accounts()[0].id;

    // Hold the cross-process config lock, as another `teamgrok` command writing the file would.
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let lock_path = cfg_path.clone();
    let holder = std::thread::spawn(move || {
        atomic_config_update(&lock_path, PoolKind::Grok, |_| {
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Ok(())
        })
        .unwrap();
    });
    held_rx.recv().unwrap();

    // at-1 → at-2: its save takes the save lock and waits for the config lock.
    proxy.account_manager.ensure_token_fresh(id, true).await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    // at-2 → at-3 → at-4 while that save waits: their saves queue behind it.
    proxy.account_manager.ensure_token_fresh(id, true).await.unwrap().unwrap();
    proxy.account_manager.ensure_token_fresh(id, true).await.unwrap().unwrap();
    release_tx.send(()).unwrap();
    holder.join().unwrap();

    // Wait for the queued saves instead of a fixed sleep (under a loaded `cargo test --workspace`
    // they can take longer than 500ms). Both queued saves write the newest token (at-4), so once it
    // is on disk nothing left can walk the chain back; a broken chain never gets there and times out.
    wait_until("the newest token to reach the disk", || {
        disk_account(&cfg_path).access_token.as_deref() == Some(jwt(4).as_str())
    })
    .await;
    let disk = disk_account(&cfg_path);
    assert_eq!(disk.access_token.as_deref(), Some(jwt(4).as_str()), "the newest token is on disk");
    assert_eq!(disk.refresh_token.as_deref(), Some("rt-4"));
    let live = proxy.account_manager.list_all_accounts()[0].clone();
    assert_eq!(live.credential, jwt(4), "a spent credential was re-adopted");
    assert_eq!(live.refresh_token.as_deref(), Some("rt-4"));
    // The next refresh uses the live (unspent) refresh token.
    proxy.account_manager.ensure_token_fresh(id, true).await.unwrap().unwrap();
    assert_eq!(invalid.load(Ordering::SeqCst), 0, "a spent refresh token was replayed");

    proxy.shutdown(Duration::from_secs(2)).await;
    handle.abort();
}

#[tokio::test]
async fn uuidless_apikey_account_rename_preserves_id_and_manual_selection_across_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    isolate_shared_byok(&mut cfg, &tmp);
    cfg.proxy.port = 0;
    cfg.proxy.host = Some("127.0.0.1".to_string());
    cfg.upstream = Some(format!("http://127.0.0.1:{}", closed_port()));
    cfg.active_warmup = Some(false);
    cfg.accounts = vec![
        AccountConfig {
            id: "apikey-stable-id-1".to_string(),
            name: "api-old".to_string(),
            account_type: "apikey".to_string(),
            provider: Some("anthropic".to_string()),
            api_key: Some("sk-ant-test-1".to_string()),
            account_uuid: None,
            enabled: Some(true),
            ..Default::default()
        },
        AccountConfig {
            id: "apikey-stable-id-2".to_string(),
            name: "api-second".to_string(),
            account_type: "apikey".to_string(),
            provider: Some("anthropic".to_string()),
            api_key: Some("sk-ant-test-2".to_string()),
            account_uuid: None,
            enabled: Some(true),
            ..Default::default()
        },
    ];
    save_config_atomic(&cfg_path, &cfg).unwrap();

    let ctl = control_client(&cfg);
    let proxy = start_proxy_server(cfg, Some(cfg_path.clone()), false).await.unwrap();

    // Before rename: both /teamclaude/status (identity) and /teamproxy/status expose the stable `id`.
    let claude_before: Value = ctl
        .get(format!("{}/teamclaude/status", proxy.base_url()))
        .header("x-teamcodex-status-identity", "1")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tp_before: Value = ctl
        .get(format!("{}/teamproxy/status", proxy.base_url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(claude_before["accounts"].as_array().unwrap().len(), 2);
    assert_eq!(claude_before["accounts"][0]["id"], "apikey-stable-id-1");
    assert_eq!(claude_before["accounts"][0]["name"], "api-old");
    assert_eq!(tp_before["accounts"].as_array().unwrap().len(), 2);
    assert_eq!(tp_before["accounts"][0]["id"], "apikey-stable-id-1");
    assert_eq!(tp_before["accounts"][0]["name"], "api-old");

    // Stale `id` guard returns 409 account_changed.
    let stale_id_resp = ctl
        .post(format!("{}/teamproxy/accounts/1/use", proxy.base_url()))
        .json(&json!({ "id": "wrong-id", "name": "api-old" }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_id_resp.status(), StatusCode::CONFLICT);
    let stale_id_json: Value = stale_id_resp.json().await.unwrap();
    assert_eq!(stale_id_json["error"], "account_changed");

    // Manually pin account 1 via /teamproxy/accounts/1/use.
    let use_resp = ctl
        .post(format!("{}/teamproxy/accounts/1/use", proxy.base_url()))
        .json(&json!({ "id": "apikey-stable-id-1", "name": "api-old" }))
        .send()
        .await
        .unwrap();
    assert_eq!(use_resp.status(), StatusCode::OK);

    // Rename only `name` on disk while keeping `id` unchanged, then trigger /teamclaude/accounts/sync.
    atomic_config_update(&cfg_path, PoolKind::Anthropic, |disk_cfg| {
        disk_cfg.accounts[0].name = "api-renamed".to_string();
        Ok(())
    })
    .unwrap();
    let sync_resp = ctl
        .post(format!("{}/teamclaude/accounts/sync", proxy.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(sync_resp.status(), StatusCode::OK);
    let sync_json: Value = sync_resp.json().await.unwrap();
    assert_eq!(sync_json["ok"], true);
    assert_eq!(sync_json["total"], 2);

    // After sync: account count, stable `id`, renamed `name`, and manual pin all stay consistent.
    let claude_after: Value = ctl
        .get(format!("{}/teamclaude/status", proxy.base_url()))
        .header("x-teamcodex-status-identity", "1")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tp_after: Value = ctl
        .get(format!("{}/teamproxy/status", proxy.base_url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    for (label, status) in [("teamclaude", &claude_after), ("teamproxy", &tp_after)] {
        let accounts = status["accounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 2, "{label}: account count changed after rename sync");
        assert_eq!(accounts[0]["id"], "apikey-stable-id-1", "{label}: account id changed");
        assert_eq!(accounts[0]["name"], "api-renamed", "{label}: account name was not updated");
        assert_eq!(
            status["manualAccount"]["id"], "apikey-stable-id-1",
            "{label}: manualAccount id mismatch"
        );
        assert_eq!(
            status["manualAccount"]["name"], "api-renamed",
            "{label}: manualAccount name was not updated"
        );
    }

    proxy.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn corrupted_shared_byok_json_is_exposed_as_shared_error() {
    let tmp = tempfile::tempdir().unwrap();
    let byok_path = tmp.path().join("teamproxy-byok.json");
    let mut cfg = pool_config(
        PoolKind::Anthropic,
        format!("http://127.0.0.1:{}", closed_port()),
        &["a1"],
        &tmp,
    );
    cfg.shared_byok_config = Some(byok_path.to_string_lossy().into_owned());
    let ctl = control_client(&cfg);
    let proxy = start_proxy_server(cfg.clone(), None, false).await.unwrap();

    // 1. Healthy start: `sharedError` is null on both endpoints.
    for ep in ["/teamproxy/byok/status", "/teamproxy/byok/shared/status"] {
        let st: Value = ctl
            .get(format!("{}{ep}", proxy.base_url()))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st["ok"], true, "{ep}: {st}");
        assert!(st["sharedError"].is_null(), "{ep} should have no error when healthy: {st}");
    }

    // 2. Corrupt `teamproxy-byok.json` at runtime: hot reload exposes `sharedError`.
    let valid_backup = std::fs::read(&byok_path).unwrap();
    std::fs::write(&byok_path, b"{corrupted-json").unwrap();
    for ep in ["/teamproxy/byok/status", "/teamproxy/byok/shared/status"] {
        let st: Value = ctl
            .get(format!("{}{ep}", proxy.base_url()))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st["ok"], true, "{ep}: {st}");
        let err = st["sharedError"]
            .as_str()
            .unwrap_or_else(|| panic!("{ep} must expose non-null sharedError for broken JSON: {st}"));
        assert!(!err.trim().is_empty(), "{ep} sharedError must be non-empty: {st}");
    }

    // 3. Starting a new server while `teamproxy-byok.json` is already broken also reports `sharedError`.
    let proxy_boot_broken = start_proxy_server(cfg.clone(), None, false).await.unwrap();
    for ep in ["/teamproxy/byok/status", "/teamproxy/byok/shared/status"] {
        let st: Value = ctl
            .get(format!("{}{ep}", proxy_boot_broken.base_url()))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            st["sharedError"].as_str().is_some_and(|s| !s.trim().is_empty()),
            "{ep} on broken-at-boot server must expose sharedError: {st}"
        );
    }
    proxy_boot_broken.shutdown(Duration::from_secs(2)).await;

    // 4. Restore valid JSON: `sharedError` clears automatically without restart.
    std::fs::write(&byok_path, &valid_backup).unwrap();
    for ep in ["/teamproxy/byok/status", "/teamproxy/byok/shared/status"] {
        let st: Value = ctl
            .get(format!("{}{ep}", proxy.base_url()))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            st["sharedError"].is_null(),
            "{ep} sharedError must clear after restoring valid JSON: {st}"
        );
    }

    proxy.shutdown(Duration::from_secs(2)).await;
}

// ── Which account a Claude request goes to, and whether it has a 5h window ───────────────

const DAY_S: i64 = 86_400;

/// Two unranked Claude logins, the later weekly reset first in config order.
fn late_then_soon_config(upstream_port: u16, tmp: &tempfile::TempDir) -> TeamProxyConfig {
    let mut cfg = two_account_anthropic_config(upstream_port);
    isolate_shared_byok(&mut cfg, tmp);
    for (acct, name) in cfg.accounts.iter_mut().zip(["late", "soon"]) {
        acct.id = format!("id-{name}");
        acct.name = name.to_string();
        acct.account_uuid = Some(format!("uuid-{name}"));
        acct.access_token = Some(format!("tok-{name}"));
        acct.refresh_token = None;
        acct.priority = None;
    }
    cfg
}

/// The weekly headers an inference answer carries: `soon` resets in 5 days, `late` in 6.
fn weekly_headers(req: &CapturedReq) -> http::response::Builder {
    let days = if req.auth.as_deref() == Some("Bearer tok-soon") { 5 } else { 6 };
    Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .header("anthropic-ratelimit-unified-status", "allowed")
        .header("anthropic-ratelimit-unified-7d-utilization", "0.40")
        .header(
            "anthropic-ratelimit-unified-7d-reset",
            (now_ms() / 1000 + days * DAY_S).to_string(),
        )
}

fn is_inference(req: &CapturedReq) -> bool {
    req.path.split('?').next() == Some("/v1/messages")
}

/// Accounts the inference requests went to, in order.
fn inference_accounts(captured: &Mutex<Vec<CapturedReq>>) -> Vec<String> {
    captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| is_inference(r))
        .map(|r| r.auth.as_deref().unwrap_or("").trim_start_matches("Bearer tok-").to_string())
        .collect()
}

async fn post_messages(client: &reqwest::Client, base: &str, path: &str) -> StatusCode {
    client
        .post(format!("{base}{path}"))
        .header("content-type", "application/json")
        .body(r#"{"model":"claude-opus-5-6","max_tokens":1,"messages":[]}"#)
        .send()
        .await
        .unwrap()
        .status()
}

/// Requests whose answers never carry quota headers must not use up an account's measuring
/// chances, and once both accounts are measured the very next request goes to the one that
/// resets first — with the default 5-minute re-evaluation as well.
#[tokio::test]
async fn unmetered_requests_leave_measuring_to_inference_and_the_soonest_reset_wins() {
    for reeval_interval_ms in [Some(1), None] {
        let (port, captured, up) = spawn_fake_upstream(|req| {
            let resp = if is_inference(req) {
                weekly_headers(req)
            } else {
                Response::builder().status(200)
            };
            resp.body(Full::new(Bytes::from_static(b"{\"input_tokens\":1}"))).unwrap()
        })
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = late_then_soon_config(port, &tmp);
        cfg.reeval_interval_ms = reeval_interval_ms;
        let client = control_client(&cfg);
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();
        let base = proxy.base_url();

        for _ in 0..6 {
            let st = post_messages(&client, &base, "/v1/messages/count_tokens?beta=true").await;
            assert_eq!(st, StatusCode::OK);
        }
        for path in ["/v1/models", "/api/oauth/profile"] {
            let got = client.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(got.status(), StatusCode::OK, "{path}");
        }
        for _ in 0..12 {
            assert_eq!(post_messages(&client, &base, "/v1/messages?beta=true").await, StatusCode::OK);
        }

        let went = inference_accounts(&captured);
        let mut measuring = went[..2].to_vec();
        measuring.sort();
        assert_eq!(measuring, ["late", "soon"], "reeval={reeval_interval_ms:?}: {went:?}");
        assert!(
            went[2..].iter().all(|a| a == "soon"),
            "reeval={reeval_interval_ms:?}: after both were measured: {went:?}"
        );
        proxy.shutdown(Duration::from_secs(2)).await;
        up.abort();
    }
}

/// An account that answers every measuring request with a header-less 429 is asked three times,
/// then left alone (its time-based retry is covered in the account manager's unit tests).
#[tokio::test]
async fn header_less_429s_spend_the_measuring_chances_and_stop() {
    let (port, captured, up) = spawn_fake_upstream(|req| {
        if req.auth.as_deref() == Some("Bearer tok-soon") {
            Response::builder()
                .status(429)
                .header("retry-after", "0")
                .body(Full::new(Bytes::from_static(
                    b"{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"x\"}}",
                )))
                .unwrap()
        } else {
            weekly_headers(req).body(Full::new(Bytes::from_static(b"{}"))).unwrap()
        }
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = late_then_soon_config(port, &tmp);
    let client = control_client(&cfg);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    wait_until_async("three measuring attempts on `soon`", || async {
        assert_eq!(post_messages(&client, &proxy.base_url(), "/v1/messages").await, StatusCode::OK);
        inference_accounts(&captured).iter().filter(|a| *a == "soon").count() >= 3
    })
    .await;
    let before = inference_accounts(&captured).len();
    for _ in 0..6 {
        assert_eq!(post_messages(&client, &proxy.base_url(), "/v1/messages").await, StatusCode::OK);
    }
    let after = inference_accounts(&captured)[before..].to_vec();
    assert_eq!(after, vec!["late"; 6]);
    proxy.shutdown(Duration::from_secs(2)).await;
    up.abort();
}

/// Every status surface answers "does this Claude account have a 5h window" the same way: a
/// live reading (an idle 0% one without a reset included) is a window, a lapsed one is not.
#[tokio::test]
async fn status_surfaces_report_a_five_hour_window_only_while_its_reading_is_live() {
    let (port, _captured, up) = spawn_fake_upstream(|req| {
        let now_s = now_ms() / 1000;
        let resp = weekly_headers(req);
        let resp = match req.auth.as_deref() {
            // The window this answer describes is already over.
            Some("Bearer tok-late") => resp
                .header("anthropic-ratelimit-unified-5h-utilization", "0.10")
                .header("anthropic-ratelimit-unified-5h-reset", (now_s - 1).to_string()),
            Some("Bearer tok-soon") => resp
                .header("anthropic-ratelimit-unified-5h-utilization", "0.10")
                .header("anthropic-ratelimit-unified-5h-reset", (now_s + 3_600).to_string()),
            _ => resp.header("anthropic-ratelimit-unified-5h-utilization", "0.0"),
        };
        resp.body(Full::new(Bytes::from_static(b"{}"))).unwrap()
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = late_then_soon_config(port, &tmp);
    let mut idle = cfg.accounts[0].clone();
    idle.id = "id-idle".to_string();
    idle.name = "idle".to_string();
    idle.account_uuid = Some("uuid-idle".to_string());
    idle.access_token = Some("tok-idle".to_string());
    cfg.accounts.push(idle);
    let accounts = cfg.accounts.clone();
    let client = control_client(&cfg);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let get = |path: &'static str| {
        // The identity header is what `accounts --json` sends: it matches live rows by it.
        let req = client
            .get(format!("{}{path}", proxy.base_url()))
            .header("x-teamcodex-status-identity", "1");
        async move { req.send().await.unwrap().json::<Value>().await.unwrap() }
    };
    // (`sessionWindowStated`, app JSON `fiveHourWindow`, remote status `fiveHourWindow`)
    let answers = |local: &Value, remote: &Value| -> Vec<(Value, Option<bool>, Value)> {
        let app = teamproxy_core::app_json::account_views(&accounts, Some(local));
        (0..3)
            .map(|i| {
                (
                    local["accounts"][i]["quota"]["sessionWindowStated"].clone(),
                    app[i].five_hour_window,
                    remote["accounts"][i]["fiveHourWindow"].clone(),
                )
            })
            .collect()
    };
    let has = |v: bool| (json!(v), Some(v), json!(v));

    // Nothing measured yet: no window is known, so none is shown.
    let (local, remote) = (get("/teamclaude/status").await, get("/teamproxy/status").await);
    assert_eq!(answers(&local, &remote), [has(false), has(false), has(false)]);

    for _ in 0..3 {
        assert_eq!(post_messages(&client, &proxy.base_url(), "/v1/messages").await, StatusCode::OK);
    }
    let (local, remote) = (get("/teamclaude/status").await, get("/teamproxy/status").await);
    assert_eq!(answers(&local, &remote), [has(false), has(true), has(true)], "{local}");
    assert_eq!(remote["accounts"][0]["session"], Value::Null);
    assert_eq!(remote["accounts"][1]["session"]["pct"], 10);
    assert!(remote["accounts"][1]["session"]["resetsAt"].is_string(), "{remote}");
    assert_eq!(remote["accounts"][2]["session"]["pct"], 0);
    proxy.shutdown(Duration::from_secs(2)).await;
    up.abort();
}

/// `POST path` for `model` through the proxy; returns the status the caller got.
async fn ask_model(proxy: &teamproxy_server::ProxyHandle, path: &str, model: &str) -> StatusCode {
    let client = build_http_client(Some(HANG_GUARD), false).unwrap();
    client
        .post(format!("{}{path}", proxy.base_url()))
        .header("content-type", "application/json")
        .body(json!({ "model": model, "messages": [], "input": "private-prompt" }).to_string())
        .send()
        .await
        .unwrap()
        .status()
}

/// `(model, count, suggested)` of every `modelFailures` entry in `/teamproxy/status`.
async fn model_failures(proxy: &teamproxy_server::ProxyHandle, client: &reqwest::Client) -> Vec<(String, u64, Value)> {
    let status: Value = client
        .get(format!("{}/teamproxy/status", proxy.base_url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entries = status["modelFailures"].as_array().expect("modelFailures array");
    entries
        .iter()
        .map(|f| {
            assert!(chrono::DateTime::parse_from_rfc3339(f["lastAt"].as_str().unwrap()).is_ok(), "{f}");
            assert_eq!(f.as_object().unwrap().len(), 4, "only the four agreed fields: {f}");
            (f["model"].as_str().unwrap().to_string(), f["count"].as_u64().unwrap(), f["suggested"].clone())
        })
        .collect()
}

fn anthropic_model_404(model: &str) -> Vec<u8> {
    let body = json!({ "type": "error", "error": { "type": "not_found_error", "message": format!("model: {model}") } });
    json_reply("404 Not Found", "", &body.to_string())
}

#[tokio::test]
async fn status_lists_models_whose_404_reached_the_caller_and_suggests_one_that_served() {
    let up = raw_upstream(|head, body| {
        let model = serde_json::from_slice::<Value>(body).unwrap()["model"].as_str().unwrap().to_string();
        let reply = match model.as_str() {
            "claude-sonnet-4-5" if head.contains("bearer tok-s1") => anthropic_model_404(&model),
            "claude-opus-4-9" | "claude-gone (my words)" => anthropic_model_404(&model),
            "claude-fable-5" => json_reply(
                "429 Too Many Requests",
                "",
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"no","details":{"error_code":"credits_required"}}}"#,
            ),
            _ => json_reply("200 OK", "", r#"{"ok":true}"#),
        };
        vec![Step::Send(reply)]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = pool_config(PoolKind::Anthropic, format!("http://127.0.0.1:{}", up.port), &["s1", "s2"], &tmp);
    cfg.switch_threshold = Some(0.9);
    let remote_token = "remote-token-model-failures-123456";
    cfg.remote = Some(RemoteConfig {
        enabled: true,
        token: Some(remote_token.to_string()),
        port: None,
        allow_logins: vec!["alice@example.com".to_string()],
        extra: Default::default(),
    });
    let client = control_client(&cfg);
    let api_key = cfg.proxy.api_key.clone().unwrap();
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let failures = || model_failures(&proxy, &client);
    assert_eq!(failures().await, vec![]);

    // The first account's 404 went on to the second one: the caller never saw it.
    assert_eq!(ask_model(&proxy, "/v1/messages", "claude-sonnet-4-5").await, StatusCode::OK);
    assert_eq!(failures().await, vec![]);

    // Both accounts refused: one failed request, whatever number of accounts said so. Nothing of
    // its family has served, so nothing is suggested.
    let opus = |suggested: Value| vec![("claude-opus-4-9".to_string(), 1, suggested)];
    assert_eq!(ask_model(&proxy, "/v1/messages", "claude-opus-4-9").await, StatusCode::NOT_FOUND);
    assert_eq!(failures().await, opus(Value::Null));

    // Only a served model request is a suggestion, not a token count.
    assert_eq!(ask_model(&proxy, "/v1/messages/count_tokens", "claude-opus-9-9").await, StatusCode::OK);
    assert_eq!(failures().await, opus(Value::Null));
    assert_eq!(ask_model(&proxy, "/v1/messages", "claude-opus-5-6").await, StatusCode::OK);
    assert_eq!(failures().await, opus(json!("claude-opus-5-6")));

    // A used-up allowance is a limit, and text that is no model name is not kept.
    assert_eq!(ask_model(&proxy, "/v1/messages", "claude-fable-5").await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(ask_model(&proxy, "/v1/messages", "claude-gone (my words)").await, StatusCode::NOT_FOUND);
    assert_eq!(failures().await, opus(json!("claude-opus-5-6")));

    // The same two fields reach a remote caller, with nothing secret beside them.
    let remote = build_http_client(Some(HANG_GUARD), false)
        .unwrap()
        .get(format!("{}/teamproxy/status", proxy.base_url()))
        .header("tailscale-user-login", "alice@example.com")
        .header("x-api-key", remote_token)
        .send()
        .await
        .unwrap();
    assert_eq!(remote.status(), StatusCode::OK);
    let text = remote.text().await.unwrap();
    let status: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(status["switchThreshold"], 0.9);
    assert_eq!(status["modelFailures"][0]["model"], "claude-opus-4-9");
    for secret in ["tok-s1", "tok-s2", remote_token, api_key.as_str(), "private-prompt"] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn a_configured_fallback_hides_the_old_model_but_its_own_404_is_a_failure() {
    let up = raw_upstream(|_, body| {
        let model = serde_json::from_slice::<Value>(body).unwrap()["model"].as_str().unwrap().to_string();
        vec![Step::Send(match model.as_str() {
            "claude-sonnet-4-5" => json_reply("200 OK", "", r#"{"ok":true}"#),
            _ => anthropic_model_404(&model),
        })]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = pool_config(PoolKind::Anthropic, format!("http://127.0.0.1:{}", up.port), &["s1", "s2"], &tmp);
    cfg.model_fallbacks = Some(std::collections::HashMap::from([
        ("claude-sonnet-4-1".to_string(), vec!["claude-sonnet-4-5".to_string()]),
        ("claude-opus-4-1".to_string(), vec!["claude-opus-4-5".to_string()]),
    ]));
    let client = control_client(&cfg);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();

    assert_eq!(ask_model(&proxy, "/v1/messages", "claude-sonnet-4-1").await, StatusCode::OK);
    assert_eq!(model_failures(&proxy, &client).await, vec![]);

    assert_eq!(ask_model(&proxy, "/v1/messages", "claude-opus-4-1").await, StatusCode::NOT_FOUND);
    assert_eq!(
        model_failures(&proxy, &client).await,
        vec![("claude-opus-4-5".to_string(), 1, Value::Null)],
        "the model the caller's 404 names"
    );

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}

#[tokio::test]
async fn status_lists_a_codex_model_refused_for_chatgpt_logins() {
    let up = raw_upstream(|_, body| {
        let model = serde_json::from_slice::<Value>(body).unwrap()["model"].as_str().unwrap().to_string();
        vec![Step::Send(match model.as_str() {
            "gpt-5.6-nova" => json_reply(
                "400 Bad Request",
                "",
                &json!({ "detail": format!("The '{model}' model is not supported when using Codex with a ChatGPT account.") })
                    .to_string(),
            ),
            "gpt-bad-request" => json_reply("400 Bad Request", "", r#"{"detail":"Something else."}"#),
            _ => json_reply("200 OK", "", r#"{"ok":true}"#),
        })]
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = pool_config(PoolKind::Codex, format!("http://127.0.0.1:{}", up.port), &["c1"], &tmp);
    let client = control_client(&cfg);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();

    assert_eq!(ask_model(&proxy, "/v1/responses", "gpt-bad-request").await, StatusCode::BAD_REQUEST);
    assert_eq!(model_failures(&proxy, &client).await, vec![]);
    assert_eq!(ask_model(&proxy, "/v1/responses", "gpt-5.6-nova").await, StatusCode::BAD_REQUEST);
    assert_eq!(ask_model(&proxy, "/v1/responses", "gpt-5.7-nova").await, StatusCode::OK);
    assert_eq!(
        model_failures(&proxy, &client).await,
        vec![("gpt-5.6-nova".to_string(), 1, json!("gpt-5.7-nova"))]
    );

    proxy.shutdown(Duration::from_secs(2)).await;

    // A fallback does not keep the refusal from the caller (a POST is never replayed): the row stays.
    let mut cfg = pool_config(PoolKind::Codex, format!("http://127.0.0.1:{}", up.port), &["c1", "c2"], &tmp);
    cfg.model_fallbacks = Some([("gpt-5.6-nova".to_string(), vec!["gpt-5.7-nova".to_string()])].into());
    let client = control_client(&cfg);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    assert_eq!(ask_model(&proxy, "/v1/responses", "gpt-5.6-nova").await, StatusCode::BAD_REQUEST);
    assert_eq!(model_failures(&proxy, &client).await, vec![("gpt-5.6-nova".to_string(), 1, Value::Null)]);

    proxy.shutdown(Duration::from_secs(2)).await;
    up.handle.abort();
}
