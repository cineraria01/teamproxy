//! Provider-specific OAuth, quota, header, and CLI launch helpers for all 6 pools.

pub mod agy;
pub mod anthropic;
pub mod codex;
pub mod cursor;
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
pub fn decode_jwt_payload(token: &str) -> serde_json::Map<String, Value> {
    let Some(part) = token.split('.').nth(1) else {
        return serde_json::Map::new();
    };
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(part) else {
        return serde_json::Map::new();
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    }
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
        let code_tx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(code_tx)));
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

        let spawn_listener = |listener: TcpListener,
                              tx: std::sync::Arc<tokio::sync::Mutex<Option<oneshot::Sender<Result<String>>>>>,
                              mut shut: tokio::sync::watch::Receiver<bool>,
                              expected: String,
                              success_loc: Option<String>| {
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = shut.changed() => break,
                        res = listener.accept() => {
                            let Ok((mut stream, _)) = res else { break; };
                            let mut buf = vec![0u8; 8192];
                            let n = match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf)).await {
                                Ok(Ok(n)) if n > 0 => n,
                                _ => continue,
                            };
                            let req_str = String::from_utf8_lossy(&buf[..n]);
                            let first_line = req_str.lines().next().unwrap_or("");
                            let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                            let full_url = format!("http://localhost{target}");
                            let Ok(parsed) = Url::parse(&full_url) else {
                                let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 11\r\n\r\nBad Request").await;
                                continue;
                            };
                            if parsed.path() != "/callback" {
                                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\nNot found").await;
                                continue;
                            }
                            let params: HashMap<_, _> = parsed.query_pairs().into_owned().collect();
                            if let Some(err) = params.get("error") {
                                let desc = params.get("error_description").cloned().unwrap_or_default();
                                let body = "<html><body><h2>Authentication failed</h2><p>You can close this tab.</p></body></html>";
                                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                                let _ = stream.write_all(resp.as_bytes()).await;
                                if let Some(sender) = tx.lock().await.take() {
                                    let _ = sender.send(Err(anyhow!("OAuth error: {err} - {desc}")));
                                }
                                break;
                            }
                            if !expected.is_empty() && params.get("state").map(String::as_str) != Some(expected.as_str()) {
                                let body = "<html><body><h2>Authentication failed</h2><p>State mismatch. You can close this tab.</p></body></html>";
                                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                                let _ = stream.write_all(resp.as_bytes()).await;
                                if let Some(sender) = tx.lock().await.take() {
                                    let _ = sender.send(Err(anyhow!("OAuth state mismatch")));
                                }
                                break;
                            }
                            if let Some(code) = params.get("code").cloned() {
                                let resp = if let Some(loc) = &success_loc {
                                    format!("HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                } else {
                                    let body = "<html><body><h2>Signed in</h2><p>You can close this tab.</p></body></html>";
                                    format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                                };
                                let _ = stream.write_all(resp.as_bytes()).await;
                                if let Some(sender) = tx.lock().await.take() {
                                    let _ = sender.send(Ok(code));
                                }
                                break;
                            }
                            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\nNot found").await;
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
