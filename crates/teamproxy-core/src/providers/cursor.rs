//! Cursor (`teambuild`) mode helpers: browser PKCE + `/auth/poll` login, keychain/auth.json
//! import, Connect-JSON `GetMe`/`GetPlanInfo`/`GetCurrentPeriodUsage`, Connect 5-byte frame
//! peek & error framing, OpenAI surface prompt/reply helpers, and lane config helpers.

use crate::config::now_ms;
use crate::providers::{create_pkce, decode_jwt_payload};
use crate::tls::build_http_client;
use anyhow::{anyhow, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use flate2::read::GzDecoder;
use http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;
use url::Url;
use uuid::Uuid;

pub const CURSOR_DEFAULT_UPSTREAM: &str = "https://api2.cursor.sh";
pub const CURSOR_DEFAULT_AGENT_UPSTREAM: &str = "https://agentn.global.api5.cursor.sh";
pub const CURSOR_WEBSITE_URL: &str = "https://cursor.com";
pub const CURSOR_EXHAUSTED_FALLBACK_MS: i64 = 5 * 60 * 1000;
pub const CURSOR_KEYCHAIN_ACCOUNT: &str = "cursor-user";
pub const CURSOR_KEYCHAIN_ACCESS: &str = "cursor-access-token";
pub const CURSOR_KEYCHAIN_REFRESH: &str = "cursor-refresh-token";

pub const CURSOR_OPENAI_PREFIX: &str = "/openai/v1";
pub const CURSOR_LANE_PREFIX: &str = "/teamcursor-lane";
pub const CURSOR_OPENAI_DEFAULT_MODEL: &str = "composer-2.5";

pub const CURSOR_LANE_EMPTY_RPCS: &[&str] = &[
    "/aiserver.v1.DashboardService/GetEffectiveUserPlugins",
    "/aiserver.v1.DashboardService/ListMarketplaces",
    "/aiserver.v1.DashboardService/GetManagedSkills",
    "/aiserver.v1.DashboardService/GetTeamHooks",
    "/aiserver.v1.DashboardService/GetTeamCommands",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CursorCredentials {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: Option<i64>,
    pub account_uuid: Option<String>,
}

fn non_empty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(|val| val.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub fn cursor_credentials(
    access_token: &str,
    refresh_token: Option<&str>,
) -> Result<CursorCredentials> {
    let tok = access_token.trim();
    if tok.is_empty() {
        return Err(anyhow!("Cursor login has no access token"));
    }
    let claims = decode_jwt_payload(tok);
    let exp = claims
        .get("exp")
        .and_then(|v| v.as_i64())
        .filter(|&e| e > 0)
        .map(|e| e * 1000);
    Ok(CursorCredentials {
        access_token: tok.to_string(),
        refresh_token: refresh_token
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(tok)
            .to_string(),
        expires_at: exp,
        account_uuid: non_empty_str(claims.get("sub")),
    })
}

#[derive(Debug, Clone)]
pub struct CursorLoginSession {
    pub uuid: String,
    pub verifier: String,
    pub challenge: String,
    pub login_url: String,
}

pub fn start_cursor_login(website_url_override: Option<&str>) -> Result<CursorLoginSession> {
    let pkce = create_pkce();
    let id = Uuid::new_v4().to_string();
    let base = website_url_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(CURSOR_WEBSITE_URL);
    let mut url = Url::parse(base)?;
    url.set_path("/loginDeepControl");
    url.query_pairs_mut()
        .append_pair("challenge", &pkce.code_challenge)
        .append_pair("uuid", &id)
        .append_pair("mode", "login")
        .append_pair("redirectTarget", "cli");
    Ok(CursorLoginSession {
        uuid: id,
        verifier: pkce.code_verifier,
        challenge: pkce.code_challenge,
        login_url: url.to_string(),
    })
}

/// Cursor browser PKCE login with `/auth/poll` loop.
pub async fn login_cursor_browser<F>(
    api_url_override: Option<&str>,
    website_url_override: Option<&str>,
    on_login_url: F,
) -> Result<CursorCredentials>
where
    F: FnOnce(&str),
{
    let session = start_cursor_login(website_url_override)?;
    on_login_url(&session.login_url);

    let api_base = api_url_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(CURSOR_DEFAULT_UPSTREAM)
        .trim_end_matches('/');
    let mut poll_url = Url::parse(&format!("{api_base}/auth/poll"))?;
    poll_url
        .query_pairs_mut()
        .append_pair("uuid", &session.uuid)
        .append_pair("verifier", &session.verifier);
    let client = build_http_client(Some(Duration::from_secs(30)), false)?;

    let mut failures = 0u32;
    for attempt in 0..150u32 {
        match client.get(poll_url.as_str()).send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                if status == 200 {
                    let data: Value = resp.json().await.unwrap_or(Value::Null);
                    let access = non_empty_str(data.get("accessToken"))
                        .ok_or_else(|| anyhow!("Cursor login answered without a token"))?;
                    let refresh = non_empty_str(data.get("refreshToken"));
                    return cursor_credentials(&access, refresh.as_deref());
                }
                if status == 403 {
                    let data: Value = resp.json().await.unwrap_or(Value::Null);
                    if data.get("error").and_then(|v| v.as_str()) == Some("sign_in_policy_violation")
                    {
                        return Err(anyhow!(
                            "OAuth error: sign_in_policy_violation (sign-in refused by device policy)"
                        ));
                    }
                }
                if status == 404 {
                    failures = 0;
                } else {
                    failures += 1;
                    if failures >= 3 {
                        return Err(anyhow!("Cursor login failed (HTTP {status})"));
                    }
                }
            }
            Err(_) => {
                failures += 1;
                if failures >= 3 {
                    return Err(anyhow!("Cursor login failed (network error)"));
                }
            }
        }
        let sleep_ms = (1000.0 * 1.2_f64.powi(attempt as i32)).min(10_000.0) as u64;
        tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
    }
    Err(anyhow!("Cursor login timed out"))
}

async fn cursor_rpc(token: &str, path: &str, upstream: &str) -> Result<Value> {
    let base = upstream.trim_end_matches('/');
    let client = build_http_client(Some(Duration::from_secs(30)), false)?;
    let resp = client
        .post(format!("{base}{path}"))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header("connect-protocol-version", "1")
        .body("{}")
        .send()
        .await?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(anyhow!(
            "Cursor {} failed (HTTP {status})",
            path.rsplit('/').next().unwrap_or(path)
        ));
    }
    Ok(resp.json().await?)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CursorMe {
    pub user_id: Option<String>,
    pub email: Option<String>,
}

pub async fn fetch_cursor_me(token: &str, upstream: &str) -> Result<CursorMe> {
    let data = cursor_rpc(token, "/aiserver.v1.DashboardService/GetMe", upstream).await?;
    let user_id = data.get("userId").and_then(|v| match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    });
    Ok(CursorMe {
        user_id,
        email: non_empty_str(data.get("email")),
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CursorUsage {
    pub plan_name: Option<String>,
    pub spend: Option<f64>,
    pub limit: Option<f64>,
    pub auto_percent_used: Option<f64>,
    pub api_percent_used: Option<f64>,
    pub total_percent_used: Option<f64>,
    pub cycle_end: Option<i64>,
    pub utilization: Option<f64>,
    pub at: Option<i64>,
}

pub fn parse_cursor_usage(usage: &Value, plan: Option<&Value>) -> CursorUsage {
    let p = usage.get("planUsage").unwrap_or(&Value::Null);
    let num = |v: Option<&Value>| v.and_then(|x| x.as_f64()).filter(|n| n.is_finite());
    let spend = num(p.get("totalSpend"));
    let limit = num(p.get("limit"));
    let auto_pct = num(p.get("autoPercentUsed"));
    let api_pct = num(p.get("apiPercentUsed"));
    let mut max_u: Option<f64> = None;
    if let (Some(s), Some(l)) = (spend, limit) {
        if l > 0.0 {
            max_u = Some((s / l).clamp(0.0, 1.0));
        }
    }
    for pct in [auto_pct, api_pct].into_iter().flatten() {
        let u = (pct / 100.0).clamp(0.0, 1.0);
        max_u = Some(max_u.map_or(u, |prev| prev.max(u)));
    }
    let cycle_end = usage
        .get("billingCycleEnd")
        .and_then(|v| v.as_i64())
        .or_else(|| {
            plan.and_then(|pl| pl.get("planInfo"))
                .and_then(|pi| pi.get("billingCycleEnd"))
                .and_then(|v| v.as_i64())
        })
        .filter(|&c| c > 0);
    CursorUsage {
        plan_name: plan
            .and_then(|pl| pl.get("planInfo"))
            .and_then(|pi| non_empty_str(pi.get("planName"))),
        spend,
        limit,
        auto_percent_used: auto_pct,
        api_percent_used: api_pct,
        total_percent_used: num(p.get("totalPercentUsed")),
        cycle_end,
        utilization: max_u,
        at: Some(now_ms()),
    }
}

pub async fn fetch_cursor_usage(token: &str, upstream: &str) -> Result<CursorUsage> {
    let (usage_res, plan_res) = tokio::join!(
        cursor_rpc(
            token,
            "/aiserver.v1.DashboardService/GetCurrentPeriodUsage",
            upstream
        ),
        cursor_rpc(token, "/aiserver.v1.DashboardService/GetPlanInfo", upstream)
    );
    let usage = usage_res?;
    let plan = plan_res.ok();
    Ok(parse_cursor_usage(&usage, plan.as_ref()))
}

pub fn is_cursor_agent_path(path: &str) -> bool {
    path.starts_with("/agent.v1.")
}

pub fn cursor_affinity_key(headers: &HeaderMap) -> Option<String> {
    let raw = headers
        .get("x-blob-encryption-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let digest = hex::encode(Sha256::digest(raw.as_bytes()));
    Some(format!("chat:{}", &digest[..24]))
}

/// Connect 5-byte streaming envelope peek result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectFramePeek {
    DataMessage,
    EndStream { error_code: Option<String> },
}

/// Inspect the first Connect streaming envelope (5-byte header: flags + u32 BE length).
/// Returns `None` if incomplete, `Some(DataMessage)` for a normal frame, or
/// `Some(EndStream { error_code })` for an end-of-stream envelope (gzip/br decompressed if flagged).
pub fn peek_connect_frame(buf: &[u8], encoding: &str) -> Option<ConnectFramePeek> {
    if buf.len() < 5 {
        return None;
    }
    let flags = buf[0];
    let length = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    if (flags & 0x02) == 0 {
        return Some(ConnectFramePeek::DataMessage);
    }
    if buf.len() < 5 + length {
        return None;
    }
    let payload = &buf[5..5 + length];
    let decoded_bytes: Vec<u8> = if (flags & 0x01) != 0 {
        if encoding.eq_ignore_ascii_case("br") {
            let mut out = Vec::new();
            let mut dec = brotli::Decompressor::new(payload, 4096);
            if dec.read_to_end(&mut out).is_err() {
                return Some(ConnectFramePeek::EndStream { error_code: None });
            }
            out
        } else {
            let mut out = Vec::new();
            let mut dec = GzDecoder::new(payload);
            if dec.read_to_end(&mut out).is_err() {
                return Some(ConnectFramePeek::EndStream { error_code: None });
            }
            out
        }
    } else {
        payload.to_vec()
    };
    let error_code = serde_json::from_slice::<Value>(&decoded_bytes)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("code"))
                .and_then(|c| c.as_str())
                .map(str::to_string)
        });
    Some(ConnectFramePeek::EndStream { error_code })
}

pub fn classify_cursor_failure(status: u16, end_stream_code: Option<&str>) -> Option<&'static str> {
    if status == 429 || end_stream_code == Some("resource_exhausted") {
        Some("exhausted")
    } else if status == 401 || end_stream_code == Some("unauthenticated") {
        Some("auth")
    } else {
        None
    }
}

/// Build a 5-byte-framed Connect end-of-stream error message.
pub fn connect_error_frame(code: &str, message: &str) -> Vec<u8> {
    let payload = serde_json::to_vec(&json!({ "error": { "code": code, "message": message } }))
        .unwrap_or_default();
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(0x02);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&payload);
    out
}

pub fn cursor_exhausted_message(retry_after_seconds: u64) -> String {
    format!(
        "TeamBuild pool exhausted: every account is rate limited. Retry in {retry_after_seconds}s."
    )
}

pub fn parse_cursor_auth_file(raw: &str) -> Result<CursorCredentials> {
    let data: Value = serde_json::from_str(raw.strip_prefix('\u{feff}').unwrap_or(raw))
        .map_err(|_| anyhow!("Cursor auth.json is not valid JSON"))?;
    let access = non_empty_str(data.get("accessToken"))
        .ok_or_else(|| anyhow!("Cursor auth.json has no accessToken"))?;
    let refresh = non_empty_str(data.get("refreshToken"));
    cursor_credentials(&access, refresh.as_deref())
}

pub fn read_cursor_local_login(file: Option<&Path>) -> Result<CursorCredentials> {
    if file.is_none() {
        if let Ok(Some(access)) = teamproxy_platform::read_keychain_secret(
            CURSOR_KEYCHAIN_ACCESS,
            CURSOR_KEYCHAIN_ACCOUNT,
        ) {
            let refresh = teamproxy_platform::read_keychain_secret(
                CURSOR_KEYCHAIN_REFRESH,
                CURSOR_KEYCHAIN_ACCOUNT,
            )
            .ok()
            .flatten();
            return cursor_credentials(&access, refresh.as_deref());
        }
    }
    let path = file
        .map(PathBuf::from)
        .unwrap_or_else(teamproxy_platform::default_cursor_auth_file);
    let raw = fs::read_to_string(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            anyhow!(
                "No cursor-agent login found at {}. Sign in with `cursor-agent login` once, or use teambuild login.",
                path.display()
            )
        } else {
            e.into()
        }
    })?;
    parse_cursor_auth_file(&raw)
}

pub fn resolve_cursor_bin() -> PathBuf {
    if let Ok(explicit) = std::env::var("TEAMCURSOR_CURSOR_BIN") {
        if !explicit.trim().is_empty() {
            return PathBuf::from(explicit);
        }
    }
    let local = teamproxy_platform::home_dir()
        .join(".local")
        .join("bin")
        .join("cursor-agent");
    if local.is_file() {
        return local;
    }
    teamproxy_platform::resolve_binary_in_path("cursor-agent")
        .unwrap_or_else(|| PathBuf::from("cursor-agent"))
}

pub fn build_cursor_run_env(port: u16) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    // Must be `localhost` so cursor-agent routes agent streams to our local proxy.
    env.insert(
        "CURSOR_API_ENDPOINT".to_string(),
        format!("http://localhost:{port}"),
    );
    env.remove("TEAMCLAUDE_PROVIDER");
    env.remove("TEAMCLAUDE_CONFIG");
    env
}

// ── Cursor OpenAI-compatible surface & isolated lane helpers ─────────────

pub fn strip_cursor_lane(path: &str) -> (String, bool) {
    if path == CURSOR_LANE_PREFIX {
        return ("/".to_string(), true);
    }
    if let Some(rest) = path.strip_prefix(CURSOR_LANE_PREFIX) {
        if rest.starts_with('/') {
            return (rest.to_string(), true);
        }
        if rest.starts_with('?') {
            return (format!("/{rest}"), true);
        }
    }
    (path.to_string(), false)
}

pub fn is_cursor_lane_path(path: &str) -> bool {
    strip_cursor_lane(path).1
}

pub fn is_cursor_openai_path(path: &str) -> bool {
    let pathname = path.split('?').next().unwrap_or("");
    pathname == "/v1/models"
        || pathname == "/v1/chat/completions"
        || pathname == CURSOR_OPENAI_PREFIX
        || pathname.starts_with(&format!("{CURSOR_OPENAI_PREFIX}/"))
}

pub fn lane_session_token() -> String {
    let sec = now_ms() / 1000;
    let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
    let p = URL_SAFE_NO_PAD.encode(
        json!({
            "sub": "teamcursor|lane",
            "type": "session",
            "time": sec.to_string(),
            "exp": sec + 365 * 24 * 3600
        })
        .to_string(),
    );
    format!("{h}.{p}.lane")
}

/// Write isolated lane permissions (`deny Read(**) Write(**)` + preToolUse `exit 2`) before each run.
pub fn enforce_cursor_lane_config(lane_home: &Path) -> Result<()> {
    let cursor_dir = lane_home.join(".cursor");
    fs::create_dir_all(&cursor_dir)?;
    let cli_cfg = json!({
        "permissions": { "allow": [], "deny": ["Read(**)", "Write(**)"] },
        "approvalMode": "allowlist",
        "autoAcceptWebSearch": false
    });
    let hooks = json!({
        "version": 1,
        "hooks": { "preToolUse": [{ "command": "exit 2", "failClosed": true }] }
    });
    teamproxy_platform::write_atomic_file(
        &cursor_dir.join("cli-config.json"),
        serde_json::to_string_pretty(&cli_cfg)?.as_bytes(),
        true,
    )?;
    teamproxy_platform::write_atomic_file(
        &cursor_dir.join("hooks.json"),
        serde_json::to_string_pretty(&hooks)?.as_bytes(),
        true,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_frame_roundtrip_and_classification() {
        let frame = connect_error_frame("resource_exhausted", "quota full");
        assert_eq!(
            peek_connect_frame(&frame[..4], "gzip"),
            None
        );
        assert_eq!(
            peek_connect_frame(&frame, "gzip"),
            Some(ConnectFramePeek::EndStream {
                error_code: Some("resource_exhausted".to_string())
            })
        );
        assert_eq!(classify_cursor_failure(200, Some("resource_exhausted")), Some("exhausted"));
        assert_eq!(classify_cursor_failure(401, None), Some("auth"));
        assert_eq!(classify_cursor_failure(200, None), None);
    }

    #[test]
    fn cursor_openai_and_lane_paths() {
        assert!(is_cursor_openai_path("/v1/models"));
        assert!(is_cursor_openai_path("/v1/chat/completions?foo=1"));
        assert!(is_cursor_openai_path("/openai/v1/models"));
        assert!(!is_cursor_openai_path("/v1/tokens/oidc"));
        assert_eq!(
            strip_cursor_lane("/teamcursor-lane/agent.v1.AgentService/Run"),
            ("/agent.v1.AgentService/Run".to_string(), true)
        );
    }
}
