//! Persistent configuration (`0600`), isolated runtime API key file (`0600`), and official
//! `tunnel-client` `tunnel.yaml` renderer for the `teamcodex` ChatGPT Dot bridge.

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

use super::spec::{
    allowed_efforts_for, clamp_dot_effort, normalize_dot_model, DEFAULT_DOT_EFFORT,
    DEFAULT_DOT_MODEL, DOT_MODELS,
};
use crate::config::{get_config_path, PoolKind, TeamProxyConfig};

/// Environment override pointing to an explicit `codex-dot` state directory.
pub const DOT_DIR_ENV: &str = "TEAMPROXY_CODEX_DOT_DIR";
pub const DEFAULT_CONTROL_PLANE_URL: &str = "https://api.openai.com";
pub const DEFAULT_TUNNEL_HEALTH_PORT: u16 = 18080;
pub const DEFAULT_TURN_TIMEOUT_SECS: u64 = 1800;
pub const MIN_TURN_TIMEOUT_SECS: u64 = 10;
pub const MAX_TURN_TIMEOUT_SECS: u64 = 3600;

const CONFIG_FILENAME: &str = "config.json";
const RUNTIME_KEY_FILENAME: &str = "runtime.key";
const TUNNEL_YAML_FILENAME: &str = "tunnel.yaml";
const SPOOL_DIRNAME: &str = "spool";

fn default_true() -> bool {
    true
}

fn default_dot_model() -> String {
    DEFAULT_DOT_MODEL.to_string()
}

fn default_dot_effort() -> String {
    DEFAULT_DOT_EFFORT.to_string()
}

fn default_tunnel_health_port() -> u16 {
    DEFAULT_TUNNEL_HEALTH_PORT
}

fn default_turn_timeout_secs() -> u64 {
    DEFAULT_TURN_TIMEOUT_SECS
}

/// How `teamcodex` reaches the user's personal ChatGPT Dot when Dot mode is checked ON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DotTransportMode {
    /// Zero-setup default: talks directly to the user's signed-in `ego-browser` ChatGPT Dot page
    /// (`https://chatgpt.com/dots/<id>`) without Tunnel ID, API key, Connectors, or `tunnel-client`.
    #[default]
    Ego,
    /// Headless / server option: pure-Rust built-in OpenAI Secure MCP Tunnel poller (`GET /poll` +
    /// `POST /response` -> in-memory `DotMcpServer`), requiring zero external `tunnel-client` install.
    Tunnel,
}

impl DotTransportMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ego => "ego",
            Self::Tunnel => "tunnel",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ego" | "browser" | "web" => Ok(Self::Ego),
            "tunnel" | "mcp" => Ok(Self::Tunnel),
            other => bail!("알 수 없는 Dot 연결 모드입니다: {other} (지원: ego, tunnel)"),
        }
    }
}

/// On-disk settings for `teamcodex`'s ChatGPT Dot mode (`<dot_dir>/config.json`).
///
/// When `enabled` is `true`, `teamcodex` stops using Codex OAuth accounts/upstreams and routes all
/// Codex CLI / BYOK requests exclusively through the ChatGPT Dot bridge.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DotBridgeConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub transport: DotTransportMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ego_profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_plane_base_url: Option<String>,
    #[serde(default = "default_tunnel_health_port")]
    pub tunnel_health_port: u16,
    #[serde(default = "default_dot_model")]
    pub default_dot_model: String,
    #[serde(default = "default_dot_effort")]
    pub default_effort: String,
    #[serde(default = "default_turn_timeout_secs")]
    pub turn_timeout_secs: u64,
    #[serde(default = "default_true")]
    pub auto_start_tunnel: bool,
    /// Offline loopback integration-test hook only (`false` in all real installs).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_loopback_webhooks: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for DotBridgeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            transport: DotTransportMode::Ego,
            ego_profile_id: None,
            tunnel_id: None,
            organization_id: None,
            control_plane_base_url: None,
            tunnel_health_port: DEFAULT_TUNNEL_HEALTH_PORT,
            default_dot_model: default_dot_model(),
            default_effort: default_dot_effort(),
            turn_timeout_secs: DEFAULT_TURN_TIMEOUT_SECS,
            auto_start_tunnel: true,
            allow_loopback_webhooks: false,
            extra: Map::new(),
        }
    }
}

impl DotBridgeConfig {
    pub fn normalized(mut self) -> Self {
        self.ego_profile_id = clean_opt_token(self.ego_profile_id.as_deref());
        self.tunnel_id = clean_opt_token(self.tunnel_id.as_deref());
        self.organization_id = clean_opt_token(self.organization_id.as_deref());
        self.control_plane_base_url = clean_opt_token(self.control_plane_base_url.as_deref());
        if !DOT_MODELS.contains(&self.default_dot_model.as_str()) {
            self.default_dot_model = normalize_dot_model(Some(&self.default_dot_model), DEFAULT_DOT_MODEL);
        }
        if !allowed_efforts_for(&self.default_dot_model).contains(&self.default_effort.as_str()) {
            self.default_effort =
                clamp_dot_effort(&self.default_dot_model, Some(&self.default_effort), DEFAULT_DOT_EFFORT);
        }
        self.turn_timeout_secs = self
            .turn_timeout_secs
            .clamp(MIN_TURN_TIMEOUT_SECS, MAX_TURN_TIMEOUT_SECS);
        self
    }

    pub fn effective_control_plane_url(&self) -> &str {
        self.control_plane_base_url
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(DEFAULT_CONTROL_PLANE_URL)
    }
}

fn clean_opt_token(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Validate a user-supplied OpenAI tunnel ID (`tunnel_...`) or organization ID.
pub fn validate_identifier(label: &str, value: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        bail!("{label} 값이 비어 있습니다.");
    }
    if trimmed.len() > 160
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\'' | '\\'))
    {
        bail!("{label} 형식이 올바르지 않습니다(공백·따옴표·제어문자 불가).");
    }
    Ok(trimmed.to_string())
}

/// Default canonical directory for the machine-wide `teamcodex` Dot bridge.
pub fn default_dot_dir() -> PathBuf {
    if let Some(env_dir) = std::env::var_os(DOT_DIR_ENV).filter(|v| !v.is_empty()) {
        return teamproxy_platform::expand_tilde(&env_dir.to_string_lossy());
    }
    teamproxy_platform::default_config_dir()
        .join("teamproxy")
        .join("codex-dot")
}

/// Resolve the `codex-dot` directory for a given pool config and config file path.
///
/// - Explicit `dotDir` in the pool config JSON wins first (test hook / custom layout).
/// - Next [`DOT_DIR_ENV`] (`TEAMPROXY_CODEX_DOT_DIR`) wins.
/// - Next, if `config_path` is a non-default `--config /path/to/foo.json`, a sibling `<foo>.dot`
///   folder is used so isolated test servers never touch the user's real `~/.config`.
/// - Otherwise `<default_config_dir>/teamproxy/codex-dot` is used.
pub fn resolve_dot_dir(cfg: Option<&TeamProxyConfig>, config_path: Option<&Path>) -> PathBuf {
    if let Some(explicit) = cfg
        .and_then(|c| c.extra.get("dotDir"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return teamproxy_platform::expand_tilde(explicit);
    }
    if let Some(env_dir) = std::env::var_os(DOT_DIR_ENV).filter(|v| !v.is_empty()) {
        return teamproxy_platform::expand_tilde(&env_dir.to_string_lossy());
    }
    if let Some(path) = config_path {
        let canonical_codex = get_config_path(Some(PoolKind::Codex));
        if path != canonical_codex {
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("teamcodex");
            return parent.join(format!("{stem}.dot"));
        }
    }
    default_dot_dir()
}

pub fn dot_config_path(dot_dir: &Path) -> PathBuf {
    dot_dir.join(CONFIG_FILENAME)
}

pub fn runtime_api_key_path(dot_dir: &Path) -> PathBuf {
    dot_dir.join(RUNTIME_KEY_FILENAME)
}

pub fn tunnel_yaml_path(dot_dir: &Path) -> PathBuf {
    dot_dir.join(TUNNEL_YAML_FILENAME)
}

pub fn spool_dir(dot_dir: &Path) -> PathBuf {
    dot_dir.join(SPOOL_DIRNAME)
}

/// Load `<dot_dir>/config.json` (`Default` when absent).
pub fn load_dot_config(dot_dir: &Path) -> Result<DotBridgeConfig> {
    let path = dot_config_path(dot_dir);
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(DotBridgeConfig::default()),
        Err(e) => return Err(anyhow!("Dot 설정을 읽지 못했습니다({}): {e}", path.display())),
    };
    let stripped = text.strip_prefix('\u{feff}').unwrap_or(&text);
    if stripped.trim().is_empty() {
        return Ok(DotBridgeConfig::default());
    }
    let parsed: DotBridgeConfig = serde_json::from_str(stripped)
        .map_err(|e| anyhow!("Dot 설정 JSON 형식 오류({}): {e}", path.display()))?;
    Ok(parsed.normalized())
}

/// Quick non-throwing check used by hot paths: is ChatGPT Dot mode enabled in `dot_dir`?
pub fn is_dot_enabled_in(dot_dir: &Path) -> bool {
    load_dot_config(dot_dir).map(|c| c.enabled).unwrap_or(false)
}

/// Atomically persist `<dot_dir>/config.json` with `0600` private permissions.
pub fn save_dot_config(dot_dir: &Path, cfg: &DotBridgeConfig) -> Result<DotBridgeConfig> {
    teamproxy_platform::create_private_dir_all(dot_dir)?;
    let normalized = cfg.clone().normalized();
    if let Some(ref tid) = normalized.tunnel_id {
        validate_identifier("Tunnel ID", tid)?;
    }
    if let Some(ref oid) = normalized.organization_id {
        validate_identifier("Organization ID", oid)?;
    }
    let mut bytes = serde_json::to_vec_pretty(&normalized)?;
    bytes.push(b'\n');
    teamproxy_platform::write_atomic_file(&dot_config_path(dot_dir), &bytes, true)?;
    Ok(normalized)
}

/// Toggle `enabled` in `<dot_dir>/config.json` atomically without losing other fields.
pub fn set_dot_enabled(dot_dir: &Path, enabled: bool) -> Result<DotBridgeConfig> {
    let mut cfg = load_dot_config(dot_dir)?;
    cfg.enabled = enabled;
    save_dot_config(dot_dir, &cfg)
}

/// Atomically store the OpenAI Platform Runtime API Key (`Tunnels Read + Use`) in `<dot_dir>/runtime.key` (`0600`).
pub fn save_runtime_api_key(dot_dir: &Path, raw_key: &str) -> Result<()> {
    let trimmed = raw_key.trim();
    if trimmed.is_empty() {
        bail!("런타임 API 키가 비어 있습니다.");
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("런타임 API 키에 공백이나 제어문자를 포함할 수 없습니다.");
    }
    teamproxy_platform::create_private_dir_all(dot_dir)?;
    let mut content = trimmed.as_bytes().to_vec();
    content.push(b'\n');
    teamproxy_platform::write_atomic_file(&runtime_api_key_path(dot_dir), &content, true)?;
    Ok(())
}

/// Delete `<dot_dir>/runtime.key` if it exists.
pub fn clear_runtime_api_key(dot_dir: &Path) -> Result<bool> {
    let path = runtime_api_key_path(dot_dir);
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(anyhow!("런타임 API 키 파일을 지우지 못했습니다({}): {e}", path.display())),
    }
}

/// Whether a non-empty `<dot_dir>/runtime.key` is configured (never returns the secret).
pub fn has_runtime_api_key(dot_dir: &Path) -> bool {
    read_runtime_api_key(dot_dir).is_some()
}

/// Read the trimmed `<dot_dir>/runtime.key` for the built-in Rust tunnel poller (never logged).
pub fn read_runtime_api_key(dot_dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(runtime_api_key_path(dot_dir)).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn yaml_double_quote(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn shell_token_for_mcp_command(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
    {
        return arg.to_string();
    }
    yaml_double_quote(arg)
}

/// Render the official OpenAI `tunnel-client` `tunnel.yaml` file pointing its stdio MCP channel at
/// `<teamproxy_bin> codex dot mcp-serve --dot-dir <dot_dir>` and its `api_key` at `file:<runtime.key>`.
pub fn render_tunnel_yaml(
    cfg: &DotBridgeConfig,
    dot_dir: &Path,
    teamproxy_bin: &Path,
) -> Result<String> {
    let tunnel_id = cfg
        .tunnel_id
        .as_deref()
        .ok_or_else(|| anyhow!("Tunnel ID가 설정되지 않았습니다."))?;
    let tunnel_id = validate_identifier("Tunnel ID", tunnel_id)?;
    let key_path = runtime_api_key_path(dot_dir);
    if !has_runtime_api_key(dot_dir) {
        bail!("런타임 API 키(Tunnels Read + Use)가 설정되지 않았습니다.");
    }
    let org_id = cfg.organization_id.as_deref().unwrap_or("");
    let api_key_ref = format!("file:{}", key_path.to_string_lossy());
    let listen_addr = format!("127.0.0.1:{}", cfg.tunnel_health_port);
    let mcp_cmd = [
        shell_token_for_mcp_command(&teamproxy_bin.to_string_lossy()),
        "codex".to_string(),
        "dot".to_string(),
        "mcp-serve".to_string(),
        "--dot-dir".to_string(),
        shell_token_for_mcp_command(&dot_dir.to_string_lossy()),
    ]
    .join(" ");

    Ok(format!(
        "config_version: 1\n\
control_plane:\n\
  base_url: {}\n\
  tunnel_id: {}\n\
  organization_id: {}\n\
  api_key: {}\n\
health:\n\
  listen_addr: {}\n\
admin_ui:\n\
  open_browser: false\n\
log:\n\
  level: info\n\
  format: json\n\
mcp:\n\
  commands:\n\
    - channel: main\n\
      command: {}\n",
        yaml_double_quote(cfg.effective_control_plane_url()),
        yaml_double_quote(&tunnel_id),
        yaml_double_quote(org_id),
        yaml_double_quote(&api_key_ref),
        yaml_double_quote(&listen_addr),
        yaml_double_quote(&mcp_cmd),
    ))
}

/// Write `<dot_dir>/tunnel.yaml` with `0600` private permissions and return its path.
pub fn write_tunnel_yaml(
    cfg: &DotBridgeConfig,
    dot_dir: &Path,
    teamproxy_bin: &Path,
) -> Result<PathBuf> {
    teamproxy_platform::create_private_dir_all(dot_dir)?;
    let yaml = render_tunnel_yaml(cfg, dot_dir, teamproxy_bin)?;
    let path = tunnel_yaml_path(dot_dir);
    teamproxy_platform::write_atomic_file(&path, yaml.as_bytes(), true)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot_config_roundtrip_and_tunnel_yaml_uses_file_key_ref() {
        let tmp = tempfile::tempdir().unwrap();
        let dot_dir = tmp.path().join("codex-dot");
        assert!(!is_dot_enabled_in(&dot_dir));

        let mut cfg = DotBridgeConfig {
            enabled: true,
            tunnel_id: Some("tunnel_abc123".to_string()),
            organization_id: Some("org_xyz".to_string()),
            default_dot_model: "dot-sol".to_string(),
            default_effort: "persistent".to_string(),
            ..DotBridgeConfig::default()
        };
        cfg = save_dot_config(&dot_dir, &cfg).unwrap();
        assert!(is_dot_enabled_in(&dot_dir));
        assert_eq!(cfg.default_dot_model, "gpt-6.2-sol");
        assert_eq!(cfg.default_effort, "ultra", "clamped for sol");

        save_runtime_api_key(&dot_dir, "sk-runtime-secret-key").unwrap();
        assert!(has_runtime_api_key(&dot_dir));

        let bin = tmp.path().join("TeamProxy.app").join("teamproxy");
        let yaml_path = write_tunnel_yaml(&cfg, &dot_dir, &bin).unwrap();
        let rendered = fs::read_to_string(&yaml_path).unwrap();
        assert!(rendered.contains("tunnel_id: \"tunnel_abc123\""));
        assert!(rendered.contains("api_key: \"file:"));
        assert!(
            !rendered.contains("sk-runtime-secret-key"),
            "the raw secret must never appear inside tunnel.yaml"
        );
        assert!(rendered.contains("codex dot mcp-serve --dot-dir"));

        let toggled = set_dot_enabled(&dot_dir, false).unwrap();
        assert!(!toggled.enabled);
        assert!(!is_dot_enabled_in(&dot_dir));
        assert!(clear_runtime_api_key(&dot_dir).unwrap());
        assert!(!has_runtime_api_key(&dot_dir));
    }

    #[test]
    fn non_default_config_path_isolates_dot_dir_automatically() {
        let tmp = tempfile::tempdir().unwrap();
        let custom_cfg = tmp.path().join("test-codex.json");
        let resolved = resolve_dot_dir(None, Some(&custom_cfg));
        assert_eq!(resolved, tmp.path().join("test-codex.dot"));
    }
}
