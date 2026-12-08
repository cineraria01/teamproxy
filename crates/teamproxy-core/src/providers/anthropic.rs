//! Anthropic (Claude Code) OAuth PKCE login, token refresh, profile, usage report,
//! and model-quota classification helpers.

use crate::config::{normalize_expires_at, now_ms};
use crate::providers::{create_pkce, random_oauth_state, OAuthCallbackServer, RefreshError, RefreshedTokens};
use crate::tls::build_http_client;
use anyhow::{anyhow, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use url::Url;

pub const ANTHROPIC_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
pub const ANTHROPIC_AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
pub const ANTHROPIC_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
pub const ANTHROPIC_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
pub const ANTHROPIC_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
pub const ANTHROPIC_SUCCESS_URL: &str =
    "https://platform.claude.com/oauth/code/success?app=claude-code";
pub const ANTHROPIC_SCOPES: &str =
    "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
pub const DEFAULT_MODEL_WEEKLY_PROBE_MODEL: &str = "claude-fable-5-1";

const TOKEN_REFRESH_TIMEOUT_MS: u64 = 30_000;

/// Model-scoped weekly window label (`7d_oi` for Fable/Mythos tier models).
pub fn model_quota_label(model: Option<&str>) -> Option<&'static str> {
    let m = model?;
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)(^|[-_.])(fable|mythos)($|[-_.\d])").expect("valid model label regex")
    });
    re.is_match(m).then_some("7d_oi")
}

/// Detect Anthropic entitlement 404 (`not_found_error` mentioning `model: <id>`).
pub fn is_anthropic_model_not_found(body: &str, model: Option<&str>) -> bool {
    let Some(model) = model.filter(|m| !m.is_empty()) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let err = val.get("error");
    let kind = err.and_then(|e| e.get("type")).and_then(|v| v.as_str());
    let msg = err.and_then(|e| e.get("message")).and_then(|v| v.as_str()).unwrap_or("");
    kind == Some("not_found_error") && msg.contains(&format!("model: {model}"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedClaudeCredentials {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<i64>,
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
}

/// Import OAuth credentials from Claude Code's credentials JSON (`~/.claude/.credentials.json`).
pub fn import_credentials(file_path: &str) -> Result<ImportedClaudeCredentials> {
    let resolved = teamproxy_platform::expand_tilde(file_path);
    let raw_text = fs::read_to_string(&resolved)?;
    let val: Value = serde_json::from_str(raw_text.strip_prefix('\u{feff}').unwrap_or(&raw_text))?;
    let data = val.get("claudeAiOauth").unwrap_or(&val);
    let access_token = data
        .get("accessToken")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("credentials file missing accessToken"))?
        .to_string();
    let refresh_token = data
        .get("refreshToken")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let expires_at = normalize_expires_at(data.get("expiresAt").and_then(|v| v.as_i64()));
    Ok(ImportedClaudeCredentials {
        access_token,
        refresh_token,
        expires_at,
        subscription_type: data
            .get("subscriptionType")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        rate_limit_tier: data
            .get("rateLimitTier")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    })
}

/// Refresh an Anthropic OAuth token with shared 30s deadline and exponential backoff on 5xx/network.
pub async fn refresh_access_token(
    refresh_token: &str,
    endpoint_override: Option<&str>,
) -> std::result::Result<RefreshedTokens, RefreshError> {
    let endpoint = endpoint_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(ANTHROPIC_TOKEN_URL);
    let deadline = Instant::now() + Duration::from_millis(TOKEN_REFRESH_TIMEOUT_MS);
    let max_retries = 2usize;

    for attempt in 0..=max_retries {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        if attempt > 0 {
            let backoff = Duration::from_millis(500 * (1u64 << (attempt - 1))).min(remaining);
            tokio::time::sleep(backoff).await;
            if Instant::now() >= deadline {
                break;
            }
        }
        let client = build_http_client(Some(deadline.saturating_duration_since(Instant::now())), false)
            .map_err(|e| RefreshError::new(e.to_string()))?;
        let resp = client
            .post(endpoint)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/plain, */*")
            .header("user-agent", "axios/1.13.6")
            .json(&json!({
                "grant_type": "refresh_token",
                "refresh_token": refresh_token,
                "client_id": ANTHROPIC_CLIENT_ID,
            }))
            .send()
            .await;

        match resp {
            Ok(r) => {
                let status = r.status().as_u16();
                if !(200..300).contains(&status) {
                    if status >= 500 && attempt < max_retries {
                        continue;
                    }
                    let text = r.text().await.unwrap_or_default();
                    return Err(RefreshError {
                        message: format!("Token refresh failed ({status}): {text}"),
                        terminal_authentication: status == 400 || status == 401,
                        invalid_client: false,
                        status: Some(status),
                    });
                }
                let data: Value = r
                    .json()
                    .await
                    .map_err(|e| RefreshError::new(format!("invalid refresh JSON: {e}")))?;
                let access_token = data
                    .get("access_token")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| RefreshError::new("Token refresh missing access_token"))?
                    .to_string();
                let next_refresh = data
                    .get("refresh_token")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(refresh_token)
                    .to_string();
                let expires_at = normalize_expires_at(data.get("expires_at").and_then(|v| v.as_i64()))
                    .or_else(|| {
                        let secs = data.get("expires_in").and_then(|v| v.as_i64()).unwrap_or(3600);
                        Some(now_ms() + secs * 1000)
                    });
                return Ok(RefreshedTokens {
                    access_token,
                    refresh_token: Some(next_refresh),
                    id_token: None,
                    account_id: None,
                    email: None,
                    plan_type: None,
                    expires_at,
                });
            }
            Err(err) => {
                if attempt < max_retries && Instant::now() < deadline {
                    continue;
                }
                return Err(RefreshError::new(format!("Token refresh network error: {err}")));
            }
        }
    }
    Err(RefreshError::new(format!(
        "Token refresh timed out after {TOKEN_REFRESH_TIMEOUT_MS}ms"
    )))
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AnthropicProfile {
    pub account_uuid: Option<String>,
    pub email: Option<String>,
    pub name: Option<String>,
    pub org_name: Option<String>,
    pub org_type: Option<String>,
    pub has_claude_max: Option<bool>,
    pub has_claude_pro: Option<bool>,
    pub error: Option<String>,
}

pub async fn fetch_profile(
    access_token: &str,
    profile_url_override: Option<&str>,
) -> AnthropicProfile {
    let url = profile_url_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(ANTHROPIC_PROFILE_URL);
    let Ok(client) = build_http_client(Some(Duration::from_secs(15)), false) else {
        return AnthropicProfile {
            error: Some("failed to build HTTP client".to_string()),
            ..Default::default()
        };
    };
    let resp = match client
        .get(url)
        .header("authorization", format!("Bearer {access_token}"))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return AnthropicProfile {
                error: Some(e.to_string()),
                ..Default::default()
            }
        }
    };
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return AnthropicProfile {
            error: Some(format!("HTTP {status}: {}", text.chars().take(200).collect::<String>())),
            ..Default::default()
        };
    }
    let Ok(data) = serde_json::from_str::<Value>(&text) else {
        return AnthropicProfile {
            error: Some("invalid profile JSON".to_string()),
            ..Default::default()
        };
    };
    AnthropicProfile {
        account_uuid: data
            .get("account")
            .and_then(|a| a.get("uuid"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        email: data
            .get("account")
            .and_then(|a| a.get("email"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        name: data
            .get("account")
            .and_then(|a| a.get("display_name"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        org_name: data
            .get("organization")
            .and_then(|o| o.get("name"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        org_type: data
            .get("organization")
            .and_then(|o| o.get("organization_type"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        has_claude_max: data
            .get("account")
            .and_then(|a| a.get("has_claude_max"))
            .and_then(|v| v.as_bool()),
        has_claude_pro: data
            .get("account")
            .and_then(|a| a.get("has_claude_pro"))
            .and_then(|v| v.as_bool()),
        error: None,
    }
}

pub fn build_anthropic_auth_url(
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
) -> Result<String> {
    let mut url = Url::parse(ANTHROPIC_AUTHORIZE_URL)?;
    url.query_pairs_mut()
        .append_pair("code", "true")
        .append_pair("client_id", ANTHROPIC_CLIENT_ID)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", ANTHROPIC_SCOPES)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state);
    Ok(url.to_string())
}

/// Parse a manually pasted Anthropic OAuth code, `code#state`, or full callback URL.
pub fn parse_manual_anthropic_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(parsed) = Url::parse(trimmed) {
        if let Some((_, code)) = parsed.query_pairs().find(|(k, _)| k == "code") {
            let c = code.trim();
            if !c.is_empty() {
                return Some(c.to_string());
            }
        }
    }
    let before_hash = trimmed.split('#').next().unwrap_or(trimmed).trim();
    let code_only = before_hash.split('&').next().unwrap_or(before_hash).trim();
    if code_only.is_empty() {
        None
    } else {
        Some(code_only.to_string())
    }
}

/// Interactive or machine-JSON Anthropic OAuth PKCE login.
pub async fn login_anthropic_oauth<F>(
    token_url_override: Option<&str>,
    on_auth_url: F,
) -> Result<RefreshedTokens>
where
    F: FnOnce(&str),
{
    let (_tx, rx) = tokio::sync::oneshot::channel::<String>();
    login_anthropic_oauth_with_manual(token_url_override, rx, on_auth_url).await
}

/// Anthropic OAuth PKCE login supporting both localhost callback and manual code submission.
pub async fn login_anthropic_oauth_with_manual<F>(
    token_url_override: Option<&str>,
    manual_code_rx: tokio::sync::oneshot::Receiver<String>,
    on_auth_url: F,
) -> Result<RefreshedTokens>
where
    F: FnOnce(&str),
{
    let pkce = create_pkce();
    let state = random_oauth_state();
    let server = OAuthCallbackServer::start(
        state.clone(),
        Some(ANTHROPIC_SUCCESS_URL.to_string()),
    )
    .await?;
    let redirect_uri = format!("http://localhost:{}/callback", server.port);
    let auth_url = build_anthropic_auth_url(&redirect_uri, &pkce.code_challenge, &state)?;
    on_auth_url(&auth_url);

    let code = tokio::select! {
        cb = server.wait_for_code(Duration::from_secs(600)) => cb?,
        manual = manual_code_rx => {
            let raw = manual.map_err(|_| anyhow!("로그인 대기 중 취소되었습니다."))?;
            parse_manual_anthropic_code(&raw)
                .ok_or_else(|| anyhow!("유효한 인증 코드를 찾을 수 없습니다."))?
        }
    };
    let token_url = token_url_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(ANTHROPIC_TOKEN_URL);
    let client = build_http_client(Some(Duration::from_secs(30)), false)?;
    let resp = client
        .post(token_url)
        .header("content-type", "application/json")
        .json(&json!({
            "code": code,
            "state": state,
            "grant_type": "authorization_code",
            "client_id": ANTHROPIC_CLIENT_ID,
            "redirect_uri": redirect_uri,
            "code_verifier": pkce.code_verifier,
        }))
        .send()
        .await?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(anyhow!("Token exchange failed ({status}): {text}"));
    }
    let data: Value = serde_json::from_str(&text)?;
    let access_token = data
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("Token exchange missing access_token"))?
        .to_string();
    let refresh_token = data
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let expires_at = normalize_expires_at(data.get("expires_at").and_then(|v| v.as_i64()))
        .or_else(|| {
            let secs = data.get("expires_in").and_then(|v| v.as_i64()).unwrap_or(3600);
            Some(now_ms() + secs * 1000)
        });
    Ok(RefreshedTokens {
        access_token,
        refresh_token,
        id_token: None,
        account_id: None,
        email: None,
        plan_type: None,
        expires_at,
    })
}

/// Outcome of polling Anthropic's `/api/oauth/usage` endpoint.
#[derive(Debug, Clone)]
pub enum AnthropicUsageOutcome {
    Ok(Value),
    RateLimited { retry_after_ms: u64 },
    ScopeInsufficient,
    Forbidden,
    Error(String),
}

pub async fn fetch_anthropic_usage(
    access_token: &str,
    usage_url_override: Option<&str>,
) -> AnthropicUsageOutcome {
    let url = usage_url_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(ANTHROPIC_USAGE_URL);
    let Ok(client) = build_http_client(Some(Duration::from_secs(15)), false) else {
        return AnthropicUsageOutcome::Error("failed to build HTTP client".to_string());
    };
    let resp = match client
        .get(url)
        .header("authorization", format!("Bearer {access_token}"))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("accept", "application/json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return AnthropicUsageOutcome::Error(e.to_string()),
    };
    let status = resp.status().as_u16();
    let retry_after_header = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let text = resp.text().await.unwrap_or_default();
    if status == 429 {
        let secs = retry_after_header
            .as_deref()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(300)
            .clamp(1, 3600);
        return AnthropicUsageOutcome::RateLimited {
            retry_after_ms: secs * 1000,
        };
    }
    if status == 403 {
        let lower = text.to_ascii_lowercase();
        if lower.contains("oauth_scope_insufficient") || lower.contains("user:profile") {
            return AnthropicUsageOutcome::ScopeInsufficient;
        }
        return AnthropicUsageOutcome::Forbidden;
    }
    if !(200..300).contains(&status) {
        return AnthropicUsageOutcome::Error(format!("HTTP {status}"));
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(v) => AnthropicUsageOutcome::Ok(v),
        Err(e) => AnthropicUsageOutcome::Error(format!("invalid usage JSON: {e}")),
    }
}
