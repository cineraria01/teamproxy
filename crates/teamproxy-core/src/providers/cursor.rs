//! Cursor (`teambuild`) mode helpers: browser PKCE + `/auth/poll` login, keychain/auth.json
//! import, Connect-JSON `GetMe`/`GetPlanInfo`/`GetCurrentPeriodUsage`, Connect 5-byte frame
//! peek & error framing, OpenAI surface prompt/reply helpers, and lane config helpers.

use crate::config::now_ms;
use crate::providers::{child_env_os, create_pkce, decode_jwt_payload, json_finite_f64, jwt_exp_ms};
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
use std::ffi::OsString;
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
    let exp = jwt_exp_ms(&claims);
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
        return Err(super::LookupStatusError {
            what: format!("Cursor {}", path.rsplit('/').next().unwrap_or(path)),
            status,
        }
        .into());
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
    // Connect-JSON carries int64/uint64 fields as strings (`"billingCycleEnd": "1794850584000"`).
    let num = json_finite_f64;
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
    let cycle_end = num(usage.get("billingCycleEnd"))
        .or_else(|| {
            num(plan
                .and_then(|pl| pl.get("planInfo"))
                .and_then(|pi| pi.get("billingCycleEnd")))
        })
        .filter(|&c| c > 0.0)
        .map(|c| c as i64);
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
    // `5 + length` cannot wrap on a 32-bit `usize` with a hostile u32 length.
    let end = 5usize.checked_add(length)?;
    if buf.len() < end {
        return None;
    }
    let payload = &buf[5..end];
    let decoded_bytes: Vec<u8> = if (flags & 0x01) != 0 {
        let decoded = if encoding.eq_ignore_ascii_case("br") {
            read_capped(brotli::Decompressor::new(payload, 4096))
        } else {
            read_capped(GzDecoder::new(payload))
        };
        match decoded {
            Some(out) => out,
            None => return Some(ConnectFramePeek::EndStream { error_code: None }),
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

/// Largest decompressed end-of-stream payload `peek_connect_frame` reads (an error JSON is a few
/// hundred bytes; a compression bomb must not inflate into memory).
pub const CONNECT_END_STREAM_MAX_DECODED: u64 = 1024 * 1024;

/// Decompress at most `CONNECT_END_STREAM_MAX_DECODED` bytes; `None` on a decode error or when the
/// payload inflates past the cap (the frame is then an end-of-stream with no readable code).
fn read_capped(reader: impl Read) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    reader
        .take(CONNECT_END_STREAM_MAX_DECODED + 1)
        .read_to_end(&mut out)
        .ok()?;
    (out.len() as u64 <= CONNECT_END_STREAM_MAX_DECODED).then_some(out)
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

/// The Cursor CLI binary: `TEAMBUILD_CURSOR_BIN` / legacy `TEAMCURSOR_CURSOR_BIN` → platform
/// default install dirs → `PATH` (`cursor-agent`, then `agent`) → the newest standalone build when
/// those names lead to the Grok unified build → bare `cursor-agent` (the shared rule in
/// [`crate::cli_tools::resolve_external_cli_bin`]). `Err` when only the unified build is there:
/// nothing may be launched then.
pub fn resolve_cursor_bin() -> Result<PathBuf, crate::cli_tools::UnifiedCliOnly> {
    let spec = crate::cli_tools::external_cli_for_pool(crate::config::PoolKind::Cursor)
        .expect("the Cursor pool has an external CLI spec");
    crate::cli_tools::resolve_external_cli_bin(spec)
}

/// `cursor run` env: the user's own (raw OS strings, so a non-UTF-8 variable never panics),
/// backend pointed at the proxy. The host must be `localhost` — with an IP, cursor-agent sends
/// inference straight to Cursor.
pub fn build_cursor_run_env(port: u16) -> HashMap<OsString, OsString> {
    let mut env = child_env_os(
        &[("CURSOR_API_ENDPOINT", format!("http://localhost:{port}"))],
        &["TEAMCLAUDE_PROVIDER", "TEAMCLAUDE_CONFIG"],
    );
    env.insert(OsString::from("CURSOR_WEBSITE_URL"), cursor_cli_website_url());
    env
}

/// The `CURSOR_WEBSITE_URL` cursor-agent needs beside the proxy's endpoint: given an endpoint it
/// does not know and no web address, it opens its own login page on that endpoint (a 404). One
/// the user has set stays as it is.
pub fn cursor_cli_website_url() -> OsString {
    std::env::var_os("CURSOR_WEBSITE_URL")
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| OsString::from(CURSOR_WEBSITE_URL))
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

/// The pathname of an OpenAI-surface request: query dropped, one trailing slash folded
/// (`/v1/models/` is `/v1/models`).
pub fn cursor_openai_pathname(path: &str) -> &str {
    let pathname = path.split('?').next().unwrap_or("");
    match pathname.strip_suffix('/') {
        Some(rest) if !rest.is_empty() => rest,
        _ => pathname,
    }
}

pub fn is_cursor_openai_path(path: &str) -> bool {
    let pathname = cursor_openai_pathname(path);
    pathname == "/v1/models"
        || pathname == "/v1/chat/completions"
        || pathname == CURSOR_OPENAI_PREFIX
        || pathname.starts_with(&format!("{CURSOR_OPENAI_PREFIX}/"))
}

/// An unsigned session-JWT look-alike for the lane's children: the proxy swaps every bearer for the account's.
pub fn lane_session_token() -> String {
    lane_session_token_at(now_ms())
}

/// `lane_session_token` for a given clock (epoch ms).
pub fn lane_session_token_at(now: i64) -> String {
    #[derive(Serialize)]
    struct Claims<'a> {
        sub: &'a str,
        #[serde(rename = "type")]
        kind: &'a str,
        time: String,
        exp: i64,
    }
    let sec = now.div_euclid(1000);
    let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
    let claims = Claims {
        sub: "teamcursor|lane",
        kind: "session",
        time: sec.to_string(),
        exp: sec + 365 * 24 * 3600,
    };
    let p = URL_SAFE_NO_PAD.encode(serde_json::to_string(&claims).unwrap_or_default());
    format!("{h}.{p}.lane")
}

/// The lane's API-key exchange (cursor-agent trades `CURSOR_API_KEY` for a session token here).
pub const CURSOR_LANE_EXCHANGE_PATH: &str = "/auth/exchange_user_api_key";

/// cursor-agent's hidden switches: no language server (an `npx typescript-language-server` per run,
/// 5–50 s), no indexing, no self-update, no workspace rules.
pub const CURSOR_LANE_FLAGS: &[&str] = &[
    "--disable-codebase-ref",
    "--disable-indexing",
    "--disable-auto-update",
    "--disable-project-configs",
];

/// Lane chats and transcripts (they hold the prompts) are dropped after this long.
pub const CURSOR_LANE_CHAT_KEEP_MS: i64 = 60 * 60 * 1000;

/// The lane's own home and workspace (see `prepare_cursor_lane_home`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorLaneHome {
    pub home: PathBuf,
    pub workspace: PathBuf,
}

/// The lane's own home: cursor-agent's settings, chats and caches live here, never in the user's
/// `~/.cursor`, so the user's hooks, MCP servers and plugins stay out and the user's local login is
/// not needed. Called before every run (the folder may have been deleted while the proxy was idle).
pub fn prepare_cursor_lane_home(dir: &Path) -> Result<CursorLaneHome> {
    let home = dir.join("home");
    let workspace = dir.join("workspace");
    // Owner-only (0700): chats and transcripts under it hold the prompts.
    for path in [
        dir.to_path_buf(),
        home.clone(),
        workspace.clone(),
        home.join(".config"),
        home.join(".cache"),
        home.join(".local").join("share"),
        home.join(".local").join("state"),
    ] {
        teamproxy_platform::create_private_dir_all(&path)?;
    }
    let readme = dir.join("README.txt");
    if !readme.exists() {
        teamproxy_platform::write_atomic_file(
            &readme,
            b"teambuild OpenAI lane: cursor-agent home for /v1 (and /openai/v1) requests. Safe to delete while the proxy is idle (the next request rebuilds it).\n",
            false,
        )?;
    }
    Ok(CursorLaneHome { home, workspace })
}

fn write_if_changed(path: &Path, text: &str) -> Result<()> {
    if fs::read_to_string(path).ok().as_deref() == Some(text) {
        return Ok(());
    }
    teamproxy_platform::write_atomic_file(path, text.as_bytes(), true)
}

/// Every local tool family the lane's cursor-agent could reach, denied outright: file reads and
/// writes (relative and absolute globs), shell/bash, grep/glob, web fetch, and MCP tools.
pub const CURSOR_LANE_DENY: [&str; 10] = [
    "Read(**)",
    "Write(**)",
    "Shell(**)",
    "Bash(**)",
    "Read(/**)",
    "Write(/**)",
    "Grep(**)",
    "Glob(**)",
    "WebFetch(**)",
    "MCP(**)",
];

/// Keep the lane's tool fence in place before every run (cursor-agent keeps what it finds there):
/// - `$XDG_CONFIG_HOME/cursor/cli-config.json` (= `CURSOR_CONFIG_DIR`): the lane permissions
///   ([`CURSOR_LANE_DENY`], empty allowlist), `approvalMode: allowlist`, `autoAcceptWebSearch: false`, and
///   `useHttp1ForAgent: false` so the agent stream stays on h2 (streamed, not buffered); other keys
///   cursor-agent wrote there are kept.
/// - `~/.cursor/hooks.json`: a preToolUse hook that blocks every local tool (exit 2, fail closed).
pub fn enforce_cursor_lane_config(lane_home: &Path) -> Result<()> {
    let config_dir = lane_home.join(".config").join("cursor");
    let config_path = config_dir.join("cli-config.json");
    let mut config = match fs::read_to_string(&config_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
    {
        Some(Value::Object(existing)) => existing,
        _ => serde_json::Map::new(),
    };
    config.entry("version").or_insert(json!(1));
    config.insert(
        "permissions".to_string(),
        json!({ "allow": [], "deny": CURSOR_LANE_DENY }),
    );
    config.insert("approvalMode".to_string(), json!("allowlist"));
    config.insert("autoAcceptWebSearch".to_string(), json!(false));
    config.insert("useHttp1ForAgent".to_string(), json!(false));
    teamproxy_platform::create_private_dir_all(&config_dir)?;
    write_if_changed(
        &config_path,
        &format!("{}\n", serde_json::to_string_pretty(&Value::Object(config))?),
    )?;
    let hooks = json!({
        "version": 1,
        "hooks": { "preToolUse": [{ "command": "exit 2", "failClosed": true }] }
    });
    let cursor_dir = lane_home.join(".cursor");
    teamproxy_platform::create_private_dir_all(&cursor_dir)?;
    write_if_changed(
        &cursor_dir.join("hooks.json"),
        &format!("{}\n", serde_json::to_string_pretty(&hooks)?),
    )
}

/// Drop the lane's chats and transcripts older than `keep_ms`. cursor-agent keeps one of each per
/// run (they hold the prompts): `$XDG_CONFIG_HOME/cursor/chats/<workspace hash>/<chat>` and
/// `~/.cursor/projects/<workspace>/agent-transcripts/<chat>`.
pub fn prune_cursor_lane_chats(home: &Path, now: i64, keep_ms: i64) {
    fn children(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
            .unwrap_or_default()
    }
    let mut runs: Vec<PathBuf> = children(&home.join(".config").join("cursor").join("chats"))
        .iter()
        .flat_map(|d| children(d))
        .collect();
    runs.extend(
        children(&home.join(".cursor").join("projects"))
            .iter()
            .flat_map(|p| children(&p.join("agent-transcripts"))),
    );
    for path in runs {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue; // raced with another run
        };
        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(now);
        if now - modified_ms > keep_ms {
            let _ = if meta.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
        }
    }
}

/// Parent variables a lane child keeps (case-insensitive; `LC_*` by prefix); everything else is
/// dropped. cursor-agent reads 100+ `CURSOR_*` / `AGENT_CLI_*` switches and `CURSOR_CONFIG_DIR` /
/// `CURSOR_DATA_DIR` win over HOME and XDG, so inherited they would move the lane's fence elsewhere.
/// No `*_proxy`: the lane only needs the localhost endpoint, and cursor-agent sends it through an
/// HTTP(S)_PROXY even when NO_PROXY lists localhost.
pub const CURSOR_LANE_ENV_KEEP: &[&str] = &[
    "path", "tmpdir", "tmp", "temp", "lang", "language", "tz", "user", "logname", "shell",
    "node_extra_ca_certs", "ssl_cert_file", "ssl_cert_dir", "systemroot", "systemdrive", "windir",
    "comspec", "pathext", "programdata", "programfiles", "programfiles(x86)", "programw6432",
    "number_of_processors", "processor_architecture", "os", "username", "computername",
];

/// A lane child's whole environment: the whitelisted parent variables (raw OS strings; a key that
/// is not UTF-8 matches nothing and is dropped) plus the lane's own home, endpoint and per-process
/// API key. `AGENT_CLI_CREDENTIAL_STORE=memory` keeps the exchanged lane token off the OS keychain
/// (on macOS the default store blocks 30 s on a "Keychain Not Found" dialog in the lane home).
pub fn cursor_lane_env<I>(
    parent: I,
    port: u16,
    home: &Path,
    api_key: &str,
    windows: bool,
) -> Vec<(OsString, OsString)>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut child: Vec<(OsString, OsString)> = parent
        .into_iter()
        .filter(|(key, _)| {
            key.to_str().is_some_and(|k| {
                let lower = k.to_ascii_lowercase();
                CURSOR_LANE_ENV_KEEP.contains(&lower.as_str()) || lower.starts_with("lc_")
            })
        })
        .collect();
    let path = |p: PathBuf| p.into_os_string();
    let mut set = vec![
        ("HOME", path(home.to_path_buf())),
        ("XDG_CONFIG_HOME", path(home.join(".config"))),
        ("XDG_CACHE_HOME", path(home.join(".cache"))),
        ("XDG_DATA_HOME", path(home.join(".local").join("share"))),
        ("XDG_STATE_HOME", path(home.join(".local").join("state"))),
        ("CURSOR_CONFIG_DIR", path(home.join(".config").join("cursor"))),
        ("CURSOR_DATA_DIR", path(home.join(".cursor"))),
        (
            "CURSOR_API_ENDPOINT",
            OsString::from(format!("http://localhost:{port}{CURSOR_LANE_PREFIX}")),
        ),
        ("CURSOR_API_KEY", OsString::from(api_key)),
        ("AGENT_CLI_CREDENTIAL_STORE", OsString::from("memory")),
        ("DIRENV_DISABLE", OsString::from("1")),
        ("NO_COLOR", OsString::from("1")),
    ];
    if windows {
        set.push(("USERPROFILE", path(home.to_path_buf())));
        set.push(("APPDATA", path(home.join("AppData").join("Roaming"))));
        set.push(("LOCALAPPDATA", path(home.join("AppData").join("Local"))));
    }
    for (key, value) in set {
        child.retain(|(k, _)| k.as_os_str() != key);
        child.push((OsString::from(key), value));
    }
    child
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
    }

    #[test]
    fn cursor_openai_path_folds_one_trailing_slash() {
        assert!(is_cursor_openai_path("/v1/models/"));
        assert!(is_cursor_openai_path("/v1/chat/completions/?stream=1"));
        assert!(is_cursor_openai_path("/openai/v1/"));
        assert_eq!(cursor_openai_pathname("/v1/models/"), "/v1/models");
        assert_eq!(cursor_openai_pathname("/"), "/");
        assert!(!is_cursor_openai_path("/v1/models//"));
        assert!(!is_cursor_openai_path("/v1/"));
        assert_eq!(
            strip_cursor_lane("/teamcursor-lane/agent.v1.AgentService/Run"),
            ("/agent.v1.AgentService/Run".to_string(), true)
        );
    }

    fn end_frame(flags: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![flags];
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn cursor_peek_connect_frame_caps_decompression_and_length() {
        use flate2::write::GzEncoder;
        use std::io::Write;
        // A gzip bomb: 4 MiB of zeros inflates past the 1 MiB cap → no code read, no 4 MiB buffer.
        let mut enc = GzEncoder::new(Vec::new(), flate2::Compression::best());
        enc.write_all(&vec![0u8; 4 * 1024 * 1024]).unwrap();
        let bomb = enc.finish().unwrap();
        assert!(bomb.len() < 64 * 1024);
        assert_eq!(
            peek_connect_frame(&end_frame(0x03, &bomb), "gzip"),
            Some(ConnectFramePeek::EndStream { error_code: None })
        );
        // Just under the cap still decodes (a JSON error padded with spaces).
        let mut padded = br#"{"error":{"code":"unauthenticated"}}"#.to_vec();
        padded.resize(CONNECT_END_STREAM_MAX_DECODED as usize, b' ');
        let mut enc = GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&padded).unwrap();
        assert_eq!(
            peek_connect_frame(&end_frame(0x03, &enc.finish().unwrap()), "gzip"),
            Some(ConnectFramePeek::EndStream {
                error_code: Some("unauthenticated".to_string())
            })
        );
        // A u32::MAX length is just "incomplete", never an overflow or a slice panic.
        assert_eq!(peek_connect_frame(&[0x02, 0xff, 0xff, 0xff, 0xff, 1], "gzip"), None);
    }

    #[test]
    fn cursor_parse_usage_reads_connect_json_string_numbers() {
        let usage = json!({
            "planUsage": { "totalSpend": "1500", "limit": "2000", "autoPercentUsed": "12.5" },
            "billingCycleEnd": "1794850584000"
        });
        let u = parse_cursor_usage(&usage, None);
        assert_eq!(u.spend, Some(1500.0));
        assert_eq!(u.limit, Some(2000.0));
        assert_eq!(u.auto_percent_used, Some(12.5));
        assert_eq!(u.cycle_end, Some(1_794_850_584_000));
        assert_eq!(u.utilization, Some(0.75));
        let plan = json!({ "planInfo": { "billingCycleEnd": "1794850584001", "planName": "Pro" } });
        let u = parse_cursor_usage(&json!({ "billingCycleEnd": "soon" }), Some(&plan));
        assert_eq!(u.cycle_end, Some(1_794_850_584_001));
        assert_eq!(u.plan_name.as_deref(), Some("Pro"));
    }

    #[test]
    fn cursor_credentials_accept_float_exp() {
        let payload = URL_SAFE_NO_PAD.encode(r#"{"sub":"u1","exp":1794850584.5}"#);
        let creds = cursor_credentials(&format!("h.{payload}.s"), None).unwrap();
        assert_eq!(creds.expires_at, Some(1_794_850_584_500));
        assert_eq!(creds.account_uuid.as_deref(), Some("u1"));
    }

    #[test]
    fn cursor_lane_config_lands_in_cursor_config_dir_and_keeps_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let lane = prepare_cursor_lane_home(dir.path()).unwrap();
        assert!(lane.workspace.is_dir());
        assert!(lane.home.join(".local").join("state").is_dir());
        assert!(dir.path().join("README.txt").is_file());
        let cfg_path = lane.home.join(".config").join("cursor").join("cli-config.json");
        fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
        fs::write(
            &cfg_path,
            r#"{"version":3,"model":"x","useHttp1ForAgent":true,"permissions":{"allow":["Shell(**)"]}}"#,
        )
        .unwrap();
        enforce_cursor_lane_config(&lane.home).unwrap();
        let cfg: Value = serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(cfg["version"], 3);
        assert_eq!(cfg["model"], "x");
        assert_eq!(cfg["useHttp1ForAgent"], false);
        assert_eq!(cfg["approvalMode"], "allowlist");
        assert_eq!(cfg["autoAcceptWebSearch"], false);
        // The full deny fence in this exact order; a user-written allow entry is dropped.
        assert_eq!(
            cfg["permissions"],
            json!({
                "allow": [],
                "deny": [
                    "Read(**)", "Write(**)", "Shell(**)", "Bash(**)", "Read(/**)",
                    "Write(/**)", "Grep(**)", "Glob(**)", "WebFetch(**)", "MCP(**)"
                ]
            })
        );
        let hooks: Value = serde_json::from_str(
            &fs::read_to_string(lane.home.join(".cursor").join("hooks.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(hooks["hooks"]["preToolUse"][0]["command"], "exit 2");
        assert_eq!(hooks["hooks"]["preToolUse"][0]["failClosed"], true);
        // Not the old (ignored) location.
        assert!(!lane.home.join(".cursor").join("cli-config.json").exists());
    }

    #[test]
    fn cursor_lane_prune_drops_old_chats_only() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let chat = home.join(".config/cursor/chats/hash1/chat-a");
        let transcript = home.join(".cursor/projects/ws/agent-transcripts/t1.jsonl");
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, "x").unwrap();
        let now = now_ms();
        prune_cursor_lane_chats(home, now, CURSOR_LANE_CHAT_KEEP_MS);
        assert!(chat.exists() && transcript.exists());
        prune_cursor_lane_chats(home, now + 2 * CURSOR_LANE_CHAT_KEEP_MS, CURSOR_LANE_CHAT_KEEP_MS);
        assert!(!chat.exists() && !transcript.exists());
        assert!(home.join(".config/cursor/chats/hash1").exists());
    }

    #[test]
    fn cursor_run_env_is_os_string_safe() {
        let env = build_cursor_run_env(3460);
        assert_eq!(
            env.get(&OsString::from("CURSOR_API_ENDPOINT")),
            Some(&OsString::from("http://localhost:3460"))
        );
        // Without it cursor-agent opens its login page on the endpoint above.
        assert!(env.contains_key(&OsString::from("CURSOR_WEBSITE_URL")));
        assert!(!env.contains_key(&OsString::from("TEAMCLAUDE_CONFIG")));
    }
}
