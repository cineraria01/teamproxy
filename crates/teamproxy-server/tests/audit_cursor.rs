//! Cursor audit regressions (`harness = false`): the h2c relay (live bidirectional streaming,
//! account slot held to the end, trailers, failover replay, lane answers, drain shapes), the
//! OpenAI lane runner (isolated env/config, JSON/SSE mapping, timeout/size/abort kills, errors),
//! and golden parity with the JS canon (`tests/fixtures/cursor_openai_golden.json`, recorded from
//! `git show b9f7cb6~1:src/cursor-openai.js` + `src/cursor.js`).
//!
//! The test binary is also the fake `cursor-agent`: the lane re-executes it with its own flags
//! (`--disable-codebase-ref` …), which `main` recognizes before running any test. No external
//! network: every upstream is a loopback mock, and everything spawned is stopped per test.

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::future::Future;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use teamproxy_core::account_manager::AccountManager;
use teamproxy_core::config::{AccountConfig, PoolKind, TeamProxyConfig};
use teamproxy_core::providers::cursor::{
    connect_error_frame, cursor_lane_env, lane_session_token_at, parse_cursor_usage,
    peek_connect_frame, ConnectFramePeek,
};
use teamproxy_server::cursor_h2::{serve_cursor_h2_connection, CursorH2Context, PrefixedStream};
use teamproxy_server::cursor_lane::{
    build_cursor_prompt, chat_completion_sse, classify_cursor_run_failure, cursor_lane_api_key,
    cursor_lane_local_answer, parse_cursor_models, parse_cursor_reply, CursorBinSource, CursorLane,
    CursorLaneOptions,
};
use teamproxy_testkit::{closed_port, wait_until, within, HANG_GUARD, NEVER_HAPPENS};
use tokio::net::{TcpListener, TcpStream};

// ── Fake cursor-agent (this same binary, re-executed by the lane) ─────────────────────────────

const FAKE_MARKER: &str = "--disable-codebase-ref";

fn fake_cursor_agent(args: &[String]) -> i32 {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let cwd = std::env::current_dir().unwrap_or_default();
    let lane_dir = cwd.parent().map(Path::to_path_buf).unwrap_or_default();
    let records = lane_dir.join("records");
    let _ = std::fs::create_dir_all(&records);
    let env: BTreeMap<String, String> = std::env::vars_os()
        .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
        .collect();
    let record = json!({
        "pid": std::process::id(),
        "args": args.get(1..).unwrap_or_default(),
        "env": env,
        "cwd": cwd.to_string_lossy(),
        "input": input,
    });
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let _ = std::fs::write(
        records.join(format!("{stamp}-{}.json", std::process::id())),
        record.to_string(),
    );
    if args.iter().any(|a| a == "--list-models") {
        print!("\x1b[1mAvailable models\x1b[0m\n\nauto - Auto\ngpt-5.2 - GPT 5.2\ncomposer-2.5 - Composer 2.5\n");
        return 0;
    }
    let scenario = input
        .split("SCENARIO:")
        .nth(1)
        .map(|s| s.chars().take_while(|c| c.is_ascii_alphanumeric()).collect::<String>())
        .unwrap_or_default();
    let result = match scenario.as_str() {
        "sleep" => {
            std::thread::sleep(Duration::from_secs(30));
            return 0;
        }
        "flood" => {
            let block = vec![b'x'; 64 * 1024];
            let mut out = std::io::stdout();
            for _ in 0..64 {
                if out.write_all(&block).is_err() {
                    break;
                }
            }
            return 0;
        }
        "iserror" => {
            println!(r#"{{"type":"result","is_error":true,"result":"You hit your usage limit. Retry in 9s."}}"#);
            return 0;
        }
        "crash" => {
            eprintln!("boom: something broke");
            return 3;
        }
        "tool" => r#"Sure: {"tool_calls":[{"name":"get","arguments":{"q":"x"}},{"name":"nope","arguments":{}}]}"#.to_string(),
        _ => r#"{"content":"hi from fake"}"#.to_string(),
    };
    println!(
        "{}",
        json!({
            "type": "result", "subtype": "success", "is_error": false, "duration_ms": 12,
            "result": result,
            "usage": { "inputTokens": 3, "outputTokens": 2, "cacheReadTokens": 1, "cacheWriteTokens": 4 }
        })
    );
    0
}

// ── Minimal runner ────────────────────────────────────────────────────────────────────────────

type TestFuture = Pin<Box<dyn Future<Output = ()>>>;
type TestCase = (&'static str, fn() -> TestFuture);

macro_rules! tests {
    ($($name:ident),* $(,)?) => {
        vec![$((stringify!($name), (|| Box::pin($name()) as TestFuture) as fn() -> TestFuture)),*]
    };
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == FAKE_MARKER) {
        std::process::exit(fake_cursor_agent(&args));
    }
    let filters: Vec<&String> = args.iter().skip(1).filter(|a| !a.starts_with('-')).collect();
    let list_only = args.iter().any(|a| a == "--list");
    let all: Vec<TestCase> = tests![
        golden_prompts_match_js_canon,
        golden_replies_match_js_canon,
        golden_models_match_js_canon,
        golden_sse_matches_js_canon,
        golden_run_failures_match_js_canon,
        golden_lane_env_matches_js_canon,
        golden_usage_matches_js_canon,
        golden_peek_matches_js_canon,
        golden_lane_token_matches_js_canon,
        lane_local_answers_check_key_and_content_type,
        h2_agent_run_streams_both_ways_before_request_end,
        h2_failover_replays_request_to_next_account,
        h2_request_hitting_replay_cap_exactly_does_not_stall,
        h2_lane_answers_locally_and_strips_prefix,
        h2_draining_answers_in_request_shape,
        h2_no_account_left_is_unauthenticated_when_all_refused,
        h2_exhausted_failover_walks_every_account,
        h2_all_accounts_exhausted_tries_each_once,
        h2_connect_timeout_fails_over_then_unavailable,
        h2_response_timeout_fails_over_then_unavailable,
        h2_stream_idle_fails_over_then_resets,
        h2_client_activity_keeps_idle_stream_alive,
        h2_client_that_stops_reading_releases_the_slot,
        h2_busy_pool_is_unavailable_not_exhausted,
        h2_success_refreshes_cursor_usage,
        openai_completion_runs_isolated_lane,
        openai_stream_maps_to_sse_with_usage,
        openai_tool_calls_only_offered,
        openai_models_list_and_cache,
        openai_timeout_kills_agent,
        openai_output_cap_kills_agent,
        openai_client_hangup_kills_agent,
        openai_missing_binary_is_503,
        openai_concurrency_cap_is_429,
        openai_agent_errors_map_to_openai_errors,
        openai_pool_problem_answers_before_spawn,
        openai_bad_requests,
        openai_completion_requires_json_content_type,
        proxy_http1_openai_completion_reaches_fake_agent,
        lane_options_from_config,
    ];
    let mut failed = Vec::new();
    let mut ran = 0;
    for (name, test) in all {
        if !filters.is_empty() && !filters.iter().any(|f| name.contains(f.as_str())) {
            continue;
        }
        if list_only {
            println!("{name}: test");
            continue;
        }
        ran += 1;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt.block_on(test())));
        rt.shutdown_timeout(HANG_GUARD);
        match outcome {
            Ok(()) => println!("test {name} ... ok"),
            Err(_) => {
                println!("test {name} ... FAILED");
                failed.push(name);
            }
        }
    }
    if list_only {
        return;
    }
    println!(
        "\ntest result: {}. {} passed; {} failed",
        if failed.is_empty() { "ok" } else { "FAILED" },
        ran - failed.len(),
        failed.len()
    );
    if !failed.is_empty() {
        println!("failures: {failed:?}");
        std::process::exit(101);
    }
}

// ── Golden parity with the JS canon ───────────────────────────────────────────────────────────

fn golden() -> Value {
    let raw = include_str!("fixtures/cursor_openai_golden.json");
    serde_json::from_str(raw).unwrap()
}

/// A prompt line that is a JSON document (key order is serde_json's, not JS's: compare values).
fn json_line(line: &str) -> Option<Value> {
    let t = line.trim();
    if t.starts_with('[') || t.starts_with('{') {
        return serde_json::from_str(t).ok();
    }
    let schema = "- the text in \"content\" must itself be JSON matching this schema, as a string: ";
    t.strip_prefix(schema).and_then(|j| serde_json::from_str(j).ok())
}

async fn golden_prompts_match_js_canon() {
    for case in golden()["prompts"].as_array().unwrap() {
        let ours = build_cursor_prompt(&case["body"]);
        let theirs = case["output"].as_str().unwrap();
        let (a, b): (Vec<&str>, Vec<&str>) = (ours.split('\n').collect(), theirs.split('\n').collect());
        assert_eq!(a.len(), b.len(), "line count for {}", case["body"]);
        for (x, y) in a.iter().zip(&b) {
            match (json_line(x), json_line(y)) {
                (Some(vx), Some(vy)) => assert_eq!(vx, vy, "JSON line differs"),
                _ => assert_eq!(x, y, "line differs"),
            }
            // `<` never appears raw inside a JSON block.
            if x.trim_start().starts_with('[') {
                assert!(!x.contains('<'));
            }
        }
    }
}

async fn golden_replies_match_js_canon() {
    for case in golden()["replies"].as_array().unwrap() {
        let tools: Vec<String> = serde_json::from_value(case["tools"].clone()).unwrap();
        let ours = parse_cursor_reply(case["text"].as_str().unwrap(), &tools).to_json();
        assert_eq!(ours, case["output"], "reply for {:?}", case["text"]);
    }
}

async fn golden_models_match_js_canon() {
    for case in golden()["models"].as_array().unwrap() {
        let ours = serde_json::to_value(parse_cursor_models(case["text"].as_str().unwrap())).unwrap();
        assert_eq!(ours, case["output"]);
    }
}

async fn golden_sse_matches_js_canon() {
    for case in golden()["sse"].as_array().unwrap() {
        let ours = chat_completion_sse(&case["completion"], case["includeUsage"] == json!(true));
        let theirs = case["output"].as_str().unwrap();
        let (a, b): (Vec<&str>, Vec<&str>) = (ours.split("\n\n").collect(), theirs.split("\n\n").collect());
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(&b) {
            match (x.strip_prefix("data: "), y.strip_prefix("data: ")) {
                (Some(jx), Some(jy)) if jx.starts_with('{') => assert_eq!(
                    serde_json::from_str::<Value>(jx).unwrap(),
                    serde_json::from_str::<Value>(jy).unwrap()
                ),
                _ => assert_eq!(x, y),
            }
        }
    }
}

async fn golden_run_failures_match_js_canon() {
    for case in golden()["runFailures"].as_array().unwrap() {
        let c = classify_cursor_run_failure(case["message"].as_str().unwrap());
        let mut ours = json!({ "status": c.status, "type": c.kind });
        if let Some(r) = c.retry_after {
            ours["retryAfter"] = json!(r);
        }
        assert_eq!(ours, case["output"], "for {}", case["message"]);
    }
}

async fn golden_lane_env_matches_js_canon() {
    let g = golden();
    let input: Vec<(std::ffi::OsString, std::ffi::OsString)> = g["laneEnv"]["input"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.into(), v.as_str().unwrap().into()))
        .collect();
    for case in g["laneEnv"]["cases"].as_array().unwrap() {
        let windows = case["platform"] == "win32";
        // JS `path.join` used the recording host's `/`; lane paths built here use this host's.
        let ours: BTreeMap<String, String> = cursor_lane_env(
            input.clone(),
            3460,
            Path::new("/lane/home"),
            "key_test",
            windows,
        )
        .into_iter()
        .map(|(k, v)| {
            let v = v.to_string_lossy().into_owned();
            let v = if v.starts_with("/lane") { v.replace('\\', "/") } else { v };
            (k.to_string_lossy().into_owned(), v)
        })
        .collect();
        let theirs: BTreeMap<String, String> =
            serde_json::from_value(case["output"].clone()).unwrap();
        assert_eq!(ours, theirs, "platform {}", case["platform"]);
    }
}

async fn golden_usage_matches_js_canon() {
    for case in golden()["usages"].as_array().unwrap() {
        let plan = (!case["plan"].is_null()).then(|| case["plan"].clone());
        let ours = serde_json::to_value(parse_cursor_usage(&case["usage"], plan.as_ref())).unwrap();
        let theirs = &case["output"];
        for key in [
            "planName", "spend", "limit", "autoPercentUsed", "apiPercentUsed", "totalPercentUsed",
            "cycleEnd", "utilization",
        ] {
            match (ours[key].as_f64(), theirs[key].as_f64()) {
                (Some(x), Some(y)) => assert!((x - y).abs() < 1e-9, "{key}: {x} vs {y}"),
                _ => assert_eq!(ours[key], theirs[key], "{key}"),
            }
        }
    }
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

async fn golden_peek_matches_js_canon() {
    for case in golden()["peeks"].as_array().unwrap() {
        let ours = match peek_connect_frame(&unhex(case["hex"].as_str().unwrap()), case["encoding"].as_str().unwrap()) {
            None => Value::Null,
            Some(ConnectFramePeek::DataMessage) => json!({ "endStream": false }),
            Some(ConnectFramePeek::EndStream { error_code }) => json!({ "endStream": true, "code": error_code }),
        };
        assert_eq!(ours, case["output"], "frame {}", case["hex"]);
    }
}

async fn golden_lane_token_matches_js_canon() {
    let g = golden();
    let now = g["laneToken"]["now"].as_i64().unwrap();
    assert_eq!(lane_session_token_at(now), g["laneToken"]["output"].as_str().unwrap());
}

async fn lane_local_answers_check_key_and_content_type() {
    let mut h = HeaderMap::new();
    h.insert("authorization", HeaderValue::from_static("Bearer key_wrong"));
    let a = cursor_lane_local_answer(&Method::POST, "/auth/exchange_user_api_key", &h).unwrap();
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    h.insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {}", cursor_lane_api_key())).unwrap(),
    );
    let a = cursor_lane_local_answer(&Method::POST, "/auth/exchange_user_api_key", &h).unwrap();
    assert_eq!(a.status, StatusCode::OK);
    let v: Value = serde_json::from_slice(&a.body).unwrap();
    assert!(v["accessToken"].as_str().unwrap().ends_with(".lane"));
    assert_eq!(v["accessToken"], v["refreshToken"]);
    // The old unauthenticated `/ExchangeApiKey` answer is gone.
    assert!(cursor_lane_local_answer(&Method::POST, "/aiserver.v1.AuthService/ExchangeApiKey", &h).is_none());
    assert!(cursor_lane_local_answer(&Method::GET, "/auth/exchange_user_api_key", &h).is_none());
    let rpc = "/aiserver.v1.DashboardService/GetManagedSkills";
    let mut ct = HeaderMap::new();
    ct.insert("content-type", HeaderValue::from_static("application/proto"));
    let a = cursor_lane_local_answer(&Method::POST, rpc, &ct).unwrap();
    assert_eq!((a.content_type, a.body.len()), ("application/proto", 0));
    ct.insert("content-type", HeaderValue::from_static("application/json"));
    let a = cursor_lane_local_answer(&Method::POST, rpc, &ct).unwrap();
    assert_eq!((a.content_type, &a.body[..]), ("application/json", &b"{}"[..]));
}

// ── h2c relay ─────────────────────────────────────────────────────────────────────────────────

fn cursor_config(tokens: &[&str]) -> TeamProxyConfig {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Cursor);
    cfg.accounts = tokens
        .iter()
        .enumerate()
        .map(|(i, t)| AccountConfig {
            name: format!("cursor-{}", i + 1),
            account_type: "oauth".to_string(),
            provider: Some("cursor".to_string()),
            account_uuid: Some(format!("cu-{}", i + 1)),
            access_token: Some(t.to_string()),
            priority: Some(i as i64 + 1),
            enabled: Some(true),
            ..Default::default()
        })
        .collect();
    cfg
}

fn inflight_of(am: &AccountManager, idx: usize) -> u64 {
    am.get_status(false)["accounts"][idx]["inflight"].as_u64().unwrap()
}

fn data_frame(payload: &[u8]) -> Bytes {
    let mut f = vec![0u8];
    f.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    f.extend_from_slice(payload);
    Bytes::from(f)
}

/// (path, authorization, body) of each upstream request.
type SeenRequest = (String, String, Vec<u8>);

#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<SeenRequest>>>);

type UpstreamHandler = Arc<
    dyn Fn(Request<h2::RecvStream>, h2::server::SendResponse<Bytes>, Seen) -> Pin<Box<dyn Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

async fn spawn_h2_upstream(handler: UpstreamHandler) -> (String, Seen, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Seen::default();
    let seen2 = seen.clone();
    let handle = tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let handler = handler.clone();
            let seen = seen2.clone();
            tokio::spawn(async move {
                let Ok(mut conn) = h2::server::handshake(tcp).await else { return };
                while let Some(Ok((req, respond))) = conn.accept().await {
                    tokio::spawn((handler)(req, respond, seen.clone()));
                }
            });
        }
    });
    (format!("http://127.0.0.1:{port}"), seen, handle)
}

struct Relay {
    port: u16,
    am: AccountManager,
    draining: Arc<AtomicBool>,
    handle: tokio::task::JoinHandle<()>,
}

async fn spawn_relay(tokens: &[&str], upstream: &str) -> Relay {
    spawn_relay_with(tokens, upstream, |_| {}).await
}

/// A relay whose context `tweak` adjusts (timeouts, warmup) before it starts serving.
async fn spawn_relay_with(
    tokens: &[&str],
    upstream: &str,
    tweak: impl FnOnce(&mut CursorH2Context),
) -> Relay {
    let am = AccountManager::from_config(&cursor_config(tokens));
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let draining = Arc::new(AtomicBool::new(false));
    let mut ctx = CursorH2Context {
        account_manager: am.clone(),
        api_upstream: upstream.to_string(),
        agent_upstream: upstream.to_string(),
        active_streams: Arc::new(Default::default()),
        draining: draining.clone(),
        max_request_bytes: 1024 * 1024,
        queue_timeout_ms: 200,
        // Deadlines a passing stream must never hit; a test that wants one to fire sets it short.
        connect_timeout: HANG_GUARD,
        response_timeout: HANG_GUARD,
        stream_idle_timeout: HANG_GUARD,
        warmup: None,
    };
    tweak(&mut ctx);
    let handle = tokio::spawn(async move {
        while let Ok((tcp, peer)) = listener.accept().await {
            let ctx = ctx.clone();
            tokio::spawn(serve_cursor_h2_connection(PrefixedStream::new(Vec::new(), tcp), peer, ctx));
        }
    });
    Relay { port, am, draining, handle }
}

async fn h2_client(port: u16) -> (h2::client::SendRequest<Bytes>, tokio::task::JoinHandle<()>) {
    let tcp = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port))).await.unwrap();
    let (client, conn) = h2::client::handshake(tcp).await.unwrap();
    let task = tokio::spawn(async move {
        let _ = conn.await;
    });
    (client.ready().await.unwrap(), task)
}

fn rpc(port: u16, path: &str, ct: &str) -> Request<()> {
    Request::builder()
        .method(Method::POST)
        .uri(format!("http://localhost:{port}{path}"))
        .header("content-type", ct)
        .header("authorization", "Bearer client-token-never-forwarded")
        .body(())
        .unwrap()
}

async fn read_all(body: &mut h2::RecvStream) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(Ok(c)) = body.data().await {
        let _ = body.flow_control().release_capacity(c.len());
        out.extend_from_slice(&c);
    }
    out
}

fn record(seen: &Seen, req: &Request<h2::RecvStream>, body: Vec<u8>) {
    let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    seen.0.lock().unwrap().push((req.uri().path().to_string(), auth, body));
}

async fn h2_agent_run_streams_both_ways_before_request_end() {
    // Echo each request chunk as it arrives, before the request ends; trailers at the end.
    let handler: UpstreamHandler = Arc::new(|req, mut respond, seen| {
        Box::pin(async move {
            record(&seen, &req, Vec::new());
            let mut body = req.into_body();
            let resp = Response::builder()
                .status(200)
                .header("content-type", "application/connect+proto")
                .body(())
                .unwrap();
            let mut send = respond.send_response(resp, false).unwrap();
            while let Some(Ok(chunk)) = body.data().await {
                let _ = body.flow_control().release_capacity(chunk.len());
                if chunk.len() < 5 {
                    continue; // the empty END_STREAM data frame
                }
                let mut echo = b"echo:".to_vec();
                echo.extend_from_slice(&chunk[5..]);
                let _ = send.send_data(data_frame(&echo), false);
            }
            let mut trailers = HeaderMap::new();
            trailers.insert("x-test-trailer", HeaderValue::from_static("yes"));
            let _ = send.send_trailers(trailers);
        })
    });
    let (up, seen, up_task) = spawn_h2_upstream(handler).await;
    let relay = spawn_relay(&["tok-a"], &up).await;
    let (mut client, conn) = h2_client(relay.port).await;
    let (resp_fut, mut send) = client
        .send_request(rpc(relay.port, "/agent.v1.AgentService/Run", "application/connect+proto"), false)
        .unwrap();
    send.send_data(data_frame(b"ping1"), false).unwrap();
    // With END_STREAM pre-buffering this would wait forever: the request is still open.
    let resp = within("the response head (no END_STREAM deadlock)", resp_fut).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body();
    let first = within("the first echo", body.data()).await.unwrap().unwrap();
    let _ = body.flow_control().release_capacity(first.len());
    assert!(String::from_utf8_lossy(&first).contains("echo:ping1"));
    assert_eq!(inflight_of(&relay.am, 0), 1, "slot held while the stream is live");
    send.send_data(data_frame(b"ping2"), true).unwrap();
    let rest = within("the rest of the body", read_all(&mut body)).await;
    assert!(String::from_utf8_lossy(&rest).contains("echo:ping2"));
    let trailers = body.trailers().await.unwrap().expect("trailers passed through");
    assert_eq!(trailers.get("x-test-trailer").unwrap(), "yes");
    wait_inflight_zero(&relay.am, 1).await;
    let seen = seen.0.lock().unwrap().clone();
    assert_eq!(seen[0].1, "Bearer tok-a");
    conn.abort();
    relay.handle.abort();
    up_task.abort();
}

async fn h2_failover_replays_request_to_next_account() {
    let handler: UpstreamHandler = Arc::new(|req, mut respond, seen| {
        Box::pin(async move {
            let auth = req.headers().get("authorization").unwrap().to_str().unwrap().to_string();
            let mut body = req.into_body();
            let resp = Response::builder()
                .status(200)
                .header("content-type", "application/connect+proto")
                .body(())
                .unwrap();
            if auth == "Bearer tok-a" {
                seen.0.lock().unwrap().push(("a".into(), auth, Vec::new()));
                let mut send = respond.send_response(resp, false).unwrap();
                let _ = send.send_data(Bytes::from(connect_error_frame("resource_exhausted", "full")), true);
                return;
            }
            let all = read_all(&mut body).await;
            seen.0.lock().unwrap().push(("b".into(), auth, all.clone()));
            let mut send = respond.send_response(resp, false).unwrap();
            let mut echo = b"got:".to_vec();
            echo.extend_from_slice(&all);
            let _ = send.send_data(data_frame(&echo), true);
        })
    });
    let (up, seen, up_task) = spawn_h2_upstream(handler).await;
    let relay = spawn_relay(&["tok-a", "tok-b"], &up).await;
    let (mut client, conn) = h2_client(relay.port).await;
    let (resp_fut, mut send) = client
        .send_request(rpc(relay.port, "/agent.v1.AgentService/Run", "application/connect+proto"), false)
        .unwrap();
    send.send_data(data_frame(b"hello"), true).unwrap();
    let resp = within("the replayed response", resp_fut).await.unwrap();
    let mut body = resp.into_body();
    let all = read_all(&mut body).await;
    assert!(String::from_utf8_lossy(&all).contains("hello"), "replayed body reached account b");
    let seen = seen.0.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].2, data_frame(b"hello").to_vec(), "exact request bytes replayed");
    let status = relay.am.get_status(false);
    assert!(!status["accounts"][0]["rateLimitedUntil"].is_null(), "exhausted account parked");
    conn.abort();
    relay.handle.abort();
    up_task.abort();
}

/// Audit M2: a body that lands exactly on the replay cap (1 MiB = 64 × 16 KiB) must keep flowing
/// to a unary upstream that answers only after END_STREAM.
async fn h2_request_hitting_replay_cap_exactly_does_not_stall() {
    const FRAME: usize = 16 * 1024;
    const FRAMES: usize = 128; // 2 MiB; the relay's replay cap is 1 MiB = 64 frames exactly
    let handler: UpstreamHandler = Arc::new(|req, mut respond, _seen| {
        Box::pin(async move {
            let mut body = req.into_body();
            let got = read_all(&mut body).await;
            let resp = Response::builder().status(200).header("content-type", "application/proto").body(()).unwrap();
            let mut send = respond.send_response(resp, false).unwrap();
            let _ = send.send_data(Bytes::from((got.len() as u64).to_be_bytes().to_vec()), true);
        })
    });
    let (up, _seen, up_task) = spawn_h2_upstream(handler).await;
    let relay = spawn_relay(&["tok-a"], &up).await;
    let (mut client, conn) = h2_client(relay.port).await;
    let (resp_fut, mut send) = client
        .send_request(rpc(relay.port, "/aiserver.v1.Big/Upload", "application/proto"), false)
        .unwrap();
    let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sent2 = sent.clone();
    let sender = tokio::spawn(async move {
        for i in 0..FRAMES {
            loop {
                send.reserve_capacity(FRAME);
                if send.capacity() >= FRAME {
                    break;
                }
                match std::future::poll_fn(|cx| send.poll_capacity(cx)).await {
                    Some(Ok(_)) => {}
                    _ => return,
                }
            }
            send.send_data(Bytes::from(vec![b'x'; FRAME]), i + 1 == FRAMES).unwrap();
            sent2.fetch_add(FRAME, Ordering::SeqCst);
        }
    });
    let resp = tokio::time::timeout(HANG_GUARD, resp_fut).await;
    let n = sent.load(Ordering::SeqCst);
    assert!(resp.is_ok(), "stalled after {n} request bytes (cap 1048576)");
    let all = read_all(&mut resp.unwrap().unwrap().into_body()).await;
    assert_eq!(u64::from_be_bytes(all[..8].try_into().unwrap()) as usize, FRAME * FRAMES);
    let _ = sender.await;
    conn.abort();
    relay.handle.abort();
    up_task.abort();
}

async fn h2_lane_answers_locally_and_strips_prefix() {
    let handler: UpstreamHandler = Arc::new(|req, mut respond, seen| {
        Box::pin(async move {
            record(&seen, &req, Vec::new());
            let resp = Response::builder().status(200).header("content-type", "application/proto").body(()).unwrap();
            let mut send = respond.send_response(resp, false).unwrap();
            let _ = send.send_data(Bytes::from_static(b"up"), true);
        })
    });
    let (up, seen, up_task) = spawn_h2_upstream(handler).await;
    let relay = spawn_relay(&["tok-a"], &up).await;
    let (mut client, conn) = h2_client(relay.port).await;
    // Wrong key → 401 (no unauthenticated exchange).
    let (resp, _) = client
        .send_request(rpc(relay.port, "/teamcursor-lane/auth/exchange_user_api_key", "application/json"), true)
        .unwrap();
    assert_eq!(resp.await.unwrap().status(), StatusCode::UNAUTHORIZED);
    // Right key → a lane session token.
    let mut req = rpc(relay.port, "/teamcursor-lane/auth/exchange_user_api_key", "application/json");
    req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {}", cursor_lane_api_key())).unwrap(),
    );
    let (resp, _) = client.send_request(req, true).unwrap();
    let resp = resp.await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = read_all(&mut resp.into_body()).await;
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert!(v["accessToken"].as_str().unwrap().ends_with(".lane"));
    // Emptied RPC, proto shape.
    let (resp, _) = client
        .send_request(
            rpc(relay.port, "/teamcursor-lane/aiserver.v1.DashboardService/GetEffectiveUserPlugins", "application/proto"),
            true,
        )
        .unwrap();
    let resp = resp.await.unwrap();
    assert_eq!(resp.headers().get("content-type").unwrap(), "application/proto");
    assert!(read_all(&mut resp.into_body()).await.is_empty());
    // Anything else: upstream, prefix stripped, account bearer.
    let (resp, _) = client
        .send_request(rpc(relay.port, "/teamcursor-lane/aiserver.v1.AiService/Ping", "application/proto"), true)
        .unwrap();
    let resp = resp.await.unwrap();
    assert_eq!(read_all(&mut resp.into_body()).await, b"up");
    let seen = seen.0.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "only the forwarded RPC reached upstream");
    assert_eq!(seen[0].0, "/aiserver.v1.AiService/Ping");
    assert_eq!(seen[0].1, "Bearer tok-a");
    conn.abort();
    relay.handle.abort();
    up_task.abort();
}

async fn h2_draining_answers_in_request_shape() {
    let handler: UpstreamHandler = Arc::new(|_req, _respond, _seen| Box::pin(async move {}));
    let (up, _seen, up_task) = spawn_h2_upstream(handler).await;
    let relay = spawn_relay(&["tok-a"], &up).await;
    relay.draining.store(true, Ordering::Relaxed);
    let (mut client, conn) = h2_client(relay.port).await;
    let (resp, _) = client
        .send_request(rpc(relay.port, "/agent.v1.AgentService/Run", "application/connect+proto"), true)
        .unwrap();
    let resp = resp.await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("retry-after").unwrap(), "1");
    let body = read_all(&mut resp.into_body()).await;
    assert_eq!(
        peek_connect_frame(&body, "gzip"),
        Some(ConnectFramePeek::EndStream { error_code: Some("unavailable".into()) })
    );
    let (resp, _) = client
        .send_request(rpc(relay.port, "/aiserver.v1.DashboardService/GetMe", "application/json"), true)
        .unwrap();
    assert_eq!(resp.await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
    conn.abort();
    relay.handle.abort();
    up_task.abort();
}

async fn h2_no_account_left_is_unauthenticated_when_all_refused() {
    let handler: UpstreamHandler = Arc::new(|_req, mut respond, _seen| {
        Box::pin(async move {
            let resp = Response::builder().status(401).body(()).unwrap();
            let _ = respond.send_response(resp, true);
        })
    });
    let (up, _seen, up_task) = spawn_h2_upstream(handler).await;
    let relay = spawn_relay(&["tok-a", "tok-b"], &up).await;
    let (mut client, conn) = h2_client(relay.port).await;
    let (resp, _) = client
        .send_request(rpc(relay.port, "/agent.v1.AgentService/Run", "application/connect+proto"), true)
        .unwrap();
    let resp = resp.await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = read_all(&mut resp.into_body()).await;
    assert_eq!(
        peek_connect_frame(&body, "gzip"),
        Some(ConnectFramePeek::EndStream { error_code: Some("unauthenticated".into()) })
    );
    assert_eq!(inflight_of(&relay.am, 0) + inflight_of(&relay.am, 1), 0);
    conn.abort();
    relay.handle.abort();
    up_task.abort();
}

fn auth_of(req: &Request<h2::RecvStream>) -> String {
    req.headers().get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
}

fn connect_ok() -> Response<()> {
    Response::builder()
        .status(200)
        .header("content-type", "application/connect+proto")
        .body(())
        .unwrap()
}

async fn wait_inflight_zero(am: &AccountManager, n: usize) {
    wait_until("every account slot to be released", || (0..n).all(|i| inflight_of(am, i) == 0)).await;
}

/// Audit 13: an out-of-usage answer moves on to every account still usable (`tried` +
/// `has_candidate`), not a fixed number of failovers (`rateLimitFailovers` was 1: the third
/// account was never reached).
async fn h2_exhausted_failover_walks_every_account() {
    let handler: UpstreamHandler = Arc::new(|req, mut respond, seen| {
        Box::pin(async move {
            let auth = auth_of(&req);
            let all = read_all(&mut req.into_body()).await;
            let attempt = {
                let mut s = seen.0.lock().unwrap();
                s.push(("run".into(), auth, all));
                s.len()
            };
            let mut send = respond.send_response(connect_ok(), false).unwrap();
            if attempt < 3 {
                let _ = send.send_data(Bytes::from(connect_error_frame("resource_exhausted", "full")), true);
            } else {
                let _ = send.send_data(data_frame(b"third answers"), true);
            }
        })
    });
    let (up, seen, up_task) = spawn_h2_upstream(handler).await;
    let relay = spawn_relay(&["tok-a", "tok-b", "tok-c"], &up).await;
    let (mut client, conn) = h2_client(relay.port).await;
    let (resp_fut, mut send) = client
        .send_request(rpc(relay.port, "/agent.v1.AgentService/Run", "application/connect+proto"), false)
        .unwrap();
    send.send_data(data_frame(b"hello"), true).unwrap();
    let resp = within("the third account's response", resp_fut).await.unwrap();
    let all = read_all(&mut resp.into_body()).await;
    assert!(String::from_utf8_lossy(&all).contains("third answers"), "the third account answered");
    let seen = seen.0.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "one attempt per account");
    let auths: std::collections::HashSet<&str> = seen.iter().map(|s| s.1.as_str()).collect();
    assert_eq!(auths.len(), 3, "each account tried once: {auths:?}");
    assert!(seen.iter().all(|s| s.2 == data_frame(b"hello").to_vec()), "request replayed intact");
    let status = relay.am.get_status(false);
    let parked = (0..3).filter(|&i| !status["accounts"][i]["rateLimitedUntil"].is_null()).count();
    assert_eq!(parked, 2, "the two exhausted accounts are parked");
    wait_inflight_zero(&relay.am, 3).await;
    conn.abort();
    relay.handle.abort();
    up_task.abort();
}

/// Audit 13: every account out of usage — each is tried exactly once, all are parked, and the
/// client gets the clear Connect `resource_exhausted` end frame (no hang, no endless loop).
async fn h2_all_accounts_exhausted_tries_each_once() {
    let handler: UpstreamHandler = Arc::new(|req, mut respond, seen| {
        Box::pin(async move {
            let auth = auth_of(&req);
            seen.0.lock().unwrap().push(("run".into(), auth, Vec::new()));
            let mut send = respond.send_response(connect_ok(), false).unwrap();
            let _ = send.send_data(Bytes::from(connect_error_frame("resource_exhausted", "full")), true);
        })
    });
    let (up, seen, up_task) = spawn_h2_upstream(handler).await;
    let relay = spawn_relay(&["tok-a", "tok-b", "tok-c"], &up).await;
    let (mut client, conn) = h2_client(relay.port).await;
    let (resp_fut, mut send) = client
        .send_request(rpc(relay.port, "/agent.v1.AgentService/Run", "application/connect+proto"), false)
        .unwrap();
    send.send_data(data_frame(b"hello"), true).unwrap();
    let resp = within("the exhausted answer", resp_fut).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = within("the exhausted end frame", read_all(&mut resp.into_body())).await;
    assert_eq!(
        peek_connect_frame(&body, "gzip"),
        Some(ConnectFramePeek::EndStream { error_code: Some("resource_exhausted".into()) })
    );
    let seen = seen.0.lock().unwrap().clone();
    let auths: std::collections::HashSet<&str> = seen.iter().map(|s| s.1.as_str()).collect();
    assert_eq!((seen.len(), auths.len()), (3, 3), "each account exactly once: {seen:?}");
    let status = relay.am.get_status(false);
    for i in 0..3 {
        assert!(!status["accounts"][i]["rateLimitedUntil"].is_null(), "account {i} parked");
    }
    wait_inflight_zero(&relay.am, 3).await;
    conn.abort();
    relay.handle.abort();
    up_task.abort();
}

/// Audit 13: a TLS upstream that accepts TCP but never answers the handshake is given up on after
/// `connect_timeout` per account (both tried), then the client hears `unavailable`.
async fn h2_connect_timeout_fails_over_then_unavailable() {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(Mutex::new(Vec::new()));
    let held = accepted.clone();
    let silent = tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            held.lock().unwrap().push(tcp); // open, silent: the TLS handshake never completes
        }
    });
    // The handshake never completes, so the short deadline is no race. Unapplied, the relay's
    // default (HANG_GUARD per account) would trip `within` first.
    let relay = spawn_relay_with(&["tok-a", "tok-b"], &format!("https://127.0.0.1:{port}"), |c| {
        c.connect_timeout = NEVER_HAPPENS;
    })
    .await;
    let (mut client, conn) = h2_client(relay.port).await;
    let (resp_fut, _send) = client
        .send_request(rpc(relay.port, "/agent.v1.AgentService/Run", "application/connect+proto"), true)
        .unwrap();
    let resp = within("the connect timeout", resp_fut).await.unwrap();
    let body = read_all(&mut resp.into_body()).await;
    assert_eq!(
        peek_connect_frame(&body, "gzip"),
        Some(ConnectFramePeek::EndStream { error_code: Some("unavailable".into()) })
    );
    assert_eq!(accepted.lock().unwrap().len(), 2, "each account got its own connect attempt");
    wait_inflight_zero(&relay.am, 2).await;
    conn.abort();
    relay.handle.abort();
    silent.abort();
}

/// Audit 13: an upstream that opens the stream but never sends response headers is given up on
/// after `response_timeout` per account (both tried), then `unavailable`.
async fn h2_response_timeout_fails_over_then_unavailable() {
    let handler: UpstreamHandler = Arc::new(|req, respond, seen| {
        Box::pin(async move {
            seen.0.lock().unwrap().push(("run".into(), auth_of(&req), Vec::new()));
            std::future::pending::<()>().await; // headers never come
            drop(respond);
        })
    });
    let (up, seen, up_task) = spawn_h2_upstream(handler).await;
    // Headers never come, so the short deadline is no race; unapplied, `within` trips first.
    let relay = spawn_relay_with(&["tok-a", "tok-b"], &up, |c| {
        c.response_timeout = NEVER_HAPPENS;
    })
    .await;
    let (mut client, conn) = h2_client(relay.port).await;
    let (resp_fut, _send) = client
        .send_request(rpc(relay.port, "/agent.v1.AgentService/Run", "application/connect+proto"), true)
        .unwrap();
    let resp = within("the response timeout", resp_fut).await.unwrap();
    let body = read_all(&mut resp.into_body()).await;
    assert_eq!(
        peek_connect_frame(&body, "gzip"),
        Some(ConnectFramePeek::EndStream { error_code: Some("unavailable".into()) })
    );
    let seen = seen.0.lock().unwrap().clone();
    let auths: std::collections::HashSet<&str> = seen.iter().map(|s| s.1.as_str()).collect();
    assert_eq!((seen.len(), auths.len()), (2, 2), "both accounts tried: {seen:?}");
    wait_inflight_zero(&relay.am, 2).await;
    conn.abort();
    relay.handle.abort();
    up_task.abort();
}

/// Audit 13: stream idle. Attempt 1 goes quiet before its first frame (a lost upstream: fail
/// over); attempt 2 sends a frame and then goes quiet mid-stream (the client stream is reset and
/// the account slot freed instead of hanging forever).
async fn h2_stream_idle_fails_over_then_resets() {
    let handler: UpstreamHandler = Arc::new(|req, mut respond, seen| {
        Box::pin(async move {
            let attempt = {
                let mut s = seen.0.lock().unwrap();
                s.push(("run".into(), auth_of(&req), Vec::new()));
                s.len()
            };
            let mut send = respond.send_response(connect_ok(), false).unwrap();
            if attempt > 1 {
                let _ = send.send_data(data_frame(b"first"), false);
            }
            std::future::pending::<()>().await; // then silence
            drop(send);
        })
    });
    let (up, seen, up_task) = spawn_h2_upstream(handler).await;
    // The silence never ends, so the short idle deadline is no race; unapplied, `within` trips.
    let relay = spawn_relay_with(&["tok-a", "tok-b"], &up, |c| {
        c.stream_idle_timeout = NEVER_HAPPENS;
    })
    .await;
    let (mut client, conn) = h2_client(relay.port).await;
    let (resp_fut, _send) = client
        .send_request(rpc(relay.port, "/agent.v1.AgentService/Run", "application/connect+proto"), true)
        .unwrap();
    let resp = within("the second attempt's response", resp_fut).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body();
    let first = within("the second attempt's first frame", body.data()).await.unwrap().unwrap();
    let _ = body.flow_control().release_capacity(first.len());
    assert!(String::from_utf8_lossy(&first).contains("first"));
    let next = within("the idle reset", body.data()).await;
    assert!(matches!(next, Some(Err(_))), "quiet stream reset, got {next:?}");
    assert_eq!(seen.0.lock().unwrap().len(), 2, "quiet before the first frame failed over");
    wait_inflight_zero(&relay.am, 2).await;
    conn.abort();
    relay.handle.abort();
    up_task.abort();
}

/// A client that stops reading (a suspended process whose connection stays open) gives the account
/// slot back after the idle timeout instead of holding it for as long as it is stopped.
async fn h2_client_that_stops_reading_releases_the_slot() {
    let handler: UpstreamHandler = Arc::new(|_req, mut respond, _seen| {
        Box::pin(async move {
            let mut send = respond.send_response(connect_ok(), false).unwrap();
            // Far more than the client's flow-control window; queued by h2 until it is taken.
            for _ in 0..64 {
                let _ = send.send_data(data_frame(&[b'x'; 16 * 1024]), false);
            }
            let _ = std::future::poll_fn(|cx| send.poll_reset(cx)).await;
        })
    });
    let (up, _seen, up_task) = spawn_h2_upstream(handler).await;
    let relay = spawn_relay_with(&["tok-a"], &up, |c| c.stream_idle_timeout = Duration::from_millis(300)).await;
    let (mut client, conn) = h2_client(relay.port).await;
    let (resp_fut, mut send) = client
        .send_request(rpc(relay.port, "/agent.v1.AgentService/Run", "application/connect+proto"), false)
        .unwrap();
    send.send_data(data_frame(b"go"), true).unwrap();
    let resp = within("the response head", resp_fut).await.unwrap();
    let mut body = resp.into_body(); // never read, never released: the window stays full
    wait_inflight_zero(&relay.am, 1).await;
    // What did arrive ends in a reset, not in a clean end of stream.
    let mut last = None;
    while let Some(next) = within("the rest of the cut stream", body.data()).await {
        last = Some(next.is_err());
        if last == Some(true) {
            break;
        }
    }
    assert_eq!(last, Some(true), "the cut stream must not look complete");
    conn.abort();
    relay.handle.abort();
    up_task.abort();
}

/// Every account busy is not "out of usage": the client is told to retry shortly.
async fn h2_busy_pool_is_unavailable_not_exhausted() {
    let handler: UpstreamHandler = Arc::new(|_req, _respond, _seen| Box::pin(async {}));
    let (up, seen, up_task) = spawn_h2_upstream(handler).await;
    let relay = spawn_relay(&["tok-a"], &up).await;
    while relay.am.acquire_account(None, 0, None, None, None).await.is_some() {}
    let (mut client, conn) = h2_client(relay.port).await;
    let (resp_fut, _) = client
        .send_request(rpc(relay.port, "/agent.v1.AgentService/Run", "application/connect+proto"), true)
        .unwrap();
    let resp = within("the busy answer", resp_fut).await.unwrap();
    assert_eq!(resp.headers().get("retry-after").unwrap(), "1");
    let body = within("the busy end frame", read_all(&mut resp.into_body())).await;
    assert_eq!(
        peek_connect_frame(&body, "identity"),
        Some(ConnectFramePeek::EndStream { error_code: Some("unavailable".into()) })
    );
    assert!(seen.0.lock().unwrap().is_empty());
    conn.abort();
    relay.handle.abort();
    up_task.abort();
}

/// The idle clock counts both directions: an upstream quiet for longer than the idle timeout while
/// the client keeps sending (a bidirectional run waiting on the client) is not cut off.
async fn h2_client_activity_keeps_idle_stream_alive() {
    const IDLE: Duration = Duration::from_millis(400);
    let (got_tx, mut got_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let handler: UpstreamHandler = Arc::new(move |req, mut respond, _seen| {
        let got_tx = got_tx.clone();
        Box::pin(async move {
            let mut body = req.into_body();
            let mut send = respond.send_response(connect_ok(), false).unwrap();
            let _ = send.send_data(data_frame(b"first"), false);
            // Quiet upstream while the client streams; every chunk it gets is reported to the test.
            let mut got = 0;
            while let Some(Ok(chunk)) = body.data().await {
                let _ = body.flow_control().release_capacity(chunk.len());
                got += chunk.len();
                let _ = got_tx.send(());
            }
            let _ = send.send_data(data_frame(format!("done:{got}").as_bytes()), false);
            let mut trailers = HeaderMap::new();
            trailers.insert("x-test-trailer", HeaderValue::from_static("yes"));
            let _ = send.send_trailers(trailers);
        })
    });
    let (up, _seen, up_task) = spawn_h2_upstream(handler).await;
    let relay = spawn_relay_with(&["tok-a"], &up, |c| {
        c.stream_idle_timeout = IDLE;
    })
    .await;
    let (mut client, conn) = h2_client(relay.port).await;
    let (resp_fut, mut send) = client
        .send_request(rpc(relay.port, "/agent.v1.AgentService/Run", "application/connect+proto"), false)
        .unwrap();
    send.send_data(data_frame(b"start"), false).unwrap();
    let resp = within("the response head", resp_fut).await.unwrap();
    let mut body = resp.into_body();
    let first = within("the first frame", body.data()).await.unwrap().unwrap();
    let _ = body.flow_control().release_capacity(first.len());
    // Upstream silence for 3× the idle timeout while the client keeps streaming: each chunk goes
    // out as soon as the upstream got the previous one (no timer between chunks to fall behind).
    let silence = std::time::Instant::now();
    let mut i = 0;
    while silence.elapsed() < 3 * IDLE {
        within("the upstream to get the previous chunk", got_rx.recv()).await.unwrap();
        send.send_data(data_frame(format!("tick{i}").as_bytes()), false).unwrap();
        i += 1;
    }
    send.send_data(data_frame(b"last"), true).unwrap();
    let rest = within("the end of the stream", read_all(&mut body)).await;
    assert!(String::from_utf8_lossy(&rest).contains("done:"), "stream survived: {rest:?}");
    let trailers = body.trailers().await.unwrap().expect("trailers passed through");
    assert_eq!(trailers.get("x-test-trailer").unwrap(), "yes");
    conn.abort();
    relay.handle.abort();
    up_task.abort();
}

/// Loopback HTTP/1.1 recorder for the usage RPCs (`fetch_cursor_usage` speaks plain HTTP JSON):
/// records each request path and answers `{}`.
async fn spawn_http1_recorder() -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let paths = Arc::new(Mutex::new(Vec::new()));
    let paths2 = paths.clone();
    let handle = tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let paths = paths2.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    let Ok(n) = tcp.read(&mut chunk).await else { return };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                while buf.len() < head_end + len {
                    let Ok(n) = tcp.read(&mut chunk).await else { return };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                if let Some(path) = head.split_whitespace().nth(1) {
                    paths.lock().unwrap().push(path.to_string());
                }
                let _ = tcp
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}")
                    .await;
                let _ = tcp.shutdown().await;
            });
        }
    });
    (format!("http://127.0.0.1:{port}"), paths, handle)
}

/// Audit 13: a stream that completes refreshes its account's Cursor usage (the fast lane the
/// HTTP/1.1 path already had), through the warmup controller.
async fn h2_success_refreshes_cursor_usage() {
    let handler: UpstreamHandler = Arc::new(|_req, mut respond, _seen| {
        Box::pin(async move {
            let mut send = respond.send_response(connect_ok(), false).unwrap();
            let _ = send.send_data(data_frame(b"ok"), true);
        })
    });
    let (up, _seen, up_task) = spawn_h2_upstream(handler).await;
    let (usage_url, usage_paths, usage_task) = spawn_http1_recorder().await;
    let mut cfg = cursor_config(&["tok-a"]);
    cfg.upstream = Some(usage_url);
    cfg.active_warmup = Some(false);
    let relay = spawn_relay_with(&["tok-a"], &up, |c| {
        c.warmup = Some(teamproxy_server::warmup::WarmupController::new(
            c.account_manager.clone(),
            &cfg,
            None,
        ));
    })
    .await;
    assert!(usage_paths.lock().unwrap().is_empty(), "no usage call before a stream");
    let (mut client, conn) = h2_client(relay.port).await;
    let (resp_fut, _send) = client
        .send_request(rpc(relay.port, "/agent.v1.AgentService/Run", "application/connect+proto"), true)
        .unwrap();
    let resp = within("the stream's response", resp_fut).await.unwrap();
    let all = read_all(&mut resp.into_body()).await;
    assert!(String::from_utf8_lossy(&all).contains("ok"));
    wait_until("the usage refresh after the stream", || {
        usage_paths
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == "/aiserver.v1.DashboardService/GetCurrentPeriodUsage")
    })
    .await;
    conn.abort();
    relay.handle.abort();
    up_task.abort();
    usage_task.abort();
}

// ── OpenAI lane (fake cursor-agent = this binary) ─────────────────────────────────────────────

struct LaneFixture {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    lane: Arc<CursorLane>,
    am: AccountManager,
}

fn lane_fixture(tweak: impl FnOnce(&mut CursorLaneOptions), tokens: &[&str]) -> LaneFixture {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("teambuild.openai");
    let mut opts = CursorLaneOptions {
        dir: dir.clone(),
        bin: std::env::current_exe().unwrap(),
        bin_source: CursorBinSource::Config,
        port: 3460,
        timeout: HANG_GUARD, // a run that answers never hits it; the timeout test sets it short

        max_concurrent: 4,
        max_output_bytes: 16 * 1024 * 1024,
        parent_env: Some(vec![
            ("PATH".into(), std::env::var_os("PATH").unwrap_or_default()),
            ("SECRET_TOKEN".into(), "do-not-leak".into()),
            ("CURSOR_CONFIG_DIR".into(), "/elsewhere".into()),
            ("HTTPS_PROXY".into(), "http://proxy.invalid".into()),
            ("LC_ALL".into(), "C".into()),
        ]),
    };
    tweak(&mut opts);
    LaneFixture {
        _tmp: tmp,
        dir,
        lane: CursorLane::new(opts),
        am: AccountManager::from_config(&cursor_config(tokens)),
    }
}

/// The headers of a well-formed completion (`Content-Type: application/json`).
fn json_headers() -> &'static HeaderMap {
    static H: std::sync::OnceLock<HeaderMap> = std::sync::OnceLock::new();
    H.get_or_init(|| {
        let mut h = HeaderMap::new();
        h.insert("content-type", HeaderValue::from_static("application/json"));
        h
    })
}

fn chat_body(scenario: &str, extra: Value) -> Vec<u8> {
    let mut body = json!({
        "model": "composer-2.5",
        "messages": [{ "role": "user", "content": format!("SCENARIO:{scenario} hello") }],
    });
    if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    body.to_string().into_bytes()
}

async fn body_json(resp: Response<http_body_util::Full<Bytes>>) -> (StatusCode, HeaderMap, Value) {
    let (parts, body) = resp.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    let v = serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (parts.status, parts.headers, v)
}

fn records(dir: &Path) -> Vec<Value> {
    let mut out: Vec<(String, Value)> = std::fs::read_dir(dir.join("records"))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let v = serde_json::from_str(&std::fs::read_to_string(e.path()).unwrap_or_default()).unwrap_or(Value::Null);
                    (name, v)
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.into_iter().map(|(_, v)| v).collect()
}

async fn wait_records(dir: &Path, n: usize) -> Vec<Value> {
    let started = |r: &[Value]| r.len() >= n && r.iter().all(|v| !v.is_null());
    wait_until("the fake cursor-agent to start", || started(&records(dir))).await;
    records(dir)
}

/// Gone, or a zombie waiting to be reaped.
fn process_gone(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat.rsplit(')').next().is_some_and(|r| r.trim_start().starts_with('Z')),
        Err(_) => !teamproxy_platform::is_process_alive(pid),
    }
}

async fn assert_process_gone(pid: u32) {
    wait_until(&format!("cursor-agent {pid} to be gone"), || process_gone(pid)).await;
}

async fn openai_completion_runs_isolated_lane() {
    let f = lane_fixture(|_| {}, &["tok-a"]);
    let resp = f
        .lane
        .handle_openai(&Method::POST, "/v1/chat/completions", json_headers(), &chat_body("echo", json!({})), &f.am)
        .await;
    let (status, headers, v) = body_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["object"], "chat.completion");
    assert_eq!(v["model"], "composer-2.5");
    assert_eq!(v["choices"][0]["message"]["content"], "hi from fake");
    assert_eq!(v["choices"][0]["finish_reason"], "stop");
    assert_eq!(v["usage"], json!({ "prompt_tokens": 8, "completion_tokens": 2, "total_tokens": 10, "prompt_tokens_details": { "cached_tokens": 1 } }));
    assert_eq!(headers.get("x-teamcursor-model-ms").unwrap(), "12");
    assert!(headers.get("x-teamcursor-run-ms").is_some());

    let rec = &records(&f.dir)[0];
    let args: Vec<String> = serde_json::from_value(rec["args"].clone()).unwrap();
    for want in ["--disable-codebase-ref", "--disable-indexing", "--disable-auto-update", "--disable-project-configs", "-p", "--output-format", "json", "--mode", "ask", "--trust", "--model", "composer-2.5", "--workspace"] {
        assert!(args.iter().any(|a| a == want), "missing arg {want}: {args:?}");
    }
    let env = &rec["env"];
    let home = f.dir.join("home");
    assert_eq!(env["HOME"], home.to_string_lossy().as_ref());
    assert_eq!(env["CURSOR_CONFIG_DIR"], home.join(".config").join("cursor").to_string_lossy().as_ref());
    assert_eq!(env["CURSOR_API_KEY"], cursor_lane_api_key());
    assert_eq!(env["CURSOR_API_ENDPOINT"], "http://localhost:3460/teamcursor-lane");
    assert_eq!(env["AGENT_CLI_CREDENTIAL_STORE"], "memory");
    assert_eq!(env["LC_ALL"], "C");
    for gone in ["SECRET_TOKEN", "HTTPS_PROXY"] {
        assert!(env.get(gone).is_none(), "{gone} leaked into the lane");
    }
    assert!(rec["input"].as_str().unwrap().contains("Your reply (JSON only):"));
    // The child reports its cwd resolved (`/private/var/...` on macOS, where the temp dir is
    // reached through the `/var` symlink): compare both sides resolved.
    let child_cwd = Path::new(rec["cwd"].as_str().unwrap()).canonicalize().unwrap();
    assert_eq!(child_cwd, f.dir.join("workspace").canonicalize().unwrap());
    let cfg: Value = serde_json::from_str(
        &std::fs::read_to_string(home.join(".config/cursor/cli-config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(cfg["useHttp1ForAgent"], false);
    assert_eq!(
        cfg["permissions"]["deny"],
        json!([
            "Read(**)", "Write(**)", "Shell(**)", "Bash(**)", "Read(/**)", "Write(/**)", "Grep(**)",
            "Glob(**)", "WebFetch(**)", "MCP(**)"
        ])
    );
    assert!(home.join(".cursor/hooks.json").is_file());
    assert_eq!(f.lane.inflight(), 0);
}

async fn openai_stream_maps_to_sse_with_usage() {
    let f = lane_fixture(|_| {}, &["tok-a"]);
    let body = chat_body("echo", json!({ "stream": true, "stream_options": { "include_usage": true } }));
    let resp = f.lane.handle_openai(&Method::POST, "/openai/v1/chat/completions", json_headers(), &body, &f.am).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("content-type").unwrap(), "text/event-stream");
    let text = String::from_utf8(resp.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    let events: Vec<&str> = text.split("\n\n").filter(|e| !e.is_empty()).collect();
    assert_eq!(events.len(), 4, "{text}");
    let first: Value = serde_json::from_str(events[0].strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(first["choices"][0]["delta"]["content"], "hi from fake");
    let usage: Value = serde_json::from_str(events[2].strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(usage["usage"]["total_tokens"], 10);
    assert_eq!(events[3], "data: [DONE]");
}

async fn openai_tool_calls_only_offered() {
    let f = lane_fixture(|_| {}, &["tok-a"]);
    let body = chat_body("tool", json!({ "tools": [{ "type": "function", "function": { "name": "get" } }] }));
    let (status, _, v) = body_json(f.lane.handle_openai(&Method::POST, "/v1/chat/completions", json_headers(), &body, &f.am).await).await;
    assert_eq!(status, StatusCode::OK);
    let msg = &v["choices"][0]["message"];
    assert!(msg["content"].is_null());
    let calls = msg["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 1, "the unoffered call is dropped");
    assert_eq!(calls[0]["function"]["name"], "get");
    assert_eq!(calls[0]["function"]["arguments"], r#"{"q":"x"}"#);
    assert!(calls[0]["id"].as_str().unwrap().starts_with("call_"));
    assert_eq!(v["choices"][0]["finish_reason"], "tool_calls");
}

async fn openai_models_list_and_cache() {
    let f = lane_fixture(|_| {}, &["tok-a"]);
    // Audit L8: a trailing slash is the same route.
    for path in ["/v1/models", "/v1/models/"] {
        let (status, _, v) = body_json(f.lane.handle_openai(&Method::GET, path, &HeaderMap::new(), &[], &f.am).await).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let ids: Vec<&str> = v["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["composer-2.5", "auto", "gpt-5.2"]);
        assert_eq!(v["data"][0]["owned_by"], "cursor");
    }
    assert_eq!(records(&f.dir).len(), 1, "the list is cached");
}

async fn openai_timeout_kills_agent() {
    let f = lane_fixture(|o| o.timeout = Duration::from_millis(800), &["tok-a"]);
    let (status, _, v) = body_json(
        f.lane.handle_openai(&Method::POST, "/v1/chat/completions", json_headers(), &chat_body("sleep", json!({})), &f.am).await,
    )
    .await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{v}");
    assert_eq!(v["error"]["type"], "timeout_error");
    let pid = records(&f.dir)[0]["pid"].as_u64().unwrap() as u32;
    assert_process_gone(pid).await;
    assert_eq!(f.lane.inflight(), 0);
}

async fn openai_output_cap_kills_agent() {
    let f = lane_fixture(|o| o.max_output_bytes = 128 * 1024, &["tok-a"]);
    let (status, _, v) = body_json(
        f.lane.handle_openai(&Method::POST, "/v1/chat/completions", json_headers(), &chat_body("flood", json!({})), &f.am).await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("16 MiB"));
    let pid = records(&f.dir)[0]["pid"].as_u64().unwrap() as u32;
    assert_process_gone(pid).await;
}

async fn openai_client_hangup_kills_agent() {
    let f = lane_fixture(|_| {}, &["tok-a"]);
    let body = chat_body("sleep", json!({}));
    let mut fut = Box::pin(f.lane.handle_openai(&Method::POST, "/v1/chat/completions", json_headers(), &body, &f.am));
    // Poll the request until the fake has started, then hang up (drop the handler future).
    let rec = tokio::select! {
        _ = &mut fut => panic!("sleep scenario answered"),
        r = wait_records(&f.dir, 1) => r,
    };
    assert_eq!(f.lane.inflight(), 1);
    drop(fut);
    let pid = rec[0]["pid"].as_u64().unwrap() as u32;
    assert_process_gone(pid).await;
    assert_eq!(f.lane.inflight(), 0, "slot freed on hang-up");
}

async fn openai_missing_binary_is_503() {
    let f = lane_fixture(|o| o.bin = PathBuf::from("/nonexistent/cursor-agent-for-test"), &["tok-a"]);
    let (status, _, v) = body_json(
        f.lane.handle_openai(&Method::POST, "/v1/chat/completions", json_headers(), &chat_body("echo", json!({})), &f.am).await,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(v["error"]["type"], "cursor_cli_not_found");
    assert!(v["error"]["message"].as_str().unwrap().contains("cursorOpenAI.bin"));
}

async fn openai_concurrency_cap_is_429() {
    let f = lane_fixture(|o| o.max_concurrent = 1, &["tok-a"]);
    let slow_body = chat_body("sleep", json!({}));
    let slow = f.lane.handle_openai(&Method::POST, "/v1/chat/completions", json_headers(), &slow_body, &f.am);
    tokio::pin!(slow);
    tokio::select! {
        _ = &mut slow => panic!("sleep scenario answered"),
        _ = wait_records(&f.dir, 1) => {}
    }
    let (status, headers, v) = body_json(
        f.lane.handle_openai(&Method::POST, "/v1/chat/completions", json_headers(), &chat_body("echo", json!({})), &f.am).await,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert_eq!(headers.get("retry-after").unwrap(), "5");
    f.lane.kill_live_agents();
    let (status, _, _) = body_json(slow.await).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "shutdown stops the run");
}

async fn openai_agent_errors_map_to_openai_errors() {
    let f = lane_fixture(|_| {}, &["tok-a"]);
    let (status, headers, v) = body_json(
        f.lane.handle_openai(&Method::POST, "/v1/chat/completions", json_headers(), &chat_body("iserror", json!({})), &f.am).await,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert_eq!(headers.get("retry-after").unwrap(), "9");
    assert_eq!(v["error"]["message"], "TeamBuild: You hit your usage limit. Retry in 9s.");
    let (status, _, v) = body_json(
        f.lane.handle_openai(&Method::POST, "/v1/chat/completions", json_headers(), &chat_body("crash", json!({})), &f.am).await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(v["error"]["type"], "upstream_error");
    assert_eq!(v["error"]["message"], "TeamBuild: boom: something broke");
    assert!(v["error"]["code"].is_null());
}

async fn openai_pool_problem_answers_before_spawn() {
    let f = lane_fixture(|_| {}, &[]);
    let (status, _, v) = body_json(
        f.lane.handle_openai(&Method::POST, "/v1/chat/completions", json_headers(), &chat_body("echo", json!({})), &f.am).await,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"]["type"], "authentication_error");
    let f2 = lane_fixture(|_| {}, &["tok-a"]);
    let id = f2.am.list_all_accounts()[0].id;
    f2.am.mark_rate_limited(id, 120);
    let (status, headers, v) = body_json(
        f2.lane.handle_openai(&Method::POST, "/v1/chat/completions", json_headers(), &chat_body("echo", json!({})), &f2.am).await,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v["error"]["type"], "insufficient_quota");
    let retry: u64 = headers.get("retry-after").unwrap().to_str().unwrap().parse().unwrap();
    assert!((100..=120).contains(&retry));
    assert!(records(&f.dir).is_empty() && records(&f2.dir).is_empty(), "no run started");
}

async fn openai_bad_requests() {
    let f = lane_fixture(|_| {}, &["tok-a"]);
    let cases: [(&[u8], &str); 3] = [
        (b"not json", "The body is not JSON."),
        (br#"{"messages":[]}"#, "messages is required."),
        (br#"{"model":"bad model!","messages":[{"role":"user","content":"x"}]}"#, "Unknown model: bad model!"),
    ];
    for (body, msg) in cases {
        let (status, _, v) = body_json(f.lane.handle_openai(&Method::POST, "/v1/chat/completions", json_headers(), body, &f.am).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"]["message"], msg);
    }
    let (status, _, _) = body_json(f.lane.handle_openai(&Method::DELETE, "/v1/models", json_headers(), &[], &f.am).await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(records(&f.dir).is_empty());
}

/// Audit 3: a completion must be `Content-Type: application/json` (parameters and letter case
/// free); anything else — the CORS-simple `text/plain` a cross-site page can send, or no type —
/// is 415 before any cursor-agent starts.
async fn openai_completion_requires_json_content_type() {
    let f = lane_fixture(|_| {}, &["tok-a"]);
    let body = chat_body("echo", json!({}));
    for ct in [Some("text/plain"), Some("application/x-www-form-urlencoded"), Some("application/jsonx"), None] {
        let mut h = HeaderMap::new();
        if let Some(ct) = ct {
            h.insert("content-type", HeaderValue::from_static(ct));
        }
        let (status, _, v) =
            body_json(f.lane.handle_openai(&Method::POST, "/v1/chat/completions", &h, &body, &f.am).await).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{ct:?}: {v}");
        assert_eq!(v["error"]["type"], "invalid_request_error");
    }
    assert!(records(&f.dir).is_empty(), "no run started for a refused type");
    let mut h = HeaderMap::new();
    h.insert("content-type", HeaderValue::from_static("Application/JSON; charset=utf-8"));
    let (status, _, v) =
        body_json(f.lane.handle_openai(&Method::POST, "/v1/chat/completions", &h, &body, &f.am).await).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["choices"][0]["message"]["content"], "hi from fake");
    // `GET /v1/models` carries no body: no type needed.
    let (status, _, _) =
        body_json(f.lane.handle_openai(&Method::GET, "/v1/models", &HeaderMap::new(), &[], &f.am).await).await;
    assert_eq!(status, StatusCode::OK);
}

/// Audit M4 ④: the OpenAI lane's success path through the real proxy (HTTP/1.1
/// `POST /v1/chat/completions` → `CursorLane` → fake cursor-agent → OpenAI JSON). The lane fence,
/// key exchange and prefix stripping over HTTP/1.1 are covered in proxy_integration.
async fn proxy_http1_openai_completion_reaches_fake_agent() {
    let tmp = tempfile::tempdir().unwrap();
    let lane_dir = tmp.path().join("teambuild.openai");
    let mut cfg = cursor_config(&["tok-a"]);
    cfg.proxy.port = 0;
    cfg.proxy.host = Some("127.0.0.1".to_string());
    cfg.active_warmup = Some(false);
    cfg.shared_byok_config = Some(tmp.path().join("teamproxy-byok.json").to_string_lossy().into_owned());
    // Unreachable upstreams: this path must not leave the machine.
    let nowhere = format!("http://127.0.0.1:{}", closed_port());
    cfg.upstream = Some(nowhere.clone());
    cfg.cursor_agent_upstream = Some(nowhere);
    cfg.extra.insert(
        "cursorOpenAI".to_string(),
        json!({
            "bin": std::env::current_exe().unwrap().to_string_lossy(),
            "dir": lane_dir.to_string_lossy(),
            "timeoutMs": HANG_GUARD.as_millis() as u64,
        }),
    );
    let proxy = teamproxy_server::start_proxy_server(cfg, None, false).await.unwrap();
    let client = teamproxy_core::tls::build_http_client(Some(HANG_GUARD), false).unwrap();
    let resp = client
        .post(format!("{}/v1/chat/completions", proxy.base_url()))
        .header("content-type", "application/json")
        .body(chat_body("echo", json!({})))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let v: Value = resp.json().await.unwrap();
    assert_eq!(status.as_u16(), 200, "{v}");
    assert_eq!(v["object"], "chat.completion");
    assert_eq!(v["choices"][0]["message"]["content"], "hi from fake");
    let rec = &records(&lane_dir)[0];
    assert_eq!(
        rec["env"]["CURSOR_API_ENDPOINT"],
        format!("http://localhost:{}/teamcursor-lane", proxy.port)
    );
    assert_eq!(rec["env"]["CURSOR_API_KEY"], cursor_lane_api_key());
    proxy.shutdown(Duration::from_secs(2)).await;
}

async fn lane_options_from_config() {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Cursor);
    cfg.extra.insert(
        "cursorOpenAI".to_string(),
        json!({ "bin": "/opt/x/cursor-agent", "timeoutMs": 5000, "maxConcurrent": 0 }),
    );
    let o = CursorLaneOptions::from_config(&cfg, Some(Path::new("/cfg/teambuild.json")), 3460).unwrap();
    assert_eq!(o.dir, PathBuf::from("/cfg/teambuild.openai"));
    assert_eq!(o.bin, PathBuf::from("/opt/x/cursor-agent"));
    assert_eq!(o.bin_source, CursorBinSource::Config);
    assert_eq!(o.timeout, Duration::from_millis(5000));
    assert_eq!(o.max_concurrent, 1);
    // Audit 16: a zero (or negative) deadline would kill every run at once — it means the default.
    for bad in [json!(0), json!(-5), json!(0.0)] {
        cfg.extra.insert("cursorOpenAI".to_string(), json!({ "timeoutMs": bad }));
        let o = CursorLaneOptions::from_config(&cfg, None, 3460).unwrap();
        assert_eq!(
            o.timeout,
            Duration::from_millis(teamproxy_server::cursor_lane::CURSOR_OPENAI_DEFAULT_TIMEOUT_MS),
            "timeoutMs {bad}"
        );
    }
    cfg.extra.insert("cursorOpenAI".to_string(), json!({ "enabled": false }));
    assert!(CursorLaneOptions::from_config(&cfg, None, 3460).is_none());
    let codex = TeamProxyConfig::create_default(PoolKind::Codex);
    assert!(CursorLaneOptions::from_config(&codex, None, 3457).is_none());
}
