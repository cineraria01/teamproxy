//! Configuration schema, 5-pool path resolution, atomic persistence, cross-process locking,
//! and account identity / import helpers. 100% bidirectionally compatible with existing JSON files.

use crate::lifecycle::{check_reauth_identity, LoginIdentity, ReauthIdentity};
use crate::providers::RefreshedTokens;
use crate::subscription::SubscriptionCancellation;
use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_TOKEN_REFRESH_INTERVAL_MS: u64 = 300_000;
pub const MIN_TOKEN_REFRESH_INTERVAL_MS: u64 = 60_000;
pub const DEFAULT_CONTINUITY_MAX_WAIT_MS: u64 = 15 * 60 * 1000;
pub const DEFAULT_SWITCH_THRESHOLD: f64 = 0.99;
pub const DEFAULT_MAX_CONCURRENT_PER_ACCOUNT: usize = 20;
pub const DEFAULT_OVERFLOW_QUEUE_TIMEOUT_MS: u64 = 15_000;
pub const DEFAULT_OVERFLOW_QUEUE_MAX_DEPTH: usize = 256;
pub const DEFAULT_MAX_REQUEST_BYTES: usize = 33_554_432;
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_WARMUP_INTERVAL_MS: u64 = 300_000;
pub const DEFAULT_QUOTA_MAX_AGE_MS: u64 = 900_000;
pub const DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_STREAM_IDLE_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_STREAM_TOTAL_TIMEOUT_MS: u64 = 900_000;
pub const MAX_ACCOUNT_NAME_CHARS: usize = 64;

/// The six isolated account pools supported by teamproxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PoolKind {
    Anthropic,
    Codex,
    Agy,
    Grok,
    Cursor,
    Gateway,
}

impl PoolKind {
    pub const ALL: [PoolKind; 6] = [
        PoolKind::Anthropic,
        PoolKind::Codex,
        PoolKind::Agy,
        PoolKind::Grok,
        PoolKind::Cursor,
        PoolKind::Gateway,
    ];

    pub fn from_str_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "anthropic" | "claude" | "teamclaude" => Some(Self::Anthropic),
            "codex" | "teamcodex" => Some(Self::Codex),
            "agy" | "antigravity" | "teamagy" => Some(Self::Agy),
            "grok" | "teamgrok" => Some(Self::Grok),
            "cursor" | "build" | "teambuild" | "teamcursor" => Some(Self::Cursor),
            "gateway" | "teamgateway" | "gw" | "openrouter" | "opengateway" => Some(Self::Gateway),
            _ => None,
        }
    }

    pub fn as_provider_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Grok => "grok",
            Self::Cursor => "cursor",
            Self::Gateway => "gateway",
        }
    }

    /// Pool key used in `/teamproxy/status`, remote ports, and install flags.
    pub fn pool_key(self) -> &'static str {
        match self {
            Self::Anthropic => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Grok => "grok",
            Self::Cursor => "cursor",
            Self::Gateway => "gateway",
        }
    }

    pub fn cli_name(self) -> &'static str {
        match self {
            Self::Anthropic => "teamclaude",
            Self::Codex => "teamcodex",
            Self::Agy => "teamagy",
            Self::Grok => "teamgrok",
            Self::Cursor => "teambuild",
            Self::Gateway => "teamgateway",
        }
    }

    pub fn display_title(self) -> &'static str {
        match self {
            Self::Anthropic => "TeamClaude",
            Self::Codex => "TeamCodex",
            Self::Agy => "TeamAgy",
            Self::Grok => "TeamGrok",
            Self::Cursor => "TeamBuild",
            Self::Gateway => "TeamGateway",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Self::Anthropic => 3456,
            Self::Codex => 3457,
            Self::Agy => 3458,
            Self::Grok => 3459,
            Self::Cursor => 3460,
            Self::Gateway => 3461,
        }
    }

    pub fn default_remote_port(self) -> u16 {
        match self {
            Self::Anthropic => 8456,
            Self::Codex => 8457,
            Self::Agy => 8458,
            Self::Grok => 8459,
            Self::Cursor => 8460,
            Self::Gateway => 8461,
        }
    }

    pub fn default_upstream(self) -> &'static str {
        match self {
            Self::Anthropic => "https://api.anthropic.com",
            Self::Codex => "https://chatgpt.com/backend-api/codex",
            Self::Agy => "https://daily-cloudcode-pa.googleapis.com",
            Self::Grok => "https://cli-chat-proxy.grok.com",
            Self::Cursor => "https://api2.cursor.sh",
            Self::Gateway => "https://openrouter.ai/api",
        }
    }

    pub fn is_dedicated(self) -> bool {
        matches!(self, Self::Agy | Self::Grok | Self::Cursor | Self::Gateway)
    }

    /// Default config file stem (`teamclaude`, `teamcodex`, `teamagy`, `teamgrok`, `teambuild`).
    pub fn config_stem(self) -> &'static str {
        self.cli_name()
    }

    /// Legacy config file stem if renamed (`teambuild` -> `teamcursor`).
    pub fn legacy_config_stem(self) -> Option<&'static str> {
        match self {
            Self::Cursor => Some("teamcursor"),
            _ => None,
        }
    }
}

/// Resolve `<dir>/<stem>.json`, falling back to `teamcursor.json` while only the old file exists.
pub fn pool_config_path(dir: &Path, pool: PoolKind) -> PathBuf {
    let primary = dir.join(format!("{}.json", pool.config_stem()));
    if let Some(old_stem) = pool.legacy_config_stem() {
        let legacy = dir.join(format!("{old_stem}.json"));
        if !primary.exists() && legacy.exists() {
            return legacy;
        }
    }
    primary
}

/// Resolve the active configuration path honoring `TEAMCLAUDE_CONFIG`, `XDG_CONFIG_HOME`,
/// and `TEAMCLAUDE_PROVIDER` (or an explicit pool override).
pub fn get_config_path(pool_override: Option<PoolKind>) -> PathBuf {
    if let Ok(explicit) = std::env::var("TEAMCLAUDE_CONFIG") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return teamproxy_platform::expand_tilde(trimmed);
        }
    }
    let pool = pool_override
        .or_else(|| {
            std::env::var("TEAMCLAUDE_PROVIDER")
                .ok()
                .and_then(|v| PoolKind::from_str_loose(&v))
        })
        .unwrap_or(PoolKind::Anthropic);
    let dir = teamproxy_platform::default_config_dir();
    pool_config_path(&dir, pool)
}

/// The shared BYOK file a set of pool servers opens, by the servers' own rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedByokLocation {
    /// Every readable pool config resolves to this file (with none, the default-config answer).
    One(PathBuf),
    /// The pool configs resolve to different files: `(pool, file)` per readable config, in order.
    Split(Vec<(PoolKind, PathBuf)>),
}

impl SharedByokLocation {
    /// The file `pool`'s server opens: its own entry when split, else the agreed one.
    pub fn path_for(&self, pool: PoolKind) -> PathBuf {
        match self {
            Self::One(path) => path.clone(),
            Self::Split(per_pool) => per_pool
                .iter()
                .find(|(p, _)| *p == pool)
                .map(|(_, path)| path.clone())
                .unwrap_or_else(|| TeamProxyConfig::create_default(pool).effective_shared_byok_path()),
        }
    }
}

/// Where the servers of the pool configs `configs` keep the shared BYOK file: each existing,
/// readable config's own [`TeamProxyConfig::effective_shared_byok_path`] — exactly what a pool
/// server opens (`sharedByokConfig` → `TEAMPROXY_BYOK_CONFIG` → default config dir). A file
/// next to the configs is never picked up for being there. Configs that are missing or cannot
/// be read are left out; with none left, a default config's answer. Reads only.
pub fn shared_byok_location_for_configs(configs: &[(PoolKind, PathBuf)]) -> SharedByokLocation {
    let per_pool: Vec<(PoolKind, PathBuf)> = configs
        .iter()
        .filter_map(|(pool, path)| match load_config_readonly(path) {
            Ok(Some(cfg)) => Some((*pool, cfg.effective_shared_byok_path())),
            _ => None,
        })
        .collect();
    match per_pool.first() {
        None => SharedByokLocation::One(
            TeamProxyConfig::create_default(PoolKind::Anthropic).effective_shared_byok_path(),
        ),
        Some((_, first)) if per_pool.iter().all(|(_, p)| p == first) => {
            SharedByokLocation::One(first.clone())
        }
        Some(_) => SharedByokLocation::Split(per_pool),
    }
}

/// [`shared_byok_location_for_configs`] of every pool config in `dir`
/// (`install --config-dir` / `doctor --config-dir`).
pub fn shared_byok_path_for_dir(dir: &Path) -> SharedByokLocation {
    let configs: Vec<(PoolKind, PathBuf)> =
        PoolKind::ALL.iter().map(|&pool| (pool, pool_config_path(dir, pool))).collect();
    shared_byok_location_for_configs(&configs)
}

/// The last step of the shared BYOK path rule ([`TeamProxyConfig::effective_shared_byok_path`]):
/// `<default config dir>/teamproxy-byok.json`, the file a pool server opens when neither
/// `sharedByokConfig` nor `TEAMPROXY_BYOK_CONFIG` names one (an OS service teamproxy registers
/// never carries the variable).
pub fn default_shared_byok_path() -> PathBuf {
    teamproxy_platform::default_config_dir().join(crate::byok::SHARED_BYOK_FILENAME)
}

/// `sharedByokConfig` when it is a relative path. The server resolves it against its own working
/// dir (launchd `/`, systemd home) and a CLI or GUI against its current dir, so the two would
/// open different files; callers that create or write the file refuse it.
pub fn relative_shared_byok_config(cfg: &TeamProxyConfig) -> Option<&str> {
    cfg.shared_byok_config
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty() && teamproxy_platform::expand_tilde(raw).is_relative())
}

fn replace_json_suffix(config_path: &Path, suffix: &str) -> PathBuf {
    let raw = config_path.to_string_lossy();
    let stem = raw.strip_suffix(".json").unwrap_or(&raw);
    PathBuf::from(format!("{stem}{suffix}"))
}

pub fn get_server_state_path(config_path: &Path) -> PathBuf {
    replace_json_suffix(config_path, ".server.json")
}

pub fn get_quota_cache_path(config_path: &Path) -> PathBuf {
    replace_json_suffix(config_path, ".quota.json")
}

pub fn get_event_log_path(config_path: &Path) -> PathBuf {
    replace_json_suffix(config_path, ".events.log")
}

/// Dedicated-pool config mismatch rule (identical to `poolConfigMismatch` in `src/index.js`).
/// Dedicated modes (`agy`, `grok`, `cursor`, `gateway`) accept an existing file only when it names
/// the same provider; non-dedicated modes (`anthropic`/`codex`) refuse dedicated-pool configs.
pub fn pool_config_mismatch(
    configured_provider: Option<&str>,
    dedicated_mode: Option<PoolKind>,
    config_exists: bool,
) -> bool {
    match dedicated_mode {
        Some(mode) if mode.is_dedicated() => {
            config_exists && configured_provider != Some(mode.as_provider_str())
        }
        _ => PoolKind::ALL
            .iter()
            .any(|p| p.is_dedicated() && configured_provider == Some(p.as_provider_str())),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProxySection {
    /// `0` when omitted: `load_config` resolves it to the pool's default port and
    /// `TeamProxyConfig::effective_port` treats `0` the same way. An in-memory `0` passed straight
    /// to `start_proxy_server` still asks the OS for an ephemeral port.
    #[serde(default)]
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_no_accounts: Option<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ByokConfig {
    /// `None` inherits the shared `teamproxy-byok.json` `enabled` flag; only an explicit
    /// `Some(false)` turns this pool's BYOK surface off, and `Some(true)` forces it on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_local_without_key: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_usable_accounts: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<usize>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ByokConfig {
    /// Effective per-pool BYOK switch: an explicit `enabled` wins, otherwise the shared
    /// `teamproxy-byok.json` `enabled` flag (`shared_enabled`) is inherited.
    pub fn is_enabled(&self, shared_enabled: bool) -> bool {
        self.enabled.unwrap_or(shared_enabled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RemoteConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default)]
    pub allow_logins: Vec<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteClientConfig {
    pub url: String,
    pub token: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AccountConfig {
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(rename = "type", default = "default_oauth_type")]
    pub account_type: String, // "oauth" | "apikey"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_disabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_cancellation: Option<SubscriptionCancellation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_referer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_title: Option<String>,
    /// Gateway only: the request paths this account takes (`["/v1/videos"]`). An account with
    /// some takes nothing else; which account a path goes to is decided in the account manager.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_prefixes: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_oauth_type() -> String {
    "oauth".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TeamProxyConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default)]
    pub proxy: ProxySection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch_threshold: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reeval_interval_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_per_account: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_affinity: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overflow_queue_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overflow_queue_max_depth: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuity_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuity_max_wait_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuity_max_sleep_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_warmup: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup_interval_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_max_age_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_refresh_interval_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_recovery: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_request_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_response_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_response_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_idle_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_total_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_failovers: Option<usize>,
    /// First wait (ms) of the upstream-overload (`529`/`overloaded_error`) retry backoff.
    /// `None` keeps the server's built-in default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overload_backoff_base_ms: Option<u64>,
    /// Upper bound (ms) of one upstream-overload retry wait. `None` keeps the built-in default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overload_backoff_cap_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_fallbacks: Option<HashMap<String, Vec<String>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_weekly_probe_model: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byok: Option<ByokConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_byok_config: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<RemoteClientConfig>,

    // Codex options & test hooks
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_auth_failure_threshold: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_usage_active_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_reset_credits: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_reset_credits_policy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_reset_credits_cooldown_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_reset_credits_reserve: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_reset_credits_timeout_ms: Option<u64>,

    // Endpoint test hooks & provider OAuth overrides
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_token_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_usage_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_profile_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_token_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_revoke_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_upstream: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_token_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_auth_url: Option<String>,
    // Canonical key spelling is the Node-era `agyOAuth…`; `load_config` adopts the Rust 2.0.0~2.0.4 `agyOauth…` spelling.
    #[serde(rename = "agyOAuthClientId", default, skip_serializing_if = "Option::is_none")]
    pub agy_oauth_client_id: Option<String>,
    #[serde(rename = "agyOAuthClientSecret", default, skip_serializing_if = "Option::is_none")]
    pub agy_oauth_client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_usage_active_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grok_upstream: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grok_token_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grok_device_url: Option<String>,
    // Canonical `grokOAuthClientId` (error text, docs); `load_config` adopts the `grokOauthClientId` spelling.
    #[serde(rename = "grokOAuthClientId", default, skip_serializing_if = "Option::is_none")]
    pub grok_oauth_client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grok_client_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_upstream: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_agent_upstream: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_website_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_usage_active_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openrouter_key_url: Option<String>,

    // Lifecycle test hook: the CLI's server start/restart wait limit (ready and stop), in ms.
    // Unset = the product default (`LifecycleTimeouts::default()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_wait_ms: Option<u64>,

    #[serde(default)]
    pub accounts: Vec<AccountConfig>,

    /// Preserves every unknown or legacy top-level config field losslessly.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl TeamProxyConfig {
    /// Create a new default config for the given pool (loopback host, CSPRNG proxy apiKey, BYOK off).
    pub fn create_default(pool: PoolKind) -> Self {
        let mut raw = [0u8; 24];
        rand::rng().fill_bytes(&mut raw);
        let api_key = format!("tc-{}", URL_SAFE_NO_PAD.encode(raw));

        let mut model_fallbacks = HashMap::new();
        if pool == PoolKind::Codex {
            model_fallbacks.insert(
                "gpt-5.6-sol".to_string(),
                vec!["gpt-5.6-terra".to_string()],
            );
        }

        Self {
            provider: Some(pool.as_provider_str().to_string()),
            proxy: ProxySection {
                port: pool.default_port(),
                host: Some("127.0.0.1".to_string()),
                api_key: Some(api_key),
                allow_no_accounts: None,
                extra: Map::new(),
            },
            upstream: Some(pool.default_upstream().to_string()),
            switch_threshold: Some(DEFAULT_SWITCH_THRESHOLD),
            reeval_interval_ms: Some(match pool {
                PoolKind::Grok | PoolKind::Cursor => 0,
                _ => 300_000,
            }),
            max_concurrent_per_account: Some(DEFAULT_MAX_CONCURRENT_PER_ACCOUNT),
            session_affinity: Some(true),
            overflow_queue_timeout_ms: Some(DEFAULT_OVERFLOW_QUEUE_TIMEOUT_MS),
            overflow_queue_max_depth: Some(DEFAULT_OVERFLOW_QUEUE_MAX_DEPTH),
            continuity_mode: Some(pool == PoolKind::Codex),
            continuity_max_wait_ms: Some(DEFAULT_CONTINUITY_MAX_WAIT_MS),
            continuity_max_sleep_ms: Some(30_000),
            active_warmup: Some(pool == PoolKind::Anthropic),
            warmup_interval_ms: Some(match pool {
                PoolKind::Agy | PoolKind::Cursor => 600_000,
                _ => DEFAULT_WARMUP_INTERVAL_MS,
            }),
            quota_max_age_ms: Some(DEFAULT_QUOTA_MAX_AGE_MS),
            token_refresh_interval_ms: Some(DEFAULT_TOKEN_REFRESH_INTERVAL_MS),
            stream_recovery: Some(pool == PoolKind::Anthropic),
            max_request_bytes: Some(DEFAULT_MAX_REQUEST_BYTES),
            max_response_bytes: Some(DEFAULT_MAX_RESPONSE_BYTES),
            upstream_response_timeout_ms: Some(DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_MS),
            stream_idle_timeout_ms: Some(DEFAULT_STREAM_IDLE_TIMEOUT_MS),
            stream_total_timeout_ms: if pool == PoolKind::Anthropic {
                Some(DEFAULT_STREAM_TOTAL_TIMEOUT_MS)
            } else {
                None
            },
            request_body_timeout_ms: Some(30_000),
            rate_limit_failovers: Some(1),
            model_fallbacks: Some(model_fallbacks),
            byok: None,
            codex_reset_credits: Some(false),
            codex_reset_credits_policy: Some("fleet".to_string()),
            codex_reset_credits_cooldown_ms: Some(1_800_000),
            codex_reset_credits_reserve: Some(0),
            codex_reset_credits_timeout_ms: Some(10_000),
            accounts: Vec::new(),
            ..Default::default()
        }
    }

    pub fn pool_kind(&self) -> PoolKind {
        self.provider
            .as_deref()
            .and_then(PoolKind::from_str_loose)
            .unwrap_or(PoolKind::Anthropic)
    }

    pub fn effective_port(&self) -> u16 {
        if self.proxy.port > 0 {
            self.proxy.port
        } else {
            self.pool_kind().default_port()
        }
    }

    pub fn effective_upstream(&self) -> String {
        let pool = self.pool_kind();
        let specific = match pool {
            PoolKind::Agy => self.agy_upstream.as_deref(),
            PoolKind::Grok => self.grok_upstream.as_deref(),
            PoolKind::Cursor => self.cursor_upstream.as_deref(),
            _ => None,
        };
        specific
            .or(self.upstream.as_deref())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| pool.default_upstream())
            .trim_end_matches('/')
            .to_string()
    }

    pub fn effective_switch_threshold(&self) -> f64 {
        self.switch_threshold
            .filter(|v| v.is_finite() && *v > 0.0 && *v <= 1.0)
            .unwrap_or(DEFAULT_SWITCH_THRESHOLD)
    }

    pub fn effective_shared_byok_path(&self) -> PathBuf {
        if let Some(ref explicit) = self.shared_byok_config {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                return teamproxy_platform::expand_tilde(trimmed);
            }
        }
        crate::byok::get_shared_byok_path()
    }

    /// Refuse to start a server with an unusable `proxy.apiKey`: always when it is empty, and —
    /// when the listener is reachable from other hosts ([`is_loopback_bind_host`] is false) —
    /// also when it is a placeholder (`change-me`, `replace`) or shorter than
    /// [`MIN_EXPOSED_PROXY_API_KEY_LENGTH`]. Loopback binds keep accepting short keys.
    pub fn assert_safe_for_server(&self) -> Result<()> {
        let key = self.proxy.api_key.as_deref().unwrap_or("").trim();
        if key.is_empty() {
            return Err(anyhow!("Server startup requires a non-empty proxy.apiKey."));
        }
        let host = self.proxy.host.as_deref();
        if !is_loopback_bind_host(host) && is_weak_exposed_proxy_key(key) {
            return Err(anyhow!(
                "proxy.host {} is reachable from other machines, so proxy.apiKey must be a unique secret of at least {MIN_EXPOSED_PROXY_API_KEY_LENGTH} characters (not a placeholder). Set a strong proxy.apiKey or bind proxy.host to 127.0.0.1.",
                host.map(str::trim).filter(|h| !h.is_empty()).unwrap_or("0.0.0.0")
            ));
        }
        Ok(())
    }
}

/// Minimum `proxy.apiKey` length when the proxy listens beyond loopback.
pub const MIN_EXPOSED_PROXY_API_KEY_LENGTH: usize = 16;

/// True when `proxy.host` binds loopback only (`127.0.0.0/8`, `::1`, `localhost`). An omitted or
/// empty host binds every IPv4 interface, and an unparsable one counts as exposed (fail closed).
pub fn is_loopback_bind_host(host: Option<&str>) -> bool {
    let Some(raw) = host.map(str::trim).filter(|h| !h.is_empty()) else {
        return false;
    };
    if raw.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = raw
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(raw);
    bare.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

fn is_weak_exposed_proxy_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    key.chars().count() < MIN_EXPOSED_PROXY_API_KEY_LENGTH
        || lower.contains("change-me")
        || lower.contains("replace")
}

/// Strip leading UTF-8 BOM and parse JSON.
pub fn parse_json_text<T: for<'de> Deserialize<'de>>(text: &str) -> Result<T> {
    let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
    serde_json::from_str(clean).context("invalid JSON")
}

/// Generate a short random stable account identifier (`acc_<16 hex chars>`).
pub fn generate_account_id() -> String {
    let mut bytes = [0u8; 8];
    rand::rng().fill_bytes(&mut bytes);
    format!("acc_{}", hex::encode(bytes))
}

/// Ensure every account in `accounts` has a trimmed, non-empty, unique stable `id`.
/// Returns `true` if any account's `id` was missing, blank, whitespace-padded, or duplicated.
pub fn normalize_account_ids(accounts: &mut [AccountConfig]) -> bool {
    let mut seen = HashSet::with_capacity(accounts.len());
    let mut changed = false;
    for acct in accounts.iter_mut() {
        let trimmed = acct.id.trim();
        let needs_new = trimmed.is_empty() || seen.contains(trimmed);
        if needs_new {
            let mut cand = generate_account_id();
            while seen.contains(&cand) {
                cand = generate_account_id();
            }
            acct.id = cand;
            changed = true;
        } else if trimmed.len() != acct.id.len() {
            acct.id = trimmed.to_string();
            changed = true;
        }
        seen.insert(acct.id.clone());
    }
    changed
}

/// Validate and normalize an account display name against a set of peer names in the same pool.
/// Rules:
/// - No newlines or control characters
/// - Trim leading/trailing whitespace
/// - Non-empty after trimming
/// - At most `MAX_ACCOUNT_NAME_CHARS` (64) Unicode scalar characters
/// - Unique within the pool (excluding self)
///
/// Existing HUD bracketed aliases such as `lt-1 [cine]` are allowed.
pub fn validate_account_name_against<'a>(
    raw: &str,
    existing_names: impl IntoIterator<Item = &'a str>,
) -> std::result::Result<String, String> {
    if raw.chars().any(|c| c.is_control()) {
        return Err("계정 이름에는 줄바꿈이나 제어 문자를 넣을 수 없습니다.".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("계정 이름을 입력하세요.".to_string());
    }
    if trimmed.chars().count() > MAX_ACCOUNT_NAME_CHARS {
        return Err(format!(
            "계정 이름은 최대 {MAX_ACCOUNT_NAME_CHARS}자까지 입력할 수 있습니다."
        ));
    }
    if existing_names.into_iter().any(|other| other.trim() == trimmed) {
        return Err(format!("이미 같은 이름의 계정이 있습니다: {trimmed}"));
    }
    Ok(trimmed.to_string())
}

/// Validate and normalize an account display name against `accounts`, optionally excluding
/// the account being renamed (`exclude_index`).
pub fn validate_account_name(
    raw: &str,
    accounts: &[AccountConfig],
    exclude_index: Option<usize>,
) -> std::result::Result<String, String> {
    validate_account_name_against(
        raw,
        accounts
            .iter()
            .enumerate()
            .filter(|(i, _)| Some(*i) != exclude_index)
            .map(|(_, a)| a.name.as_str()),
    )
}

/// Parse and adopt legacy top-level keys without mutating account ids or writing to disk.
fn parse_config_file(path: &Path) -> Result<Option<TeamProxyConfig>> {
    match fs::read_to_string(path) {
        Ok(text) => {
            let mut cfg: TeamProxyConfig = parse_json_text(&text)?;
            // Not a serde alias: configs holding both spellings would fail with "duplicate field".
            // Blank values count as unset, matching how the providers read these fields.
            let extra = &cfg.extra;
            let adopt = |field: &mut Option<String>, legacy_key: &str| {
                if field.as_deref().is_none_or(|s| s.trim().is_empty()) {
                    if let Some(v) = extra.get(legacy_key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                        *field = Some(v.to_string());
                    }
                }
            };
            adopt(&mut cfg.agy_oauth_client_id, "agyOauthClientId");
            adopt(&mut cfg.agy_oauth_client_secret, "agyOauthClientSecret");
            adopt(&mut cfg.grok_oauth_client_id, "grokOauthClientId");
            // An omitted `proxy.port` means the pool's own default (3457 for Codex, …), never
            // Claude's 3456 and never an OS-assigned ephemeral port.
            cfg.proxy.port = cfg.effective_port();
            Ok(Some(cfg))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Internal unlocked loader returning `(config, account_ids_changed)`.
fn load_config_unlocked(path: &Path) -> Result<Option<(TeamProxyConfig, bool)>> {
    let Some(mut cfg) = parse_config_file(path)? else {
        return Ok(None);
    };
    let ids_changed = normalize_account_ids(&mut cfg.accounts);
    Ok(Some((cfg, ids_changed)))
}

/// Load a config file without writing back to disk (for strictly read-only inspection such as
/// `doctor`). Missing or duplicate account ids are still normalized in memory.
pub fn load_config_readonly(path: &Path) -> Result<Option<TeamProxyConfig>> {
    Ok(load_config_unlocked(path)?.map(|(cfg, _)| cfg))
}

fn load_config_with_ops<S>(
    path: &Path,
    lock_timeout: Duration,
    save_fn: S,
) -> Result<Option<TeamProxyConfig>>
where
    S: FnOnce(&Path, &TeamProxyConfig) -> Result<()>,
{
    let Some(raw_cfg) = parse_config_file(path)? else {
        return Ok(None);
    };
    let mut probe = raw_cfg.clone();
    if !normalize_account_ids(&mut probe.accounts) {
        return Ok(Some(probe));
    }
    match acquire_config_lock(path, lock_timeout) {
        Ok(_guard) => {
            let Some(fresh_raw) = parse_config_file(path)? else {
                return Ok(None);
            };
            let mut fresh = fresh_raw.clone();
            if normalize_account_ids(&mut fresh.accounts) {
                save_fn(path, &fresh).with_context(|| {
                    format!(
                        "failed to persist normalized account ids to {}",
                        path.display()
                    )
                })?;
            }
            Ok(Some(fresh))
        }
        Err(err) => {
            // Never write without holding the config lock (would clobber concurrent writers such
            // as token rotation), and never return unpersisted random ids that would differ on
            // the next load and trigger delete+re-add in `sync_accounts_from_disk`.
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "config lock busy while persisting account ids; skipping write"
            );
            Ok(Some(raw_cfg))
        }
    }
}

/// Load a config file if present, returning `Ok(None)` on ENOENT.
/// If any account lacks a valid unique `id`, assigns one under the config lock and persists it.
pub fn load_config(path: &Path) -> Result<Option<TeamProxyConfig>> {
    load_config_with_ops(path, Duration::from_secs(5), save_config_atomic)
}

/// Save config atomically with `0600` secret permissions.
pub fn save_config_atomic(path: &Path, config: &TeamProxyConfig) -> Result<()> {
    let mut text = serde_json::to_string_pretty(config)?;
    text.push('\n');
    teamproxy_platform::write_atomic_file(path, text.as_bytes(), true)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LockRecord {
    pid: u32,
    nonce: String,
    /// Start token of `pid`: a process that got the pid later is not the owner. Absent when it
    /// could not be read, and in records of builds up to 2.0.45 (which ignore it): pid alone then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_token: Option<String>,
}

/// This process's own start token, read from the OS (which may start a program) once.
fn own_start_token() -> Option<&'static str> {
    static TOKEN: OnceLock<Option<String>> = OnceLock::new();
    TOKEN.get_or_init(|| teamproxy_platform::process_start_token(std::process::id())).as_deref()
}

pub struct ConfigLockGuard {
    lock_path: PathBuf,
    nonce: String,
}

impl Drop for ConfigLockGuard {
    fn drop(&mut self) {
        if let Ok(raw) = fs::read_to_string(&self.lock_path) {
            if let Ok(rec) = serde_json::from_str::<LockRecord>(&raw) {
                if rec.pid == std::process::id() && rec.nonce == self.nonce {
                    let _ = fs::remove_file(&self.lock_path);
                }
            }
        }
    }
}

/// A `<config>.lock` whose content is empty or unparsable for this long was abandoned by a writer
/// that died between creating and filling it (the create-then-write fallback, or an older
/// release), so it is reclaimed. Locks published by `hard_link` are never partially written.
const ABANDONED_LOCK_GRACE: Duration = Duration::from_secs(5);

fn lock_side_path(lock_path: &Path, suffix: &str) -> PathBuf {
    let mut raw = lock_path.as_os_str().to_owned();
    raw.push(suffix);
    PathBuf::from(raw)
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

/// Publish a fully written owner record as `lock_path` only when no lock exists.
///
/// The record goes to a unique candidate file first and is published with `hard_link`, which
/// fails atomically when `lock_path` exists — so the lock is never visible half-written (the
/// same candidate + `link()` protocol as `withConfigLock` in `src/config.js`). Filesystems
/// without hard links fall back to `create_new` + write, removing the file again when the write
/// fails. Returns `Ok(false)` when another lock already holds the path.
fn publish_lock_record(lock_path: &Path, record: &[u8]) -> Result<bool> {
    let candidate = lock_side_path(
        lock_path,
        &format!(".candidate-{}-{}", std::process::id(), random_hex(4)),
    );
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&candidate)
        .and_then(|mut f| f.write_all(record).and_then(|()| f.sync_all()));
    if let Err(err) = written {
        let _ = fs::remove_file(&candidate);
        return Err(anyhow!(err).context(format!(
            "failed to write config lock candidate {}",
            candidate.display()
        )));
    }
    let linked = fs::hard_link(&candidate, lock_path);
    let _ = fs::remove_file(&candidate);
    match linked {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(_) => publish_lock_record_exclusive(lock_path, record),
    }
}

fn publish_lock_record_exclusive(lock_path: &Path, record: &[u8]) -> Result<bool> {
    match OpenOptions::new().write(true).create_new(true).open(lock_path) {
        Ok(mut f) => {
            if let Err(err) = f.write_all(record).and_then(|()| f.sync_all()) {
                drop(f);
                let _ = fs::remove_file(lock_path);
                return Err(anyhow!(err).context(format!(
                    "failed to write config lock {}",
                    lock_path.display()
                )));
            }
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(err.into()),
    }
}

struct RecoverLockGuard {
    file: std::fs::File,
    locked: bool,
}

impl Drop for RecoverLockGuard {
    fn drop(&mut self) {
        if self.locked {
            // Explicitly unlock the open file description before closing our fd: Rust opens the
            // recover file with O_CLOEXEC so a child closes it on exec, but during the
            // fork-to-exec window a concurrently spawning child still references the same open
            // file description and close() alone would leave the flock held past Drop.
            let _ = self.file.unlock();
        }
    }
}

/// Remove `lock_path` only if it still holds exactly `judged` (the stale content we inspected).
///
/// Removal runs under an OS file lock on `<lock>-recover` (released by the OS if this process
/// dies), so two recoverers cannot interleave "read stale → another recoverer replaces it with a
/// live lock → unlink the live lock". A live owner only ever removes its own record, and a new
/// lock can only be linked once the path is free, so the content cannot change between the
/// re-read and the unlink. Returns `true` when the caller should retry publishing immediately.
fn reclaim_stale_lock(lock_path: &Path, judged: &[u8]) -> Result<bool> {
    reclaim_stale_lock_with(lock_path, judged, |_| {})
}

fn reclaim_stale_lock_with(
    lock_path: &Path,
    judged: &[u8],
    on_locked: impl FnOnce(&std::fs::File),
) -> Result<bool> {
    let recover_path = lock_side_path(lock_path, "-recover");
    let recover = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&recover_path)?;
    let locked = match recover.try_lock() {
        Ok(()) => true,
        Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
        // Filesystems without advisory locks: best-effort compare-then-unlink.
        Err(std::fs::TryLockError::Error(_)) => false,
    };
    let recover = RecoverLockGuard { file: recover, locked };
    on_locked(&recover.file);
    match fs::read(lock_path) {
        Ok(current) if current == judged => match fs::remove_file(lock_path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(err) => Err(err.into()),
        },
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(err) => Err(err.into()),
    }
}

fn lock_mtime_age(lock_path: &Path) -> Option<Duration> {
    fs::metadata(lock_path).ok()?.modified().ok()?.elapsed().ok()
}

pub fn acquire_config_lock(config_path: &Path, timeout: Duration) -> Result<ConfigLockGuard> {
    acquire_config_lock_with_grace(config_path, timeout, ABANDONED_LOCK_GRACE)
}

fn acquire_config_lock_with_grace(
    config_path: &Path,
    timeout: Duration,
    abandoned_grace: Duration,
) -> Result<ConfigLockGuard> {
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock_path = PathBuf::from(format!("{}.lock", config_path.to_string_lossy()));
    let nonce = random_hex(12);
    let my_pid = std::process::id();
    let record = serde_json::to_string(&LockRecord {
        pid: my_pid,
        nonce: nonce.clone(),
        start_token: own_start_token().map(str::to_string),
    })?;
    let deadline = Instant::now() + timeout;
    // Lock content we have been watching, and since when (independent of mtime, so a skewed clock
    // cannot keep an abandoned lock alive forever).
    let mut watched: Option<(Vec<u8>, Instant)> = None;
    // The watched record's owner was looked up and not found to be another process.
    let mut owner_checked = false;

    loop {
        if publish_lock_record(&lock_path, record.as_bytes())? {
            return Ok(ConfigLockGuard { lock_path, nonce });
        }
        let raw = match fs::read(&lock_path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        let watched_long_enough = match &watched {
            Some((seen, since)) if *seen == raw => since.elapsed() >= abandoned_grace,
            _ => {
                watched = Some((raw.clone(), Instant::now()));
                owner_checked = false;
                false
            }
        };
        let long_held =
            || watched_long_enough || lock_mtime_age(&lock_path).is_some_and(|age| age >= abandoned_grace);
        let stale = match serde_json::from_slice::<LockRecord>(&raw) {
            Ok(owner) if owner.pid == my_pid => {
                owner.start_token.is_some_and(|t| own_start_token().is_some_and(|own| own != t))
            }
            Ok(owner) if !teamproxy_platform::is_process_alive(owner.pid) => true,
            // The owner's pid is in use: by the owner, or by a later process? Asking may start a
            // program, so ask once per record, and only about a lock held longer than writes take.
            Ok(LockRecord { pid, start_token: Some(token), .. }) if !owner_checked && long_held() => {
                let reused = teamproxy_platform::process_started_as(pid, &token) == Some(false);
                owner_checked = !reused;
                reused
            }
            Ok(_) => false,
            Err(_) => long_held(),
        };
        if stale && reclaim_stale_lock(&lock_path, &raw)? {
            continue;
        }
        if Instant::now() >= deadline {
            return Err(anyhow!(
                "Timed out waiting for config lock at {}",
                lock_path.display()
            ));
        }
        thread::sleep(Duration::from_millis(20 + u64::from(rand::random::<u8>() % 30)));
    }
}

/// Cross-process locked read-modify-write config update.
pub fn atomic_config_update<F>(
    path: &Path,
    default_pool: PoolKind,
    updater: F,
) -> Result<TeamProxyConfig>
where
    F: FnOnce(&mut TeamProxyConfig) -> Result<()>,
{
    let _guard = acquire_config_lock(path, Duration::from_secs(30))?;
    let mut config = load_config_unlocked(path)?
        .map(|(c, _)| c)
        .unwrap_or_else(|| TeamProxyConfig::create_default(default_pool));
    updater(&mut config)?;
    normalize_account_ids(&mut config.accounts);
    save_config_atomic(path, &config)?;
    Ok(config)
}

/// Load config or create default under lock.
pub fn load_or_create_config(path: &Path, pool: PoolKind) -> Result<TeamProxyConfig> {
    if let Some(cfg) = load_config(path)? {
        return Ok(cfg);
    }
    let _guard = acquire_config_lock(path, Duration::from_secs(30))?;
    if let Some((cfg, ids_changed)) = load_config_unlocked(path)? {
        if ids_changed {
            save_config_atomic(path, &cfg)?;
        }
        return Ok(cfg);
    }
    let created = TeamProxyConfig::create_default(pool);
    save_config_atomic(path, &created)?;
    Ok(created)
}

/// Measured supervision mode of a running server process, recorded into `<config>.server.json`
/// at startup from the same evidence `BinaryUpgradeWatcher` uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ServerSupervision {
    /// Managed by an external supervisor (`TEAMPROXY_SUPERVISED`, matching `XPC_SERVICE_NAME`,
    /// or terminal-less `INVOCATION_ID`): exits cleanly on restart/upgrade so the supervisor respawns it.
    Supervisor,
    /// Background daemon spawned by the teamproxy lifecycle (`TEAMPROXY_DAEMON_CHILD=1`).
    DaemonChild,
    /// Started directly without a supervisor or daemon marker.
    Unsupervised,
}

/// Server runtime state written to `<config>.server.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerStateFile {
    pub pid: u32,
    pub port: u16,
    pub provider: String,
    pub started_at: String,
    /// Start token in the form builds up to 2.0.45 compare as text (see [`server_start_tokens`]).
    /// Whoever verifies the process reads [`ServerStateFile::identity_token`] instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_token: Option<String>,
    /// The token this build verifies, written only where it differs from `start_token` (macOS).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_token_utc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervision: Option<ServerSupervision>,
    /// `Some(1)`: this server answers `GET /teamproxy/identity` (see `server_identity`), so a
    /// client must see a valid proof before sending it `proxy.apiKey`. Absent in pre-proof
    /// servers and in remote-client relays; older readers ignore it. A value or shape a later
    /// version may write reads as advertised (`Some(u8::MAX)`), never as a parse failure.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_identity_proof"
    )]
    pub identity_proof: Option<u8>,
}

impl ServerStateFile {
    /// The start token the recorded process must prove (blank ones count as absent).
    pub fn identity_token(&self) -> Option<&str> {
        [&self.start_token_utc, &self.start_token]
            .into_iter()
            .flatten()
            .map(|token| token.trim())
            .find(|token| !token.is_empty())
    }
}

/// [`ServerStateFile::start_token`] and [`ServerStateFile::start_token_utc`] of server process
/// `pid`. An app of an older build may stay open for days beside a server that updated itself; it
/// drops a record whose `startToken` is not the text it reads itself, and with it the only way to
/// stop that server.
pub fn server_start_tokens(pid: u32) -> (Option<String>, Option<String>) {
    start_tokens_for_record(
        teamproxy_platform::process_start_token(pid),
        teamproxy_platform::process_start_token_for_old_builds(pid),
    )
}

fn start_tokens_for_record(
    current: Option<String>,
    old_builds: Option<String>,
) -> (Option<String>, Option<String>) {
    match old_builds {
        Some(old) => {
            let utc = current.filter(|c| *c != old);
            (Some(old), utc)
        }
        None => (current, None),
    }
}

/// `identityProof`: `null` → not advertised; a `u8` number → that version; anything else (a
/// later version's value or shape) → advertised (`u8::MAX`), the safe side for the client.
fn deserialize_identity_proof<'de, D>(deserializer: D) -> std::result::Result<Option<u8>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match Value::deserialize(deserializer)? {
        Value::Null => None,
        v => Some(v.as_u64().and_then(|n| u8::try_from(n).ok()).unwrap_or(u8::MAX)),
    })
}

pub fn write_server_state(config_path: &Path, state: &ServerStateFile) -> Result<()> {
    let p = get_server_state_path(config_path);
    let mut text = serde_json::to_string_pretty(state)?;
    text.push('\n');
    teamproxy_platform::write_atomic_file(&p, text.as_bytes(), true)
}

pub fn read_server_state(config_path: &Path) -> Option<ServerStateFile> {
    let p = get_server_state_path(config_path);
    let text = fs::read_to_string(p).ok()?;
    parse_json_text(&text).ok()
}

pub fn clear_server_state(config_path: &Path) {
    let p = get_server_state_path(config_path);
    let _ = fs::remove_file(p);
}

// ── Account identity, token expiry, and OAuth import planning ──────────

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Normalize an `expires_at` timestamp (seconds or milliseconds) into milliseconds.
pub fn normalize_expires_at(value: Option<i64>) -> Option<i64> {
    let v = value?;
    if v <= 0 {
        return None;
    }
    if v < 1_000_000_000_000 {
        Some(v * 1000)
    } else {
        Some(v)
    }
}

/// True when `expires_at` falls within `threshold_ms` (default 5 min) from now.
pub fn is_token_expiring_soon(expires_at: Option<i64>, threshold_ms: i64) -> bool {
    let Some(exp) = normalize_expires_at(expires_at) else {
        return false;
    };
    now_ms() + threshold_ms >= exp
}

/// Two accounts share identity under one strict priority rule (`id -> account_uuid -> name`):
/// - If both have a non-empty `id`, they match iff their `id`s match.
/// - Else if both have a non-empty `account_uuid`, they match iff their `account_uuid`s match.
/// - Else they match iff their `name`s match.
pub fn same_account_identity(
    id_a: Option<&str>,
    uuid_a: Option<&str>,
    name_a: &str,
    id_b: Option<&str>,
    uuid_b: Option<&str>,
    name_b: &str,
) -> bool {
    fn clean(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|s| !s.is_empty())
    }
    if let (Some(ia), Some(ib)) = (clean(id_a), clean(id_b)) {
        return ia == ib;
    }
    if let (Some(ua), Some(ub)) = (clean(uuid_a), clean(uuid_b)) {
        return ua == ub;
    }
    name_a == name_b
}

/// Single shared lookup across any account collection (`AccountConfig`, `LiveAccount`, status JSON)
/// enforcing the exact `id -> account_uuid -> name` priority rule of [`same_account_identity`].
/// Every index returned here satisfies [`same_account_identity`], and whenever any item satisfies
/// [`same_account_identity`] this function returns `Some`.
pub fn find_index_by_identity<'a, T, F>(
    items: &'a [T],
    key_of: F,
    id: Option<&str>,
    uuid: Option<&str>,
    name: &str,
) -> Option<usize>
where
    F: Fn(&'a T) -> (Option<&'a str>, Option<&'a str>, &'a str),
{
    fn clean(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|s| !s.is_empty())
    }
    let target_id = clean(id);
    let target_uuid = clean(uuid);
    if let Some(tid) = target_id {
        if let Some(pos) = items
            .iter()
            .position(|item| clean(key_of(item).0) == Some(tid))
        {
            return Some(pos);
        }
    }
    if let Some(tuuid) = target_uuid {
        if let Some(pos) = items.iter().position(|item| {
            let (iid, iuuid, _) = key_of(item);
            clean(iuuid) == Some(tuuid) && (target_id.is_none() || clean(iid).is_none())
        }) {
            return Some(pos);
        }
    }
    items.iter().position(|item| {
        let (iid, iuuid, iname) = key_of(item);
        same_account_identity(iid, iuuid, iname, target_id, target_uuid, name)
    })
}

pub fn find_account_index_by_identity(
    accounts: &[AccountConfig],
    id: Option<&str>,
    uuid: Option<&str>,
    name: &str,
) -> Option<usize> {
    find_index_by_identity(
        accounts,
        |a| (Some(a.id.as_str()), a.account_uuid.as_deref(), &a.name),
        id,
        uuid,
        name,
    )
}

/// True when both expiries are known and the disk credential is strictly older than live.
pub fn disk_is_staler(disk_expires_at: Option<i64>, live_expires_at: Option<i64>) -> bool {
    match (
        normalize_expires_at(disk_expires_at),
        normalize_expires_at(live_expires_at),
    ) {
        (Some(d), Some(l)) => d < l,
        _ => false,
    }
}

/// True when the stored credential is still the exact pair a refresh started from (rotation CAS check).
pub fn stored_credential_matches(
    account: &AccountConfig,
    previous_access_token: &str,
    previous_refresh_token: Option<&str>,
) -> bool {
    account.access_token.as_deref().unwrap_or("") == previous_access_token
        && account.refresh_token.as_deref().filter(|s| !s.is_empty())
            == previous_refresh_token.filter(|s| !s.is_empty())
}

/// Write a refreshed OAuth token set into a stored account. Absent/empty optional values keep the
/// stored ones (a provider that does not rotate its refresh token returns none).
pub fn apply_oauth_tokens(account: &mut AccountConfig, tokens: &RefreshedTokens) {
    let non_empty = |v: &Option<String>| v.clone().filter(|s| !s.is_empty());
    account.access_token = Some(tokens.access_token.clone());
    if let Some(rt) = non_empty(&tokens.refresh_token) {
        account.refresh_token = Some(rt);
    }
    if let Some(exp) = normalize_expires_at(tokens.expires_at) {
        account.expires_at = Some(exp);
    }
    if let Some(idt) = non_empty(&tokens.id_token) {
        account.id_token = Some(idt);
    }
    if let Some(aid) = non_empty(&tokens.account_id) {
        account.account_id = Some(aid.clone());
        account.account_uuid = Some(aid);
    }
    if let Some(email) = non_empty(&tokens.email) {
        account.email = Some(email);
    }
    if let Some(pt) = non_empty(&tokens.plan_type) {
        account.plan_type = Some(pt);
    }
}

/// The OAuth token set currently stored on an account, or `None` when it has no access token.
pub fn stored_oauth_tokens(account: &AccountConfig) -> Option<RefreshedTokens> {
    Some(RefreshedTokens {
        access_token: account.access_token.clone().filter(|s| !s.is_empty())?,
        refresh_token: account.refresh_token.clone(),
        id_token: account.id_token.clone(),
        account_id: account.account_id.clone(),
        email: account.email.clone(),
        plan_type: account.plan_type.clone(),
        expires_at: account.expires_at,
    })
}

/// Result of persisting one refreshed credential: the account as it now stands on disk, and
/// whether the disk already held a newer credential (written by another process) that was kept.
#[derive(Debug, Clone)]
pub struct PersistedTokens {
    pub account: AccountConfig,
    pub conflict: bool,
}

/// One stored OAuth credential: `(access token, refresh token)`.
pub type CredentialPair = (String, Option<String>);

/// True when the stored account holds one of `chain`'s credentials — a link of the caller's own
/// rotation chain (spent or not), which the caller has written or refreshed past. The one rule
/// for "ours or another writer's" that every save and disk sync is judged by.
pub fn holds_chain_link(stored: &AccountConfig, chain: &[CredentialPair]) -> bool {
    chain
        .iter()
        .any(|(access, refresh)| stored_credential_matches(stored, access, refresh.as_deref()))
}

/// Persist a refreshed OAuth credential to the config file under the cross-process config lock.
///
/// `ours` is the caller's rotation chain: the credential the disk was last known to hold (or the
/// first refresh started from) and every credential refreshed from it since. The disk account is
/// overwritten only when it holds one of them — any link of our own chain, spent or not, is ours
/// to replace — or when its expiry is older than the new one. Otherwise another process (a CLI
/// re-login, another server) wrote it: nothing is written and `conflict` is reported so the caller
/// can adopt that disk credential. Returns `Ok(None)` when the file or account is missing — a
/// missing config file is never created here.
pub fn persist_refreshed_tokens(
    path: &Path,
    account_config_id: Option<&str>,
    account_uuid: Option<&str>,
    name: &str,
    ours: &[CredentialPair],
    new_tokens: &RefreshedTokens,
) -> Result<Option<PersistedTokens>> {
    if !path.exists() {
        return Ok(None);
    }
    let _guard = acquire_config_lock(path, Duration::from_secs(30))?;
    let Some((mut config, _)) = load_config_unlocked(path)? else {
        return Ok(None);
    };
    let Some(idx) = find_account_index_by_identity(
        &config.accounts,
        account_config_id,
        account_uuid,
        name,
    ) else {
        return Ok(None);
    };
    let disk = &mut config.accounts[idx];
    let writable =
        holds_chain_link(disk, ours) || disk_is_staler(disk.expires_at, new_tokens.expires_at);
    if !writable {
        return Ok(Some(PersistedTokens {
            account: disk.clone(),
            conflict: true,
        }));
    }
    apply_oauth_tokens(disk, new_tokens);
    let account = disk.clone();
    save_config_atomic(path, &config)?;
    Ok(Some(PersistedTokens {
        account,
        conflict: false,
    }))
}

#[derive(Debug, Clone)]
pub struct OAuthImportInput {
    pub preferred_name: Option<String>,
    pub provider: PoolKind,
    pub source: String,
    pub account_uuid: Option<String>,
    pub account_id: Option<String>,
    pub email: Option<String>,
    pub team_id: Option<String>,
    pub plan_type: Option<String>,
    pub tier_id: Option<String>,
    pub project_id: Option<String>,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct PlannedOAuthImport {
    pub index: Option<usize>,
    pub account: AccountConfig,
    /// The replaced entry's refresh token, only when that entry is proven to be the account that
    /// logged in (`check_reauth_identity`): the one token a login may revoke. `None` whenever it
    /// could be somebody else's.
    pub previous_refresh_token: Option<String>,
}

fn non_empty_uuid(account: &AccountConfig) -> Option<&str> {
    account.account_uuid.as_deref().filter(|s| !s.is_empty())
}

/// `source` of a Claude account that holds a long-lived `claude setup-token` token: no refresh
/// token, and no scope to read whose it is.
pub const SETUP_TOKEN_SOURCE: &str = "setup-token";

/// Where a login or import is saved — the one entry point of CLI and GUI. A long-lived token
/// (`enrich_oauth_input` marks it [`SETUP_TOKEN_SOURCE`]) goes where the user named it, everything
/// else where [`plan_oauth_import`] says.
pub fn place_oauth_import(existing: &[AccountConfig], input: OAuthImportInput) -> Result<PlannedOAuthImport> {
    if input.source == SETUP_TOKEN_SOURCE {
        return plan_setup_token_import(existing, input);
    }
    Ok(plan_oauth_import(existing, input))
}

/// The user's name for a long-lived token is all that tells whose it is, so it replaces only an
/// entry that is one too (keeping its place and routing settings), and is refused when another
/// entry already holds the very token.
fn plan_setup_token_import(existing: &[AccountConfig], mut input: OAuthImportInput) -> Result<PlannedOAuthImport> {
    let blank = |v: &Option<String>| v.as_deref().is_none_or(|s| s.trim().is_empty());
    let name = input.preferred_name.take().unwrap_or_default().trim().to_string();
    if name.is_empty() {
        return Err(anyhow!("장기 토큰을 저장할 계정 이름이 없습니다."));
    }
    let holds_token = |a: &AccountConfig| a.access_token.as_deref() == Some(input.access_token.as_str());
    if let Some(other) = existing.iter().find(|a| a.name != name && holds_token(a)) {
        return Err(anyhow!("이 토큰은 이미 계정 \"{}\"에 있습니다. 저장하지 않았습니다.", other.name));
    }
    let Some(index) = existing.iter().position(|a| a.name == name) else {
        input.preferred_name = Some(name);
        return Ok(plan_oauth_import(existing, input));
    };
    let old = &existing[index];
    let long_lived = old.account_type == "oauth"
        && blank(&old.refresh_token)
        && (old.source.as_deref() == Some(SETUP_TOKEN_SOURCE) || (blank(&old.account_uuid) && blank(&old.email)));
    if !long_lived {
        return Err(anyhow!(
            "계정 \"{name}\"은 장기 토큰 계정이 아니어서 덮어쓰지 않았습니다. 다른 이름을 주세요."
        ));
    }
    let account = AccountConfig {
        source: Some(input.source),
        access_token: Some(input.access_token),
        expires_at: normalize_expires_at(input.expires_at),
        plan_type: input.plan_type.or_else(|| old.plan_type.clone()),
        subscription_disabled: None,
        ..old.clone()
    };
    Ok(PlannedOAuthImport { index: Some(index), account, previous_refresh_token: None })
}

/// Plan where an imported/logged-in OAuth credential goes: the entry with this account UUID that
/// `check_reauth_identity` proves to be the same account -> same refresh/access token -> name,
/// preserving manual routing settings (`enabled`, `priority`, `maxConcurrent`,
/// `subscriptionCancellation`).
fn plan_oauth_import(
    existing: &[AccountConfig],
    input: OAuthImportInput,
) -> PlannedOAuthImport {
    let uuid = input
        .account_uuid
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let proven: Vec<bool> = {
        let login = LoginIdentity::from(&input);
        existing
            .iter()
            .map(|a| {
                a.account_type == "oauth"
                    && check_reauth_identity(a, login.clone()) == ReauthIdentity::Matches
            })
            .collect()
    };

    // An e-mail alone (an entry that never learned its UUID) proves it only for Codex or by name.
    let mut index = existing.iter().enumerate().position(|(i, a)| {
        proven[i] && (input.provider == PoolKind::Codex || non_empty_uuid(a).is_some())
    });

    // Same refresh chain (or access token). Empty tokens never identify an account.
    let input_refresh = input.refresh_token.as_deref().filter(|s| !s.is_empty());
    let input_access = Some(input.access_token.as_str()).filter(|s| !s.is_empty());
    if index.is_none() {
        index = existing.iter().position(|a| {
            a.account_type == "oauth"
                && match (uuid.as_deref(), non_empty_uuid(a)) {
                    (Some(u), Some(stored)) => u == stored,
                    _ => true,
                }
                && ((input_refresh.is_some() && a.refresh_token.as_deref() == input_refresh)
                    || (input_access.is_some() && a.access_token.as_deref() == input_access))
        });
    }

    let mut name = input
        .preferred_name
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            index
                .map(|i| existing[i].name.clone())
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| input.email.clone().filter(|s| !s.trim().is_empty()));

    if name.is_none() {
        let prefix = match input.provider {
            PoolKind::Anthropic => "account",
            PoolKind::Codex => "codex",
            PoolKind::Agy => "agy",
            PoolKind::Grok => "grok",
            PoolKind::Cursor => "cursor",
            PoolKind::Gateway => "gateway",
        };
        let mut n = 1usize;
        loop {
            let candidate = format!("{prefix}-{n}");
            if !existing.iter().any(|a| a.name == candidate) {
                name = Some(candidate);
                break;
            }
            n += 1;
        }
    }
    let mut name = name.unwrap();
    // A name alone never proves whose entry it is. The OAuth entry named `name` is the target when
    // it is proven the same account, or when it never recorded any identity (a hand-written
    // entry) — except for Codex, whose stored tokens name their user. An API-key entry never is.
    if index.is_none() {
        let blank = |v: &Option<String>| v.as_deref().is_none_or(|s| s.trim().is_empty());
        index = existing.iter().enumerate().position(|(i, a)| {
            a.name == name
                && a.account_type == "oauth"
                && (proven[i]
                    || (input.provider != PoolKind::Codex
                        && blank(&a.account_uuid)
                        && blank(&a.email)))
        });
    }
    // Names stay unique: a clash with any other entry gets the first free `-2`, `-3`, … suffix.
    if existing
        .iter()
        .enumerate()
        .any(|(i, a)| Some(i) != index && a.name == name)
    {
        let base = name.clone();
        let mut n = 2usize;
        loop {
            let candidate = format!("{base}-{n}");
            if !existing
                .iter()
                .enumerate()
                .any(|(i, a)| Some(i) != index && a.name == candidate)
            {
                name = candidate;
                break;
            }
            n += 1;
        }
    }
    let previous = index.map(|i| &existing[i]);
    let previous_refresh_token = index
        .filter(|&i| proven[i])
        .and_then(|i| existing[i].refresh_token.clone());

    let account = AccountConfig {
        id: previous
            .map(|p| p.id.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(generate_account_id),
        name,
        account_type: "oauth".to_string(),
        provider: Some(input.provider.as_provider_str().to_string()),
        source: Some(input.source),
        import_from: None,
        account_uuid: uuid.or_else(|| previous.and_then(|p| p.account_uuid.clone())),
        account_id: input
            .account_id
            .or_else(|| previous.and_then(|p| p.account_id.clone())),
        email: input
            .email
            .or_else(|| previous.and_then(|p| p.email.clone())),
        team_id: input
            .team_id
            .or_else(|| previous.and_then(|p| p.team_id.clone())),
        plan_type: input
            .plan_type
            .or_else(|| previous.and_then(|p| p.plan_type.clone())),
        tier_id: input
            .tier_id
            .or_else(|| previous.and_then(|p| p.tier_id.clone())),
        project_id: input
            .project_id
            .or_else(|| previous.and_then(|p| p.project_id.clone())),
        access_token: Some(input.access_token),
        refresh_token: input.refresh_token,
        id_token: input.id_token,
        api_key: None,
        expires_at: normalize_expires_at(input.expires_at),
        enabled: previous.and_then(|p| p.enabled),
        priority: previous.and_then(|p| p.priority),
        max_concurrent: previous.and_then(|p| p.max_concurrent),
        subscription_disabled: None,
        subscription_cancellation: previous.and_then(|p| p.subscription_cancellation.clone()),
        gateway_preset: None,
        base_url: None,
        default_model: None,
        http_referer: None,
        x_title: None,
        route_prefixes: None,
        extra: previous.map(|p| p.extra.clone()).unwrap_or_default(),
    };

    PlannedOAuthImport {
        index,
        account,
        previous_refresh_token,
    }
}

/// Redact tokens/keys/JWTs before writing any line to `<config>.events.log`.
pub fn redact_log_line(text: &str) -> String {
    static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    // Same bar as `SECRET_PATTERNS` in `src/config.js`: the value of a credential field, or a
    // token-shaped string, never lands in the log. BYOK keys are generated as hex but users may
    // set any >= 20-char secret, so the `byok-` rule is not hex-only.
    let patterns = PATTERNS.get_or_init(|| {
        vec![
            (
                Regex::new(
                    r#"((?:^|[^\w-])(?i:access_token|refresh_token|id_token|accessToken|refreshToken|idToken|apiKey|api_key|x-api-key|client_secret|clientSecret|password|passwordHash|password_hash|token|remoteToken)["']?\s*[:=]\s*["']?)[^"'\s,}&]+"#,
                )
                .unwrap(),
                "${1}[redacted]",
            ),
            (
                Regex::new(r#"(?i)\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]{8,}"#).unwrap(),
                "$1 [redacted]",
            ),
            // Whole credential-bearing header values (any scheme, cookies) to the end of the line.
            (
                Regex::new(r#"(?i)\b(authorization|cookie|set-cookie)(["']?\s*[:=]\s*)[^\r\n]+"#)
                    .unwrap(),
                "${1}${2}[redacted]",
            ),
            (Regex::new(r#"pbkdf2-sha256\$[^\s"']+"#).unwrap(), "[redacted]"),
            (Regex::new(r"\bkey_[0-9a-fA-F]{32,}\b").unwrap(), "[redacted]"),
            (Regex::new(r"\bxai-[A-Za-z0-9_-]{16,}").unwrap(), "[redacted]"),
            (Regex::new(r"\bAIza[0-9A-Za-z_-]{35}\b").unwrap(), "[redacted]"),
            (Regex::new(r"\bsk-[A-Za-z0-9_-]{16,}").unwrap(), "[redacted]"),
            (
                Regex::new(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]*").unwrap(),
                "[redacted]",
            ),
            (Regex::new(r"\bya29\.[A-Za-z0-9._-]+").unwrap(), "[redacted]"),
            (Regex::new(r"(^|[^\w/])1//[A-Za-z0-9_-]{16,}").unwrap(), "${1}[redacted]"),
            (Regex::new(r"\bGOCSPX-[A-Za-z0-9_-]+").unwrap(), "[redacted]"),
            (Regex::new(r"\btc-[A-Za-z0-9_-]{24,}").unwrap(), "[redacted]"),
            (Regex::new(r"\bbyok-[A-Za-z0-9._~+/=-]{15,}").unwrap(), "[redacted]"),
        ]
    });
    let mut out = text.to_string();
    for (re, rep) in patterns {
        out = re.replace_all(&out, *rep).into_owned();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use teamproxy_testkit::{HANG_GUARD, NEVER_HAPPENS};

    #[test]
    fn relative_shared_byok_config_flags_only_relative_paths() {
        let with = |raw: Option<&str>| {
            let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
            cfg.shared_byok_config = raw.map(str::to_string);
            relative_shared_byok_config(&cfg).map(str::to_string)
        };
        assert_eq!(with(Some(" rel/teamproxy-byok.json ")), Some("rel/teamproxy-byok.json".into()));
        assert_eq!(with(Some("teamproxy-byok.json")), Some("teamproxy-byok.json".into()));
        assert_eq!(with(Some("~/x/teamproxy-byok.json")), None);
        let abs = std::env::temp_dir().join("teamproxy-byok.json");
        assert_eq!(with(Some(abs.to_str().unwrap())), None);
        assert_eq!(with(Some("   ")), None);
        assert_eq!(with(None), None);
        // The rule's last step is the default config dir's file.
        assert_eq!(
            default_shared_byok_path(),
            teamproxy_platform::default_config_dir().join(crate::byok::SHARED_BYOK_FILENAME)
        );
    }

    #[test]
    fn shared_byok_path_for_dir_follows_server_rule_for_explicit_env_and_default() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // A server started from a fresh default config: `TEAMPROXY_BYOK_CONFIG`, else the default
        // config dir — whichever this process's environment gives, the same function decides.
        let env_or_default = TeamProxyConfig::create_default(PoolKind::Anthropic).effective_shared_byok_path();
        assert_eq!(env_or_default, crate::byok::get_shared_byok_path());
        assert_eq!(shared_byok_path_for_dir(dir), SharedByokLocation::One(env_or_default.clone()));

        // A copy next to the configs (an older `install --config-dir`) is never picked up.
        std::fs::write(dir.join(crate::byok::SHARED_BYOK_FILENAME), "{}").unwrap();
        let mut codex = TeamProxyConfig::create_default(PoolKind::Codex);
        save_config_atomic(&pool_config_path(dir, PoolKind::Codex), &codex).unwrap();
        assert_eq!(shared_byok_path_for_dir(dir), SharedByokLocation::One(env_or_default.clone()));

        // An unreadable config is left out (its server cannot start).
        std::fs::write(pool_config_path(dir, PoolKind::Grok), "{ broken").unwrap();
        assert_eq!(shared_byok_path_for_dir(dir), SharedByokLocation::One(env_or_default.clone()));

        // `sharedByokConfig` wins, `~` expanded, exactly as the server reads it.
        let explicit = dir.join("p").join("teamproxy-byok.json");
        codex.shared_byok_config = Some(format!("  {}  ", explicit.display()));
        save_config_atomic(&pool_config_path(dir, PoolKind::Codex), &codex).unwrap();
        let server_side = load_config_readonly(&pool_config_path(dir, PoolKind::Codex))
            .unwrap()
            .unwrap()
            .effective_shared_byok_path();
        assert_eq!(server_side, explicit);
        assert_eq!(shared_byok_path_for_dir(dir), SharedByokLocation::One(explicit.clone()));
        let mut tilde = TeamProxyConfig::create_default(PoolKind::Codex);
        tilde.shared_byok_config = Some("~/tp-byok.json".into());
        let tilde_dir = tmp.path().join("tilde");
        save_config_atomic(&pool_config_path(&tilde_dir, PoolKind::Codex), &tilde).unwrap();
        assert_eq!(
            shared_byok_path_for_dir(&tilde_dir),
            SharedByokLocation::One(teamproxy_platform::expand_tilde("~/tp-byok.json"))
        );

        // Pools that resolve differently are reported per pool; each pool keeps its own file.
        let claude = TeamProxyConfig::create_default(PoolKind::Anthropic);
        save_config_atomic(&pool_config_path(dir, PoolKind::Anthropic), &claude).unwrap();
        let split = shared_byok_path_for_dir(dir);
        assert_eq!(
            split,
            SharedByokLocation::Split(vec![
                (PoolKind::Anthropic, env_or_default.clone()),
                (PoolKind::Codex, explicit.clone()),
            ])
        );
        assert_eq!(split.path_for(PoolKind::Codex), explicit);
        assert_eq!(split.path_for(PoolKind::Anthropic), env_or_default);
        assert_eq!(split.path_for(PoolKind::Gateway), env_or_default);
        assert_eq!(SharedByokLocation::One(explicit.clone()).path_for(PoolKind::Agy), explicit);
    }

    #[test]
    fn pool_config_mismatch_protects_dedicated_pools() {
        assert!(pool_config_mismatch(None, Some(PoolKind::Agy), true));
        assert!(pool_config_mismatch(Some("anthropic"), Some(PoolKind::Agy), true));
        assert!(!pool_config_mismatch(Some("agy"), Some(PoolKind::Agy), true));
        assert!(!pool_config_mismatch(None, Some(PoolKind::Agy), false));
        assert!(pool_config_mismatch(Some("grok"), None, true));
        assert!(pool_config_mismatch(Some("cursor"), Some(PoolKind::Codex), true));
        assert!(!pool_config_mismatch(Some("anthropic"), Some(PoolKind::Codex), true));
    }

    /// Compatibility rows of the identity proof (#126): a 2.0.40 reader (its `ServerStateFile`,
    /// copied verbatim from `v2.0.40`) parses a new state file and ignores `identityProof`; a new
    /// reader parses a 2.0.40 file as "no proof advertised"; `None` is never written.
    #[test]
    fn server_state_reads_unknown_identity_proof_forms_as_advertised() {
        let with = |v: &str| {
            format!(r#"{{"pid":7,"port":3456,"provider":"anthropic","startedAt":"t","identityProof":{v}}}"#)
        };
        // A later version writing another value or shape never makes the whole file unreadable,
        // and anything present counts as "advertised" (the client then demands a proof).
        for v in ["1", "2", "300", "-1", "1.5", "\"v2\"", "{\"v\":2}", "[1]", "true", "0"] {
            let st: ServerStateFile =
                parse_json_text(&with(v)).unwrap_or_else(|e| panic!("identityProof {v}: {e}"));
            assert!(st.identity_proof.is_some(), "identityProof {v}");
            assert_eq!((st.pid, st.port), (7, 3456));
        }
        assert_eq!(parse_json_text::<ServerStateFile>(&with("1")).unwrap().identity_proof, Some(1));
        assert_eq!(parse_json_text::<ServerStateFile>(&with("null")).unwrap().identity_proof, None);
    }

    #[test]
    fn server_state_identity_proof_field_is_optional_both_ways() {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ServerStateFileV2_0_40 {
            pid: u32,
            port: u16,
            provider: String,
            started_at: String,
            #[serde(default)]
            start_token: Option<String>,
            #[serde(default)]
            lifecycle_id: Option<String>,
            #[serde(default)]
            config_path: Option<String>,
            #[serde(default)]
            supervision: Option<ServerSupervision>,
        }
        let mut state = ServerStateFile {
            pid: 42,
            port: 3456,
            provider: "anthropic".into(),
            started_at: "2026-12-19T00:00:00.000Z".into(),
            start_token: None,
            start_token_utc: None,
            lifecycle_id: Some("life-1".into()),
            config_path: None,
            supervision: None,
            identity_proof: Some(1),
        };
        let new_text = serde_json::to_string_pretty(&state).unwrap();
        assert!(new_text.contains("\"identityProof\": 1"), "{new_text}");
        let old_reader: ServerStateFileV2_0_40 = parse_json_text(&new_text).unwrap();
        assert_eq!((old_reader.pid, old_reader.port), (42, 3456));
        assert_eq!(old_reader.provider, "anthropic");
        assert_eq!(old_reader.started_at, "2026-12-19T00:00:00.000Z");
        assert_eq!(old_reader.lifecycle_id.as_deref(), Some("life-1"));
        assert!(old_reader.start_token.is_none() && old_reader.config_path.is_none());
        assert!(old_reader.supervision.is_none());

        state.identity_proof = None;
        let legacy_text = serde_json::to_string(&state).unwrap();
        assert!(!legacy_text.contains("identityProof"), "{legacy_text}");
        let new_reader: ServerStateFile = parse_json_text(&legacy_text).unwrap();
        assert_eq!(new_reader.identity_proof, None);
    }

    /// A macOS server that updated itself runs beside the app of an older build until its user
    /// restarts it: that app compares `startToken` with the local `ps lstart` it reads.
    #[test]
    fn server_state_start_token_verifies_in_old_and_new_builds() {
        let local = "Wed Dec 23 08:47:09 2026";
        let utc = "utc:Tue Dec 22 23:47:09 2026";
        let written = |current: Option<&str>, old_builds: Option<&str>| {
            let (start_token, start_token_utc) =
                start_tokens_for_record(current.map(str::to_string), old_builds.map(str::to_string));
            serde_json::to_string(&ServerStateFile {
                pid: 7,
                port: 3456,
                provider: "anthropic".into(),
                started_at: "t".into(),
                start_token,
                start_token_utc,
                lifecycle_id: None,
                config_path: None,
                supervision: None,
                identity_proof: None,
            })
            .unwrap()
        };
        let read = |text: &str| -> ServerStateFile { parse_json_text(text).unwrap() };

        let mac = read(&written(Some(utc), Some(local)));
        assert_eq!(mac.start_token.as_deref(), Some(local), "what an old build compares");
        assert_eq!(mac.identity_token(), Some(utc), "what this build verifies");

        // Linux and Windows: byte for byte what older builds wrote.
        let linux = written(Some("linux:boot:42"), None);
        assert_eq!(
            linux,
            r#"{"pid":7,"port":3456,"provider":"anthropic","startedAt":"t","startToken":"linux:boot:42"}"#
        );
        assert_eq!(read(&linux).identity_token(), Some("linux:boot:42"));
        // A record of an older build has the one field; an unreadable start leaves neither.
        assert_eq!(read(&written(Some(local), None)).identity_token(), Some(local));
        assert_eq!(read(&written(None, None)).identity_token(), None);
        // One of the two reads failing never loses the other.
        assert_eq!(read(&written(Some(utc), None)).identity_token(), Some(utc));
        assert_eq!(read(&written(None, Some(local))).identity_token(), Some(local));
        let blank = r#"{"pid":7,"port":1,"provider":"x","startedAt":"t","startToken":"tok","startTokenUtc":" "}"#;
        assert_eq!(read(blank).identity_token(), Some("tok"));
    }

    #[test]
    fn roundtrip_example_configs_preserving_unknown_fields() {
        let raw = r#"{
            "proxy": { "port": 3456, "apiKey": "tc-secret-12345678901234567890" },
            "upstream": "https://api.anthropic.com",
            "switchThreshold": 0.98,
            "customLegacyField": { "keep": true },
            "accounts": [
                { "name": "a1", "type": "oauth", "accessToken": "tok", "priority": 1, "extraFlag": 42 }
            ]
        }"#;
        let cfg: TeamProxyConfig = parse_json_text(raw).unwrap();
        assert_eq!(cfg.proxy.port, 3456);
        assert_eq!(cfg.extra.get("customLegacyField").unwrap()["keep"], true);
        assert_eq!(cfg.accounts[0].extra.get("extraFlag").unwrap(), 42);
        let serialized = serde_json::to_string(&cfg).unwrap();
        let reparsed: TeamProxyConfig = parse_json_text(&serialized).unwrap();
        assert_eq!(reparsed.extra.get("customLegacyField").unwrap()["keep"], true);
        assert_eq!(reparsed.accounts[0].extra.get("extraFlag").unwrap(), 42);
    }

    #[test]
    fn grok_oauth_client_id_loads_canonical_and_legacy_spellings() {
        let dir = tempfile::tempdir().unwrap();
        let load = |name: &str, body: &str| {
            let p = dir.path().join(name);
            fs::write(&p, body).unwrap();
            load_config(&p).unwrap().unwrap()
        };
        let id = |c: &TeamProxyConfig| c.grok_oauth_client_id.clone();
        // Canonical only, legacy only, both (canonical wins, legacy kept losslessly).
        assert_eq!(id(&load("a.json", r#"{"grokOAuthClientId":"new"}"#)).as_deref(), Some("new"));
        assert_eq!(id(&load("b.json", r#"{"grokOauthClientId":"old"}"#)).as_deref(), Some("old"));
        let c = load("c.json", r#"{"grokOAuthClientId":"new","grokOauthClientId":"old"}"#);
        assert_eq!(id(&c).as_deref(), Some("new"));
        assert_eq!(c.extra.get("grokOauthClientId").unwrap(), "old");
        // Blank canonical counts as unset; blank legacy fills nothing.
        let d = load("d.json", r#"{"grokOAuthClientId":"  ","grokOauthClientId":"old"}"#);
        assert_eq!(id(&d).as_deref(), Some("old"));
        assert_eq!(id(&load("e.json", r#"{"grokOauthClientId":""}"#)), None);
        // Saves under the canonical key.
        let p = dir.path().join("f.json");
        save_config_atomic(&p, &load("b2.json", r#"{"grokOauthClientId":"old"}"#)).unwrap();
        let raw: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(raw["grokOAuthClientId"], "old");
    }

    #[test]
    fn agy_oauth_legacy_fallback_skips_blank_values() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.json");
        fs::write(&p, r#"{"agyOAuthClientId":"","agyOauthClientId":"rs-id","agyOauthClientSecret":" "}"#).unwrap();
        let c = load_config(&p).unwrap().unwrap();
        assert_eq!(c.agy_oauth_client_id.as_deref(), Some("rs-id"));
        assert_eq!(c.agy_oauth_client_secret, None);
    }

    #[test]
    fn agy_oauth_client_keys_load_node_and_rust_spellings() {
        let dir = tempfile::tempdir().unwrap();
        let load = |name: &str, body: &str| {
            let p = dir.path().join(name);
            fs::write(&p, body).unwrap();
            load_config(&p).unwrap().unwrap()
        };
        // (a) Node spelling only.
        let a = load("a.json", r#"{"agyOAuthClientId":"node-id","agyOAuthClientSecret":"node-sec"}"#);
        assert_eq!(a.agy_oauth_client_id.as_deref(), Some("node-id"));
        assert_eq!(a.agy_oauth_client_secret.as_deref(), Some("node-sec"));
        // (b) Rust 2.0.0~2.0.4 spelling only.
        let b = load("b.json", r#"{"agyOauthClientId":"rs-id","agyOauthClientSecret":"rs-sec"}"#);
        assert_eq!(b.agy_oauth_client_id.as_deref(), Some("rs-id"));
        assert_eq!(b.agy_oauth_client_secret.as_deref(), Some("rs-sec"));
        // (c) Both: no duplicate-field error, Node spelling wins, other key kept losslessly.
        let c = load(
            "c.json",
            r#"{"agyOAuthClientId":"node-id","agyOauthClientId":"rs-id","agyOAuthClientSecret":"node-sec","agyOauthClientSecret":"rs-sec"}"#,
        );
        assert_eq!(c.agy_oauth_client_id.as_deref(), Some("node-id"));
        assert_eq!(c.agy_oauth_client_secret.as_deref(), Some("node-sec"));
        assert_eq!(c.extra.get("agyOauthClientId").unwrap(), "rs-id");
        // (d) Save + reload keeps the value under the canonical Node key.
        let p = dir.path().join("d.json");
        save_config_atomic(&p, &b).unwrap();
        let raw: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(raw["agyOAuthClientId"], "rs-id");
        assert_eq!(raw["agyOAuthClientSecret"], "rs-sec");
        let d = load_config(&p).unwrap().unwrap();
        assert_eq!(d.agy_oauth_client_id.as_deref(), Some("rs-id"));
        assert_eq!(d.agy_oauth_client_secret.as_deref(), Some("rs-sec"));
    }

    #[test]
    fn cursor_legacy_config_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("teamcursor.json");
        fs::write(&old, "{}").unwrap();
        assert_eq!(pool_config_path(dir.path(), PoolKind::Cursor), old);
        let new_path = dir.path().join("teambuild.json");
        fs::write(&new_path, "{}").unwrap();
        assert_eq!(pool_config_path(dir.path(), PoolKind::Cursor), new_path);
    }

    // ── Refreshed OAuth credential persistence ─────────────────────────

    const EXP_OLD: i64 = 4_000_000_000_000;
    const EXP_NEW: i64 = 4_000_000_600_000;
    const EXP_EXTERNAL: i64 = 4_000_001_200_000;

    fn oauth_account(at: &str, rt: Option<&str>, expires_at: Option<i64>) -> AccountConfig {
        AccountConfig {
            name: "grok-1".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("grok".to_string()),
            account_uuid: Some("uuid-grok-1".to_string()),
            access_token: Some(at.to_string()),
            refresh_token: rt.map(str::to_string),
            expires_at,
            ..Default::default()
        }
    }

    fn refreshed(at: &str, rt: Option<&str>, expires_at: Option<i64>) -> RefreshedTokens {
        RefreshedTokens {
            access_token: at.to_string(),
            refresh_token: rt.map(str::to_string),
            id_token: None,
            account_id: None,
            email: None,
            plan_type: None,
            expires_at,
        }
    }

    /// A rotation chain of `(access, refresh)` links, oldest first.
    fn ours(links: &[(&str, &str)]) -> Vec<CredentialPair> {
        links
            .iter()
            .map(|(at, rt)| (at.to_string(), Some(rt.to_string())))
            .collect()
    }

    /// A grok pool config file whose single account holds `at`/`rt`, plus unknown fields that a
    /// persist must carry through untouched.
    fn write_grok_config(path: &Path, at: &str, rt: &str, expires_at: i64) {
        let raw = serde_json::json!({
            "provider": "grok",
            "customTop": { "keep": true },
            "accounts": [
                {
                    "name": "grok-1",
                    "type": "oauth",
                    "provider": "grok",
                    "accountUuid": "uuid-grok-1",
                    "email": "user@example.com",
                    "accessToken": at,
                    "refreshToken": rt,
                    "expiresAt": expires_at,
                    "priority": 3,
                    "extraFlag": 7
                }
            ]
        });
        fs::write(path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();
    }

    fn disk_account(path: &Path) -> Value {
        let raw: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        raw["accounts"][0].clone()
    }

    #[test]
    fn stored_credential_matches_requires_exact_token_pair() {
        let a = oauth_account("at-1", Some("rt-1"), None);
        assert!(stored_credential_matches(&a, "at-1", Some("rt-1")));
        assert!(!stored_credential_matches(&a, "at-2", Some("rt-1")));
        assert!(!stored_credential_matches(&a, "at-1", Some("rt-2")));
        assert!(!stored_credential_matches(&a, "at-1", None));
        let no_rt = oauth_account("at-1", None, None);
        assert!(stored_credential_matches(&no_rt, "at-1", None));
        assert!(!stored_credential_matches(&no_rt, "at-1", Some("rt-1")));
    }

    #[test]
    fn stored_credential_matches_and_persists_when_disk_access_token_is_absent_or_rt_empty() {
        let mut absent_at = oauth_account("at-1", Some("rt-1"), None);
        absent_at.access_token = None;
        assert!(stored_credential_matches(&absent_at, "", Some("rt-1")));
        assert!(!stored_credential_matches(&absent_at, "at-1", Some("rt-1")));

        let empty_rt = oauth_account("at-1", Some(""), None);
        assert!(stored_credential_matches(&empty_rt, "at-1", None));
        assert!(stored_credential_matches(&empty_rt, "at-1", Some("")));
        let none_rt = oauth_account("at-1", None, None);
        assert!(stored_credential_matches(&none_rt, "at-1", Some("")));

        // End-to-end persist: disk account has refreshToken only (accessToken omitted, no expiresAt).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("teamgrok.json");
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Grok);
        let mut acc = oauth_account("at-1", Some("rt-1"), None);
        acc.access_token = None;
        acc.expires_at = None;
        cfg.accounts.push(acc);
        save_config_atomic(&path, &cfg).unwrap();

        let out = persist_refreshed_tokens(
            &path,
            None,
            Some("uuid-grok-1"),
            "grok-1",
            &[("".to_string(), Some("rt-1".to_string()))],
            &refreshed("at-2", Some("rt-2"), None),
        )
        .unwrap()
        .unwrap();
        assert!(!out.conflict, "absent accessToken on disk must match empty live credential");
        assert_eq!(out.account.access_token.as_deref(), Some("at-2"));
        assert_eq!(out.account.refresh_token.as_deref(), Some("rt-2"));
        assert_eq!(disk_account(&path)["accessToken"], "at-2");
        assert_eq!(disk_account(&path)["refreshToken"], "rt-2");
    }

    #[test]
    fn apply_oauth_tokens_rotates_keeps_and_normalizes() {
        // Rotation: every non-empty value is taken; account_id re-keys account_uuid too.
        let mut a = oauth_account("at-1", Some("rt-1"), Some(EXP_OLD));
        let mut t = refreshed("at-2", Some("rt-2"), Some(EXP_NEW));
        t.id_token = Some("idt-2".to_string());
        t.account_id = Some("acct-2".to_string());
        t.email = Some("new@example.com".to_string());
        t.plan_type = Some("SuperGrok".to_string());
        apply_oauth_tokens(&mut a, &t);
        assert_eq!(a.access_token.as_deref(), Some("at-2"));
        assert_eq!(a.refresh_token.as_deref(), Some("rt-2"));
        assert_eq!(a.expires_at, Some(EXP_NEW));
        assert_eq!(a.id_token.as_deref(), Some("idt-2"));
        assert_eq!(a.account_id.as_deref(), Some("acct-2"));
        assert_eq!(a.account_uuid.as_deref(), Some("acct-2"));
        assert_eq!(a.email.as_deref(), Some("new@example.com"));
        assert_eq!(a.plan_type.as_deref(), Some("SuperGrok"));

        // No rotation: a missing refresh token keeps the stored one, missing expiry keeps it too.
        let mut b = oauth_account("at-1", Some("rt-1"), Some(EXP_OLD));
        apply_oauth_tokens(&mut b, &refreshed("at-2", None, None));
        assert_eq!(b.access_token.as_deref(), Some("at-2"));
        assert_eq!(b.refresh_token.as_deref(), Some("rt-1"));
        assert_eq!(b.expires_at, Some(EXP_OLD));

        // Empty strings never blank out stored values.
        let mut c = oauth_account("at-1", Some("rt-1"), None);
        c.email = Some("keep@example.com".to_string());
        c.account_uuid = Some("uuid-keep".to_string());
        let mut e = refreshed("at-2", Some(""), None);
        e.id_token = Some(String::new());
        e.account_id = Some(String::new());
        e.email = Some(String::new());
        e.plan_type = Some(String::new());
        apply_oauth_tokens(&mut c, &e);
        assert_eq!(c.refresh_token.as_deref(), Some("rt-1"));
        assert_eq!(c.email.as_deref(), Some("keep@example.com"));
        assert_eq!(c.account_uuid.as_deref(), Some("uuid-keep"));
        assert_eq!(c.account_id, None);
        assert_eq!(c.id_token, None);
        assert_eq!(c.plan_type, None);

        // Seconds-based expiry is stored as milliseconds.
        let mut d = oauth_account("at-1", Some("rt-1"), None);
        apply_oauth_tokens(&mut d, &refreshed("at-2", None, Some(4_000_000_000)));
        assert_eq!(d.expires_at, Some(4_000_000_000_000));
    }

    #[test]
    fn stored_oauth_tokens_reads_back_account_credential() {
        let mut a = oauth_account("at-1", Some("rt-1"), Some(EXP_OLD));
        a.email = Some("user@example.com".to_string());
        let t = stored_oauth_tokens(&a).unwrap();
        assert_eq!(t.access_token, "at-1");
        assert_eq!(t.refresh_token.as_deref(), Some("rt-1"));
        assert_eq!(t.expires_at, Some(EXP_OLD));
        assert_eq!(t.email.as_deref(), Some("user@example.com"));
        assert!(stored_oauth_tokens(&oauth_account("", Some("rt-1"), None)).is_none());
        let mut none = oauth_account("x", None, None);
        none.access_token = None;
        assert!(stored_oauth_tokens(&none).is_none());
    }

    #[test]
    fn persist_refreshed_tokens_missing_file_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        let path = sub.join("teamgrok.json");
        let out = persist_refreshed_tokens(
            &path,
            None,
            Some("uuid-grok-1"),
            "grok-1",
            &ours(&[("at-1", "rt-1")]),
            &refreshed("at-2", Some("rt-2"), Some(EXP_NEW)),
        )
        .unwrap();
        assert!(out.is_none());
        assert!(!path.exists());
        assert!(!PathBuf::from(format!("{}.lock", path.to_string_lossy())).exists());
        assert!(!sub.exists());
    }

    #[test]
    fn persist_refreshed_tokens_cas_match_writes_and_keeps_other_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("teamgrok.json");
        write_grok_config(&path, "at-1", "rt-1", EXP_OLD);
        let out = persist_refreshed_tokens(
            &path,
            None,
            Some("uuid-grok-1"),
            "grok-1",
            &ours(&[("at-1", "rt-1")]),
            &refreshed("at-2", Some("rt-2"), Some(EXP_NEW)),
        )
        .unwrap()
        .unwrap();
        assert!(!out.conflict);
        assert_eq!(out.account.access_token.as_deref(), Some("at-2"));
        assert_eq!(out.account.refresh_token.as_deref(), Some("rt-2"));

        let raw: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let acc = &raw["accounts"][0];
        assert_eq!(acc["accessToken"], "at-2");
        assert_eq!(acc["refreshToken"], "rt-2");
        assert_eq!(acc["expiresAt"], EXP_NEW);
        // Everything the refresh did not produce survives the rewrite.
        assert_eq!(acc["accountUuid"], "uuid-grok-1");
        assert_eq!(acc["email"], "user@example.com");
        assert_eq!(acc["priority"], 3);
        assert_eq!(acc["extraFlag"], 7);
        assert_eq!(raw["customTop"]["keep"], true);
        assert_eq!(raw["provider"], "grok");
        // The cross-process lock is released.
        assert!(!PathBuf::from(format!("{}.lock", path.to_string_lossy())).exists());

        // Unknown identity: nothing to persist into.
        let none = persist_refreshed_tokens(
            &path,
            None,
            Some("uuid-other"),
            "other",
            &ours(&[("at-2", "rt-2")]),
            &refreshed("at-3", Some("rt-3"), Some(EXP_EXTERNAL)),
        )
        .unwrap();
        assert!(none.is_none());
        assert_eq!(disk_account(&path)["accessToken"], "at-2");
    }

    #[test]
    fn persist_refreshed_tokens_keeps_newer_external_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("teamgrok.json");
        // Another process already rotated rt-1 and saved a later-expiring credential.
        write_grok_config(&path, "at-external", "rt-external", EXP_EXTERNAL);
        let before = fs::read(&path).unwrap();
        let out = persist_refreshed_tokens(
            &path,
            None,
            Some("uuid-grok-1"),
            "grok-1",
            &ours(&[("at-1", "rt-1")]),
            &refreshed("at-2", Some("rt-2"), Some(EXP_NEW)),
        )
        .unwrap()
        .unwrap();
        assert!(out.conflict);
        assert_eq!(out.account.access_token.as_deref(), Some("at-external"));
        assert_eq!(out.account.refresh_token.as_deref(), Some("rt-external"));
        assert_eq!(out.account.expires_at, Some(EXP_EXTERNAL));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(!PathBuf::from(format!("{}.lock", path.to_string_lossy())).exists());
    }

    #[test]
    fn persist_refreshed_tokens_overwrites_any_link_of_our_own_chain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("teamgrok.json");
        // An earlier save of ours carried the middle link there; the expiries are equal, so only
        // chain membership tells our spent link from another process's credential.
        write_grok_config(&path, "at-4", "rt-4", EXP_NEW);
        let out = persist_refreshed_tokens(
            &path,
            None,
            Some("uuid-grok-1"),
            "grok-1",
            &ours(&[("at-3", "rt-3"), ("at-4", "rt-4"), ("at-5", "rt-5")]),
            &refreshed("at-5", Some("rt-5"), Some(EXP_NEW)),
        )
        .unwrap()
        .unwrap();
        assert!(!out.conflict);
        let acc = disk_account(&path);
        assert_eq!(acc["accessToken"], "at-5");
        assert_eq!(acc["refreshToken"], "rt-5");

        // The same expiry from outside the chain is another writer's credential: kept.
        write_grok_config(&path, "at-other", "rt-other", EXP_NEW);
        let out = persist_refreshed_tokens(
            &path,
            None,
            Some("uuid-grok-1"),
            "grok-1",
            &ours(&[("at-4", "rt-4"), ("at-5", "rt-5")]),
            &refreshed("at-6", Some("rt-6"), Some(EXP_NEW)),
        )
        .unwrap()
        .unwrap();
        assert!(out.conflict);
        assert_eq!(disk_account(&path)["accessToken"], "at-other");
    }

    #[test]
    fn persist_refreshed_tokens_overwrites_staler_disk_credential() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("teamgrok.json");
        // An earlier save of ours failed: the disk pair is not the one we refreshed from, but older.
        write_grok_config(&path, "at-0", "rt-0", EXP_OLD);
        let out = persist_refreshed_tokens(
            &path,
            None,
            Some("uuid-grok-1"),
            "grok-1",
            &ours(&[("at-1", "rt-1")]),
            &refreshed("at-2", Some("rt-2"), Some(EXP_NEW)),
        )
        .unwrap()
        .unwrap();
        assert!(!out.conflict);
        let acc = disk_account(&path);
        assert_eq!(acc["accessToken"], "at-2");
        assert_eq!(acc["refreshToken"], "rt-2");
        assert_eq!(acc["expiresAt"], EXP_NEW);
        assert_eq!(acc["extraFlag"], 7);
        assert_eq!(acc["priority"], 3);
    }

    use std::sync::Arc;

    fn lock_path_of(cfg: &Path) -> PathBuf {
        PathBuf::from(format!("{}.lock", cfg.to_string_lossy()))
    }

    fn age_file(path: &Path, by: Duration) {
        let f = OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(SystemTime::now() - by).unwrap();
    }

    /// A pid that certainly belonged to a process that has already exited.
    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[test]
    fn config_lock_reclaims_empty_or_corrupt_lock_instead_of_deadlocking() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("teamclaude.json");
        let lock = lock_path_of(&cfg);

        // An old 0-byte lock (writer crashed between create and write) is reclaimed at once, on
        // its mtime alone. The watch-for-unchanged-content path needs the full grace (60 s) while
        // the attempt gives up after 30 s, so acquiring at all proves the mtime path took it —
        // no wall-clock bound that a loaded machine could miss.
        fs::write(&lock, b"").unwrap();
        age_file(&lock, Duration::from_secs(120));
        let guard =
            acquire_config_lock_with_grace(&cfg, Duration::from_secs(30), Duration::from_secs(60))
                .unwrap();
        let rec: LockRecord = serde_json::from_str(&fs::read_to_string(&lock).unwrap()).unwrap();
        assert_eq!(rec.pid, std::process::id());
        drop(guard);
        assert!(!lock.exists());

        // A fresh corrupt lock is reclaimed once it stays unchanged for the grace period. Its
        // mtime is in the future (a skewed clock), so the mtime path can never fire and only the
        // watched-unchanged path can: acquisition cannot come before the grace has elapsed since
        // the attempt started, however slowly this test runs.
        let started = Instant::now();
        fs::write(&lock, b"{\"pid\":").unwrap();
        OpenOptions::new()
            .write(true)
            .open(&lock)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(3600))
            .unwrap();
        let guard =
            acquire_config_lock_with_grace(&cfg, Duration::from_secs(30), Duration::from_millis(200))
                .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(200));
        drop(guard);
        assert!(!lock.exists());

        // No candidate / tombstone leftovers next to the config.
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".candidate-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn config_lock_reclaims_dead_owner_but_waits_for_live_owner() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("teamcodex.json");
        let lock = lock_path_of(&cfg);

        let dead =
            serde_json::to_string(&LockRecord { pid: dead_pid(), nonce: "dead".into(), start_token: None }).unwrap();
        fs::write(&lock, &dead).unwrap();
        let guard = acquire_config_lock(&cfg, HANG_GUARD).unwrap();
        drop(guard);

        // A live owner (this process, another nonce) is never stolen: the attempt times out and
        // the owner's record is left untouched.
        let live = serde_json::to_string(&LockRecord {
            pid: std::process::id(),
            nonce: "other-thread".into(),
            start_token: None,
        })
        .unwrap();
        fs::write(&lock, &live).unwrap();
        age_file(&lock, Duration::from_secs(600));
        let err = acquire_config_lock(&cfg, NEVER_HAPPENS).err().unwrap();
        assert!(err.to_string().contains("Timed out"), "{err:#}");
        assert_eq!(fs::read_to_string(&lock).unwrap(), live);
    }

    /// The owner died holding the lock and its pid went to a process that lives on: to another
    /// program, or (in a container, where pids start over) to this very process.
    #[test]
    fn config_lock_reclaims_a_lock_whose_owner_pid_was_reused() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("teamclaude.json");
        let lock = lock_path_of(&cfg);
        // `sort` runs until its input ends.
        let mut other = std::process::Command::new("sort")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let record = |pid: u32, token: Option<&str>| {
            let mut rec = serde_json::json!({ "pid": pid, "nonce": "dead" });
            if let Some(token) = token {
                rec["startToken"] = token.into();
            }
            fs::write(&lock, rec.to_string()).unwrap();
            age_file(&lock, Duration::from_secs(600));
        };
        for pid in [std::process::id(), other.id()] {
            record(pid, Some("the process that had this pid before"));
            let guard = acquire_config_lock(&cfg, HANG_GUARD).unwrap();
            // The new owner's record tells it apart from whoever gets its pid next.
            let own: serde_json::Value = serde_json::from_str(&fs::read_to_string(&lock).unwrap()).unwrap();
            let token = teamproxy_platform::process_start_token(std::process::id());
            assert_eq!((own["pid"].as_u64(), own["startToken"].as_str()), (Some(std::process::id().into()), token.as_deref()));
            drop(guard);
            assert!(!lock.exists());

            // The process that wrote the record, however old the lock is, and a record of an older
            // build, which names only the pid, are waited for.
            let live = teamproxy_platform::process_start_token(pid).unwrap();
            for held in [Some(live.as_str()), None] {
                record(pid, held);
                let err = acquire_config_lock(&cfg, NEVER_HAPPENS).err().unwrap();
                assert!(err.to_string().contains("Timed out"), "{err:#}");
                assert!(lock.exists());
            }
        }
        drop(other.stdin.take());
        other.wait().unwrap();
    }

    #[test]
    fn stale_lock_reclaim_never_removes_a_lock_that_changed_since_inspection() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("c.json.lock");
        fs::write(&lock, b"{\"pid\":1,\"nonce\":\"new-live-owner\"}").unwrap();
        // We judged an older (stale) content; the file now holds a different owner.
        assert!(reclaim_stale_lock(&lock, b"{\"pid\":1,\"nonce\":\"stale\"}").unwrap());
        assert!(lock.exists());
        // The judged content is removed.
        assert!(reclaim_stale_lock(&lock, b"{\"pid\":1,\"nonce\":\"new-live-owner\"}").unwrap());
        assert!(!lock.exists());
        // Missing lock: nothing to do, retry immediately.
        assert!(reclaim_stale_lock(&lock, b"x").unwrap());
    }

    #[test]
    fn stale_lock_reclaim_unlocks_recover_file_even_with_cloned_fd() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("c.json.lock");
        fs::write(&lock, b"{\"pid\":1,\"nonce\":\"stale\"}").unwrap();
        // Hold a cloned handle to the same open file description (simulating a child in the
        // fork-to-exec window) across reclaim_stale_lock returning: without explicit unlock(),
        // the recover flock stays held and the immediate second reclaim returns Ok(false).
        let mut dup = None;
        assert!(
            reclaim_stale_lock_with(&lock, b"{\"pid\":1,\"nonce\":\"other\"}", |f| {
                dup = Some(f.try_clone().unwrap());
            })
            .unwrap()
        );
        assert!(dup.is_some());
        assert!(
            reclaim_stale_lock(&lock, b"{\"pid\":1,\"nonce\":\"stale\"}").unwrap(),
            "recover lock must be explicitly unlocked even while a cloned fd stays open"
        );
        assert!(!lock.exists());
        drop(dup);
    }

    #[test]
    fn config_lock_serializes_concurrent_read_modify_write() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Arc::new(dir.path().join("teamagy.json"));
        let counter = Arc::new(dir.path().join("counter"));
        fs::write(&*counter, "0").unwrap();
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let cfg = Arc::clone(&cfg);
                let counter = Arc::clone(&counter);
                thread::spawn(move || {
                    for _ in 0..15 {
                        // The lock is not fair: a releasing thread re-acquires at once while
                        // waiters poll every 20–50 ms, so one waiter can sit out every other
                        // thread's whole run (90 cycles). On a heavily loaded machine a cycle can
                        // take hundreds of ms, which a 30 s bound missed (seen 3× under parallel
                        // cargo builds, never a broken exclusion). This test asserts exclusion,
                        // not fairness, so the bound only has to rule out a real deadlock.
                        let _g = acquire_config_lock(&cfg, Duration::from_secs(300)).unwrap();
                        let n: u32 = fs::read_to_string(&*counter).unwrap().parse().unwrap();
                        thread::yield_now();
                        fs::write(&*counter, (n + 1).to_string()).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(fs::read_to_string(&*counter).unwrap(), "90");
        assert!(!lock_path_of(&cfg).exists());
    }

    #[test]
    fn pool_config_mismatch_covers_gateway() {
        assert!(pool_config_mismatch(Some("gateway"), None, true));
        assert!(pool_config_mismatch(Some("gateway"), Some(PoolKind::Codex), true));
        assert!(!pool_config_mismatch(Some("gateway"), Some(PoolKind::Gateway), true));
        assert!(pool_config_mismatch(Some("anthropic"), Some(PoolKind::Gateway), true));
        assert!(!pool_config_mismatch(Some("codex"), None, true));
        assert!(!pool_config_mismatch(None, None, true));
    }

    #[test]
    fn omitted_proxy_port_resolves_to_pool_default() {
        let dir = tempfile::tempdir().unwrap();
        let load = |name: &str, body: &str| {
            let p = dir.path().join(name);
            fs::write(&p, body).unwrap();
            load_config(&p).unwrap().unwrap()
        };
        assert_eq!(load("a.json", r#"{"provider":"codex","proxy":{}}"#).proxy.port, 3457);
        assert_eq!(load("b.json", r#"{"provider":"gateway"}"#).proxy.port, 3461);
        assert_eq!(load("c.json", r#"{"provider":"grok","proxy":{"apiKey":"k"}}"#).proxy.port, 3459);
        assert_eq!(load("d.json", r#"{}"#).proxy.port, 3456);
        assert_eq!(load("e.json", r#"{"provider":"codex","proxy":{"port":19000}}"#).proxy.port, 19000);
        let raw: TeamProxyConfig = parse_json_text(r#"{"provider":"cursor"}"#).unwrap();
        assert_eq!(raw.proxy.port, 0);
        assert_eq!(raw.effective_port(), 3460);
    }

    fn oauth_input(uuid: Option<&str>, email: Option<&str>, at: &str, rt: Option<&str>) -> OAuthImportInput {
        OAuthImportInput {
            preferred_name: None,
            provider: PoolKind::Anthropic,
            source: "test".into(),
            account_uuid: uuid.map(str::to_string),
            account_id: None,
            email: email.map(str::to_string),
            team_id: None,
            plan_type: None,
            tier_id: None,
            project_id: None,
            access_token: at.into(),
            refresh_token: rt.map(str::to_string),
            id_token: None,
            expires_at: None,
        }
    }

    fn named(name: &str, uuid: Option<&str>, at: Option<&str>, rt: Option<&str>) -> AccountConfig {
        AccountConfig {
            name: name.into(),
            account_type: "oauth".into(),
            account_uuid: uuid.map(str::to_string),
            access_token: at.map(str::to_string),
            refresh_token: rt.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn plan_oauth_import_ignores_empty_tokens_and_never_overwrites_other_uuid_by_name() {
        // Empty tokens on both sides are not "the same refresh chain".
        let existing = vec![named("blank", None, Some(""), Some(""))];
        let plan = plan_oauth_import(&existing, oauth_input(None, None, "", Some("")));
        assert_eq!(plan.index, None);
        assert_eq!(plan.account.name, "account-1");

        // Same name, different account_uuid: appended under a suffixed name, never overwritten.
        let existing = vec![
            named("alice@example.com", Some("uuid-1"), Some("at-1"), Some("rt-1")),
            named("alice@example.com-2", Some("uuid-9"), Some("at-9"), Some("rt-9")),
        ];
        let plan = plan_oauth_import(
            &existing,
            oauth_input(Some("uuid-2"), Some("alice@example.com"), "at-2", Some("rt-2")),
        );
        assert_eq!(plan.index, None);
        assert_eq!(plan.account.name, "alice@example.com-3");
        assert_eq!(plan.account.account_uuid.as_deref(), Some("uuid-2"));

        // Same uuid: updates in place, name kept.
        let plan = plan_oauth_import(
            &existing,
            oauth_input(Some("uuid-1"), Some("alice@example.com"), "at-1b", Some("rt-1b")),
        );
        assert_eq!(plan.index, Some(0));
        assert_eq!(plan.account.name, "alice@example.com");

        // Matched by uuid but the chosen name belongs to another entry: suffixed, not duplicated.
        let mut input = oauth_input(Some("uuid-9"), None, "at-9b", Some("rt-9b"));
        input.preferred_name = Some("alice@example.com".into());
        let plan = plan_oauth_import(&existing, input);
        assert_eq!(plan.index, Some(1));
        assert_eq!(plan.account.name, "alice@example.com-2");

        // Same refresh chain on an entry without uuid is still found (JS rule kept).
        let existing = vec![named("legacy", None, Some("at-old"), Some("rt-same"))];
        let plan = plan_oauth_import(&existing, oauth_input(Some("uuid-3"), None, "at-new", Some("rt-same")));
        assert_eq!(plan.index, Some(0));
        assert_eq!(plan.account.name, "legacy");
    }

    /// A ChatGPT login of `user` in `workspace` (`account_uuid` is the workspace id every member shares).
    fn chatgpt_input(workspace: &str, user: Option<&str>, email: Option<&str>, rt: &str) -> OAuthImportInput {
        let mut auth = json!({ "chatgpt_account_id": workspace });
        if let Some(u) = user {
            auth["chatgpt_user_id"] = json!(u);
        }
        let access = crate::providers::test_support::fake_jwt(&json!({ "https://api.openai.com/auth": auth, "rt": rt }));
        OAuthImportInput {
            provider: PoolKind::Codex,
            account_id: Some(workspace.into()),
            ..oauth_input(Some(workspace), email, &access, Some(rt))
        }
    }

    #[test]
    fn plan_oauth_import_keeps_members_of_one_chatgpt_workspace_apart() {
        let alice = plan_oauth_import(&[], chatgpt_input("ws-1", Some("user-a"), Some("a@x.com"), "rt-a")).account;
        let accounts = vec![alice.clone()];

        // Another member of the same workspace is a new account; nothing of Alice's is replaced,
        // so there is nothing to revoke either.
        let bob = chatgpt_input("ws-1", Some("user-b"), Some("b@x.com"), "rt-b");
        let plan = plan_oauth_import(&accounts, bob.clone());
        assert_eq!(plan.index, None);
        assert_eq!(plan.account.name, "b@x.com");
        assert_eq!(plan.account.account_id.as_deref(), Some("ws-1"));
        assert_eq!(plan.previous_refresh_token, None);
        // Not even when the new login is told to take Alice's name.
        let mut named_alice = bob;
        named_alice.preferred_name = Some("a@x.com".into());
        let plan = plan_oauth_import(&accounts, named_alice);
        assert_eq!((plan.index, plan.account.name.as_str()), (None, "a@x.com-2"));
        assert_eq!(plan.previous_refresh_token, None);

        // Alice again — also after she changed her e-mail — updates her own entry.
        for email in ["a@x.com", "alice@new.com"] {
            let plan = plan_oauth_import(&accounts, chatgpt_input("ws-1", Some("user-a"), Some(email), "rt-a2"));
            assert_eq!(plan.index, Some(0), "{email}");
            assert_eq!(plan.account.name, "a@x.com");
            assert_eq!(plan.previous_refresh_token.as_deref(), Some("rt-a"));
        }
        // Alice in another workspace is another account.
        let plan = plan_oauth_import(&accounts, chatgpt_input("ws-2", Some("user-a"), Some("a@x.com"), "rt-a3"));
        assert_eq!(plan.index, None);
        assert_eq!(plan.previous_refresh_token, None);
    }

    #[test]
    fn plan_oauth_import_matches_a_chatgpt_entry_without_user_id_by_email_only() {
        let stored = |email: Option<&str>| {
            vec![AccountConfig {
                email: email.map(str::to_string),
                account_id: Some("ws-1".into()),
                ..named("old", Some("ws-1"), Some("opaque"), Some("rt-old"))
            }]
        };
        let login = |email: &str, rt: &str| chatgpt_input("ws-1", Some("user-a"), Some(email), rt);

        let plan = plan_oauth_import(&stored(Some("A@X.com")), login("a@x.com", "rt-new"));
        assert_eq!(plan.index, Some(0));
        assert_eq!(plan.previous_refresh_token.as_deref(), Some("rt-old"));
        let plan = plan_oauth_import(&stored(Some("a@x.com")), login("b@x.com", "rt-new"));
        assert_eq!((plan.index, plan.previous_refresh_token), (None, None));

        // No e-mail either: it cannot be told whose entry it is, not even by the same name …
        let mut same_name = login("a@x.com", "rt-new");
        same_name.preferred_name = Some("old".into());
        let plan = plan_oauth_import(&stored(None), same_name);
        assert_eq!((plan.index, plan.account.name.as_str()), (None, "old-2"));
        assert_eq!(plan.previous_refresh_token, None);
        // … unless it holds the very same refresh token.
        let plan = plan_oauth_import(&stored(None), login("a@x.com", "rt-old"));
        assert_eq!(plan.index, Some(0));
    }

    #[test]
    fn plan_oauth_import_never_takes_over_an_api_key_or_known_other_account_by_name() {
        let key = AccountConfig {
            name: "work".into(),
            account_type: "apikey".into(),
            api_key: Some("sk-key".into()),
            ..Default::default()
        };
        let mut input = oauth_input(Some("uuid-1"), Some("a@x.com"), "at", Some("rt"));
        input.preferred_name = Some("work".into());
        let plan = plan_oauth_import(&[key], input.clone());
        assert_eq!((plan.index, plan.account.name.as_str()), (None, "work-2"));

        // An entry that only recorded an e-mail is known to be somebody else's too …
        let other = AccountConfig { email: Some("b@x.com".into()), ..named("work", None, Some("at-b"), Some("rt-b")) };
        let plan = plan_oauth_import(&[other], input.clone());
        assert_eq!((plan.index, plan.account.name.as_str()), (None, "work-2"));
        assert_eq!(plan.previous_refresh_token, None);
        // … while one that never recorded any identity is still filled in by name, unproven.
        let blank = named("work", None, Some("at-old"), Some("rt-old"));
        let plan = plan_oauth_import(&[blank], input);
        assert_eq!((plan.index, plan.account.name.as_str()), (Some(0), "work"));
        assert_eq!(plan.previous_refresh_token, None);
    }

    #[test]
    fn plan_oauth_import_finds_a_cursor_entry_saved_under_the_token_subject() {
        // Builds up to 2.0.45 saved the JWT `sub` when `GetMe` failed; the user id is another value.
        let existing = vec![named("cursor-1", Some("auth0|user_1"), Some("at-old"), Some("rt-old"))];
        let input = |sub: &str| {
            let at = crate::providers::test_support::fake_jwt(&json!({ "sub": sub }));
            OAuthImportInput { provider: PoolKind::Cursor, ..oauth_input(Some("4242"), None, &at, Some("rt-new")) }
        };
        let plan = plan_oauth_import(&existing, input("auth0|user_1"));
        assert_eq!(plan.index, Some(0));
        assert_eq!(plan.account.account_uuid.as_deref(), Some("4242"));
        assert_eq!(plan_oauth_import(&existing, input("auth0|user_2")).index, None);
    }

    #[test]
    fn unused_memory_keys_are_no_longer_written_but_kept_when_present() {
        let keys = ["maxBufferedRequestBytes", "maxBufferedResponseBytes", "continuityJitterMs"];
        for pool in [PoolKind::Anthropic, PoolKind::Codex] {
            let fresh = serde_json::to_value(TeamProxyConfig::create_default(pool)).unwrap();
            for key in keys {
                assert!(fresh.get(key).is_none(), "{key}");
            }
        }
        // An existing file that names them loads as before and is written back unchanged.
        let old: TeamProxyConfig = parse_json_text(
            r#"{"maxBufferedRequestBytes":1048576,"maxBufferedResponseBytes":7,"continuityJitterMs":250}"#,
        )
        .unwrap();
        let saved = serde_json::to_value(&old).unwrap();
        assert_eq!(keys.map(|k| saved[k].as_u64()), [Some(1_048_576), Some(7), Some(250)]);
    }

    #[test]
    fn redact_log_line_restores_canonical_credential_patterns() {
        let cases = [
            (r#"{"access_token":"abc123secret","x":1}"#, r#"{"access_token":"[redacted]","x":1}"#),
            ("refresh_token=rt-value&grant_type=refresh", "refresh_token=[redacted]&grant_type=refresh"),
            (r#""apiKey": "my-plain-key""#, r#""apiKey": "[redacted]""#),
            ("client_secret: s3cr3t", "client_secret: [redacted]"),
            ("password=hunter2", "password=[redacted]"),
            ("x-api-key: abcdef", "x-api-key: [redacted]"),
            ("X-Api-Key: abcdef", "X-Api-Key: [redacted]"),
            ("idToken=eyJx", "idToken=[redacted]"),
            ("token 1//0gAbCdEfGhIjKlMnOpQrSt end", "token [redacted] end"),
            ("key byok-My_Custom-Secret.Value9 end", "key [redacted] end"),
            ("key byok-0123456789abcdef0123456789 end", "key [redacted] end"),
            ("Authorization: Bearer abcdefgh12345", "Authorization: [redacted]"),
            ("upstream said Bearer abcdefgh12345 twice", "upstream said Bearer [redacted] twice"),
        ];
        for (input, expected) in cases {
            assert_eq!(redact_log_line(input), expected, "input: {input}");
        }
        // Ordinary text is untouched.
        for plain in [
            "byok surface enabled",
            "a/1//short",
            "passwords are hashed",
            "my_access_token_count 3",
            "token refresh failed (HTTP 400)",
            "cookies: 3 cached",
            "x-token-count=4",
            "keyboard_layout set",
            "AIzaShort",
        ] {
            assert_eq!(redact_log_line(plain), plain);
        }
    }

    #[test]
    fn redact_log_line_covers_tokens_hashes_provider_keys_and_credential_headers() {
        let cases = [
            // `token` / `remoteToken` / `passwordHash` / `password_hash`, double and single quotes.
            (r#"{"token":"rt-abcdef","x":1}"#, r#"{"token":"[redacted]","x":1}"#),
            ("{'token': 'rt-abcdef'}", "{'token': '[redacted]'}"),
            (r#""remoteToken": "tok-123""#, r#""remoteToken": "[redacted]""#),
            ("{'remoteToken':'tok-123'}", "{'remoteToken':'[redacted]'}"),
            (r#"{"passwordHash":"abc"}"#, r#"{"passwordHash":"[redacted]"}"#),
            ("password_hash='abc'", "password_hash='[redacted]'"),
            ("token=abc&x=1", "token=[redacted]&x=1"),
            // PBKDF2 hashes anywhere in the text.
            (
                "stored pbkdf2-sha256$100000$00ff$aabbcc end",
                "stored [redacted] end",
            ),
            // Provider key shapes.
            (
                "key key_0123456789abcdef0123456789ABCDEF ok",
                "key [redacted] ok",
            ),
            ("grok xai-AbCdEf0123456789_- ok", "grok [redacted] ok"),
            (
                "google AIzaSyA0123456789abcdefghijklmnopqrstuv ok",
                "google [redacted] ok",
            ),
            // Credential headers, whatever the scheme, to the end of the line only.
            ("authorization: Digest user=x\nnext line", "authorization: [redacted]\nnext line"),
            ("Cookie: sid=abc; theme=dark", "Cookie: [redacted]"),
            ("set-cookie=sid=abc; Path=/", "set-cookie=[redacted]"),
            (r#"{"authorization":"Basic YWxpY2U6cHc="}"#, r#"{"authorization":[redacted]"#),
        ];
        for (input, expected) in cases {
            assert_eq!(redact_log_line(input), expected, "input: {input}");
        }
    }

    #[test]
    fn exposed_bind_refuses_weak_proxy_key_but_loopback_keeps_accepting_it() {
        let cfg = |host: Option<&str>, key: &str| {
            let mut c = TeamProxyConfig::create_default(PoolKind::Anthropic);
            c.proxy.host = host.map(str::to_string);
            c.proxy.api_key = Some(key.to_string());
            c
        };
        let strong = "tc-7f3a9c1e5b2d4f6a8c0e";
        // Empty keys never start, whatever the bind.
        for host in [Some("127.0.0.1"), Some("0.0.0.0"), None] {
            assert!(cfg(host, "  ").assert_safe_for_server().is_err(), "{host:?}");
        }
        // Loopback binds keep accepting short/placeholder keys (tests, local-only installs).
        for host in ["127.0.0.1", "localhost", "LOCALHOST", "::1", "[::1]", "127.0.0.2"] {
            for key in ["k", "short-key", "tc-change-me-to-a-secret", "replace", strong] {
                assert!(cfg(Some(host), key).assert_safe_for_server().is_ok(), "{host} {key}");
            }
        }
        // Exposed binds (omitted host = 0.0.0.0, wildcard, external IP, unparsable).
        for host in [None, Some(""), Some("0.0.0.0"), Some("::"), Some("[::]"), Some("192.168.1.20"), Some("my-host")] {
            for weak in ["k", "fifteen-chars-x", "tc-change-me-to-a-secret", "replace", "please-REPLACE-this-key"] {
                let err = cfg(host, weak).assert_safe_for_server().unwrap_err().to_string();
                assert!(err.contains("proxy.apiKey"), "{host:?} {weak}: {err}");
                assert!(!err.contains(weak), "the key must not be echoed: {err}");
            }
            assert!(cfg(host, strong).assert_safe_for_server().is_ok(), "{host:?}");
            assert!(cfg(host, "sixteen-chars-ok").assert_safe_for_server().is_ok(), "{host:?}");
        }
        // A generated default config (loopback host + CSPRNG key) is always safe, even exposed.
        let mut generated = TeamProxyConfig::create_default(PoolKind::Codex);
        assert!(generated.assert_safe_for_server().is_ok());
        generated.proxy.host = Some("0.0.0.0".to_string());
        assert!(generated.assert_safe_for_server().is_ok());
    }

    #[test]
    fn overload_backoff_fields_round_trip_in_camel_case() {
        let cfg: TeamProxyConfig =
            parse_json_text(r#"{"overloadBackoffBaseMs":50,"overloadBackoffCapMs":75}"#).unwrap();
        assert_eq!(cfg.overload_backoff_base_ms, Some(50));
        assert_eq!(cfg.overload_backoff_cap_ms, Some(75));
        assert!(cfg.extra.is_empty());
        let raw = serde_json::to_value(&cfg).unwrap();
        assert_eq!(raw["overloadBackoffBaseMs"], 50);
        assert_eq!(raw["overloadBackoffCapMs"], 75);
        let unset = serde_json::to_value(TeamProxyConfig::create_default(PoolKind::Anthropic)).unwrap();
        assert!(unset.get("overloadBackoffBaseMs").is_none());
        assert!(unset.get("overloadBackoffCapMs").is_none());
    }

    #[test]
    fn load_config_assigns_unique_persistent_ids_and_fixes_duplicates_or_blanks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("teamgateway.json");
        let raw = r#"{
            "provider": "gateway",
            "proxy": { "port": 3461, "apiKey": "tc-test-key-0123456789abcdef" },
            "accounts": [
                { "name": "opengateway-1", "type": "apikey", "apiKey": "sk-key-1" },
                { "name": "opengateway-2", "type": "apikey", "apiKey": "sk-key-2" }
            ]
        }"#;
        fs::write(&path, raw).unwrap();

        let _cfg1 = load_config(&path).unwrap().unwrap();
        let disk1: Value = parse_json_text(&fs::read_to_string(&path).unwrap()).unwrap();
        let id0 = disk1["accounts"][0]["id"].as_str().unwrap_or("").to_string();
        let id1 = disk1["accounts"][1]["id"].as_str().unwrap_or("").to_string();
        assert!(!id0.is_empty(), "first account must receive a non-empty persisted id");
        assert!(!id1.is_empty(), "second account must receive a non-empty persisted id");
        assert_ne!(id0, id1, "assigned account ids must be unique");

        // Reloading must keep the exact same ids.
        let _cfg2 = load_config(&path).unwrap().unwrap();
        let disk2: Value = parse_json_text(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(disk2["accounts"][0]["id"].as_str(), Some(id0.as_str()));
        assert_eq!(disk2["accounts"][1]["id"].as_str(), Some(id1.as_str()));

        // Duplicate or blank ids must be healed and saved uniquely.
        let dup_path = dir.path().join("teamgateway-dup.json");
        let dup_raw = r#"{
            "provider": "gateway",
            "proxy": { "port": 3461, "apiKey": "tc-test-key-0123456789abcdef" },
            "accounts": [
                { "id": "dup-id", "name": "a1", "type": "apikey", "apiKey": "sk-1" },
                { "id": "dup-id", "name": "a2", "type": "apikey", "apiKey": "sk-2" },
                { "id": "   ", "name": "a3", "type": "apikey", "apiKey": "sk-3" }
            ]
        }"#;
        fs::write(&dup_path, dup_raw).unwrap();
        let _cfg_dup = load_config(&dup_path).unwrap().unwrap();
        let disk_dup: Value = parse_json_text(&fs::read_to_string(&dup_path).unwrap()).unwrap();
        let ids: Vec<String> = (0..3)
            .map(|i| disk_dup["accounts"][i]["id"].as_str().unwrap_or("").trim().to_string())
            .collect();
        assert_eq!(ids[0], "dup-id", "first occurrence of valid id should be preserved");
        assert!(ids.iter().all(|s| !s.is_empty()), "all ids must be non-empty: {ids:?}");
        let uniq: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
        assert_eq!(uniq.len(), 3, "healed ids must all be unique: {ids:?}");
    }

    #[test]
    fn validate_account_name_enforces_rules_and_allows_bracket_alias() {
        let accounts = vec![
            AccountConfig {
                id: "acc_1".to_string(),
                name: "opengateway-1".to_string(),
                ..Default::default()
            },
            AccountConfig {
                id: "acc_2".to_string(),
                name: "alpha-2".to_string(),
                ..Default::default()
            },
        ];
        // Trims surrounding whitespace & allows bracketed HUD alias.
        assert_eq!(
            validate_account_name("  lt-1 [cine]  ", &accounts, Some(0)).unwrap(),
            "lt-1 [cine]"
        );
        // Keeping own name is allowed when exclude_index is self.
        assert_eq!(
            validate_account_name("opengateway-1", &accounts, Some(0)).unwrap(),
            "opengateway-1"
        );
        // Empty / whitespace rejected.
        assert!(validate_account_name("", &accounts, Some(0)).is_err());
        assert!(validate_account_name("   ", &accounts, Some(0)).is_err());
        // Duplicate within pool rejected.
        assert!(validate_account_name("alpha-2", &accounts, Some(0)).is_err());
        assert!(validate_account_name("  alpha-2  ", &accounts, Some(0)).is_err());
        // Control chars / newlines rejected.
        assert!(validate_account_name("bad\nname", &accounts, Some(0)).is_err());
        assert!(validate_account_name("bad\rname", &accounts, Some(0)).is_err());
        assert!(validate_account_name("bad\tname", &accounts, Some(0)).is_err());
        assert!(validate_account_name("bad\0name", &accounts, Some(0)).is_err());
        // 64 Unicode chars allowed, 65 rejected (test with multibyte Korean chars).
        let ok64 = "가".repeat(64);
        let too_long65 = "가".repeat(65);
        assert_eq!(validate_account_name(&ok64, &accounts, Some(0)).unwrap(), ok64);
        assert!(validate_account_name(&too_long65, &accounts, Some(0)).is_err());
    }

    #[test]
    fn load_config_never_clobbers_locked_writer_when_lock_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("teamclaude.json");
        let initial = r#"{
            "provider": "anthropic",
            "proxy": { "port": 3456, "apiKey": "tc-lock-test-0123456789abcdef" },
            "accounts": [
                { "name": "opengateway-1", "type": "apikey", "apiKey": "sk-OLD" }
            ]
        }"#;
        fs::write(&path, initial).unwrap();

        // Hold the config lock while updating the file on disk (simulating token rotation or
        // `atomic_config_update` in another process).
        let guard = acquire_config_lock(&path, HANG_GUARD).unwrap();
        let updated = r#"{
            "provider": "anthropic",
            "proxy": { "port": 3456, "apiKey": "tc-lock-test-0123456789abcdef" },
            "accounts": [
                { "name": "opengateway-1", "type": "apikey", "apiKey": "sk-NEW" }
            ]
        }"#;
        fs::write(&path, updated).unwrap();

        // A concurrent reader that cannot acquire the lock must never write without the lock
        // and must return the unpersisted config (empty id) rather than a random ephemeral id.
        let loaded =
            load_config_with_ops(&path, NEVER_HAPPENS, save_config_atomic)
                .unwrap()
                .unwrap();
        assert!(
            loaded.accounts[0].id.is_empty(),
            "unpersisted load must not invent ephemeral ids: {:?}",
            loaded.accounts[0].id
        );
        drop(guard);

        let disk_after: Value = parse_json_text(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            disk_after["accounts"][0]["apiKey"], "sk-NEW",
            "locked writer's update must not be clobbered"
        );
        // Once the lock is free, the next `load_config` persists a stable id while keeping sk-NEW.
        let migrated = load_config(&path).unwrap().unwrap();
        assert!(!migrated.accounts[0].id.is_empty());
        assert_eq!(migrated.accounts[0].api_key.as_deref(), Some("sk-NEW"));
    }

    #[test]
    fn plan_oauth_import_keeps_custom_renamed_name_on_relogin() {
        let existing = vec![AccountConfig {
            id: "acc_custom_1".to_string(),
            name: "main [cine]".to_string(),
            account_type: "oauth".to_string(),
            account_uuid: Some("uuid-1".to_string()),
            email: Some("alice@example.com".to_string()),
            access_token: Some("at-old".to_string()),
            refresh_token: Some("rt-old".to_string()),
            ..Default::default()
        }];
        let plan = plan_oauth_import(
            &existing,
            oauth_input(Some("uuid-1"), Some("alice@example.com"), "at-new", Some("rt-new")),
        );
        assert_eq!(plan.index, Some(0));
        assert_eq!(plan.account.id, "acc_custom_1");
        assert_eq!(
            plan.account.name, "main [cine]",
            "re-logging in without --name must preserve the user's custom account name"
        );

        // Explicit --name still overrides when the caller asks for a new name.
        let mut with_pref =
            oauth_input(Some("uuid-1"), Some("alice@example.com"), "at-new2", Some("rt-new2"));
        with_pref.preferred_name = Some("work-explicit".to_string());
        let plan2 = plan_oauth_import(&existing, with_pref);
        assert_eq!(plan2.index, Some(0));
        assert_eq!(plan2.account.id, "acc_custom_1");
        assert_eq!(plan2.account.name, "work-explicit");
    }

    #[test]
    fn load_config_propagates_error_when_persisting_account_ids_fails_and_readonly_still_works() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("teamclaude.json");
        let raw = r#"{
            "provider": "anthropic",
            "proxy": { "port": 3456, "apiKey": "tc-ro-test-0123456789abcdef" },
            "accounts": [
                { "name": "opengateway-1", "type": "apikey", "apiKey": "sk-1" }
            ]
        }"#;
        fs::write(&path, raw).unwrap();

        let err = load_config_with_ops(&path, HANG_GUARD, |_, _| {
            Err(anyhow!("simulated read-only filesystem"))
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("failed to persist normalized account ids"),
            "unexpected error: {err:#}"
        );
        // Disk remained untouched on failure.
        assert_eq!(fs::read_to_string(&path).unwrap(), raw);
        // Strictly read-only inspection (`doctor`) still succeeds without writing to disk.
        let ro = load_config_readonly(&path).unwrap().unwrap();
        assert_eq!(ro.accounts[0].name, "opengateway-1");
        assert_eq!(fs::read_to_string(&path).unwrap(), raw);
    }

    #[test]
    fn identity_rule_and_find_index_agree_on_strict_id_then_uuid_then_name_priority() {
        let accounts = vec![
            AccountConfig {
                id: "acc_1".to_string(),
                name: "same-name".to_string(),
                account_uuid: Some("uuid-1".to_string()),
                ..Default::default()
            },
            AccountConfig {
                id: String::new(),
                name: "legacy-no-id".to_string(),
                account_uuid: Some("uuid-2".to_string()),
                ..Default::default()
            },
        ];
        // When both sides carry an id, id takes strict precedence over uuid and name in both
        // `same_account_identity` and `find_account_index_by_identity`.
        assert!(!same_account_identity(
            Some("acc_1"),
            Some("uuid-1"),
            "same-name",
            Some("acc_other"),
            Some("uuid-1"),
            "same-name",
        ));
        assert_eq!(
            find_account_index_by_identity(
                &accounts,
                Some("acc_other"),
                Some("uuid-1"),
                "same-name"
            ),
            None
        );
        // Same id matches even if name changed and uuid is absent.
        assert_eq!(
            find_account_index_by_identity(&accounts, Some("acc_1"), None, "renamed"),
            Some(0)
        );
        // Missing id on either side falls back to uuid.
        assert_eq!(
            find_account_index_by_identity(&accounts, Some("acc_new"), Some("uuid-2"), "other"),
            Some(1)
        );
        assert_eq!(
            find_account_index_by_identity(&accounts, None, Some("uuid-1"), "other"),
            Some(0)
        );
    }
}
