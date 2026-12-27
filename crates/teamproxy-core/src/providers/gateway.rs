//! Gateway pool provider (`PoolKind::Gateway`, `teamgateway`, port 3461) —
//! pools OpenRouter, OpenGateway.ai, and custom OpenAI/Anthropic-compatible gateway API keys.

use crate::byok::canonical_byok_pathname;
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

/// True if this gateway account is an OpenRouter account: its preset says so explicitly, or its
/// effective base URL (its `baseUrl`, else its preset's, else the pool `upstream`) is hosted on
/// `openrouter.ai` or a subdomain of it. The URL is judged on the parsed host only, so
/// `https://openrouter.ai.evil.example` or a path containing "openrouter.ai" is not OpenRouter,
/// while a preset-less account on the default OpenRouter pool upstream is.
pub fn is_openrouter_target(
    preset: Option<&str>,
    base_url: Option<&str>,
    pool_fallback: &str,
) -> bool {
    if preset.and_then(GatewayPreset::from_str_loose) == Some(GatewayPreset::OpenRouter) {
        return true;
    }
    let resolved = resolve_account_base_url(base_url, preset, pool_fallback);
    let Ok(url) = Url::parse(&resolved) else {
        return false;
    };
    url.host_str().is_some_and(|host| {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        host == "openrouter.ai" || host.ends_with(".openrouter.ai")
    })
}

/// Join a gateway account's `base_url` with an incoming request target (`path?query`).
///
/// Path and query are handled separately: the base's own query (e.g. `?key=…`) is kept and the
/// request's query appended after it, and the longest run of trailing base path segments that the
/// request path repeats at its start is not doubled (`/v1` + `/v1/…`, `/api/v1` + `/api/v1/…`,
/// `/api` + `/api/v1/…`). A relative target is treated as rooted.
///
/// Examples:
/// - `https://openrouter.ai/api` + `/v1/chat/completions` -> `https://openrouter.ai/api/v1/chat/completions`
/// - `https://openrouter.ai/api/v1` + `/v1/chat/completions` -> `https://openrouter.ai/api/v1/chat/completions`
/// - `https://openrouter.ai/api` + `/api/v1/models` -> `https://openrouter.ai/api/v1/models`
/// - `https://apis.opengateway.ai` + `/v1/messages?beta=true` -> `https://apis.opengateway.ai/v1/messages?beta=true`
/// - `https://gw.example/v1?tenant=a` + `/v1/messages?beta=true` -> `https://gw.example/v1/messages?tenant=a&beta=true`
pub fn join_gateway_upstream_url(base_url: &str, request_target: &str) -> Result<String> {
    let trimmed_base = base_url.trim();
    if trimmed_base.is_empty() {
        return Err(anyhow!("게이트웨이 Base URL이 비어 있습니다."));
    }
    let mut url = Url::parse(trimmed_base)
        .map_err(|e| anyhow!("유효하지 않은 게이트웨이 Base URL({trimmed_base}): {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(anyhow!(
            "게이트웨이 Base URL은 http:// 또는 https://로 시작해야 합니다."
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(anyhow!("게이트웨이 Base URL에 자격증명을 포함할 수 없습니다."));
    }

    check_gateway_request_target(request_target)?;
    let (req_path, req_query) = match request_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (request_target, None),
    };
    if gateway_path_escapes(url.path()) {
        return Err(anyhow!(
            "게이트웨이 경로에 `.`·`..` 세그먼트, `;` 파라미터, 인코딩된 `.`·`/`·`\\`·`%`(%2e·%2f·%5c·%25)를 쓸 수 없습니다."
        ));
    }
    let base_segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    let req_segments: Vec<&str> = req_path.split('/').filter(|s| !s.is_empty()).collect();
    let overlap = (1..=base_segments.len().min(req_segments.len()))
        .rev()
        .find(|&n| base_segments[base_segments.len() - n..] == req_segments[..n])
        .unwrap_or(0);
    let mut path = String::new();
    for seg in base_segments.iter().chain(req_segments[overlap..].iter()) {
        path.push('/');
        path.push_str(seg);
    }
    if req_path.ends_with('/') && req_segments.len() > overlap {
        path.push('/');
    }
    if path.is_empty() {
        path.push('/');
    }
    url.set_path(&path);

    let query: Vec<&str> = [url.query(), req_query]
        .into_iter()
        .flatten()
        .filter(|q| !q.is_empty())
        .collect();
    let joined_query = query.join("&");
    url.set_query((!joined_query.is_empty()).then_some(joined_query.as_str()));
    url.set_fragment(None);

    let mut out = url.to_string();
    // A bare origin serializes with a trailing `/` (`https://host/`); keep the old shape for it.
    if path == "/" && url.query().is_none() && !req_path.ends_with('/') {
        out.pop();
    }
    Ok(out)
}

/// The client-supplied half of [`join_gateway_upstream_url`]: refuse a request target with control
/// characters or a path that could climb out of the base path. A failure here is the caller's
/// fault (answer 400), unlike a broken Base URL.
pub fn check_gateway_request_target(request_target: &str) -> Result<()> {
    // `join_gateway_upstream_url` runs this same check, so the server's early 400 and the join can
    // never disagree about which targets are refused.
    if request_target.chars().any(char::is_control) {
        return Err(anyhow!("게이트웨이 요청 경로에 제어 문자를 쓸 수 없습니다."));
    }
    if request_target.contains('#') {
        return Err(anyhow!("게이트웨이 요청 경로에 `#` 프래그먼트를 쓸 수 없습니다."));
    }
    let req_path = request_target.split_once('?').map_or(request_target, |(p, _)| p);
    if gateway_path_escapes(req_path) {
        return Err(anyhow!(
            "게이트웨이 경로에 `.`·`..` 세그먼트, `;` 파라미터, 인코딩된 `.`·`/`·`\\`·`%`(%2e·%2f·%5c·%25)를 쓸 수 없습니다."
        ));
    }
    Ok(())
}

/// A path that could climb out of the gateway base path once joined or re-decoded upstream: a
/// `.`/`..` segment, a raw `\` or `;` matrix parameter, or a percent-encoded `.`, `/`, `\`, `;`,
/// or `%` (double encoding such as `%252e`, `%252f`, `%255c`, any letter case).
fn gateway_path_escapes(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    path.contains('\\')
        || path.contains(';')
        || ["%2e", "%2f", "%5c", "%25", "%3b"]
            .iter()
            .any(|enc| lower.contains(enc))
        || path.split('/').any(|seg| seg == "." || seg == "..")
}

/// The `routePrefixes` of an account that count, in the form paths are compared in
/// ([`canonical_byok_pathname`]). One that names no segment (blank, `/`) would take every request
/// of the pool and is left out.
pub fn effective_route_prefixes(raw: Option<&[String]>) -> Vec<String> {
    raw.unwrap_or_default()
        .iter()
        .filter_map(|p| canonical_byok_pathname(p.trim()))
        .filter(|p| p != "/")
        .collect()
}

/// A route prefix typed by the user, as it is stored, or why it cannot be one.
pub fn check_route_prefix(raw: &str) -> Result<String> {
    let prefix = raw.trim();
    if !prefix.starts_with('/') {
        return Err(anyhow!("경로 접두는 `/`로 시작해야 합니다({prefix:?}, 예: /v1/videos)."));
    }
    if prefix.contains('?') {
        return Err(anyhow!("경로 접두에 `?` 질의를 쓸 수 없습니다({prefix:?})."));
    }
    check_gateway_request_target(prefix)?;
    effective_route_prefixes(Some(&[prefix.to_string()]))
        .pop()
        .ok_or_else(|| anyhow!("경로 접두에 경로 이름이 없습니다({prefix:?}, 예: /v1/videos)."))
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

    // `usage` is the key's lifetime spend, while a key with `limit_reset` (daily/weekly/monthly)
    // gets its limit back each period: `limit_remaining` is the only figure for the current
    // period, so it wins; `usage / limit` is the fallback for a key that reports no remainder.
    let utilization = match limit {
        Some(lim) if lim > 0.0 => limit_remaining
            .map(|rem| (1.0 - (rem / lim)).clamp(0.0, 1.0))
            .or_else(|| usage.map(|u| (u / lim).clamp(0.0, 1.0))),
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
            crate::config::redact_log_line(&text.chars().take(160).collect::<String>())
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
    fn joins_keep_base_query_and_drop_overlapping_api_segments() {
        assert_eq!(
            join_gateway_upstream_url("https://gw.example/v1?tenant=a", "/v1/messages?beta=true").unwrap(),
            "https://gw.example/v1/messages?tenant=a&beta=true"
        );
        assert_eq!(
            join_gateway_upstream_url("https://openrouter.ai/api", "/api/v1/models").unwrap(),
            "https://openrouter.ai/api/v1/models"
        );
        assert_eq!(
            join_gateway_upstream_url("https://openrouter.ai/api/v1", "/api/v1/key").unwrap(),
            "https://openrouter.ai/api/v1/key"
        );
        // A relative target keeps its query instead of being glued on verbatim.
        assert_eq!(
            join_gateway_upstream_url("https://gw.example/base", "v1/models?x=1").unwrap(),
            "https://gw.example/base/v1/models?x=1"
        );
        assert_eq!(
            join_gateway_upstream_url("https://gw.example", "").unwrap(),
            "https://gw.example"
        );
        assert!(join_gateway_upstream_url("https://u:p@gw.example", "/v1").is_err());
    }

    #[test]
    fn gateway_join_refuses_dot_segments_encoded_separators_and_control_chars() {
        let base = "https://openrouter.ai/api";
        for target in [
            "/v1/../admin",
            "/v1/./models",
            "..",
            "../v1/models",
            "/v1/%2e%2e/admin",
            "/v1/%2E%2E/admin",
            "/v1/%2e/models",
            "/v1/a%2eb",
            "/v1/models%2fkeys",
            "/v1/models%2Fkeys",
            "/v1/models%5ckeys",
            "/v1/models%5Ckeys",
            "/v1\\..\\admin",
            "/v1/models\r\nX-Injected: 1",
            "/v1/models\0",
            "/v1/models?x=\n1",
            "/v1/mo\tdels",
        ] {
            assert!(join_gateway_upstream_url(base, target).is_err(), "{target:?}");
        }
        // The URL parser already resolves dot segments (raw or `%2e`) in the configured base, but
        // an encoded separator survives parsing there and is refused too.
        assert_eq!(
            join_gateway_upstream_url("https://gw.example/v1/x/%2e%2e", "/v1/models").unwrap(),
            "https://gw.example/v1/models"
        );
        assert!(join_gateway_upstream_url("https://gw.example/v1%2fadmin", "/v1/models").is_err());
        assert!(join_gateway_upstream_url("https://gw.example/v1%5Cadmin", "/v1/models").is_err());
        // Dots inside a segment and encoded bytes in the query stay legal.
        assert_eq!(
            join_gateway_upstream_url(base, "/v1/models/gpt-4.1?q=a%2fb%2e").unwrap(),
            "https://openrouter.ai/api/v1/models/gpt-4.1?q=a%2fb%2e"
        );
        assert_eq!(
            join_gateway_upstream_url(base, "/v1/files/.well").unwrap(),
            "https://openrouter.ai/api/v1/files/.well"
        );
    }

    #[test]
    fn route_prefixes_are_checked_when_typed_and_normalized_when_read() {
        for (typed, stored) in
            [("/v1/videos", "/v1/videos"), (" /v1//videos/ ", "/v1/videos"), ("/v1/%76ideos", "/v1/videos")]
        {
            assert_eq!(check_route_prefix(typed).unwrap(), stored, "{typed:?}");
        }
        for refused in
            ["", " ", "/", "//", "v1/videos", "https://x/v1", "/v1/../videos", "/v1/%2e%2e", "/v1;a", "/v1#a", "/v1?a=b", "/v1\n"]
        {
            // A trailing newline is trimmed away; inside the path it is refused.
            let typed = refused.replace('\n', "\n/videos");
            assert!(check_route_prefix(&typed).is_err(), "{typed:?}");
        }
        let raw = ["/v1/videos/", "", " / ", "v1/images", "/a/../b"].map(str::to_string);
        assert_eq!(effective_route_prefixes(Some(&raw)), ["/v1/videos", "/v1/images"]);
        assert!(effective_route_prefixes(None).is_empty());
    }

    #[test]
    fn gateway_join_refuses_double_encoding_matrix_params_and_fragments() {
        let base = "https://openrouter.ai/api";
        for target in [
            "/v1/%252e%252e/admin",
            "/v1/%252E%252E/admin",
            "/v1/%252fadmin",
            "/v1/%255cadmin",
            "/v1/..;foo/admin",
            "/v1/models;v=1",
            "/v1/models#frag",
            "/v1/models?a=1#frag",
        ] {
            assert!(
                check_gateway_request_target(target).is_err(),
                "check_gateway_request_target must refuse {target:?}"
            );
            assert!(
                join_gateway_upstream_url(base, target).is_err(),
                "join_gateway_upstream_url must refuse {target:?}"
            );
        }
        // Double-encoded escape or matrix param in the configured base URL path is also refused.
        assert!(join_gateway_upstream_url("https://gw.example/v1/%252fadmin", "/v1/models").is_err());
        assert!(join_gateway_upstream_url("https://gw.example/v1;x=1", "/v1/models").is_err());
        // Query string may still contain `;` or `%25` (only pathname and raw `#` are restricted).
        assert_eq!(
            join_gateway_upstream_url(base, "/v1/models?q=a;b&pct=%2520").unwrap(),
            "https://openrouter.ai/api/v1/models?q=a;b&pct=%2520"
        );
    }

    #[test]
    fn openrouter_is_recognized_by_preset_or_exact_host() {
        let pool = OPENROUTER_DEFAULT_BASE_URL;
        // A preset-less account on the default (OpenRouter) pool upstream.
        assert!(is_openrouter_target(None, None, pool));
        assert!(is_openrouter_target(None, Some("https://eu.openrouter.ai/api"), "https://x"));
        assert!(is_openrouter_target(Some("openrouter"), Some("http://127.0.0.1:1/api/v1"), pool));
        // Substring look-alikes are not OpenRouter.
        assert!(!is_openrouter_target(None, Some("https://openrouter.ai.evil.example/api"), pool));
        assert!(!is_openrouter_target(None, Some("https://proxy.example/openrouter.ai/api"), pool));
        assert!(!is_openrouter_target(Some("opengateway"), None, pool));
        assert!(!is_openrouter_target(None, None, "https://apis.opengateway.ai"));
    }

    #[test]
    fn key_quota_prefers_the_period_remainder_over_lifetime_usage() {
        // A daily-reset key: lifetime usage exceeds the limit, but today 40 of 50 remain.
        let info = parse_openrouter_key_response(&json!({
            "data": { "usage": 120.0, "limit": 50.0, "limit_remaining": 40.0, "limit_reset": "daily" }
        }))
        .unwrap();
        assert!((info.utilization.unwrap() - 0.2).abs() < 1e-9, "{info:?}");
        let no_remaining = parse_openrouter_key_response(&json!({
            "data": { "usage": 10.0, "limit": 40.0 }
        }))
        .unwrap();
        assert_eq!(no_remaining.utilization, Some(0.25));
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
