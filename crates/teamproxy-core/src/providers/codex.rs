//! Codex (ChatGPT OAuth) credentials import, token refresh/revoke, `/wham/usage`,
//! native 429 body, and CLI proxy argument builder.

use crate::config::{now_ms, redact_log_line, TeamProxyConfig};
use crate::providers::{
    decode_jwt_payload, jwt_exp_ms, oauth_response_expires_at, RefreshError, RefreshedTokens,
};
use crate::tls::build_http_client;
use anyhow::{anyhow, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use url::Url;

pub const CODEX_REFRESH_ENDPOINT: &str = "https://auth.openai.com/oauth/token";
pub const CODEX_REVOKE_ENDPOINT: &str = "https://auth.openai.com/oauth/revoke";
pub const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const OPENAI_AUTH_CLAIM: &str = "https://api.openai.com/auth";
pub const OPENAI_PROFILE_CLAIM: &str = "https://api.openai.com/profile";
/// Placeholder actor header that switches on Codex's `image_gen` tool for a login-free provider
/// (codex-rs reads exactly this name). The proxy strips it before forwarding upstream.
pub const CODEX_ACTOR_AUTHORIZATION_HEADER: &str = "x-openai-actor-authorization";
pub const CODEX_STATUSLINE_SERVER: &str = "teamproxy_statusline";
/// First Codex CLI with `tui.status_line_provider` and the `tui_extensions_statusline` feature.
const CODEX_STATUSLINE_MIN_VERSION: [u64; 3] = [0, 172, 0];
/// Sent only to the local codex-router (which relays it here); the proxy replaces it upstream.
const CODEX_POOL_PLACEHOLDER_BEARER: &str = "teamcodex-pool";

const KNOWN_CODEX_PLAN_TYPES: &[&str] = &[
    "free", "go", "plus", "pro", "team", "business", "enterprise", "edu", "unknown",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexCredentials {
    pub access_token: String,
    pub refresh_token: String,
    pub id_token: Option<String>,
    pub account_id: String,
    pub account_uuid: String,
    pub email: Option<String>,
    pub plan_type: Option<String>,
    pub expires_at: Option<i64>,
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// Identity read from a Codex token pair's JWT claims. Every field takes the first candidate
/// that actually carries a value (JS `a || b`): an empty string or a `null`/non-object claim
/// falls through to the next candidate instead of shadowing it.
struct CodexClaims {
    account_id: Option<String>,
    user_id: Option<String>,
    email: Option<String>,
    plan_type: Option<String>,
    expires_at: Option<i64>,
}

fn codex_claims(id_token: Option<&str>, access_token: &str) -> CodexClaims {
    let id_claims = id_token.map(decode_jwt_payload).unwrap_or_default();
    let access_claims = decode_jwt_payload(access_token);
    // Each auth field is taken from the first token that actually carries it: an id_token whose
    // auth claim has a plan but no account id must not hide the access token's account id.
    let auth_field = |field: &str| {
        [&id_claims, &access_claims].into_iter().find_map(|claims| {
            claims
                .get(OPENAI_AUTH_CLAIM)
                .and_then(Value::as_object)
                .and_then(|m| non_empty_str(m.get(field)))
                .map(str::to_string)
        })
    };
    let profile_claims = access_claims
        .get(OPENAI_PROFILE_CLAIM)
        .and_then(Value::as_object);
    CodexClaims {
        account_id: auth_field("chatgpt_account_id"),
        user_id: auth_field("chatgpt_user_id").or_else(|| auth_field("user_id")),
        email: non_empty_str(id_claims.get("email"))
            .or_else(|| profile_claims.and_then(|m| non_empty_str(m.get("email"))))
            .map(str::to_string),
        plan_type: auth_field("chatgpt_plan_type"),
        expires_at: jwt_exp_ms(&access_claims),
    }
}

/// The ChatGPT user a Codex token pair belongs to. The account id names the workspace, which
/// every member of a Team/Business plan shares.
pub fn codex_token_user_id(id_token: Option<&str>, access_token: &str) -> Option<String> {
    codex_claims(id_token, access_token).user_id
}

/// OAuth error codes meaning the refresh token itself is dead (re-login needed), whether the
/// server sends them as `{"error":"<code>"}` or `{"error":{"code":"<code>",…}}`.
const CODEX_TERMINAL_REFRESH_CODES: &[&str] = &[
    "invalid_grant",
    "refresh_token_expired",
    "refresh_token_reused",
    "refresh_token_invalidated",
];

/// The OAuth error code of a failed refresh body: `error` as a string, else `error.code`.
fn codex_refresh_error_code(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    let error = v.get("error")?;
    error
        .as_str()
        .or_else(|| error.get("code").and_then(Value::as_str))
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_string)
}

/// A failed refresh is terminal on `401`, or on `400` carrying a dead-token code
/// ([`CODEX_TERMINAL_REFRESH_CODES`]) in either error shape.
fn codex_refresh_is_terminal(status: u16, code: Option<&str>) -> bool {
    status == 401
        || (status == 400 && code.is_some_and(|c| CODEX_TERMINAL_REFRESH_CODES.contains(&c)))
}

pub fn parse_codex_credentials_json(raw: &Value) -> Result<CodexCredentials> {
    let tokens = raw
        .get("tokens")
        .and_then(|v| v.as_object())
        .ok_or_else(|| anyhow!("Codex auth.json must contain a \"tokens\" object"))?;
    let access_token = non_empty_str(tokens.get("access_token"))
        .ok_or_else(|| anyhow!("Codex auth.json is missing tokens.access_token"))?
        .to_string();
    let refresh_token = non_empty_str(tokens.get("refresh_token"))
        .ok_or_else(|| anyhow!("Codex auth.json is missing tokens.refresh_token"))?
        .to_string();
    let id_token = tokens
        .get("id_token")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let claims = codex_claims(id_token.as_deref(), &access_token);
    let account_id = non_empty_str(tokens.get("account_id"))
        .map(str::to_string)
        .or(claims.account_id)
        .ok_or_else(|| anyhow!("Codex auth.json is missing the ChatGPT account id"))?;

    Ok(CodexCredentials {
        access_token,
        refresh_token,
        id_token,
        account_uuid: account_id.clone(),
        account_id,
        email: claims.email,
        plan_type: claims.plan_type,
        expires_at: claims.expires_at,
    })
}

pub fn import_codex_credentials(file_path: &str) -> Result<CodexCredentials> {
    let resolved = teamproxy_platform::expand_tilde(file_path);
    let text = fs::read_to_string(&resolved)?;
    let val: Value = serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text))?;
    parse_codex_credentials_json(&val)
}

pub async fn refresh_codex_access_token(
    refresh_token: &str,
    endpoint_override: Option<&str>,
) -> std::result::Result<RefreshedTokens, RefreshError> {
    let endpoint = endpoint_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(CODEX_REFRESH_ENDPOINT);
    let client = build_http_client(Some(Duration::from_secs(30)), false)
        .map_err(|e| RefreshError::new(e.to_string()))?;
    let resp = client
        .post(endpoint)
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .json(&json!({
            "client_id": CODEX_CLIENT_ID,
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
        }))
        .send()
        .await
        .map_err(|e| RefreshError::new(format!("Codex token refresh failed: {e}")))?;

    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let code = codex_refresh_error_code(&text);
        let terminal = codex_refresh_is_terminal(status, code.as_deref());
        // Only the server's error code is quoted (never the body), and it is redacted anyway.
        let detail = code
            .as_deref()
            .map(|c| format!(" {}", redact_log_line(c)))
            .unwrap_or_default();
        return Err(RefreshError {
            message: format!("Codex token refresh failed ({status}{detail})"),
            terminal_authentication: terminal,
            invalid_client: false,
            status: Some(status),
        });
    }
    let data: Value = serde_json::from_str(&text)
        .map_err(|e| RefreshError::new(format!("invalid Codex refresh JSON: {e}")))?;
    let access_token = data
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RefreshError::new("Codex token refresh response is missing access_token"))?
        .to_string();
    let next_refresh = data
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(refresh_token)
        .to_string();
    let id_token = data
        .get("id_token")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let claims = codex_claims(id_token.as_deref(), &access_token);
    let expires_at = claims
        .expires_at
        .unwrap_or_else(|| oauth_response_expires_at(&data, now_ms(), 3600));

    Ok(RefreshedTokens {
        access_token,
        refresh_token: Some(next_refresh),
        id_token,
        account_id: claims.account_id,
        email: claims.email,
        plan_type: claims.plan_type,
        expires_at: Some(expires_at),
    })
}

/// Best-effort revoke of a superseded Codex refresh token.
pub async fn revoke_codex_refresh_token(
    refresh_token: &str,
    endpoint_override: Option<&str>,
) -> bool {
    if refresh_token.is_empty() {
        return false;
    }
    let endpoint = endpoint_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(CODEX_REVOKE_ENDPOINT);
    let Ok(client) = build_http_client(Some(Duration::from_secs(10)), false) else {
        return false;
    };
    client
        .post(endpoint)
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .json(&json!({
            "token": refresh_token,
            "token_type_hint": "refresh_token",
            "client_id": CODEX_CLIENT_ID,
        }))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

/// Derive `<base>/wham/usage` from `upstream`.
pub fn codex_usage_endpoint(upstream: &str) -> Option<String> {
    let mut url = Url::parse(upstream).ok()?;
    let base = url
        .path()
        .trim_end_matches('/')
        .strip_suffix("/codex")
        .unwrap_or_else(|| url.path().trim_end_matches('/'))
        .trim_end_matches('/');
    url.set_path(&format!("{base}/wham/usage"));
    url.set_query(None);
    url.set_fragment(None);
    Some(url.to_string())
}

#[derive(Debug)]
pub enum CodexUsagePollResult {
    Ok(Value),
    AuthError(u16),
    TransientError(String),
}

pub async fn fetch_codex_usage(
    access_token: &str,
    account_id: Option<&str>,
    upstream: &str,
) -> CodexUsagePollResult {
    let Some(endpoint) = codex_usage_endpoint(upstream) else {
        return CodexUsagePollResult::TransientError("invalid upstream URL".to_string());
    };
    let Ok(client) = build_http_client(Some(Duration::from_secs(15)), false) else {
        return CodexUsagePollResult::TransientError("failed to build HTTP client".to_string());
    };
    let mut req = client
        .get(&endpoint)
        .header("authorization", format!("Bearer {access_token}"))
        .header("accept", "application/json");
    if let Some(aid) = account_id {
        req = req.header("chatgpt-account-id", aid);
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            if status == 401 || status == 403 {
                return CodexUsagePollResult::AuthError(status);
            }
            if !(200..300).contains(&status) {
                return CodexUsagePollResult::TransientError(format!("HTTP {status}"));
            }
            match resp.json::<Value>().await {
                Ok(v) => CodexUsagePollResult::Ok(v),
                Err(e) => CodexUsagePollResult::TransientError(format!("invalid JSON: {e}")),
            }
        }
        Err(e) => CodexUsagePollResult::TransientError(e.to_string()),
    }
}

/// Build the Codex-native 429 body (`type: "usage_limit_reached"`) that the Codex CLI renders natively.
pub fn codex_usage_limit_body(
    message: &str,
    plan_type: Option<&str>,
    resets_at_unix_sec: Option<i64>,
) -> Value {
    let mut err = serde_json::Map::new();
    err.insert("type".to_string(), json!("usage_limit_reached"));
    err.insert("message".to_string(), json!(message));
    if let Some(pt) = plan_type {
        let lower = pt.trim().to_ascii_lowercase();
        if KNOWN_CODEX_PLAN_TYPES.contains(&lower.as_str()) {
            err.insert("plan_type".to_string(), json!(lower));
        }
    }
    if let Some(ts) = resets_at_unix_sec {
        if ts > 0 {
            err.insert("resets_at".to_string(), json!(ts));
        }
    }
    json!({ "error": err })
}

/// The responses inference path in any spelling the proxy accepts (`/responses`, `/v1/responses`,
/// `/codex/responses`, `/codex/v1/responses`): only its answers carry the `x-codex-*` quota headers.
pub fn is_codex_inference_path(url: &str) -> bool {
    let path = url.split('?').next().unwrap_or("");
    let path = path.strip_prefix("/codex").unwrap_or(path);
    path.strip_prefix("/v1").unwrap_or(path) == "/responses"
}

pub fn is_codex_overload_code(code: Option<&str>) -> bool {
    matches!(code, Some("server_is_overloaded" | "slow_down"))
}

/// The `codex` binary: `TEAMCODEX_CODEX_BIN` → platform default install dirs → `PATH` → bare
/// `codex` (the shared rule in [`crate::cli_tools::resolve_external_cli_bin`]).
pub fn resolve_codex_cli_bin() -> PathBuf {
    crate::cli_tools::resolve_pool_cli_bin(crate::config::PoolKind::Codex)
}

/// Drop request-body fields a Codex runtime keeps after a model upgrade that the upstream
/// rejects (`prompt_cache_retention`). `Some(new_body)` only when something was removed — the
/// caller then sends the new bytes (and their length); `None` = forward the body untouched.
pub fn normalize_codex_request_body(body: &[u8]) -> Option<Vec<u8>> {
    let mut val: Value = serde_json::from_slice(body).ok()?;
    let obj = val.as_object_mut()?;
    obj.remove("prompt_cache_retention")?;
    serde_json::to_vec(&val).ok()
}

/// A local codex-router in front of this pool (`codexRouter` config or `TEAMCODEX_CODEX_ROUTER_URL`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexRouter {
    /// Loopback base URL with the router caller key embedded (`/_codex-router/<key>/...`).
    pub base_url: String,
    pub caller_key: String,
}

fn default_codex_router_caller_key_file() -> PathBuf {
    teamproxy_platform::home_dir()
        .join(".codex")
        .join("codex-router")
        .join("caller-secret")
}

fn read_codex_router_caller_secret(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text.trim().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(anyhow!(
            "could not read codex-router caller key at {}: {e}",
            path.display()
        )),
    }
}

/// `encodeURIComponent`: everything but `A-Z a-z 0-9 - _ . ! ~ * ' ( )` is percent-encoded.
fn encode_uri_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Resolve the optional codex-router (off unless configured). Only a loopback `http://` origin
/// without userinfo is accepted, because the launched Codex sends the caller key to it.
/// The caller key is `TEAMCODEX_ROUTER_KEY`, else the router's `caller-secret` file.
pub fn resolve_codex_router(config: &TeamProxyConfig) -> Result<Option<CodexRouter>> {
    let env_url = std::env::var("TEAMCODEX_CODEX_ROUTER_URL").ok();
    let env_key = std::env::var("TEAMCODEX_ROUTER_KEY").ok();
    resolve_codex_router_with(
        config.extra.get("codexRouter"),
        env_url.as_deref(),
        env_key.as_deref(),
        read_codex_router_caller_secret,
    )
}

fn resolve_codex_router_with(
    router: Option<&Value>,
    env_url: Option<&str>,
    env_key: Option<&str>,
    read_secret: impl Fn(&Path) -> Result<String>,
) -> Result<Option<CodexRouter>> {
    let candidate = if let Some(from_env) = env_url {
        let trimmed = from_env.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("off") {
            return Ok(None);
        }
        trimmed.to_string()
    } else {
        match router {
            None | Some(Value::Null) => return Ok(None),
            // `if (!router) return null` — an empty string is "off", like a missing key.
            Some(Value::String(s)) if s.trim().is_empty() => return Ok(None),
            Some(Value::String(s)) => s.clone(),
            Some(Value::Object(obj)) => {
                if obj.get("enabled") == Some(&Value::Bool(false)) {
                    return Ok(None);
                }
                match obj.get("baseUrl").and_then(Value::as_str) {
                    Some(base) => base.to_string(),
                    None => return Ok(None),
                }
            }
            Some(_) => return Ok(None),
        }
    };
    let url = Url::parse(&candidate)
        .map_err(|_| anyhow!("codexRouter.baseUrl is not a valid URL: {candidate}"))?;
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    if url.scheme() != "http" || !loopback || !url.username().is_empty() || url.password().is_some()
    {
        return Err(anyhow!(
            "codexRouter.baseUrl must be a loopback http:// origin: {candidate}"
        ));
    }
    let preset = env_key.map(str::trim).unwrap_or("");
    let caller_key = if !preset.is_empty() {
        preset.to_string()
    } else {
        let key_file = router
            .and_then(Value::as_object)
            .and_then(|o| o.get("callerKeyFile"))
            .and_then(Value::as_str)
            .map(teamproxy_platform::expand_tilde)
            .unwrap_or_else(default_codex_router_caller_key_file);
        let key = read_secret(&key_file)?;
        if key.is_empty() {
            return Err(anyhow!(
                "codex-router caller key not found at {}; is codex-router installed? Set codexRouter.callerKeyFile, TEAMCODEX_ROUTER_KEY, or turn codexRouter off.",
                key_file.display()
            ));
        }
        key
    };
    let path = url.path().trim_end_matches('/');
    let base_url = format!(
        "{}/_codex-router/{}{path}",
        url.origin().ascii_serialization(),
        encode_uri_component(&caller_key)
    );
    Ok(Some(CodexRouter {
        base_url,
        caller_key,
    }))
}

/// Does `codex --version` output name a Codex with the status line provider (>= 0.172.0)?
pub fn codex_statusline_version_ok(output: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"codex-cli (\d+)\.(\d+)\.(\d+)").expect("valid regex"));
    let Some(caps) = re.captures(output) else {
        return false;
    };
    let got: Vec<u64> = (1..=3)
        .map(|i| caps[i].parse::<u64>().unwrap_or(u64::MAX))
        .collect();
    got.as_slice() >= CODEX_STATUSLINE_MIN_VERSION.as_slice()
}

/// Build the `-c` overrides that route the Codex CLI through our local proxy — or, with
/// `router_base_url` (from [`resolve_codex_router`]), through the local codex-router in front of it.
pub fn build_codex_proxy_args(
    port: u16,
    user_args: &[String],
    router_base_url: Option<&str>,
    status_line_args: &[String],
) -> Vec<String> {
    let mut image_headers = format!("\"{CODEX_ACTOR_AUTHORIZATION_HEADER}\" = \"teamcodex\"");
    if router_base_url.is_some() {
        image_headers.push_str(&format!(
            ", \"authorization\" = \"Bearer {CODEX_POOL_PLACEHOLDER_BEARER}\""
        ));
    }
    let (name, base_url) = match router_base_url {
        Some(router) => ("TeamCodex via Codex Router", router.to_string()),
        None => ("TeamCodex", format!("http://127.0.0.1:{port}/codex")),
    };
    let provider = format!(
        "name = \"{name}\", base_url = \"{base_url}\", wire_api = \"responses\", requires_openai_auth = false, supports_websockets = false, http_headers = {{ {image_headers} }}, env_http_headers = {{ \"X-TeamCodex-Invocation\" = \"TEAMCODEX_INVOCATION_ID\" }}"
    );
    let mut overrides = vec![
        "-c".to_string(),
        "model_provider=\"teamcodex_proxy\"".to_string(),
        "-c".to_string(),
        format!("model_providers.teamcodex_proxy={{ {provider} }}"),
    ];
    overrides.extend(status_line_args.iter().cloned());

    let sep_pos = user_args.iter().position(|a| a == "--").unwrap_or(user_args.len());
    let has_no_daemon = user_args[..sep_pos].iter().any(|a| a == "--no-daemon");
    let mut out = Vec::new();
    if !has_no_daemon {
        out.push("--no-daemon".to_string());
    }
    if user_args.first().map(String::as_str) == Some("resume") {
        // Before Codex's own `--`: everything after it is prompt text.
        out.extend(user_args[..sep_pos].iter().cloned());
        out.extend(overrides);
        out.extend(user_args[sep_pos..].iter().cloned());
    } else {
        out.extend(overrides);
        out.extend(user_args.iter().cloned());
    }
    out
}

/// Reject flags that bypass TeamCodex routing or pick an ambiguous session.
pub fn assert_safe_codex_args(user_args: &[String]) -> Result<()> {
    let unsafe_opts = ["--local-provider", "--oss", "--remote", "--remote-auth-token-env"];
    let unsafe_selectors = ["--all", "--last"];
    for (i, arg) in user_args.iter().enumerate() {
        if arg == "--" {
            break;
        }
        let option = arg.split('=').next().unwrap_or(arg.as_str());
        if unsafe_selectors.contains(&option) {
            return Err(anyhow!(
                "Codex resume selector {option} is not an exact session selector."
            ));
        }
        if unsafe_opts.contains(&option) {
            return Err(anyhow!(
                "Codex option {option} bypasses TeamCodex provider routing."
            ));
        }
        if let Some(k) = codex_config_override_key(user_args, i) {
            if k == "model_provider"
                || k == "chatgpt_base_url"
                || k == "model_providers"
                || k.starts_with("model_providers.")
            {
                return Err(anyhow!(
                    "Codex config {k} bypasses TeamCodex provider routing."
                ));
            }
        }
    }
    Ok(())
}

/// The config key `args[i]` overrides, in every spelling Codex takes: `-c key=value`,
/// `-ckey=value`, `-c=key=value`, `--config key=value`, `--config=key=value`.
pub fn codex_config_override_key(args: &[String], i: usize) -> Option<&str> {
    let arg = args.get(i)?.as_str();
    let assignment = if let Some(rhs) = arg.strip_prefix("--config=") {
        rhs
    } else if arg == "-c" || arg == "--config" {
        args.get(i + 1)?.as_str()
    } else {
        arg.strip_prefix("-c")?.trim_start_matches('=')
    };
    assignment.split_once('=').map(|(key, _)| key.trim())
}

/// Build `-c` overrides to wire the Rust `teamproxy statusline --mcp` server into Codex.
pub fn codex_statusline_args(
    teamproxy_bin: &str,
    config_path: &str,
    width: Option<usize>,
) -> Vec<String> {
    let mut args = vec![
        "statusline".to_string(),
        "--mcp".to_string(),
        "--pool".to_string(),
        "codex".to_string(),
        "--config".to_string(),
        config_path.to_string(),
    ];
    if let Some(w) = width {
        args.push("--width".to_string());
        args.push(w.to_string());
    }
    vec![
        "-c".to_string(),
        "features.tui_extensions_statusline=true".to_string(),
        "-c".to_string(),
        format!(
            "mcp_servers.{CODEX_STATUSLINE_SERVER}.command={}",
            serde_json::to_string(teamproxy_bin).unwrap_or_default()
        ),
        "-c".to_string(),
        format!(
            "mcp_servers.{CODEX_STATUSLINE_SERVER}.args={}",
            serde_json::to_string(&args).unwrap_or_default()
        ),
        "-c".to_string(),
        format!(
            "tui.status_line_provider={{ server = \"{CODEX_STATUSLINE_SERVER}\", tool = \"statusline\" }}"
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::test_support::{fake_jwt, spawn_mock, MockResponse};

    #[test]
    fn responses_is_the_inference_path_in_every_accepted_spelling() {
        for url in ["/responses", "/v1/responses?a=1", "/codex/responses", "/codex/v1/responses"] {
            assert!(is_codex_inference_path(url), "{url}");
        }
        for url in ["/v1/models", "/codex/responses/compact", "/wham/usage", "/v10/responses", ""] {
            assert!(!is_codex_inference_path(url), "{url}");
        }
    }

    #[test]
    fn actor_header_is_the_name_codex_reads() {
        assert_eq!(CODEX_ACTOR_AUTHORIZATION_HEADER, "x-openai-actor-authorization");
        let args = build_codex_proxy_args(3457, &[], None, &[]);
        assert!(args[4].contains("\"x-openai-actor-authorization\" = \"teamcodex\""), "{}", args[4]);
    }

    #[test]
    fn credentials_fall_back_past_empty_and_null_candidates() {
        let id_token = fake_jwt(&json!({
            OPENAI_AUTH_CLAIM: null,
            "email": "",
        }));
        let access = fake_jwt(&json!({
            OPENAI_AUTH_CLAIM: { "chatgpt_account_id": "acct-from-access", "chatgpt_plan_type": "pro" },
            OPENAI_PROFILE_CLAIM: { "email": "p@example.com" },
            "exp": 1_800_000_000.5,
        }));
        let creds = parse_codex_credentials_json(&json!({
            "tokens": { "access_token": access, "refresh_token": "rt", "id_token": id_token, "account_id": "" }
        }))
        .unwrap();
        assert_eq!(creds.account_id, "acct-from-access");
        assert_eq!(creds.email.as_deref(), Some("p@example.com"));
        assert_eq!(creds.plan_type.as_deref(), Some("pro"));
        assert_eq!(creds.expires_at, Some(1_800_000_000_500));

        let no_account = parse_codex_credentials_json(&json!({
            "tokens": { "access_token": fake_jwt(&json!({})), "refresh_token": "rt", "account_id": "" }
        }));
        assert!(no_account.is_err());
    }

    #[tokio::test]
    async fn refresh_falls_back_past_null_id_claims_and_non_positive_expires_in() {
        let access = fake_jwt(&json!({
            OPENAI_AUTH_CLAIM: { "chatgpt_account_id": "acct-a" },
            OPENAI_PROFILE_CLAIM: { "email": "a@example.com" },
        }));
        let id_token = fake_jwt(&json!({ OPENAI_AUTH_CLAIM: null, "email": "" }));
        let body = json!({ "access_token": access, "id_token": id_token, "expires_in": 0 }).to_string();
        let mock = spawn_mock(move |_| MockResponse::json(200, body.clone())).await;
        let before = now_ms();
        let t = refresh_codex_access_token("rt", Some(&mock.url("/oauth/token")))
            .await
            .unwrap();
        assert_eq!(t.account_id.as_deref(), Some("acct-a"));
        assert_eq!(t.email.as_deref(), Some("a@example.com"));
        assert_eq!(t.refresh_token.as_deref(), Some("rt"));
        assert!(t.expires_at.unwrap() >= before + 3_600_000);
    }

    #[test]
    fn account_id_and_plan_are_found_independently_across_both_tokens() {
        // The id_token's auth claim holds only the plan; the access token holds only the account.
        let id_token = fake_jwt(&json!({
            OPENAI_AUTH_CLAIM: { "chatgpt_plan_type": "plus", "chatgpt_account_id": "" },
            "email": "i@example.com",
        }));
        let access = fake_jwt(&json!({
            OPENAI_AUTH_CLAIM: { "chatgpt_account_id": "acct-from-access" },
        }));
        let c = codex_claims(Some(&id_token), &access);
        assert_eq!(c.account_id.as_deref(), Some("acct-from-access"));
        assert_eq!(c.plan_type.as_deref(), Some("plus"));
        assert_eq!(c.email.as_deref(), Some("i@example.com"));

        // And the other way round: account in the id_token, plan only in the access token.
        let id_token = fake_jwt(&json!({ OPENAI_AUTH_CLAIM: { "chatgpt_account_id": "acct-id" } }));
        let access = fake_jwt(&json!({ OPENAI_AUTH_CLAIM: { "chatgpt_plan_type": "pro" } }));
        let c = codex_claims(Some(&id_token), &access);
        assert_eq!(c.account_id.as_deref(), Some("acct-id"));
        assert_eq!(c.plan_type.as_deref(), Some("pro"));

        // When both carry a value the id_token wins, as before.
        let id_token = fake_jwt(&json!({ OPENAI_AUTH_CLAIM: { "chatgpt_account_id": "a1", "chatgpt_plan_type": "team" } }));
        let access = fake_jwt(&json!({ OPENAI_AUTH_CLAIM: { "chatgpt_account_id": "a2", "chatgpt_plan_type": "free" } }));
        let c = codex_claims(Some(&id_token), &access);
        assert_eq!(c.account_id.as_deref(), Some("a1"));
        assert_eq!(c.plan_type.as_deref(), Some("team"));
    }

    #[tokio::test]
    async fn refresh_failure_classifies_string_and_object_error_codes() {
        let cases: [(u16, &str, bool); 10] = [
            (400, r#"{"error":"invalid_grant"}"#, true),
            (400, r#"{"error":{"code":"refresh_token_reused","message":"Your refresh token has already been used"}}"#, true),
            (400, r#"{"error":{"code":"refresh_token_expired"}}"#, true),
            (400, r#"{"error":{"code":"refresh_token_invalidated","type":"invalid_request_error"}}"#, true),
            (401, r#"{"error":{"code":"refresh_token_reused"}}"#, true),
            (401, "not json", true),
            (400, r#"{"error":{"code":"invalid_request"}}"#, false),
            (400, r#"{"error":"invalid_request"}"#, false),
            (400, "<html>bad gateway</html>", false),
            (500, r#"{"error":{"code":"refresh_token_reused"}}"#, false),
        ];
        for (status, body, terminal) in cases {
            let body = body.to_string();
            let mock = spawn_mock(move |_| MockResponse::json(status, body.clone())).await;
            let err = refresh_codex_access_token("rt-secret-value", Some(&mock.url("/oauth/token")))
                .await
                .unwrap_err();
            assert_eq!(err.terminal_authentication, terminal, "{status} -> {}", err.message);
            assert_eq!(err.status, Some(status));
            assert!(err.message.starts_with(&format!("Codex token refresh failed ({status}")));
            assert!(!err.message.contains("rt-secret-value"), "{}", err.message);
        }
        assert_eq!(
            codex_refresh_error_code(r#"{"error":{"code":"refresh_token_reused"}}"#).as_deref(),
            Some("refresh_token_reused")
        );
        assert_eq!(codex_refresh_error_code(r#"{"error":{"message":"x"}}"#), None);
    }

    #[test]
    fn request_body_drops_only_prompt_cache_retention() {
        let out = normalize_codex_request_body(br#"{"model":"m","prompt_cache_retention":"24h","input":[]}"#)
            .unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert!(v.get("prompt_cache_retention").is_none());
        assert_eq!(v["model"], "m");
        assert!(normalize_codex_request_body(br#"{"model":"m"}"#).is_none());
        assert!(normalize_codex_request_body(b"not json").is_none());
        assert!(normalize_codex_request_body(br#"[{"prompt_cache_retention":1}]"#).is_none());
    }

    #[test]
    fn statusline_needs_codex_0_172_or_newer() {
        assert!(codex_statusline_version_ok("codex-cli 0.172.0"));
        assert!(codex_statusline_version_ok("codex-cli 0.180.3\n"));
        assert!(codex_statusline_version_ok("codex-cli 1.0.0"));
        assert!(!codex_statusline_version_ok("codex-cli 0.171.9"));
        assert!(!codex_statusline_version_ok("codex 0.200.0"));
        assert!(!codex_statusline_version_ok(""));
    }

    fn no_secret(_: &Path) -> Result<String> {
        Ok(String::new())
    }

    #[test]
    fn codex_router_is_off_unless_configured_and_loopback_only() {
        assert_eq!(resolve_codex_router_with(None, None, None, no_secret).unwrap(), None);
        for blank in ["", "   "] {
            assert_eq!(
                resolve_codex_router_with(Some(&json!(blank)), None, None, no_secret).unwrap(),
                None,
                "a blank codexRouter string is off"
            );
        }
        assert_eq!(
            resolve_codex_router_with(
                Some(&json!({"enabled": false, "baseUrl": "http://127.0.0.1:4202/v1"})),
                None,
                Some("k"),
                no_secret
            )
            .unwrap(),
            None
        );
        // The environment override wins, and "off" turns the router off.
        assert_eq!(
            resolve_codex_router_with(Some(&json!("http://127.0.0.1:1/v1")), Some(" off "), Some("k"), no_secret)
                .unwrap(),
            None
        );
        for bad in ["https://127.0.0.1:4202/v1", "http://10.0.0.2:4202/v1", "http://u:p@localhost/v1"] {
            assert!(resolve_codex_router_with(Some(&json!(bad)), None, Some("k"), no_secret).is_err(), "{bad}");
        }
        let r = resolve_codex_router_with(
            Some(&json!({"baseUrl": "http://127.0.0.1:4202/v1/"})),
            None,
            Some("key/with space"),
            no_secret,
        )
        .unwrap()
        .unwrap();
        assert_eq!(r.base_url, "http://127.0.0.1:4202/_codex-router/key%2Fwith%20space/v1");
        // No preset key: the caller-secret file is read, and an absent one is an error.
        let from_file = resolve_codex_router_with(
            Some(&json!({"baseUrl": "http://localhost:4202/v1", "callerKeyFile": "/x/secret"})),
            None,
            None,
            |p: &Path| {
                assert_eq!(p, Path::new("/x/secret"));
                Ok("filekey".to_string())
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(from_file.caller_key, "filekey");
        assert!(resolve_codex_router_with(Some(&json!("http://[::1]:4202/v1")), None, None, no_secret).is_err());
    }

    #[test]
    fn resume_overrides_go_before_codex_own_double_dash() {
        let user: Vec<String> = ["resume", "sess-1", "--", "fix it"].map(str::to_string).to_vec();
        let args = build_codex_proxy_args(3457, &user, None, &[]);
        let sep = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[sep + 1..], ["fix it".to_string()]);
        assert_eq!(args[1..3], user[..2]);
        assert_eq!(args[3..sep].iter().filter(|a| *a == "-c").count(), 2, "{args:?}");
    }

    #[test]
    fn proxy_args_route_through_the_router_with_a_placeholder_bearer() {
        let args = build_codex_proxy_args(
            3457,
            &["exec".to_string()],
            Some("http://127.0.0.1:4202/_codex-router/k/v1"),
            &[],
        );
        assert_eq!(args[0], "--no-daemon");
        let provider = &args[4];
        assert!(provider.contains("base_url = \"http://127.0.0.1:4202/_codex-router/k/v1\""));
        assert!(provider.contains("TeamCodex via Codex Router"));
        assert!(provider.contains("\"authorization\" = \"Bearer teamcodex-pool\""));
        assert_eq!(args.last().map(String::as_str), Some("exec"));
        let direct = build_codex_proxy_args(3457, &[], None, &[]);
        assert!(direct[4].contains("base_url = \"http://127.0.0.1:3457/codex\""));
        assert!(!direct[4].contains("\"authorization\" = \"Bearer"));
    }
}
