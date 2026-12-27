//! Pure-Rust client of OpenAI's Secure MCP Tunnel (`docs/protocol.md` of `openai/tunnel-client`):
//! long-polls `GET /v1/tunnels/{id}/poll`, hands every command to an MCP handler in a task of its
//! own, and uploads the answers with `POST /v1/tunnels/{id}/response`.
//!
//! OpenAI gives a command 120 seconds and 10 MiB from the moment it is queued until its answer
//! arrives. The tunnel ID and API key never reach a log line or the status.

use anyhow::{anyhow, bail, Result};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::{info, warn};

use super::mcp::{rpc_error, Origin};
use crate::config::now_ms;
use crate::tls::build_http_client;

const CLIENT_NAME: &str = "teamproxy-rust-tunnel";
const WIRE_PROTOCOL_VERSION: &str = "2026-08-25";
const CAPABILITIES: &str = "wrong-cluster-v1";
const MCP_SERVER_INFO: &str = r#"{"version":1,"channels":[{"name":"main","proc_affinity":true}]}"#;
const SHARD_TOKEN_HEADER: &str = "X-Tunnel-Shard-Token";
const POLL_TIMEOUT_MS: u64 = 15_000;
const POLL_HTTP_TIMEOUT: Duration = Duration::from_secs(35);
const UPLOAD_HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const POLL_RETRY: Duration = Duration::from_secs(3);
const WRONG_CLUSTER_RETRY: Duration = Duration::from_millis(400);
const AUTH_RETRY: Duration = Duration::from_secs(15);
const UPLOAD_RETRY: Duration = Duration::from_millis(500);

/// OpenAI's limits for one command.
const COMMAND_LIMIT: Duration = Duration::from_secs(120);
const MAX_BODY_BYTES: usize = 10 * 1024 * 1024;
/// Commands worked on at the same time; more wait their turn within their own deadline.
const MAX_AT_ONCE: usize = 8;
/// Commands taken and not answered yet; above this no more are fetched.
const MAX_IN_FLIGHT: usize = 64;

/// Answers one JSON-RPC message (`None` for a notification), given what came with it and the
/// moment the answer must be ready.
pub type McpHandler =
    Arc<dyn Fn(Value, Origin, Instant) -> Pin<Box<dyn Future<Output = Option<Value>> + Send>> + Send + Sync>;

#[derive(Clone, PartialEq, Eq)]
pub struct TunnelConfig {
    pub control_plane_url: String,
    pub tunnel_id: String,
    pub api_key: String,
    pub organization_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct TunnelStatus {
    pub running: bool,
    pub connected: bool,
    pub last_poll_at_ms: Option<i64>,
    /// Commands whose answer OpenAI accepted.
    pub answered: u64,
    /// Commands that could not be understood or came too late.
    pub skipped: u64,
    /// Answers that could not be handed over.
    pub failed_uploads: u64,
    pub last_upload_error: Option<String>,
    pub last_error: Option<String>,
}

/// The status of one poller. Each poller gets its own, so one on its way out never overwrites
/// what its successor reports.
pub type SharedStatus = Arc<Mutex<TunnelStatus>>;

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug)]
struct Command {
    request_id: String,
    shard_token: Option<String>,
    command_type: String,
    channel: String,
    limit: Duration,
    subjects: Vec<String>,
    jsonrpc: Option<Value>,
}

impl Command {
    /// Read one entry of the poll answer. `null` and unknown fields are fine; only what the
    /// answer cannot do without makes it an error.
    fn parse(raw: &Value) -> Result<Self, &'static str> {
        let text = |key: &str| raw.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
        Ok(Self {
            request_id: text("request_id").ok_or("request_id 없음")?.to_string(),
            command_type: text("command_type").ok_or("command_type 없음")?.to_string(),
            shard_token: text("shard_token").map(str::to_string),
            channel: text("channel").unwrap_or("main").to_string(),
            limit: parse_response_timeout(raw.get("response_timeout"))
                .map_or(COMMAND_LIMIT, |t| t.min(COMMAND_LIMIT)),
            subjects: caller_headers(raw.get("headers")),
            jsonrpc: raw.get("jsonrpc").filter(|v| !v.is_null()).cloned(),
        })
    }
}

/// Every value of the account identifier headers. A value that is not text counts as an empty
/// one, which no caller check accepts.
fn caller_headers(headers: Option<&Value>) -> Vec<String> {
    let as_text = |v: &Value| v.as_str().unwrap_or("").to_string();
    headers
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(name, _)| matches!(name.to_ascii_lowercase().as_str(), "openai-subject" | "x-openai-subject"))
        .flat_map(|(_, value)| match value {
            Value::Null => Vec::new(),
            Value::Array(values) => values.iter().map(as_text).collect(),
            one => vec![as_text(one)],
        })
        .collect()
}

/// `ResponseTimeout = 1*DIGIT ("ns" / "us" / "ms" / "s" / "m" / "h")`; anything else is `None`.
pub fn parse_response_timeout(raw: Option<&Value>) -> Option<Duration> {
    let s = raw?.as_str()?;
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    let num: u64 = s[..digits].parse().ok()?;
    match &s[digits..] {
        "ns" => Some(Duration::from_nanos(num)),
        "us" => Some(Duration::from_micros(num)),
        "ms" => Some(Duration::from_millis(num)),
        "s" => Some(Duration::from_secs(num)),
        "m" => num.checked_mul(60).map(Duration::from_secs),
        "h" => num.checked_mul(3_600).map(Duration::from_secs),
        _ => None,
    }
}

/// The one shard token of an answer (a repeated header changes nothing).
fn shard_token(headers: &HeaderMap) -> Option<HeaderValue> {
    let mut values = headers.get_all(SHARD_TOKEN_HEADER).iter();
    let first = values.next()?;
    if values.next().is_some() || first.is_empty() || first.len() > 2048 {
        return None;
    }
    Some(first.clone())
}

fn common_headers(cfg: &TunnelConfig) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    let mut key = HeaderValue::from_str(&format!("Bearer {}", cfg.api_key))
        .map_err(|_| anyhow!("API 키에 쓸 수 없는 글자가 있습니다."))?;
    key.set_sensitive(true);
    headers.insert(AUTHORIZATION, key);
    if let Some(org) = &cfg.organization_id {
        let org = HeaderValue::from_str(org).map_err(|_| anyhow!("조직 ID에 쓸 수 없는 글자가 있습니다."))?;
        headers.insert("OpenAI-Organization", org);
    }
    for (name, value) in [
        ("X-Tunnel-Client-Name", CLIENT_NAME),
        ("X-Tunnel-Client-Version", env!("CARGO_PKG_VERSION")),
        ("X-Tunnel-Client-Capabilities", CAPABILITIES),
        ("X-Tunnel-Client-Wire-Protocol-Version", WIRE_PROTOCOL_VERSION),
        ("X-Tunnel-MCP-Server-Info", MCP_SERVER_INFO),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    Ok(headers)
}

/// `<control plane>/v1/tunnels/<id>`. The API key only travels over HTTPS (or to this computer).
fn tunnel_url(cfg: &TunnelConfig) -> Result<String> {
    let base = url::Url::parse(&cfg.control_plane_url).map_err(|_| anyhow!("터널 서버 주소가 올바르지 않습니다."))?;
    let local = matches!(base.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
    if base.scheme() != "https" && !(base.scheme() == "http" && local) {
        bail!("터널 서버 주소는 https여야 합니다.");
    }
    Ok(format!("{}/v1/tunnels/{}", cfg.control_plane_url.trim_end_matches('/'), cfg.tunnel_id))
}

/// A connection error without the address in it (it holds the tunnel ID).
fn plain_error(e: reqwest::Error) -> String {
    let e = e.without_url();
    let kind = if e.is_timeout() {
        "시간 초과"
    } else if e.is_connect() {
        "연결 실패"
    } else {
        "전송 오류"
    };
    format!("{kind}: {e}")
}

struct Link {
    client: reqwest::Client,
    headers: HeaderMap,
    response_url: String,
    shard: Mutex<Option<HeaderValue>>,
    status: SharedStatus,
    handler: McpHandler,
    working: Semaphore,
}

/// Poll until the returned future is dropped (which also ends every command still at work).
pub async fn run_tunnel(cfg: TunnelConfig, handler: McpHandler, status: SharedStatus) {
    let built = || -> Result<_> {
        Ok((tunnel_url(&cfg)?, common_headers(&cfg)?, build_http_client(None, false)?))
    };
    let (url, headers, client) = match built() {
        Ok(parts) => parts,
        Err(e) => {
            lock(&status).last_error = Some(e.to_string());
            return;
        }
    };
    lock(&status).running = true;
    let link = Arc::new(Link {
        client,
        headers,
        response_url: format!("{url}/response"),
        shard: Mutex::new(None),
        status,
        handler,
        working: Semaphore::new(MAX_AT_ONCE),
    });
    let poll_url = format!("{url}/poll?limit=25&timeout_ms={POLL_TIMEOUT_MS}");
    let mut at_work: JoinSet<()> = JoinSet::new();
    loop {
        while at_work.try_join_next().is_some() {}
        while at_work.len() >= MAX_IN_FLIGHT {
            at_work.join_next().await;
        }
        match link.poll(&poll_url).await {
            Ok((received_at, commands)) => {
                for raw in commands {
                    match Command::parse(&raw) {
                        Ok(command) => {
                            let link = link.clone();
                            at_work.spawn(async move { link.answer(command, received_at).await });
                        }
                        Err(why) => link.skip(why),
                    }
                }
            }
            Err(PollError { retry_after, message }) => {
                if let Some(message) = message {
                    let mut st = lock(&link.status);
                    if st.last_error.as_ref() != Some(&message) {
                        warn!("[ChatGPT tools] {message}");
                    }
                    st.connected = false;
                    st.last_error = Some(message);
                }
                tokio::time::sleep(retry_after).await;
            }
        }
    }
}

struct PollError {
    retry_after: Duration,
    /// `None` when it is only a change of route.
    message: Option<String>,
}

impl PollError {
    fn new(message: String) -> Self {
        Self { retry_after: POLL_RETRY, message: Some(message) }
    }
}

impl Link {
    async fn poll(&self, url: &str) -> Result<(Instant, Vec<Value>), PollError> {
        let mut req = self.client.get(url).headers(self.headers.clone()).timeout(POLL_HTTP_TIMEOUT);
        if let Some(token) = lock(&self.shard).clone() {
            req = req.header(SHARD_TOKEN_HEADER, token);
        }
        let mut resp = req
            .send()
            .await
            .map_err(|e| PollError::new(format!("터널 연결 오류 — {}", plain_error(e))))?;
        // The time limit of the commands counts from here.
        let received_at = Instant::now();
        let token = shard_token(resp.headers());
        let commands = match resp.status() {
            StatusCode::NO_CONTENT => Vec::new(),
            StatusCode::CONFLICT => {
                *lock(&self.shard) = token;
                return Err(PollError { retry_after: WRONG_CLUSTER_RETRY, message: None });
            }
            code @ (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
                return Err(PollError {
                    retry_after: AUTH_RETRY,
                    message: Some(format!(
                        "터널 인증 거부(HTTP {}) — 터널 ID와 API 키 권한(Tunnels Read + Use)을 확인하세요.",
                        code.as_u16()
                    )),
                });
            }
            code if code.is_success() => {
                let mut body = Vec::new();
                while let Some(chunk) = resp
                    .chunk()
                    .await
                    .map_err(|e| PollError::new(format!("터널 응답 끊김 — {}", plain_error(e))))?
                {
                    // The bound is per command; an answer carries at most 25 of them.
                    if body.len() + chunk.len() > 25 * MAX_BODY_BYTES {
                        return Err(PollError::new("터널 응답이 너무 큽니다.".into()));
                    }
                    body.extend_from_slice(&chunk);
                }
                let envelope: Value = serde_json::from_slice(&body)
                    .map_err(|_| PollError::new("터널 응답이 JSON이 아닙니다.".into()))?;
                match envelope.get("commands") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(commands)) => commands.clone(),
                    Some(_) => return Err(PollError::new("터널 응답의 명령 목록 형식이 다릅니다.".into())),
                }
            }
            code => return Err(PollError::new(format!("터널 응답 HTTP {}", code.as_u16()))),
        };
        if token.is_some() {
            *lock(&self.shard) = token;
        }
        let mut st = lock(&self.status);
        if !st.connected {
            info!("[ChatGPT tools] tunnel connected");
        }
        st.connected = true;
        st.last_poll_at_ms = Some(now_ms());
        st.last_error = None;
        Ok((received_at, commands))
    }

    fn skip(&self, why: &str) {
        warn!("[ChatGPT tools] skipped a tunnel command: {why}");
        lock(&self.status).skipped += 1;
    }

    async fn answer(&self, command: Command, received_at: Instant) {
        let deadline = received_at + command.limit;
        // The last quarter is kept for handing the answer over.
        let ready_by = received_at + command.limit * 3 / 4;
        let mut reply = json!({ "request_id": command.request_id, "channel": command.channel });
        match (command.command_type.as_str(), &command.jsonrpc) {
            ("jsonrpc", Some(rpc)) => {
                let origin = Origin { subjects: command.subjects, request_id: Some(command.request_id) };
                match self.work(rpc, origin, ready_by).await {
                    Some(answer) => {
                        reply["resp_type"] = json!("jsonrpc_response");
                        reply["resp_code"] = json!(200);
                        reply["resp_headers"] = json!({ "Content-Type": ["application/json"] });
                        reply["resp_json"] = answer;
                    }
                    // A notification has no result: it is only acknowledged.
                    None => {
                        reply["resp_type"] = json!("notify_ack");
                        reply["resp_code"] = json!(202);
                    }
                }
            }
            ("session_termination", _) => {
                reply["resp_type"] = json!("session_termination_response");
                reply["resp_code"] = json!(204);
            }
            _ => return self.skip("모르는 종류"),
        }
        let mut body = reply.to_string();
        if body.len() > MAX_BODY_BYTES {
            let id = reply["resp_json"]["id"].take();
            reply["resp_json"] = rpc_error(id, -32603, "The answer is larger than the tunnel allows.", None);
            body = reply.to_string();
        }
        if Instant::now() >= deadline {
            return self.skip("제한 시간이 지남");
        }
        match self.upload(command.shard_token.as_deref(), body, deadline).await {
            Ok(()) => lock(&self.status).answered += 1,
            Err(why) => {
                warn!("[ChatGPT tools] could not hand an answer over: {why}");
                let mut st = lock(&self.status);
                st.failed_uploads += 1;
                st.last_upload_error = Some(why);
            }
        }
    }

    /// The handler's answer, or an error answer when it was not ready in time.
    async fn work(&self, rpc: &Value, origin: Origin, ready_by: Instant) -> Option<Value> {
        let work = async {
            let _turn = self.working.acquire().await;
            (self.handler)(rpc.clone(), origin, ready_by).await
        };
        match tokio::time::timeout_at(ready_by.into(), work).await {
            Ok(answer) => answer,
            Err(_) => rpc
                .get("id")
                .map(|id| rpc_error(id.clone(), -32603, "The tool did not finish in time.", None)),
        }
    }

    /// Hand one answer over; a busy or unreachable server is tried again until `deadline`.
    async fn upload(&self, token: Option<&str>, body: String, deadline: Instant) -> Result<(), String> {
        let token = token.and_then(|t| HeaderValue::from_str(t).ok());
        let body = bytes::Bytes::from(body);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let mut req = self
                .client
                .post(&self.response_url)
                .headers(self.headers.clone())
                .header(CONTENT_TYPE, "application/json")
                .timeout(left.min(UPLOAD_HTTP_TIMEOUT))
                .body(body.clone());
            if let Some(token) = &token {
                req = req.header(SHARD_TOKEN_HEADER, token.clone());
            }
            let why = match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    if let Some(token) = shard_token(resp.headers()) {
                        *lock(&self.shard) = Some(token);
                    }
                    return Ok(());
                }
                Ok(resp) => {
                    let code = resp.status();
                    let why = format!("응답 올리기 HTTP {}", code.as_u16());
                    if !code.is_server_error() && code != StatusCode::TOO_MANY_REQUESTS {
                        return Err(why);
                    }
                    why
                }
                Err(e) => format!("응답 올리기 {}", plain_error(e)),
            };
            if Instant::now() + UPLOAD_RETRY >= deadline {
                return Err(why);
            }
            tokio::time::sleep(UPLOAD_RETRY).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use teamproxy_testkit::within;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::{mpsc, Notify};

    #[test]
    fn parse_response_timeout_matches_openai_protocol_spec() {
        let parse = |v: Value| parse_response_timeout(Some(&v));
        assert_eq!(parse(json!("30s")), Some(Duration::from_secs(30)));
        assert_eq!(parse(json!("4500ms")), Some(Duration::from_millis(4500)));
        assert_eq!(parse(json!("0s")), Some(Duration::ZERO));
        assert_eq!(parse_response_timeout(None), None);
        for bad in [json!(null), json!(30), json!("4.5s"), json!(" 1s"), json!("1m30s"), json!("30d"), json!("s"), json!("30")] {
            assert_eq!(parse(bad.clone()), None, "{bad}");
        }
        assert_eq!(parse(json!("999999999999999999999999h")), None);
    }

    #[test]
    fn the_key_only_goes_to_https_or_this_computer() {
        let at = |url: &str| {
            tunnel_url(&TunnelConfig {
                control_plane_url: url.into(),
                tunnel_id: "t".into(),
                api_key: "k".into(),
                organization_id: None,
            })
        };
        assert_eq!(at("https://api.openai.com/").unwrap(), "https://api.openai.com/v1/tunnels/t");
        assert!(at("http://127.0.0.1:9").is_ok());
        assert!(at("http://api.openai.com").is_err() && at("ftp://127.0.0.1").is_err() && at("x").is_err());
    }

    /// A loopback tunnel: hands out `polls` one by one (then nothing), answers each upload with
    /// the next of `uploads` (then 200) and reports it.
    struct FakeTunnel {
        port: u16,
        uploaded: mpsc::UnboundedReceiver<Value>,
        _server: JoinSet<()>,
    }

    async fn read_request(sock: &mut TcpStream) -> Option<(String, Value)> {
        let mut raw = Vec::new();
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = sock.read(&mut buf).await.ok().filter(|n| *n > 0)?;
            raw.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&raw);
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                continue;
            };
            let length = head
                .lines()
                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                .unwrap_or(0);
            if body.len() >= length {
                return Some((head.lines().next()?.to_string(), serde_json::from_str(body).unwrap_or(Value::Null)));
            }
        }
    }

    async fn fake_tunnel(polls: Vec<Value>, uploads: Vec<u16>) -> FakeTunnel {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, uploaded) = mpsc::unbounded_channel();
        let polls = Arc::new(Mutex::new(VecDeque::from(polls)));
        let uploads = Arc::new(Mutex::new(VecDeque::from(uploads)));
        let mut server = JoinSet::new();
        server.spawn(async move {
            let mut conns = JoinSet::new();
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (tx, polls, uploads) = (tx.clone(), polls.clone(), uploads.clone());
                conns.spawn(async move {
                    while let Some((line, body)) = read_request(&mut sock).await {
                        let (code, reply) = if line.starts_with("GET ") {
                            let next = lock(&polls).pop_front();
                            match next {
                                Some(commands) => (200, json!({ "commands": commands }).to_string()),
                                // Nothing more: a long poll that never ends.
                                None => std::future::pending().await,
                            }
                        } else {
                            // As OpenAI's own fake server: an answer carries a result or error,
                            // an acknowledgment carries neither.
                            let wanted = if body["resp_json"].is_null() { "notify_ack" } else { "jsonrpc_response" };
                            let right = body["resp_type"] == wanted;
                            let _ = tx.send(body);
                            let next = lock(&uploads).pop_front().unwrap_or(200);
                            (if right { next } else { 400 }, String::new())
                        };
                        let head = format!("HTTP/1.1 {code} X\r\nContent-Length: {}\r\n\r\n", reply.len());
                        sock.write_all((head + &reply).as_bytes()).await.unwrap();
                    }
                });
            }
        });
        FakeTunnel { port, uploaded, _server: server }
    }

    fn command(id: &str) -> Value {
        json!({
            "request_id": id, "shard_token": null, "command_type": "jsonrpc", "channel": null,
            "response_timeout": "60s", "headers": null,
            "jsonrpc": { "jsonrpc": "2.0", "id": id, "method": "ping" }
        })
    }

    fn start(port: u16, handler: McpHandler) -> (JoinSet<()>, SharedStatus) {
        let status = SharedStatus::default();
        let cfg = TunnelConfig {
            control_plane_url: format!("http://127.0.0.1:{port}"),
            tunnel_id: "tunnel_secret_id".into(),
            api_key: "sk-test-tunnel".into(),
            organization_id: None,
        };
        let mut poller = JoinSet::new();
        poller.spawn(run_tunnel(cfg, handler, status.clone()));
        (poller, status)
    }

    fn echo() -> McpHandler {
        Arc::new(|rpc, _, _| Box::pin(async move { Some(json!({ "jsonrpc": "2.0", "id": rpc["id"], "result": {} })) }))
    }

    /// The slow command only ends once the fast one behind it was answered.
    #[tokio::test]
    async fn a_long_command_does_not_hold_up_the_others() {
        let mut tunnel = fake_tunnel(vec![json!([command("slow"), command("fast")]), json!([command("later")])], vec![]).await;
        let release = Arc::new(Notify::new());
        let held = release.clone();
        let handler: McpHandler = Arc::new(move |rpc, _, _| {
            let held = held.clone();
            Box::pin(async move {
                if rpc["id"] == "slow" {
                    held.notified().await;
                }
                Some(json!({ "jsonrpc": "2.0", "id": rpc["id"], "result": {} }))
            })
        });
        let (_poller, _) = start(tunnel.port, handler);
        let mut first = Vec::new();
        for _ in 0..2 {
            let got = within("the commands behind the slow one", tunnel.uploaded.recv()).await.unwrap();
            first.push(got["request_id"].as_str().unwrap().to_string());
        }
        first.sort();
        assert_eq!(first, ["fast", "later"]);
        release.notify_one();
        let last = within("the slow command", tunnel.uploaded.recv()).await.unwrap();
        assert_eq!(last["request_id"], "slow");
        assert_eq!(last["resp_code"], 200);
    }

    /// `docs/protocol.md`: a notification has no result, so it is acknowledged, not answered.
    #[tokio::test]
    async fn a_notification_is_acknowledged_without_a_result() {
        let mut note = command("note");
        note["jsonrpc"] = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        let mut tunnel = fake_tunnel(vec![json!([note])], vec![]).await;
        let handler: McpHandler = Arc::new(|_, _, _| Box::pin(async { None }));
        let (_poller, status) = start(tunnel.port, handler);
        let got = within("the acknowledgment", tunnel.uploaded.recv()).await.unwrap();
        assert_eq!(got["request_id"], "note");
        assert_eq!(got["resp_type"], "notify_ack");
        assert!(got.get("resp_json").is_none(), "{got}");
        teamproxy_testkit::wait_until("the outcome", || {
            let st = lock(&status);
            st.answered + st.failed_uploads == 1
        })
        .await;
        assert_eq!(lock(&status).failed_uploads, 0);
    }

    #[tokio::test]
    async fn a_broken_command_does_not_take_the_others_with_it() {
        let batch = json!([null, { "request_id": 7 }, { "request_id": "x", "command_type": "new_kind" }, command("good")]);
        let mut tunnel = fake_tunnel(vec![Value::Null, batch], vec![]).await;
        let (_poller, status) = start(tunnel.port, echo());
        let got = within("the good command", tunnel.uploaded.recv()).await.unwrap();
        assert_eq!(got["request_id"], "good");
        teamproxy_testkit::wait_until("the counts", || {
            let st = lock(&status);
            (st.answered, st.skipped) == (1, 3)
        })
        .await;
    }

    /// A busy server is tried again; a refusal is counted and named, without the tunnel ID.
    #[tokio::test]
    async fn an_upload_that_fails_is_retried_or_shown() {
        let mut tunnel = fake_tunnel(vec![json!([command("a")]), json!([command("b")])], vec![503, 200, 413]).await;
        let (_poller, status) = start(tunnel.port, echo());
        for _ in 0..3 {
            within("uploads", tunnel.uploaded.recv()).await.unwrap();
        }
        teamproxy_testkit::wait_until("both outcomes", || {
            let st = lock(&status);
            st.answered + st.failed_uploads == 2
        })
        .await;
        let st = lock(&status).clone();
        assert_eq!((st.answered, st.failed_uploads), (1, 1));
        assert_eq!(st.last_upload_error.as_deref(), Some("응답 올리기 HTTP 413"));
        assert!(st.connected && st.last_error.is_none(), "{st:?}");
    }

    #[tokio::test]
    async fn an_answer_over_the_tunnel_limit_becomes_an_error_answer() {
        let mut tunnel = fake_tunnel(vec![json!([command("big")])], vec![]).await;
        let huge: McpHandler = Arc::new(|rpc, _, _| {
            Box::pin(async move { Some(json!({ "jsonrpc": "2.0", "id": rpc["id"], "result": "x".repeat(MAX_BODY_BYTES) })) })
        });
        let (_poller, _) = start(tunnel.port, huge);
        let got = within("the answer", tunnel.uploaded.recv()).await.unwrap();
        assert_eq!(got["resp_json"]["id"], "big");
        assert_eq!(got["resp_json"]["error"]["code"], -32603);
    }

    #[tokio::test]
    async fn a_connection_error_never_shows_the_tunnel_id() {
        let (_poller, status) = start(teamproxy_testkit::closed_port(), echo());
        teamproxy_testkit::wait_until("the error", || lock(&status).last_error.is_some()).await;
        let st = lock(&status).clone();
        assert!(!st.connected && !format!("{st:?}").contains("tunnel_secret_id"), "{st:?}");
    }
}
