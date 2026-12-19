//! End-to-end integration tests for `teamcodex` ↔ ChatGPT Dot mode switching:
//! - When checked ON (`enabled: true`), zero requests ever touch the Codex OAuth upstream (even
//!   with 0 Codex accounts configured), fail-closed 503 when Dot subscription is absent, and full
//!   Responses API SSE + `apply_patch` custom tool + BYOK Chat Completions round-trip through the
//!   MCP `events/subscribe` webhook + `gjc_receive` + `gjc_send` loop.
//! - When unchecked OFF (`enabled: false`), traffic immediately returns to the Codex account pool
//!   without restarting the server.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use teamproxy_core::config::{AccountConfig, PoolKind, TeamProxyConfig};
use teamproxy_core::dot_bridge::{
    save_dot_config, save_runtime_api_key, DotBridgeConfig, DotMcpServer, DotTransportMode,
};
use teamproxy_server::start_proxy_server;
use teamproxy_testkit::{within, HANG_GUARD};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

/// Cross-platform pure-Rust fake `ego-browser` entry: when `DotController` spawns
/// `<this test binary> nodejs`, libtest filters by `"nodejs"` and runs only this test, which
/// decodes the base64 JSON slot from stdin and emits `TEAMPROXY_DOT_EGO_RESULT:<nonce> {...}`.
/// Under a normal `cargo test` run (without `"nodejs"` in argv), it returns immediately.
#[test]
fn fake_dot_ego_nodejs_entry() {
    if !std::env::args().any(|a| a == "nodejs") {
        return;
    }
    use std::io::Read as _;
    let mut script = String::new();
    std::io::stdin().read_to_string(&mut script).unwrap();
    let marker = "const INPUT_B64 = \"";
    let start = script.find(marker).expect("INPUT_B64 slot missing") + marker.len();
    let end = start + script[start..].find('"').expect("closing quote missing");
    let decoded = STANDARD.decode(&script[start..end]).unwrap();
    let input: Value = serde_json::from_slice(&decoded).unwrap();
    let nonce = input["nonce"].as_str().unwrap_or("");
    let op = input["op"].as_str().unwrap_or("");
    let out = match op {
        "probe" => json!({
            "kind": "probeOk",
            "profileId": "default",
            "profileName": "기본",
            "maskedEmail": "h***@gmail.com",
            "plan": "chatgptpro",
        }),
        "turn" => {
            let prompt = input["promptText"].as_str().unwrap_or("");
            let reply_text = if prompt.contains("apply_patch") {
                "EGO Dot 패치 적용\n```teamproxy-tool-calls\n{\"tool_calls\":[{\"name\":\"apply_patch\",\"arguments\":{\"input\":\"*** Begin Patch\\n*** Update File: main.rs\\n*** End Patch\"}}]}\n```"
            } else {
                "EGO_DOT_DIRECT_OK"
            };
            json!({
                "kind": "turnOk",
                "replyText": reply_text,
                "profileId": "default",
                "profileName": "기본",
                "maskedEmail": "h***@gmail.com",
                "plan": "chatgptpro",
            })
        }
        _ => json!({ "kind": "error", "message": "unknown op" }),
    };
    let line = format!("\nTEAMPROXY_DOT_EGO_RESULT:{nonce} {out}\n");
    let mut stdout = std::io::stdout().lock();
    std::io::Write::write_all(&mut stdout, line.as_bytes()).unwrap();
    std::io::Write::flush(&mut stdout).unwrap();
    std::process::exit(0);
}

struct LoopbackServer {
    port: u16,
    shut_tx: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
}

impl LoopbackServer {
    async fn stop(self) {
        let _ = self.shut_tx.send(true);
        let _ = within("loopback test server stop", self.handle).await;
    }
}

async fn spawn_fake_codex_upstream(hits: Arc<AtomicUsize>) -> LoopbackServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (shut_tx, mut shut_rx) = watch::channel(false);
    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shut_rx.changed() => break,
                acc = listener.accept() => {
                    let Ok((stream, _)) = acc else { break };
                    let hits = hits.clone();
                    tokio::spawn(async move {
                        let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                            let hits = hits.clone();
                            async move {
                                let path = req.uri().path().to_string();
                                hits.fetch_add(1, Ordering::SeqCst);
                                let body = json!({
                                    "id": "resp_codex_upstream",
                                    "object": "response",
                                    "status": "completed",
                                    "path": path,
                                    "output_text": "FROM_CODEX_UPSTREAM"
                                });
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .body(Full::new(Bytes::from(body.to_string())))
                                        .unwrap(),
                                )
                            }
                        });
                        let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
                    });
                }
            }
        }
    });
    LoopbackServer {
        port,
        shut_tx,
        handle,
    }
}

/// Fake ChatGPT MCP Events webhook receiver: echoes verification challenges and forwards `turn`
/// events over `event_tx` so our simulated Dot worker answers via `DotMcpServer`.
async fn spawn_fake_dot_webhook_receiver(
    event_tx: mpsc::UnboundedSender<Value>,
) -> LoopbackServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (shut_tx, mut shut_rx) = watch::channel(false);
    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shut_rx.changed() => break,
                acc = listener.accept() => {
                    let Ok((stream, _)) = acc else { break };
                    let tx = event_tx.clone();
                    tokio::spawn(async move {
                        let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                            let tx = tx.clone();
                            async move {
                                let raw = req.into_body().collect().await.unwrap().to_bytes();
                                let val: Value = serde_json::from_slice(&raw).unwrap_or_default();
                                if val.get("type").and_then(Value::as_str) == Some("verification") {
                                    let ch = val.get("challenge").cloned().unwrap_or(Value::Null);
                                    return Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(StatusCode::OK)
                                            .header("content-type", "application/json")
                                            .body(Full::new(Bytes::from(json!({ "challenge": ch }).to_string())))
                                            .unwrap(),
                                    );
                                }
                                let _ = tx.send(val);
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::ACCEPTED)
                                        .header("content-type", "application/json")
                                        .body(Full::new(Bytes::from_static(b"{\"accepted\":true}")))
                                        .unwrap(),
                                )
                            }
                        });
                        let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
                    });
                }
            }
        }
    });
    LoopbackServer {
        port,
        shut_tx,
        handle,
    }
}

#[tokio::test]
async fn codex_dot_toggle_isolates_from_codex_upstream_and_hot_switches() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamcodex.json");
    let dot_dir = tmp.path().join("teamcodex.dot");

    let codex_hits = Arc::new(AtomicUsize::new(0));
    let fake_codex = spawn_fake_codex_upstream(codex_hits.clone()).await;

    // 1. Pre-enable headless Tunnel Dot mode with 0 Codex accounts first: verify server boots with
    //    0 Codex accounts and fails closed (503) when no Dot subscription is active yet.
    save_dot_config(
        &dot_dir,
        &DotBridgeConfig {
            enabled: true,
            transport: DotTransportMode::Tunnel,
            tunnel_id: Some("tunnel_test_01".into()),
            auto_start_tunnel: false,
            allow_loopback_webhooks: true,
            ..DotBridgeConfig::default()
        },
    )
    .unwrap();
    save_runtime_api_key(&dot_dir, "sk-runtime-test-key").unwrap();

    let mut zero_acct_cfg = TeamProxyConfig::create_default(PoolKind::Codex);
    zero_acct_cfg.proxy.host = Some("127.0.0.1".into());
    zero_acct_cfg.proxy.port = 0;
    zero_acct_cfg.upstream = Some(format!("http://127.0.0.1:{}/backend-api/codex", fake_codex.port));
    zero_acct_cfg.extra.insert(
        "dotDir".into(),
        Value::String(dot_dir.to_string_lossy().to_string()),
    );

    let zero_proxy = start_proxy_server(zero_acct_cfg, Some(cfg_path.clone()), false)
        .await
        .expect("server boots with 0 Codex accounts when Dot mode is enabled");
    let client = reqwest::Client::new();

    // Fail-closed 503 before Dot subscribes — zero hits to Codex upstream!
    let pre_resp = within(
        "fail-closed preflight",
        client
            .post(format!("http://127.0.0.1:{}/codex/responses", zero_proxy.port))
            .json(&json!({ "model": "gpt-6-astra", "input": "hello" }))
            .send(),
    )
    .await
    .unwrap();
    assert_eq!(pre_resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let pre_json: Value = within("fail-closed body", pre_resp.json()).await.unwrap();
    assert_eq!(pre_json["error"]["code"], "dot_bridge_not_ready");
    assert_eq!(codex_hits.load(Ordering::SeqCst), 0);
    zero_proxy.shutdown(HANG_GUARD).await;

    // 2. Now configure a real Codex account in the pool AND run with Dot checked ON:
    //    even though a usable Codex account exists, Dot mode must send 0 requests to Codex upstream!
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
    cfg.proxy.host = Some("127.0.0.1".into());
    cfg.proxy.port = 0;
    cfg.warmup_interval_ms = Some(0);
    cfg.upstream = Some(format!("http://127.0.0.1:{}/backend-api/codex", fake_codex.port));
    cfg.extra.insert(
        "dotDir".into(),
        Value::String(dot_dir.to_string_lossy().to_string()),
    );
    cfg.accounts.push(AccountConfig {
        name: "codex-1".into(),
        account_type: "oauth".into(),
        provider: Some("codex".into()),
        access_token: Some("tok-codex-1".into()),
        refresh_token: Some("rt-1".into()),
        account_id: Some("acct-1".into()),
        expires_at: Some(teamproxy_core::config::now_ms() + 3_600_000),
        enabled: Some(true),
        ..Default::default()
    });

    let proxy_key = cfg.proxy.api_key.clone().unwrap_or_default();
    let proxy = start_proxy_server(cfg, Some(cfg_path), false)
        .await
        .unwrap();
    let base = format!("http://127.0.0.1:{}", proxy.port);

    // Subscribe simulated ChatGPT Dot via `events/subscribe` over MCP.
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<Value>();
    let webhook_srv = spawn_fake_dot_webhook_receiver(event_tx).await;
    let mcp = Arc::new(DotMcpServer::new(dot_dir.clone()));
    let secret = format!("whsec_{}", STANDARD.encode([9u8; 32]));
    let sub_req = json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "events/subscribe",
        "params": {
            "name": "gjc.message.created",
            "delivery": {
                "mode": "webhook",
                "url": format!("http://127.0.0.1:{}/mcp-hook", webhook_srv.port),
                "secret": secret,
            }
        }
    });
    let sub_reply = within(
        "events/subscribe",
        mcp.handle_frame(&serde_json::to_vec(&sub_req).unwrap()),
    )
    .await
    .unwrap();
    assert!(
        sub_reply.get("result").is_some(),
        "subscribe failed: {sub_reply}"
    );

    // Spawn simulated Dot worker answering each webhook wake via `gjc_receive` + `gjc_send`.
    let mcp_worker = mcp.clone();
    let worker_task = tokio::spawn(async move {
        while let Some(ev) = event_rx.recv().await {
            let seq = ev["data"]["seq"].as_u64().unwrap();
            let mode = ev["data"]["mode"].as_str().unwrap_or("agent");
            let args = if mode == "tools" {
                json!({
                    "reply_to": seq,
                    "text": "Patching file via Dot",
                    "tool_calls": [
                        {
                            "name": "apply_patch",
                            "arguments": { "input": "*** Begin Patch\n*** Update File: a.rs\n*** End Patch" }
                        }
                    ]
                })
            } else {
                json!({
                    "reply_to": seq,
                    "text": "DOT_ANSWER_OK"
                })
            };
            let send_frame = json!({
                "jsonrpc": "2.0",
                "id": seq,
                "method": "tools/call",
                "params": {
                    "name": "gjc_send",
                    "arguments": args,
                    "_meta": { "openai/subject": "user_dot_owner" }
                }
            });
            let _ = mcp_worker
                .handle_frame(&serde_json::to_vec(&send_frame).unwrap())
                .await;
        }
    });

    // 3. Call `POST /codex/responses` with `stream: true` and `apply_patch` custom tool (Codex CLI flow).
    let sse_resp = within(
        "POST /codex/responses stream",
        client
            .post(format!("{base}/codex/responses"))
            .json(&json!({
                "model": "gpt-6-astra",
                "stream": true,
                "input": [{ "type": "message", "role": "user", "content": "Fix a.rs" }],
                "tools": [{ "type": "custom", "name": "apply_patch", "description": "Apply patch" }]
            }))
            .send(),
    )
    .await
    .unwrap();
    assert_eq!(sse_resp.status(), reqwest::StatusCode::OK);
    let sse_text = within("read SSE stream", sse_resp.text()).await.unwrap();
    assert!(sse_text.contains("Patching file via Dot"), "{sse_text}");
    assert!(sse_text.contains("custom_tool_call"), "{sse_text}");
    assert!(sse_text.contains("*** Begin Patch"), "{sse_text}");
    assert!(sse_text.contains("event: response.completed"), "{sse_text}");
    assert_eq!(
        codex_hits.load(Ordering::SeqCst),
        0,
        "Codex upstream must receive ZERO requests while Dot is checked ON"
    );

    // 4. Uncheck Dot (`POST /teamproxy/dot/toggle` -> `enabled: false`) and confirm traffic
    //    immediately routes to the Codex pool account without restarting!
    let toggle_off = within(
        "toggle Dot OFF",
        client
            .post(format!("{base}/teamproxy/dot/toggle"))
            .header("Host", format!("127.0.0.1:{}", proxy.port))
            .header("x-api-key", &proxy_key)
            .json(&json!({ "enabled": false }))
            .send(),
    )
    .await
    .unwrap();
    assert_eq!(toggle_off.status(), reqwest::StatusCode::OK);
    let toggle_json: Value = within("toggle body", toggle_off.json()).await.unwrap();
    assert_eq!(toggle_json["status"]["enabled"], false);

    let codex_resp = within(
        "POST /codex/responses after toggle OFF",
        client
            .post(format!("{base}/codex/responses"))
            .json(&json!({ "model": "gpt-6-astra", "input": "now codex" }))
            .send(),
    )
    .await
    .unwrap();
    assert_eq!(codex_resp.status(), reqwest::StatusCode::OK);
    let codex_json: Value = within("codex upstream body", codex_resp.json()).await.unwrap();
    assert_eq!(codex_json["output_text"], "FROM_CODEX_UPSTREAM");
    assert_eq!(codex_hits.load(Ordering::SeqCst), 1);

    worker_task.abort();
    webhook_srv.stop().await;
    fake_codex.stop().await;
    proxy.shutdown(HANG_GUARD).await;
}

#[tokio::test]
async fn zero_setup_ego_dot_checkbox_routes_without_tunnel_or_api_key_and_hot_switches() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamcodex-ego.json");
    let dot_dir = tmp.path().join("teamcodex-ego.dot");

    let codex_hits = Arc::new(AtomicUsize::new(0));
    let fake_codex = spawn_fake_codex_upstream(codex_hits.clone()).await;

    // Configure a usable Codex account AND leave Dot config completely unconfigured (zero Tunnel ID,
    // zero API key, zero Connectors, zero bootstrap prompt) — then just check Dot ON via `/toggle`!
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
    cfg.proxy.host = Some("127.0.0.1".into());
    cfg.proxy.port = 0;
    cfg.warmup_interval_ms = Some(0);
    cfg.upstream = Some(format!("http://127.0.0.1:{}/backend-api/codex", fake_codex.port));
    cfg.extra.insert(
        "dotDir".into(),
        Value::String(dot_dir.to_string_lossy().to_string()),
    );
    cfg.extra.insert(
        "dotEgoBin".into(),
        Value::String(std::env::current_exe().unwrap().to_string_lossy().to_string()),
    );
    cfg.accounts.push(AccountConfig {
        name: "codex-1".into(),
        account_type: "oauth".into(),
        provider: Some("codex".into()),
        access_token: Some("tok-codex-1".into()),
        refresh_token: Some("rt-1".into()),
        account_id: Some("acct-1".into()),
        expires_at: Some(teamproxy_core::config::now_ms() + 3_600_000),
        enabled: Some(true),
        ..Default::default()
    });

    let proxy_key = cfg.proxy.api_key.clone().unwrap_or_default();
    let proxy = start_proxy_server(cfg, Some(cfg_path), false)
        .await
        .unwrap();
    let base = format!("http://127.0.0.1:{}", proxy.port);
    let client = reqwest::Client::new();

    // 1. Just check the box ON (`POST /teamproxy/dot/toggle` -> `enabled: true`): immediately ready!
    let toggle_on = within(
        "toggle zero-setup EGO Dot ON",
        client
            .post(format!("{base}/teamproxy/dot/toggle"))
            .header("Host", format!("127.0.0.1:{}", proxy.port))
            .header("x-api-key", &proxy_key)
            .json(&json!({ "enabled": true }))
            .send(),
    )
    .await
    .unwrap();
    assert_eq!(toggle_on.status(), reqwest::StatusCode::OK);
    let on_json: Value = within("toggle on json", toggle_on.json()).await.unwrap();
    assert_eq!(on_json["status"]["enabled"], true);
    assert_eq!(on_json["status"]["transport"], "ego");
    assert_eq!(on_json["status"]["ready"], true);

    // 2. Call `POST /codex/responses` with `stream: true` and `apply_patch` tool — zero tunnel setup!
    let sse_resp = within(
        "EGO Dot POST /codex/responses stream",
        client
            .post(format!("{base}/codex/responses"))
            .json(&json!({
                "model": "gpt-6-astra",
                "stream": true,
                "input": [{ "type": "message", "role": "user", "content": "Patch main.rs" }],
                "tools": [{ "type": "custom", "name": "apply_patch", "description": "Apply patch" }]
            }))
            .send(),
    )
    .await
    .unwrap();
    assert_eq!(sse_resp.status(), reqwest::StatusCode::OK);
    let sse_text = within("read EGO Dot SSE", sse_resp.text()).await.unwrap();
    assert!(sse_text.contains("EGO Dot 패치 적용"), "{sse_text}");
    assert!(sse_text.contains("custom_tool_call"), "{sse_text}");
    assert!(sse_text.contains("*** Update File: main.rs"), "{sse_text}");
    assert!(sse_text.contains("event: response.completed"), "{sse_text}");
    assert_eq!(codex_hits.load(Ordering::SeqCst), 0);

    // 3. Plain non-streaming Responses request also succeeds and caches masked EGO account status.
    let plain_resp = within(
        "EGO Dot non-stream responses",
        client
            .post(format!("{base}/codex/responses"))
            .json(&json!({
                "model": "gpt-6-astra",
                "stream": false,
                "input": "Say hi"
            }))
            .send(),
    )
    .await
    .unwrap();
    assert_eq!(plain_resp.status(), reqwest::StatusCode::OK);
    let plain_json: Value = within("plain json", plain_resp.json()).await.unwrap();
    assert_eq!(plain_json["output_text"], "EGO_DOT_DIRECT_OK");
    assert_eq!(codex_hits.load(Ordering::SeqCst), 0);

    let st_resp = within(
        "GET /teamproxy/dot/status",
        client
            .get(format!("{base}/teamproxy/dot/status"))
            .header("Host", format!("127.0.0.1:{}", proxy.port))
            .header("x-api-key", &proxy_key)
            .send(),
    )
    .await
    .unwrap();
    let st_json: Value = within("status json", st_resp.json()).await.unwrap();
    assert_eq!(st_json["status"]["egoStatus"]["ready"], true);
    assert_eq!(st_json["status"]["egoStatus"]["maskedEmail"], "h***@gmail.com");
    assert_eq!(st_json["status"]["egoStatus"]["plan"], "Pro");

    // 4. Uncheck Dot OFF -> immediately routes back to Codex pool upstream.
    let _ = within(
        "toggle Dot OFF",
        client
            .post(format!("{base}/teamproxy/dot/toggle"))
            .header("Host", format!("127.0.0.1:{}", proxy.port))
            .header("x-api-key", &proxy_key)
            .json(&json!({ "enabled": false }))
            .send(),
    )
    .await
    .unwrap();

    let codex_resp = within(
        "POST /codex/responses after OFF",
        client
            .post(format!("{base}/codex/responses"))
            .json(&json!({ "model": "gpt-6-astra", "input": "back to codex" }))
            .send(),
    )
    .await
    .unwrap();
    let codex_json: Value = within("codex body", codex_resp.json()).await.unwrap();
    assert_eq!(codex_json["output_text"], "FROM_CODEX_UPSTREAM");
    assert_eq!(codex_hits.load(Ordering::SeqCst), 1);

    fake_codex.stop().await;
    proxy.shutdown(HANG_GUARD).await;
}
