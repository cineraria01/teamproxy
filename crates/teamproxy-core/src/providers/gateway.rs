//! Gateway pool provider (`PoolKind::Gateway`, `teamgateway`, port 3461) —
//! pools OpenRouter, OpenGateway.ai, and custom OpenAI/Anthropic-compatible gateway API keys.

use crate::config::AccountConfig;
use crate::tls::build_http_client;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::time::Duration;
use url::Url;

pub const OPENROUTER_DEFAULT_BASE_URL: &str = "https://openrouter.ai/api";
pub const OPENGATEWAY_DEFAULT_BASE_URL: &str = "https://apis.opengateway.ai";
pub const DEFAULT_OPENROUTER_REFERER: &str = "https://teamproxy.suyalabs.com";
pub const DEFAULT_OPENROUTER_TITLE: &str = "TeamProxy";

/// Built-in gateway provider presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GatewayPreset {
    OpenRouter,
    OpenGateway,
    Custom,
}

impl GatewayPreset {
    pub const ALL: [GatewayPreset; 3] = [
        GatewayPreset::OpenRouter,
        GatewayPreset::OpenGateway,
        GatewayPreset::Custom,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::OpenRouter => "openrouter",
            Self::OpenGateway => "opengateway",
            Self::Custom => "custom",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::OpenRouter => "OpenRouter",
            Self::OpenGateway => "OpenGateway.ai",
            Self::Custom => "직접 입력(Custom)",
        }
    }

    pub fn short_badge(self) -> &'static str {
        match self {
            Self::OpenRouter => "OpenRouter",
            Self::OpenGateway => "OpenGateway.ai",
            Self::Custom => "Custom",
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::OpenRouter => OPENROUTER_DEFAULT_BASE_URL,
            Self::OpenGateway => OPENGATEWAY_DEFAULT_BASE_URL,
            Self::Custom => "",
        }
    }

    pub fn supports_key_quota(self) -> bool {
        matches!(self, Self::OpenRouter)
    }

    pub fn from_str_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "openrouter" | "or" | "open-router" => Some(Self::OpenRouter),
            "opengateway" | "opengateway.ai" | "og" | "open-gateway" => Some(Self::OpenGateway),
            "custom" | "direct" | "other" => Some(Self::Custom),
            _ => None,
        }
    }
}

/// Credit & usage snapshot returned by OpenRouter `GET /api/v1/key`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GatewayCreditInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_remaining: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_free_tier: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Computed ratio in `0.0..=1.0` when `limit > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utilization: Option<f64>,
}

/// Normalize a gateway account's configured `baseUrl` or fall back to its preset/pool default.
pub fn resolve_account_base_url(
    base_url: Option<&str>,
    preset: Option<&str>,
    pool_fallback: &str,
) -> String {
    if let Some(raw) = base_url.map(str::trim).filter(|s| !s.is_empty()) {
        return raw.trim_end_matches('/').to_string();
    }
    if let Some(p) = preset.and_then(GatewayPreset::from_str_loose) {
        let def = p.default_base_url();
        if !def.is_empty() {
            return def.to_string();
        }
    }
    pool_fallback.trim_end_matches('/').to_string()
}

pub fn account_effective_base_url(acct: &AccountConfig, pool_fallback: &str) -> String {
    resolve_account_base_url(
        acct.base_url.as_deref(),
        acct.gateway_preset.as_deref(),
        pool_fallback,
    )
}

/// True if this gateway account targets OpenRouter (either by preset or hostname).
pub fn is_openrouter_target(preset: Option<&str>, base_url: Option<&str>) -> bool {
    if preset
        .and_then(GatewayPreset::from_str_loose)
        .is_some_and(|p| p == GatewayPreset::OpenRouter)
    {
        return true;
    }
    base_url.is_some_and(|u| u.to_ascii_lowercase().contains("openrouter.ai"))
}

/// Join a gateway account's `base_url` with an incoming request `path_and_query`
/// without ever producing `/v1/v1` duplication.
///
/// Examples:
/// - `https://openrouter.ai/api` + `/v1/chat/completions` -> `https://openrouter.ai/api/v1/chat/completions`
/// - `https://openrouter.ai/api/v1` + `/v1/chat/completions` -> `https://openrouter.ai/api/v1/chat/completions`
/// - `https://apis.opengateway.ai` + `/v1/messages?beta=true` -> `https://apis.opengateway.ai/v1/messages?beta=true`
/// - `https://apis.opengateway.ai/v1` + `/v1/messages` -> `https://apis.opengateway.ai/v1/messages`
pub fn join_gateway_upstream_url(base_url: &str, request_target: &str) -> Result<String> {
    let trimmed_base = base_url.trim().trim_end_matches('/');
    if trimmed_base.is_empty() {
        return Err(anyhow!("게이트웨이 Base URL이 비어 있습니다."));
    }
    let parsed_base = Url::parse(trimmed_base)
        .map_err(|e| anyhow!("유효하지 않은 게이트웨이 Base URL({trimmed_base}): {e}"))?;
    if !matches!(parsed_base.scheme(), "http" | "https") {
        return Err(anyhow!(
            "게이트웨이 Base URL은 http:// 또는 https://로 시작해야 합니다."
        ));
    }
    if !parsed_base.username().is_empty() || parsed_base.password().is_some() {
        return Err(anyhow!("게이트웨이 Base URL에 자격증명을 포함할 수 없습니다."));
    }

    let (raw_path, query) = match request_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (request_target, None),
    };
    let clean_path = if raw_path.starts_with('/') {
        raw_path
    } else {
        // Guard against unusual relative targets
        return Ok(format!("{trimmed_base}/{raw_path}"));
    };

    let base_path = parsed_base.path().trim_end_matches('/');
    let rel_path = if base_path.ends_with("/v1")
        && (clean_path == "/v1" || clean_path.starts_with("/v1/"))
    {
        clean_path.strip_prefix("/v1").unwrap_or(clean_path)
    } else if base_path.ends_with("/api/v1")
        && (clean_path == "/api/v1" || clean_path.starts_with("/api/v1/"))
    {
        clean_path.strip_prefix("/api/v1").unwrap_or(clean_path)
    } else {
        clean_path
    };

    let mut combined = format!("{trimmed_base}{rel_path}");
    if let Some(q) = query {
        if !q.is_empty() {
            combined.push('?');
            combined.push_str(q);
        }
    }
    Ok(combined)
}

/// Build the OpenRouter `/v1/key` URL honoring a test override hook (`openrouterKeyUrl`).
pub fn openrouter_key_info_url(base_url: &str, override_url: Option<&str>) -> Result<String> {
    if let Some(ov) = override_url.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(ov.to_string());
    }
    join_gateway_upstream_url(base_url, "/v1/key")
}

/// Parse OpenRouter's `GET /api/v1/key` JSON payload (`{ data: { usage, limit, limit_remaining, ... } }`).
pub fn parse_openrouter_key_response(val: &Value) -> Option<GatewayCreditInfo> {
    let data = val.get("data").unwrap_or(val);
    if !data.is_object() {
        return None;
    }
    let usage = data.get("usage").and_then(|v| v.as_f64());
    let limit = data.get("limit").and_then(|v| v.as_f64());
    let limit_remaining = data.get("limit_remaining").and_then(|v| v.as_f64());
    let is_free_tier = data.get("is_free_tier").and_then(|v| v.as_bool());
    let label = data
        .get("label")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    if usage.is_none() && limit.is_none() && limit_remaining.is_none() && label.is_none() {
        return None;
    }

    let utilization = match limit {
        Some(lim) if lim > 0.0 => {
            if let Some(u) = usage {
                Some((u / lim).clamp(0.0, 1.0))
            } else {
                limit_remaining.map(|rem| (1.0 - (rem / lim)).clamp(0.0, 1.0))
            }
        }
        _ => None,
    };

    Some(GatewayCreditInfo {
        usage,
        limit,
        limit_remaining,
        is_free_tier,
        label,
        utilization,
    })
}

/// Fetch OpenRouter key usage/credit quota from `GET {base}/v1/key` (or test hook override).
pub async fn fetch_openrouter_key_quota(
    api_key: &str,
    base_url: &str,
    override_url: Option<&str>,
) -> Result<GatewayCreditInfo> {
    let url = openrouter_key_info_url(base_url, override_url)?;
    let client = build_http_client(Some(Duration::from_secs(15)), false)?;
    let resp = client
        .get(&url)
        .header("authorization", format!("Bearer {api_key}"))
        .header("accept", "application/json")
        .send()
        .await?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(anyhow!(
            "OpenRouter /v1/key failed (HTTP {status}): {}",
            text.chars().take(160).collect::<String>()
        ));
    }
    let val: Value = serde_json::from_str(&text)?;
    parse_openrouter_key_response(&val)
        .ok_or_else(|| anyhow!("OpenRouter /v1/key response missing data fields"))
}

/// Build environment variables for `teamgateway env` and `teamgateway run`
/// covering both OpenAI-compatible and Anthropic-compatible clients.
pub fn build_gateway_run_env(
    port: u16,
    proxy_key: Option<&str>,
    default_model: Option<&str>,
) -> HashMap<String, String> {
    let key = proxy_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("teamgateway-local")
        .to_string();
    let mut env = HashMap::new();
    env.insert(
        "OPENAI_BASE_URL".to_string(),
        format!("http://127.0.0.1:{port}/v1"),
    );
    env.insert("OPENAI_API_KEY".to_string(), key.clone());
    env.insert(
        "ANTHROPIC_BASE_URL".to_string(),
        format!("http://127.0.0.1:{port}"),
    );
    env.insert("ANTHROPIC_AUTH_TOKEN".to_string(), key);
    if let Some(m) = default_model.map(str::trim).filter(|s| !s.is_empty()) {
        env.insert("TEAMGATEWAY_DEFAULT_MODEL".to_string(), m.to_string());
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn joins_gateway_urls_without_v1_duplication() {
        assert_eq!(
            join_gateway_upstream_url("https://openrouter.ai/api", "/v1/chat/completions").unwrap(),
            "https://openrouter.ai/api/v1/chat/completions"
        );
        assert_eq!(
            join_gateway_upstream_url("https://openrouter.ai/api/v1", "/v1/chat/completions").unwrap(),
            "https://openrouter.ai/api/v1/chat/completions"
        );
        assert_eq!(
            join_gateway_upstream_url("https://openrouter.ai/api/v1/", "/v1/messages?beta=true")
                .unwrap(),
            "https://openrouter.ai/api/v1/messages?beta=true"
        );
        assert_eq!(
            join_gateway_upstream_url("https://apis.opengateway.ai", "/v1/messages").unwrap(),
            "https://apis.opengateway.ai/v1/messages"
        );
        assert_eq!(
            join_gateway_upstream_url("https://apis.opengateway.ai/v1", "/v1/models").unwrap(),
            "https://apis.opengateway.ai/v1/models"
        );
        assert_eq!(
            join_gateway_upstream_url("http://127.0.0.1:11434/v1", "/v1/chat/completions").unwrap(),
            "http://127.0.0.1:11434/v1/chat/completions"
        );
    }

    #[test]
    fn parses_openrouter_key_credit_usage_and_remaining() {
        let payload = json!({
            "data": {
                "label": "sk-or-v1-abc",
                "usage": 12.5,
                "limit": 50.0,
                "limit_remaining": 37.5,
                "is_free_tier": false
            }
        });
        let info = parse_openrouter_key_response(&payload).unwrap();
        assert_eq!(info.usage, Some(12.5));
        assert_eq!(info.limit, Some(50.0));
        assert_eq!(info.limit_remaining, Some(37.5));
        assert_eq!(info.utilization, Some(0.25));
        assert_eq!(info.is_free_tier, Some(false));
    }

    #[test]
    fn builds_gateway_env_for_openai_and_anthropic_clients() {
        let env = build_gateway_run_env(3461, Some("tc-secret"), Some("anthropic/claude-sonnet-4"));
        assert_eq!(env["OPENAI_BASE_URL"], "http://127.0.0.1:3461/v1");
        assert_eq!(env["ANTHROPIC_BASE_URL"], "http://127.0.0.1:3461");
        assert_eq!(env["OPENAI_API_KEY"], "tc-secret");
        assert_eq!(env["ANTHROPIC_AUTH_TOKEN"], "tc-secret");
        assert_eq!(env["TEAMGATEWAY_DEFAULT_MODEL"], "anthropic/claude-sonnet-4");
    }
}
