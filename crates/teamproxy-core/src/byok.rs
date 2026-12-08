//! BYOK compatibility surface (with CSPRNG auto-key generation for users who don't
//! know how to craft a fixed API key, while keeping BYOK disabled by default).

use crate::config::{ByokConfig, TeamProxyConfig};
use http::HeaderMap;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub const CLAUDE_CODE_SYSTEM_MARKER: &str =
    "You are Claude Code, Anthropic's official CLI for Claude.";

pub const DEFAULT_BYOK_PREFIX: &str = "/byok";
pub const DEFAULT_MIN_USABLE_ACCOUNTS: usize = 2;
pub const DEFAULT_MAX_CONCURRENT: usize = 2;
pub const BYOK_RETRY_AFTER_SECONDS: u64 = 5;
pub const MIN_API_KEY_LENGTH: usize = 20;

const PLACEHOLDER_API_KEYS: &[&str] = &["byok-change-me-to-a-secret"];
const RESERVED_FIRST_SEGMENTS: &[&str] = &["v1", "teamclaude", "teamproxy"];
const BROWSER_HEADERS: &[&str] = &["origin", "referer", "cookie"];
const BROWSER_HEADER_PREFIXES: &[&str] = &["sec-fetch-", "sec-ch-", "x-forwarded-"];
pub const CLIENT_CREDENTIAL_PATHS: &[&str] = &[
    "/v1/code/",
    "/api/oauth/files/",
    "/api/oauth/file_upload",
    "/api/oauth/validate",
];

pub const PREFLIGHT_HEADERS: &[(&str, &str)] = &[
    ("access-control-allow-origin", "*"),
    ("access-control-allow-methods", "GET, POST, OPTIONS"),
    (
        "access-control-allow-headers",
        "authorization, content-type, x-api-key, anthropic-version, anthropic-beta, anthropic-dangerous-direct-browser-access",
    ),
    ("access-control-max-age", "86400"),
    ("content-length", "0"),
];

/// Generate a cryptographically strong fixed BYOK API key (`byok-` + 32 random bytes hex = 69 chars).
pub fn generate_byok_api_key() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    format!("byok-{}", hex::encode(bytes))
}

/// True if a BYOK API key is empty, a placeholder (`change-me`), or shorter than 20 chars.
pub fn is_weak_or_placeholder_key(key: &str) -> bool {
    let trimmed = key.trim();
    if trimmed.is_empty() || trimmed.len() < MIN_API_KEY_LENGTH {
        return true;
    }
    if PLACEHOLDER_API_KEYS.contains(&trimmed) {
        return true;
    }
    trimmed.to_ascii_lowercase().contains("change-me")
}

/// Result returned when enabling BYOK (reports whether a new fixed key was auto-generated).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ByokEnableResult {
    pub enabled: bool,
    pub generated: bool,
    pub api_key: String,
    pub prefix: String,
    pub base_url: String,
    pub allow_local_without_key: bool,
    pub min_usable_accounts: usize,
    pub max_concurrent: usize,
}

/// Enable BYOK on `config`. If `byok.apiKey` is absent, placeholder, or weak (< 20 chars),
/// automatically generates a strong CSPRNG fixed key (`byok-<64 hex>`).
/// Canonical unified BYOK Base URL displayed across GUI, CLI, and control APIs.
/// Always uses `<prefix>/v1` (e.g. `http://127.0.0.1:3456/byok/v1`); the proxy server
/// accepts both `<prefix>` and `<prefix>/v1` bidirectionally via `match_byok_surface`.
pub fn format_byok_base_url(port: u16, prefix: &str) -> String {
    let clean = prefix.trim_end_matches('/');
    if clean.ends_with("/v1") {
        format!("http://127.0.0.1:{port}{clean}")
    } else {
        format!("http://127.0.0.1:{port}{clean}/v1")
    }
}

pub fn enable_byok(config: &mut TeamProxyConfig) -> ByokEnableResult {
    let port = config.effective_port();
    let default_min_usable = if config.pool_kind() == crate::config::PoolKind::Gateway {
        1
    } else {
        DEFAULT_MIN_USABLE_ACCOUNTS
    };
    let byok = config.byok.get_or_insert_with(ByokConfig::default);
    let existing = byok.api_key.as_deref().unwrap_or("").trim();
    let (api_key, generated) = if is_weak_or_placeholder_key(existing) {
        let fresh = generate_byok_api_key();
        byok.api_key = Some(fresh.clone());
        (fresh, true)
    } else {
        (existing.to_string(), false)
    };
    let prefix = normalize_prefix(byok.prefix.as_deref()).unwrap_or_else(|| DEFAULT_BYOK_PREFIX.to_string());
    byok.prefix = Some(prefix.clone());
    byok.enabled = true;
    let allow_local = byok.allow_local_without_key.unwrap_or(false);
    byok.allow_local_without_key = Some(allow_local);
    let min_usable = byok.min_usable_accounts.unwrap_or(default_min_usable);
    byok.min_usable_accounts = Some(min_usable);
    let max_conc = byok
        .max_concurrent
        .unwrap_or(DEFAULT_MAX_CONCURRENT)
        .max(1);
    byok.max_concurrent = Some(max_conc);

    ByokEnableResult {
        enabled: true,
        generated,
        api_key,
        base_url: format_byok_base_url(port, &prefix),
        prefix,
        allow_local_without_key: allow_local,
        min_usable_accounts: min_usable,
        max_concurrent: max_conc,
    }
}

/// Rotate `byok.apiKey` to a freshly generated CSPRNG fixed key.
pub fn rotate_byok_key(config: &mut TeamProxyConfig) -> String {
    let fresh = generate_byok_api_key();
    let byok = config.byok.get_or_insert_with(ByokConfig::default);
    byok.api_key = Some(fresh.clone());
    fresh
}

/// Disable BYOK while preserving the stored `apiKey` so re-enabling does not break client apps.
pub fn disable_byok(config: &mut TeamProxyConfig) {
    let byok = config.byok.get_or_insert_with(ByokConfig::default);
    byok.enabled = false;
}

/// Normalized runtime BYOK configuration.
#[derive(Debug, Clone)]
pub struct NormalizedByokConfig {
    pub enabled: bool,
    pub error: Option<String>,
    pub prefix: String,
    pub api_key: String,
    pub allow_local_without_key: bool,
    pub min_usable_accounts: usize,
    pub max_concurrent: usize,
}

impl NormalizedByokConfig {
    fn disabled(error: Option<&str>) -> Self {
        Self {
            enabled: false,
            error: error.map(str::to_string),
            prefix: DEFAULT_BYOK_PREFIX.to_string(),
            api_key: String::new(),
            allow_local_without_key: false,
            min_usable_accounts: DEFAULT_MIN_USABLE_ACCOUNTS,
            max_concurrent: DEFAULT_MAX_CONCURRENT,
        }
    }
}

pub fn normalize_prefix(raw: Option<&str>) -> Option<String> {
    let Some(raw) = raw else {
        return Some(DEFAULT_BYOK_PREFIX.to_string());
    };
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let prefixed = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };
    let first_seg = prefixed.split('/').nth(1)?;
    if first_seg.is_empty() || RESERVED_FIRST_SEGMENTS.contains(&first_seg) {
        return None;
    }
    Some(prefixed)
}

pub fn normalize_byok_config(raw: Option<&ByokConfig>) -> NormalizedByokConfig {
    let Some(cfg) = raw else {
        return NormalizedByokConfig::disabled(None);
    };
    if !cfg.enabled {
        return NormalizedByokConfig::disabled(None);
    }
    let api_key = cfg.api_key.as_deref().unwrap_or("").trim();
    if api_key.is_empty() {
        return NormalizedByokConfig::disabled(Some(
            "byok.apiKey is required to enable the BYOK surface",
        ));
    }
    if PLACEHOLDER_API_KEYS.contains(&api_key)
        || api_key.to_ascii_lowercase().contains("change-me")
    {
        return NormalizedByokConfig::disabled(Some(
            "byok.apiKey is still a placeholder — set a unique secret or run `byok on`",
        ));
    }
    if api_key.len() < MIN_API_KEY_LENGTH {
        return NormalizedByokConfig::disabled(Some(
            "byok.apiKey must be at least 20 characters",
        ));
    }
    let Some(prefix) = normalize_prefix(cfg.prefix.as_deref()) else {
        return NormalizedByokConfig::disabled(Some(
            "byok.prefix must be a non-root path such as \"/byok\"",
        ));
    };
    NormalizedByokConfig {
        enabled: true,
        error: None,
        prefix,
        api_key: api_key.to_string(),
        allow_local_without_key: cfg.allow_local_without_key == Some(true),
        min_usable_accounts: cfg.min_usable_accounts.unwrap_or(DEFAULT_MIN_USABLE_ACCOUNTS),
        max_concurrent: cfg.max_concurrent.unwrap_or(DEFAULT_MAX_CONCURRENT).max(1),
    }
}

/// Constant-time comparison of two secret keys using SHA-256 digests + `subtle::ConstantTimeEq`.
pub fn constant_time_key_matches(given: Option<&str>, expected: &str) -> bool {
    let Some(given) = given else {
        return false;
    };
    if expected.is_empty() {
        return false;
    }
    let a = Sha256::digest(given.as_bytes());
    let b = Sha256::digest(expected.as_bytes());
    bool::from(a.ct_eq(&b))
}

fn percent_decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let h1 = (bytes[i + 1] as char).to_digit(16)?;
            let h2 = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((h1 << 4) | h2) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Fail closed on raw or percent-encoded `.` or `..` path segments.
pub fn has_unsafe_segments(path: &str) -> bool {
    if path.is_empty() {
        return true;
    }
    let Some(decoded) = percent_decode(path) else {
        return true;
    };
    let pathname = decoded.split(['?', '#']).next().unwrap_or("");
    pathname.split('/').any(|seg| seg == "." || seg == "..")
}

fn collapse_slashes(path: &str) -> String {
    let (pathname, query) = match path.find('?') {
        Some(idx) => (&path[..idx], Some(&path[idx..])),
        None => (path, None),
    };
    let mut collapsed = String::with_capacity(pathname.len());
    let mut prev_slash = false;
    for ch in pathname.chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
            }
            prev_slash = true;
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }
    if let Some(q) = query {
        collapsed.push_str(q);
    }
    collapsed
}

fn is_bare_ai_api_path(pathname: &str) -> bool {
    const BARE_EXACT_OR_SUBPATH: &[&str] = &[
        "/messages",
        "/chat/completions",
        "/completions",
        "/responses",
        "/models",
        "/embeddings",
        "/moderations",
        "/files",
        "/batches",
        "/realtime",
    ];
    const BARE_DIR_PREFIXES: &[&str] = &["/images/", "/audio/"];

    if BARE_DIR_PREFIXES.iter().any(|p| pathname.starts_with(p)) {
        return true;
    }
    BARE_EXACT_OR_SUBPATH.iter().any(|base| {
        pathname == *base
            || pathname
                .strip_prefix(base)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Match a request URL against the BYOK prefix (segment-exact) and return the canonical upstream path.
///
/// Bidirectionally normalizes `/v1` so both Anthropic SDKs (which append `/v1/messages` to a
/// unified `/byok/v1` base URL, producing `/byok/v1/v1/messages`) and OpenAI SDKs (which may be
/// pointed at `/byok` without `/v1`, producing `/byok/chat/completions`) work seamlessly while
/// never rewriting control-plane or unsafe paths.
pub fn match_byok_surface(url: &str, prefix: &str) -> Option<String> {
    if url.is_empty() || prefix.is_empty() || !url.starts_with(prefix) {
        return None;
    }
    let rest = &url[prefix.len()..];
    if !rest.is_empty() && !rest.starts_with('/') && !rest.starts_with('?') {
        return None;
    }
    if rest.is_empty() || rest == "/" {
        return Some("/".to_string());
    }
    let normalized = if rest.starts_with('?') {
        format!("/{rest}")
    } else {
        rest.to_string()
    };
    let collapsed = collapse_slashes(&normalized);
    if has_unsafe_segments(&collapsed) {
        return Some(collapsed);
    }

    let (pathname, query) = match collapsed.find('?') {
        Some(idx) => (&collapsed[..idx], &collapsed[idx..]),
        None => (collapsed.as_str(), ""),
    };

    // 1. Collapse duplicate `/v1/v1/...` (e.g. Anthropic SDK pointing at unified `.../byok/v1`).
    let mut path_str = pathname;
    while let Some(after) = path_str.strip_prefix("/v1/v1") {
        if after.is_empty() || after.starts_with('/') {
            path_str = &path_str[3..];
        } else {
            break;
        }
    }
    if path_str != pathname {
        return Some(format!("{path_str}{query}"));
    }

    // 2. Prepend `/v1` for known bare AI API paths when caller omitted `/v1` (e.g. `.../byok`).
    if is_bare_ai_api_path(pathname) {
        return Some(format!("/v1{pathname}{query}"));
    }

    Some(collapsed)
}

/// Enforce the BYOK allow-list: only `/v1/...` plain API paths, blocking control planes,
/// `/v1/oauth/token`, `CLIENT_CREDENTIAL_PATHS`, cursor OpenAI/lane paths, and dot segments.
pub fn is_allowed_byok_upstream_path(canonical_path: &str, is_cursor_mode: bool) -> bool {
    if has_unsafe_segments(canonical_path) {
        return false;
    }
    let pathname = canonical_path.split('?').next().unwrap_or("");
    if !pathname.starts_with("/v1/") {
        return false;
    }
    if pathname == "/v1/oauth/token" {
        return false;
    }
    if CLIENT_CREDENTIAL_PATHS.iter().any(|p| pathname.starts_with(p)) {
        return false;
    }
    if is_cursor_mode
        && (pathname == "/v1/models"
            || pathname == "/v1/chat/completions"
            || pathname.starts_with("/openai/v1")
            || pathname.starts_with("/teamcursor-lane"))
    {
        return false;
    }
    true
}

pub fn is_browser_header(name_lower: &str) -> bool {
    BROWSER_HEADERS.contains(&name_lower)
        || BROWSER_HEADER_PREFIXES
            .iter()
            .any(|p| name_lower.starts_with(p))
}

/// Remove browser-origin headers (`Origin`, `Referer`, `Cookie`, `Sec-Fetch-*`, `Sec-Ch-*`, `X-Forwarded-*`).
pub fn scrub_browser_headers(headers: &mut HeaderMap) -> Vec<String> {
    let to_remove: Vec<_> = headers
        .keys()
        .filter(|k| is_browser_header(k.as_str()))
        .cloned()
        .collect();
    let mut removed = Vec::with_capacity(to_remove.len());
    for key in to_remove {
        removed.push(key.as_str().to_string());
        headers.remove(&key);
    }
    removed
}

/// Check if a keyless BYOK `POST <prefix>/v1/messages` request qualifies for auto-injection
/// (used for `allowLocalWithoutKey` on loopback and for Tailscale-authenticated remote callers).
pub fn should_auto_fill_byok_key(
    method: &str,
    url: &str,
    headers: &HeaderMap,
    config: &NormalizedByokConfig,
) -> bool {
    if !config.enabled || method != "POST" {
        return false;
    }
    let Some(matched) = match_byok_surface(url, &config.prefix) else {
        return false;
    };
    let pathname = matched.split('?').next().unwrap_or("");
    if pathname != "/v1/messages" {
        return false;
    }
    if headers.contains_key("x-api-key") || headers.contains_key("authorization") {
        return false;
    }
    let ct = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("application/json")
    {
        return false;
    }
    if headers.keys().any(|k| is_browser_header(k.as_str())) {
        return false;
    }
    true
}

fn marker_present(system: &Value) -> bool {
    match system {
        Value::String(s) => s == CLAUDE_CODE_SYSTEM_MARKER,
        Value::Array(arr) => arr.iter().any(|block| {
            block
                .as_object()
                .and_then(|m| m.get("text"))
                .and_then(|t| t.as_str())
                == Some(CLAUDE_CODE_SYSTEM_MARKER)
        }),
        _ => false,
    }
}

fn with_marker(system: Option<&Value>) -> Option<Value> {
    match system {
        None | Some(Value::Null) => Some(Value::String(CLAUDE_CODE_SYSTEM_MARKER.to_string())),
        Some(Value::String(s)) => {
            if s.trim().is_empty() {
                Some(Value::String(CLAUDE_CODE_SYSTEM_MARKER.to_string()))
            } else {
                Some(json!([
                    { "type": "text", "text": CLAUDE_CODE_SYSTEM_MARKER },
                    { "type": "text", "text": s }
                ]))
            }
        }
        Some(Value::Array(arr)) => {
            let mut next = Vec::with_capacity(arr.len() + 1);
            next.push(json!({ "type": "text", "text": CLAUDE_CODE_SYSTEM_MARKER }));
            next.extend(arr.iter().cloned());
            Some(Value::Array(next))
        }
        Some(_) => None, // unknown shape — leave untouched
    }
}

#[derive(Debug, Clone)]
pub struct AppliedByokRequest {
    pub body: Vec<u8>,
    pub injected: bool,
    pub scrubbed: Vec<String>,
}

/// Strip browser-identifying headers on non-Anthropic BYOK pools without altering body bytes.
pub fn scrub_byok_headers_only(headers: &mut HeaderMap) -> Vec<String> {
    scrub_browser_headers(headers)
}

/// Normalize a BYOK request body and headers. Returns original body bytes untouched when
/// unparseable, non-object JSON, or when the Claude Code marker is already present.
pub fn apply_byok_request(headers: &mut HeaderMap, body: Vec<u8>) -> AppliedByokRequest {
    let scrubbed = scrub_browser_headers(headers);
    let Ok(mut val) = serde_json::from_slice::<Value>(&body) else {
        return AppliedByokRequest {
            body,
            injected: false,
            scrubbed,
        };
    };
    let Some(obj) = val.as_object_mut() else {
        return AppliedByokRequest {
            body,
            injected: false,
            scrubbed,
        };
    };
    if let Some(sys) = obj.get("system") {
        if marker_present(sys) {
            return AppliedByokRequest {
                body,
                injected: false,
                scrubbed,
            };
        }
    }
    let Some(next_system) = with_marker(obj.get("system")) else {
        return AppliedByokRequest {
            body,
            injected: false,
            scrubbed,
        };
    };
    obj.insert("system".to_string(), next_system);
    let rewritten = serde_json::to_vec(&val).unwrap_or(body);
    if let Ok(len_val) = rewritten.len().to_string().parse() {
        headers.insert(http::header::CONTENT_LENGTH, len_val);
    }
    AppliedByokRequest {
        body: rewritten,
        injected: true,
        scrubbed,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ByokAdmission {
    pub ok: bool,
    pub reason: Option<&'static str>,
    pub retry_after: u64,
}

/// BYOK admission gate: yields when pool headroom < `minUsableAccounts` or `byokInflight >= maxConcurrent`.
pub fn admit_byok(
    usable_count: usize,
    byok_inflight: usize,
    config: &NormalizedByokConfig,
) -> ByokAdmission {
    if usable_count < config.min_usable_accounts {
        return ByokAdmission {
            ok: false,
            reason: Some("headroom"),
            retry_after: BYOK_RETRY_AFTER_SECONDS,
        };
    }
    if byok_inflight >= config.max_concurrent {
        return ByokAdmission {
            ok: false,
            reason: Some("concurrency"),
            retry_after: BYOK_RETRY_AFTER_SECONDS,
        };
    }
    ByokAdmission {
        ok: true,
        reason: None,
        retry_after: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PoolKind;

    #[test]
    fn default_config_keeps_byok_disabled_and_enable_auto_generates_key() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        assert!(!normalize_byok_config(cfg.byok.as_ref()).enabled);

        let res = enable_byok(&mut cfg);
        assert!(res.enabled);
        assert!(res.generated);
        assert!(res.api_key.starts_with("byok-"));
        assert_eq!(res.api_key.len(), 69);
        assert!(normalize_byok_config(cfg.byok.as_ref()).enabled);

        // Disabling preserves key; re-enabling keeps the same key without regenerating.
        disable_byok(&mut cfg);
        assert!(!normalize_byok_config(cfg.byok.as_ref()).enabled);
        let res2 = enable_byok(&mut cfg);
        assert!(!res2.generated);
        assert_eq!(res2.api_key, res.api_key);

        // Rotating produces a fresh key.
        let rotated = rotate_byok_key(&mut cfg);
        assert_ne!(rotated, res.api_key);
        assert_eq!(rotated.len(), 69);
    }

    #[test]
    fn rejects_weak_or_placeholder_manual_keys() {
        let weak = ByokConfig {
            enabled: true,
            api_key: Some("short-key".to_string()),
            ..Default::default()
        };
        assert!(!normalize_byok_config(Some(&weak)).enabled);

        let placeholder = ByokConfig {
            enabled: true,
            api_key: Some("byok-change-me-to-a-secret".to_string()),
            ..Default::default()
        };
        assert!(!normalize_byok_config(Some(&placeholder)).enabled);
    }

    #[test]
    fn path_isolation_and_marker_injection() {
        assert_eq!(
            match_byok_surface("/byok/v1/messages", "/byok").as_deref(),
            Some("/v1/messages")
        );
        // Bidirectional `/v1` normalization for unified `/byok/v1` & bare `/byok` base URLs
        assert_eq!(
            match_byok_surface("/byok/v1/v1/messages", "/byok").as_deref(),
            Some("/v1/messages")
        );
        assert_eq!(
            match_byok_surface("/byok/v1/v1/messages?beta=true", "/byok").as_deref(),
            Some("/v1/messages?beta=true")
        );
        assert_eq!(
            match_byok_surface("/byok/messages", "/byok").as_deref(),
            Some("/v1/messages")
        );
        assert_eq!(
            match_byok_surface("/byok/chat/completions", "/byok").as_deref(),
            Some("/v1/chat/completions")
        );
        assert_eq!(
            match_byok_surface("/byok/responses", "/byok").as_deref(),
            Some("/v1/responses")
        );
        assert_eq!(
            match_byok_surface("/byok/models", "/byok").as_deref(),
            Some("/v1/models")
        );
        assert_eq!(
            format_byok_base_url(3456, "/byok"),
            "http://127.0.0.1:3456/byok/v1"
        );
        assert_eq!(
            format_byok_base_url(3457, "/byok/v1"),
            "http://127.0.0.1:3457/byok/v1"
        );
        assert_eq!(match_byok_surface("/byokish/v1/messages", "/byok"), None);
        assert_eq!(
            match_byok_surface("/byok//teamclaude/status", "/byok").as_deref(),
            Some("/teamclaude/status")
        );
        // Security invariants remain intact across duplicate/bare forms
        assert_eq!(
            match_byok_surface("/byok/v1/v1/oauth/token", "/byok").as_deref(),
            Some("/v1/oauth/token")
        );
        assert!(!is_allowed_byok_upstream_path("/v1/oauth/token", false));
        assert_eq!(
            match_byok_surface("/byok/oauth/token", "/byok").as_deref(),
            Some("/oauth/token")
        );
        assert!(!is_allowed_byok_upstream_path("/oauth/token", false));
        assert!(!is_allowed_byok_upstream_path("/teamclaude/status", false));
        assert!(!is_allowed_byok_upstream_path("/teamproxy/status", false));
        assert!(!is_allowed_byok_upstream_path("/v1/oauth/token", false));
        assert!(!is_allowed_byok_upstream_path("/v1/%2e%2e/teamclaude/status", false));
        assert!(is_allowed_byok_upstream_path("/v1/messages", false));

        let mut headers = HeaderMap::new();
        headers.insert("origin", "https://evil.example".parse().unwrap());
        headers.insert("sec-fetch-site", "cross-site".parse().unwrap());
        let body = br#"{"model":"claude-sonnet-4","system":"Be concise."}"#.to_vec();
        let applied = apply_byok_request(&mut headers, body);
        assert!(applied.injected);
        assert!(!headers.contains_key("origin"));
        assert!(!headers.contains_key("sec-fetch-site"));
        let parsed: Value = serde_json::from_slice(&applied.body).unwrap();
        assert_eq!(parsed["system"][0]["text"], CLAUDE_CODE_SYSTEM_MARKER);
        assert_eq!(parsed["system"][1]["text"], "Be concise.");
    }
}
