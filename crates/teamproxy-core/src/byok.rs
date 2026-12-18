//! Unified BYOK compatibility surface with shared master API key (`~/.config/teamproxy-byok.json`),
//! optional HTTP Basic Auth (PBKDF2-HMAC-SHA256), and per-pool overrides.

use crate::config::{acquire_config_lock, parse_json_text, ByokConfig, PoolKind, TeamProxyConfig};
use anyhow::{anyhow, Result};
use base64::Engine;
use http::HeaderMap;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;
use subtle::ConstantTimeEq;

pub const CLAUDE_CODE_SYSTEM_MARKER: &str =
    "You are Claude Code, Anthropic's official CLI for Claude.";

pub const DEFAULT_BYOK_PREFIX: &str = "/byok";
pub const DEFAULT_MIN_USABLE_ACCOUNTS: usize = 1;
pub const DEFAULT_MAX_CONCURRENT: usize = 2;
pub const BYOK_RETRY_AFTER_SECONDS: u64 = 5;
pub const MIN_API_KEY_LENGTH: usize = 20;
pub const SHARED_BYOK_FILENAME: &str = "teamproxy-byok.json";
pub const SHARED_BYOK_ENV_VAR: &str = "TEAMPROXY_BYOK_CONFIG";
pub const PBKDF2_ITERATIONS: u32 = 100_000;
/// Shown by the CLI and GUI when a remote `byok/enable`·`byok/rotate` answer leaves the plaintext
/// key out (a remote host never sends it back).
pub const REMOTE_BYOK_KEY_HIDDEN_NOTICE: &str =
    "새 BYOK 키는 보안상 원격으로 표시되지 않습니다. 서버 호스트에서 'byok status'로 확인하세요.";

/// The new key a `byok/enable`·`byok/rotate` answer carries; `None` when it was withheld
/// (missing or blank) — the one rule the CLI and GUI use to show [`REMOTE_BYOK_KEY_HIDDEN_NOTICE`].
pub fn remote_byok_new_key(data: &Value) -> Option<&str> {
    data.get("apiKey")
        .and_then(Value::as_str)
        .filter(|k| !k.trim().is_empty())
}

/// Stored hashes below this work factor are rejected as invalid (never verified).
pub const PBKDF2_MIN_ITERATIONS: u32 = 100_000;
/// Upper bound on a stored hash's work factor, so a tampered file cannot make one check unbounded.
pub const PBKDF2_MAX_ITERATIONS: u32 = 2_000_000;
/// Process-wide cap on concurrent PBKDF2 Basic Auth derivations (each is ~100k HMAC rounds).
pub const PBKDF2_MAX_CONCURRENT_VERIFIES: usize = 4;

static PBKDF2_VERIFY_SLOTS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(PBKDF2_MAX_CONCURRENT_VERIFIES);

/// Take one of the [`PBKDF2_MAX_CONCURRENT_VERIFIES`] process-wide PBKDF2 verification slots
/// without waiting. `None` means every slot is busy: the caller answers `429` instead of queueing
/// more CPU-bound derivations (a Basic Auth flood must not starve the proxy).
pub fn try_acquire_pbkdf2_permit() -> Option<tokio::sync::SemaphorePermit<'static>> {
    PBKDF2_VERIFY_SLOTS.try_acquire().ok()
}

const PLACEHOLDER_API_KEYS: &[&str] = &["byok-change-me-to-a-secret"];
/// First path segments owned by local control planes and lanes. They can never be a BYOK prefix,
/// never gain a `/v1` prefix from a `/v1`-terminated BYOK prefix, and are compared ASCII
/// case-insensitively.
const RESERVED_FIRST_SEGMENTS: &[&str] = &[
    "v1",
    "teamclaude",
    "teamproxy",
    "teamcodex",
    "teamagy",
    "teamgrok",
    "teamcursor",
    "teambuild",
    "teamgateway",
    "teamcursor-lane",
];
/// Agy `/v1internal:<rpc>` methods reachable through BYOK: inference and model listing only.
/// Account/ACL RPCs (`loadCodeAssist`, `onboardUser`, `writeTrajectoryAcls`, …) stay blocked.
const AGY_BYOK_RPCS: &[&str] = &[
    "generateContent",
    "streamGenerateContent",
    "countTokens",
    "fetchAvailableModels",
];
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

/// Enable BYOK on `config`. If `byok.apiKey` is absent, placeholder, or weak (< 20 chars),
/// automatically generates a strong CSPRNG fixed key (`byok-<64 hex>`).
/// Leaves `byok.min_usable_accounts` as `None` (clearing any stale per-pool override on explicit
/// re-enable) so the pool inherits `SharedByokConfig.min_usable_accounts` (default `1`).
pub fn enable_byok(config: &mut TeamProxyConfig) -> ByokEnableResult {
    let port = config.effective_port();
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
    byok.enabled = Some(true);
    let allow_local = byok.allow_local_without_key.unwrap_or(false);
    byok.allow_local_without_key = Some(allow_local);
    byok.min_usable_accounts = None;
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
        min_usable_accounts: DEFAULT_MIN_USABLE_ACCOUNTS,
        max_concurrent: max_conc,
    }
}

/// Rotate `byok.apiKey` to a freshly generated CSPRNG fixed key. Never touches `byok.enabled`,
/// so an inherited (`None`) or explicit state survives rotation.
pub fn rotate_byok_key(config: &mut TeamProxyConfig) -> String {
    let fresh = generate_byok_api_key();
    let byok = config.byok.get_or_insert_with(ByokConfig::default);
    byok.api_key = Some(fresh.clone());
    fresh
}

/// Disable BYOK while preserving the stored `apiKey` so re-enabling does not break client apps.
pub fn disable_byok(config: &mut TeamProxyConfig) {
    let byok = config.byok.get_or_insert_with(ByokConfig::default);
    byok.enabled = Some(false);
}

fn default_true() -> bool {
    true
}

fn default_byok_prefix() -> String {
    DEFAULT_BYOK_PREFIX.to_string()
}

fn default_min_usable_accounts() -> usize {
    DEFAULT_MIN_USABLE_ACCOUNTS
}

fn default_max_concurrent() -> usize {
    DEFAULT_MAX_CONCURRENT
}

/// Shared BYOK configuration stored once in `~/.config/teamproxy-byok.json` and honored by all pools.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedByokConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password_hash: String,
    #[serde(default = "default_byok_prefix")]
    pub prefix: String,
    #[serde(default = "default_min_usable_accounts")]
    pub min_usable_accounts: usize,
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: usize,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for SharedByokConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            api_key: String::new(),
            username: String::new(),
            password_hash: String::new(),
            prefix: DEFAULT_BYOK_PREFIX.to_string(),
            min_usable_accounts: DEFAULT_MIN_USABLE_ACCOUNTS,
            max_concurrent: DEFAULT_MAX_CONCURRENT,
            extra: serde_json::Map::new(),
        }
    }
}

impl SharedByokConfig {
    pub fn has_valid_key(&self) -> bool {
        !is_weak_or_placeholder_key(&self.api_key)
    }

    pub fn has_basic_auth(&self) -> bool {
        !self.username.trim().is_empty() && is_valid_byok_password_hash(&self.password_hash)
    }
}

/// Resolve the shared BYOK configuration file path (`TEAMPROXY_BYOK_CONFIG` or `~/.config/teamproxy-byok.json`).
pub fn get_shared_byok_path() -> PathBuf {
    resolve_shared_byok_path(None, None)
}

/// Resolve the shared BYOK file for a config directory (`TEAMPROXY_BYOK_CONFIG` if set, else `<cfg_dir>/teamproxy-byok.json`).
pub fn shared_byok_path_in_dir(cfg_dir: &Path) -> PathBuf {
    if let Ok(explicit) = std::env::var(SHARED_BYOK_ENV_VAR) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return teamproxy_platform::expand_tilde(trimmed);
        }
    }
    cfg_dir.join(SHARED_BYOK_FILENAME)
}

/// Single source of truth for resolving the shared BYOK configuration file path across server, CLI,
/// `install`/`doctor`, and GUI:
/// 1. `pool_cfg.sharedByokConfig` (when set and non-blank)
/// 2. `TEAMPROXY_BYOK_CONFIG` env var (when set and non-blank)
/// 3. When `config_path` has a non-empty parent dir:
///    - `<parent(config_path)>/teamproxy-byok.json` if it already exists,
///    - else `<default_config_dir>/teamproxy-byok.json` if it already exists (preserves an
///      upgraded custom-config server's existing master key),
///    - else `<parent(config_path)>/teamproxy-byok.json`
/// 4. `<default_config_dir>/teamproxy-byok.json`
pub fn resolve_shared_byok_path(
    pool_cfg: Option<&TeamProxyConfig>,
    config_path: Option<&Path>,
) -> PathBuf {
    let env_override = std::env::var(SHARED_BYOK_ENV_VAR).ok();
    resolve_shared_byok_path_in_with_default(
        pool_cfg,
        config_path,
        env_override.as_deref(),
        &teamproxy_platform::default_config_dir(),
    )
}

/// Pure path resolver backing [`resolve_shared_byok_path`] with injectable env override and
/// default config directory (for deterministic unit testing without touching `$HOME`).
pub fn resolve_shared_byok_path_in_with_default(
    pool_cfg: Option<&TeamProxyConfig>,
    config_path: Option<&Path>,
    env_override: Option<&str>,
    default_dir: &Path,
) -> PathBuf {
    if let Some(explicit) = pool_cfg.and_then(|c| c.shared_byok_config.as_deref()) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return teamproxy_platform::expand_tilde(trimmed);
        }
    }
    if let Some(explicit) = env_override {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return teamproxy_platform::expand_tilde(trimmed);
        }
    }
    let default_path = default_dir.join(SHARED_BYOK_FILENAME);
    if let Some(parent) = config_path.and_then(Path::parent).filter(|d| !d.as_os_str().is_empty()) {
        let sibling_path = parent.join(SHARED_BYOK_FILENAME);
        if sibling_path.exists() {
            return sibling_path;
        }
        if default_path.exists() {
            return default_path;
        }
        return sibling_path;
    }
    default_path
}

/// Load the shared BYOK configuration file if present, returning `Ok(None)` on ENOENT.
pub fn load_shared_byok_config(path: &Path) -> Result<Option<SharedByokConfig>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(parse_json_text(&text)?)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Atomically persist the shared BYOK configuration with `0600` secret permissions.
pub fn save_shared_byok_config_atomic(path: &Path, cfg: &SharedByokConfig) -> Result<()> {
    let mut text = serde_json::to_string_pretty(cfg)?;
    text.push('\n');
    teamproxy_platform::write_atomic_file(path, text.as_bytes(), true)
}

fn is_shared_config_ready(cfg: &SharedByokConfig) -> bool {
    cfg.has_valid_key()
        && normalize_prefix(Some(&cfg.prefix)).is_some()
        && cfg.max_concurrent >= 1
}

/// Load the shared BYOK config or initialize/repair it under lock without touching disk when already valid.
pub fn ensure_shared_byok_config(path: &Path) -> Result<SharedByokConfig> {
    if let Some(cfg) = load_shared_byok_config(path)? {
        if is_shared_config_ready(&cfg) {
            return Ok(cfg);
        }
    }
    let _guard = acquire_config_lock(path, Duration::from_secs(30))?;
    let mut cfg = match load_shared_byok_config(path)? {
        Some(existing) if is_shared_config_ready(&existing) => return Ok(existing),
        Some(existing) => existing,
        None => SharedByokConfig::default(),
    };
    if !cfg.has_valid_key() {
        cfg.api_key = generate_byok_api_key();
    } else {
        cfg.api_key = cfg.api_key.trim().to_string();
    }
    cfg.prefix =
        normalize_prefix(Some(&cfg.prefix)).unwrap_or_else(|| DEFAULT_BYOK_PREFIX.to_string());
    cfg.max_concurrent = cfg.max_concurrent.max(1);
    save_shared_byok_config_atomic(path, &cfg)?;
    Ok(cfg)
}

/// Cross-process locked read-modify-write update of the shared BYOK configuration.
pub fn atomic_shared_byok_update<F>(path: &Path, updater: F) -> Result<SharedByokConfig>
where
    F: FnOnce(&mut SharedByokConfig) -> Result<()>,
{
    let _guard = acquire_config_lock(path, Duration::from_secs(30))?;
    let mut cfg = load_shared_byok_config(path)?.unwrap_or_else(|| SharedByokConfig {
        api_key: generate_byok_api_key(),
        ..SharedByokConfig::default()
    });
    if !cfg.has_valid_key() {
        cfg.api_key = generate_byok_api_key();
    }
    updater(&mut cfg)?;
    if !cfg.has_valid_key() {
        cfg.api_key = generate_byok_api_key();
    } else {
        cfg.api_key = cfg.api_key.trim().to_string();
    }
    cfg.prefix =
        normalize_prefix(Some(&cfg.prefix)).unwrap_or_else(|| DEFAULT_BYOK_PREFIX.to_string());
    cfg.max_concurrent = cfg.max_concurrent.max(1);
    save_shared_byok_config_atomic(path, &cfg)?;
    Ok(cfg)
}

/// Rotate the shared BYOK master API key to a freshly generated CSPRNG key.
pub fn rotate_shared_byok_key(path: &Path) -> Result<SharedByokConfig> {
    atomic_shared_byok_update(path, |cfg| {
        cfg.api_key = generate_byok_api_key();
        Ok(())
    })
}

/// Configure HTTP Basic Auth credentials on the shared BYOK configuration (storing PBKDF2-HMAC-SHA256 hash).
pub fn set_shared_byok_basic_auth(
    path: &Path,
    username: &str,
    password: &str,
) -> Result<SharedByokConfig> {
    let trimmed_user = username.trim();
    if trimmed_user.is_empty() {
        return Err(anyhow!("BYOK Basic Auth username must not be empty"));
    }
    if trimmed_user.contains(':') {
        return Err(anyhow!("BYOK Basic Auth username must not contain ':'"));
    }
    if password.is_empty() {
        return Err(anyhow!("BYOK Basic Auth password must not be empty"));
    }
    let hashed = hash_byok_password(password)?;
    atomic_shared_byok_update(path, |cfg| {
        cfg.username = trimmed_user.to_string();
        cfg.password_hash = hashed;
        Ok(())
    })
}

/// Clear HTTP Basic Auth credentials from the shared BYOK configuration.
pub fn clear_shared_byok_basic_auth(path: &Path) -> Result<SharedByokConfig> {
    atomic_shared_byok_update(path, |cfg| {
        cfg.username.clear();
        cfg.password_hash.clear();
        Ok(())
    })
}

/// Enable or disable the shared BYOK surface globally.
pub fn set_shared_byok_enabled(path: &Path, enabled: bool) -> Result<SharedByokConfig> {
    atomic_shared_byok_update(path, |cfg| {
        cfg.enabled = enabled;
        Ok(())
    })
}

fn hmac_sha256_states(key: &[u8]) -> (Sha256, Sha256) {
    let mut k0 = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        k0[..32].copy_from_slice(&digest);
    } else {
        k0[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0u8; 64];
    let mut opad = [0u8; 64];
    for i in 0..64 {
        ipad[i] = k0[i] ^ 0x36;
        opad[i] = k0[i] ^ 0x5c;
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    let mut outer = Sha256::new();
    outer.update(opad);
    (inner, outer)
}

/// Pure-Rust HMAC-SHA256 (RFC 2104) implemented directly over `sha2::Sha256`.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let (mut inner, mut outer) = hmac_sha256_states(key);
    inner.update(msg);
    let inner_hash = inner.finalize();
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Pure-Rust PBKDF2-HMAC-SHA256 (RFC 2898) producing a 32-byte derived key (block 1).
pub fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    if iterations == 0 {
        return [0u8; 32];
    }
    let (inner_base, outer_base) = hmac_sha256_states(password);

    let mut inner = inner_base.clone();
    inner.update(salt);
    inner.update(1u32.to_be_bytes());
    let mut outer = outer_base.clone();
    outer.update(inner.finalize());
    let mut u: [u8; 32] = outer.finalize().into();
    let mut t = u;

    for _ in 1..iterations {
        let mut inner = inner_base.clone();
        inner.update(u);
        let mut outer = outer_base.clone();
        outer.update(inner.finalize());
        u = outer.finalize().into();
        for (dst, src) in t.iter_mut().zip(u.iter()) {
            *dst ^= *src;
        }
    }
    t
}

/// Hash a BYOK Basic Auth password as `pbkdf2-sha256$100000$<salt_hex>$<hash_hex>`.
pub fn hash_byok_password(password: &str) -> Result<String> {
    if password.is_empty() {
        return Err(anyhow!("BYOK password must not be empty"));
    }
    let mut salt = [0u8; 16];
    rand::rng().fill_bytes(&mut salt);
    let derived = pbkdf2_hmac_sha256(password.as_bytes(), &salt, PBKDF2_ITERATIONS);
    Ok(format!(
        "pbkdf2-sha256${PBKDF2_ITERATIONS}${}${}",
        hex::encode(salt),
        hex::encode(derived)
    ))
}

fn parse_byok_password_hash(stored_hash: &str) -> Option<(u32, Vec<u8>, [u8; 32])> {
    let mut parts = stored_hash.trim().split('$');
    let scheme = parts.next()?;
    let iter_str = parts.next()?;
    let salt_hex = parts.next()?;
    let hash_hex = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if scheme != "pbkdf2-sha256" {
        return None;
    }
    let iterations: u32 = iter_str.parse().ok()?;
    if !(PBKDF2_MIN_ITERATIONS..=PBKDF2_MAX_ITERATIONS).contains(&iterations) {
        return None;
    }
    if salt_hex.is_empty() {
        return None;
    }
    let salt = hex::decode(salt_hex).ok()?;
    if salt.is_empty() {
        return None;
    }
    if hash_hex.len() != 64 {
        return None;
    }
    let hash_vec = hex::decode(hash_hex).ok()?;
    let hash: [u8; 32] = hash_vec.try_into().ok()?;
    Some((iterations, salt, hash))
}

/// Validate that a stored PBKDF2-HMAC-SHA256 password hash has well-formed scheme, iterations, salt, and 32-byte digest.
pub fn is_valid_byok_password_hash(stored_hash: &str) -> bool {
    parse_byok_password_hash(stored_hash).is_some()
}

/// Verify a plaintext password against a stored `pbkdf2-sha256$...` hash in constant time.
pub fn verify_byok_password(password: &str, stored_hash: &str) -> bool {
    if password.is_empty() {
        return false;
    }
    let Some((iterations, salt, expected)) = parse_byok_password_hash(stored_hash) else {
        return false;
    };
    let derived = pbkdf2_hmac_sha256(password.as_bytes(), &salt, iterations);
    bool::from(derived.ct_eq(&expected))
}

/// Parse an HTTP `Authorization: Basic <base64>` header value into `(username, password)`.
pub fn parse_basic_auth_header(header_val: &str) -> Option<(String, String)> {
    let trimmed = header_val.trim();
    let rest = trimmed
        .get(..6)
        .filter(|p| p.eq_ignore_ascii_case("basic "))
        .map(|_| trimmed[6..].trim())?;
    if rest.is_empty() {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD.decode(rest).ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (user, pass) = text.split_once(':')?;
    Some((user.to_string(), pass.to_string()))
}

/// Verify HTTP Basic Auth headers against expected username and PBKDF2 password hash without timing short-circuit.
pub fn verify_byok_basic_auth(
    headers: &HeaderMap,
    expected_username: &str,
    expected_password_hash: &str,
) -> bool {
    let Some((user, pass)) = first_basic_credentials(headers) else {
        return false;
    };
    verify_byok_basic_credentials(&user, &pass, expected_username, expected_password_hash)
}

/// The first well-formed `Authorization: Basic` credential pair. Only this one is ever checked,
/// so a request stacking many Basic headers costs at most one PBKDF2 derivation.
pub fn first_basic_credentials(headers: &HeaderMap) -> Option<(String, String)> {
    headers
        .get_all(http::header::AUTHORIZATION)
        .iter()
        .filter_map(|val| val.to_str().ok())
        .find_map(parse_basic_auth_header)
}

/// Check one Basic credential pair (username in constant time, password via PBKDF2) without
/// short-circuiting on the username, so timing does not reveal which half was wrong.
pub fn verify_byok_basic_credentials(
    user: &str,
    pass: &str,
    expected_username: &str,
    expected_password_hash: &str,
) -> bool {
    let expected_user = expected_username.trim();
    if expected_user.is_empty() || !is_valid_byok_password_hash(expected_password_hash) {
        return false;
    }
    let user_ok = constant_time_key_matches(Some(user), expected_user);
    let pass_ok = verify_byok_password(pass, expected_password_hash);
    user_ok && pass_ok
}

/// Extract candidate API keys from `x-api-key` and `Authorization: Bearer ...` headers.
pub fn extract_bearer_or_api_keys(headers: &HeaderMap) -> Vec<String> {
    let mut keys = Vec::new();
    for val in headers.get_all("x-api-key") {
        if let Ok(raw) = val.to_str() {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                keys.push(trimmed.to_string());
            }
        }
    }
    for val in headers.get_all(http::header::AUTHORIZATION) {
        if let Some(token) = val.to_str().ok().and_then(bearer_credential) {
            keys.push(token.to_string());
        }
    }
    keys
}

/// The one `Authorization: Bearer <token>` rule: leading whitespace ignored, the scheme in any
/// letter case, a space or tab after it, and a non-empty token (surrounding whitespace trimmed).
pub fn bearer_credential(value: &str) -> Option<&str> {
    let (scheme, token) = value.trim_start().split_once([' ', '\t'])?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// Authenticate an incoming BYOK request via shared master key, pool key, or HTTP Basic Auth.
///
/// Runs the PBKDF2 Basic Auth derivation inline; async callers should use
/// [`verify_byok_request_auth_async`], which moves that derivation off the runtime threads.
pub fn verify_byok_request_auth(headers: &HeaderMap, cfg: &NormalizedByokConfig) -> bool {
    if !cfg.enabled {
        return false;
    }
    verify_byok_api_keys(headers, cfg)
        || (cfg.basic_auth_enabled
            && verify_byok_basic_auth(headers, &cfg.username, &cfg.password_hash))
}

/// Result of [`verify_byok_request_auth_limited`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByokAuthOutcome {
    /// A key or the Basic Auth pair matched.
    Authorized,
    /// No presented credential matched (`401`).
    Denied,
    /// A Basic Auth check was needed but every PBKDF2 slot is busy (`429`, retry shortly).
    Busy,
}

/// Authenticate a BYOK request with the PBKDF2 work bounded process-wide.
///
/// API-key checks run inline (cheap). The single Basic Auth check takes one of the
/// [`PBKDF2_MAX_CONCURRENT_VERIFIES`] slots ([`try_acquire_pbkdf2_permit`]) without waiting and
/// runs on `tokio::task::spawn_blocking`; the slot moves into that task, so it stays held until
/// the derivation really ends even if the request future is dropped. No free slot -> `Busy`.
pub async fn verify_byok_request_auth_limited(
    headers: &HeaderMap,
    cfg: &NormalizedByokConfig,
) -> ByokAuthOutcome {
    if !cfg.enabled {
        return ByokAuthOutcome::Denied;
    }
    if verify_byok_api_keys(headers, cfg) {
        return ByokAuthOutcome::Authorized;
    }
    if !cfg.basic_auth_enabled {
        return ByokAuthOutcome::Denied;
    }
    let Some((user, pass)) = first_basic_credentials(headers) else {
        return ByokAuthOutcome::Denied;
    };
    let Some(permit) = try_acquire_pbkdf2_permit() else {
        return ByokAuthOutcome::Busy;
    };
    let expected_user = cfg.username.clone();
    let expected_hash = cfg.password_hash.clone();
    let ok = tokio::task::spawn_blocking(move || {
        let _slot = permit;
        verify_byok_basic_credentials(&user, &pass, &expected_user, &expected_hash)
    })
    .await
    .unwrap_or(false);
    if ok {
        ByokAuthOutcome::Authorized
    } else {
        ByokAuthOutcome::Denied
    }
}

/// Boolean form of [`verify_byok_request_auth_limited`]: `Busy` counts as not authorized.
/// Callers that can answer `429` should use the limited form to tell the two apart.
pub async fn verify_byok_request_auth_async(headers: &HeaderMap, cfg: &NormalizedByokConfig) -> bool {
    verify_byok_request_auth_limited(headers, cfg).await == ByokAuthOutcome::Authorized
}

/// Constant-time match of any presented `x-api-key` / `Bearer` key against the shared master
/// key, the pool key, or the effective key.
fn verify_byok_api_keys(headers: &HeaderMap, cfg: &NormalizedByokConfig) -> bool {
    let keys = extract_bearer_or_api_keys(headers);
    for k in &keys {
        if !cfg.shared_api_key.is_empty()
            && constant_time_key_matches(Some(k.as_str()), &cfg.shared_api_key)
        {
            return true;
        }
        if !cfg.pool_api_key.is_empty()
            && constant_time_key_matches(Some(k.as_str()), &cfg.pool_api_key)
        {
            return true;
        }
        if !cfg.api_key.is_empty() && constant_time_key_matches(Some(k.as_str()), &cfg.api_key) {
            return true;
        }
    }
    false
}

/// Normalized runtime BYOK configuration.
#[derive(Debug, Clone)]
pub struct NormalizedByokConfig {
    pub enabled: bool,
    pub error: Option<String>,
    pub prefix: String,
    pub api_key: String,
    pub shared_api_key: String,
    pub pool_api_key: String,
    pub shared_enabled: bool,
    pub basic_auth_enabled: bool,
    pub username: String,
    pub password_hash: String,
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
            shared_api_key: String::new(),
            pool_api_key: String::new(),
            shared_enabled: false,
            basic_auth_enabled: false,
            username: String::new(),
            password_hash: String::new(),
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
    if first_seg.is_empty() || is_reserved_first_segment(first_seg) {
        return None;
    }
    Some(prefixed)
}

fn is_reserved_first_segment(segment: &str) -> bool {
    RESERVED_FIRST_SEGMENTS
        .iter()
        .any(|reserved| reserved.eq_ignore_ascii_case(segment))
}

/// Merge per-pool BYOK overrides with the shared BYOK configuration.
pub fn normalize_byok_config_with_shared(
    pool_raw: Option<&ByokConfig>,
    shared: Option<&SharedByokConfig>,
) -> NormalizedByokConfig {
    let shared_enabled = shared.map(|s| s.enabled).unwrap_or(false);
    let shared_api_key = shared
        .filter(|s| s.enabled && s.has_valid_key())
        .map(|s| s.api_key.trim().to_string())
        .unwrap_or_default();
    let basic_auth_enabled = shared.is_some_and(|s| s.enabled && s.has_basic_auth());
    let (username, password_hash) = if basic_auth_enabled {
        let s = shared.expect("shared is Some when basic_auth_enabled is true");
        (s.username.trim().to_string(), s.password_hash.trim().to_string())
    } else {
        (String::new(), String::new())
    };
    let min_usable_accounts = pool_raw
        .and_then(|p| p.min_usable_accounts)
        .or_else(|| shared.map(|s| s.min_usable_accounts))
        .unwrap_or(DEFAULT_MIN_USABLE_ACCOUNTS);
    let max_concurrent = pool_raw
        .and_then(|p| p.max_concurrent)
        .or_else(|| shared.map(|s| s.max_concurrent))
        .unwrap_or(DEFAULT_MAX_CONCURRENT)
        .max(1);
    let allow_local_without_key = pool_raw
        .and_then(|p| p.allow_local_without_key)
        .unwrap_or(false);

    let shared_prefix = shared
        .and_then(|s| normalize_prefix(Some(s.prefix.as_str())))
        .unwrap_or_else(|| DEFAULT_BYOK_PREFIX.to_string());

    let make_disabled = |error: Option<&str>| NormalizedByokConfig {
        enabled: false,
        error: error.map(str::to_string),
        prefix: shared_prefix.clone(),
        api_key: String::new(),
        shared_api_key: shared_api_key.clone(),
        pool_api_key: String::new(),
        shared_enabled,
        basic_auth_enabled,
        username: username.clone(),
        password_hash: password_hash.clone(),
        allow_local_without_key: false,
        min_usable_accounts,
        max_concurrent,
    };

    match pool_raw {
        Some(cfg) => {
            if !cfg.is_enabled(shared_enabled) {
                return make_disabled(None);
            }
            let prefix = if let Some(raw_prefix) = cfg.prefix.as_deref() {
                let Some(p) = normalize_prefix(Some(raw_prefix)) else {
                    return make_disabled(Some(
                        "byok.prefix must be a non-root path such as \"/byok\"",
                    ));
                };
                p
            } else {
                shared_prefix.clone()
            };

            let raw_pool_key = cfg.api_key.as_deref().unwrap_or("").trim();
            let pool_api_key = if !is_weak_or_placeholder_key(raw_pool_key) {
                raw_pool_key.to_string()
            } else if !shared_api_key.is_empty() || basic_auth_enabled {
                String::new()
            } else if raw_pool_key.is_empty() {
                return make_disabled(Some("byok.apiKey is required to enable the BYOK surface"));
            } else if PLACEHOLDER_API_KEYS.contains(&raw_pool_key)
                || raw_pool_key.to_ascii_lowercase().contains("change-me")
            {
                return make_disabled(Some(
                    "byok.apiKey is still a placeholder — set a unique secret or run `byok on`",
                ));
            } else {
                return make_disabled(Some("byok.apiKey must be at least 20 characters"));
            };

            let api_key = if !pool_api_key.is_empty() {
                pool_api_key.clone()
            } else {
                shared_api_key.clone()
            };

            NormalizedByokConfig {
                enabled: true,
                error: None,
                prefix,
                api_key,
                shared_api_key,
                pool_api_key,
                shared_enabled,
                basic_auth_enabled,
                username,
                password_hash,
                allow_local_without_key,
                min_usable_accounts,
                max_concurrent,
            }
        }
        None => {
            if shared_enabled && (!shared_api_key.is_empty() || basic_auth_enabled) {
                NormalizedByokConfig {
                    enabled: true,
                    error: None,
                    prefix: shared_prefix,
                    api_key: shared_api_key.clone(),
                    shared_api_key,
                    pool_api_key: String::new(),
                    shared_enabled,
                    basic_auth_enabled,
                    username,
                    password_hash,
                    allow_local_without_key,
                    min_usable_accounts,
                    max_concurrent,
                }
            } else {
                NormalizedByokConfig::disabled(None)
            }
        }
    }
}

pub fn normalize_byok_config(raw: Option<&ByokConfig>) -> NormalizedByokConfig {
    normalize_byok_config_with_shared(raw, None)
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

/// Decode the pathname of a BYOK target into the form an upstream server would route on, or
/// `None` when it cannot be represented unambiguously (fail closed).
///
/// Only the part before the first raw `?` is the pathname. Rejected: a raw `#` (fragments are
/// never part of a request target), malformed `%` escapes or non-UTF-8 results, encoded `/`
/// or `\` (`%2f`/`%5c`, which would re-split segments after decoding), raw `\`, decoded `?`/`#`,
/// control characters, `.`/`..` segments (raw or percent-encoded), and a `%` or `;` still present
/// after the single decode (double encoding such as `%252e%252e`, which a second decoder
/// upstream would turn into `..`, and `;` matrix parameters that some routers strip). The
/// returned pathname is percent-decoded, has duplicate slashes collapsed, and has trailing
/// slashes trimmed, so `/v1/%6fauth/token/` and `/v1//oauth/token` both canonicalize to
/// `/v1/oauth/token`. Letter case is kept; callers compare case-insensitively.
pub fn canonical_byok_pathname(path: &str) -> Option<String> {
    if path.is_empty() || path.contains('#') {
        return None;
    }
    let raw_pathname = path.split('?').next().unwrap_or("");
    let lower = raw_pathname.to_ascii_lowercase();
    if raw_pathname.contains('\\') || lower.contains("%2f") || lower.contains("%5c") {
        return None;
    }
    let decoded = percent_decode(raw_pathname)?;
    if decoded
        .chars()
        .any(|c| matches!(c, '\\' | '?' | '#' | '%' | ';') || c.is_control())
    {
        return None;
    }
    let mut out = String::with_capacity(decoded.len());
    for seg in decoded.split('/').filter(|s| !s.is_empty()) {
        if seg == "." || seg == ".." {
            return None;
        }
        out.push('/');
        out.push_str(seg);
    }
    if out.is_empty() {
        out.push('/');
    }
    Some(out)
}

/// Fail closed on raw or percent-encoded `.`/`..` segments, encoded or raw path separators
/// (`%2f`, `%5c`, `\`), fragments, and malformed escapes (see [`canonical_byok_pathname`]).
pub fn has_unsafe_segments(path: &str) -> bool {
    canonical_byok_pathname(path).is_none()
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

    // 2. Normalize Agy internal RPC paths under unified `/byok/v1` base URL.
    if let Some(rest) = path_str.strip_prefix("/v1/v1internal:") {
        return Some(format!("/v1internal:{rest}{query}"));
    }

    if path_str != pathname {
        return Some(format!("{path_str}{query}"));
    }

    // 3. Prepend `/v1` for known bare AI API paths when caller omitted `/v1` (e.g. `.../byok`).
    if is_bare_ai_api_path(pathname) {
        return Some(format!("/v1{pathname}{query}"));
    }

    // 4. A prefix that itself ends in the `/v1` segment (e.g. `/byok/v1`) already consumed the
    //    API version, so every remaining plain API path (`/threads`, `/assistants/...`) maps to
    //    `/v1/...`. Control-plane, OAuth, credential and lane paths are never rewritten, so they
    //    keep failing the allow-list (404).
    if prefix_ends_with_v1(prefix) && !is_unprefixable_byok_path(pathname) {
        return Some(format!("/v1{pathname}{query}"));
    }

    Some(collapsed)
}

fn prefix_ends_with_v1(prefix: &str) -> bool {
    prefix.trim_end_matches('/').rsplit('/').next() == Some("v1")
}

/// Paths that must never gain a `/v1` prefix from a `/v1`-terminated BYOK prefix: control planes
/// and lanes ([`RESERVED_FIRST_SEGMENTS`]), OAuth/credential/OpenAI-lane roots, and Agy RPCs.
/// Compared ASCII case-insensitively.
fn is_unprefixable_byok_path(pathname: &str) -> bool {
    const KEEP_FIRST_SEGMENTS: &[&str] = &["oauth", "api", "openai"];
    let first = pathname
        .trim_start_matches('/')
        .split('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    first.is_empty()
        || first.starts_with("v1internal:")
        || is_reserved_first_segment(&first)
        || KEEP_FIRST_SEGMENTS.contains(&first.as_str())
}

/// Enforce the BYOK allow-list: `/v1/...` plain API paths (plus the [`AGY_BYOK_RPCS`]
/// `/v1internal:<rpc>` methods for Agy), blocking everything under `/v1/oauth`, the `/v1`
/// [`CLIENT_CREDENTIAL_PATHS`], the Cursor lane under `/v1`, and dot segments.
pub fn is_allowed_byok_upstream_path(canonical_path: &str, pool: PoolKind) -> bool {
    // Every rule below runs on the decoded, slash-collapsed, trailing-slash-trimmed, ASCII
    // lowercased pathname, so `/v1/%6fauth/token`, `/v1/oauth/token/`, `/V1/OAuth/token` and
    // `/v1/%63ode/x` cannot dodge the checks.
    let Some(pathname) = canonical_byok_pathname(canonical_path) else {
        return false;
    };
    let pathname = pathname.to_ascii_lowercase();
    if let Some(rpc) = pathname.strip_prefix("/v1internal:") {
        return pool == PoolKind::Agy
            && AGY_BYOK_RPCS
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(rpc));
    }
    if !pathname.starts_with("/v1/") || path_is_under(&pathname, "/v1/oauth") {
        return false;
    }
    if CLIENT_CREDENTIAL_PATHS
        .iter()
        .any(|p| path_is_under(&pathname, p))
    {
        return false;
    }
    !(pool == PoolKind::Cursor && path_is_under(&pathname, "/v1/teamcursor-lane"))
}

/// `pathname` (already trailing-slash-trimmed) equals `prefix` (ignoring its trailing slash),
/// or lies under it segment-wise (`/v1/oauthx` is not under `/v1/oauth`).
fn path_is_under(pathname: &str, prefix: &str) -> bool {
    let base = prefix.trim_end_matches('/');
    pathname
        .strip_prefix(base)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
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
    if !is_json_content_type(headers) {
        return false;
    }
    if headers.keys().any(|k| is_browser_header(k.as_str())) {
        return false;
    }
    true
}

/// The one `Content-Type: application/json` rule (parameters such as `; charset=utf-8` and any
/// letter case allowed). Exactly one header value is required: a repeated `Content-Type` is
/// ambiguous, so it never counts as JSON.
pub fn is_json_content_type(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(http::header::CONTENT_TYPE).iter();
    let (Some(only), None) = (values.next(), values.next()) else {
        return false;
    };
    only.to_str()
        .ok()
        .and_then(|ct| ct.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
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
            enabled: Some(true),
            api_key: Some("short-key".to_string()),
            ..Default::default()
        };
        assert!(!normalize_byok_config(Some(&weak)).enabled);

        let placeholder = ByokConfig {
            enabled: Some(true),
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
        assert!(!is_allowed_byok_upstream_path("/v1/oauth/token", PoolKind::Anthropic));
        assert_eq!(
            match_byok_surface("/byok/oauth/token", "/byok").as_deref(),
            Some("/oauth/token")
        );
        assert!(!is_allowed_byok_upstream_path("/oauth/token", PoolKind::Anthropic));
        assert!(!is_allowed_byok_upstream_path("/teamclaude/status", PoolKind::Anthropic));
        assert!(!is_allowed_byok_upstream_path("/teamproxy/status", PoolKind::Anthropic));
        assert!(!is_allowed_byok_upstream_path("/v1/oauth/token", PoolKind::Anthropic));
        assert!(!is_allowed_byok_upstream_path(
            "/v1/%2e%2e/teamclaude/status",
            PoolKind::Anthropic
        ));
        assert!(is_allowed_byok_upstream_path("/v1/messages", PoolKind::Anthropic));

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

    #[test]
    fn hmac_and_pbkdf2_sha256_match_standard_test_vectors() {
        // RFC 4231 Test Case 2
        assert_eq!(
            hex::encode(hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // RFC 4231 Test Case 6 (key longer than SHA-256 block size 64 bytes)
        let long_key = [0xaa_u8; 131];
        assert_eq!(
            hex::encode(hmac_sha256(
                &long_key,
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );

        // PBKDF2-HMAC-SHA256 standard vectors (RFC 6070 inputs with HMAC-SHA256)
        assert_eq!(
            hex::encode(pbkdf2_hmac_sha256(b"password", b"salt", 1)),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        assert_eq!(
            hex::encode(pbkdf2_hmac_sha256(b"password", b"salt", 2)),
            "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"
        );
        assert_eq!(
            hex::encode(pbkdf2_hmac_sha256(b"password", b"salt", 4096)),
            "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a"
        );
        assert_eq!(
            hex::encode(pbkdf2_hmac_sha256(
                b"passwordPASSWORDpassword",
                b"saltSALTsaltSALTsaltSALTsaltSALTsalt",
                4096
            )),
            "348c89dbcbd32b2f32d814b8116e84cf2b17347ebc1800181c4e2a1fb8dd53e1"
        );
        assert_eq!(pbkdf2_hmac_sha256(b"password", b"salt", 0), [0u8; 32]);

        // Password hashing & verification
        assert!(hash_byok_password("").is_err());
        let hashed = hash_byok_password("s3cret:pass!").unwrap();
        assert!(hashed.starts_with("pbkdf2-sha256$100000$"));
        assert!(is_valid_byok_password_hash(&hashed));
        assert!(verify_byok_password("s3cret:pass!", &hashed));
        assert!(!verify_byok_password("wrong-pass", &hashed));
        assert!(!verify_byok_password("", &hashed));

        // Malformed hashes are rejected
        assert!(!is_valid_byok_password_hash(""));
        assert!(!is_valid_byok_password_hash("sha256$100000$abcd$deadbeef"));
        assert!(!is_valid_byok_password_hash(
            "pbkdf2-sha256$0$00112233$0000000000000000000000000000000000000000000000000000000000000000"
        ));
        assert!(!is_valid_byok_password_hash(
            "pbkdf2-sha256$2000001$00112233$0000000000000000000000000000000000000000000000000000000000000000"
        ));
        assert!(!is_valid_byok_password_hash(
            "pbkdf2-sha256$100000$nothex$0000000000000000000000000000000000000000000000000000000000000000"
        ));
        assert!(!is_valid_byok_password_hash(
            "pbkdf2-sha256$100000$$0000000000000000000000000000000000000000000000000000000000000000"
        ));
        assert!(!is_valid_byok_password_hash("pbkdf2-sha256$100000$00112233$deadbeef"));
        assert!(!is_valid_byok_password_hash(
            "pbkdf2-sha256$100000$00112233$0000000000000000000000000000000000000000000000000000000000000000$extra"
        ));
        assert!(!verify_byok_password("anything", "pbkdf2-sha256$100000$00112233$deadbeef"));
    }

    #[test]
    fn stored_password_hash_below_minimum_work_factor_is_rejected() {
        let digest = "0000000000000000000000000000000000000000000000000000000000000000";
        let with_iters = |n: u32| format!("pbkdf2-sha256${n}$00112233${digest}");
        assert!(!is_valid_byok_password_hash(&with_iters(1)));
        assert!(!is_valid_byok_password_hash(&with_iters(1_000)));
        assert!(!is_valid_byok_password_hash(&with_iters(PBKDF2_MIN_ITERATIONS - 1)));
        assert!(is_valid_byok_password_hash(&with_iters(PBKDF2_MIN_ITERATIONS)));
        assert!(is_valid_byok_password_hash(&with_iters(PBKDF2_MAX_ITERATIONS)));
        assert!(!is_valid_byok_password_hash(&with_iters(PBKDF2_MAX_ITERATIONS + 1)));
        // A weak stored hash disables Basic Auth instead of being verified cheaply: the correct
        // password for a 1-round hash is refused.
        let weak = format!(
            "pbkdf2-sha256$1${}${}",
            hex::encode([0x24_u8; 16]),
            hex::encode(pbkdf2_hmac_sha256(b"right", &[0x24_u8; 16], 1))
        );
        assert!(!verify_byok_password("right", &weak));
        let shared = SharedByokConfig {
            username: "alice".into(),
            password_hash: weak,
            ..SharedByokConfig::default()
        };
        assert!(!shared.has_basic_auth());
        // The generated hash always meets the floor.
        assert_eq!(PBKDF2_ITERATIONS, PBKDF2_MIN_ITERATIONS);
    }

    /// Serializes the tests that take process-wide PBKDF2 slots, so one holding every slot never
    /// turns another's Basic Auth check into `Busy`.
    static PBKDF2_SLOT_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn pbkdf2_verifications_are_capped_process_wide() {
        let _serial = PBKDF2_SLOT_TESTS.lock().await;
        // Hold every slot, as a Basic Auth flood would.
        let held: Vec<_> = (0..PBKDF2_MAX_CONCURRENT_VERIFIES)
            .map(|_| try_acquire_pbkdf2_permit().expect("free slot"))
            .collect();
        assert!(try_acquire_pbkdf2_permit().is_none());

        let mut cfg = alice_basic_cfg();
        cfg.shared_api_key = generate_byok_api_key();
        let mut basic = HeaderMap::new();
        basic.append(http::header::AUTHORIZATION, basic_header("alice", "right"));
        // Basic Auth needs a slot: none free -> Busy (the caller answers 429), never a derivation.
        assert_eq!(
            verify_byok_request_auth_limited(&basic, &cfg).await,
            ByokAuthOutcome::Busy
        );
        assert!(!verify_byok_request_auth_async(&basic, &cfg).await);
        // API keys never need a slot.
        let mut key = HeaderMap::new();
        key.insert("x-api-key", cfg.shared_api_key.parse().unwrap());
        assert_eq!(
            verify_byok_request_auth_limited(&key, &cfg).await,
            ByokAuthOutcome::Authorized
        );
        // No Basic header at all is a plain denial, not Busy.
        assert_eq!(
            verify_byok_request_auth_limited(&HeaderMap::new(), &cfg).await,
            ByokAuthOutcome::Denied
        );

        drop(held);
        assert_eq!(
            verify_byok_request_auth_limited(&basic, &cfg).await,
            ByokAuthOutcome::Authorized
        );
        // The slot is released when the derivation finishes.
        let all: Vec<_> = (0..PBKDF2_MAX_CONCURRENT_VERIFIES)
            .map(|_| try_acquire_pbkdf2_permit().expect("slot released"))
            .collect();
        drop(all);
    }

    #[test]
    fn basic_auth_header_parsing_and_verification() {
        let encoded = base64::engine::general_purpose::STANDARD.encode("alice:pa:ss:word");
        assert_eq!(
            parse_basic_auth_header(&format!("Basic {encoded}")),
            Some(("alice".to_string(), "pa:ss:word".to_string()))
        );
        assert_eq!(
            parse_basic_auth_header(&format!("basic   {encoded}")),
            Some(("alice".to_string(), "pa:ss:word".to_string()))
        );
        assert_eq!(parse_basic_auth_header("Bearer abc"), None);
        assert_eq!(parse_basic_auth_header("Basic !!!not-base64!!!"), None);
        assert_eq!(
            parse_basic_auth_header(&format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode("no-colon")
            )),
            None
        );

        // PBKDF2-HMAC-SHA256("pa:ss:word", 16 x 0x42, 100_000), computed independently
        // (Python `hashlib.pbkdf2_hmac`) so the test does not spend a derivation building it.
        let fast_hash = HASH_PA_SS_WORD;

        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::AUTHORIZATION,
            format!("Basic {encoded}").parse().unwrap(),
        );
        assert!(verify_byok_basic_auth(&headers, "alice", fast_hash));
        assert!(!verify_byok_basic_auth(&headers, "bob", fast_hash));
        assert!(!verify_byok_basic_auth(&headers, "", fast_hash));
        assert!(!verify_byok_basic_auth(&headers, "alice", "invalid-hash"));

        let wrong_pass_enc = base64::engine::general_purpose::STANDARD.encode("alice:wrong");
        let mut wrong_headers = HeaderMap::new();
        wrong_headers.insert(
            http::header::AUTHORIZATION,
            format!("Basic {wrong_pass_enc}").parse().unwrap(),
        );
        assert!(!verify_byok_basic_auth(&wrong_headers, "alice", fast_hash));
    }

    #[test]
    fn ensure_shared_byok_config_initializes_preserves_and_repairs_safely() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("teamproxy-byok.json");

        // Auto-generates enabled=true, minUsableAccounts=1, 69-char CSPRNG key
        let first = ensure_shared_byok_config(&path).unwrap();
        assert!(first.enabled);
        assert_eq!(first.min_usable_accounts, 1);
        assert_eq!(first.prefix, "/byok");
        assert!(first.api_key.starts_with("byok-"));
        assert_eq!(first.api_key.len(), 69);
        assert!(first.has_valid_key());
        assert!(!first.has_basic_auth());

        let mtime1 = std::fs::metadata(&path).unwrap().modified().unwrap();

        // Second call must preserve key and avoid rewriting file
        let second = ensure_shared_byok_config(&path).unwrap();
        assert_eq!(second.api_key, first.api_key);
        let mtime2 = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(mtime1, mtime2);

        // Weak key gets automatically regenerated while preserving unknown `extra` fields
        std::fs::write(
            &path,
            r#"{"enabled":true,"apiKey":"short","customNote":"keep-me","maxConcurrent":0}"#,
        )
        .unwrap();
        let repaired = ensure_shared_byok_config(&path).unwrap();
        assert!(repaired.has_valid_key());
        assert_eq!(repaired.api_key.len(), 69);
        assert_eq!(repaired.max_concurrent, 1);
        assert_eq!(repaired.extra.get("customNote").unwrap(), "keep-me");
        let reloaded = load_shared_byok_config(&path).unwrap().unwrap();
        assert_eq!(reloaded.api_key, repaired.api_key);
        assert_eq!(reloaded.extra.get("customNote").unwrap(), "keep-me");

        // Rotate / Basic Auth / Toggle helpers
        let rotated = rotate_shared_byok_key(&path).unwrap();
        assert_ne!(rotated.api_key, repaired.api_key);
        assert_eq!(rotated.api_key.len(), 69);

        assert!(set_shared_byok_basic_auth(&path, "", "pw").is_err());
        assert!(set_shared_byok_basic_auth(&path, "bad:user", "pw").is_err());
        assert!(set_shared_byok_basic_auth(&path, "admin", "").is_err());
        let with_basic = set_shared_byok_basic_auth(&path, " admin ", "hunter2").unwrap();
        assert_eq!(with_basic.username, "admin");
        assert!(with_basic.has_basic_auth());
        assert!(verify_byok_password("hunter2", &with_basic.password_hash));

        let cleared = clear_shared_byok_basic_auth(&path).unwrap();
        assert!(!cleared.has_basic_auth());
        assert!(cleared.username.is_empty());
        assert!(cleared.password_hash.is_empty());

        let toggled_off = set_shared_byok_enabled(&path, false).unwrap();
        assert!(!toggled_off.enabled);
        assert_eq!(toggled_off.api_key, rotated.api_key);

        let mut pool_cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        pool_cfg.shared_byok_config = Some(path.to_string_lossy().to_string());
        assert_eq!(pool_cfg.effective_shared_byok_path(), path);
        let custom_cfg_path = dir.path().join("custom").join("teamclaude.json");
        assert_eq!(pool_cfg.effective_shared_byok_path_for(Some(&custom_cfg_path)), path);

        let plain_cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        let isolated_default = dir.path().join("default-empty");
        assert_eq!(
            resolve_shared_byok_path_in_with_default(
                Some(&plain_cfg),
                Some(&custom_cfg_path),
                None,
                &isolated_default,
            ),
            dir.path().join("custom").join(SHARED_BYOK_FILENAME)
        );
    }

    #[test]
    fn custom_config_dir_reuses_existing_default_shared_byok_file() {
        let dir = tempfile::tempdir().unwrap();
        let default_dir = dir.path().join("default-cfg");
        let custom_dir = dir.path().join("custom-cfg");
        std::fs::create_dir_all(&default_dir).unwrap();
        std::fs::create_dir_all(&custom_dir).unwrap();

        let custom_pool_cfg_path = custom_dir.join("teamclaude.json");
        let default_byok = default_dir.join(SHARED_BYOK_FILENAME);
        let custom_byok = custom_dir.join(SHARED_BYOK_FILENAME);
        let plain_cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);

        // (c) Neither custom dir nor default dir has teamproxy-byok.json: use custom dir
        // (preserves `install --config-dir` / fresh custom install behavior).
        assert_eq!(
            resolve_shared_byok_path_in_with_default(
                Some(&plain_cfg),
                Some(&custom_pool_cfg_path),
                None,
                &default_dir,
            ),
            custom_byok
        );

        // (a) Upgrade from older server: custom dir has no teamproxy-byok.json, but default dir
        // already holds an existing teamproxy-byok.json → reuse it so existing master key stays valid.
        let existing_default = ensure_shared_byok_config(&default_byok).unwrap();
        let resolved_a = resolve_shared_byok_path_in_with_default(
            Some(&plain_cfg),
            Some(&custom_pool_cfg_path),
            None,
            &default_dir,
        );
        assert_eq!(resolved_a, default_byok);
        let ensured_a = ensure_shared_byok_config(&resolved_a).unwrap();
        assert_eq!(
            ensured_a.api_key, existing_default.api_key,
            "upgraded custom-config server must keep existing default master key"
        );
        assert!(
            !custom_byok.exists(),
            "must not generate a second shared BYOK file in custom dir when default already exists"
        );

        // (b) Custom dir already has its own teamproxy-byok.json: prefer custom dir over default.
        let existing_custom = ensure_shared_byok_config(&custom_byok).unwrap();
        assert_ne!(existing_custom.api_key, existing_default.api_key);
        let resolved_b = resolve_shared_byok_path_in_with_default(
            Some(&plain_cfg),
            Some(&custom_pool_cfg_path),
            None,
            &default_dir,
        );
        assert_eq!(resolved_b, custom_byok);

        // (d) Explicit `sharedByokConfig` and `TEAMPROXY_BYOK_CONFIG` still take highest precedence.
        let env_byok = dir.path().join("env-byok.json");
        let explicit_byok = dir.path().join("explicit-byok.json");
        assert_eq!(
            resolve_shared_byok_path_in_with_default(
                Some(&plain_cfg),
                Some(&custom_pool_cfg_path),
                Some(&env_byok.to_string_lossy()),
                &default_dir,
            ),
            env_byok
        );
        let mut cfg_with_explicit = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg_with_explicit.shared_byok_config = Some(explicit_byok.to_string_lossy().to_string());
        assert_eq!(
            resolve_shared_byok_path_in_with_default(
                Some(&cfg_with_explicit),
                Some(&custom_pool_cfg_path),
                Some(&env_byok.to_string_lossy()),
                &default_dir,
            ),
            explicit_byok
        );
    }

    #[test]
    fn save_shared_byok_config_atomic_enforces_0600_and_corrupt_json_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(SHARED_BYOK_FILENAME);

        // 1. Atomic save enforces 0600 secret permissions (on Unix; None on Windows).
        let cfg = SharedByokConfig {
            api_key: generate_byok_api_key(),
            ..SharedByokConfig::default()
        };
        save_shared_byok_config_atomic(&path, &cfg).unwrap();
        if let Some(mode) = teamproxy_platform::file_mode_bits(&path) {
            assert_eq!(mode, 0o600, "shared BYOK config must be 0600, got {mode:#o}");
        }
        let reloaded = load_shared_byok_config(&path).unwrap().unwrap();
        assert_eq!(reloaded.api_key, cfg.api_key);

        // 2. ensure_shared_byok_config on a fresh path also creates a 0600 file.
        let fresh_path = dir.path().join("fresh").join(SHARED_BYOK_FILENAME);
        let initialized = ensure_shared_byok_config(&fresh_path).unwrap();
        assert!(initialized.has_valid_key());
        if let Some(mode) = teamproxy_platform::file_mode_bits(&fresh_path) {
            assert_eq!(mode, 0o600, "initialized shared BYOK config must be 0600, got {mode:#o}");
        }

        // 3. Corrupt teamproxy-byok.json fails closed and is never silently overwritten.
        for corrupt in ["{ not valid json", "", "[]"] {
            let bad_path = dir.path().join("corrupt-byok.json");
            std::fs::write(&bad_path, corrupt).unwrap();
            assert!(
                load_shared_byok_config(&bad_path).is_err(),
                "load_shared_byok_config must fail on corrupt payload: {corrupt:?}"
            );
            assert!(
                ensure_shared_byok_config(&bad_path).is_err(),
                "ensure_shared_byok_config must fail on corrupt payload: {corrupt:?}"
            );
            assert!(
                rotate_shared_byok_key(&bad_path).is_err(),
                "rotate_shared_byok_key must fail on corrupt payload: {corrupt:?}"
            );
            assert_eq!(
                std::fs::read_to_string(&bad_path).unwrap(),
                corrupt,
                "corrupt file must be preserved untouched on error"
            );
        }
    }

    #[test]
    fn normalize_with_shared_and_three_auth_methods() {
        let hash = HASH_SUPERSECRET.to_string();
        let shared_key = generate_byok_api_key();
        let pool_key = generate_byok_api_key();

        let shared = SharedByokConfig {
            enabled: true,
            api_key: shared_key.clone(),
            username: "teamuser".to_string(),
            password_hash: hash,
            prefix: "/byok".to_string(),
            min_usable_accounts: 1,
            max_concurrent: 4,
            extra: Default::default(),
        };

        // 1. Pool has no `byok` section -> shared default ON
        let norm_default = normalize_byok_config_with_shared(None, Some(&shared));
        assert!(norm_default.enabled);
        assert!(norm_default.shared_enabled);
        assert!(norm_default.basic_auth_enabled);
        assert_eq!(norm_default.api_key, shared_key);
        assert_eq!(norm_default.shared_api_key, shared_key);
        assert_eq!(norm_default.min_usable_accounts, 1);
        assert_eq!(norm_default.max_concurrent, 4);

        // 2. Explicit pool `enabled: false` is respected
        let pool_off = ByokConfig {
            enabled: Some(false),
            ..Default::default()
        };
        let norm_pool_off = normalize_byok_config_with_shared(Some(&pool_off), Some(&shared));
        assert!(!norm_pool_off.enabled);

        // 3. Explicit shared `enabled: false` disables pools without explicit override
        let mut shared_off = shared.clone();
        shared_off.enabled = false;
        let norm_shared_off = normalize_byok_config_with_shared(None, Some(&shared_off));
        assert!(!norm_shared_off.enabled);

        // 4. Explicit pool `enabled: true` with its own key + shared -> all 3 auth methods work
        let pool_on = ByokConfig {
            enabled: Some(true),
            api_key: Some(pool_key.clone()),
            ..Default::default()
        };
        let norm_both = normalize_byok_config_with_shared(Some(&pool_on), Some(&shared));
        assert!(norm_both.enabled);
        assert_eq!(norm_both.api_key, pool_key);
        assert_eq!(norm_both.pool_api_key, pool_key);
        assert_eq!(norm_both.shared_api_key, shared_key);
        assert!(norm_both.basic_auth_enabled);

        // (a) Shared master key via x-api-key
        let mut h_shared = HeaderMap::new();
        h_shared.insert("x-api-key", shared_key.parse().unwrap());
        assert!(verify_byok_request_auth(&h_shared, &norm_both));

        // (b) Pool key via Authorization: Bearer
        let mut h_pool = HeaderMap::new();
        h_pool.insert(
            http::header::AUTHORIZATION,
            format!("bearer {pool_key}").parse().unwrap(),
        );
        assert!(verify_byok_request_auth(&h_pool, &norm_both));

        // (c) HTTP Basic Auth
        let basic_val = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("teamuser:supersecret")
        );
        let mut h_basic = HeaderMap::new();
        h_basic.insert(http::header::AUTHORIZATION, basic_val.parse().unwrap());
        assert!(verify_byok_request_auth(&h_basic, &norm_both));

        // (d) Wrong key rejected, disabled config rejects all
        let mut h_bad = HeaderMap::new();
        h_bad.insert("x-api-key", "byok-wrong-00000000000000000000".parse().unwrap());
        assert!(!verify_byok_request_auth(&h_bad, &norm_both));
        assert!(!verify_byok_request_auth(&h_shared, &norm_pool_off));
        assert!(!verify_byok_request_auth(&h_basic, &norm_pool_off));
    }

    #[test]
    fn agy_and_cursor_byok_surface_and_allowlist() {
        // Agy internal RPC path normalization
        assert_eq!(
            match_byok_surface("/byok/v1/v1internal:generateContent", "/byok").as_deref(),
            Some("/v1internal:generateContent")
        );
        assert_eq!(
            match_byok_surface("/byok/v1internal:fetchAvailableModels", "/byok").as_deref(),
            Some("/v1internal:fetchAvailableModels")
        );
        assert_eq!(
            match_byok_surface(
                "/byok/v1/v1/v1internal:streamGenerateContent?alt=sse",
                "/byok"
            )
            .as_deref(),
            Some("/v1internal:streamGenerateContent?alt=sse")
        );

        // Agy allow-list permits valid `/v1internal:<rpc>` and blocks traversal/subpaths
        assert!(is_allowed_byok_upstream_path(
            "/v1internal:generateContent",
            PoolKind::Agy
        ));
        assert!(is_allowed_byok_upstream_path(
            "/v1internal:fetchAvailableModels",
            PoolKind::Agy
        ));
        assert!(is_allowed_byok_upstream_path(
            "/v1internal:streamGenerateContent?alt=sse",
            PoolKind::Agy
        ));
        assert!(!is_allowed_byok_upstream_path(
            "/v1internal:foo/bar",
            PoolKind::Agy
        ));
        assert!(!is_allowed_byok_upstream_path(
            "/v1internal:..",
            PoolKind::Agy
        ));
        assert!(!is_allowed_byok_upstream_path("/v1internal:", PoolKind::Agy));

        // Non-Agy pools block `/v1internal:*`
        for pool in [
            PoolKind::Anthropic,
            PoolKind::Codex,
            PoolKind::Grok,
            PoolKind::Cursor,
            PoolKind::Gateway,
        ] {
            assert!(!is_allowed_byok_upstream_path(
                "/v1internal:generateContent",
                pool
            ));
        }

        // Cursor allows `/v1/models` and `/v1/chat/completions`, blocks internal/control paths
        assert!(is_allowed_byok_upstream_path("/v1/models", PoolKind::Cursor));
        assert!(is_allowed_byok_upstream_path(
            "/v1/chat/completions",
            PoolKind::Cursor
        ));
        assert!(!is_allowed_byok_upstream_path(
            "/teamcursor-lane",
            PoolKind::Cursor
        ));
        assert!(!is_allowed_byok_upstream_path(
            "/v1/teamcursor-lane/foo",
            PoolKind::Cursor
        ));
        assert!(!is_allowed_byok_upstream_path(
            "/openai/v1/models",
            PoolKind::Cursor
        ));
        assert!(!is_allowed_byok_upstream_path(
            "/v1/oauth/token",
            PoolKind::Cursor
        ));
        assert!(!is_allowed_byok_upstream_path(
            "/teamclaude/status",
            PoolKind::Cursor
        ));
    }

    fn shared_with_key(enabled: bool) -> SharedByokConfig {
        SharedByokConfig {
            enabled,
            api_key: generate_byok_api_key(),
            ..SharedByokConfig::default()
        }
    }

    #[test]
    fn pool_byok_enabled_none_inherits_shared_and_rotation_keeps_it() {
        let shared_on = shared_with_key(true);
        let shared_off = shared_with_key(false);

        // A pool `byok` section without `enabled` (e.g. only a prefix or key) inherits shared.
        let inherit = ByokConfig {
            prefix: Some("/byok".to_string()),
            ..Default::default()
        };
        assert_eq!(inherit.enabled, None);
        assert!(normalize_byok_config_with_shared(Some(&inherit), Some(&shared_on)).enabled);
        assert!(!normalize_byok_config_with_shared(Some(&inherit), Some(&shared_off)).enabled);
        // Only an explicit `Some(false)` turns the pool off while shared is on.
        let off = ByokConfig {
            enabled: Some(false),
            ..Default::default()
        };
        assert!(!normalize_byok_config_with_shared(Some(&off), Some(&shared_on)).enabled);

        // Rotation on a pool that never had a `byok` section must not write `enabled: false`.
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        assert!(cfg.byok.is_none());
        let rotated = rotate_byok_key(&mut cfg);
        assert_eq!(cfg.byok.as_ref().unwrap().enabled, None);
        let norm = normalize_byok_config_with_shared(cfg.byok.as_ref(), Some(&shared_on));
        assert!(norm.enabled);
        assert_eq!(norm.pool_api_key, rotated);
        // Rotation preserves an explicit `Some(true)` as well.
        enable_byok(&mut cfg);
        rotate_byok_key(&mut cfg);
        assert_eq!(cfg.byok.as_ref().unwrap().enabled, Some(true));

        // Serialization omits an inherited flag and round-trips explicit ones.
        let json = serde_json::to_value(&inherit).unwrap();
        assert!(json.get("enabled").is_none());
        let parsed: ByokConfig = serde_json::from_str(r#"{"enabled":false}"#).unwrap();
        assert_eq!(parsed.enabled, Some(false));
        let parsed: ByokConfig = serde_json::from_str(r#"{"apiKey":"x"}"#).unwrap();
        assert_eq!(parsed.enabled, None);
        assert!(inherit.is_enabled(true));
        assert!(!inherit.is_enabled(false));
        assert!(!off.is_enabled(true));
    }

    #[test]
    fn byok_allowlist_blocks_encoded_fragment_and_trailing_slash_bypasses() {
        for pool in [PoolKind::Anthropic, PoolKind::Codex, PoolKind::Cursor] {
            for blocked in [
                "/v1/oauth/token/",
                "/v1/oauth/token//",
                "/v1//oauth/token",
                "/v1/%6fauth/token",
                "/v1/%6Fauth/token",
                "/v1/oauth%2ftoken",
                "/v1/oauth%2Ftoken",
                "/v1/oauth%5ctoken",
                "/v1/oauth\\token",
                "/v1/messages#frag",
                "/v1/messages%23frag",
                "/v1/messages%3fx=1",
                "/v1/%63ode/",
                "/v1/%63ode",
                "/v1/code",
                "/v1/code/sessions",
                "/v1/%2e%2e/teamclaude/status",
                "/v1/%2E/messages",
                "/v1/messages%",
                "/v1/messages%zz",
                "/v1/messages%00",
            ] {
                assert!(
                    !is_allowed_byok_upstream_path(blocked, pool),
                    "{blocked} must be blocked for {pool:?}"
                );
            }
            assert!(is_allowed_byok_upstream_path("/v1/messages?beta=true", pool));
            assert!(is_allowed_byok_upstream_path("/v1/messages/", pool));
            assert!(is_allowed_byok_upstream_path("/v1/messages?q=a%2fb", pool));
        }
        assert!(!is_allowed_byok_upstream_path("/v1/%74eamcursor-lane", PoolKind::Cursor));
        assert!(!is_allowed_byok_upstream_path("/v1/teamcursor-lane/", PoolKind::Cursor));
        assert!(has_unsafe_segments("/v1/a%2fb"));
        assert!(has_unsafe_segments("/v1/a#b"));
        assert!(!has_unsafe_segments("/v1/messages?x=%2f"));
        assert_eq!(
            canonical_byok_pathname("/v1//%6fauth/token/?a=b").as_deref(),
            Some("/v1/oauth/token")
        );
    }

    #[test]
    fn byok_pathname_rejects_double_encoding_and_matrix_parameters() {
        for unsafe_path in [
            "/v1/%252e%252e/teamclaude/status",
            "/v1/%252E%252E/x",
            "/v1/messages%2525",
            "/v1/%25/x",
            "/v1/messages;a=1",
            "/v1/messages%3ba=1",
            "/v1/oauth;x/token",
            "/v1/%3B",
        ] {
            assert_eq!(canonical_byok_pathname(unsafe_path), None, "{unsafe_path}");
            assert!(has_unsafe_segments(unsafe_path), "{unsafe_path}");
            for pool in PoolKind::ALL {
                assert!(!is_allowed_byok_upstream_path(unsafe_path, pool), "{unsafe_path} {pool:?}");
            }
        }
        // The query is not part of the pathname: `%`/`;` there stay allowed.
        assert_eq!(
            canonical_byok_pathname("/v1/messages?q=%25;x").as_deref(),
            Some("/v1/messages")
        );
        assert!(is_allowed_byok_upstream_path("/v1/messages?q=%2525;a", PoolKind::Anthropic));
    }

    #[test]
    fn byok_allowlist_is_case_insensitive_and_blocks_whole_oauth_subtree() {
        for pool in PoolKind::ALL {
            for blocked in [
                "/v1/oauth",
                "/v1/oauth/",
                "/v1/oauth/token",
                "/v1/oauth/authorize",
                "/v1/oauth/revoke/x",
                "/v1/OAuth/token",
                "/V1/OAUTH/TOKEN",
                "/v1/%4fauth/token",
                "/v1/Code/sessions",
                "/V1/CODE",
                "/TeamClaude/status",
                "/TEAMPROXY/status",
            ] {
                assert!(!is_allowed_byok_upstream_path(blocked, pool), "{blocked} {pool:?}");
            }
            // Siblings that merely share a prefix are ordinary API paths.
            assert!(is_allowed_byok_upstream_path("/v1/oauthx", pool), "{pool:?}");
            assert!(is_allowed_byok_upstream_path("/v1/codex/x", pool), "{pool:?}");
            assert!(is_allowed_byok_upstream_path("/V1/messages", pool), "{pool:?}");
        }
        assert!(!is_allowed_byok_upstream_path("/v1/TeamCursor-Lane/x", PoolKind::Cursor));
        assert!(!is_allowed_byok_upstream_path("/V1/teamcursor-lane", PoolKind::Cursor));
    }

    #[test]
    fn reserved_segments_cover_every_pool_and_ignore_case() {
        for seg in [
            "v1",
            "teamclaude",
            "teamproxy",
            "teamcodex",
            "teamagy",
            "teamgrok",
            "teamcursor",
            "teambuild",
            "teamgateway",
            "teamcursor-lane",
            "TeamCodex",
            "V1",
            "TEAMPROXY",
        ] {
            assert_eq!(normalize_prefix(Some(seg)), None, "{seg}");
            assert_eq!(normalize_prefix(Some(&format!("/{seg}/x"))), None, "{seg}");
        }
        assert_eq!(normalize_prefix(Some("/byok")).as_deref(), Some("/byok"));
        assert_eq!(normalize_prefix(Some("teamcodexish")).as_deref(), Some("/teamcodexish"));

        // A `/v1`-terminated prefix never `/v1`-prefixes a pool control path, in any case.
        let p = "/byok/v1";
        for (raw, expected) in [
            ("/byok/v1/teamcodex/status", "/teamcodex/status"),
            ("/byok/v1/TeamAgy/status", "/TeamAgy/status"),
            ("/byok/v1/teamgrok/status", "/teamgrok/status"),
            ("/byok/v1/teambuild/status", "/teambuild/status"),
            ("/byok/v1/teamcursor/status", "/teamcursor/status"),
            ("/byok/v1/teamgateway/status", "/teamgateway/status"),
            ("/byok/v1/TEAMCURSOR-LANE/x", "/TEAMCURSOR-LANE/x"),
            ("/byok/v1/OAuth/token", "/OAuth/token"),
            ("/byok/v1/API/oauth/validate", "/API/oauth/validate"),
        ] {
            assert_eq!(match_byok_surface(raw, p).as_deref(), Some(expected), "{raw}");
            for pool in PoolKind::ALL {
                assert!(!is_allowed_byok_upstream_path(expected, pool), "{raw} {pool:?}");
            }
        }
    }

    #[test]
    fn byok_key_extraction_uses_the_shared_bearer_rule() {
        let mut h = HeaderMap::new();
        h.append(http::header::AUTHORIZATION, "bearer\tk-tab".parse().unwrap());
        h.append(http::header::AUTHORIZATION, "  BEARER  k-space ".parse().unwrap());
        h.append(http::header::AUTHORIZATION, "Basic dXNlcjpwYXNz".parse().unwrap());
        h.append(http::header::AUTHORIZATION, "Bearer   ".parse().unwrap());
        assert_eq!(extract_bearer_or_api_keys(&h), vec!["k-tab", "k-space"]);
    }

    #[test]
    fn json_content_type_needs_exactly_one_json_value() {
        let with = |values: &[&str]| {
            let mut h = HeaderMap::new();
            for v in values {
                h.append(http::header::CONTENT_TYPE, v.parse().unwrap());
            }
            is_json_content_type(&h)
        };
        assert!(with(&["application/json"]));
        assert!(with(&["Application/JSON; charset=utf-8"]));
        assert!(!with(&[]));
        assert!(!with(&["text/plain"]));
        assert!(!with(&["application/json-patch+json"]));
        // A repeated Content-Type is ambiguous, whichever value comes first.
        assert!(!with(&["application/json", "text/plain"]));
        assert!(!with(&["text/plain", "application/json"]));
    }

    #[test]
    fn agy_byok_rpc_allowlist_admits_inference_only() {
        for rpc in ["generateContent", "streamGenerateContent", "countTokens", "fetchAvailableModels"] {
            let path = format!("/v1internal:{rpc}");
            assert!(is_allowed_byok_upstream_path(&path, PoolKind::Agy), "{rpc}");
            assert!(
                is_allowed_byok_upstream_path(&format!("{path}?alt=sse"), PoolKind::Agy),
                "{rpc}"
            );
            for pool in PoolKind::ALL.into_iter().filter(|p| *p != PoolKind::Agy) {
                assert!(!is_allowed_byok_upstream_path(&path, pool), "{rpc} {pool:?}");
            }
        }
        for blocked in [
            "/v1internal:loadCodeAssist",
            "/v1internal:onboardUser",
            "/v1internal:writeTrajectoryAcls",
            "/v1internal:retrieveUserQuotaSummary",
            "/v1internal:LOADCODEASSIST",
            "/V1INTERNAL:onboardUser",
            "/v1internal:generateContentX",
            "/v1internal:generateContent:x",
            "/v1internal:generateContent/x",
            "/v1internal:%6coadCodeAssist",
        ] {
            assert!(!is_allowed_byok_upstream_path(blocked, PoolKind::Agy), "{blocked}");
        }
        // Normalized from the unified base URL, the account RPC still fails the allow-list.
        let routed = match_byok_surface("/byok/v1/v1internal:loadCodeAssist", "/byok").unwrap();
        assert_eq!(routed, "/v1internal:loadCodeAssist");
        assert!(!is_allowed_byok_upstream_path(&routed, PoolKind::Agy));
    }

    #[test]
    fn v1_terminated_prefix_keeps_plain_v1_endpoints_and_blocks_control_paths() {
        let p = "/byok/v1";
        assert_eq!(match_byok_surface("/byok/v1/threads", p).as_deref(), Some("/v1/threads"));
        assert_eq!(
            match_byok_surface("/byok/v1/assistants/a1?limit=2", p).as_deref(),
            Some("/v1/assistants/a1?limit=2")
        );
        assert_eq!(match_byok_surface("/byok/v1/messages", p).as_deref(), Some("/v1/messages"));
        assert_eq!(match_byok_surface("/byok/v1/v1/messages", p).as_deref(), Some("/v1/messages"));
        assert_eq!(
            match_byok_surface("/byok/v1/v1internal:generateContent", p).as_deref(),
            Some("/v1internal:generateContent")
        );
        assert!(is_allowed_byok_upstream_path(
            &match_byok_surface("/byok/v1/threads", p).unwrap(),
            PoolKind::Codex
        ));
        for blocked in [
            "/byok/v1/teamclaude/status",
            "/byok/v1/teamproxy/status",
            "/byok/v1/oauth/token",
            "/byok/v1/api/oauth/validate",
            "/byok/v1/openai/v1/models",
            "/byok/v1/teamcursor-lane/x",
            "/byok/v1/v1/oauth/token",
        ] {
            let canonical = match_byok_surface(blocked, p).unwrap();
            assert!(
                !is_allowed_byok_upstream_path(&canonical, PoolKind::Cursor),
                "{blocked} -> {canonical} must stay blocked"
            );
        }
        // A `/byok` prefix leaves non-AI bare paths unprefixed (blocked) as before.
        assert_eq!(match_byok_surface("/byok/threads", "/byok").as_deref(), Some("/threads"));
    }

    // Stored hashes at the minimum accepted work factor (100_000), each computed independently with
    // Python `hashlib.pbkdf2_hmac("sha256", password, salt, 100000)`.
    const HASH_PA_SS_WORD: &str = "pbkdf2-sha256$100000$42424242424242424242424242424242$7240a04ed798a9a7235252cc431cfbd273753a9d37ecf16f9e22f902d62a13d9";
    const HASH_SUPERSECRET: &str = "pbkdf2-sha256$100000$11111111111111111111111111111111$348619c5a2feb3730ed39c00cdc5a916bb374a04ed91366e269363bc9ed89b10";
    const HASH_RIGHT: &str = "pbkdf2-sha256$100000$24242424242424242424242424242424$02a994ee5a363a8c8b08bac5f93d488e34359d834ddf0beca39df23b86c5e6fc";

    /// Basic Auth config for user `alice` whose password is `right` ([`HASH_RIGHT`]).
    fn alice_basic_cfg() -> NormalizedByokConfig {
        let mut cfg = NormalizedByokConfig::disabled(None);
        cfg.enabled = true;
        cfg.basic_auth_enabled = true;
        cfg.username = "alice".to_string();
        cfg.password_hash = HASH_RIGHT.to_string();
        cfg
    }

    fn basic_header(user: &str, pass: &str) -> http::HeaderValue {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
        )
        .parse()
        .unwrap()
    }

    #[test]
    fn basic_auth_checks_only_the_first_valid_basic_header() {
        let cfg = alice_basic_cfg();
        // Many stacked wrong Basic headers followed by the right one: only the first is checked.
        let mut stacked = HeaderMap::new();
        for _ in 0..50 {
            stacked.append(http::header::AUTHORIZATION, basic_header("alice", "wrong"));
        }
        stacked.append(http::header::AUTHORIZATION, basic_header("alice", "right"));
        assert!(!verify_byok_basic_auth(&stacked, &cfg.username, &cfg.password_hash));
        assert!(!verify_byok_request_auth(&stacked, &cfg));

        // Non-Basic / malformed headers before the first valid Basic header are skipped.
        let mut mixed = HeaderMap::new();
        mixed.append(http::header::AUTHORIZATION, "Bearer nope".parse().unwrap());
        mixed.append(http::header::AUTHORIZATION, "Basic !!!".parse().unwrap());
        mixed.append(http::header::AUTHORIZATION, basic_header("alice", "right"));
        assert!(verify_byok_request_auth(&mixed, &cfg));
        assert_eq!(
            first_basic_credentials(&mixed),
            Some(("alice".to_string(), "right".to_string()))
        );
    }

    #[tokio::test]
    async fn async_auth_offloads_basic_and_matches_sync_result() {
        let _serial = PBKDF2_SLOT_TESTS.lock().await;
        let mut cfg = alice_basic_cfg();
        cfg.shared_api_key = generate_byok_api_key();

        let mut ok = HeaderMap::new();
        ok.append(http::header::AUTHORIZATION, basic_header("alice", "right"));
        assert!(verify_byok_request_auth_async(&ok, &cfg).await);

        let mut bad = HeaderMap::new();
        bad.append(http::header::AUTHORIZATION, basic_header("alice", "wrong"));
        bad.append(http::header::AUTHORIZATION, basic_header("alice", "right"));
        assert!(!verify_byok_request_auth_async(&bad, &cfg).await);

        let mut key = HeaderMap::new();
        key.insert("x-api-key", cfg.shared_api_key.parse().unwrap());
        assert!(verify_byok_request_auth_async(&key, &cfg).await);

        let mut disabled = cfg.clone();
        disabled.enabled = false;
        assert!(!verify_byok_request_auth_async(&ok, &disabled).await);
    }

    #[test]
    fn enable_byok_leaves_min_usable_accounts_unset_to_inherit_shared() {
        for pool in [PoolKind::Anthropic, PoolKind::Codex, PoolKind::Gateway] {
            let mut cfg = TeamProxyConfig::create_default(pool);
            let res = enable_byok(&mut cfg);
            assert_eq!(res.min_usable_accounts, DEFAULT_MIN_USABLE_ACCOUNTS);
            let byok = cfg.byok.as_ref().expect("byok section created");
            assert_eq!(byok.min_usable_accounts, None);

            // Serialized pool config omits `minUsableAccounts` so shared config governs it.
            let serialized = serde_json::to_value(byok).unwrap();
            assert!(serialized.get("minUsableAccounts").is_none());

            // Inherits default shared setting (1) and custom shared setting (3).
            let shared_default = shared_with_key(true);
            let norm_default =
                normalize_byok_config_with_shared(cfg.byok.as_ref(), Some(&shared_default));
            assert_eq!(norm_default.min_usable_accounts, 1);
            assert!(admit_byok(1, 0, &norm_default).ok);

            let mut shared_custom = shared_with_key(true);
            shared_custom.min_usable_accounts = 3;
            let norm_custom =
                normalize_byok_config_with_shared(cfg.byok.as_ref(), Some(&shared_custom));
            assert_eq!(norm_custom.min_usable_accounts, 3);
            assert!(!admit_byok(2, 0, &norm_custom).ok);
            assert!(admit_byok(3, 0, &norm_custom).ok);
        }
    }

    #[test]
    fn enable_byok_clears_legacy_min_usable_accounts_while_read_honors_it_and_preserves_extra() {
        let legacy_key = generate_byok_api_key();
        let raw = json!({
            "proxy": { "port": 3456 },
            "accounts": [],
            "byok": {
                "enabled": true,
                "prefix": "/byok",
                "apiKey": legacy_key,
                "minUsableAccounts": 2,
                "customFlag": "keep-me",
                "nestedExtra": { "version": 1 }
            }
        });
        let mut cfg: TeamProxyConfig = serde_json::from_value(raw).unwrap();
        let shared_default = shared_with_key(true);
        assert_eq!(shared_default.min_usable_accounts, 1);

        // Read-only normalization still honors the explicit per-pool `minUsableAccounts: 2`.
        assert_eq!(cfg.byok.as_ref().unwrap().min_usable_accounts, Some(2));
        let norm_before =
            normalize_byok_config_with_shared(cfg.byok.as_ref(), Some(&shared_default));
        assert_eq!(norm_before.min_usable_accounts, 2);
        let denied = admit_byok(1, 0, &norm_before);
        assert!(!denied.ok);
        assert_eq!(denied.reason, Some("headroom"));
        assert!(admit_byok(2, 0, &norm_before).ok);

        // Explicit `byok on` (`enable_byok`) clears the stale override back to shared inheritance
        // while preserving existing key and unknown `extra` fields.
        let res = enable_byok(&mut cfg);
        assert!(res.enabled);
        assert!(!res.generated);
        assert_eq!(res.api_key, legacy_key);
        assert_eq!(res.min_usable_accounts, DEFAULT_MIN_USABLE_ACCOUNTS);
        let byok = cfg.byok.as_ref().unwrap();
        assert_eq!(byok.min_usable_accounts, None);
        assert_eq!(byok.extra.get("customFlag"), Some(&json!("keep-me")));
        assert_eq!(byok.extra.get("nestedExtra"), Some(&json!({ "version": 1 })));

        let norm_after =
            normalize_byok_config_with_shared(cfg.byok.as_ref(), Some(&shared_default));
        assert_eq!(norm_after.min_usable_accounts, 1);
        assert!(admit_byok(1, 0, &norm_after).ok);

        // Round-trip serialization drops `minUsableAccounts` and keeps `extra`.
        let saved = serde_json::to_value(&cfg).unwrap();
        assert!(saved["byok"].get("minUsableAccounts").is_none());
        assert_eq!(saved["byok"]["customFlag"], "keep-me");
        assert_eq!(saved["byok"]["nestedExtra"]["version"], 1);
    }
}
