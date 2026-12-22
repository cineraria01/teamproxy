//! Provider-specific OAuth, quota, header, and CLI launch helpers for all 6 pools.

pub mod agy;
pub mod anthropic;
pub mod codex;
pub mod cursor;
pub mod enrich;
pub mod gateway;
pub mod grok;

use anyhow::{anyhow, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use url::Url;

/// PKCE S256 verifier/challenge pair.
#[derive(Debug, Clone)]
pub struct PkcePair {
    pub code_verifier: String,
    pub code_challenge: String,
}

pub fn create_pkce() -> PkcePair {
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    let code_verifier = URL_SAFE_NO_PAD.encode(raw);
    let digest = Sha256::digest(code_verifier.as_bytes());
    let code_challenge = URL_SAFE_NO_PAD.encode(digest);
    PkcePair {
        code_verifier,
        code_challenge,
    }
}

pub fn random_oauth_state() -> String {
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    URL_SAFE_NO_PAD.encode(raw)
}

/// Decode a JWT's base64url payload into a JSON object (empty object on invalid JWT).
/// Trailing `=` padding is tolerated (Node's `base64url` decoder accepts it too).
pub fn decode_jwt_payload(token: &str) -> serde_json::Map<String, Value> {
    let Some(part) = token.split('.').nth(1) else {
        return serde_json::Map::new();
    };
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(part.trim_end_matches('=')) else {
        return serde_json::Map::new();
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    }
}

/// A finite JSON number, or a string holding one (`Number(value)` in the JS original).
pub fn json_finite_f64(value: Option<&Value>) -> Option<f64> {
    let n = match value? {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    n.is_finite().then_some(n)
}

/// JWT `exp` claim (seconds, integer or float) as epoch milliseconds; `None` when absent or not positive.
pub fn jwt_exp_ms(claims: &serde_json::Map<String, Value>) -> Option<i64> {
    let exp = json_finite_f64(claims.get("exp")).filter(|v| *v > 0.0)?;
    Some((exp * 1000.0).floor() as i64)
}

/// Absolute expiry (epoch ms) of an OAuth token-endpoint response: a positive `expires_at`
/// (seconds or milliseconds), else a positive `expires_in` (seconds, integer or float),
/// else `now + default_secs`. Zero, negative, and non-numeric values never count.
pub fn oauth_response_expires_at(data: &Value, now_ms: i64, default_secs: i64) -> i64 {
    if let Some(at) = json_finite_f64(data.get("expires_at")).filter(|v| *v > 0.0) {
        let at = at.floor() as i64;
        return if at < 1_000_000_000_000 {
            at.saturating_mul(1000)
        } else {
            at
        };
    }
    let secs = json_finite_f64(data.get("expires_in"))
        .filter(|v| *v > 0.0)
        .unwrap_or(default_secs as f64);
    now_ms.saturating_add((secs * 1000.0).round() as i64)
}

/// The current process environment as raw OS strings (non-UTF-8 entries kept, never a panic),
/// with `remove` dropped and `set` applied — the base of every `build_*_run_env`.
pub fn child_env_os(set: &[(&str, String)], remove: &[&str]) -> HashMap<OsString, OsString> {
    let mut env: HashMap<OsString, OsString> = std::env::vars_os().collect();
    for key in remove {
        env.remove(OsStr::new(key));
    }
    for (key, value) in set {
        env.insert(OsString::from(key), OsString::from(value));
    }
    env
}

/// Refreshed token set returned by any OAuth provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshedTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub account_id: Option<String>,
    pub email: Option<String>,
    pub plan_type: Option<String>,
    pub expires_at: Option<i64>,
}

/// A provider answered an account lookup with this HTTP status instead of a result.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{what} failed (HTTP {status})")]
pub struct LookupStatusError {
    pub what: String,
    pub status: u16,
}

/// Typed refresh failure carrying terminal authentication and invalid-client flags.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct RefreshError {
    pub message: String,
    pub terminal_authentication: bool,
    pub invalid_client: bool,
    pub status: Option<u16>,
}

impl RefreshError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            terminal_authentication: false,
            invalid_client: false,
            status: None,
        }
    }

    /// The endpoint named the refresh token itself dead (every provider's message quotes the
    /// OAuth error code): sending that token again can only be refused again. A terminal failure
    /// without such a code (a bare 400/401) may still be the endpoint's own trouble.
    pub fn refresh_token_refused(&self) -> bool {
        self.terminal_authentication
            && [
                "invalid_grant",
                "refresh_token_expired",
                "refresh_token_reused",
                "refresh_token_invalidated",
            ]
            .iter()
            .any(|code| self.message.contains(code))
    }
}

/// Parse a pasted authorization code or full callback URL (`?code=...&state=...`).
pub fn parse_code_input(raw: &str, expected_state: Option<&str>) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("empty authorization code"));
    }
    if let Ok(url) = Url::parse(trimmed) {
        let params: HashMap<_, _> = url.query_pairs().into_owned().collect();
        if let Some(code) = params.get("code") {
            if let (Some(exp), Some(got)) = (expected_state, params.get("state")) {
                if got != exp {
                    return Err(anyhow!("OAuth state mismatch"));
                }
            }
            return Ok(code.clone());
        }
    }
    Ok(trimmed.to_string())
}

type CodeSender = std::sync::Arc<tokio::sync::Mutex<Option<oneshot::Sender<Result<String>>>>>;

const CALLBACK_MAX_HEAD_BYTES: usize = 8192;
const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Resolve an HTTP request target into a URL: origin-form (`/callback?...`) against
/// `http://localhost`, absolute-form (`http(s)://host/callback?...`, which proxies and some
/// clients send) as is. Anything else (`*`, authority-form, garbage) is `None`.
fn callback_target_url(target: &str) -> Option<Url> {
    let lower = target.get(..8).unwrap_or(target).to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Url::parse(target).ok();
    }
    if target.starts_with('/') && !target.starts_with("//") {
        return Url::parse(&format!("http://localhost{target}")).ok();
    }
    None
}

fn callback_html_response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

async fn serve_callback_connection(
    mut stream: tokio::net::TcpStream,
    tx: CodeSender,
    expected: String,
    success_loc: Option<String>,
) {
    let mut buf = Vec::with_capacity(1024);
    let read_head = async {
        let mut chunk = [0u8; 2048];
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return (!buf.is_empty()).then_some(());
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n")
                || buf.windows(2).any(|w| w == b"\n\n")
                || buf.len() >= CALLBACK_MAX_HEAD_BYTES
            {
                return Some(());
            }
        }
    };
    if !matches!(
        tokio::time::timeout(CALLBACK_READ_TIMEOUT, read_head).await,
        Ok(Some(()))
    ) {
        return;
    }
    let req_str = String::from_utf8_lossy(&buf);
    let first_line = req_str.lines().next().unwrap_or("");
    let target = first_line.split_whitespace().nth(1).unwrap_or("");
    let Some(parsed) = callback_target_url(target) else {
        let _ = stream
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 11\r\nConnection: close\r\n\r\nBad Request")
            .await;
        return;
    };
    if parsed.path() != "/callback" {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nNot found")
            .await;
        return;
    }
    let params: HashMap<_, _> = parsed.query_pairs().into_owned().collect();
    // Only a request carrying this login's `state` may settle the login. Anything else — a
    // mismatched or missing state, including a stateless `?error=` that any local page can fire —
    // gets a 400 and leaves the one-shot untouched, so the real callback still completes it.
    let state_ok =
        expected.is_empty() || params.get("state").map(String::as_str) == Some(expected.as_str());
    let (resp, outcome) = if !state_ok {
        const BODY: &str = "OAuth state mismatch; login waits.";
        (
            format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{BODY}",
                BODY.len()
            ),
            None,
        )
    } else if let Some(err) = params.get("error") {
        let desc = params.get("error_description").cloned().unwrap_or_default();
        (
            callback_html_response("<html><body><h2>Authentication failed</h2><p>You can close this tab.</p></body></html>"),
            Some(Err(anyhow!(
                "OAuth error: {}",
                crate::config::redact_log_line(&format!("{err} - {desc}"))
            ))),
        )
    } else if let Some(code) = params.get("code").cloned() {
        let resp = match &success_loc {
            Some(loc) => format!(
                "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
            None => callback_html_response(
                "<html><body><h2>Signed in</h2><p>You can close this tab.</p></body></html>",
            ),
        };
        (resp, Some(Ok(code)))
    } else {
        (
            "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nNot found"
                .to_string(),
            None,
        )
    };
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
    if let Some(outcome) = outcome {
        if let Some(sender) = tx.lock().await.take() {
            let _ = sender.send(outcome);
        }
    }
}

/// Local loopback OAuth callback server bound to `127.0.0.1:0` (and best-effort `[::1]:port`).
pub struct OAuthCallbackServer {
    pub port: u16,
    code_rx: oneshot::Receiver<Result<String>>,
    _shutdown_tx: tokio::sync::watch::Sender<bool>,
}

impl OAuthCallbackServer {
    pub async fn start(
        expected_state: String,
        success_location: Option<String>,
    ) -> Result<Self> {
        let v4 = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let port = v4.local_addr()?.port();
        let v6 = TcpListener::bind(SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)))
            .await
            .ok();

        let (code_tx, code_rx) = oneshot::channel::<Result<String>>();
        let code_tx: CodeSender = std::sync::Arc::new(tokio::sync::Mutex::new(Some(code_tx)));
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

        // Each accepted connection is served on its own task: a browser preconnect that never
        // sends a request (or a slow client) must not hold the accept loop for its read timeout.
        let spawn_listener = |listener: TcpListener,
                              tx: CodeSender,
                              mut shut: tokio::sync::watch::Receiver<bool>,
                              expected: String,
                              success_loc: Option<String>| {
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = shut.changed() => break,
                        res = listener.accept() => {
                            let Ok((stream, _)) = res else { break; };
                            tokio::spawn(serve_callback_connection(
                                stream,
                                tx.clone(),
                                expected.clone(),
                                success_loc.clone(),
                            ));
                        }
                    }
                }
            });
        };

        spawn_listener(
            v4,
            code_tx.clone(),
            shutdown_rx.clone(),
            expected_state.clone(),
            success_location.clone(),
        );
        if let Some(v6_listener) = v6 {
            spawn_listener(v6_listener, code_tx, shutdown_rx, expected_state, success_location);
        }

        Ok(Self {
            port,
            code_rx,
            _shutdown_tx: shutdown_tx,
        })
    }

    pub async fn wait_for_code(self, timeout: Duration) -> Result<String> {
        let res = tokio::time::timeout(timeout, self.code_rx)
            .await
            .map_err(|_| anyhow!("Login timed out after {} minutes", timeout.as_secs() / 60))?;
        let _ = self._shutdown_tx.send(true);
        res.map_err(|_| anyhow!("OAuth callback cancelled"))?
    }
}

/// Loopback-only HTTP/1.1 mock for provider tests (no external traffic; the task is aborted on drop).
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Debug, Clone)]
    pub struct MockRequest {
        pub method: String,
        pub target: String,
        pub headers: Vec<(String, String)>,
        pub body: String,
    }

    impl MockRequest {
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    pub struct MockResponse {
        pub status: u16,
        pub headers: Vec<(&'static str, String)>,
        pub body: String,
    }

    impl MockResponse {
        pub fn json(status: u16, body: impl Into<String>) -> Self {
            Self {
                status,
                headers: vec![("content-type", "application/json".to_string())],
                body: body.into(),
            }
        }
    }

    pub struct MockServer {
        pub port: u16,
        pub requests: Arc<Mutex<Vec<MockRequest>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl MockServer {
        pub fn url(&self, path: &str) -> String {
            format!("http://127.0.0.1:{}{path}", self.port)
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    pub async fn spawn_mock<F>(handler: F) -> MockServer
    where
        F: Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(handler);
        let reqs = requests.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let handler = handler.clone();
                let reqs = reqs.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let head_end = loop {
                        let Ok(n) = stream.read(&mut chunk).await else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let mut lines = head.split("\r\n");
                    let first = lines.next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let target = parts.next().unwrap_or("").to_string();
                    let headers: Vec<(String, String)> = lines
                        .filter_map(|l| l.split_once(':'))
                        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                        .collect();
                    let len = headers
                        .iter()
                        .find(|(k, _)| k == "content-length")
                        .and_then(|(_, v)| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    while buf.len() < head_end + len {
                        let Ok(n) = stream.read(&mut chunk).await else { return };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let body_end = (head_end + len).min(buf.len());
                    let req = MockRequest {
                        method,
                        target,
                        headers,
                        body: String::from_utf8_lossy(&buf[head_end..body_end]).to_string(),
                    };
                    let resp = handler(&req);
                    reqs.lock().unwrap().push(req);
                    let mut out = format!("HTTP/1.1 {} X\r\n", resp.status);
                    for (k, v) in &resp.headers {
                        out.push_str(&format!("{k}: {v}\r\n"));
                    }
                    out.push_str(&format!(
                        "content-length: {}\r\nconnection: close\r\n\r\n{}",
                        resp.body.len(),
                        resp.body
                    ));
                    let _ = stream.write_all(out.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        MockServer {
            port,
            requests,
            task,
        }
    }

    /// An unsigned JWT carrying `payload` (only the payload part is ever decoded).
    pub fn fake_jwt(payload: &serde_json::Value) -> String {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        format!(
            "e30.{}.sig",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap())
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use teamproxy_testkit::{raw_http, HANG_GUARD};
    use tokio::net::TcpStream;

    #[test]
    fn decode_jwt_payload_tolerates_trailing_padding() {
        let payload = URL_SAFE_NO_PAD.encode(br#"{"sub":"u-1"}"#);
        // 13 bytes -> 18 base64 chars; padded form ends with "==".
        let padded = format!("h.{payload}==.s");
        assert_eq!(decode_jwt_payload(&padded)["sub"], "u-1");
        assert_eq!(decode_jwt_payload(&format!("h.{payload}.s"))["sub"], "u-1");
        assert!(decode_jwt_payload("not-a-jwt").is_empty());
    }

    #[test]
    fn jwt_exp_accepts_float_and_string_and_rejects_non_positive() {
        let m = |v: Value| json!({ "exp": v }).as_object().unwrap().clone();
        assert_eq!(jwt_exp_ms(&m(json!(1_800_000_000))), Some(1_800_000_000_000));
        assert_eq!(jwt_exp_ms(&m(json!(1_800_000_000.5))), Some(1_800_000_000_500));
        assert_eq!(jwt_exp_ms(&m(json!("1800000000"))), Some(1_800_000_000_000));
        assert_eq!(jwt_exp_ms(&m(json!(0))), None);
        assert_eq!(jwt_exp_ms(&m(json!(-5))), None);
        assert_eq!(jwt_exp_ms(&m(json!("soon"))), None);
    }

    #[test]
    fn oauth_response_expiry_ignores_zero_negative_and_garbage() {
        let now = 1_000_000;
        assert_eq!(oauth_response_expires_at(&json!({}), now, 3600), now + 3_600_000);
        assert_eq!(oauth_response_expires_at(&json!({"expires_in": 0}), now, 3600), now + 3_600_000);
        assert_eq!(oauth_response_expires_at(&json!({"expires_in": -30}), now, 3600), now + 3_600_000);
        assert_eq!(oauth_response_expires_at(&json!({"expires_in": "x"}), now, 3600), now + 3_600_000);
        assert_eq!(oauth_response_expires_at(&json!({"expires_in": 1.5}), now, 3600), now + 1_500);
        assert_eq!(oauth_response_expires_at(&json!({"expires_in": "120"}), now, 3600), now + 120_000);
        // expires_at in seconds and milliseconds both normalize to ms and win over expires_in.
        assert_eq!(
            oauth_response_expires_at(&json!({"expires_at": 1_800_000_000, "expires_in": 5}), now, 3600),
            1_800_000_000_000
        );
        assert_eq!(
            oauth_response_expires_at(&json!({"expires_at": 1_800_000_000_123i64}), now, 3600),
            1_800_000_000_123
        );
        assert_eq!(
            oauth_response_expires_at(&json!({"expires_at": -1, "expires_in": 10}), now, 3600),
            now + 10_000
        );
    }

    #[test]
    fn child_env_os_applies_set_and_remove_over_the_process_env() {
        let env = child_env_os(
            &[("TEAMPROXY_TEST_CHILD_ENV_SET", "v".to_string())],
            &["PATH"],
        );
        assert_eq!(
            env.get(OsStr::new("TEAMPROXY_TEST_CHILD_ENV_SET")),
            Some(&OsString::from("v"))
        );
        assert!(!env.contains_key(OsStr::new("PATH")));
    }

    #[test]
    fn callback_target_url_accepts_origin_and_absolute_form_only() {
        assert_eq!(
            callback_target_url("/callback?code=a").unwrap().path(),
            "/callback"
        );
        assert_eq!(
            callback_target_url("http://localhost:1234/callback?code=a")
                .unwrap()
                .query(),
            Some("code=a")
        );
        assert!(callback_target_url("HTTPS://127.0.0.1/callback").is_some());
        assert!(callback_target_url("*").is_none());
        assert!(callback_target_url("//evil/callback").is_none());
        assert!(callback_target_url("localhost:80").is_none());
    }

    #[tokio::test]
    async fn callback_server_is_not_blocked_by_an_idle_preconnect() {
        let server = OAuthCallbackServer::start("st".to_string(), None).await.unwrap();
        let port = server.port;
        // A browser preconnect: open, send nothing, keep it open. Its handshake is done, so it is
        // ahead of the real request in the accept queue.
        let _idle = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let started = std::time::Instant::now();
        let resp = raw_http(port, b"GET /callback?code=abc&state=st HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        let code = server.wait_for_code(HANG_GUARD).await.unwrap();
        assert_eq!(code, "abc");
        // An accept loop the preconnect blocked would sit out its whole read timeout first.
        assert!(started.elapsed() < CALLBACK_READ_TIMEOUT, "preconnect stalled the accept loop");
    }

    #[tokio::test]
    async fn callback_server_accepts_absolute_form_target_and_checks_state() {
        let server = OAuthCallbackServer::start("st".to_string(), None).await.unwrap();
        let port = server.port;
        let resp = raw_http(
            port,
            format!("GET http://localhost:{port}/callback?code=xyz&state=st HTTP/1.1\r\n\r\n").as_bytes(),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert_eq!(server.wait_for_code(HANG_GUARD).await.unwrap(), "xyz");

        // A wrong state is answered 400 and does not end the login: the real callback still wins.
        let server = OAuthCallbackServer::start("st".to_string(), None).await.unwrap();
        let port = server.port;
        let resp = raw_http(port, b"GET /callback?code=xyz&state=other HTTP/1.1\r\n\r\n").await;
        assert!(resp.starts_with("HTTP/1.1 400"), "{resp}");
        let resp = raw_http(port, b"GET /callback?code=good&state=st HTTP/1.1\r\n\r\n").await;
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert_eq!(server.wait_for_code(HANG_GUARD).await.unwrap(), "good");
    }

    #[tokio::test]
    async fn forged_or_stateless_callbacks_never_consume_the_login() {
        let server = OAuthCallbackServer::start("st".to_string(), None).await.unwrap();
        let port = server.port;
        for forged in [
            // Any local page can fire these at the loopback port.
            "GET /callback?error=access_denied HTTP/1.1\r\n\r\n",
            "GET /callback?error=access_denied&state=other HTTP/1.1\r\n\r\n",
            "GET /callback?error=x&error_description=y&state= HTTP/1.1\r\n\r\n",
            "GET /callback?code=evil HTTP/1.1\r\n\r\n",
            "GET /callback?code=evil&state=ST HTTP/1.1\r\n\r\n",
        ] {
            let resp = raw_http(port, forged.as_bytes()).await;
            assert!(resp.starts_with("HTTP/1.1 400"), "{forged}: {resp}");
            let content_length: usize = resp
                .lines()
                .find_map(|l| l.strip_prefix("Content-Length: "))
                .unwrap()
                .parse()
                .unwrap();
            assert_eq!(resp.split("\r\n\r\n").nth(1).unwrap().len(), content_length);
        }
        // The provider's own error with the right state still settles the login, redacted.
        let resp = raw_http(
            port,
            b"GET /callback?error=denied&error_description=refresh_token%3Drt-leak&state=st HTTP/1.1\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        let err = server.wait_for_code(HANG_GUARD).await.unwrap_err().to_string();
        assert!(err.starts_with("OAuth error: denied"), "{err}");
        assert!(!err.contains("rt-leak"), "{err}");
    }
}
