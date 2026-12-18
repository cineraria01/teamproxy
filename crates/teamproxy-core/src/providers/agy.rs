//! Antigravity (agy) provider helpers — Google OAuth (never hardcoded secret: config override or
//! agy binary scan + token-endpoint probe), loadCodeAssist, 2-group (`gemini`/`3p`) quota summary,
//! project rewrite, and Google RPC 429/401 formatting.

use crate::config::{now_ms, TeamProxyConfig};
use crate::providers::{
    child_env_os, create_pkce, decode_jwt_payload, json_finite_f64, oauth_response_expires_at,
    random_oauth_state, OAuthCallbackServer, RefreshError, RefreshedTokens,
};
use crate::tls::build_http_client;
use anyhow::{anyhow, Result};
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::Engine;
use std::ffi::OsString;
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::PathBuf;
use std::sync::{OnceLock, RwLock};
use std::time::Duration;
use url::Url;

pub const AGY_DEFAULT_UPSTREAM: &str = "https://daily-cloudcode-pa.googleapis.com";
pub const AGY_DEFAULT_PROJECT: &str = "aicode-consumers";
pub const AGY_DEFAULT_USER_AGENT: &str =
    "antigravity/cli/1.3.3 (aidev_client; os_type=darwin; arch=arm64; cl=996823801; auth_method=consumer)";
pub const AGY_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const AGY_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const AGY_EXHAUSTED_FALLBACK_MS: i64 = 5 * 60 * 1000;
/// Last-known-good preservation window for transiently dropped `fetchAvailableModels` keys (30m).
pub const AGY_MODEL_CATALOG_TTL_MS: i64 = 30 * 60 * 1000;
const AGY_MODEL_CATALOG_MAX_ENTRIES: usize = 256;

// Public prefixes only — secrets are NEVER hardcoded in the repository.
const AGY_CLIENT_ID_PREFIX: &[u8] = b"1071006060591-";
const AGY_CLIENT_ID_SUFFIX: &[u8] = b".apps.googleusercontent.com";
const AGY_SECRET_PREFIX: &[u8] = b"GOCSPX-";
const AGY_SECRET_BODY_LENGTH: usize = 28;
const KEYRING_PREFIX: &str = "go-keyring-base64:";
const PROBE_REFRESH_TOKEN: &str = "teamagy-oauth-client-probe";

pub fn agy_scopes() -> String {
    [
        "openid",
        "email",
        "profile",
        "https://www.googleapis.com/auth/aicode",
        "https://www.googleapis.com/auth/cclog",
        "https://www.googleapis.com/auth/cloud-platform",
        "https://www.googleapis.com/auth/experimentsandconfigs",
        "https://www.googleapis.com/auth/userinfo.email",
        "https://www.googleapis.com/auth/userinfo.profile",
    ]
    .join(" ")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgyCredentials {
    pub access_token: String,
    pub refresh_token: String,
    pub id_token: Option<String>,
    pub expires_at: Option<i64>,
    pub account_uuid: String,
    pub email: Option<String>,
    pub client_id: Option<String>,
}

/// Node `Buffer.from(text, 'base64')` leniency: whitespace/newlines anywhere, missing or extra `=`
/// padding, URL-safe `-`/`_`, and non-canonical trailing bits are all accepted.
fn decode_lenient_base64(text: &str) -> Result<Vec<u8>> {
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    let unpadded = cleaned.trim_end_matches('=');
    Ok(LENIENT.decode(unpadded)?)
}

pub fn parse_agy_stored_login(raw: &str) -> Result<Value> {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw).trim();
    let json_text = if let Some(b64) = trimmed.strip_prefix(KEYRING_PREFIX) {
        let bytes = decode_lenient_base64(b64)?;
        let s = String::from_utf8(bytes)?;
        s.strip_prefix('\u{feff}').unwrap_or(&s).to_string()
    } else {
        trimmed.to_string()
    };
    Ok(serde_json::from_str(&json_text)?)
}

fn claim_str(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Array(arr) => arr
            .first()
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

pub fn parse_agy_credentials(stored: &Value) -> Result<AgyCredentials> {
    let token = stored
        .get("token")
        .and_then(|v| v.as_object())
        .ok_or_else(|| anyhow!("agy login must contain a \"token\" object"))?;
    let access_token = token
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("agy login is missing token.access_token"))?
        .to_string();
    let refresh_token = token
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("agy login is missing token.refresh_token"))?
        .to_string();
    let id_token = stored
        .get("id_token")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let claims = id_token
        .as_deref()
        .map(decode_jwt_payload)
        .unwrap_or_default();
    let sub = claim_str(claims.get("sub"))
        .ok_or_else(|| anyhow!("agy login id_token has no subject (sub)"))?;
    let expires_at = token
        .get("expiry")
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp_millis());
    Ok(AgyCredentials {
        access_token,
        refresh_token,
        id_token,
        expires_at,
        account_uuid: sub,
        email: claim_str(claims.get("email")),
        client_id: claim_str(claims.get("aud")),
    })
}

pub fn read_agy_keychain_login() -> Result<AgyCredentials> {
    let secret = teamproxy_platform::read_keychain_secret("gemini", "antigravity")?
        .ok_or_else(|| {
            anyhow!(
                "No agy login in keychain (service \"gemini\", account \"antigravity\"). \
                 Sign in with `agy` once, or import a file with --file."
            )
        })?;
    let stored = parse_agy_stored_login(&secret)?;
    parse_agy_credentials(&stored)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyOAuthCandidates {
    pub client_ids: Vec<String>,
    pub client_secrets: Vec<String>,
}

fn is_secret_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_lower_alnum(b: u8) -> bool {
    b.is_ascii_digit() || b.is_ascii_lowercase()
}

/// Byte-scan an `agy` binary for OAuth client ID and `GOCSPX-` secret candidates.
/// Handles glued Go string tables where a secret is the head of a longer ASCII run.
pub fn extract_agy_oauth_client(bytes: &[u8]) -> AgyOAuthCandidates {
    let mut ids = BTreeSet::new();
    let mut secrets = BTreeSet::new();

    if bytes.len() >= AGY_CLIENT_ID_PREFIX.len() + AGY_CLIENT_ID_SUFFIX.len() {
        let mut i = 0;
        while i + AGY_CLIENT_ID_PREFIX.len() <= bytes.len() {
            if &bytes[i..i + AGY_CLIENT_ID_PREFIX.len()] == AGY_CLIENT_ID_PREFIX {
                let mut end = i + AGY_CLIENT_ID_PREFIX.len();
                while end < bytes.len() && is_lower_alnum(bytes[end]) {
                    end += 1;
                }
                if end > i + AGY_CLIENT_ID_PREFIX.len()
                    && end + AGY_CLIENT_ID_SUFFIX.len() <= bytes.len()
                    && &bytes[end..end + AGY_CLIENT_ID_SUFFIX.len()] == AGY_CLIENT_ID_SUFFIX
                {
                    let total_end = end + AGY_CLIENT_ID_SUFFIX.len();
                    if let Ok(s) = std::str::from_utf8(&bytes[i..total_end]) {
                        ids.insert(s.to_string());
                    }
                }
            }
            i += 1;
        }
    }

    let secret_len = AGY_SECRET_PREFIX.len() + AGY_SECRET_BODY_LENGTH;
    if bytes.len() >= secret_len {
        let mut i = 0;
        while i + secret_len <= bytes.len() {
            if &bytes[i..i + AGY_SECRET_PREFIX.len()] == AGY_SECRET_PREFIX {
                let body = &bytes[i + AGY_SECRET_PREFIX.len()..i + secret_len];
                if body.iter().all(|&b| is_secret_byte(b)) {
                    if let Ok(s) = std::str::from_utf8(&bytes[i..i + secret_len]) {
                        secrets.insert(s.to_string());
                    }
                }
            }
            i += 1;
        }
    }

    AgyOAuthCandidates {
        client_ids: ids.into_iter().collect(),
        client_secrets: secrets.into_iter().collect(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeVerdict {
    Valid,
    Invalid,
    Unknown,
}

/// Side-effect-free probe against Google's token endpoint (`400 invalid_grant` => Valid, `invalid_client` => Invalid).
pub async fn probe_agy_oauth_client(
    client_id: &str,
    client_secret: &str,
    token_url_override: Option<&str>,
) -> ProbeVerdict {
    let token_url = token_url_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(AGY_TOKEN_URL);
    let Ok(client) = build_http_client(Some(Duration::from_secs(30)), false) else {
        return ProbeVerdict::Unknown;
    };
    let resp = match client
        .post(token_url)
        .header("accept", "application/json")
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", PROBE_REFRESH_TOKEN),
            ("client_id", client_id),
            ("client_secret", client_secret),
        ])
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return ProbeVerdict::Unknown,
    };
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let code = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string));
    if status == 400 && code.as_deref() == Some("invalid_grant") {
        ProbeVerdict::Valid
    } else if code.as_deref() == Some("invalid_client") {
        ProbeVerdict::Invalid
    } else {
        ProbeVerdict::Unknown
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedAgyClient {
    pub client_id: String,
    pub client_secret: String,
    pub source: &'static str, // "config" | "probe"
}

pub async fn resolve_agy_oauth_client(
    config: &TeamProxyConfig,
    client_id_hint: Option<&str>,
    binary_path: Option<&std::path::Path>,
    rejected_secret: Option<&str>,
) -> Result<ResolvedAgyClient> {
    let configured_id = config
        .agy_oauth_client_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut configured_secret = config
        .agy_oauth_client_secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if configured_secret.is_some() && configured_secret == rejected_secret {
        configured_secret = None;
    }
    if let (Some(id), Some(secret)) = (configured_id, configured_secret) {
        return Ok(ResolvedAgyClient {
            client_id: id.to_string(),
            client_secret: secret.to_string(),
            source: "config",
        });
    }

    let fix = "set agyOAuthClientId and agyOAuthClientSecret in the TeamAgy config.";
    let scanned = if let Some(path) = binary_path {
        // Reading and byte-scanning the agy binary (tens of MB) is blocking work: it runs on the
        // blocking pool so a server-side recovery never stalls the async workers.
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || -> Result<AgyOAuthCandidates> {
            let bytes = fs::read(&path)
                .map_err(|e| anyhow!("Could not read the agy binary at {}: {e}", path.display()))?;
            Ok(extract_agy_oauth_client(&bytes))
        })
        .await
        .map_err(|e| anyhow!("agy binary scan task failed: {e}"))??
    } else {
        AgyOAuthCandidates {
            client_ids: Vec::new(),
            client_secrets: Vec::new(),
        }
    };

    let ids: Vec<String> = if let Some(id) = configured_id {
        vec![id.to_string()]
    } else if let Some(hint) = client_id_hint.map(str::trim).filter(|s| !s.is_empty()) {
        vec![hint.to_string()]
    } else {
        scanned.client_ids
    };
    let secrets: Vec<String> = if let Some(secret) = configured_secret {
        vec![secret.to_string()]
    } else {
        scanned
            .client_secrets
            .into_iter()
            .filter(|s| Some(s.as_str()) != rejected_secret)
            .collect()
    };

    if ids.is_empty() || secrets.is_empty() {
        return Err(anyhow!(
            "Could not find the agy OAuth client; {fix}"
        ));
    }

    let token_url = config.agy_token_url.as_deref();
    let mut accepted = Vec::new();
    for id in &ids {
        for secret in &secrets {
            match probe_agy_oauth_client(id, secret, token_url).await {
                ProbeVerdict::Valid => accepted.push((id.clone(), secret.clone())),
                ProbeVerdict::Invalid => {}
                ProbeVerdict::Unknown => {
                    return Err(anyhow!(
                        "Could not verify the agy OAuth client (the token endpoint gave no clear answer); {fix}"
                    ));
                }
            }
        }
    }
    if accepted.len() != 1 {
        return Err(anyhow!(
            "{} of {} candidate OAuth client pairs were accepted; not guessing — {fix}",
            accepted.len(),
            ids.len() * secrets.len()
        ));
    }
    let (client_id, client_secret) = accepted.remove(0);
    Ok(ResolvedAgyClient {
        client_id,
        client_secret,
        source: "probe",
    })
}

pub async fn refresh_agy_access_token(
    refresh_token: &str,
    client_id: Option<&str>,
    client_secret: Option<&str>,
    token_url_override: Option<&str>,
) -> std::result::Result<RefreshedTokens, RefreshError> {
    let (Some(cid), Some(csec)) = (
        client_id.map(str::trim).filter(|s| !s.is_empty()),
        client_secret.map(str::trim).filter(|s| !s.is_empty()),
    ) else {
        return Err(RefreshError {
            message: "Antigravity OAuth client is not configured (agyOAuthClientId / agyOAuthClientSecret)".to_string(),
            terminal_authentication: false,
            invalid_client: true,
            status: None,
        });
    };
    let token_url = token_url_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(AGY_TOKEN_URL);
    let client = build_http_client(Some(Duration::from_secs(30)), false)
        .map_err(|e| RefreshError::new(e.to_string()))?;
    let resp = client
        .post(token_url)
        .header("accept", "application/json")
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", cid),
            ("client_secret", csec),
        ])
        .send()
        .await
        .map_err(|e| RefreshError::new(format!("Antigravity token refresh failed: {e}")))?;

    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let code = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string));
        return Err(RefreshError {
            message: format!(
                "Antigravity token refresh failed ({status}{})",
                code.as_deref().map(|c| format!(" {c}")).unwrap_or_default()
            ),
            terminal_authentication: code.as_deref() == Some("invalid_grant"),
            invalid_client: code.as_deref() == Some("invalid_client"),
            status: Some(status),
        });
    }
    let data: Value = serde_json::from_str(&text)
        .map_err(|e| RefreshError::new(format!("invalid agy refresh JSON: {e}")))?;
    let access_token = data
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RefreshError::new("Antigravity token refresh missing access_token"))?
        .to_string();
    let next_refresh = data
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(refresh_token)
        .to_string();
    Ok(RefreshedTokens {
        access_token,
        refresh_token: Some(next_refresh),
        id_token: data
            .get("id_token")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        account_id: None,
        email: None,
        plan_type: None,
        expires_at: Some(oauth_response_expires_at(&data, now_ms(), 3600)),
    })
}

pub fn build_agy_auth_url(
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    code_challenge: &str,
    auth_url_override: Option<&str>,
) -> Result<String> {
    let base = auth_url_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(AGY_AUTH_URL);
    let mut url = Url::parse(base)?;
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", &agy_scopes())
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent")
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state);
    Ok(url.to_string())
}

pub async fn login_agy_oauth<F>(
    client_id: &str,
    client_secret: &str,
    auth_url_override: Option<&str>,
    token_url_override: Option<&str>,
    on_auth_url: F,
) -> Result<AgyCredentials>
where
    F: FnOnce(&str),
{
    let pkce = create_pkce();
    let state = random_oauth_state();
    let server = OAuthCallbackServer::start(state.clone(), None).await?;
    let redirect_uri = format!("http://127.0.0.1:{}/callback", server.port);
    let url = build_agy_auth_url(
        client_id,
        &redirect_uri,
        &state,
        &pkce.code_challenge,
        auth_url_override,
    )?;
    on_auth_url(&url);

    let code = server.wait_for_code(Duration::from_secs(600)).await?;
    let token_url = token_url_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(AGY_TOKEN_URL);
    let client = build_http_client(Some(Duration::from_secs(30)), false)?;
    let resp = client
        .post(token_url)
        .header("accept", "application/json")
        .form(&[
            ("code", code.as_str()),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("redirect_uri", redirect_uri.as_str()),
            ("grant_type", "authorization_code"),
            ("code_verifier", pkce.code_verifier.as_str()),
        ])
        .send()
        .await?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(anyhow!(
            "Google token exchange failed ({status}): {}",
            crate::config::redact_log_line(&text.chars().take(200).collect::<String>())
        ));
    }
    let data: Value = serde_json::from_str(&text)?;
    let expiry_iso = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(
        oauth_response_expires_at(&data, now_ms(), 3600),
    )
    .unwrap_or_else(chrono::Utc::now)
    .to_rfc3339();
    let stored = json!({
        "token": {
            "access_token": data.get("access_token"),
            "refresh_token": data.get("refresh_token"),
            "expiry": expiry_iso,
        },
        "id_token": data.get("id_token"),
    });
    parse_agy_credentials(&stored)
}

#[derive(Debug, Clone)]
pub struct AgyCodeAssistInfo {
    pub tier_id: Option<String>,
    pub project_id: Option<String>,
    pub paid: bool,
}

pub async fn load_agy_code_assist(
    access_token: &str,
    upstream: &str,
    user_agent: Option<&str>,
) -> Result<AgyCodeAssistInfo> {
    let base = upstream.trim_end_matches('/');
    let ua = user_agent
        .filter(|s| !s.is_empty())
        .unwrap_or(AGY_DEFAULT_USER_AGENT);
    let client = build_http_client(Some(Duration::from_secs(30)), false)?;
    let resp = client
        .post(format!("{base}/v1internal:loadCodeAssist"))
        .header("authorization", format!("Bearer {access_token}"))
        .header("content-type", "application/json")
        .header("user-agent", ua)
        .json(&json!({ "metadata": { "ideType": "ANTIGRAVITY" } }))
        .send()
        .await?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(anyhow!("loadCodeAssist failed (HTTP {status})"));
    }
    let data: Value = resp.json().await?;
    let project_id = data
        .get("cloudaicompanionProject")
        .and_then(|v| {
            v.as_str()
                .or_else(|| v.get("id").and_then(|id| id.as_str()))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let paid_tier = data
        .get("paidTier")
        .and_then(|t| t.get("id"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let current_tier = data
        .get("currentTier")
        .and_then(|t| t.get("id"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Ok(AgyCodeAssistInfo {
        paid: paid_tier.is_some(),
        tier_id: paid_tier.or(current_tier),
        project_id,
    })
}

/// `null` (or a missing field, via `#[serde(default)]`) reads as the type's default, so a partly
/// damaged `.quota.json` keeps every group it still can instead of dropping the whole block.
fn null_as_default<'de, D, T>(de: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(de)?.unwrap_or_default())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgyWindow {
    pub utilization: Option<f64>,
    pub reset: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgyGroupQuota {
    #[serde(deserialize_with = "null_as_default")]
    pub five_hour: AgyWindow,
    #[serde(deserialize_with = "null_as_default")]
    pub weekly: AgyWindow,
    pub blocked_until: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    /// When the current block was set (ms): a quota reading fetched at or after this instant
    /// that shows real headroom lifts the block whatever its reason (B-2 self-heal).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_set_at: Option<i64>,
    /// When this group's own bucket was last actually measured (ms): only a reading carrying at
    /// least one utilization for this group advances it, so a later poll omitting this group
    /// cannot turn pre-block held values into heal proof across a restart (M-3(b)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AgyGroups {
    #[serde(deserialize_with = "null_as_default")]
    pub gemini: AgyGroupQuota,
    #[serde(rename = "3p", deserialize_with = "null_as_default")]
    pub third_party: AgyGroupQuota,
}

impl AgyGroups {
    pub fn get(&self, group: &str) -> Option<&AgyGroupQuota> {
        match group {
            "gemini" => Some(&self.gemini),
            "3p" => Some(&self.third_party),
            _ => None,
        }
    }

    pub fn get_mut(&mut self, group: &str) -> Option<&mut AgyGroupQuota> {
        match group {
            "gemini" => Some(&mut self.gemini),
            "3p" => Some(&mut self.third_party),
            _ => None,
        }
    }
}

/// Model-name prefixes of the third-party (`3p`) quota group.
const AGY_3P_MODEL_PREFIXES: &[&str] = &["claude", "gpt", "chatgpt"];
/// Metadata fields of a `fetchAvailableModels` entry naming what a placeholder key really is.
const AGY_MODEL_DISPLAY_FIELDS: &[&str] = &["displayName", "label", "model", "modelName"];

/// `claude*`/`gpt*`/`chatgpt*` or an OpenAI `o<digits>` series name (`o3`, `o4-mini`), after
/// dropping any `vendor/` or `models/` path prefix. Whitespace splits display names into words.
fn is_agy_3p_model_name(raw: &str) -> bool {
    raw.split_whitespace().any(|word| {
        let lower = word.to_ascii_lowercase();
        let name = lower.rsplit('/').next().unwrap_or(&lower);
        if AGY_3P_MODEL_PREFIXES.iter().any(|p| name.starts_with(p)) {
            return true;
        }
        name.strip_prefix('o').is_some_and(|rest| {
            let series = rest.split('-').next().unwrap_or("");
            !series.is_empty() && series.bytes().all(|b| b.is_ascii_digit())
        })
    })
}

static AGY_GROUP_HINTS: OnceLock<RwLock<HashMap<String, &'static str>>> = OnceLock::new();

fn agy_group_hints() -> &'static RwLock<HashMap<String, &'static str>> {
    AGY_GROUP_HINTS.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Insert `fresh` hints; past the cap keep only this response's keys (it is the live catalog).
fn merge_group_hints(map: &mut HashMap<String, &'static str>, fresh: Vec<(String, &'static str)>) {
    let fresh: Vec<_> = fresh.into_iter().take(AGY_MODEL_CATALOG_MAX_ENTRIES).collect();
    let keep: BTreeSet<String> = fresh.iter().map(|(k, _)| k.clone()).collect();
    map.extend(fresh);
    if map.len() > AGY_MODEL_CATALOG_MAX_ENTRIES {
        map.retain(|k, _| keep.contains(k));
    }
}

/// Record each `models` key's quota group from its display metadata (`displayName`, `label`,
/// `model`, ...) so opaque keys like `MODEL_PLACEHOLDER_M532` route to the right group.
/// Entries without any display metadata are skipped (they stay on the default `gemini`).
pub fn record_agy_model_group_hints(models: &serde_json::Map<String, Value>) {
    let fresh: Vec<(String, &'static str)> = models
        .iter()
        .filter_map(|(key, entry)| {
            let names: Vec<&str> = AGY_MODEL_DISPLAY_FIELDS
                .iter()
                .filter_map(|f| entry.get(*f).and_then(Value::as_str))
                .filter(|s| !s.trim().is_empty())
                .collect();
            if names.is_empty() {
                return None;
            }
            let group = if names.iter().any(|n| is_agy_3p_model_name(n)) { "3p" } else { "gemini" };
            Some((key.trim().to_ascii_lowercase(), group))
        })
        .collect();
    if fresh.is_empty() {
        return;
    }
    let mut map = agy_group_hints().write().unwrap_or_else(|e| e.into_inner());
    merge_group_hints(&mut map, fresh);
}

pub fn agy_model_group(model: Option<&str>) -> Option<&'static str> {
    let m = model.map(str::trim).filter(|s| !s.is_empty())?;
    if is_agy_3p_model_name(m) {
        return Some("3p");
    }
    let hint = agy_group_hints()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&m.to_ascii_lowercase())
        .copied();
    Some(hint.unwrap_or("gemini"))
}

pub fn is_agy_inference_path(url: &str) -> bool {
    let path = url.split('?').next().unwrap_or("");
    path == "/v1internal:streamGenerateContent" || path == "/v1internal:generateContent"
}

pub fn is_agy_fetch_models_path(url: &str) -> bool {
    url.split('?').next().unwrap_or("") == "/v1internal:fetchAvailableModels"
}

/// Last-known-good `models` map preservation for `/v1internal:fetchAvailableModels`.
///
/// Upstream Antigravity occasionally omits an active placeholder model key (e.g.
/// `MODEL_PLACEHOLDER_M532`) on a periodic background refresh; when that happens the CLI
/// overwrites its in-memory model table and fails locally until the next refresh cycle.
/// This catalog keeps recently observed entries for `ttl_ms` and re-injects only entries
/// missing from a fresh HTTP 200 JSON response while leaving every newly returned model
/// (including fresh `quotaInfo`) untouched.
#[derive(Debug, Default)]
pub struct AgyModelCatalog {
    entries: HashMap<String, (Value, i64)>,
}

impl AgyModelCatalog {
    /// Merge recently observed model definitions missing from `body`.
    /// Returns `Some((merged_json_bytes, restored_count))` only when at least one missing
    /// model entry was preserved; otherwise returns `None` so callers pass through raw bytes.
    pub fn preserve_response(
        &mut self,
        body: &[u8],
        now: i64,
        ttl_ms: i64,
    ) -> Option<(Vec<u8>, usize)> {
        if body.is_empty() {
            return None;
        }
        let mut root: Value = serde_json::from_slice(body).ok()?;
        // Group hints first: they matter even when preservation itself is off or skipped.
        if let Some(models) = root.get("models").and_then(Value::as_object) {
            record_agy_model_group_hints(models);
        }
        if ttl_ms <= 0 {
            return None;
        }
        let obj = root.as_object_mut()?;
        if obj.contains_key("error") {
            return None;
        }
        let models = obj.get_mut("models")?.as_object_mut()?;

        self.entries
            .retain(|_, (_, seen_at)| now.saturating_sub(*seen_at) <= ttl_ms);

        for (k, v) in models.iter() {
            self.entries.insert(k.clone(), (v.clone(), now));
        }

        if self.entries.len() > AGY_MODEL_CATALOG_MAX_ENTRIES {
            let mut order: Vec<(String, i64)> = self
                .entries
                .iter()
                .map(|(k, (_, seen))| (k.clone(), *seen))
                .collect();
            order.sort_by_key(|(_, seen)| *seen);
            let excess = self.entries.len() - AGY_MODEL_CATALOG_MAX_ENTRIES;
            for (k, _) in order.into_iter().take(excess) {
                self.entries.remove(&k);
            }
        }

        let mut restored = 0usize;
        for (k, (val, _)) in &self.entries {
            if !models.contains_key(k) {
                models.insert(k.clone(), val.clone());
                restored += 1;
            }
        }
        if restored == 0 {
            return None;
        }
        serde_json::to_vec(&root).ok().map(|bytes| (bytes, restored))
    }
}

fn bucket_group(bucket: &Value, group: &Value) -> Option<&'static str> {
    let id = bucket.get("bucketId").and_then(|v| v.as_str()).unwrap_or("");
    if id.starts_with("gemini-") {
        return Some("gemini");
    }
    if id.starts_with("3p-") {
        return Some("3p");
    }
    let text = format!(
        "{} {}",
        group
            .get("displayName")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
        group
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
    )
    .to_ascii_lowercase();
    if text.contains("claude") || text.contains("gpt") {
        Some("3p")
    } else if text.contains("gemini") {
        Some("gemini")
    } else {
        None
    }
}

/// Window names (`window` field or `bucketId` suffix) for the 5-hour and weekly buckets.
const AGY_5H_WINDOW_NAMES: &[&str] = &["5h", "5hour"];
const AGY_WEEKLY_WINDOW_NAMES: &[&str] = &["weekly", "7d"];

/// Conservative merge of duplicate buckets for one group window: the higher utilization wins
/// (an unmeasured `None` never beats a reading); a tie keeps the later reset.
fn worse_agy_window(current: AgyWindow, incoming: AgyWindow) -> AgyWindow {
    let rank = |w: &AgyWindow| w.utilization.unwrap_or(f64::NEG_INFINITY);
    match rank(&incoming).partial_cmp(&rank(&current)) {
        Some(std::cmp::Ordering::Greater) => incoming,
        Some(std::cmp::Ordering::Equal) if incoming.reset > current.reset => incoming,
        _ => current,
    }
}

pub fn parse_agy_quota_summary(payload: &Value) -> AgyGroups {
    let now = now_ms();
    let mut out = AgyGroups::default();
    let Some(groups) = payload.get("groups").and_then(|v| v.as_array()) else {
        return out;
    };
    for group in groups {
        let Some(buckets) = group.get("buckets").and_then(|v| v.as_array()) else {
            continue;
        };
        for bucket in buckets {
            let Some(name) = bucket_group(bucket, group) else {
                continue;
            };
            // `window || bucketId suffix` — an empty window string falls back like a missing one.
            let window = bucket
                .get("window")
                .and_then(|v| v.as_str())
                .filter(|w| !w.is_empty())
                .or_else(|| {
                    bucket
                        .get("bucketId")
                        .and_then(|v| v.as_str())
                        .and_then(|id| id.rsplit('-').next())
                })
                .unwrap_or("");
            let is_5h = AGY_5H_WINDOW_NAMES.contains(&window);
            let is_weekly = AGY_WEEKLY_WINDOW_NAMES.contains(&window);
            if !is_5h && !is_weekly {
                continue;
            }
            let reset = bucket
                .get("resetTime")
                .and_then(|v| v.as_str())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.timestamp_millis());
            let raw_remaining = bucket.get("remainingFraction");
            // proto3 omits `remainingFraction: 0.0`; a live bucket (future reset) without it is
            // fully used. No reset (or a past one) means we cannot tell, so it stays unmeasured.
            let omitted = matches!(raw_remaining, None | Some(Value::Null));
            let utilization = match json_finite_f64(raw_remaining) {
                Some(r) => Some((1.0 - r).clamp(0.0, 1.0)),
                None if omitted && reset.is_some_and(|r| r > now) => Some(1.0),
                None => None,
            };
            let w = AgyWindow { utilization, reset };
            if let Some(entry) = out.get_mut(name) {
                let slot = if is_5h { &mut entry.five_hour } else { &mut entry.weekly };
                *slot = worse_agy_window(slot.clone(), w);
            }
        }
    }
    out
}

pub async fn fetch_agy_quota_summary(
    access_token: &str,
    upstream: &str,
    user_agent: Option<&str>,
    project_id: Option<&str>,
) -> Result<AgyGroups> {
    let base = upstream.trim_end_matches('/');
    let ua = user_agent
        .filter(|s| !s.is_empty())
        .unwrap_or(AGY_DEFAULT_USER_AGENT);
    let client = build_http_client(Some(Duration::from_secs(20)), false)?;
    let body = match project_id.filter(|s| !s.is_empty()) {
        Some(p) => json!({ "project": p }),
        None => json!({}),
    };
    let resp = client
        .post(format!("{base}/v1internal:retrieveUserQuotaSummary"))
        .header("authorization", format!("Bearer {access_token}"))
        .header("content-type", "application/json")
        .header("user-agent", ua)
        .json(&body)
        .send()
        .await?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(anyhow!("retrieveUserQuotaSummary failed (HTTP {status})"));
    }
    let payload: Value = resp.json().await?;
    Ok(parse_agy_quota_summary(&payload))
}

#[derive(Debug, Clone)]
pub struct Agy429Classification {
    /// `MODEL_CAPACITY*`: upstream model capacity, not this account's quota.
    pub capacity: bool,
    /// A short-lived limit (`RATE_LIMIT_EXCEEDED`, `USER_RATE_LIMIT_EXCEEDED`,
    /// `SERVER_OVERLOADED`, `CONCURRENT_REQUEST_LIMIT`, ...): short cooldown, never a quota block.
    pub transient: bool,
    pub reason: Option<String>,
    pub retry_delay_ms: Option<i64>,
}

/// `ErrorInfo.reason` prefixes of short-lived limits (not this account's quota).
const AGY_TRANSIENT_429_REASON_PREFIXES: &[&str] = &[
    "RATE_LIMIT_EXCEEDED",
    "USER_RATE_LIMIT_EXCEEDED",
    "SERVER_OVERLOADED",
    "CONCURRENT_REQUEST_LIMIT",
];
const AGY_CAPACITY_429_REASON_PREFIX: &str = "MODEL_CAPACITY";

/// Cap parsed retry/reset delays well below `i64::MAX` so huge upstream numbers cannot saturate
/// into `i64::MAX` and overflow downstream `now + delay` arithmetic.
const MAX_PARSED_RETRY_DELAY_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// Go `time.Duration` text (`1h2m3.5s`, `12s`, `500ms`, protobuf `2.5s`) → ms. Negative,
/// non-finite or malformed text is `None`.
fn parse_go_duration_ms(text: &str) -> Option<i64> {
    const UNITS_MS: &[(&str, f64)] = &[
        ("ns", 1e-6),
        ("us", 1e-3),
        ("µs", 1e-3),
        ("μs", 1e-3),
        ("ms", 1.0),
        ("s", 1_000.0),
        ("m", 60_000.0),
        ("h", 3_600_000.0),
    ];
    let mut rest = text.trim();
    if rest.is_empty() {
        return None;
    }
    let cap = MAX_PARSED_RETRY_DELAY_MS as f64;
    let mut total = 0.0_f64;
    while !rest.is_empty() {
        let num_len = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let value: f64 = rest[..num_len].parse().ok()?;
        rest = &rest[num_len..];
        let unit_len = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let factor = UNITS_MS.iter().find(|(u, _)| *u == &rest[..unit_len])?.1;
        rest = &rest[unit_len..];
        if !value.is_finite() {
            return None;
        }
        let part = (value * factor).min(cap);
        total = (total + part).min(cap);
    }
    total.is_finite().then(|| total.round().min(cap) as i64)
}

/// RFC3339 / HTTP-date instant → ms left from `now` (a past instant is `0`).
fn ms_until(at_ms: i64, now: i64) -> i64 {
    at_ms.saturating_sub(now).clamp(0, MAX_PARSED_RETRY_DELAY_MS)
}

/// HTTP `Retry-After`: delta-seconds or an HTTP-date.
fn retry_after_header_ms(headers: &http::HeaderMap, now: i64) -> Option<i64> {
    let raw = headers.get(http::header::RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<f64>() {
        if !secs.is_finite() || secs < 0.0 {
            return None;
        }
        let cap = MAX_PARSED_RETRY_DELAY_MS as f64;
        let ms = (secs.min(cap / 1000.0) * 1000.0).round().min(cap);
        return Some(ms as i64);
    }
    DateTime::parse_from_rfc2822(raw)
        .ok()
        .map(|dt| ms_until(dt.timestamp_millis(), now))
}

pub fn classify_agy_429(body: &[u8], headers: &http::HeaderMap) -> Agy429Classification {
    let now = now_ms();
    let mut root: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if let Value::Array(mut arr) = root {
        root = arr.drain(..).next().unwrap_or(Value::Null);
    }
    let details = root
        .get("error")
        .and_then(|e| e.get("details"))
        .and_then(|d| d.as_array());
    let mut reason: Option<String> = None;
    let mut retry_info_ms: Option<i64> = None;
    let mut reset_delay_ms: Option<i64> = None;
    let mut reset_stamp_ms: Option<i64> = None;
    for detail in details.into_iter().flatten() {
        let kind = detail.get("@type").and_then(|v| v.as_str()).unwrap_or("");
        if kind.ends_with("google.rpc.ErrorInfo") {
            if reason.is_none() {
                reason = detail
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
            }
            let meta = detail.get("metadata");
            let meta_str = |key: &str| meta.and_then(|m| m.get(key)).and_then(Value::as_str);
            reset_delay_ms = reset_delay_ms
                .or_else(|| meta_str("quotaResetDelay").and_then(parse_go_duration_ms));
            reset_stamp_ms = reset_stamp_ms.or_else(|| {
                meta_str("quotaResetTimeStamp")
                    .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
                    .map(|dt| dt.timestamp_millis())
                    // A reset already in the past says nothing about the wait: next source.
                    .filter(|&t| t > now)
                    .map(|t| ms_until(t, now))
            });
        }
        if retry_info_ms.is_none() && kind.ends_with("google.rpc.RetryInfo") {
            retry_info_ms = detail
                .get("retryDelay")
                .and_then(|v| v.as_str())
                .and_then(parse_go_duration_ms);
        }
    }
    let retry_delay_ms = retry_info_ms
        .or(reset_delay_ms)
        .or(reset_stamp_ms)
        .or_else(|| retry_after_header_ms(headers, now));
    let r = reason.as_deref().unwrap_or("");
    let capacity = r.starts_with(AGY_CAPACITY_429_REASON_PREFIX);
    let transient = !capacity
        && AGY_TRANSIENT_429_REASON_PREFIXES
            .iter()
            .any(|p| r.starts_with(p));
    Agy429Classification {
        capacity,
        transient,
        reason,
        retry_delay_ms,
    }
}

pub fn agy_exhausted_body(retry_after_seconds: u64) -> Value {
    json!({
        "error": {
            "code": 429,
            "message": format!("TeamAgy pool exhausted: no account can serve this model now. Retry in {retry_after_seconds}s."),
            "status": "RESOURCE_EXHAUSTED",
            "details": [{
                "@type": "type.googleapis.com/google.rpc.RetryInfo",
                "retryDelay": format!("{retry_after_seconds}s")
            }]
        }
    })
}

pub fn agy_auth_error_body(message: &str) -> Value {
    json!({
        "error": {
            "code": 401,
            "message": message,
            "status": "UNAUTHENTICATED"
        }
    })
}

/// Rewrite top-level string `project` when it differs from `project_id`; returns original bytes untouched if unchanged.
pub fn rewrite_agy_project(body: Vec<u8>, project_id: Option<&str>, fill: bool) -> Vec<u8> {
    let target = project_id.filter(|s| !s.is_empty());
    if (target.is_none() && !fill) || body.is_empty() {
        return body;
    }
    let Ok(mut val) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    let Some(obj) = val.as_object_mut() else {
        return body;
    };
    let current = obj.get("project");
    if fill
        && (current.is_none()
            || current == Some(&Value::Null)
            || current.and_then(|v| v.as_str()) == Some(""))
    {
        obj.insert(
            "project".to_string(),
            Value::String(target.unwrap_or(AGY_DEFAULT_PROJECT).to_string()),
        );
    } else if let Some(t) = target {
        if let Some(cur_str) = current.and_then(|v| v.as_str()) {
            if cur_str != t {
                obj.insert("project".to_string(), Value::String(t.to_string()));
            } else {
                return body;
            }
        } else {
            return body;
        }
    } else {
        return body;
    }
    serde_json::to_vec(&val).unwrap_or(body)
}

pub fn agy_affinity_key(url: &str, body: &[u8]) -> Option<String> {
    let pathname = url.split('?').next().unwrap_or("");
    let method = pathname.strip_prefix("/v1internal:")?;
    if !matches!(
        method,
        "writeTrajectoryAcls" | "streamGenerateContent" | "generateContent"
    ) {
        return None;
    }
    let val: Value = serde_json::from_slice(body).ok()?;
    if let Some(traj) = val
        .get("trajectoryId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return Some(format!("trajectory:{traj}"));
    }
    if let Some(req_id) = val.get("requestId").and_then(|v| v.as_str()) {
        let parts: Vec<&str> = req_id.split('/').collect();
        if parts.first() == Some(&"agent") && parts.len() >= 4 && !parts[3].is_empty() {
            return Some(format!("trajectory:{}", parts[3]));
        }
    }
    val.get("request")
        .and_then(|r| r.get("sessionId"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| format!("session:{s}"))
}

/// The `agy` binary: `TEAMAGY_AGY_BIN` → platform default install dirs → `PATH` → bare `agy`
/// (the shared rule in [`crate::cli_tools::resolve_external_cli_bin`]).
pub fn resolve_agy_bin() -> PathBuf {
    crate::cli_tools::resolve_pool_cli_bin(crate::config::PoolKind::Agy)
}

/// `agy run` env: the user's own (non-UTF-8 entries kept) with Cloud Code pointed at the proxy and
/// the pool selectors dropped so a pool CLI agy spawns is not pointed at the TeamAgy config.
pub fn build_agy_run_env(port: u16) -> HashMap<OsString, OsString> {
    child_env_os(
        &[("CLOUD_CODE_URL", format!("http://127.0.0.1:{port}"))],
        &["TEAMCLAUDE_PROVIDER", "TEAMCLAUDE_CONFIG"],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_glued_go_binary_strings_for_oauth_candidates() {
        let client_id = format!("{}-{}.{}", "1071006060591", "abc123def", "apps.googleusercontent.com");
        let secret_prefix = ["GOC", "SPX-"].concat();
        let expected_secret = format!("{secret_prefix}1234567890abcdefghij12345678");
        let mut fake_bin = Vec::new();
        fake_bin.extend_from_slice(b"junk");
        fake_bin.extend_from_slice(client_id.as_bytes());
        fake_bin.extend_from_slice(b"morejunk");
        // Glued 70-byte Go string: secret is first 35 bytes (prefix + 28 chars)
        fake_bin.extend_from_slice(format!("{expected_secret}NEXTGLUEDSTRING").as_bytes());
        let found = extract_agy_oauth_client(&fake_bin);
        assert_eq!(found.client_ids, vec![client_id]);
        assert_eq!(found.client_secrets, vec![expected_secret]);
    }

    /// The binary read + scan runs on the blocking pool (works even on a single-threaded runtime,
    /// whose only worker must never be held by the scan) and keeps its errors.
    #[tokio::test(flavor = "current_thread")]
    async fn binary_scan_runs_off_the_reactor_and_keeps_its_errors() {
        let cfg = TeamProxyConfig::create_default(crate::config::PoolKind::Agy);
        let dir = tempfile::tempdir().unwrap();

        let missing = dir.path().join("no-such-agy");
        let err = resolve_agy_oauth_client(&cfg, None, Some(&missing), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Could not read the agy binary"), "{err}");

        // A large binary with no OAuth strings: scanned off-thread, then the usual
        // "could not find" error (no candidates, so no token endpoint is ever contacted).
        let bin = dir.path().join("agy");
        fs::write(&bin, vec![b'x'; 8 * 1024 * 1024]).unwrap();
        let ticks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ticker = {
            let ticks = ticks.clone();
            tokio::spawn(async move {
                loop {
                    ticks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tokio::task::yield_now().await;
                }
            })
        };
        let err = resolve_agy_oauth_client(&cfg, None, Some(&bin), None)
            .await
            .unwrap_err()
            .to_string();
        ticker.abort();
        assert!(err.contains("Could not find the agy OAuth client"), "{err}");
        // While the scan was awaited the single runtime thread kept running other tasks.
        assert!(ticks.load(std::sync::atomic::Ordering::Relaxed) > 0);
    }

    #[test]
    fn agy_model_catalog_preserves_transiently_dropped_models_and_expires_after_ttl() {
        let mut cat = AgyModelCatalog::default();
        let ttl = 30 * 60 * 1000;
        let t0 = 1_700_000_000_000i64;

        let full = serde_json::to_vec(&json!({
            "models": {
                "gemini-4-neon-high": {
                    "displayName": "Gemini 4 Neon (High)",
                    "model": "MODEL_PLACEHOLDER_M532",
                    "quotaInfo": { "remainingFraction": 0.65 }
                },
                "gemini-3-flash": {
                    "displayName": "Gemini 3 Flash",
                    "model": "MODEL_PLACEHOLDER_M18",
                    "quotaInfo": { "remainingFraction": 0.80 }
                }
            },
            "defaultAgentModelId": "gemini-4-neon-high"
        }))
        .unwrap();

        // First observation: nothing missing, pass through untouched.
        assert!(cat.preserve_response(&full, t0, ttl).is_none());

        // Transient omission 6 minutes later: M532 dropped while flash has fresh quota.
        let partial = serde_json::to_vec(&json!({
            "models": {
                "gemini-3-flash": {
                    "displayName": "Gemini 3 Flash",
                    "model": "MODEL_PLACEHOLDER_M18",
                    "quotaInfo": { "remainingFraction": 0.55 }
                }
            }
        }))
        .unwrap();
        let (merged_bytes, restored) = cat
            .preserve_response(&partial, t0 + 6 * 60 * 1000, ttl)
            .expect("missing model should be restored");
        assert_eq!(restored, 1);
        let merged: Value = serde_json::from_slice(&merged_bytes).unwrap();
        assert_eq!(
            merged["models"]["gemini-4-neon-high"]["model"],
            "MODEL_PLACEHOLDER_M532"
        );
        assert_eq!(
            merged["models"]["gemini-3-flash"]["quotaInfo"]["remainingFraction"],
            0.55
        );

        // Once full response returns again, no rewrite needed.
        assert!(cat.preserve_response(&full, t0 + 12 * 60 * 1000, ttl).is_none());

        // After TTL passes without seeing M532, it expires naturally.
        assert!(cat
            .preserve_response(&partial, t0 + 12 * 60 * 1000 + ttl + 1, ttl)
            .is_none());

        // Malformed or error payloads pass through untouched.
        assert!(cat.preserve_response(b"not json", t0, ttl).is_none());
        assert!(cat
            .preserve_response(br#"{"error":{"code":429}}"#, t0, ttl)
            .is_none());
    }

    use crate::providers::test_support::{spawn_mock, MockResponse};

    #[test]
    fn quota_summary_empty_window_falls_back_to_the_bucket_id() {
        let payload = json!({
            "groups": [{
                "buckets": [
                    { "bucketId": "gemini-5h", "window": "", "remainingFraction": 0.25,
                      "resetTime": "2030-01-01T00:00:00Z" },
                    { "bucketId": "3p-weekly", "window": "", "remainingFraction": "0.5" }
                ]
            }]
        });
        let g = parse_agy_quota_summary(&payload);
        assert_eq!(g.gemini.five_hour.utilization, Some(0.75));
        assert!(g.gemini.five_hour.reset.is_some());
        assert_eq!(g.third_party.weekly.utilization, Some(0.5));
    }

    #[test]
    fn stored_login_base64_tolerates_whitespace_and_missing_padding() {
        let json_text = r#"{"token":{"access_token":"a","refresh_token":"r"}}"#;
        let b64 = STANDARD_FOR_TEST.encode(json_text);
        let unpadded = b64.trim_end_matches('=');
        let wrapped: String = unpadded
            .as_bytes()
            .chunks(10)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join("\n ");
        let v = parse_agy_stored_login(&format!("{KEYRING_PREFIX}{wrapped}\r\n")).unwrap();
        assert_eq!(v["token"]["refresh_token"], "r");
        let padded = parse_agy_stored_login(&format!("{KEYRING_PREFIX}{b64}")).unwrap();
        assert_eq!(padded, v);
    }

    const STANDARD_FOR_TEST: GeneralPurpose =
        GeneralPurpose::new(&alphabet::STANDARD, GeneralPurposeConfig::new());

    #[tokio::test]
    async fn refresh_trims_the_oauth_client_and_skips_non_positive_lifetimes() {
        let mock =
            spawn_mock(|_| MockResponse::json(200, r#"{"access_token":"new","expires_in":0}"#)).await;
        let before = now_ms();
        let t = refresh_agy_access_token("rt", Some(" cid \n"), Some("\tsecret "), Some(&mock.url("/token")))
            .await
            .unwrap();
        assert_eq!(t.access_token, "new");
        assert!(t.expires_at.unwrap() >= before + 3_600_000);
        let first = mock.requests.lock().unwrap()[0].clone();
        assert!(first.body.contains("client_id=cid&"), "{}", first.body);
        assert!(first.body.ends_with("client_secret=secret"), "{}", first.body);
        assert_eq!(
            first.header("content-type"),
            Some("application/x-www-form-urlencoded")
        );

        let blank = refresh_agy_access_token("rt", Some("  "), Some("s"), Some(&mock.url("/token")))
            .await
            .unwrap_err();
        assert!(blank.invalid_client);
    }

    #[test]
    fn quota_groups_survive_partial_snapshot_damage() {
        let g: AgyGroups = serde_json::from_value(json!({
            "gemini": { "fiveHour": null, "weekly": { "utilization": 0.5 } }
        }))
        .unwrap();
        assert_eq!(g.gemini.weekly.utilization, Some(0.5));
        assert!(g.gemini.five_hour.utilization.is_none());
        assert!(g.third_party.weekly.utilization.is_none());
        let null_group: AgyGroups = serde_json::from_value(json!({ "3p": null })).unwrap();
        assert!(null_group.gemini.blocked_until.is_none());
    }

    const FUTURE_RFC3339: &str = "2099-01-01T00:00:00Z";
    const PAST_RFC3339: &str = "2000-01-01T00:00:00Z";

    #[test]
    fn quota_summary_omitted_remaining_with_future_reset_is_fully_used() {
        // proto3 drops `remainingFraction: 0.0`; a live bucket with a future reset is exhausted.
        let payload = json!({ "groups": [{ "buckets": [
            { "bucketId": "gemini-5h", "resetTime": FUTURE_RFC3339 },
            { "bucketId": "3p-weekly", "window": "weekly", "remainingFraction": null,
              "resetTime": FUTURE_RFC3339 }
        ]}]});
        let g = parse_agy_quota_summary(&payload);
        assert_eq!(g.gemini.five_hour.utilization, Some(1.0));
        assert!(g.gemini.five_hour.reset.is_some());
        assert_eq!(g.third_party.weekly.utilization, Some(1.0));
        // Missing bucket stays unmeasured.
        assert!(g.gemini.weekly.utilization.is_none());
    }

    #[test]
    fn quota_summary_omitted_remaining_without_future_reset_stays_unmeasured() {
        let payload = json!({ "groups": [{ "buckets": [
            { "bucketId": "gemini-5h" },
            { "bucketId": "gemini-weekly", "resetTime": "not-a-time" },
            { "bucketId": "3p-5h", "resetTime": PAST_RFC3339 }
        ]}]});
        let g = parse_agy_quota_summary(&payload);
        assert!(g.gemini.five_hour.utilization.is_none());
        assert!(g.gemini.weekly.utilization.is_none());
        assert!(g.third_party.five_hour.utilization.is_none());
        assert!(g.third_party.five_hour.reset.is_some());
    }

    #[test]
    fn quota_summary_keeps_the_worst_bucket_per_group_window() {
        let payload = json!({ "groups": [
            { "buckets": [
                { "bucketId": "3p-5h", "remainingFraction": 0.1, "resetTime": "2099-01-02T00:00:00Z" },
                { "bucketId": "3p-weekly", "remainingFraction": 0.4 }
            ]},
            { "buckets": [
                { "bucketId": "3p-5h", "remainingFraction": 0.9, "resetTime": "2099-01-01T00:00:00Z" },
                { "bucketId": "3p-weekly", "resetTime": "not-a-time" }
            ]}
        ]});
        let g = parse_agy_quota_summary(&payload);
        let worst_5h = g.third_party.five_hour;
        assert!((worst_5h.utilization.unwrap() - 0.9).abs() < 1e-9);
        assert_eq!(
            worst_5h.reset,
            Some(DateTime::parse_from_rfc3339("2099-01-02T00:00:00Z").unwrap().timestamp_millis())
        );
        // An unmeasured (None) duplicate never erases a measured reading.
        assert!((g.third_party.weekly.utilization.unwrap() - 0.6).abs() < 1e-9);
    }

    #[test]
    fn quota_summary_accepts_5hour_and_7d_window_names() {
        let payload = json!({ "groups": [{ "buckets": [
            { "bucketId": "gemini-x", "window": "5hour", "remainingFraction": 0.75 },
            { "bucketId": "gemini-7d", "remainingFraction": 0.5 },
            { "bucketId": "3p-5hour", "remainingFraction": 0.25 },
            { "bucketId": "3p-y", "window": "7d", "remainingFraction": 1.0 }
        ]}]});
        let g = parse_agy_quota_summary(&payload);
        assert_eq!(g.gemini.five_hour.utilization, Some(0.25));
        assert_eq!(g.gemini.weekly.utilization, Some(0.5));
        assert_eq!(g.third_party.five_hour.utilization, Some(0.75));
        assert_eq!(g.third_party.weekly.utilization, Some(0.0));
    }

    fn rpc_429(details: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({ "error": { "code": 429, "details": details } })).unwrap()
    }

    fn error_info(reason: &str, metadata: Value) -> Value {
        json!({ "@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": reason,
                "metadata": metadata })
    }

    #[test]
    fn classify_429_reads_quota_reset_delay_go_durations() {
        let none = http::HeaderMap::new();
        for (delay, ms) in [("1h2m3.5s", 3_723_500), ("12s", 12_000), ("500ms", 500)] {
            let body = rpc_429(json!([error_info(
                "QUOTA_EXHAUSTED",
                json!({ "quotaResetDelay": delay })
            )]));
            assert_eq!(classify_agy_429(&body, &none).retry_delay_ms, Some(ms), "{delay}");
        }
        // RetryInfo wins over ErrorInfo metadata.
        let body = rpc_429(json!([
            error_info("QUOTA_EXHAUSTED", json!({ "quotaResetDelay": "1h" })),
            { "@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "2.5s" }
        ]));
        assert_eq!(classify_agy_429(&body, &none).retry_delay_ms, Some(2_500));
        // Negative / garbage delays and a reset already in the past are skipped, falling
        // through to the next source (here the Retry-After header; none at all → None).
        let body = rpc_429(json!([error_info(
            "QUOTA_EXHAUSTED",
            json!({ "quotaResetDelay": "-5s", "quotaResetTimeStamp": PAST_RFC3339 })
        )]));
        assert_eq!(classify_agy_429(&body, &none).retry_delay_ms, None);
        let mut secs = http::HeaderMap::new();
        secs.insert(http::header::RETRY_AFTER, http::HeaderValue::from_static("9"));
        assert_eq!(classify_agy_429(&body, &secs).retry_delay_ms, Some(9_000));
    }

    #[test]
    fn classify_429_reads_quota_reset_timestamp_then_retry_after_header() {
        let none = http::HeaderMap::new();
        let body = rpc_429(json!([error_info(
            "QUOTA_EXHAUSTED",
            json!({ "quotaResetTimeStamp": FUTURE_RFC3339 })
        )]));
        assert!(classify_agy_429(&body, &none).retry_delay_ms.unwrap() > 0);

        let mut secs = http::HeaderMap::new();
        secs.insert(http::header::RETRY_AFTER, http::HeaderValue::from_static("7"));
        let bare = rpc_429(json!([error_info("QUOTA_EXHAUSTED", json!({}))]));
        assert_eq!(classify_agy_429(&bare, &secs).retry_delay_ms, Some(7_000));
        // Body metadata outranks the header.
        let body = rpc_429(json!([error_info("X", json!({ "quotaResetDelay": "3s" }))]));
        assert_eq!(classify_agy_429(&body, &secs).retry_delay_ms, Some(3_000));

        let mut date = http::HeaderMap::new();
        date.insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_static("Thu, 01 Jan 2099 00:00:00 GMT"),
        );
        assert!(classify_agy_429(b"", &date).retry_delay_ms.unwrap() > 0);
        let mut past = http::HeaderMap::new();
        past.insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_static("Sat, 01 Jan 2000 00:00:00 GMT"),
        );
        assert_eq!(classify_agy_429(b"", &past).retry_delay_ms, Some(0));
        let mut bad = http::HeaderMap::new();
        bad.insert(http::header::RETRY_AFTER, http::HeaderValue::from_static("-3"));
        assert_eq!(classify_agy_429(b"", &bad).retry_delay_ms, None);
    }

    #[test]
    fn classify_agy_429_caps_huge_delays_without_i64_max_saturation() {
        let none = http::HeaderMap::new();
        let huge_go = rpc_429(json!([error_info(
            "QUOTA_EXHAUSTED",
            json!({ "quotaResetDelay": "99999999999999999h" })
        )]));
        let d_go = classify_agy_429(&huge_go, &none).retry_delay_ms.unwrap();
        assert!(d_go > 0 && d_go < i64::MAX / 2, "huge Go duration must be bounded: {d_go}");

        for raw in ["1e20", "1e308"] {
            let mut hdr = http::HeaderMap::new();
            hdr.insert(http::header::RETRY_AFTER, http::HeaderValue::from_static(raw));
            let d = classify_agy_429(b"", &hdr).retry_delay_ms.unwrap();
            assert!(d > 0 && d < i64::MAX / 2, "Retry-After {raw} must be bounded: {d}");
        }
    }

    #[test]
    fn classify_429_separates_transient_capacity_and_quota() {
        let none = http::HeaderMap::new();
        for reason in [
            "RATE_LIMIT_EXCEEDED",
            "USER_RATE_LIMIT_EXCEEDED",
            "SERVER_OVERLOADED",
            "CONCURRENT_REQUEST_LIMIT",
        ] {
            let c = classify_agy_429(&rpc_429(json!([error_info(reason, json!({}))])), &none);
            assert!(c.transient && !c.capacity, "{reason}");
        }
        let c = classify_agy_429(
            &rpc_429(json!([error_info("MODEL_CAPACITY_EXHAUSTED", json!({}))])),
            &none,
        );
        assert!(c.capacity && !c.transient);
        for reason in ["QUOTA_EXHAUSTED", "SOMETHING_NEW"] {
            let c = classify_agy_429(&rpc_429(json!([error_info(reason, json!({}))])), &none);
            assert!(!c.capacity && !c.transient, "{reason}");
        }
        let c = classify_agy_429(b"not json", &none);
        assert!(!c.capacity && !c.transient && c.reason.is_none());
    }

    #[test]
    fn model_group_normalizes_prefixes_and_o_series() {
        for m in [
            "claude-sonnet-4-5",
            " models/claude-opus-4 ",
            "anthropic/claude-3",
            "openai/gpt-oss-120b",
            "GPT-5",
            "chatgpt-4o-latest",
            "o1",
            "o3",
            "o4-mini",
            "openai/o3-pro",
        ] {
            assert_eq!(agy_model_group(Some(m)), Some("3p"), "{m}");
        }
        for m in ["gemini-3-pro", "models/gemini-2.5-flash", "google/gemini-3", "omni-x", "o3x"] {
            assert_eq!(agy_model_group(Some(m)), Some("gemini"), "{m}");
        }
        assert_eq!(agy_model_group(Some("   ")), None);
        assert_eq!(agy_model_group(None), None);
    }

    #[test]
    fn model_group_uses_catalog_hints_for_placeholders() {
        let key = "MODEL_PLACEHOLDER_W1TEST_A";
        assert_eq!(agy_model_group(Some(key)), Some("gemini"));
        let mut catalog = AgyModelCatalog::default();
        let body = serde_json::to_vec(&json!({ "models": {
            key: { "displayName": "Claude Sonnet 4.5" },
            "MODEL_PLACEHOLDER_W1TEST_B": { "label": "Gemini 3 Pro" },
            "MODEL_PLACEHOLDER_W1TEST_C": { "quotaInfo": {} }
        }}))
        .unwrap();
        // Hints are recorded even when the catalog TTL is disabled (early return).
        assert!(catalog.preserve_response(&body, 0, 0).is_none());
        assert_eq!(agy_model_group(Some(key)), Some("3p"));
        assert_eq!(agy_model_group(Some(&key.to_ascii_lowercase())), Some("3p"));
        assert_eq!(agy_model_group(Some("MODEL_PLACEHOLDER_W1TEST_B")), Some("gemini"));
        assert_eq!(agy_model_group(Some("MODEL_PLACEHOLDER_W1TEST_C")), Some("gemini"));

        // A remap to Gemini overwrites the stale 3P hint.
        let mut remap = serde_json::Map::new();
        remap.insert(key.to_string(), json!({ "model": "gemini-3-flash" }));
        record_agy_model_group_hints(&remap);
        assert_eq!(agy_model_group(Some(key)), Some("gemini"));
    }

    #[test]
    fn group_hint_map_is_bounded_to_the_freshest_response() {
        let mut map: HashMap<String, &'static str> = HashMap::new();
        map.insert("stale".into(), "3p");
        let fresh: Vec<(String, &'static str)> = (0..=AGY_MODEL_CATALOG_MAX_ENTRIES)
            .map(|i| (format!("k{i}"), "gemini"))
            .collect();
        merge_group_hints(&mut map, fresh);
        assert_eq!(map.len(), AGY_MODEL_CATALOG_MAX_ENTRIES);
        assert!(!map.contains_key("stale"));
    }
}
