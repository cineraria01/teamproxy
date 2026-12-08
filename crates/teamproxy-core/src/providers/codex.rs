//! Codex (ChatGPT OAuth) credentials import, token refresh/revoke, `/wham/usage`,
//! native 429 body, and CLI proxy argument builder.

use crate::config::now_ms;
use crate::providers::{decode_jwt_payload, RefreshError, RefreshedTokens};
use crate::tls::build_http_client;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::time::Duration;
use url::Url;

pub const CODEX_REFRESH_ENDPOINT: &str = "https://auth.openai.com/oauth/token";
pub const CODEX_REVOKE_ENDPOINT: &str = "https://auth.openai.com/oauth/revoke";
pub const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const OPENAI_AUTH_CLAIM: &str = "https://api.openai.com/auth";
pub const OPENAI_PROFILE_CLAIM: &str = "https://api.openai.com/profile";
pub const CODEX_ACTOR_AUTHORIZATION_HEADER: &str = "x-codex-actor-authorization";
pub const CODEX_STATUSLINE_SERVER: &str = "teamproxy_statusline";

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

pub fn parse_codex_credentials_json(raw: &Value) -> Result<CodexCredentials> {
    let tokens = raw
        .get("tokens")
        .and_then(|v| v.as_object())
        .ok_or_else(|| anyhow!("Codex auth.json must contain a \"tokens\" object"))?;
    let access_token = tokens
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Codex auth.json is missing tokens.access_token"))?
        .to_string();
    let refresh_token = tokens
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Codex auth.json is missing tokens.refresh_token"))?
        .to_string();
    let id_token = tokens
        .get("id_token")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let id_claims = id_token
        .as_deref()
        .map(decode_jwt_payload)
        .unwrap_or_default();
    let access_claims = decode_jwt_payload(&access_token);
    let auth_claims = id_claims
        .get(OPENAI_AUTH_CLAIM)
        .or_else(|| access_claims.get(OPENAI_AUTH_CLAIM))
        .and_then(|v| v.as_object());
    let profile_claims = access_claims
        .get(OPENAI_PROFILE_CLAIM)
        .and_then(|v| v.as_object());

    let account_id = tokens
        .get("account_id")
        .and_then(|v| v.as_str())
        .or_else(|| {
            auth_claims
                .and_then(|m| m.get("chatgpt_account_id"))
                .and_then(|v| v.as_str())
        })
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Codex auth.json is missing the ChatGPT account id"))?
        .to_string();

    let email = id_claims
        .get("email")
        .and_then(|v| v.as_str())
        .or_else(|| {
            profile_claims
                .and_then(|m| m.get("email"))
                .and_then(|v| v.as_str())
        })
        .map(str::to_string);
    let plan_type = auth_claims
        .and_then(|m| m.get("chatgpt_plan_type"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let expires_at = access_claims
        .get("exp")
        .and_then(|v| v.as_i64())
        .map(|s| s * 1000);

    Ok(CodexCredentials {
        access_token,
        refresh_token,
        id_token,
        account_uuid: account_id.clone(),
        account_id,
        email,
        plan_type,
        expires_at,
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
        let mut terminal = status == 401;
        if status == 400 {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                terminal = v.get("error").and_then(|e| e.as_str()) == Some("invalid_grant");
            }
        }
        return Err(RefreshError {
            message: format!("Codex token refresh failed ({status})"),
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

    let id_claims = id_token
        .as_deref()
        .map(decode_jwt_payload)
        .unwrap_or_default();
    let access_claims = decode_jwt_payload(&access_token);
    let auth_claims = id_claims
        .get(OPENAI_AUTH_CLAIM)
        .or_else(|| access_claims.get(OPENAI_AUTH_CLAIM))
        .and_then(|v| v.as_object());
    let profile_claims = access_claims
        .get(OPENAI_PROFILE_CLAIM)
        .and_then(|v| v.as_object());
    let expires_at = access_claims
        .get("exp")
        .and_then(|v| v.as_i64())
        .map(|s| s * 1000)
        .or_else(|| {
            let secs = data.get("expires_in").and_then(|v| v.as_i64()).unwrap_or(3600);
            Some(now_ms() + secs * 1000)
        });

    Ok(RefreshedTokens {
        access_token,
        refresh_token: Some(next_refresh),
        id_token,
        account_id: auth_claims
            .and_then(|m| m.get("chatgpt_account_id"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        email: id_claims
            .get("email")
            .and_then(|v| v.as_str())
            .or_else(|| {
                profile_claims
                    .and_then(|m| m.get("email"))
                    .and_then(|v| v.as_str())
            })
            .map(str::to_string),
        plan_type: auth_claims
            .and_then(|m| m.get("chatgpt_plan_type"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        expires_at,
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

pub fn is_codex_overload_code(code: Option<&str>) -> bool {
    matches!(code, Some("server_is_overloaded" | "slow_down"))
}

pub fn resolve_codex_cli_bin() -> PathBuf {
    if let Ok(explicit) = std::env::var("TEAMCODEX_CODEX_BIN") {
        if !explicit.trim().is_empty() {
            return PathBuf::from(explicit);
        }
    }
    for cand in teamproxy_platform::default_codex_bin_candidates() {
        if cand.is_file() {
            return cand;
        }
    }
    teamproxy_platform::resolve_binary_in_path("codex").unwrap_or_else(|| PathBuf::from("codex"))
}

/// Build the `-c` overrides that route the Codex CLI through our local proxy.
pub fn build_codex_proxy_args(
    port: u16,
    user_args: &[String],
    status_line_args: &[String],
) -> Vec<String> {
    let provider = format!(
        "name = \"TeamCodex\", base_url = \"http://127.0.0.1:{port}/codex\", wire_api = \"responses\", requires_openai_auth = false, supports_websockets = false, http_headers = {{ \"{CODEX_ACTOR_AUTHORIZATION_HEADER}\" = \"teamcodex\" }}, env_http_headers = {{ \"X-TeamCodex-Invocation\" = \"TEAMCODEX_INVOCATION_ID\" }}"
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
        out.extend(user_args.iter().cloned());
        out.extend(overrides);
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
        let cfg_val = if arg.starts_with("-c") && arg != "-c" {
            Some(arg[2..].trim_start_matches('='))
        } else if option == "-c" || option == "--config" {
            if let Some((_, rhs)) = arg.split_once('=') {
                Some(rhs)
            } else {
                user_args.get(i + 1).map(String::as_str)
            }
        } else {
            None
        };
        if let Some(cfg) = cfg_val {
            if let Some((key, _)) = cfg.split_once('=') {
                let k = key.trim();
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
    }
    Ok(())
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
