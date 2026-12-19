//! Pure-Rust built-in OpenAI Secure MCP Tunnel client (`docs/protocol.md` wire contract).
//!
//! Eliminates the external `tunnel-client` Go binary dependency completely: long-polls
//! `GET /v1/tunnels/{tunnel_id}/poll`, dispatches `jsonrpc` commands directly to the in-memory
//! [`DotMcpServer`], and uploads responses via `POST /v1/tunnels/{tunnel_id}/response` using
//! `reqwest` + `rustls` (`rustls-rustcrypto`, zero OpenSSL / C dependencies).

use anyhow::{anyhow, Result};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tracing::{info, warn};

use super::mcp::DotMcpServer;
use crate::config::{now_ms, redact_log_line};
use crate::tls::build_http_client;

const CLIENT_NAME: &str = "teamproxy-rust-tunnel";
const WIRE_PROTOCOL_VERSION: &str = "2026-08-25";
const CAPABILITIES_HEADER_VAL: &str = "wrong-cluster-v1";
const MCP_SERVER_INFO_JSON: &str =
    r#"{"version":1,"channels":[{"name":"main","proc_affinity":true}]}"#;
const SHARD_TOKEN_HEADER: &str = "X-Tunnel-Shard-Token";
const POLL_TIMEOUT_MS: u64 = 15_000;
const POLL_HTTP_TIMEOUT: Duration = Duration::from_secs(35);
const RESPONSE_HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const ERROR_RETRY_BACKOFF: Duration = Duration::from_secs(3);
const AUTH_ERROR_BACKOFF: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedTunnelConfig {
    pub control_plane_url: String,
    pub tunnel_id: String,
    pub api_key: String,
    pub organization_id: Option<String>,
    pub dot_dir: PathBuf,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EmbeddedTunnelStatus {
    pub running: bool,
    pub connected: bool,
    pub last_poll_at_ms: Option<i64>,
    pub handled_commands: u64,
    pub last_error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PollEnvelope {
    #[serde(default)]
    commands: Vec<PolledCommand>,
}

#[derive(Debug, Deserialize)]
struct PolledCommand {
    request_id: String,
    #[serde(default)]
    shard_token: Option<String>,
    command_type: String,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    response_timeout: Option<Value>,
    #[serde(default)]
    headers: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    jsonrpc: Option<Value>,
}

/// Parse `response_timeout` per OpenAI `docs/protocol.md`:
/// `ResponseTimeout = 1*DIGIT ("ns" / "us" / "ms" / "s" / "m" / "h")`.
///
/// Missing, `null`, malformed, wrong-type, or overflowing values fail open (`None` = legacy
/// no-deadline behavior). Valid zero (`"0s"`) returns `Some(Duration::ZERO)`.
pub fn parse_response_timeout(raw: Option<&Value>) -> Option<Duration> {
    let s = raw?.as_str()?;
    if s.is_empty() {
        return None;
    }
    let digit_len = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len == 0 || digit_len == s.len() {
        return None;
    }
    let num: u64 = s[..digit_len].parse().ok()?;
    let unit = &s[digit_len..];
    match unit {
        "ns" => Some(Duration::from_nanos(num)),
        "us" => num
            .checked_mul(1_000)
            .map(Duration::from_nanos)
            .or_else(|| Some(Duration::from_micros(num))),
        "ms" => Some(Duration::from_millis(num)),
        "s" => Some(Duration::from_secs(num)),
        "m" => num.checked_mul(60).map(Duration::from_secs),
        "h" => num.checked_mul(3_600).map(Duration::from_secs),
        _ => None,
    }
}

fn extract_single_shard_token(headers: &HeaderMap) -> Option<String> {
    let mut vals = headers.get_all(SHARD_TOKEN_HEADER).iter();
    let first = vals.next()?;
    if vals.next().is_some() {
        // Repeated header leaves cached hint unchanged per `docs/protocol.md`.
        return None;
    }
    let s = first.to_str().ok()?.trim();
    if s.is_empty() || s.len() > 2048 || s.chars().any(char::is_control) {
        return None;
    }
    Some(s.to_string())
}

fn build_common_headers(cfg: &EmbeddedTunnelConfig) -> Result<HeaderMap> {
    let mut h = HeaderMap::new();
    h.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {}", cfg.api_key))
            .map_err(|_| anyhow!("유효하지 않은 런타임 API 키 헤더 형식"))?,
    );
    if let Some(ref org) = cfg.organization_id {
        if !org.trim().is_empty() {
            h.insert(
                "OpenAI-Organization",
                HeaderValue::from_str(org.trim())
                    .map_err(|_| anyhow!("유효하지 않은 Organization ID 헤더 형식"))?,
            );
        }
    }
    h.insert(
        "X-Tunnel-Client-Name",
        HeaderValue::from_static(CLIENT_NAME),
    );
    h.insert(
        "X-Tunnel-Client-Version",
        HeaderValue::from_static(env!("CARGO_PKG_VERSION")),
    );
    h.insert(
        "X-Tunnel-Client-Capabilities",
        HeaderValue::from_static(CAPABILITIES_HEADER_VAL),
    );
    h.insert(
        "X-Tunnel-Client-Wire-Protocol-Version",
        HeaderValue::from_static(WIRE_PROTOCOL_VERSION),
    );
    h.insert(
        "X-Tunnel-MCP-Server-Info",
        HeaderValue::from_static(MCP_SERVER_INFO_JSON),
    );
    Ok(h)
}

fn enrich_jsonrpc_subject_from_headers(
    mut rpc: Value,
    headers: &BTreeMap<String, Vec<String>>,
) -> Value {
    let header_subject = headers
        .iter()
        .find(|(k, _)| {
            matches!(
                k.to_ascii_lowercase().as_str(),
                "openai-subject" | "x-openai-subject"
            )
        })
        .and_then(|(_, vals)| vals.first())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());

    let Some(subj) = header_subject else {
        return rpc;
    };

    if let Some(obj) = rpc.as_object_mut() {
        let params = obj
            .entry("params".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(p_obj) = params.as_object_mut() {
            let meta = p_obj
                .entry("_meta".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(m_obj) = meta.as_object_mut() {
                m_obj
                    .entry("openai/subject".to_string())
                    .or_insert_with(|| Value::String(subj.to_string()));
            }
        }
    }
    rpc
}

async fn sleep_or_stop(dur: Duration, stop_rx: &mut watch::Receiver<bool>) -> bool {
    if *stop_rx.borrow() {
        return true;
    }
    tokio::select! {
        _ = stop_rx.changed() => true,
        _ = tokio::time::sleep(dur) => *stop_rx.borrow(),
    }
}

/// Run the pure-Rust Secure MCP Tunnel long-poll loop until `stop_rx` signals `true`.
pub async fn run_embedded_tunnel(
    cfg: EmbeddedTunnelConfig,
    status: Arc<Mutex<EmbeddedTunnelStatus>>,
    mut stop_rx: watch::Receiver<bool>,
) {
    {
        let mut st = status.lock().unwrap();
        st.running = true;
        st.connected = false;
        st.last_error = None;
    }

    let common_headers = match build_common_headers(&cfg) {
        Ok(h) => h,
        Err(e) => {
            let mut st = status.lock().unwrap();
            st.running = false;
            st.last_error = Some(redact_log_line(&e.to_string()));
            return;
        }
    };

    let poll_client = match build_http_client(Some(POLL_HTTP_TIMEOUT), false) {
        Ok(c) => c,
        Err(e) => {
            let mut st = status.lock().unwrap();
            st.running = false;
            st.last_error = Some(format!("내장 터널 TLS 클라이언트 초기화 실패: {e}"));
            return;
        }
    };
    let resp_client =
        build_http_client(Some(RESPONSE_HTTP_TIMEOUT), false).unwrap_or_else(|_| poll_client.clone());

    let mcp = Arc::new(DotMcpServer::new(cfg.dot_dir.clone()));
    let base = cfg.control_plane_url.trim_end_matches('/').to_string();
    let meta_url = format!("{base}/v1/tunnels/{}", cfg.tunnel_id);
    let poll_url = format!(
        "{base}/v1/tunnels/{}/poll?limit=25&timeout_ms={POLL_TIMEOUT_MS}",
        cfg.tunnel_id
    );
    let response_url = format!("{base}/v1/tunnels/{}/response", cfg.tunnel_id);

    // Optional startup diagnostic metadata check (`GET /v1/tunnels/{tunnel_id}`).
    if let Ok(meta_resp) = poll_client
        .get(&meta_url)
        .headers(common_headers.clone())
        .send()
        .await
    {
        let code = meta_resp.status();
        if code == reqwest::StatusCode::UNAUTHORIZED || code == reqwest::StatusCode::FORBIDDEN {
            let msg = format!(
                "터널 인증 실패 (HTTP {}): Tunnel ID와 런타임 API 키(Tunnels Read + Use) 권한을 확인하세요.",
                code.as_u16()
            );
            warn!("[Codex Dot Tunnel] {msg}");
            status.lock().unwrap().last_error = Some(msg);
        } else if code.is_success() {
            info!(
                "[Codex Dot Tunnel] Embedded Rust tunnel connected (tunnel={})",
                cfg.tunnel_id
            );
            status.lock().unwrap().connected = true;
        }
    }

    let mut shard_hint: Option<String> = None;

    while !*stop_rx.borrow() {
        let mut req = poll_client.get(&poll_url).headers(common_headers.clone());
        if let Some(ref hint) = shard_hint {
            if let Ok(hv) = HeaderValue::from_str(hint) {
                req = req.header(SHARD_TOKEN_HEADER, hv);
            }
        }

        let poll_res = tokio::select! {
            _ = stop_rx.changed() => break,
            res = req.send() => res,
        };

        let resp = match poll_res {
            Ok(r) => r,
            Err(e) => {
                let msg = redact_log_line(&format!("터널 폴링 연결 오류: {e}"));
                {
                    let mut st = status.lock().unwrap();
                    st.connected = false;
                    st.last_error = Some(msg);
                }
                if sleep_or_stop(ERROR_RETRY_BACKOFF, &mut stop_rx).await {
                    break;
                }
                continue;
            }
        };

        // Monotonic receipt timestamp anchored immediately when headers arrive (`docs/protocol.md`).
        let received_at = Instant::now();
        let http_code = resp.status();
        let resp_headers = resp.headers().clone();

        if http_code == reqwest::StatusCode::NO_CONTENT {
            if let Some(fresh) = extract_single_shard_token(&resp_headers) {
                shard_hint = Some(fresh);
            }
            let mut st = status.lock().unwrap();
            st.connected = true;
            st.last_poll_at_ms = Some(now_ms());
            st.last_error = None;
            continue;
        }

        if http_code == reqwest::StatusCode::CONFLICT {
            // `409 wrong_cluster` routing correction: adopt new shard hint or reset to tokenless bootstrap.
            shard_hint = extract_single_shard_token(&resp_headers);
            if sleep_or_stop(Duration::from_millis(400), &mut stop_rx).await {
                break;
            }
            continue;
        }

        if http_code == reqwest::StatusCode::UNAUTHORIZED
            || http_code == reqwest::StatusCode::FORBIDDEN
        {
            let msg = format!(
                "터널 폴링 인증 거부 (HTTP {}): 런타임 API 키 권한(Tunnels Read + Use)과 Tunnel ID를 확인하세요.",
                http_code.as_u16()
            );
            {
                let mut st = status.lock().unwrap();
                st.connected = false;
                st.last_error = Some(msg);
            }
            if sleep_or_stop(AUTH_ERROR_BACKOFF, &mut stop_rx).await {
                break;
            }
            continue;
        }

        if !http_code.is_success() {
            let body_preview = resp.text().await.unwrap_or_default();
            let msg = redact_log_line(&format!(
                "터널 폴링 HTTP {}: {}",
                http_code.as_u16(),
                body_preview.chars().take(160).collect::<String>()
            ));
            {
                let mut st = status.lock().unwrap();
                st.connected = false;
                st.last_error = Some(msg);
            }
            if sleep_or_stop(ERROR_RETRY_BACKOFF, &mut stop_rx).await {
                break;
            }
            continue;
        }

        let envelope: PollEnvelope = match resp.json().await {
            Ok(env) => env,
            Err(e) => {
                status.lock().unwrap().last_error =
                    Some(redact_log_line(&format!("터널 폴링 JSON 파싱 오류: {e}")));
                if sleep_or_stop(ERROR_RETRY_BACKOFF, &mut stop_rx).await {
                    break;
                }
                continue;
            }
        };

        if let Some(fresh) = extract_single_shard_token(&resp_headers) {
            shard_hint = Some(fresh);
        }
        {
            let mut st = status.lock().unwrap();
            st.connected = true;
            st.last_poll_at_ms = Some(now_ms());
            st.last_error = None;
        }

        for cmd in envelope.commands {
            let deadline =
                parse_response_timeout(cmd.response_timeout.as_ref()).map(|d| received_at + d);
            if deadline.is_some_and(|dl| Instant::now() >= dl) {
                continue;
            }

            let channel = cmd.channel.unwrap_or_else(|| "main".to_string());
            let response_payload = match cmd.command_type.as_str() {
                "jsonrpc" => {
                    let Some(raw_rpc) = cmd.jsonrpc else {
                        continue;
                    };
                    let rpc = enrich_jsonrpc_subject_from_headers(raw_rpc, &cmd.headers);
                    let mcp_out = if let Some(dl) = deadline {
                        let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                            continue;
                        };
                        match tokio::time::timeout(rem, mcp.handle_value(&rpc)).await {
                            Ok(v) => v,
                            Err(_) => continue,
                        }
                    } else {
                        mcp.handle_value(&rpc).await
                    };

                    match mcp_out {
                        Some(resp_json) => json!({
                            "request_id": cmd.request_id,
                            "channel": channel,
                            "resp_json": resp_json,
                            "resp_headers": { "Content-Type": ["application/json"] },
                            "resp_code": 200,
                            "resp_type": "jsonrpc_response",
                        }),
                        None => json!({
                            "request_id": cmd.request_id,
                            "channel": channel,
                            "resp_code": 202,
                            "resp_type": "jsonrpc_response",
                        }),
                    }
                }
                "session_termination" => json!({
                    "request_id": cmd.request_id,
                    "channel": channel,
                    "resp_code": 204,
                    "resp_type": "session_termination_response",
                }),
                other => {
                    warn!(
                        "[Codex Dot Tunnel] Unsupported command_type={other} (request_id={}), skipping",
                        cmd.request_id
                    );
                    continue;
                }
            };

            if deadline.is_some_and(|dl| Instant::now() >= dl) {
                continue;
            }

            let mut post_req = resp_client
                .post(&response_url)
                .headers(common_headers.clone())
                .header(CONTENT_TYPE, "application/json");
            if let Some(ref cmd_token) = cmd.shard_token {
                if let Ok(hv) = HeaderValue::from_str(cmd_token) {
                    post_req = post_req.header(SHARD_TOKEN_HEADER, hv);
                }
            }
            let post_fut = post_req.json(&response_payload).send();
            let post_res = if let Some(dl) = deadline {
                let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                    continue;
                };
                match tokio::time::timeout(rem, post_fut).await {
                    Ok(r) => r,
                    Err(_) => continue,
                }
            } else {
                post_fut.await
            };

            if let Ok(up_resp) = post_res {
                if up_resp.status() == reqwest::StatusCode::OK {
                    if let Some(fresh) = extract_single_shard_token(up_resp.headers()) {
                        shard_hint = Some(fresh);
                    }
                }
                status.lock().unwrap().handled_commands += 1;
            }
        }
    }

    let mut st = status.lock().unwrap();
    st.running = false;
    st.connected = false;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use teamproxy_testkit::within;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    #[test]
    fn parse_response_timeout_matches_openai_protocol_spec() {
        assert_eq!(
            parse_response_timeout(Some(&json!("30s"))),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            parse_response_timeout(Some(&json!("4500ms"))),
            Some(Duration::from_millis(4500))
        );
        assert_eq!(
            parse_response_timeout(Some(&json!("0s"))),
            Some(Duration::ZERO)
        );
        assert_eq!(parse_response_timeout(None), None);
        assert_eq!(parse_response_timeout(Some(&Value::Null)), None);
        assert_eq!(parse_response_timeout(Some(&json!(30))), None);
        assert_eq!(parse_response_timeout(Some(&json!("4.5s"))), None);
        assert_eq!(parse_response_timeout(Some(&json!(" 1s"))), None);
        assert_eq!(parse_response_timeout(Some(&json!("1m30s"))), None);
        assert_eq!(parse_response_timeout(Some(&json!("30d"))), None);
        assert_eq!(
            parse_response_timeout(Some(&json!("999999999999999999999999h"))),
            None
        );
    }

    #[tokio::test]
    async fn embedded_rust_tunnel_polls_executes_in_memory_mcp_and_posts_response() {
        let tmp = tempfile::tempdir().unwrap();
        let dot_dir = tmp.path().join("codex-dot");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (uploaded_tx, mut uploaded_rx) = mpsc::unbounded_channel::<(String, Value)>();
        let (srv_shut_tx, mut srv_shut_rx) = watch::channel(false);
        let poll_count = Arc::new(AtomicUsize::new(0));
        let poll_count_srv = poll_count.clone();

        let srv = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = srv_shut_rx.changed() => break,
                    acc = listener.accept() => {
                        let Ok((mut sock, _)) = acc else { break };
                        let uploaded_tx = uploaded_tx.clone();
                        let poll_count_srv = poll_count_srv.clone();
                        tokio::spawn(async move {
                            let mut buf = vec![0u8; 16384];
                            let n = sock.read(&mut buf).await.unwrap_or(0);
                            let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                            let first_line = raw.lines().next().unwrap_or("");
                            if first_line.starts_with("GET /v1/tunnels/tunnel_rust_01 ") {
                                let body = r#"{"id":"tunnel_rust_01","name":"TeamProxy"}"#;
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                );
                                let _ = sock.write_all(resp.as_bytes()).await;
                            } else if first_line.starts_with("GET /v1/tunnels/tunnel_rust_01/poll") {
                                let turn = poll_count_srv.fetch_add(1, Ordering::SeqCst);
                                if turn == 0 {
                                    let payload = json!({
                                        "commands": [{
                                            "request_id": "req_canary_1",
                                            "shard_token": "shard_tok_abc",
                                            "command_type": "jsonrpc",
                                            "channel": "main",
                                            "response_timeout": "30s",
                                            "jsonrpc": {
                                                "jsonrpc": "2.0",
                                                "id": "rpc_1",
                                                "method": "tools/call",
                                                "params": {
                                                    "name": "dot_canary_ping",
                                                    "arguments": { "nonce": "0123456789abcdef" }
                                                }
                                            }
                                        }]
                                    })
                                    .to_string();
                                    let resp = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Tunnel-Shard-Token: poll_hint_1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                                        payload.len()
                                    );
                                    let _ = sock.write_all(resp.as_bytes()).await;
                                } else {
                                    let resp = "HTTP/1.1 204 No Content\r\nX-Tunnel-Shard-Token: poll_hint_2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                    let _ = sock.write_all(resp.as_bytes()).await;
                                }
                            } else if first_line.starts_with("POST /v1/tunnels/tunnel_rust_01/response") {
                                let shard_hdr = raw
                                    .lines()
                                    .find(|l| l.to_ascii_lowercase().starts_with("x-tunnel-shard-token:"))
                                    .map(|l| l.split_once(':').unwrap().1.trim().to_string())
                                    .unwrap_or_default();
                                let body_str = raw.split("\r\n\r\n").nth(1).unwrap_or("{}");
                                let val: Value = serde_json::from_str(body_str).unwrap_or_default();
                                let _ = uploaded_tx.send((shard_hdr, val));
                                let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                                let _ = sock.write_all(resp.as_bytes()).await;
                            }
                        });
                    }
                }
            }
        });

        let (stop_tx, stop_rx) = watch::channel(false);
        let status = Arc::new(Mutex::new(EmbeddedTunnelStatus::default()));
        let cfg = EmbeddedTunnelConfig {
            control_plane_url: format!("http://127.0.0.1:{port}"),
            tunnel_id: "tunnel_rust_01".into(),
            api_key: "sk-test-tunnel".into(),
            organization_id: None,
            dot_dir,
        };
        let poller = tokio::spawn(run_embedded_tunnel(cfg, status.clone(), stop_rx));

        let (echoed_shard, uploaded) = within("tunnel response upload", uploaded_rx.recv())
            .await
            .unwrap();
        assert_eq!(echoed_shard, "shard_tok_abc");
        assert_eq!(uploaded["request_id"], "req_canary_1");
        assert_eq!(uploaded["resp_code"], 200);
        let content_txt = uploaded["resp_json"]["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(content_txt.contains("DOT_CANARY_OK"), "{uploaded}");

        let _ = stop_tx.send(true);
        let _ = srv_shut_tx.send(true);
        let _ = within("poller stop", poller).await;
        let _ = within("srv stop", srv).await;
    }
}
