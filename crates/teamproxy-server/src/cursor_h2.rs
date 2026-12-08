//! Cursor (`teambuild`) HTTP/2 prior-knowledge (`h2c`) sniffer, bidirectional stream relay
//! with Connect 5-byte frame peeking, and OpenAI-compatible surface (`/v1/models`,
//! `/v1/chat/completions`, `/openai/v1/*`).

use crate::remote::{is_loopback_ip, is_serve_request};
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::Full;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use teamproxy_core::account_manager::AccountManager;
use teamproxy_core::config::now_ms;
use teamproxy_core::providers::cursor::{
    classify_cursor_failure, connect_error_frame, cursor_affinity_key, cursor_exhausted_message,
    is_cursor_agent_path, lane_session_token, peek_connect_frame, strip_cursor_lane,
    ConnectFramePeek, CURSOR_DEFAULT_AGENT_UPSTREAM, CURSOR_DEFAULT_UPSTREAM,
    CURSOR_LANE_EMPTY_RPCS, CURSOR_OPENAI_DEFAULT_MODEL,
};
use teamproxy_core::tls::build_rustls_client_config;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;

pub const H2_PREFACE_HEAD: &[u8] = b"PRI ";

/// A stream wrapper that yields already-peeked prefix bytes before delegating to the inner `TcpStream`.
pub struct PrefixedStream {
    prefix: Vec<u8>,
    pos: usize,
    inner: TcpStream,
}

impl PrefixedStream {
    pub fn new(prefix: Vec<u8>, inner: TcpStream) -> Self {
        Self {
            prefix,
            pos: 0,
            inner,
        }
    }
}

impl AsyncRead for PrefixedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.pos < self.prefix.len() {
            let remaining = &self.prefix[self.pos..];
            let to_copy = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..to_copy]);
            self.pos += to_copy;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for PrefixedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Shared runtime state for Cursor h2c stream handling.
#[derive(Clone)]
pub struct CursorH2Context {
    pub account_manager: AccountManager,
    pub api_upstream: String,
    pub agent_upstream: String,
    pub active_streams: Arc<AtomicUsize>,
    pub draining: Arc<AtomicBool>,
    pub max_request_bytes: usize,
    pub rate_limit_failovers: usize,
    pub queue_timeout_ms: u64,
}

/// Serve one h2c prior-knowledge connection (only allowed from loopback peers).
pub async fn serve_cursor_h2_connection(
    stream: PrefixedStream,
    peer: SocketAddr,
    ctx: CursorH2Context,
) {
    if !is_loopback_ip(peer.ip()) {
        return;
    }
    let Ok(mut conn) = h2::server::handshake(stream).await else {
        return;
    };
    while let Some(next_req) = conn.accept().await {
        let Ok((req, respond)) = next_req else {
            break;
        };
        let ctx = ctx.clone();
        tokio::spawn(async move {
            handle_cursor_h2_stream(req, respond, ctx).await;
        });
    }
}

fn send_h2_connect_error(
    mut respond: h2::server::SendResponse<Bytes>,
    code: &str,
    message: &str,
) {
    let frame = connect_error_frame(code, message);
    let resp = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/connect+proto")
        .body(())
        .unwrap();
    if let Ok(mut send) = respond.send_response(resp, false) {
        let _ = send.send_data(Bytes::from(frame), true);
    }
}

async fn handle_cursor_h2_stream(
    req: Request<h2::RecvStream>,
    mut respond: h2::server::SendResponse<Bytes>,
    ctx: CursorH2Context,
) {
    // Refuse Tailscale serve markers on h2c streams (serve carries no proxy token here).
    if is_serve_request(req.headers()) {
        let resp = Response::builder().status(StatusCode::FORBIDDEN).body(()).unwrap();
        let _ = respond.send_response(resp, true);
        return;
    }

    let raw_path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let (clean_path, is_lane) = strip_cursor_lane(&raw_path);
    let pathname = clean_path.split('?').next().unwrap_or("");

    // Refuse new non-lane streams while draining.
    if ctx.draining.load(Ordering::Relaxed) && !is_lane {
        send_h2_connect_error(respond, "unavailable", "TeamBuild proxy is draining; please reconnect.");
        return;
    }

    // Answer lane plugin/hook/skill RPCs locally with empty JSON so lane homes stay isolated.
    if is_lane && CURSOR_LANE_EMPTY_RPCS.contains(&pathname) {
        let resp = Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(())
            .unwrap();
        if let Ok(mut send) = respond.send_response(resp, false) {
            let _ = send.send_data(Bytes::from_static(b"{}"), true);
        }
        return;
    }
    if is_lane && pathname.ends_with("/ExchangeApiKey") {
        let body = json!({ "accessToken": lane_session_token() }).to_string();
        let resp = Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(())
            .unwrap();
        if let Ok(mut send) = respond.send_response(resp, false) {
            let _ = send.send_data(Bytes::from(body), true);
        }
        return;
    }

    ctx.active_streams.fetch_add(1, Ordering::Relaxed);
    let _stream_guard = ActiveStreamGuard(ctx.active_streams.clone());

    // Buffer incoming stream frames (bounded by max_request_bytes) so uncommitted failures can failover.
    let method = req.method().clone();
    let req_headers = req.headers().clone();
    let mut recv_body = req.into_body();
    let mut body_buf = Vec::new();
    while let Some(chunk_res) = recv_body.data().await {
        match chunk_res {
            Ok(chunk) => {
                if body_buf.len() + chunk.len() > ctx.max_request_bytes {
                    send_h2_connect_error(respond, "resource_exhausted", "Request too large.");
                    return;
                }
                body_buf.extend_from_slice(&chunk);
                let _ = recv_body.flow_control().release_capacity(chunk.len());
            }
            Err(_) => {
                send_h2_connect_error(respond, "canceled", "Client stream reset.");
                return;
            }
        }
    }

    let upstream_origin = if is_cursor_agent_path(pathname) {
        if ctx.agent_upstream.is_empty() {
            CURSOR_DEFAULT_AGENT_UPSTREAM
        } else {
            &ctx.agent_upstream
        }
    } else if ctx.api_upstream.is_empty() {
        CURSOR_DEFAULT_UPSTREAM
    } else {
        &ctx.api_upstream
    };

    let affinity_key = cursor_affinity_key(&req_headers);
    let mut exclude = HashSet::new();
    let mut auth401: HashMap<u64, i64> = HashMap::new();
    let max_attempts = ctx.account_manager.account_count().max(1);
    let mut exhaustion_failovers = 0usize;
    let max_exhaustion = ctx.rate_limit_failovers.max(1);

    for _ in 0..max_attempts {
        let ex_opt = (!exclude.is_empty()).then_some(&exclude);
        let Some(acct) = ctx
            .account_manager
            .acquire_account(ex_opt, ctx.queue_timeout_ms, affinity_key.as_deref(), None, None)
            .await
        else {
            break;
        };
        let dispatched_at = now_ms();
        let attempt_res = dispatch_h2_attempt(
            upstream_origin,
            &method,
            &clean_path,
            &req_headers,
            &body_buf,
            &acct.credential,
        )
        .await;
        ctx.account_manager.release_account(acct.id);

        match attempt_res {
            Ok(H2AttemptResponse {
                status,
                headers,
                first_chunk,
                mut tail,
            }) => {
                let enc = headers
                    .get("connect-content-encoding")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("gzip");
                let peek = peek_connect_frame(&first_chunk, enc);
                let end_code = match &peek {
                    Some(ConnectFramePeek::EndStream { error_code }) => error_code.as_deref(),
                    _ => None,
                };
                if let Some(kind) = classify_cursor_failure(status.as_u16(), end_code) {
                    exclude.insert(acct.id);
                    if kind == "exhausted" {
                        ctx.account_manager.mark_rate_limited(acct.id, 300);
                        exhaustion_failovers += 1;
                        if exhaustion_failovers <= max_exhaustion {
                            continue;
                        }
                    } else if kind == "auth" {
                        auth401.insert(acct.id, dispatched_at);
                        continue;
                    }
                } else if status.is_success() {
                    if !auth401.is_empty() {
                        ctx.account_manager.note_auth_accepted(acct.id, &auth401);
                    }
                    ctx.account_manager.mark_account_success(acct.id);
                    ctx.account_manager.update_quota(acct.id, &headers, Some(status.as_u16()));
                }

                // Commit response headers and stream frames back to the client.
                let mut builder = Response::builder().status(status);
                for (k, v) in &headers {
                    if !matches!(
                        k.as_str(),
                        "connection" | "keep-alive" | "transfer-encoding" | "upgrade"
                    ) {
                        builder = builder.header(k, v);
                    }
                }
                let resp = builder.body(()).unwrap();
                if let Ok(mut send) = respond.send_response(resp, false) {
                    if !first_chunk.is_empty() {
                        let _ = send.send_data(first_chunk, false);
                    }
                    while let Some(next_chunk) = tail.data().await {
                        match next_chunk {
                            Ok(bytes) => {
                                let len = bytes.len();
                                if send.send_data(bytes, false).is_err() {
                                    break;
                                }
                                let _ = tail.flow_control().release_capacity(len);
                            }
                            Err(_) => break,
                        }
                    }
                    let _ = send.send_data(Bytes::new(), true);
                }
                return;
            }
            Err(_) => {
                exclude.insert(acct.id);
                continue;
            }
        }
    }

    if !auth401.is_empty() {
        send_h2_connect_error(
            respond,
            "unauthenticated",
            "TeamBuild: every pooled Cursor account failed authentication.",
        );
    } else {
        let retry_secs = ctx
            .account_manager
            .soonest_recovery_ms(None)
            .map(|(ms, _)| ((ms + 999) / 1000).max(1) as u64)
            .unwrap_or(60);
        send_h2_connect_error(
            respond,
            "resource_exhausted",
            &cursor_exhausted_message(retry_secs),
        );
    }
}

struct ActiveStreamGuard(Arc<AtomicUsize>);
impl Drop for ActiveStreamGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct H2AttemptResponse {
    status: StatusCode,
    headers: HeaderMap,
    first_chunk: Bytes,
    tail: h2::RecvStream,
}

async fn dispatch_h2_attempt(
    upstream_origin: &str,
    method: &http::Method,
    clean_path: &str,
    orig_headers: &HeaderMap,
    body_bytes: &[u8],
    bearer_token: &str,
) -> anyhow::Result<H2AttemptResponse> {
    let parsed = Url::parse(upstream_origin)?;
    let is_https = parsed.scheme() == "https";
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("missing upstream host"))?;
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if is_https { 443 } else { 80 });
    let tcp = TcpStream::connect((host, port)).await?;

    let mut req_builder = Request::builder()
        .method(method.clone())
        .uri(format!("{}{}", upstream_origin.trim_end_matches('/'), clean_path));
    for (k, v) in orig_headers {
        let lower = k.as_str();
        if matches!(
            lower,
            "authorization"
                | "x-api-key"
                | "cookie"
                | "host"
                | "connection"
                | "keep-alive"
                | "transfer-encoding"
                | "upgrade"
        ) {
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.as_str().as_bytes()),
            HeaderValue::from_bytes(v.as_bytes()),
        ) {
            req_builder = req_builder.header(hn, hv);
        }
    }
    req_builder = req_builder.header("authorization", format!("Bearer {bearer_token}"));
    let out_req = req_builder.body(())?;

    let mut send_req = if is_https {
        let tls_cfg = Arc::new(build_rustls_client_config(&[b"h2"]));
        let connector = TlsConnector::from(tls_cfg);
        let server_name = rustls::pki_types::ServerName::try_from(host.to_string())?;
        let tls_stream = connector.connect(server_name, tcp).await?;
        let (h2_client, h2_conn) = h2::client::handshake(tls_stream).await?;
        tokio::spawn(async move {
            let _ = h2_conn.await;
        });
        h2_client
    } else {
        let (h2_client, h2_conn) = h2::client::handshake(tcp).await?;
        tokio::spawn(async move {
            let _ = h2_conn.await;
        });
        h2_client
    };

    let (resp_fut, mut send_stream) = send_req.send_request(out_req, body_bytes.is_empty())?;
    if !body_bytes.is_empty() {
        send_stream.send_data(Bytes::copy_from_slice(body_bytes), true)?;
    }

    let resp = resp_fut.await?;
    let status = resp.status();
    let headers = resp.headers().clone();
    let mut recv = resp.into_body();

    // Buffer until we have at least one complete Connect envelope or stream ends.
    let mut first = Vec::new();
    while let Some(chunk_res) = recv.data().await {
        let chunk = chunk_res?;
        let len = chunk.len();
        first.extend_from_slice(&chunk);
        let _ = recv.flow_control().release_capacity(len);
        let enc = headers
            .get("connect-content-encoding")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("gzip");
        if peek_connect_frame(&first, enc).is_some() || first.len() >= 64 * 1024 {
            break;
        }
    }

    Ok(H2AttemptResponse {
        status,
        headers,
        first_chunk: Bytes::from(first),
        tail: recv,
    })
}

/// Handle local Cursor OpenAI-compatible HTTP/1.1 endpoints (`/v1/models`, `/openai/v1/models`,
/// `/v1/chat/completions`, `/openai/v1/chat/completions`).
pub async fn handle_cursor_openai_http(
    method: &Method,
    path: &str,
    _body: &[u8],
    account_manager: &AccountManager,
) -> Response<Full<Bytes>> {
    let pathname = path.split('?').next().unwrap_or("");
    let normalized = pathname
        .strip_prefix("/openai")
        .unwrap_or(pathname);

    if *method == Method::GET && normalized == "/v1/models" {
        let body = json!({
            "object": "list",
            "data": [
                { "id": CURSOR_OPENAI_DEFAULT_MODEL, "object": "model", "owned_by": "cursor" },
                { "id": "auto", "object": "model", "owned_by": "cursor" }
            ]
        });
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap();
    }
    if *method == Method::POST && normalized == "/v1/chat/completions" {
        if account_manager.usable_count() == 0 {
            let err = json!({
                "error": {
                    "type": "rate_limit_error",
                    "message": "TeamBuild: no usable Cursor account available right now."
                }
            });
            return Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(err.to_string())))
                .unwrap();
        }
        let err = json!({
            "error": {
                "type": "invalid_request_error",
                "message": "TeamBuild OpenAI chat bridge requires cursor-agent installed locally."
            }
        });
        return Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(err.to_string())))
            .unwrap();
    }
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(
            json!({ "error": { "type": "not_found_error", "message": "Unknown Cursor OpenAI path" } }).to_string(),
        )))
        .unwrap()
}

/// Helper to check whether the 4 peeked bytes start an HTTP/2 prior-knowledge preface.
pub fn is_h2_preface_head(first4: &[u8]) -> bool {
    first4.len() >= 4 && &first4[..4] == H2_PREFACE_HEAD
}

/// Build an empty Connect-JSON value (used for tests / helpers).
pub fn empty_connect_json() -> Value {
    json!({})
}
