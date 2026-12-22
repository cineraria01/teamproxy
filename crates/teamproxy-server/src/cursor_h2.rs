//! Cursor (`teambuild`) HTTP/2 prior-knowledge (`h2c`) sniffer and bidirectional stream relay
//! with Connect 5-byte frame peeking and account failover.
//!
//! A stream is relayed live in both directions: the upstream stream opens as soon as the client's
//! headers arrive (`AgentService/Run` is a bidirectional RPC — the client keeps its request open
//! while it reads the answer, so waiting for its END_STREAM would deadlock). Request bytes are
//! kept for a replay on another account until the response is committed (or the replay cap is
//! passed); the account slot is held until the response stream ends, and upstream trailers are
//! passed through. Port of the h2 handler in `src/server.js` (b9f7cb6~1).

use crate::cursor_lane::{cursor_lane_local_answer, cursor_pool_problem};
use crate::remote::{is_loopback_ip, is_serve_request};
use crate::warmup::WarmupController;
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Request, Response, StatusCode};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::poll_fn;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use teamproxy_core::account_manager::AccountManager;
use teamproxy_core::config::{now_ms, redact_log_line, PoolKind};
use teamproxy_core::providers::cursor::{
    classify_cursor_failure, connect_error_frame, cursor_affinity_key, cursor_exhausted_message,
    is_cursor_agent_path, peek_connect_frame, strip_cursor_lane, ConnectFramePeek,
    CURSOR_DEFAULT_AGENT_UPSTREAM, CURSOR_DEFAULT_UPSTREAM, CURSOR_EXHAUSTED_FALLBACK_MS,
};
use teamproxy_core::tls::build_rustls_client_config;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use url::Url;

pub const H2_PREFACE_HEAD: &[u8] = b"PRI ";

/// Unsent request bytes the client may run ahead of the upstream once nothing is kept for a
/// replay (backpressure: the client's reads stop until the upstream takes them).
const REQUEST_HIGH_WATER: usize = 1024 * 1024;
/// A first response frame bigger than this is passed on undecided.
const FIRST_FRAME_MAX: usize = 4 * 1024 * 1024;
/// The pool this relay serves (log prefix).
const POOL: PoolKind = PoolKind::Cursor;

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
    /// Request bytes kept for a replay on another account (past this, no replay).
    pub max_request_bytes: usize,
    pub queue_timeout_ms: u64,
    /// TCP + TLS + h2 handshake to the upstream, per attempt.
    pub connect_timeout: Duration,
    /// Upstream response headers after the stream opened, per attempt.
    pub response_timeout: Duration,
    /// Longest quiet spell on a response stream: no upstream bytes and no new client bytes (a
    /// bidirectional RPC is legitimately quiet upstream while the client works).
    pub stream_idle_timeout: Duration,
    /// Usage fast lane: a completed stream refreshes its account's Cursor usage.
    pub warmup: Option<WarmupController>,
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

/// Abort a spawned task when its handle goes out of scope.
struct AbortOnDrop<T>(JoinHandle<T>);
impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// An account concurrency slot, released when the attempt (or the committed response stream) ends.
struct AccountSlot {
    am: AccountManager,
    id: u64,
}
impl Drop for AccountSlot {
    fn drop(&mut self) {
        self.am.release_account(self.id);
    }
}

struct ActiveStreamGuard(Arc<AtomicUsize>);
impl Drop for ActiveStreamGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The proxy's own answer on a stream (no account left, draining, refused), in the shape the client
/// speaks: a Connect end-of-stream frame on a 200 for a streaming RPC, else a JSON error with a real
/// status.
fn send_dead_end(
    mut respond: h2::server::SendResponse<Bytes>,
    request_content_type: Option<&str>,
    code: &str,
    message: &str,
    retry_after: Option<u64>,
) {
    let streaming = request_content_type.is_some_and(|ct| ct.starts_with("application/connect+"));
    let status = match code {
        "unauthenticated" => StatusCode::UNAUTHORIZED,
        "unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        "permission_denied" => StatusCode::FORBIDDEN,
        _ => StatusCode::TOO_MANY_REQUESTS,
    };
    let mut builder = Response::builder();
    let body = if streaming {
        builder = builder
            .status(StatusCode::OK)
            .header("content-type", request_content_type.unwrap_or("application/connect+proto"));
        Bytes::from(connect_error_frame(code, message))
    } else {
        builder = builder.status(status).header("content-type", "application/json");
        Bytes::from(json!({ "code": code, "message": message }).to_string())
    };
    if let Some(secs) = retry_after {
        builder = builder.header("retry-after", secs.to_string());
    }
    if let Ok(resp) = builder.body(()) {
        if let Ok(mut send) = respond.send_response(resp, false) {
            let _ = send.send_data(body, true);
        }
    }
}

// ── Request side: one client body, replayable across attempts ─────────────────────────────────

#[derive(Default)]
struct RequestLog {
    chunks: VecDeque<Bytes>,
    /// Sequence number of `chunks[0]`; > 0 once a sent chunk was dropped (no replay from there).
    first_seq: u64,
    buffered: usize,
    ended: bool,
    failed: bool,
    /// Committed, or past the replay cap: the writer drops chunks once sent.
    drop_sent: bool,
}

struct RequestShared {
    log: Mutex<RequestLog>,
    /// Bumped on every new chunk, end, failure, or mode change.
    changed: watch::Sender<u64>,
    /// Bumped whenever buffered bytes go down.
    drained: watch::Sender<u64>,
    replay_cap: usize,
}

impl RequestShared {
    fn bump(tx: &watch::Sender<u64>) {
        tx.send_modify(|v| *v = v.wrapping_add(1));
    }

    fn replayable(&self) -> bool {
        let log = self.log.lock().unwrap();
        log.first_seq == 0 && !log.failed
    }

    fn commit(&self) {
        self.log.lock().unwrap().drop_sent = true;
        Self::bump(&self.changed);
    }
}

/// Read the client's request body into the log (flow-control capacity released as it is stored;
/// bounded by the replay cap, then by `REQUEST_HIGH_WATER` once sent chunks are dropped).
async fn pump_client_body(mut body: h2::RecvStream, shared: Arc<RequestShared>) {
    let mut drained = shared.drained.subscribe();
    loop {
        loop {
            // Wait only once sent chunks are being dropped (`drop_sent`): only then does the
            // writer's progress free space and ring `drained`. Below the replay cap everything is
            // kept, and reaching the cap sets `drop_sent` (same `>=` as below), so the two
            // conditions cannot disagree at the boundary.
            let full = {
                let log = shared.log.lock().unwrap();
                log.drop_sent && log.buffered >= REQUEST_HIGH_WATER
            };
            if !full {
                break;
            }
            if drained.changed().await.is_err() {
                return;
            }
        }
        match body.data().await {
            Some(Ok(chunk)) => {
                let len = chunk.len();
                {
                    let mut log = shared.log.lock().unwrap();
                    log.buffered += len;
                    if log.buffered >= shared.replay_cap {
                        log.drop_sent = true; // no replay from the cap on
                    }
                    log.chunks.push_back(chunk);
                }
                let _ = body.flow_control().release_capacity(len);
                RequestShared::bump(&shared.changed);
            }
            Some(Err(_)) => {
                shared.log.lock().unwrap().failed = true;
                RequestShared::bump(&shared.changed);
                return;
            }
            None => {
                shared.log.lock().unwrap().ended = true;
                RequestShared::bump(&shared.changed);
                return;
            }
        }
    }
}

/// Send `data` within the stream's flow-control window (waiting for capacity), ending the stream
/// when `end` is set. `false` when the stream went away.
async fn send_with_capacity(send: &mut h2::SendStream<Bytes>, mut data: Bytes, end: bool) -> bool {
    if data.is_empty() {
        return !end || send.send_data(Bytes::new(), true).is_ok();
    }
    while !data.is_empty() {
        send.reserve_capacity(data.len());
        let granted = match poll_fn(|cx| send.poll_capacity(cx)).await {
            Some(Ok(n)) => n,
            _ => return false,
        };
        if granted == 0 {
            continue;
        }
        let chunk = data.split_to(granted.min(data.len()));
        if send.send_data(chunk, end && data.is_empty()).is_err() {
            return false;
        }
    }
    true
}

/// [`send_with_capacity`] towards the client, bounded by the stream's idle timeout: a client that
/// keeps its connection but stops reading (a suspended process) gets its stream reset, so it never
/// holds the account slot. `false` when the stream is over.
async fn send_to_client(send: &mut h2::SendStream<Bytes>, data: Bytes, idle: Duration, account: &str) -> bool {
    if let Ok(sent) = tokio::time::timeout(idle, send_with_capacity(send, data, false)).await {
        return sent;
    }
    tracing::warn!(
        "[{}] \"{account}\": the client read nothing for {} ms — stream reset",
        POOL.display_title(),
        idle.as_millis()
    );
    send.send_reset(h2::Reason::CANCEL);
    false
}

enum WriteStep {
    Data(Bytes),
    End,
    Reset,
    Wait,
}

/// Write the logged request (from its first byte) and then the live remainder to one upstream
/// attempt's stream.
async fn write_upstream(mut send: h2::SendStream<Bytes>, shared: Arc<RequestShared>) {
    let mut changed = shared.changed.subscribe();
    let mut next = 0u64;
    loop {
        let step = {
            let mut log = shared.log.lock().unwrap();
            let mut dropped = 0usize;
            if log.drop_sent {
                while log.first_seq < next {
                    if let Some(c) = log.chunks.pop_front() {
                        dropped += c.len();
                    }
                    log.first_seq += 1;
                }
                log.buffered -= dropped;
            }
            let idx = next.saturating_sub(log.first_seq) as usize;
            let step = if let Some(chunk) = log.chunks.get(idx) {
                WriteStep::Data(chunk.clone())
            } else if log.failed {
                WriteStep::Reset
            } else if log.ended {
                WriteStep::End
            } else {
                WriteStep::Wait
            };
            drop(log);
            if dropped > 0 {
                RequestShared::bump(&shared.drained);
            }
            step
        };
        match step {
            WriteStep::Data(chunk) => {
                if !send_with_capacity(&mut send, chunk, false).await {
                    return;
                }
                next += 1;
            }
            WriteStep::End => {
                let _ = send.send_data(Bytes::new(), true);
                return;
            }
            WriteStep::Reset => {
                send.send_reset(h2::Reason::CANCEL);
                return;
            }
            WriteStep::Wait => {
                if changed.changed().await.is_err() {
                    return;
                }
            }
        }
    }
}

// ── Stream handler ────────────────────────────────────────────────────────────────────────────

fn hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "connection" | "keep-alive" | "proxy-connection" | "transfer-encoding" | "upgrade" | "te"
    )
}

fn retry_after_secs(headers: &HeaderMap, now: i64) -> Option<u64> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    let ms = if let Ok(secs) = raw.parse::<f64>() {
        secs.is_finite().then_some((secs * 1000.0) as i64)?
    } else {
        chrono::DateTime::parse_from_rfc2822(raw).ok()?.timestamp_millis() - now
    };
    (ms > 0).then(|| (ms as u64).div_ceil(1000))
}

/// Wait for `fut` unless the stream goes quiet for `idle`: the clock restarts on every new client
/// chunk (`activity`), so only silence in both directions counts. `None` = idle timeout.
/// (`fut` must be cancel-safe: `RecvStream::data`/`trailers` are.)
async fn within_idle<F: std::future::Future>(
    fut: F,
    idle: Duration,
    activity: &mut watch::Receiver<u64>,
) -> Option<F::Output> {
    tokio::pin!(fut);
    let sleep = tokio::time::sleep(idle);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            out = &mut fut => return Some(out),
            Ok(()) = activity.changed() => {
                sleep.as_mut().reset(tokio::time::Instant::now() + idle);
            }
            _ = &mut sleep => return None,
        }
    }
}

async fn handle_cursor_h2_stream(
    req: Request<h2::RecvStream>,
    mut respond: h2::server::SendResponse<Bytes>,
    ctx: CursorH2Context,
) {
    let content_type = req
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let ct = content_type.as_deref();

    // h2 carries no per-request proxy key: refuse Tailscale serve markers.
    if is_serve_request(req.headers()) {
        send_dead_end(
            respond,
            ct,
            "permission_denied",
            "Remote HTTP/2 is not served; use the HTTP/1.1 surface with the remote token.",
            None,
        );
        return;
    }

    let raw_path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    // The OpenAI lane's children carry its prefix; upstream gets the plain path.
    let (clean_path, is_lane) = strip_cursor_lane(&raw_path);
    let pathname = clean_path.split('?').next().unwrap_or("").to_string();

    // A lane stream belongs to an admitted completion (h2 is loopback-only): let it finish.
    if ctx.draining.load(Ordering::SeqCst) && !is_lane {
        send_dead_end(
            respond,
            ct,
            "unavailable",
            "Proxy is draining for a verified deployment",
            Some(1),
        );
        return;
    }

    if is_lane {
        if let Some(answer) = cursor_lane_local_answer(req.method(), &pathname, req.headers()) {
            let resp = Response::builder()
                .status(answer.status)
                .header("content-type", answer.content_type)
                .body(())
                .unwrap();
            if let Ok(mut send) = respond.send_response(resp, answer.body.is_empty()) {
                if !answer.body.is_empty() {
                    let _ = send.send_data(answer.body, true);
                }
            }
            return;
        }
    }

    ctx.active_streams.fetch_add(1, Ordering::SeqCst);
    let _stream_guard = ActiveStreamGuard(ctx.active_streams.clone());
    if ctx.draining.load(Ordering::SeqCst) && !is_lane {
        send_dead_end(
            respond,
            ct,
            "unavailable",
            "Proxy is draining for a verified deployment",
            Some(1),
        );
        return;
    }

    let agent = is_cursor_agent_path(&pathname);
    let streaming = ct.is_some_and(|c| c.starts_with("application/connect+"));
    let upstream_origin = if agent {
        if ctx.agent_upstream.is_empty() {
            CURSOR_DEFAULT_AGENT_UPSTREAM.to_string()
        } else {
            ctx.agent_upstream.clone()
        }
    } else if ctx.api_upstream.is_empty() {
        CURSOR_DEFAULT_UPSTREAM.to_string()
    } else {
        ctx.api_upstream.clone()
    };

    let (parts, body) = req.into_parts();
    let (changed, _) = watch::channel(0u64);
    let (drained, _) = watch::channel(0u64);
    let shared = Arc::new(RequestShared {
        log: Mutex::new(RequestLog::default()),
        changed,
        drained,
        replay_cap: ctx.max_request_bytes,
    });
    let _pump = AbortOnDrop(tokio::spawn(pump_client_body(body, shared.clone())));

    let am = &ctx.account_manager;
    let affinity_key = cursor_affinity_key(&parts.headers);
    let mut tried: HashSet<u64> = HashSet::new();
    let mut auth_refused: HashMap<u64, i64> = HashMap::new();
    let mut network_failures = 0usize;
    let mut empty_ends = 0usize;
    let idle = ctx.stream_idle_timeout;

    loop {
        if !shared.replayable() {
            // Bytes already sent to a lost attempt are gone: nothing left to replay.
            respond.send_reset(h2::Reason::INTERNAL_ERROR);
            return;
        }
        let acquired = tokio::select! {
            acct = am.acquire_account(
                (!tried.is_empty()).then_some(&tried),
                ctx.queue_timeout_ms,
                affinity_key.as_deref(),
                None,
                None,
            ) => acct,
            _ = poll_fn(|cx| respond.poll_reset(cx)) => return,
        };
        let Some(acct) = acquired else {
            break;
        };
        let slot = AccountSlot {
            am: am.clone(),
            id: acct.id,
        };
        let _ = am.ensure_token_fresh(acct.id, false).await;
        if !am.enabled_non_error_account_ids().contains(&acct.id) {
            tried.insert(acct.id);
            continue; // parked (e.g. an expired login) while we waited
        }
        let credential = am
            .list_all_accounts()
            .into_iter()
            .find(|a| a.id == acct.id)
            .map(|a| a.credential)
            .unwrap_or(acct.credential);

        let dispatched_at = now_ms();
        let opened = tokio::select! {
            r = tokio::time::timeout(
                ctx.connect_timeout,
                open_upstream_stream(
                    &upstream_origin,
                    &parts.method,
                    &clean_path,
                    &parts.headers,
                    &credential,
                ),
            ) => r,
            _ = poll_fn(|cx| respond.poll_reset(cx)) => return,
        };
        let (resp_fut, send_stream) = match opened {
            Ok(Ok(pair)) => pair,
            Ok(Err(e)) => {
                tracing::warn!(
                    "[{}] \"{}\": could not reach {upstream_origin}: {}",
                    POOL.display_title(),
                    acct.name,
                    redact_log_line(&format!("{e:#}"))
                );
                network_failures += 1;
                tried.insert(acct.id);
                continue;
            }
            Err(_) => {
                tracing::warn!(
                    "[{}] \"{}\": no connection to {upstream_origin} within {} ms",
                    POOL.display_title(),
                    acct.name,
                    ctx.connect_timeout.as_millis()
                );
                network_failures += 1;
                tried.insert(acct.id);
                continue;
            }
        };
        let writer = AbortOnDrop(tokio::spawn(write_upstream(send_stream, shared.clone())));

        let resp = tokio::select! {
            r = tokio::time::timeout(ctx.response_timeout, resp_fut) => r,
            _ = poll_fn(|cx| respond.poll_reset(cx)) => return,
        };
        let resp = match resp {
            Ok(Ok(resp)) => resp,
            Ok(Err(e)) => {
                tracing::warn!(
                    "[{}] \"{}\": {upstream_origin} broke the stream before answering: {}",
                    POOL.display_title(),
                    acct.name,
                    redact_log_line(&e.to_string())
                );
                network_failures += 1;
                tried.insert(acct.id);
                continue;
            }
            Err(_) => {
                tracing::warn!(
                    "[{}] \"{}\": {upstream_origin} sent no answer within {} ms",
                    POOL.display_title(),
                    acct.name,
                    ctx.response_timeout.as_millis()
                );
                network_failures += 1;
                tried.insert(acct.id);
                continue;
            }
        };
        let status = resp.status();
        let headers = resp.headers().clone();
        let mut recv = resp.into_body();

        // A non-200 or a unary answer is decided by its status alone; a 200 agent stream by its
        // first Connect envelope.
        let mut held: Vec<Bytes> = Vec::new();
        let mut end_code: Option<String> = None;
        let mut activity = shared.changed.subscribe();
        if status == StatusCode::OK && streaming && agent {
            let enc = headers
                .get("connect-content-encoding")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("gzip")
                .to_string();
            let mut buf: Vec<u8> = Vec::new();
            let lost = loop {
                let next = tokio::select! {
                    n = within_idle(recv.data(), idle, &mut activity) => n,
                    _ = poll_fn(|cx| respond.poll_reset(cx)) => return,
                };
                let Some(next) = next else {
                    tracing::warn!(
                        "[{}] \"{}\": {upstream_origin} went quiet for {} ms before its first frame",
                        POOL.display_title(),
                        acct.name,
                        idle.as_millis()
                    );
                    break true;
                };
                match next {
                    Some(Ok(chunk)) => {
                        let _ = recv.flow_control().release_capacity(chunk.len());
                        buf.extend_from_slice(&chunk);
                        held.push(chunk);
                        match peek_connect_frame(&buf, &enc) {
                            Some(ConnectFramePeek::EndStream { error_code }) => {
                                end_code = error_code;
                                break false;
                            }
                            Some(ConnectFramePeek::DataMessage) => break false,
                            None if buf.len() > FIRST_FRAME_MAX => break false,
                            None => {}
                        }
                    }
                    // Ended (or broke) before a readable envelope: a 200 without an end frame would
                    // hang cursor-agent — treat it like a lost upstream.
                    None => {
                        empty_ends += 1;
                        break true;
                    }
                    Some(Err(_)) => break true,
                }
            };
            if lost {
                network_failures += 1;
                tried.insert(acct.id);
                drop(writer);
                continue;
            }
        }

        let failure = if agent {
            classify_cursor_failure(status.as_u16(), end_code.as_deref())
        } else {
            None
        };
        let can_replay = shared.replayable();
        match failure {
            Some("exhausted") => {
                let wait_secs = retry_after_secs(&headers, now_ms())
                    .unwrap_or((CURSOR_EXHAUSTED_FALLBACK_MS / 1000) as u64)
                    .max(1);
                am.mark_rate_limited(acct.id, wait_secs);
                // Every usable account is tried once (`tried` + `has_candidate`), not a fixed
                // number of failovers: a pool of N exhausted accounts walks all N.
                tried.insert(acct.id);
                if can_replay && am.has_candidate(Some(&tried), None) {
                    tracing::info!(
                        "[{}] \"{}\" is out of usage (retry in {wait_secs}s) — switching account",
                        POOL.display_title(),
                        acct.name
                    );
                    continue;
                }
                tracing::info!(
                    "[{}] \"{}\" is out of usage (retry in {wait_secs}s) — no account left, passing it through",
                    POOL.display_title(),
                    acct.name
                );
            }
            Some("auth") => {
                if am.enabled_non_error_account_ids().contains(&acct.id) {
                    auth_refused.insert(acct.id, dispatched_at);
                }
                if can_replay {
                    tried.insert(acct.id);
                    tracing::info!(
                        "[{}] \"{}\" was refused (unauthenticated) — switching account",
                        POOL.display_title(),
                        acct.name
                    );
                    continue;
                }
            }
            _ => {
                if status.is_success() {
                    if !auth_refused.is_empty() {
                        am.note_auth_accepted(acct.id, &auth_refused);
                    }
                    am.mark_account_success(acct.id);
                    am.update_quota(acct.id, &headers, Some(status.as_u16()));
                }
            }
        }

        // Commit: from here the client has seen this attempt; nothing is kept for a replay.
        shared.commit();
        let mut builder = Response::builder().status(status);
        for (k, v) in &headers {
            if !hop_by_hop(k.as_str()) {
                builder = builder.header(k, v);
            }
        }
        let Ok(resp_out) = builder.body(()) else {
            respond.send_reset(h2::Reason::INTERNAL_ERROR);
            return;
        };
        let Ok(mut client_send) = respond.send_response(resp_out, false) else {
            return;
        };
        for chunk in held {
            if !send_to_client(&mut client_send, chunk, idle, &acct.name).await {
                return;
            }
        }
        let went_quiet = |what: &str| {
            tracing::warn!(
                "[{}] \"{}\": {upstream_origin} went quiet for {} ms {what} — stream reset",
                POOL.display_title(),
                acct.name,
                idle.as_millis()
            );
        };
        loop {
            let next = tokio::select! {
                n = within_idle(recv.data(), idle, &mut activity) => n,
                _ = poll_fn(|cx| client_send.poll_reset(cx)) => return,
            };
            match next {
                Some(Some(Ok(chunk))) => {
                    let len = chunk.len();
                    if !send_to_client(&mut client_send, chunk, idle, &acct.name).await {
                        return;
                    }
                    let _ = recv.flow_control().release_capacity(len);
                }
                Some(None) => break,
                Some(Some(Err(_))) => {
                    client_send.send_reset(h2::Reason::INTERNAL_ERROR);
                    return;
                }
                None => {
                    went_quiet("mid-stream");
                    client_send.send_reset(h2::Reason::INTERNAL_ERROR);
                    return;
                }
            }
        }
        let trailers = tokio::select! {
            t = within_idle(recv.trailers(), idle, &mut activity) => t,
            _ = poll_fn(|cx| client_send.poll_reset(cx)) => return,
        };
        match trailers {
            Some(Ok(Some(trailers))) => {
                let _ = client_send.send_trailers(trailers);
            }
            Some(Ok(None)) => {
                let _ = client_send.send_data(Bytes::new(), true);
            }
            Some(Err(_)) => {
                client_send.send_reset(h2::Reason::INTERNAL_ERROR);
                return;
            }
            None => {
                went_quiet("before its trailers");
                client_send.send_reset(h2::Reason::INTERNAL_ERROR);
                return;
            }
        }
        drop(writer);
        drop(slot); // the account slot is held for the whole response stream
        if status.is_success() && failure.is_none() {
            if let Some(warmup) = &ctx.warmup {
                warmup.maybe_refresh_cursor_usage(acct.id);
            }
        }
        return;
    }

    // No account (left): the proxy's own answer. Only when every account this stream tried refused
    // it (and none is left to try) is it a login problem; a refusal plus a lost upstream is reach.
    let every_tried_refused = !auth_refused.is_empty()
        && tried.iter().all(|id| auth_refused.contains_key(id))
        && !am.has_candidate(Some(&tried), None);
    if every_tried_refused {
        send_dead_end(
            respond,
            ct,
            "unauthenticated",
            "TeamBuild: every account failed authentication. Sign in again (teambuild login).",
            Some(60),
        );
        return;
    }
    if let Some(problem) = cursor_pool_problem(am).filter(|p| p.status == 401) {
        send_dead_end(respond, ct, "unauthenticated", &problem.message, Some(60));
        return;
    }
    let recovery = am.soonest_recovery_ms(None).map(|(ms, _)| ms);
    if network_failures > 0 && recovery.is_none() {
        let message = if empty_ends >= network_failures {
            format!("TeamBuild: {upstream_origin} ended every attempt without an answer.")
        } else {
            format!("TeamBuild: could not reach {upstream_origin}.")
        };
        send_dead_end(respond, ct, "unavailable", &message, Some(5));
        return;
    }
    if am.any_capped(Some(&tried), None) {
        // Only concurrency-capped: a slot frees soon, nobody is out of usage.
        let message = "TeamBuild: every account is busy (at its concurrency limit). Retry in 1s.";
        send_dead_end(respond, ct, "unavailable", message, Some(1));
        return;
    }
    let retry_secs = recovery
        .map(|ms| (ms.max(0) as u64).div_ceil(1000).max(1))
        .unwrap_or(60);
    send_dead_end(
        respond,
        ct,
        "resource_exhausted",
        &cursor_exhausted_message(retry_secs),
        Some(retry_secs),
    );
}

type UpstreamStream = (h2::client::ResponseFuture, h2::SendStream<Bytes>);

/// Open one upstream h2 stream (`end_of_stream = false`: the request body follows live).
async fn open_upstream_stream(
    upstream_origin: &str,
    method: &http::Method,
    clean_path: &str,
    orig_headers: &HeaderMap,
    bearer_token: &str,
) -> anyhow::Result<UpstreamStream> {
    let parsed = Url::parse(upstream_origin)?;
    let is_https = parsed.scheme() == "https";
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("missing upstream host"))?
        .to_string();
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if is_https { 443 } else { 80 });
    let connect_host = host.trim_start_matches('[').trim_end_matches(']').to_string();
    let tcp = TcpStream::connect((connect_host.as_str(), port)).await?;

    let mut req_builder = Request::builder()
        .method(method.clone())
        .uri(format!("{}{}", upstream_origin.trim_end_matches('/'), clean_path));
    for (k, v) in orig_headers {
        let lower = k.as_str();
        if hop_by_hop(lower) || matches!(lower, "authorization" | "x-api-key" | "cookie" | "host") {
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

    let send_req = if is_https {
        let tls_cfg = Arc::new(build_rustls_client_config(&[b"h2"]));
        let connector = TlsConnector::from(tls_cfg);
        let server_name = rustls::pki_types::ServerName::try_from(connect_host)?;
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
    let mut send_req = send_req.ready().await?;
    Ok(send_req.send_request(out_req, false)?)
}

/// Helper to check whether the 4 peeked bytes start an HTTP/2 prior-knowledge preface.
pub fn is_h2_preface_head(first4: &[u8]) -> bool {
    first4.len() >= 4 && &first4[..4] == H2_PREFACE_HEAD
}

/// Build an empty Connect-JSON value (used for tests / helpers).
pub fn empty_connect_json() -> Value {
    json!({})
}
