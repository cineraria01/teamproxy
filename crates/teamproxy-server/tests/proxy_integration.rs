//! End-to-end integration tests for `teamproxy-server` against fake local HTTP/1.1 and h2c upstreams:
//! - 429 exhaustion failover across accounts
//! - Non-idempotent POST 5xx / network disconnect MUST NOT replay (GET DOES fail over)
//! - Mid-stream Korean SSE truncation recovery (framed UTF-8 + synthetic `overloaded_error`)
//! - `/v1/oauth/token` untouched raw relay
//! - BYOK surface isolation, auto-key gen via `/teamproxy/byok/enable`, Claude Code direct byte identity
//! - Control plane (`/teamclaude/status`, `/teamproxy/status`, `/teamproxy/accounts/<n>/*` + 409 `account_changed`)
//! - Tailscale serve remote auth/rejection + header stripping + `409 byok_off` + `start_remote_relay`
//! - Cursor `h2c` prior-knowledge bidirectional stream failover

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use teamproxy_core::byok::CLAUDE_CODE_SYSTEM_MARKER;
use teamproxy_core::config::{AccountConfig, PoolKind, RemoteConfig, TeamProxyConfig};
use teamproxy_core::providers::cursor::{connect_error_frame, peek_connect_frame, ConnectFramePeek};
use teamproxy_core::tls::build_http_client;
use teamproxy_server::remote::start_remote_relay;
use teamproxy_server::start_proxy_server;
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
    body: Vec<u8>,
}

async fn spawn_fake_upstream<F>(
    handler: F,
) -> (u16, Arc<Mutex<Vec<CapturedReq>>>, tokio::task::JoinHandle<()>)
where
    F: Fn(&CapturedReq) -> Response<Full<Bytes>> + Send + Sync + 'static,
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
                            body,
                        };
                        cap.lock().unwrap().push(rec.clone());
                        Ok::<_, hyper::Error>(handler(&rec))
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

    let cfg = two_account_anthropic_config(up_port);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(Duration::from_secs(10)), false).unwrap();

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

    let cfg = two_account_anthropic_config(up_port);
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(Duration::from_secs(10)), false).unwrap();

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
    let cfg = two_account_anthropic_config(up_port);
    teamproxy_core::config::save_config_atomic(&cfg_path, &cfg).unwrap();

    let proxy = start_proxy_server(cfg, Some(cfg_path.clone()), false)
        .await
        .unwrap();
    let client = build_http_client(Some(Duration::from_secs(10)), false).unwrap();

    // 1. Enable BYOK via `/teamproxy/byok/enable` -> auto-generates strong 69-char fixed key!
    let enable_resp: Value = client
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
    let stale_resp = client
        .post(format!("{}/teamproxy/accounts/1/disable", proxy.base_url()))
        .json(&json!({ "name": "wrong-name" }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_resp.status(), StatusCode::CONFLICT);
    let stale_json: Value = stale_resp.json().await.unwrap();
    assert_eq!(stale_json["error"], "account_changed");

    let disable_ok: Value = client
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
    let rot: Value = client
        .post(format!("{}/teamproxy/byok/rotate", proxy.base_url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(rot["apiKey"].as_str().unwrap(), byok_key);

    let off: Value = client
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

    let mut cfg = two_account_anthropic_config(up_port);
    cfg.remote = Some(RemoteConfig {
        enabled: true,
        token: Some("remote-secret-token-abcdef123456".to_string()),
        port: Some(8456),
        allow_logins: vec!["alice@example.com".to_string()],
        extra: Default::default(),
    });
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(Duration::from_secs(10)), false).unwrap();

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

    let mut cfg = TeamProxyConfig::create_default(PoolKind::Cursor);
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

    let mut cfg = TeamProxyConfig::create_default(PoolKind::Gateway);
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

    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(Duration::from_secs(10)), false).unwrap();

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
    let reload = client
        .post(format!("http://127.0.0.1:{}/teamproxy/reload", proxy.port))
        .send()
        .await
        .unwrap();
    assert_eq!(reload.status(), StatusCode::OK);

    let st: Value = client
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
    let cfg_path = tmp_dir.path().join("teamgateway.json");
    teamproxy_core::config::save_config_atomic(&cfg_path, &gw_cfg).unwrap();

    let proxy = start_proxy_server(gw_cfg, Some(cfg_path), false)
        .await
        .unwrap();
    let client = build_http_client(Some(Duration::from_secs(10)), false).unwrap();

    // 1. Enable BYOK -> auto-generates 69-char CSPRNG fixed key.
    let enable_json: Value = client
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

    let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
    cfg.proxy.port = 0;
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

    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(Duration::from_secs(10)), false).unwrap();
    let res: Value = client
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

    let mut cfg = two_account_anthropic_config(up_port);
    cfg.remote = Some(RemoteConfig {
        enabled: true,
        token: Some("remote-token-interop-1234567890".to_string()),
        port: Some(8456),
        allow_logins: vec!["alice@example.com".to_string()],
        extra: Default::default(),
    });
    let proxy = start_proxy_server(cfg, None, false).await.unwrap();
    let client = build_http_client(Some(Duration::from_secs(10)), false).unwrap();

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

    let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
    cfg.proxy.port = 0;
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
    let client = build_http_client(Some(Duration::from_secs(10)), false).unwrap();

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

    let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
    cfg.proxy.port = 0;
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

    let client = build_http_client(Some(Duration::from_secs(10)), false).unwrap();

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
