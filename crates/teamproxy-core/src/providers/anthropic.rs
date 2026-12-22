//! Anthropic (Claude Code) OAuth PKCE login, token refresh, profile, usage report,
//! and model-quota classification helpers.

use crate::config::{normalize_expires_at, now_ms, redact_log_line};
use crate::providers::{
    create_pkce, oauth_response_expires_at, random_oauth_state, OAuthCallbackServer, RefreshError,
    RefreshedTokens,
};
use crate::tls::build_http_client;
use anyhow::{anyhow, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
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

/// The Claude Code `claude` binary: `TEAMCLAUDE_CLAUDE_BIN` → platform default install dirs
/// (`~/.local/bin`, …) → `PATH` → bare `claude` (the shared rule in
/// [`crate::cli_tools::resolve_external_cli_bin`]).
pub fn resolve_claude_bin() -> std::path::PathBuf {
    crate::cli_tools::resolve_pool_cli_bin(crate::config::PoolKind::Anthropic)
}

/// Model-scoped weekly window label (`7d_oi` for Fable/Mythos tier models).
pub fn model_quota_label(model: Option<&str>) -> Option<&'static str> {
    let m = model?;
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)(^|[-_.])(fable|mythos)($|[-_.\d])").expect("valid model label regex")
    });
    re.is_match(m).then_some("7d_oi")
}

/// The inference path (`count_tokens`, `batches` and the other `/v1/*` lookups are not): only its
/// answers carry the account's quota headers.
pub fn is_anthropic_inference_path(url: &str) -> bool {
    url.split('?').next().unwrap_or("") == "/v1/messages"
}

/// Detect Anthropic entitlement 404: `not_found_error` whose message is exactly `model: <id>`.
/// The upstream never knows a bracket suffix (`[1m]`), so the model is compared without it.
pub fn is_anthropic_model_not_found(body: &str, model: Option<&str>) -> bool {
    let Some(model) = model.filter(|m| !m.is_empty()) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let err = val.get("error");
    let kind = err.and_then(|e| e.get("type")).and_then(|v| v.as_str());
    let msg = err.and_then(|e| e.get("message")).and_then(|v| v.as_str());
    kind == Some("not_found_error")
        && msg == Some(format!("model: {}", strip_model_bracket_suffix(model)).as_str())
}

/// Drop one trailing `[...]` suffix (`claude-opus-4[1m]` → `claude-opus-4`).
fn strip_model_bracket_suffix(model: &str) -> &str {
    if let Some(stripped) = model.strip_suffix(']') {
        if let Some(open) = stripped.rfind('[') {
            if !stripped[open + 1..].contains(']') {
                return &model[..open];
            }
        }
    }
    model
}

/// Where to read an OAuth account's own usage report. `false` (or an empty string) disables it,
/// a non-empty string names the endpoint (tests point it at a fixture), otherwise it is derived
/// only when the upstream is the real `https://api.anthropic.com` — a custom or fixture upstream
/// never receives an unexpected GET against the production usage endpoint.
pub fn resolve_anthropic_usage_url(configured: Option<&Value>, upstream: &str) -> Option<String> {
    match configured {
        Some(Value::Bool(false)) => return None,
        Some(Value::String(s)) => {
            let s = s.trim();
            return (!s.is_empty()).then(|| s.to_string());
        }
        _ => {}
    }
    let url = Url::parse(upstream.trim()).ok()?;
    if url.scheme() == "https" && url.host_str() == Some("api.anthropic.com") {
        Some(format!("{}/api/oauth/usage", url.origin().ascii_serialization()))
    } else {
        None
    }
}

/// Quota headers synthesized from an `/api/oauth/usage` report, ready for `update_quota`.
#[derive(Debug, Clone)]
pub struct AnthropicUsageHeaders {
    pub headers: http::HeaderMap,
    /// `five_hour: null` stated explicitly (the account has no 5-hour window, e.g. Ultra).
    pub no_five_hour: bool,
    /// The 5-hour window exists but is idle (0%, no reset yet), so `headers` says nothing of it.
    pub idle_five_hour: bool,
}

/// Translate an `/api/oauth/usage` report into `anthropic-ratelimit-unified-*` headers.
/// A window counts only with a utilization in `0..=100` and a future `resets_at`
/// (seconds = `ceil(at / 1000)`); Fable/Mythos weekly limits (`limits[]`, `weekly_scoped`, no
/// surface, display name `Fable …`/`Mythos …`) become `7d_oi` — the most utilized one when the
/// report lists several. A report with no valid window is an error.
pub fn parse_anthropic_usage_headers(val: &Value, now_ms: i64) -> Result<AnthropicUsageHeaders> {
    let mut headers = http::HeaderMap::new();
    // A usable window: utilization percent in `0..=100` and a future reset (epoch ms).
    let window = |percent: Option<&Value>, reset: Option<&Value>| -> Option<(f64, i64)> {
        let pct = percent.and_then(Value::as_f64).filter(|p| p.is_finite())?;
        if !(0.0..=100.0).contains(&pct) {
            return None;
        }
        let at = reset
            .and_then(Value::as_str)
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s.trim()).ok())
            .map(|dt| dt.timestamp_millis())?;
        (at > now_ms).then_some((pct, at))
    };
    let mut put = |label: &str, found: Option<(f64, i64)>| {
        let Some((pct, at)) = found else {
            return;
        };
        let reset_secs = at.div_euclid(1000) + i64::from(at.rem_euclid(1000) != 0);
        let util = (pct / 100.0).to_string();
        for (suffix, value) in [("utilization", util), ("reset", reset_secs.to_string())] {
            if let (Ok(name), Ok(hv)) = (
                http::HeaderName::from_bytes(
                    format!("anthropic-ratelimit-unified-{label}-{suffix}").as_bytes(),
                ),
                http::HeaderValue::from_str(&value),
            ) {
                headers.insert(name, hv);
            }
        }
    };
    let five = val.get("five_hour");
    put(
        "5h",
        window(
            five.and_then(|w| w.get("utilization")),
            five.and_then(|w| w.get("resets_at")),
        ),
    );
    let seven = val.get("seven_day");
    put(
        "7d",
        window(
            seven.and_then(|w| w.get("utilization")),
            seven.and_then(|w| w.get("resets_at")),
        ),
    );
    static OI_TIER: OnceLock<Regex> = OnceLock::new();
    let oi_tier = OI_TIER.get_or_init(|| {
        Regex::new(r"(?i)^(?:fable|mythos)(?:\s|$)").expect("valid Fable/Mythos regex")
    });
    let mut tightest_oi: Option<(f64, i64)> = None;
    for limit in val.get("limits").and_then(Value::as_array).into_iter().flatten() {
        let scope = limit.get("scope");
        let surface = scope.and_then(|s| s.get("surface"));
        let surface_set = surface.is_some_and(|s| match s {
            Value::Null | Value::Bool(false) => false,
            Value::String(s) => !s.is_empty(),
            _ => true,
        });
        let display = scope
            .and_then(|s| s.get("model"))
            .and_then(|m| m.get("display_name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if limit.get("kind").and_then(Value::as_str) == Some("weekly_scoped")
            && !surface_set
            && oi_tier.is_match(display)
        {
            if let Some(found) = window(limit.get("percent"), limit.get("resets_at")) {
                if tightest_oi.is_none_or(|(pct, _)| found.0 > pct) {
                    tightest_oi = Some(found);
                }
            }
        }
    }
    put("7d_oi", tightest_oi);
    if headers.is_empty() {
        return Err(anyhow!("No valid quota windows"));
    }
    let no_five_hour = val
        .as_object()
        .and_then(|o| o.get("five_hour"))
        .is_some_and(Value::is_null);
    let idle_five_hour = five.is_some_and(|w| {
        w.get("utilization").and_then(Value::as_f64) == Some(0.0)
            && w.get("resets_at").is_none_or(Value::is_null)
    });
    Ok(AnthropicUsageHeaders {
        headers,
        no_five_hour,
        idle_five_hour,
    })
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

/// Claude Code's own `CLAUDE_CONFIG_DIR` (empty counts as unset).
fn claude_config_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The login file Claude Code uses here: `$CLAUDE_CONFIG_DIR/.credentials.json`, else
/// `~/.claude/.credentials.json` (left unexpanded; [`import_credentials`] expands it).
pub fn claude_credentials_file() -> String {
    claude_config_dir().map_or_else(
        || "~/.claude/.credentials.json".to_string(),
        |dir| dir.join(".credentials.json").to_string_lossy().into_owned(),
    )
}

/// The settings file Claude Code uses here (key approvals, onboarding):
/// `$CLAUDE_CONFIG_DIR/.claude.json`, else `~/.claude.json`.
pub fn claude_settings_file() -> PathBuf {
    claude_config_dir()
        .unwrap_or_else(|| teamproxy_platform::expand_tilde("~"))
        .join(".claude.json")
}

/// Import OAuth credentials from Claude Code's credentials JSON ([`claude_credentials_file`]).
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
                        message: format!(
                            "Token refresh failed ({status}): {}",
                            redact_log_line(&text)
                        ),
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
                let expires_at = Some(oauth_response_expires_at(&data, now_ms(), 3600));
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
    /// HTTP status of a refused lookup (`None`: no answer, or an unreadable one).
    pub error_status: Option<u16>,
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
            error: Some(format!(
                "HTTP {status}: {}",
                redact_log_line(&text.chars().take(200).collect::<String>())
            )),
            error_status: Some(status),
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
        error_status: None,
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
///
/// `Ok(None)` = nothing usable was pasted (keep waiting for the browser callback).
/// A `state` carried by the paste (URL query or `#state`) that differs from `expected_state`
/// is an error, like the loopback callback's own state check.
pub fn parse_manual_anthropic_code(
    raw: &str,
    expected_state: Option<&str>,
) -> Result<Option<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let expected = expected_state.filter(|s| !s.is_empty());
    let check_state = |got: &str| -> Result<()> {
        match expected {
            Some(exp) if !got.is_empty() && got != exp => Err(anyhow!("OAuth state mismatch")),
            _ => Ok(()),
        }
    };
    if let Ok(parsed) = Url::parse(trimmed) {
        let code = parsed
            .query_pairs()
            .find(|(k, _)| k == "code")
            .map(|(_, v)| v.trim().to_string())
            .filter(|c| !c.is_empty());
        if let Some(code) = code {
            if let Some((_, state)) = parsed.query_pairs().find(|(k, _)| k == "state") {
                check_state(state.trim())?;
            }
            return Ok(Some(code));
        }
    }
    let (before_hash, after_hash) = match trimmed.split_once('#') {
        Some((code, state)) => (code.trim(), Some(state.trim())),
        None => (trimmed, None),
    };
    if let Some(state) = after_hash {
        check_state(state)?;
    }
    let code_only = before_hash.split('&').next().unwrap_or(before_hash).trim();
    Ok((!code_only.is_empty()).then(|| code_only.to_string()))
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

    let callback = server.wait_for_code(Duration::from_secs(600));
    tokio::pin!(callback);
    let code = tokio::select! {
        cb = &mut callback => cb?,
        manual = manual_code_rx => {
            // The manual channel closing (the GUI cancelling the sign-in) ends the login.
            let raw = manual.map_err(|_| anyhow!("로그인 대기 중 취소되었습니다."))?;
            match parse_manual_anthropic_code(&raw, Some(&state))? {
                Some(code) => code,
                // An empty paste never cancels the login: the browser callback is still the
                // way in, under its original deadline.
                None => callback.await?,
            }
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
        return Err(anyhow!(
            "Token exchange failed ({status}): {}",
            redact_log_line(&text)
        ));
    }
    let data: Value = serde_json::from_str(&text)?;
    let access_token = data
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Token exchange missing access_token"))?
        .to_string();
    let refresh_token = data
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let expires_at = Some(oauth_response_expires_at(&data, now_ms(), 3600));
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

/// Back-off for a usage-report 429 (jitter excluded): `Retry-After` seconds when positive, else an
/// HTTP-date still in the future, else 5 minutes; capped at 1 hour.
pub fn anthropic_usage_retry_after_ms(retry_after: Option<&str>, now_ms: i64) -> u64 {
    const DEFAULT_MS: i64 = 300_000;
    const CAP_MS: i64 = 3_600_000;
    let raw = retry_after.map(str::trim).filter(|s| !s.is_empty());
    let wait = raw
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|secs| secs.is_finite() && *secs > 0.0)
        .map(|secs| (secs * 1000.0).round() as i64)
        .or_else(|| {
            raw.and_then(|s| chrono::DateTime::parse_from_rfc2822(s).ok())
                .map(|dt| dt.timestamp_millis() - now_ms)
                .filter(|ms| *ms > 0)
        })
        .unwrap_or(DEFAULT_MS);
    wait.clamp(1, CAP_MS) as u64
}

/// True for the usage endpoint's "this credential lacks `user:profile`" 403
/// (`permission_error` with `oauth_scope_insufficient` or a `required_scopes` list naming it).
fn is_usage_scope_insufficient(body: &str) -> bool {
    let Ok(val) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let Some(err) = val.get("error") else {
        return false;
    };
    if err.get("type").and_then(Value::as_str) != Some("permission_error") {
        return false;
    }
    let details = err.get("details");
    details
        .and_then(|d| d.get("error_code"))
        .and_then(Value::as_str)
        == Some("oauth_scope_insufficient")
        || details
            .and_then(|d| d.get("required_scopes"))
            .and_then(Value::as_array)
            .is_some_and(|scopes| scopes.iter().any(|s| s.as_str() == Some("user:profile")))
}

/// GET an OAuth account's usage report. `usage_url` comes from [`resolve_anthropic_usage_url`].
pub async fn fetch_anthropic_usage(access_token: &str, usage_url: &str) -> AnthropicUsageOutcome {
    let url = usage_url;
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
        return AnthropicUsageOutcome::RateLimited {
            retry_after_ms: anthropic_usage_retry_after_ms(retry_after_header.as_deref(), now_ms()),
        };
    }
    if status == 403 {
        if is_usage_scope_insufficient(&text) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::test_support::{spawn_mock, MockResponse};
    use teamproxy_testkit::{closed_port, never_finishes, raw_http, within};

    #[test]
    fn only_v1_messages_itself_is_the_inference_path() {
        for url in ["/v1/messages", "/v1/messages?beta=true"] {
            assert!(is_anthropic_inference_path(url), "{url}");
        }
        for url in ["/v1/messages/count_tokens?beta=true", "/v1/messages/batches", "/v1/models", "/api/oauth/profile", ""] {
            assert!(!is_anthropic_inference_path(url), "{url}");
        }
    }

    const NOW: i64 = 1_800_000_000_000;

    fn iso(ms: i64) -> String {
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
            .unwrap()
            .to_rfc3339()
    }

    fn hdr<'a>(h: &'a http::HeaderMap, name: &str) -> Option<&'a str> {
        h.get(name).and_then(|v| v.to_str().ok())
    }

    #[test]
    fn model_not_found_is_an_exact_match_on_the_bracketless_model() {
        let body = r#"{"type":"error","error":{"type":"not_found_error","message":"model: claude-mythos-5-2"}}"#;
        assert!(is_anthropic_model_not_found(body, Some("claude-mythos-5-2")));
        assert!(is_anthropic_model_not_found(body, Some("claude-mythos-5-2[1m]")));
        // A prefix of the refused model, or extra text, is not the entitlement verdict.
        assert!(!is_anthropic_model_not_found(body, Some("claude-mythos-5")));
        let wrapped = r#"{"error":{"type":"not_found_error","message":"unknown model: claude-x (see docs)"}}"#;
        assert!(!is_anthropic_model_not_found(wrapped, Some("claude-x")));
        assert!(!is_anthropic_model_not_found(body, None));
    }

    #[test]
    fn usage_url_is_derived_only_for_the_real_anthropic_api() {
        assert_eq!(
            resolve_anthropic_usage_url(None, "https://api.anthropic.com").as_deref(),
            Some("https://api.anthropic.com/api/oauth/usage")
        );
        assert_eq!(resolve_anthropic_usage_url(None, "http://127.0.0.1:9/"), None);
        assert_eq!(resolve_anthropic_usage_url(None, "https://gateway.example"), None);
        assert_eq!(resolve_anthropic_usage_url(None, "http://api.anthropic.com"), None);
        assert_eq!(
            resolve_anthropic_usage_url(Some(&json!(false)), "https://api.anthropic.com"),
            None
        );
        assert_eq!(
            resolve_anthropic_usage_url(Some(&json!("")), "https://api.anthropic.com"),
            None
        );
        assert_eq!(
            resolve_anthropic_usage_url(Some(&json!("http://127.0.0.1:1/u")), "http://x")
                .as_deref(),
            Some("http://127.0.0.1:1/u")
        );
    }

    #[test]
    fn usage_report_becomes_unified_headers_with_fable_window() {
        let val = json!({
            "five_hour": { "utilization": 37.0, "resets_at": iso(NOW + 1_500) },
            "seven_day": { "utilization": 12.5, "resets_at": iso(NOW + 86_400_000) },
            "limits": [
                { "kind": "weekly_scoped", "percent": 80.0, "resets_at": iso(NOW + 3_600_000),
                  "scope": { "model": { "display_name": "Fable 5" } } },
                { "kind": "weekly_scoped", "percent": 99.0, "resets_at": iso(NOW + 3_600_000),
                  "scope": { "surface": "web", "model": { "display_name": "Fable 5" } } },
                { "kind": "weekly_scoped", "percent": 50.0, "resets_at": iso(NOW + 3_600_000),
                  "scope": { "model": { "display_name": "Fabled" } } }
            ]
        });
        let parsed = parse_anthropic_usage_headers(&val, NOW).unwrap();
        let h = &parsed.headers;
        assert_eq!(hdr(h, "anthropic-ratelimit-unified-5h-utilization"), Some("0.37"));
        // ceil(ms / 1000): a reset 1.5 s ahead rounds up.
        assert_eq!(
            hdr(h, "anthropic-ratelimit-unified-5h-reset"),
            Some(((NOW + 2_000) / 1000).to_string().as_str())
        );
        assert_eq!(hdr(h, "anthropic-ratelimit-unified-7d-utilization"), Some("0.125"));
        assert_eq!(hdr(h, "anthropic-ratelimit-unified-7d_oi-utilization"), Some("0.8"));
        assert!(h.get("anthropic-ratelimit-unified-status").is_none());
        assert!(!parsed.no_five_hour);
    }

    #[test]
    fn usage_report_maps_mythos_weekly_limits_to_the_oi_window_too() {
        let limit = |name: &str, pct: f64| {
            json!({ "kind": "weekly_scoped", "percent": pct, "resets_at": iso(NOW + 3_600_000),
                    "scope": { "model": { "display_name": name } } })
        };
        let oi = |limits: Vec<Value>| {
            let val = json!({
                "seven_day": { "utilization": 1.0, "resets_at": iso(NOW + 86_400_000) },
                "limits": limits,
            });
            let parsed = parse_anthropic_usage_headers(&val, NOW).unwrap();
            hdr(&parsed.headers, "anthropic-ratelimit-unified-7d_oi-utilization").map(str::to_string)
        };
        assert_eq!(oi(vec![limit("Mythos 5", 40.0)]).as_deref(), Some("0.4"));
        assert_eq!(oi(vec![limit("MYTHOS", 41.0)]).as_deref(), Some("0.41"));
        assert_eq!(oi(vec![limit("mythos\t5.2", 42.0)]).as_deref(), Some("0.42"));
        // Names that merely start with the tier word do not count.
        assert_eq!(oi(vec![limit("Mythology 1", 90.0)]), None);
        assert_eq!(oi(vec![limit("Mythos-5", 90.0)]), None);
        assert_eq!(oi(vec![limit("Opus 5", 90.0)]), None);
        // Fable and Mythos both listed: the most utilized one is the binding window, in any order.
        assert_eq!(
            oi(vec![limit("Fable 5", 70.0), limit("Mythos 5", 30.0)]).as_deref(),
            Some("0.7")
        );
        assert_eq!(
            oi(vec![limit("Mythos 5", 30.0), limit("Fable 5", 70.0)]).as_deref(),
            Some("0.7")
        );
    }

    #[test]
    fn usage_report_drops_invalid_windows_and_states_no_five_hour_only_when_null() {
        // Out-of-range utilization, past reset, and missing reset are all dropped.
        let val = json!({
            "five_hour": { "utilization": 10.0 },
            "seven_day": { "utilization": 140.0, "resets_at": iso(NOW + 1000) },
        });
        assert!(parse_anthropic_usage_headers(&val, NOW).is_err());
        let past = json!({ "seven_day": { "utilization": 10.0, "resets_at": iso(NOW - 1) } });
        assert!(parse_anthropic_usage_headers(&past, NOW).is_err());

        // An idle 5h window (no reset) is not "no 5h window".
        let idle = json!({
            "five_hour": { "utilization": 0.0, "resets_at": null },
            "seven_day": { "utilization": 5.0, "resets_at": iso(NOW + 1000) },
        });
        let parsed = parse_anthropic_usage_headers(&idle, NOW).unwrap();
        assert!(!parsed.no_five_hour);
        assert!(parsed.idle_five_hour);
        assert!(parsed.headers.get("anthropic-ratelimit-unified-5h-utilization").is_none());

        let ultra = json!({
            "five_hour": null,
            "seven_day": { "utilization": 5.0, "resets_at": iso(NOW + 1000) },
        });
        assert!(parse_anthropic_usage_headers(&ultra, NOW).unwrap().no_five_hour);
    }

    #[test]
    fn manual_code_checks_state_in_url_and_hash_forms() {
        let st = Some("expected");
        assert_eq!(parse_manual_anthropic_code("  ", st).unwrap(), None);
        assert_eq!(
            parse_manual_anthropic_code("abc#expected", st).unwrap().as_deref(),
            Some("abc")
        );
        assert!(parse_manual_anthropic_code("abc#other", st).is_err());
        assert_eq!(
            parse_manual_anthropic_code("http://localhost:1/callback?code=c1&state=expected", st)
                .unwrap()
                .as_deref(),
            Some("c1")
        );
        assert!(parse_manual_anthropic_code("http://localhost:1/callback?code=c1&state=bad", st).is_err());
        assert_eq!(
            parse_manual_anthropic_code("plain-code", st).unwrap().as_deref(),
            Some("plain-code")
        );
    }

    #[test]
    fn usage_retry_after_honours_seconds_dates_and_caps() {
        assert_eq!(anthropic_usage_retry_after_ms(Some("120"), NOW), 120_000);
        assert_eq!(anthropic_usage_retry_after_ms(Some("0"), NOW), 300_000);
        assert_eq!(anthropic_usage_retry_after_ms(Some("-4"), NOW), 300_000);
        assert_eq!(anthropic_usage_retry_after_ms(None, NOW), 300_000);
        assert_eq!(anthropic_usage_retry_after_ms(Some("999999"), NOW), 3_600_000);
        let future = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(NOW + 90_000)
            .unwrap()
            .to_rfc2822();
        assert_eq!(anthropic_usage_retry_after_ms(Some(&future), NOW), 90_000);
        let past = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(NOW - 90_000)
            .unwrap()
            .to_rfc2822();
        assert_eq!(anthropic_usage_retry_after_ms(Some(&past), NOW), 300_000);
    }

    #[tokio::test]
    async fn usage_403_scope_verdict_reads_the_error_structure() {
        let mock = spawn_mock(|req| match req.target.as_str() {
            "/scope" => MockResponse::json(
                403,
                r#"{"error":{"type":"permission_error","details":{"error_code":"oauth_scope_insufficient"}}}"#,
            ),
            "/scopes" => MockResponse::json(
                403,
                r#"{"error":{"type":"permission_error","details":{"required_scopes":["user:profile"]}}}"#,
            ),
            // Mentions the scope in free text only: an ordinary 403.
            _ => MockResponse::json(403, r#"{"error":{"type":"forbidden","message":"needs user:profile"}}"#),
        })
        .await;
        assert!(matches!(
            fetch_anthropic_usage("t", &mock.url("/scope")).await,
            AnthropicUsageOutcome::ScopeInsufficient
        ));
        assert!(matches!(
            fetch_anthropic_usage("t", &mock.url("/scopes")).await,
            AnthropicUsageOutcome::ScopeInsufficient
        ));
        assert!(matches!(
            fetch_anthropic_usage("t", &mock.url("/other")).await,
            AnthropicUsageOutcome::Forbidden
        ));
    }

    #[tokio::test]
    async fn usage_429_backs_off_by_retry_after() {
        let mock = spawn_mock(|_| MockResponse {
            status: 429,
            headers: vec![("retry-after", "42".to_string())],
            body: String::new(),
        })
        .await;
        match fetch_anthropic_usage("t", &mock.url("/u")).await {
            AnthropicUsageOutcome::RateLimited { retry_after_ms } => assert_eq!(retry_after_ms, 42_000),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn closing_the_manual_channel_cancels_the_login_at_once() {
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        let (url_tx, url_rx) = std::sync::mpsc::channel::<String>();
        let token_url = format!("http://127.0.0.1:{}/token", closed_port());
        let login = tokio::spawn(async move {
            login_anthropic_oauth_with_manual(Some(&token_url), rx, move |u| {
                let _ = url_tx.send(u.to_string());
            })
            .await
        });
        // The login is waiting once it has shown its authorization URL.
        within("the authorization URL", tokio::task::spawn_blocking(move || url_rx.recv().unwrap()))
            .await
            .unwrap();
        drop(tx);
        let err = within("the cancelled login to end", login).await.unwrap().unwrap_err();
        assert!(err.to_string().contains("취소"), "{err}");
    }

    #[tokio::test]
    async fn empty_manual_input_keeps_waiting_for_the_browser_callback() {
        let token = spawn_mock(|_| {
            MockResponse::json(200, r#"{"access_token":"at","refresh_token":"","expires_in":-1}"#)
        })
        .await;
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        let (url_tx, url_rx) = std::sync::mpsc::channel::<String>();
        let mut login = tokio::spawn({
            let token_url = token.url("/token");
            async move {
                login_anthropic_oauth_with_manual(Some(&token_url), rx, move |u| {
                    let _ = url_tx.send(u.to_string());
                })
                .await
            }
        });
        let auth_url = tokio::task::spawn_blocking(move || url_rx.recv().unwrap())
            .await
            .unwrap();
        let parsed = Url::parse(&auth_url).unwrap();
        let q: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        let redirect = Url::parse(&q["redirect_uri"]).unwrap();
        let state = q["state"].clone();

        tx.send("   ".to_string()).unwrap();
        never_finishes("the login after an empty paste", &mut login).await;

        raw_http(
            redirect.port().unwrap(),
            format!("GET /callback?code=cb&state={state} HTTP/1.1\r\n\r\n").as_bytes(),
        )
        .await;

        let tokens = within("the login", login).await.unwrap().unwrap();
        assert_eq!(tokens.access_token, "at");
        // An empty refresh token is no refresh token; a negative lifetime falls back to 1 h.
        assert_eq!(tokens.refresh_token, None);
        assert!(tokens.expires_at.unwrap() > now_ms() + 3_000_000);
        let reqs = token.requests.lock().unwrap();
        assert!(reqs[0].body.contains(r#""code":"cb""#));
    }
}
