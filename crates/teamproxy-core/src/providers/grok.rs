//! Grok (xAI SuperGrok) mode helpers: RFC 8628 device-code login, token refresh,
//! `~/.grok/auth.json` import, `/v1/user`, `x-ratelimit-*` meter, identity header rewrite.

use crate::config::now_ms;
use crate::providers::{
    child_env_os, decode_jwt_payload, json_finite_f64, jwt_exp_ms, oauth_response_expires_at,
    RefreshError, RefreshedTokens,
};
use std::ffi::OsString;
use crate::tls::build_http_client;
use anyhow::{anyhow, Result};
use chrono::DateTime;
use http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const GROK_DEFAULT_UPSTREAM: &str = "https://cli-chat-proxy.grok.com";
pub const GROK_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
pub const GROK_ISSUER: &str = "https://auth.x.ai";
pub const GROK_TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";
pub const GROK_DEVICE_URL: &str = "https://auth.x.ai/oauth2/device/code";
pub const GROK_DEFAULT_CLIENT_VERSION: &str = "1.0.46";
pub const GROK_EXHAUSTED_FALLBACK_MS: i64 = 5 * 60 * 1000;
pub const GROK_IDENTITY_HEADERS: &[&str] =
    &["x-userid", "x-grok-user-id", "x-email", "x-teamid"];

pub fn grok_scopes() -> &'static str {
    "openid profile email offline_access grok-cli:access api:access conversations:read conversations:write workspaces:read workspaces:write"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrokCredentials {
    pub access_token: String,
    pub refresh_token: String,
    pub id_token: Option<String>,
    pub expires_at: Option<i64>,
    pub account_uuid: Option<String>,
    pub email: Option<String>,
    pub team_id: Option<String>,
    pub client_id: Option<String>,
}

fn non_empty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(|val| val.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Access-token expiry in ms: the JWT `exp`, else `fallback_ms`.
fn token_expiry_ms(access_token: &str, fallback_ms: Option<i64>) -> Option<i64> {
    jwt_exp_ms(&decode_jwt_payload(access_token)).or(fallback_ms)
}

/// Default xAI access-token lifetime when the response states none (6 h).
const GROK_DEFAULT_TOKEN_SECS: i64 = 21_600;

pub fn parse_grok_token_response(
    data: &Value,
    previous_refresh: Option<&str>,
) -> Result<GrokCredentials> {
    let access_token = non_empty_str(data.get("access_token"))
        .ok_or_else(|| anyhow!("xAI token response is missing access_token"))?;
    let refresh_token = non_empty_str(data.get("refresh_token"))
        .or_else(|| previous_refresh.filter(|s| !s.is_empty()).map(str::to_string))
        .ok_or_else(|| anyhow!("xAI token response is missing refresh_token"))?;
    let claims = decode_jwt_payload(&access_token);
    let fallback = oauth_response_expires_at(data, now_ms(), GROK_DEFAULT_TOKEN_SECS);
    Ok(GrokCredentials {
        expires_at: token_expiry_ms(&access_token, Some(fallback)),
        account_uuid: non_empty_str(claims.get("sub"))
            .or_else(|| non_empty_str(claims.get("principal_id"))),
        email: non_empty_str(claims.get("email")),
        team_id: non_empty_str(claims.get("team_id")),
        id_token: non_empty_str(data.get("id_token")),
        access_token,
        refresh_token,
        client_id: None,
    })
}

pub fn parse_grok_auth_file(raw: &str, client_id: &str) -> Result<GrokCredentials> {
    let data: Value = serde_json::from_str(raw.strip_prefix('\u{feff}').unwrap_or(raw))
        .map_err(|_| anyhow!("grok auth.json is not valid JSON"))?;
    let obj = data
        .as_object()
        .ok_or_else(|| anyhow!("grok auth.json is not a JSON object"))?;
    let entries: Vec<(&String, &serde_json::Map<String, Value>)> = obj
        .iter()
        .filter_map(|(k, v)| {
            let m = v.as_object()?;
            non_empty_str(m.get("key"))?;
            Some((k, m))
        })
        .collect();
    let chosen = entries
        .iter()
        .find(|(k, v)| {
            k.ends_with(&format!("::{client_id}"))
                || v.get("oidc_client_id").and_then(|x| x.as_str()) == Some(client_id)
        })
        .or_else(|| (entries.len() == 1).then(|| &entries[0]))
        .ok_or_else(|| anyhow!("grok auth.json has no login for client {client_id}"))?;

    let (entry_key, login) = chosen;
    let key_client = entry_key
        .rsplit_once("::")
        .map(|(_, c)| c.trim())
        .filter(|s| !s.is_empty());
    let oidc_client = login
        .get("oidc_client_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    for candidate in [oidc_client, key_client].into_iter().flatten() {
        if candidate != client_id {
            return Err(anyhow!(
                "grok auth.json holds a login for OAuth client {candidate}, not {client_id}; set grokOAuthClientId or use teamgrok login"
            ));
        }
    }
    let access_token = non_empty_str(login.get("key")).unwrap();
    let refresh_token = non_empty_str(login.get("refresh_token"))
        .ok_or_else(|| anyhow!("grok auth.json login has no refresh_token"))?;
    let claims = decode_jwt_payload(&access_token);
    let fallback_exp = login.get("expires_at").and_then(|v| match v {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite() && *f > 0.0).map(|f| {
            let n = f.floor() as i64;
            if n < 1_000_000_000_000 {
                n.saturating_mul(1000)
            } else {
                n
            }
        }),
        Value::String(s) => DateTime::parse_from_rfc3339(s.trim())
            .ok()
            .map(|dt| dt.timestamp_millis()),
        _ => None,
    });
    Ok(GrokCredentials {
        expires_at: token_expiry_ms(&access_token, fallback_exp),
        account_uuid: non_empty_str(login.get("user_id"))
            .or_else(|| non_empty_str(claims.get("sub"))),
        email: non_empty_str(login.get("email")).or_else(|| non_empty_str(claims.get("email"))),
        team_id: non_empty_str(login.get("team_id"))
            .or_else(|| non_empty_str(claims.get("team_id"))),
        client_id: Some(
            oidc_client
                .unwrap_or(client_id)
                .to_string(),
        ),
        access_token,
        refresh_token,
        id_token: None,
    })
}

pub fn grok_auth_file_path() -> PathBuf {
    if let Ok(gh) = std::env::var("GROK_HOME") {
        if !gh.trim().is_empty() {
            return PathBuf::from(gh).join("auth.json");
        }
    }
    teamproxy_platform::home_dir().join(".grok").join("auth.json")
}

pub fn read_grok_auth_file(path: Option<&Path>, client_id: Option<&str>) -> Result<GrokCredentials> {
    let p = path
        .map(PathBuf::from)
        .unwrap_or_else(grok_auth_file_path);
    let raw = fs::read_to_string(&p).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            anyhow!(
                "No grok login at {}. Sign in with `grok` once, or use teamgrok login.",
                p.display()
            )
        } else {
            e.into()
        }
    })?;
    let cid = client_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(GROK_CLIENT_ID);
    parse_grok_auth_file(&raw, cid)
}

pub async fn refresh_grok_access_token(
    refresh_token: &str,
    client_id: Option<&str>,
    token_url_override: Option<&str>,
) -> std::result::Result<RefreshedTokens, RefreshError> {
    let url = token_url_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(GROK_TOKEN_URL);
    let cid = client_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(GROK_CLIENT_ID);
    let client = build_http_client(Some(Duration::from_secs(30)), false)
        .map_err(|e| RefreshError::new(e.to_string()))?;
    let resp = client
        .post(url)
        .header("accept", "application/json")
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", cid),
        ])
        .send()
        .await
        .map_err(|e| RefreshError::new(format!("xAI token refresh failed: {e}")))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let data: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        let code = data.get("error").and_then(|v| v.as_str());
        return Err(RefreshError {
            message: format!(
                "xAI token refresh failed ({status}{})",
                code.map(|c| format!(" {c}")).unwrap_or_default()
            ),
            terminal_authentication: code == Some("invalid_grant"),
            invalid_client: false,
            status: Some(status),
        });
    }
    let creds = parse_grok_token_response(&data, Some(refresh_token))
        .map_err(|e| RefreshError::new(e.to_string()))?;
    // A refresh carries tokens only: the account's identity (`account_uuid` from `/v1/user`,
    // email, team) is never re-derived from the new JWT, whose `sub` can differ from it.
    Ok(RefreshedTokens {
        access_token: creds.access_token,
        refresh_token: Some(creds.refresh_token),
        id_token: creds.id_token,
        account_id: None,
        email: None,
        plan_type: None,
        expires_at: creds.expires_at,
    })
}

/// RFC 8628 xAI device-code flow.
pub async fn login_grok_device<F>(
    client_id: Option<&str>,
    device_url_override: Option<&str>,
    token_url_override: Option<&str>,
    on_device_code: F,
) -> Result<GrokCredentials>
where
    F: FnOnce(&str, &str),
{
    let cid = client_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(GROK_CLIENT_ID);
    let device_url = device_url_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(GROK_DEVICE_URL);
    let token_url = token_url_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(GROK_TOKEN_URL);

    let client = build_http_client(Some(Duration::from_secs(30)), false)?;
    let start_resp = client
        .post(device_url)
        .header("accept", "application/json")
        .form(&[("client_id", cid), ("scope", grok_scopes())])
        .send()
        .await?;
    let start_status = start_resp.status().as_u16();
    let device: Value = start_resp.json().await.unwrap_or(Value::Null);
    let device_code = non_empty_str(device.get("device_code"));
    let user_code = non_empty_str(device.get("user_code"));
    let (true, Some(device_code), Some(user_code)) =
        ((200..300).contains(&start_status), device_code, user_code)
    else {
        let code = device
            .get("error")
            .and_then(|v| v.as_str())
            .map(|c| format!(" {c}"))
            .unwrap_or_default();
        return Err(anyhow!("xAI device authorization failed ({start_status}{code})"));
    };
    let verify_url = non_empty_str(device.get("verification_uri_complete"))
        .or_else(|| non_empty_str(device.get("verification_uri")))
        .unwrap_or_else(|| format!("https://accounts.x.ai/oauth2/device?user_code={user_code}"));
    on_device_code(&verify_url, &user_code);

    // RFC 8628 interval: at least 1 s (a zero/negative/garbage value never busy-polls).
    let mut interval = Duration::from_secs_f64(
        json_finite_f64(device.get("interval"))
            .map(|v| v.max(1.0))
            .unwrap_or(5.0)
            .min(3600.0),
    );
    let expires_in = json_finite_f64(device.get("expires_in"))
        .filter(|v| *v > 0.0)
        .unwrap_or(1800.0)
        .min(86_400.0);
    let deadline = Instant::now() + Duration::from_secs_f64(expires_in);

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!("xAI device login timed out (expired_token)"));
        }
        tokio::time::sleep(interval.min(remaining)).await;
        let poll = match client
            .post(token_url)
            .header("accept", "application/json")
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("device_code", device_code.as_str()),
                ("client_id", cid),
            ])
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => continue,
        };
        let status = poll.status().as_u16();
        let data: Value = poll.json().await.unwrap_or(Value::Null);
        if (200..300).contains(&status) {
            return parse_grok_token_response(&data, None);
        }
        if status >= 500 {
            continue;
        }
        match data.get("error").and_then(|v| v.as_str()) {
            Some("authorization_pending") => continue,
            Some("slow_down") => {
                interval += Duration::from_secs(5);
                continue;
            }
            Some("expired_token") => {
                return Err(anyhow!("xAI device login timed out (expired_token)"));
            }
            Some("access_denied") => {
                return Err(anyhow!("OAuth error: access_denied (the sign-in was refused)"));
            }
            other => {
                return Err(anyhow!(
                    "xAI device login failed ({status}{})",
                    other.map(|c| format!(" {c}")).unwrap_or_default()
                ));
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrokUser {
    pub user_id: Option<String>,
    pub email: Option<String>,
    pub team_id: Option<String>,
    pub tier: Option<String>,
    pub has_grok_code_access: Option<bool>,
}

/// `<upstream>/v1/user?include=subscription`; a blank upstream means the default xAI proxy.
fn grok_user_url(upstream: &str) -> String {
    let base = Some(upstream.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(GROK_DEFAULT_UPSTREAM)
        .trim_end_matches('/');
    format!("{base}/v1/user?include=subscription")
}

pub async fn fetch_grok_user(
    access_token: &str,
    upstream: &str,
    client_version: Option<&str>,
) -> Result<GrokUser> {
    let ver = client_version
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(GROK_DEFAULT_CLIENT_VERSION);
    let client = build_http_client(Some(Duration::from_secs(30)), false)?;
    let resp = client
        .get(grok_user_url(upstream))
        .header("authorization", format!("Bearer {access_token}"))
        .header("accept", "application/json")
        .header("x-grok-client-version", ver)
        .send()
        .await?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(anyhow!("xAI user lookup failed (HTTP {status})"));
    }
    let data: Value = resp.json().await?;
    Ok(GrokUser {
        user_id: non_empty_str(data.get("userId")),
        email: non_empty_str(data.get("email")),
        team_id: non_empty_str(data.get("teamId")),
        tier: non_empty_str(data.get("subscriptionTier")),
        has_grok_code_access: data.get("hasGrokCodeAccess").and_then(|v| v.as_bool()),
    })
}

pub fn is_grok_inference_path(url: &str) -> bool {
    let p = url.split('?').next().unwrap_or("");
    p == "/v1/responses"
        || p.starts_with("/v1/responses/")
        || p == "/v1/chat/completions"
        || p.starts_with("/v1/chat/completions/")
        || p == "/v1/messages"
        || p.starts_with("/v1/messages/")
}

pub fn grok_affinity_key(url: &str, headers: &HeaderMap) -> Option<String> {
    if let Some(s) = headers
        .get("x-grok-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(format!("session:{s}"));
    }
    if let Some(c) = headers
        .get("x-grok-conv-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(format!("conv:{c}"));
    }
    let path = url.split('?').next().unwrap_or("");
    let rest = path.strip_prefix("/v1/sessions/")?;
    let id = rest.split('/').next().filter(|s| !s.is_empty())?;
    // decodeURIComponent: a malformed %-escape or non-UTF-8 result keys on the raw id.
    let decoded = percent_decode_utf8(id).unwrap_or_else(|| id.to_string());
    Some(format!("session:{decoded}"))
}

/// Strict `decodeURIComponent`: `None` on a malformed `%XX` escape or invalid UTF-8.
fn percent_decode_utf8(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = raw
                .get(i + 1..i + 3)
                .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrokRateLimit {
    pub requests_limit: Option<i64>,
    pub requests_remaining: Option<i64>,
    pub tokens_limit: Option<i64>,
    pub tokens_remaining: Option<i64>,
    pub utilization: Option<f64>,
    pub at: Option<i64>,
}

pub fn parse_grok_rate_limit(headers: &HeaderMap) -> Option<GrokRateLimit> {
    let get = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<i64>().ok())
    };
    let rl = GrokRateLimit {
        requests_limit: get("x-ratelimit-limit-requests"),
        requests_remaining: get("x-ratelimit-remaining-requests"),
        tokens_limit: get("x-ratelimit-limit-tokens"),
        tokens_remaining: get("x-ratelimit-remaining-tokens"),
        utilization: None,
        at: Some(now_ms()),
    };
    if rl.requests_limit.is_none()
        && rl.requests_remaining.is_none()
        && rl.tokens_limit.is_none()
        && rl.tokens_remaining.is_none()
    {
        return None;
    }
    let mut max_used: Option<f64> = None;
    for (lim, rem) in [
        (rl.requests_limit, rl.requests_remaining),
        (rl.tokens_limit, rl.tokens_remaining),
    ] {
        if let (Some(l), Some(r)) = (lim, rem) {
            if l > 0 {
                let u = (1.0 - (r as f64 / l as f64)).clamp(0.0, 1.0);
                max_used = Some(max_used.map_or(u, |prev| prev.max(u)));
            }
        }
    }
    Some(GrokRateLimit {
        utilization: max_used,
        ..rl
    })
}

/// Rewrite Grok identity headers present on a request to the selected pool account's identity.
/// Drops any identity header the account lacks instead of leaking the local login's value.
pub fn rewrite_grok_identity_headers(
    headers: &mut HeaderMap,
    account_uuid: Option<&str>,
    email: Option<&str>,
    team_id: Option<&str>,
) {
    let mapping: [(&str, Option<&str>); 4] = [
        ("x-userid", account_uuid),
        ("x-grok-user-id", account_uuid),
        ("x-email", email),
        ("x-teamid", team_id),
    ];
    for (name, val) in mapping {
        if headers.contains_key(name) {
            headers.remove(name);
            if let Some(v) = val.map(str::trim).filter(|s| !s.is_empty()) {
                if let (Ok(hk), Ok(hv)) = (
                    http::header::HeaderName::from_bytes(name.as_bytes()),
                    http::header::HeaderValue::from_str(v),
                ) {
                    headers.insert(hk, hv);
                }
            }
        }
    }
}

pub fn grok_exhausted_body(retry_after_seconds: u64) -> Value {
    json!({
        "error": format!("TeamGrok pool exhausted: every account is rate limited. Retry in {retry_after_seconds}s.")
    })
}

pub fn resolve_grok_bin() -> PathBuf {
    if let Ok(explicit) = std::env::var("TEAMGROK_GROK_BIN") {
        if !explicit.trim().is_empty() {
            return PathBuf::from(explicit);
        }
    }
    let home = teamproxy_platform::home_dir();
    let grok_home = std::env::var_os("GROK_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".grok"));
    let p1 = grok_home.join("bin").join("grok");
    if p1.is_file() {
        return p1;
    }
    let p2 = home.join(".local").join("bin").join("grok");
    if p2.is_file() {
        return p2;
    }
    teamproxy_platform::resolve_binary_in_path("grok").unwrap_or_else(|| PathBuf::from("grok"))
}

/// `grok run` env: the user's own (non-UTF-8 entries kept), backend pointed at the proxy, and the
/// pool selectors dropped so a pool CLI grok spawns is not pointed at the TeamGrok config.
pub fn build_grok_run_env(port: u16) -> HashMap<OsString, OsString> {
    child_env_os(
        &[(
            "GROK_CLI_CHAT_PROXY_BASE_URL",
            format!("http://127.0.0.1:{port}/v1"),
        )],
        &["TEAMCLAUDE_PROVIDER", "TEAMCLAUDE_CONFIG"],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_grok_auth_file_treats_blank_client_id_as_default() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("auth.json");
        let body = serde_json::json!({
            format!("grok::{GROK_CLIENT_ID}"): {
                "key": "at", "refresh_token": "rt", "oidc_client_id": GROK_CLIENT_ID
            }
        });
        fs::write(&p, body.to_string()).unwrap();
        let creds = read_grok_auth_file(Some(&p), Some("  ")).unwrap();
        assert_eq!(creds.client_id.as_deref(), Some(GROK_CLIENT_ID));
    }

    use crate::providers::test_support::{fake_jwt, spawn_mock, MockResponse};

    #[tokio::test]
    async fn refresh_never_rewrites_the_account_identity_from_the_jwt() {
        let access = fake_jwt(&json!({ "sub": "jwt-sub", "email": "jwt@example.com", "exp": 1_800_000_000 }));
        let body = json!({ "access_token": access, "expires_in": 3600 }).to_string();
        let mock = spawn_mock(move |_| MockResponse::json(200, body.clone())).await;
        let t = refresh_grok_access_token("rt-1", None, Some(&mock.url("/oauth2/token")))
            .await
            .unwrap();
        assert_eq!(t.account_id, None);
        assert_eq!(t.email, None);
        assert_eq!(t.refresh_token.as_deref(), Some("rt-1"));
        assert_eq!(t.expires_at, Some(1_800_000_000_000));
        let reqs = mock.requests.lock().unwrap();
        assert_eq!(reqs[0].method, "POST");
        assert!(reqs[0].body.contains("grant_type=refresh_token"));
    }

    #[test]
    fn token_response_expiry_skips_non_positive_expires_in() {
        let before = now_ms();
        let creds = parse_grok_token_response(
            &json!({ "access_token": "opaque", "refresh_token": "r", "expires_in": -10 }),
            None,
        )
        .unwrap();
        assert!(creds.expires_at.unwrap() >= before + 21_600_000);
    }

    #[test]
    fn affinity_key_percent_decodes_the_session_segment() {
        let h = HeaderMap::new();
        assert_eq!(
            grok_affinity_key("/v1/sessions/a%20b%2Fc/turns", &h).as_deref(),
            Some("session:a b/c")
        );
        assert_eq!(
            grok_affinity_key("/v1/sessions/%E2%9C%93?x=1", &h).as_deref(),
            Some("session:\u{2713}")
        );
        // Malformed escapes and invalid UTF-8 key on the raw id.
        assert_eq!(grok_affinity_key("/v1/sessions/bad%zz", &h).as_deref(), Some("session:bad%zz"));
        assert_eq!(grok_affinity_key("/v1/sessions/x%+1", &h).as_deref(), Some("session:x%+1"));
        assert_eq!(grok_affinity_key("/v1/sessions/%FF", &h).as_deref(), Some("session:%FF"));
        assert_eq!(grok_affinity_key("/v1/other", &h), None);
    }

    #[test]
    fn user_lookup_falls_back_to_the_default_upstream_when_blank() {
        assert_eq!(
            grok_user_url("  "),
            format!("{GROK_DEFAULT_UPSTREAM}/v1/user?include=subscription")
        );
        assert_eq!(
            grok_user_url("http://127.0.0.1:9/"),
            "http://127.0.0.1:9/v1/user?include=subscription"
        );
    }

    #[tokio::test]
    async fn device_login_rejects_a_non_2xx_start_even_with_codes() {
        let mock = spawn_mock(|_| {
            MockResponse::json(500, r#"{"device_code":"d","user_code":"u","error":"server_error"}"#)
        })
        .await;
        let err = login_grok_device(None, Some(&mock.url("/device")), Some(&mock.url("/token")), |_, _| {
            panic!("no code must be shown for a failed start")
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("(500 server_error)"), "{err}");
    }

    #[tokio::test]
    async fn device_login_clamps_a_negative_interval_to_one_second() {
        let access = fake_jwt(&json!({ "sub": "s" }));
        let token_body = json!({ "access_token": access, "refresh_token": "r" }).to_string();
        let mock = spawn_mock(move |req| {
            if req.target == "/device" {
                MockResponse::json(200, r#"{"device_code":"d","user_code":"u","interval":-7,"expires_in":60}"#)
            } else {
                MockResponse::json(200, token_body.clone())
            }
        })
        .await;
        let started = Instant::now();
        let creds = login_grok_device(None, Some(&mock.url("/device")), Some(&mock.url("/token")), |_, _| {})
            .await
            .unwrap();
        let waited = started.elapsed();
        assert_eq!(creds.refresh_token, "r");
        assert!(waited >= Duration::from_millis(900) && waited < Duration::from_secs(4), "{waited:?}");
    }

    #[test]
    fn run_env_points_grok_at_the_proxy_and_drops_pool_selectors() {
        let env = build_grok_run_env(3459);
        assert_eq!(
            env.get(std::ffi::OsStr::new("GROK_CLI_CHAT_PROXY_BASE_URL")),
            Some(&OsString::from("http://127.0.0.1:3459/v1"))
        );
        assert!(!env.contains_key(std::ffi::OsStr::new("TEAMCLAUDE_PROVIDER")));
    }
}
