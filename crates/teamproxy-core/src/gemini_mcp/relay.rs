//! Antigravity Gemini Web relay mode: stages and manages the `teamproxy-gemini-relay` plugin
//! (subagent `gemini-web`, slash skills `/gemini-web`, `/gemini-web-off`, `/gemini-web-effort`,
//! `/gemini-web-new`, and dynamically generated `/gemini-web-<model>` shortcuts, plus a
//! `PreInvocation` hook), stores per-conversation relay state safely under
//! `<config dir>/teamproxy/gemini-relay/` and the global always-relay default at
//! `<config dir>/teamproxy/gemini-relay-default.json`, and implements the `PreInvocation` hook
//! payload handler.
//!
//! All plugin files are materialized at runtime by pure Rust code outside the repository. The
//! plugin intentionally ships **no** `mcp_config.json` and reuses the global `teamproxy-gemini`
//! MCP entry managed by [`super::registration`].

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::accounts::{self, AccountModelSummary, AccountsRegistry};
use super::error::GeminiError;
use super::protocol::{mode_category_label, mode_category_slug, Effort};

/// Plugin directory and manifest name registered with `agy plugin`.
pub const PLUGIN_NAME: &str = "teamproxy-gemini-relay";
/// Subagent name invoked for relayed turns (`agents/gemini-web.md`).
pub const RELAY_AGENT_NAME: &str = "gemini-web";
/// Top-level hook key inside `hooks.json`.
pub const RELAY_HOOK_NAME: &str = "teamproxy-gemini-relay";
/// Base slash skill: enable relay mode (`/gemini-web`).
pub const BASE_SKILL_ON: &str = "gemini-web";
/// Base slash skill: disable relay mode (`/gemini-web-off`).
pub const BASE_SKILL_OFF: &str = "gemini-web-off";
/// Base slash skill: change reasoning effort only (`/gemini-web-effort`).
pub const BASE_SKILL_EFFORT: &str = "gemini-web-effort";
/// Base slash skill: reset only the Gemini web conversation thread (`/gemini-web-new`).
pub const BASE_SKILL_NEW: &str = "gemini-web-new";
/// Filename of the global always-relay default under `<config_dir>/teamproxy/`.
pub const RELAY_DEFAULT_FILENAME: &str = "gemini-relay-default.json";
/// Environment variable that disables the `PreInvocation` relay hook for a single process when
/// set to `off`, `0`, or `false` (ASCII case-insensitive after trimming).
pub const RELAY_ENV: &str = "TEAMPROXY_GEMINI_RELAY";
/// Default timeout for `agy plugin` install/uninstall/validate commands.
pub const DEFAULT_AGY_TIMEOUT: Duration = Duration::from_secs(15);
/// Shorter timeout for read-only `agy plugin list --json` status checks.
pub const STATUS_AGY_TIMEOUT: Duration = Duration::from_secs(5);

const MODEL_SKILL_PREFIX: &str = "gemini-web-";
const RESERVED_MODEL_SLUGS: &[&str] = &["off", "effort", "new"];
const MAX_MODEL_SLUG_LEN: usize = 48;
const DEFAULT_AGENT_MODEL: &str = "flash_lite";
const FALLBACK_AGENT_MODEL: &str = "flash";
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum number of sequential `agy plugin ...` calls executed under the shared plugin op lock:
/// `install_with_models` (`validate`×2 + `install` + `enable` + `list`) and
/// `refresh_if_installed_with` (`list` + `validate`×2 + `install` + `list`) both run up to 5
/// calls, each bounded by [`DEFAULT_AGY_TIMEOUT`].
const MAX_LOCKED_AGY_STEPS: u32 = 5;
const PLUGIN_OP_LOCK_SLACK: Duration = Duration::from_secs(10);
/// Derived lock wait timeout (`MAX_LOCKED_AGY_STEPS * DEFAULT_AGY_TIMEOUT + slack`), structurally
/// guaranteed to outlast a worst-case locked multi-step `agy` run before failing a concurrent caller.
const PLUGIN_OP_LOCK_TIMEOUT: Duration = Duration::from_secs(
    DEFAULT_AGY_TIMEOUT.as_secs() * (MAX_LOCKED_AGY_STEPS as u64) + PLUGIN_OP_LOCK_SLACK.as_secs(),
);
const MAX_AGY_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const AGY_WAIT_POLL: Duration = Duration::from_millis(20);
/// Check the target path plus its nearest parent folder only; a symlinked `~/.config` is allowed.
const CHECKED_PARENTS: usize = 1;

/// Staging folder where the plugin files are materialized:
/// `<config_dir>/teamproxy/agy-plugin/teamproxy-gemini-relay`.
pub fn plugin_dir(config_dir: &Path) -> PathBuf {
    config_dir
        .join("teamproxy")
        .join("agy-plugin")
        .join(PLUGIN_NAME)
}

/// Folder holding per-conversation relay state files:
/// `<config_dir>/teamproxy/gemini-relay`.
pub fn relay_state_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("teamproxy").join("gemini-relay")
}

/// Path of the global always-relay default file:
/// `<config_dir>/teamproxy/gemini-relay-default.json` (kept outside `gemini-relay/` so no
/// conversation key can ever collide with it).
pub fn relay_default_path(config_dir: &Path) -> PathBuf {
    config_dir.join("teamproxy").join(RELAY_DEFAULT_FILENAME)
}

/// Default plugin staging folder under [`teamproxy_platform::default_config_dir`].
pub fn default_plugin_dir() -> PathBuf {
    plugin_dir(&teamproxy_platform::default_config_dir())
}

/// Default per-conversation relay state folder under [`teamproxy_platform::default_config_dir`].
pub fn default_relay_state_dir() -> PathBuf {
    relay_state_dir(&teamproxy_platform::default_config_dir())
}

/// Default global always-relay file under [`teamproxy_platform::default_config_dir`].
pub fn default_relay_default_path() -> PathBuf {
    relay_default_path(&teamproxy_platform::default_config_dir())
}

/// Convert an arbitrary conversation identifier into a filename-safe key.
///
/// Empty or whitespace-only inputs yield `None`. Short ASCII `[a-z0-9_-]` strings (1..=80 bytes,
/// what Antigravity's conversation UUIDs are) stay as they are; anything else (upper case, path
/// separators, dots, whitespace, control characters, non-ASCII, or strings over 80 bytes) is
/// hashed to `k_<first 32 SHA-256 hex chars>`, so path traversal is impossible and keys that
/// differ only in case never share a file, even where file names ignore case.
pub fn normalize_conversation_key(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s.len() <= 80
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
    {
        return Some(s.to_string());
    }
    let digest = Sha256::digest(s.as_bytes());
    let hex_digest = hex::encode(digest);
    Some(format!("k_{}", &hex_digest[..32]))
}

/// Persisted Gemini web conversation continuation tuple bound to one Antigravity conversation.
/// Stores only account profile id / email SHA-256 hash and Gemini thread ids — never raw emails
/// or conversation text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayThreadState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_email_sha256: Option<String>,
    pub conversation_id: String,
    pub parent_request_id: String,
    pub parent_response_id: String,
    #[serde(default)]
    pub updated_at_ms: i64,
}

const MAX_THREAD_ID_CHARS: usize = 200;

impl RelayThreadState {
    /// Return `true` when all three continuation identifiers are non-empty after trimming,
    /// at most 200 characters long, and contain no control characters or whitespace.
    pub fn is_valid(&self) -> bool {
        [
            self.conversation_id.as_str(),
            self.parent_request_id.as_str(),
            self.parent_response_id.as_str(),
        ]
        .into_iter()
        .all(|raw| {
            let s = raw.trim();
            !s.is_empty()
                && s.chars().count() <= MAX_THREAD_ID_CHARS
                && !s.chars().any(|c| c.is_control() || c.is_whitespace())
        })
    }
}

/// Per-conversation Gemini Web relay preference persisted at `<state_dir>/<safe_key>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RelaySessionState {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<RelayThreadState>,
    #[serde(default)]
    pub updated_at_ms: i64,
}

/// Path of one conversation's state file inside `state_dir`.
pub fn session_state_path(state_dir: &Path, safe_key: &str) -> PathBuf {
    state_dir.join(format!("{safe_key}.json"))
}

/// Refuse when `path` or one of its [`CHECKED_PARENTS`] nearest ancestors is a symlink.
fn refuse_symlinks(path: &Path) -> Result<()> {
    for p in path.ancestors().take(CHECKED_PARENTS + 1) {
        if std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
            bail!(
                "중계 설정·플러그인 경로가 심볼릭 링크라 따라가지 않고 멈췄습니다 — 실제 파일·폴더로 바꾼 뒤 다시 하세요"
            );
        }
    }
    Ok(())
}

/// On-disk representation of `<state_dir>/<safe_key>.json`.
///
/// An explicit per-conversation preference always stores `"enabled": true|false` (matching all
/// legacy files). A thread-only record written by a Gemini Web turn when no per-conversation
/// preference exists omits `"enabled"`, `"account"`, `"model"`, and `"effort"`, so the global
/// always-relay default (`gemini-relay-default.json`) continues to take effect dynamically until
/// the user sets an explicit per-conversation override (`relay on|off|effort`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RelayStateWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread: Option<RelayThreadState>,
    #[serde(default)]
    updated_at_ms: i64,
}

impl RelayStateWire {
    fn has_preference(&self) -> bool {
        self.enabled.is_some()
    }

    fn from_explicit(state: &RelaySessionState) -> Self {
        Self {
            enabled: Some(state.enabled),
            account: state.account.clone(),
            model: state.model.clone(),
            effort: state.effort.clone(),
            thread: state.thread.clone(),
            updated_at_ms: state.updated_at_ms,
        }
    }

    fn thread_only(thread: RelayThreadState, updated_at_ms: i64) -> Self {
        Self {
            enabled: None,
            account: None,
            model: None,
            effort: None,
            thread: Some(thread),
            updated_at_ms,
        }
    }

    fn into_session_state(self) -> RelaySessionState {
        RelaySessionState {
            enabled: self.enabled.unwrap_or(false),
            account: self.account,
            model: self.model,
            effort: self.effort,
            thread: self.thread,
            updated_at_ms: self.updated_at_ms,
        }
    }
}

fn default_rel_path_label(path: &Path) -> String {
    match path.file_name().and_then(|s| s.to_str()) {
        Some(name) if !name.is_empty() => format!("teamproxy/{name}"),
        _ => format!("teamproxy/{RELAY_DEFAULT_FILENAME}"),
    }
}

fn read_state_file(path: &Path) -> Result<Option<RelaySessionState>> {
    refuse_symlinks(path)?;
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => bail!("중계 기본값 파일을 읽지 못했습니다"),
    };
    let rel = default_rel_path_label(path);
    let state: RelaySessionState = serde_json::from_str(&text).map_err(|e| {
        anyhow!(
            "중계 기본값 파일(설정 폴더의 {rel})이 올바른 JSON이 아닙니다 ({}행 {}열) — 해당 파일을 삭제한 뒤 `teamagy gemini-mcp relay default on` 또는 `off`로 다시 설정해 복구하세요",
            e.line(),
            e.column()
        )
    })?;
    Ok(Some(state))
}

fn session_rel_path_label(path: &Path) -> String {
    match path.file_name().and_then(|s| s.to_str()) {
        Some(name) if !name.is_empty() => format!("teamproxy/gemini-relay/{name}"),
        _ => "teamproxy/gemini-relay/<대화키>.json".to_string(),
    }
}

fn session_key_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("<대화키>")
        .to_string()
}

enum SessionWireRead {
    Missing,
    Valid(Box<RelayStateWire>),
    Corrupt(anyhow::Error),
}

fn read_session_wire_classified(path: &Path) -> Result<SessionWireRead> {
    refuse_symlinks(path)?;
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(SessionWireRead::Missing),
        Err(_) => bail!("중계 상태 파일을 읽지 못했습니다"),
    };
    let rel = session_rel_path_label(path);
    let key = session_key_from_path(path);
    let wire: RelayStateWire = match serde_json::from_str(&text) {
        Ok(w) => w,
        Err(e) => {
            return Ok(SessionWireRead::Corrupt(anyhow!(
                "중계 상태 파일(설정 폴더의 {rel})이 올바른 JSON이 아닙니다 ({}행 {}열) — `teamagy gemini-mcp relay new {key}`를 실행하거나 해당 파일을 삭제해 복구하세요",
                e.line(),
                e.column()
            )));
        }
    };
    if wire.enabled.is_none()
        && (wire.thread.is_none()
            || wire.account.is_some()
            || wire.model.is_some()
            || wire.effort.is_some())
    {
        return Ok(SessionWireRead::Corrupt(anyhow!(
            "중계 상태 파일(설정 폴더의 {rel})이 올바른 JSON이 아닙니다 (enabled 또는 thread 필드가 필요합니다) — `teamagy gemini-mcp relay new {key}`를 실행하거나 해당 파일을 삭제해 복구하세요"
        )));
    }
    Ok(SessionWireRead::Valid(Box::new(wire)))
}

fn read_session_wire(path: &Path) -> Result<Option<RelayStateWire>> {
    match read_session_wire_classified(path)? {
        SessionWireRead::Missing => Ok(None),
        SessionWireRead::Valid(wire) => Ok(Some(*wire)),
        SessionWireRead::Corrupt(err) => Err(err),
    }
}

fn write_state_file_unlocked(path: &Path, state: &RelaySessionState) -> Result<()> {
    refuse_symlinks(path)?;
    let mut text = serde_json::to_string_pretty(state)
        .map_err(|_| anyhow!("중계 상태를 JSON으로 직렬화하지 못했습니다"))?;
    text.push('\n');
    teamproxy_platform::write_atomic_file(path, text.as_bytes(), true)
        .map_err(|_| anyhow!("중계 상태 파일을 저장하지 못했습니다"))?;
    Ok(())
}

fn write_session_wire_unlocked(path: &Path, wire: &RelayStateWire) -> Result<()> {
    refuse_symlinks(path)?;
    let mut text = serde_json::to_string_pretty(wire)
        .map_err(|_| anyhow!("중계 상태를 JSON으로 직렬화하지 못했습니다"))?;
    text.push('\n');
    teamproxy_platform::write_atomic_file(path, text.as_bytes(), true)
        .map_err(|_| anyhow!("중계 상태 파일을 저장하지 못했습니다"))?;
    Ok(())
}

fn remove_session_file_unlocked(path: &Path) -> Result<()> {
    refuse_symlinks(path)?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => bail!("중계 상태 파일을 정리하지 못했습니다"),
    }
}

fn write_state_file(path: &Path, state: &RelaySessionState) -> Result<()> {
    refuse_symlinks(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("중계 상태 폴더를 찾을 수 없습니다"))?;
    teamproxy_platform::create_private_dir_all(parent)
        .map_err(|_| anyhow!("중계 상태 폴더를 만들지 못했습니다"))?;
    let _lock = crate::config::acquire_config_lock(path, LOCK_TIMEOUT)
        .map_err(|_| anyhow!("중계 상태 파일 잠금을 열지 못해 저장하지 않았습니다"))?;
    write_state_file_unlocked(path, state)
}

/// Read the saved relay state for `raw_key`. Returns `Ok(None)` when `raw_key` is blank or no
/// state file exists; refuses symlinks and malformed JSON.
pub fn read_session_state(state_dir: &Path, raw_key: &str) -> Result<Option<RelaySessionState>> {
    let Some(safe_key) = normalize_conversation_key(raw_key) else {
        return Ok(None);
    };
    Ok(read_session_wire(&session_state_path(state_dir, &safe_key))?
        .map(RelayStateWire::into_session_state))
}

/// Persist `state` for `raw_key` atomically with `0600` permissions under the shared file lock.
/// Returns the normalized safe conversation key on success.
pub fn write_session_state(
    state_dir: &Path,
    raw_key: &str,
    state: &RelaySessionState,
) -> Result<String> {
    let (safe_key, path, _lock) = lock_session_state_file(state_dir, raw_key)?;
    write_session_wire_unlocked(&path, &RelayStateWire::from_explicit(state))?;
    Ok(safe_key)
}

/// Read the global always-relay default under `config_dir`. Returns `Ok(None)` when absent;
/// refuses symlinks and malformed JSON. Performs zero writes.
pub fn read_default_state(config_dir: &Path) -> Result<Option<RelaySessionState>> {
    read_state_file(&relay_default_path(config_dir))
}

/// Fail-open read of the global always-relay default under `config_dir`: missing, malformed, or
/// symlinked files resolve to disabled (`RelaySessionState::default()`). Performs zero writes.
pub fn read_default_state_or_off(config_dir: &Path) -> RelaySessionState {
    read_default_state(config_dir)
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// Fail-open read of the global always-relay default under [`teamproxy_platform::default_config_dir`].
pub fn default_state_or_off() -> RelaySessionState {
    read_default_state_or_off(&teamproxy_platform::default_config_dir())
}

/// Persist the global always-relay default under `config_dir` atomically with `0600` permissions
/// under the shared file lock, refusing symlinks.
pub fn write_default_state(config_dir: &Path, state: &RelaySessionState) -> Result<()> {
    write_state_file(&relay_default_path(config_dir), state)
}

/// Atomically update only the `enabled` flag of the global always-relay default under `config_dir`
/// inside a single file lock, preserving existing `account`, `model`, and `effort`.
///
/// When `target` is `None`, flips the current on-disk `enabled` value (treating a missing file as
/// `false`). Unlike fail-open reads, malformed JSON, symlinks, or I/O errors are returned as `Err`
/// without overwriting or wiping the file.
pub fn set_default_enabled_with(
    config_dir: &Path,
    target: Option<bool>,
    updated_at_ms: i64,
) -> Result<RelaySessionState> {
    let path = relay_default_path(config_dir);
    refuse_symlinks(&path)?;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("중계 상태 폴더를 찾을 수 없습니다"))?;
    teamproxy_platform::create_private_dir_all(parent)
        .map_err(|_| anyhow!("중계 상태 폴더를 만들지 못했습니다"))?;
    let _lock = crate::config::acquire_config_lock(&path, LOCK_TIMEOUT)
        .map_err(|_| anyhow!("중계 상태 파일 잠금을 열지 못해 저장하지 않았습니다"))?;
    let prev = read_state_file(&path)?.unwrap_or_default();
    let enabled = target.unwrap_or(!prev.enabled);
    let next = RelaySessionState {
        enabled,
        account: prev.account,
        model: prev.model,
        effort: prev.effort,
        thread: None,
        updated_at_ms,
    };
    write_state_file_unlocked(&path, &next)?;
    Ok(next)
}

/// Atomically enable the global always-relay default under `config_dir` inside a single file lock,
/// validating any existing file (refusing symlinks and malformed JSON without overwriting).
///
/// When at least one of `account`, `model`, or `effort` is supplied (`Some`), all three fields are
/// replaced with the supplied values (matching [`set_session_on_with`], so omitted options reset to
/// `None`/auto). When all three arguments are `None`, existing saved options are preserved.
pub fn set_default_on_with(
    config_dir: &Path,
    account: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    updated_at_ms: i64,
) -> Result<RelaySessionState> {
    let path = relay_default_path(config_dir);
    refuse_symlinks(&path)?;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("중계 상태 폴더를 찾을 수 없습니다"))?;
    teamproxy_platform::create_private_dir_all(parent)
        .map_err(|_| anyhow!("중계 상태 폴더를 만들지 못했습니다"))?;
    let _lock = crate::config::acquire_config_lock(&path, LOCK_TIMEOUT)
        .map_err(|_| anyhow!("중계 상태 파일 잠금을 열지 못해 저장하지 않았습니다"))?;
    let prev = read_state_file(&path)?.unwrap_or_default();
    let has_explicit_option = account.is_some() || model.is_some() || effort.is_some();
    let (next_account, next_model, next_effort) = if has_explicit_option {
        (account, model, effort)
    } else {
        (prev.account, prev.model, prev.effort)
    };
    let next = RelaySessionState {
        enabled: true,
        account: next_account,
        model: next_model,
        effort: next_effort,
        thread: None,
        updated_at_ms,
    };
    write_state_file_unlocked(&path, &next)?;
    Ok(next)
}

fn lock_session_state_file(
    state_dir: &Path,
    raw_key: &str,
) -> Result<(String, PathBuf, crate::config::ConfigLockGuard)> {
    let Some(safe_key) = normalize_conversation_key(raw_key) else {
        bail!("대화 키(conversation_key)가 비어 있어 중계 상태를 저장할 수 없습니다.");
    };
    let path = session_state_path(state_dir, &safe_key);
    refuse_symlinks(&path)?;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("중계 상태 폴더를 찾을 수 없습니다"))?;
    teamproxy_platform::create_private_dir_all(parent)
        .map_err(|_| anyhow!("중계 상태 폴더를 만들지 못했습니다"))?;
    let lock = crate::config::acquire_config_lock(&path, LOCK_TIMEOUT)
        .map_err(|_| anyhow!("중계 상태 파일 잠금을 열지 못해 저장하지 않았습니다"))?;
    Ok((safe_key, path, lock))
}

fn read_default_seed_without_thread(default_path: Option<&Path>) -> RelaySessionState {
    let mut base = default_path
        .and_then(|p| read_state_file(p).ok().flatten())
        .unwrap_or_default();
    base.thread = None;
    base
}

/// Atomically enable relay mode for one conversation with the supplied `account`, `model`, and
/// `effort` under the shared file lock, preserving any existing Gemini web thread tuple.
///
/// Refuses blank keys, symlinks, and malformed existing JSON without overwriting.
pub fn set_session_on_with(
    state_dir: &Path,
    raw_key: &str,
    account: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    updated_at_ms: i64,
) -> Result<(String, RelaySessionState)> {
    let (safe_key, path, _lock) = lock_session_state_file(state_dir, raw_key)?;
    let prev = read_session_wire(&path)?;
    let next = RelaySessionState {
        enabled: true,
        account,
        model,
        effort,
        thread: prev.and_then(|p| p.thread),
        updated_at_ms,
    };
    write_session_wire_unlocked(&path, &RelayStateWire::from_explicit(&next))?;
    Ok((safe_key, next))
}

/// Atomically disable relay mode for one conversation under the shared file lock, preserving its
/// existing `account`, `model`, `effort`, and Gemini web thread tuple.
///
/// Refuses blank keys, symlinks, and malformed existing JSON without overwriting.
pub fn set_session_off_with(
    state_dir: &Path,
    raw_key: &str,
    updated_at_ms: i64,
) -> Result<(String, RelaySessionState)> {
    let (safe_key, path, _lock) = lock_session_state_file(state_dir, raw_key)?;
    let prev = read_session_wire(&path)?;
    let (account, model, effort, thread) = match prev {
        Some(p) if p.has_preference() => (p.account, p.model, p.effort, p.thread),
        Some(p) => (None, None, None, p.thread),
        None => (None, None, None, None),
    };
    let next = RelaySessionState {
        enabled: false,
        account,
        model,
        effort,
        thread,
        updated_at_ms,
    };
    write_session_wire_unlocked(&path, &RelayStateWire::from_explicit(&next))?;
    Ok((safe_key, next))
}

fn persist_thread_wire_unlocked(
    path: &Path,
    existing: Option<RelayStateWire>,
    thread: Option<RelayThreadState>,
    updated_at_ms: i64,
) -> Result<RelaySessionState> {
    match existing {
        Some(prev) if prev.has_preference() => {
            let next = RelaySessionState {
                enabled: prev.enabled.unwrap_or(false),
                account: prev.account,
                model: prev.model,
                effort: prev.effort,
                thread,
                updated_at_ms,
            };
            write_session_wire_unlocked(path, &RelayStateWire::from_explicit(&next))?;
            Ok(next)
        }
        other => match thread {
            Some(next_thread) => {
                let wire = RelayStateWire::thread_only(next_thread, updated_at_ms);
                write_session_wire_unlocked(path, &wire)?;
                Ok(wire.into_session_state())
            }
            None => {
                if other.is_some() {
                    remove_session_file_unlocked(path)?;
                }
                Ok(RelaySessionState {
                    updated_at_ms,
                    ..Default::default()
                })
            }
        },
    }
}

/// Atomically update only the persisted Gemini web thread tuple for one conversation under the
/// shared file lock.
///
/// - Preserves any explicit per-conversation `enabled`, `account`, `model`, and `effort`.
/// - When no explicit per-conversation preference exists, writes a thread-only file (omitting
///   `enabled`/`account`/`model`/`effort`) so the global always-relay default keeps taking effect
///   dynamically when toggled or edited, and removes a thread-only file when clearing to `None`.
///
/// Refuses blank keys, symlinks, and malformed existing JSON without overwriting.
pub fn save_session_thread_with(
    state_dir: &Path,
    raw_key: &str,
    thread: Option<RelayThreadState>,
    updated_at_ms: i64,
) -> Result<(String, RelaySessionState)> {
    let (safe_key, path, _lock) = lock_session_state_file(state_dir, raw_key)?;
    let existing = read_session_wire(&path)?;
    let next = persist_thread_wire_unlocked(&path, existing, thread, updated_at_ms)?;
    Ok((safe_key, next))
}

/// Atomically update only the persisted Gemini web thread tuple when the on-disk thread still
/// matches `expected_thread` (preventing an in-flight turn from reviving a thread cleared
/// concurrently by `relay new`).
///
/// Returns `(safe_key, applied)` where `applied` is `false` when the on-disk thread changed
/// concurrently and the write was skipped. Never copies or freezes the global always-relay
/// default into the per-conversation file.
pub fn save_session_thread_if_unchanged(
    state_dir: &Path,
    raw_key: &str,
    expected_thread: Option<&RelayThreadState>,
    thread: Option<RelayThreadState>,
    updated_at_ms: i64,
) -> Result<(String, bool)> {
    let (safe_key, path, _lock) = lock_session_state_file(state_dir, raw_key)?;
    let existing = read_session_wire(&path)?;
    let current_thread = existing.as_ref().and_then(|w| w.thread.as_ref());
    if current_thread != expected_thread {
        return Ok((safe_key, false));
    }
    let _ = persist_thread_wire_unlocked(&path, existing, thread, updated_at_ms)?;
    Ok((safe_key, true))
}

/// Clear only the persisted Gemini web thread tuple for one conversation while keeping explicit
/// `enabled`, `account`, `model`, and `effort` intact.
///
/// Returns `(safe_key, cleared, state)`.
/// - When no per-conversation file exists yet, does **not** create one and returns
///   `(safe_key, false, default_or_off)`.
/// - When the file only stores a thread tuple (no explicit per-conversation preference), removes
///   the file so the global always-relay default keeps taking effect and returns
///   `(safe_key, had_thread, default_or_off)`.
/// - When the file is a corrupted regular JSON file (never a symlink), safely removes it so the
///   conversation is unblocked and returns `(safe_key, true, default_or_off)`.
/// - Refuses blank keys and symlinks without modifying targets.
pub fn clear_session_thread_with(
    state_dir: &Path,
    default_path: Option<&Path>,
    raw_key: &str,
    updated_at_ms: i64,
) -> Result<(String, bool, RelaySessionState)> {
    let Some(safe_key) = normalize_conversation_key(raw_key) else {
        bail!("대화 키(conversation_key)가 비어 있어 중계 상태를 저장할 수 없습니다.");
    };
    let path = session_state_path(state_dir, &safe_key);
    if matches!(read_session_wire_classified(&path)?, SessionWireRead::Missing) {
        return Ok((safe_key, false, read_default_seed_without_thread(default_path)));
    }
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("중계 상태 폴더를 찾을 수 없습니다"))?;
    teamproxy_platform::create_private_dir_all(parent)
        .map_err(|_| anyhow!("중계 상태 폴더를 만들지 못했습니다"))?;
    let _lock = crate::config::acquire_config_lock(&path, LOCK_TIMEOUT)
        .map_err(|_| anyhow!("중계 상태 파일 잠금을 열지 못해 저장하지 않았습니다"))?;
    let prev = match read_session_wire_classified(&path)? {
        SessionWireRead::Missing => {
            return Ok((safe_key, false, read_default_seed_without_thread(default_path)));
        }
        SessionWireRead::Corrupt(_) => {
            refuse_symlinks(&path)?;
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|_| anyhow!("중계 상태 파일을 확인하지 못했습니다"))?;
            if !meta.is_file() {
                bail!("중계 상태 파일이 일반 파일이 아니어서 초기화하지 않았습니다");
            }
            remove_session_file_unlocked(&path)?;
            return Ok((safe_key, true, read_default_seed_without_thread(default_path)));
        }
        SessionWireRead::Valid(wire) => *wire,
    };
    let had_thread = prev.thread.is_some();
    if !prev.has_preference() {
        remove_session_file_unlocked(&path)?;
        return Ok((
            safe_key,
            had_thread,
            read_default_seed_without_thread(default_path),
        ));
    }
    let next = RelaySessionState {
        enabled: prev.enabled.unwrap_or(false),
        account: prev.account,
        model: prev.model,
        effort: prev.effort,
        thread: None,
        updated_at_ms,
    };
    write_session_wire_unlocked(&path, &RelayStateWire::from_explicit(&next))?;
    Ok((safe_key, had_thread, next))
}

/// Clear only the persisted Gemini web thread tuple for one conversation under `config_dir`.
pub fn clear_session_thread(
    config_dir: &Path,
    raw_key: &str,
    updated_at_ms: i64,
) -> Result<(String, bool, RelaySessionState)> {
    clear_session_thread_with(
        &relay_state_dir(config_dir),
        Some(&relay_default_path(config_dir)),
        raw_key,
        updated_at_ms,
    )
}

/// Update only the reasoning `effort` of one conversation, preserving its existing `enabled`,
/// `account`, `model`, and Gemini web thread tuple (or seeding `enabled`, `account`, and `model`
/// from `default_path` when the conversation has no explicit per-conversation preference yet —
/// never silently enabling a conversation whose state or global default is OFF).
///
/// Rejects empty or unrecognized effort values, empty conversation keys, symlinks, and malformed
/// state files.
pub fn update_session_effort_with(
    state_dir: &Path,
    default_path: Option<&Path>,
    raw_key: &str,
    raw_effort: &str,
    updated_at_ms: i64,
) -> Result<(String, RelaySessionState)> {
    let canonical = Effort::parse_strict(raw_effort)
        .map_err(|e| anyhow!("{e}"))?
        .as_str()
        .to_string();
    let (safe_key, path, _lock) = lock_session_state_file(state_dir, raw_key)?;
    let existing = read_session_wire(&path)?;
    let base = match existing {
        Some(prev) if prev.has_preference() => prev.into_session_state(),
        other => {
            let mut seeded = read_default_seed_without_thread(default_path);
            seeded.thread = other.and_then(|p| p.thread);
            seeded
        }
    };
    let next = RelaySessionState {
        enabled: base.enabled,
        account: base.account,
        model: base.model,
        effort: Some(canonical),
        thread: base.thread,
        updated_at_ms,
    };
    write_session_wire_unlocked(&path, &RelayStateWire::from_explicit(&next))?;
    Ok((safe_key, next))
}

/// Update only the reasoning `effort` of one conversation under `config_dir`.
pub fn update_session_effort(
    config_dir: &Path,
    raw_key: &str,
    raw_effort: &str,
    updated_at_ms: i64,
) -> Result<(String, RelaySessionState)> {
    update_session_effort_with(
        &relay_state_dir(config_dir),
        Some(&relay_default_path(config_dir)),
        raw_key,
        raw_effort,
        updated_at_ms,
    )
}

/// Parsed trailing arguments after a model shortcut command (`/gemini-web-<model> ...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutCommandArgs {
    pub effort: Option<Effort>,
    pub prompt: Option<String>,
}

/// Parsed trailing arguments after `/gemini-web-effort ...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffortCommandArgs {
    pub effort: Effort,
    pub prompt: Option<String>,
}

fn split_first_token(s: &str) -> (&str, &str) {
    let trimmed = s.trim();
    match trimmed.find(char::is_whitespace) {
        Some(idx) => (&trimmed[..idx], trimmed[idx..].trim_start()),
        None => (trimmed, ""),
    }
}

fn non_empty_string(s: &str) -> Option<String> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn parse_explicit_effort_flag(trimmed: &str) -> Option<Result<(Effort, Option<String>), GeminiError>> {
    let (first, rest) = split_first_token(trimmed);
    let first_lower = first.to_ascii_lowercase();
    if first_lower == "--effort" {
        let (val, after) = split_first_token(rest);
        if val.is_empty() {
            return Some(Err(GeminiError::InvalidRequest(
                "--effort 옵션에 추론 강도 값이 필요합니다 (auto, low, medium, high, deep)."
                    .to_string(),
            )));
        }
        let (second, after_second) = split_first_token(after);
        if val.eq_ignore_ascii_case("deep") && second.eq_ignore_ascii_case("think") {
            return Some(Ok((Effort::DeepThink, non_empty_string(after_second))));
        }
        return Some(Effort::parse_strict(val).map(|e| (e, non_empty_string(after))));
    }
    if let Some(eq_pos) = first.find('=') {
        if first[..eq_pos].eq_ignore_ascii_case("--effort") {
            let val = &first[eq_pos + 1..];
            return Some(Effort::parse_strict(val).map(|e| (e, non_empty_string(rest))));
        }
    }
    None
}

/// Parse the trailing text after `/gemini-web-<model>`.
///
/// Accepts an optional leading effort token (`auto|low|medium|high|deep` and all [`Effort::parse`]
/// aliases such as `max`, `xhigh`, `deep-think`, `deep think`) or `--effort <val>` / `--effort=<val>`
/// followed by an optional prompt. An explicit `--effort` with an invalid value is rejected;
/// otherwise a non-effort leading token is treated as the start of the prompt.
pub fn parse_shortcut_command_args(tail: &str) -> Result<ShortcutCommandArgs, GeminiError> {
    let trimmed = tail.trim();
    if trimmed.is_empty() {
        return Ok(ShortcutCommandArgs {
            effort: None,
            prompt: None,
        });
    }
    if let Some(flagged) = parse_explicit_effort_flag(trimmed) {
        let (effort, prompt) = flagged?;
        return Ok(ShortcutCommandArgs {
            effort: Some(effort),
            prompt,
        });
    }
    let (first, rest) = split_first_token(trimmed);
    let (second, after_second) = split_first_token(rest);
    if first.eq_ignore_ascii_case("deep") && second.eq_ignore_ascii_case("think") {
        return Ok(ShortcutCommandArgs {
            effort: Some(Effort::DeepThink),
            prompt: non_empty_string(after_second),
        });
    }
    if let Ok(effort) = Effort::parse_strict(first) {
        return Ok(ShortcutCommandArgs {
            effort: Some(effort),
            prompt: non_empty_string(rest),
        });
    }
    Ok(ShortcutCommandArgs {
        effort: None,
        prompt: Some(trimmed.to_string()),
    })
}

/// Parse the trailing text after `/gemini-web-effort`.
///
/// Requires a valid effort value (including all [`Effort::parse`] aliases and `deep think`)
/// optionally followed by a prompt; empty or unrecognized effort values are rejected.
pub fn parse_effort_command_args(tail: &str) -> Result<EffortCommandArgs, GeminiError> {
    let trimmed = tail.trim();
    if trimmed.is_empty() {
        return Err(GeminiError::InvalidRequest(
            "추론 강도(effort)를 입력하세요: auto, low, medium, high, deep(=Deep Think).".to_string(),
        ));
    }
    if let Some(flagged) = parse_explicit_effort_flag(trimmed) {
        let (effort, prompt) = flagged?;
        return Ok(EffortCommandArgs { effort, prompt });
    }
    let (first, rest) = split_first_token(trimmed);
    let (second, after_second) = split_first_token(rest);
    if first.eq_ignore_ascii_case("deep") && second.eq_ignore_ascii_case("think") {
        return Ok(EffortCommandArgs {
            effort: Effort::DeepThink,
            prompt: non_empty_string(after_second),
        });
    }
    let effort = Effort::parse_strict(first)?;
    Ok(EffortCommandArgs {
        effort,
        prompt: non_empty_string(rest),
    })
}

/// One dynamically generated model shortcut slash command (`/gemini-web-<slug>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ModelShortcut {
    /// Skill folder and frontmatter name (e.g. `gemini-web-carbon`).
    pub skill_name: String,
    /// Slash command name (e.g. `/gemini-web-carbon`).
    pub command: String,
    /// Normalized slug after `gemini-web-` (e.g. `carbon`).
    pub slug: String,
    /// Exact web model id persisted via `relay on --model <id>`.
    pub model_id: String,
    /// Localized display title from the account's model list.
    pub display_title: String,
    /// English model title when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub english_title: Option<String>,
    /// Raw `MODE_CATEGORY_*` enum name when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_category: Option<String>,
    /// Human-readable tier label for the skill description (e.g. `Ultra`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier_label: Option<String>,
}

fn sanitize_single_line(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.len() > MAX_MODEL_SLUG_LEN {
        out.truncate(MAX_MODEL_SLUG_LEN);
        while out.ends_with('-') {
            out.pop();
        }
    }
    out
}

fn combine_slug(base: &str, suffix: &str) -> String {
    let suffix = sanitize_slug(suffix);
    if suffix.is_empty() {
        return sanitize_slug(base);
    }
    let max_base = MAX_MODEL_SLUG_LEN.saturating_sub(suffix.len() + 1);
    let mut trimmed_base = sanitize_slug(base);
    if trimmed_base.len() > max_base {
        trimmed_base.truncate(max_base);
        while trimmed_base.ends_with('-') {
            trimmed_base.pop();
        }
    }
    if trimmed_base.is_empty() {
        suffix
    } else {
        format!("{trimmed_base}-{suffix}")
    }
}

fn tokenize_english_model_name(raw: &str) -> Vec<String> {
    let chars: Vec<char> = raw.chars().collect();
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for (i, &ch) in chars.iter().enumerate() {
        let is_decimal_dot = ch == '.'
            && i > 0
            && i + 1 < chars.len()
            && chars[i - 1].is_ascii_digit()
            && chars[i + 1].is_ascii_digit();
        if ch.is_ascii_alphanumeric() || is_decimal_dot {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn has_alpha_token(tokens: &[String]) -> bool {
    tokens
        .iter()
        .any(|t| t.chars().any(|c| c.is_ascii_alphabetic()))
}

fn is_generation_number_token(token: &str) -> bool {
    token.chars().any(|c| c.is_ascii_digit())
        && token.chars().all(|c| c.is_ascii_digit() || c == '.')
}

/// Derive a lowercase hyphenated shortcut slug from an English model display name using
/// structural rules only (no hardcoded model name list):
/// - requires pure ASCII text containing at least one ASCII letter;
/// - strips a leading `gemini` brand word and leading generation number tokens (e.g. `4`, `2.5`)
///   when at least one alphabetic token follows;
/// - strips a trailing `mode` word when an alphabetic token precedes it (e.g. `Auto mode` -> `auto`).
pub fn english_name_to_slug(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed.is_ascii()
        || !trimmed.chars().any(|c| c.is_ascii_alphabetic())
    {
        return None;
    }
    let mut tokens = tokenize_english_model_name(trimmed);
    while tokens.first().is_some_and(|t| t == "gemini") && has_alpha_token(&tokens[1..]) {
        tokens.remove(0);
    }
    while tokens.first().is_some_and(|t| is_generation_number_token(t))
        && has_alpha_token(&tokens[1..])
    {
        tokens.remove(0);
    }
    while tokens.last().is_some_and(|t| t == "mode")
        && tokens.len() > 1
        && has_alpha_token(&tokens[..tokens.len() - 1])
    {
        tokens.pop();
    }
    let joined = tokens.join("-");
    let slug = sanitize_slug(&joined);
    if slug.chars().any(|c| c.is_ascii_alphabetic()) {
        Some(slug)
    } else {
        None
    }
}

fn short_id_suffix(id: &str) -> String {
    let mut clean: String = id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(6)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if clean.len() < 4 {
        let digest = hex::encode(Sha256::digest(id.as_bytes()));
        clean = digest[..6].to_string();
    }
    clean
}

/// Build deduplicated, collision-free model shortcut definitions from an account model union.
///
/// Naming rules (zero hardcoded model names):
/// 1. Prefer the model's English title (`english_title`, or pure-ASCII `title`), normalized via
///    [`english_name_to_slug`].
/// 2. If no usable English name is available, fall back to its tier slug ([`mode_category_slug`],
///    e.g. `MODE_CATEGORY_FAST` -> `fast`, `PRO` -> `pro`, `ULTRA` -> `ultra`, `FLASH_LITE` -> `auto`),
///    or a short id fallback when no tier is present.
/// 3. Avoid reserved base command names (`off`, `effort`, `new`).
/// 4. When two or more models share the same base slug, append each model's tier slug to
///    disambiguate; if a collision still remains, append a short id suffix (and numeric counter if
///    needed) so every model gets a unique skill folder.
const MAX_MODEL_ID_LEN: usize = 128;
const MAX_DISPLAY_TITLE_CHARS: usize = 80;

/// Strict character allowlist for web model ids interpolated into generated skill commands:
/// ASCII alphanumeric plus `-` and `_` (no shell metacharacters, spaces, quotes, or `$()`).
pub fn is_safe_model_id(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && trimmed.len() <= MAX_MODEL_ID_LEN
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn sanitize_display_title(raw: &str) -> String {
    sanitize_single_line(raw)
        .chars()
        .filter(|c| !matches!(c, '`' | '"' | '\'' | '$'))
        .take(MAX_DISPLAY_TITLE_CHARS)
        .collect::<String>()
        .trim()
        .to_string()
}

fn dedup_safe_models(models: &[AccountModelSummary]) -> Vec<AccountModelSummary> {
    let mut deduped: Vec<AccountModelSummary> = Vec::new();
    let mut idx_by_id: HashMap<String, usize> = HashMap::new();
    for m in models {
        let id = m.id.trim();
        if !is_safe_model_id(id) {
            continue;
        }
        if let Some(&idx) = idx_by_id.get(id) {
            let slot = &mut deduped[idx];
            if slot.title.trim().is_empty() && !m.title.trim().is_empty() {
                slot.title = m.title.clone();
            }
            if slot
                .english_title
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
                && m.english_title
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
            {
                slot.english_title = m.english_title.clone();
            }
            if slot.mode_category.is_none() && m.mode_category.is_some() {
                slot.mode_category = m.mode_category.clone();
            }
        } else {
            idx_by_id.insert(id.to_string(), deduped.len());
            let mut item = m.clone();
            item.id = id.to_string();
            deduped.push(item);
        }
    }
    deduped
}

/// Returns `true` when at least one deduplicated valid model in `models` lacks a usable English
/// title and therefore falls back to its tier slug (e.g. legacy accounts registries written before
/// `hl=en` lookup was introduced).
pub fn has_models_missing_english_title(models: &[AccountModelSummary]) -> bool {
    dedup_safe_models(models).iter().any(|m| {
        m.english_title
            .as_deref()
            .and_then(english_name_to_slug)
            .or_else(|| english_name_to_slug(&m.title))
            .is_none()
    })
}

pub fn build_model_shortcuts(models: &[AccountModelSummary]) -> Vec<ModelShortcut> {
    let deduped = dedup_safe_models(models);

    struct Draft {
        model: AccountModelSummary,
        tier_slug: Option<String>,
        tier_label: Option<String>,
        slug: String,
    }

    let mut drafts: Vec<Draft> = deduped
        .into_iter()
        .map(|model| {
            let tier_slug = model.mode_category.as_deref().and_then(mode_category_slug);
            let tier_label = model.mode_category.as_deref().and_then(mode_category_label);
            let english_slug = model
                .english_title
                .as_deref()
                .and_then(english_name_to_slug)
                .or_else(|| english_name_to_slug(&model.title));
            let mut slug = english_slug
                .or_else(|| tier_slug.clone())
                .unwrap_or_else(|| format!("m-{}", short_id_suffix(&model.id)));
            if RESERVED_MODEL_SLUGS.contains(&slug.as_str()) {
                slug = match &tier_slug {
                    Some(tier) if !RESERVED_MODEL_SLUGS.contains(&tier.as_str()) => {
                        combine_slug(&slug, tier)
                    }
                    _ => combine_slug(&slug, "model"),
                };
            }
            Draft {
                model,
                tier_slug,
                tier_label,
                slug,
            }
        })
        .collect();

    // Pass 1: if multiple models share a base slug, append each model's tier slug.
    let mut base_counts: HashMap<String, usize> = HashMap::new();
    for d in &drafts {
        *base_counts.entry(d.slug.clone()).or_insert(0) += 1;
    }
    for d in &mut drafts {
        if base_counts.get(&d.slug).copied().unwrap_or(0) > 1 {
            if let Some(tier) = &d.tier_slug {
                let already_has_tier = d.slug == *tier || d.slug.ends_with(&format!("-{tier}"));
                if !already_has_tier {
                    d.slug = combine_slug(&d.slug, tier);
                }
            }
        }
    }

    // Pass 2: resolve any remaining duplicates (e.g. same base + same tier) using short id suffix.
    let mut pass2_counts: HashMap<String, usize> = HashMap::new();
    for d in &drafts {
        *pass2_counts.entry(d.slug.clone()).or_insert(0) += 1;
    }
    let mut used: HashSet<String> = HashSet::new();
    for d in &mut drafts {
        let needs_id = pass2_counts.get(&d.slug).copied().unwrap_or(0) > 1
            || RESERVED_MODEL_SLUGS.contains(&d.slug.as_str())
            || used.contains(&d.slug);
        if needs_id {
            let id_suf = short_id_suffix(&d.model.id);
            let mut candidate = combine_slug(&d.slug, &id_suf);
            let mut n = 2usize;
            while RESERVED_MODEL_SLUGS.contains(&candidate.as_str()) || used.contains(&candidate) {
                candidate = combine_slug(&d.slug, &format!("{id_suf}-{n}"));
                n += 1;
            }
            d.slug = candidate;
        }
        used.insert(d.slug.clone());
    }

    drafts
        .into_iter()
        .map(|d| {
            let skill_name = format!("{MODEL_SKILL_PREFIX}{}", d.slug);
            let command = format!("/{skill_name}");
            let display_title = {
                let cleaned = sanitize_display_title(&d.model.title);
                if cleaned.is_empty() {
                    d.model
                        .english_title
                        .as_deref()
                        .map(sanitize_display_title)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| d.slug.clone())
                } else {
                    cleaned
                }
            };
            ModelShortcut {
                skill_name,
                command,
                slug: d.slug,
                model_id: d.model.id,
                display_title,
                english_title: d
                    .model
                    .english_title
                    .as_deref()
                    .map(sanitize_display_title)
                    .filter(|s| !s.is_empty()),
                mode_category: d.model.mode_category,
                tier_label: d.tier_label,
            }
        })
        .collect()
}

/// Validate `exe` as a safe absolute TeamProxy binary path with no quotes or control characters.
fn validated_exe_command(exe: &Path) -> Result<String> {
    let cmd = super::registration::command_for(exe)?;
    if cmd.chars().any(|c| c == '"' || c.is_control()) {
        bail!(
            "실행 파일 경로에 따옴표(\")나 제어 문자가 있어 안전하게 훅 명령을 만들 수 없습니다."
        );
    }
    Ok(cmd)
}

/// Shell command written into `hooks.json` for `PreInvocation` (`"<abs_exe>" agy gemini-mcp relay-hook`).
pub fn hook_command_for(exe: &Path) -> Result<String> {
    let cmd = validated_exe_command(exe)?;
    Ok(format!("\"{cmd}\" agy gemini-mcp relay-hook"))
}

fn write_plugin_file(path: &Path, content: &str) -> Result<()> {
    refuse_symlinks(path)?;
    teamproxy_platform::write_atomic_file(path, content.as_bytes(), false)
        .map_err(|_| anyhow!("플러그인 파일을 저장하지 못했습니다"))
}

fn render_plugin_manifest() -> Result<String> {
    let manifest = json!({
        "name": PLUGIN_NAME,
        "displayName": "TeamProxy Gemini Web Relay",
        "version": env!("CARGO_PKG_VERSION"),
        "description": "Switch an Antigravity chat to Gemini Web via the global teamproxy-gemini MCP server (/gemini-web, /gemini-web-off, /gemini-web-effort, /gemini-web-new, and model shortcuts).",
        "author": { "name": "TeamProxy" },
        "suggestedPrompts": ["/gemini-web", "/gemini-web-off", "/gemini-web-effort"],
    });
    let mut text = serde_json::to_string_pretty(&manifest)?;
    text.push('\n');
    Ok(text)
}

fn render_hooks_json(hook_cmd: &str) -> Result<String> {
    let hooks = json!({
        RELAY_HOOK_NAME: {
            "enabled": true,
            "PreInvocation": [
                {
                    "type": "command",
                    "command": hook_cmd,
                    "timeout": 5
                }
            ]
        }
    });
    let mut text = serde_json::to_string_pretty(&hooks)?;
    text.push('\n');
    Ok(text)
}

fn render_readme(shortcuts: &[ModelShortcut]) -> String {
    let mut out = String::from(
        r#"# TeamProxy Gemini Web Relay

Antigravity 대화에서 전역 `teamproxy-gemini` MCP 서버를 통해 Gemini 웹으로 턴을 중계하는 플러그인입니다.

## Commands

- `/gemini-web` — 현재 대화의 Gemini 웹 중계 모드를 켭니다. 인자를 생략하면 등록된 계정과 모델을 선택해 저장하며, 뒤에 질문을 붙이면 즉시 `gemini-web` 서브에이전트로 전달합니다.
- `/gemini-web-off` — 현재 대화의 Gemini 웹 중계 모드를 끄고 Antigravity가 직접 답변하도록 되돌립니다.
- `/gemini-web-effort <값>` — 현재 대화의 계정·모델은 유지한 채 추론 강도(`auto|low|medium|high|deep`)만 바꿉니다. 대화 상태가 없으면 항상 중계 기본값을 바탕으로 만듭니다.
- `/gemini-web-new [질문]` — 현재 대화의 중계 설정(켜짐/꺼짐·계정·모델·추론 강도)은 유지한 채 연결된 Gemini 웹 대화만 새로 시작합니다. 뒤에 질문을 붙이면 새 Gemini 대화로 바로 전송합니다.
"#,
    );
    if !shortcuts.is_empty() {
        out.push_str("\n## Model Shortcuts\n\n");
        for sc in shortcuts {
            let label = match &sc.tier_label {
                Some(tier) => format!("{} ({tier})", sc.display_title),
                None => sc.display_title.clone(),
            };
            out.push_str(&format!(
                "- `{}` — {} 모델로 중계를 켭니다. 뒤에 강도(`auto|low|medium|high|deep`)와 질문을 붙일 수 있습니다.\n",
                sc.command, label
            ));
        }
    }
    out.push_str(
        r#"
## Notes

- 이 플러그인은 별도의 `mcp_config.json`을 생성하지 않고 전역 `teamproxy-gemini` MCP 서버를 그대로 사용합니다.
- 대화별 상태는 TeamProxy 설정 폴더(`teamproxy/gemini-relay/`)에, 항상 중계 전역 기본값은 `teamproxy/gemini-relay-default.json`에 저장됩니다.
- 같은 Antigravity 대화에서는 `conversation_key`에 연결된 Gemini 웹 대화를 자동으로 이어서 진행하며(모델·추론 강도를 바꿔도 유지), 새 Gemini 대화로 시작하려면 `/gemini-web-new`를 사용합니다.
- 사용자가 첨부한 로컬 이미지 경로는 `gemini-web` 서브에이전트가 `images` 인자로 Gemini 웹에 함께 전달합니다.
"#,
    );
    out
}

fn render_agent_md(agent_model: &str) -> String {
    format!(
        r#"---
name: {RELAY_AGENT_NAME}
description: >-
  Forward a user turn to Gemini Web through the global teamproxy-gemini MCP server
  and return the exact response without answering on your own.
model: {agent_model}
mainAgent: false
subagent: true
inheritMcp: true
---

# Gemini Web Relay Subagent

너는 사용자의 요청을 전역 `teamproxy-gemini` MCP 서버로 Gemini 웹에 전달하고, Gemini 웹의 답변을 그대로 되돌려 주는 중계 전용 서브에이전트다.

## 필수 규칙

1. **도구 제한**: 오직 전역 `teamproxy-gemini` MCP 도구 5개(`gemini_status`, `gemini_models`, `gemini_task_start`, `gemini_task_status`, `gemini_task_cancel`)만 사용한다.
2. **직접 답변 금지**: 질문에 스스로 대신 답하거나 내용을 임의로 축약하지 않는다.
3. **작업 전송**: `gemini_task_start(prompt=..., conversation_key=..., images=..., account=..., model=..., effort=..., wait_seconds=25)`로 요청을 보낸다.
   - `conversation_key`가 주어지면 반드시 넘겨 같은 Gemini 웹 대화를 이어 간다.
   - 사용자가 붙인 로컬 이미지 경로가 있으면 `images` 배열로 넘긴다.
   - `auto`이거나 비어 있는 옵션은 생략한다.
4. **완료 대기**: 응답의 `status == "running"`이면 이 서브에이전트 안에서 작업이 끝날 때까지 `gemini_task_status(task_id=..., wait_seconds=25)`로 확인한다.
5. **승인 대기 처리**: `status == "needs_approval"`이면 절대 대신 승인하거나 재전송하지 말고, 사용자에게 Gemini 웹에서 직접 확인하도록 안내한다.
6. **원본 결과 반환**: 완료되면 Gemini 웹의 답변(`text`)과 `mode`, `answered_by`, 가린 계정 표시(있다면 그대로), 그리고 `thread`(`continued`/`new`)와 `thread_reason`(앞 대화를 이어 가지 못하고 새 대화로 시작한 까닭이 있으면 반드시 그대로 안내)을 빠짐없이 반환한다.
"#
    )
}

fn render_skill_on_md(exe_cmd: &str) -> String {
    format!(
        r#"---
name: gemini-web
description: >-
  Enable Gemini Web relay mode for the current Antigravity conversation (selecting account and model when omitted)
  and optionally forward a prompt right away through the gemini-web subagent.
---

# /gemini-web

현재 Antigravity 대화의 Gemini 웹 중계 모드를 켠다.
항상 중계가 켜져 있으면 이미 중계 중이며(`source=default`), 이 명령으로 이 대화의 계정·모델·추론 강도를 따로 지정하거나 다시 켤 수 있다.

## 절차

1. `[TeamProxy Gemini 중계 문맥]`의 `conversation_key` 또는 `<user_information>`의 `Conversation ID`를 읽는다.
2. 사용자가 계정·모델 인자를 따로 적지 않았다면:
   - 전역 `teamproxy-gemini` MCP의 `gemini_status`로 등록된 계정 목록을 확인한다(필요 시 `gemini_models`로 사용 가능한 모델 목록도 조회한다).
   - `ask_question`으로 사용할 계정(자동 선택 또는 특정 계정)과 모델(웹 기본 또는 모델 ID)을 사용자에게 선택받는다.
3. 선택한 설정을 아래 명령으로 저장해 이 대화의 중계 모드를 켠다(`auto` 옵션은 플래그 생략):
   `"{exe_cmd}" agy gemini-mcp relay on <conversation_key> [--account <계정>] [--model <모델>] [--effort <강도>]`
4. 사용자가 `/gemini-web` 뒤에 바로 질문·작업을 함께 적었으면 `conversation_key`와 사용자 첨부 이미지 경로(있다면 `<ADDITIONAL_METADATA>`의 `The user has uploaded ...` 아래 절대 경로 또는 메시지에 적힌 로컬 이미지 경로)를 함께 넘겨 `invoke_subagent(TypeName="{RELAY_AGENT_NAME}", ...)`로 즉시 전달하고 Gemini 웹의 답변을 그대로 보여 준다.
5. 질문 없이 켜기만 요청했으면 이 대화의 중계 모드가 켜졌음을 설정과 함께 한 줄로 알린다(새 Gemini 대화는 `/{BASE_SKILL_NEW}`, 끌 때는 `/{BASE_SKILL_OFF}`).
"#
    )
}

fn render_skill_off_md(exe_cmd: &str) -> String {
    format!(
        r#"---
name: gemini-web-off
description: >-
  Disable Gemini Web relay mode for the current Antigravity conversation so Antigravity answers directly again.
---

# /gemini-web-off

현재 Antigravity 대화의 Gemini 웹 중계 모드를 끈다.
이 대화만 끈다(항상 중계가 켜져 있어도 이 대화는 Antigravity가 직접 답함).

## 절차

1. `[TeamProxy Gemini 중계 문맥]`의 `conversation_key` 또는 `<user_information>`의 `Conversation ID`를 읽는다.
2. 아래 명령을 실행해 이 대화의 중계 모드를 끈다:
   `"{exe_cmd}" agy gemini-mcp relay off <conversation_key>`
3. 중계 모드가 꺼졌으며 다음 턴부터 Antigravity가 직접 답변함을 한 줄로 알린다.
"#
    )
}

fn render_skill_effort_md(exe_cmd: &str) -> String {
    format!(
        r#"---
name: {BASE_SKILL_EFFORT}
description: >-
  현재 대화의 Gemini 웹 중계 추론 강도(auto|low|medium|high|deep)만 바꿉니다.
  기존 계정·모델 설정은 유지하며, 대화 상태가 없으면 항상 중계 기본값을 바탕으로 만듭니다.
---

# /{BASE_SKILL_EFFORT}

현재 Antigravity 대화의 Gemini 웹 중계 추론 강도만 변경한다(지금 대화의 중계 켜짐/꺼짐·계정·모델과 이어 쓰던 같은 Gemini 웹 대화는 그대로 유지하며, 대화 상태가 없으면 「항상 중계」 기본값을 바탕으로 이 대화 상태를 만든다. 새 Gemini 대화로 시작하려면 `/{BASE_SKILL_NEW}`).

## 지원 강도

- `auto` (별칭: `default`, `unspecified`)
- `low` (별칭: `minimal`, `standard`)
- `medium`
- `high` (별칭: `extended`)
- `deep` (Deep Think, 별칭: `max`, `xhigh`, `deep-think`, `deepthink`, `deep think`)

## 절차

1. `[TeamProxy Gemini 중계 문맥]`의 `conversation_key`, `parsed_effort`, `effort_error`를 읽는다(`effort_error`가 있으면 그 오류를 그대로 안내하고 멈춘다; `conversation_key`가 없으면 `<user_information>`의 `Conversation ID` 사용).
2. 문맥에 `parsed_effort`가 있으면 그 값을 강도로 사용하고, 없으면 `/{BASE_SKILL_EFFORT}` 뒤의 첫 토큰(또는 `deep think` 두 단어)을 추론 강도로 읽는다. 강도 뒤에 질문이 있으면 분리하고, 강도가 비어 있으면 위 지원 강도 목록을 안내하고 멈춘다.
3. 아래 명령으로 추론 강도를 저장한다(지원하지 않는 강도 값이면 명령이 오류로 거절하므로 그 오류를 그대로 안내하고 중단):
   `"{exe_cmd}" agy gemini-mcp relay effort <conversation_key> "<강도>"`
4. 저장 결과의 `enabled`가 `true`이고 강도 뒤에 바로 질문·작업을 함께 적었으면 저장된 계정·모델·새 강도와 `conversation_key`, 사용자 첨부 이미지 경로(있다면)를 함께 넘겨 `invoke_subagent(TypeName="{RELAY_AGENT_NAME}", ...)`로 즉시 전달하고 Gemini 웹의 답변을 그대로 보여 준다.
5. `enabled`가 `false`이면 추론 강도만 저장되었고 중계는 꺼져 있음(`/gemini-web`으로 켜기)을 알린다. 질문 없이 강도만 바꿨으면 변경된 추론 강도와 유지된 모델·계정을 한 줄로 알린다.
"#
    )
}

fn render_skill_new_md(exe_cmd: &str) -> String {
    format!(
        r#"---
name: {BASE_SKILL_NEW}
description: >-
  현재 대화의 Gemini 웹 대화 연결만 새로 시작합니다(중계·모델·강도·계정 유지).
  뒤에 질문을 함께 적으면 새 Gemini 대화로 바로 전송합니다.
---

# /{BASE_SKILL_NEW}

현재 Antigravity 대화의 Gemini 웹 대화 연결만 초기화해 새 Gemini 대화로 시작한다.
이 대화의 중계 켜짐/꺼짐·계정·모델·추론 강도 설정은 그대로 유지한다.

## 절차

1. `[TeamProxy Gemini 중계 문맥]`의 `conversation_key` 또는 `<user_information>`의 `Conversation ID`를 읽는다.
2. 아래 명령을 실행해 이 대화에 저장된 Gemini 대화 짝만 지운다(중계·계정·모델·강도 유지):
   `"{exe_cmd}" agy gemini-mcp relay new <conversation_key>`
3. `/{BASE_SKILL_NEW}` 뒤에 질문이 함께 적혀 있으면(첨부 이미지가 있으면 `<ADDITIONAL_METADATA>`의 `The user has uploaded ...` 아래 절대 경로 목록 또는 메시지에 적힌 로컬 이미지 경로도 함께) 저장된 계정·모델·강도와 `conversation_key`를 넘겨 `invoke_subagent(TypeName="{RELAY_AGENT_NAME}", ...)`로 새 Gemini 대화를 바로 전송하고 답변을 그대로 보여 준다.
4. 질문이 없으면 새 Gemini 대화로 초기화되었으며 다음 턴부터 새 대화로 시작됨을 한 줄로 안내한다.
"#
    )
}

fn render_skill_model_md(exe_cmd: &str, sc: &ModelShortcut) -> String {
    let display = sanitize_display_title(&sc.display_title);
    let label = match &sc.tier_label {
        Some(tier) => format!("{display} ({tier})"),
        None => display.clone(),
    };
    let model_id = sc.model_id.trim();
    format!(
        r#"---
name: {skill_name}
description: >-
  Gemini 웹 중계를 {label} 모델로 켭니다.
  뒤에 추론 강도(auto|low|medium|high|deep)와 질문을 함께 적을 수 있습니다.
---

# {command}

현재 Antigravity 대화의 Gemini 웹 중계를 **{label}** 모델(ID: `{model_id}`)로 켠다.
모델을 바꿔도 같은 Gemini 웹 대화를 이어 가며, 새 Gemini 대화로 시작하려면 `/{BASE_SKILL_NEW}`를 사용한다.

## 인자 형식

- `{command}` — 이 모델로 중계 켜기(추론 강도 기본 `auto`)
- `{command} <강도>` — 이 모델 + 추론 강도 지정 (`auto|low|medium|high|deep`, 별칭: `default|minimal|standard|extended|max|xhigh|deep-think|deep think`)
- `{command} [강도] <질문>` — 설정을 저장한 뒤 곧바로 질문을 Gemini 웹으로 전송

## 절차

1. `[TeamProxy Gemini 중계 문맥]`의 `conversation_key`, 기존 `account`(있다면), `parsed_effort`, `effort_error`를 읽는다(`effort_error`가 있으면 그 오류를 그대로 안내하고 멈춘다; `conversation_key`가 없으면 `<user_information>`의 `Conversation ID` 사용).
2. 문맥에 `parsed_effort`가 있으면 그 값을 `--effort <값>`으로 사용한다. 없으면 명령 뒤 첫 토큰(또는 `deep think` 두 단어)이 위 지원 강도·별칭일 때 `--effort <강도>`로 읽고, 나머지 글자를 질문으로 본다(명시적 `--effort <값>`에 잘못된 값이 들어오면 오류를 안내하고 멈춘다; 첫 토큰이 강도가 아니면 전체를 질문으로 본다).
3. 아래 명령으로 이 대화의 중계 설정을 저장한다(모델은 반드시 ID `{model_id}`로 저장, 문맥의 `account`가 `auto`가 아니면 `--account <계정>` 유지, 강도를 지정하지 않았으면 `--effort` 생략):
   `"{exe_cmd}" agy gemini-mcp relay on <conversation_key> --model "{model_id}" [--account <계정>] [--effort <강도>]`
4. 질문이 함께 있으면 `conversation_key`와 사용자 첨부 이미지 경로(있다면)를 함께 넘겨 `invoke_subagent(TypeName="{RELAY_AGENT_NAME}", ...)`로 즉시 전달하고 Gemini 웹의 답변을 그대로 보여 준다.
5. 질문 없이 켜기만 했으면 **{label}** 모델로 중계가 켜졌음을 추론 강도와 함께 한 줄로 알린다(강도만 바꾸려면 `/{BASE_SKILL_EFFORT} <값>`, 새 Gemini 대화는 `/{BASE_SKILL_NEW}`, 끄려면 `/{BASE_SKILL_OFF}`).
"#,
        skill_name = sc.skill_name,
        command = sc.command,
    )
}

fn prune_stale_model_skills(skills_dir: &Path, expected_dirs: &HashSet<String>) -> Result<()> {
    let Ok(meta) = std::fs::symlink_metadata(skills_dir) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Ok(());
    }
    let entries = std::fs::read_dir(skills_dir)
        .map_err(|_| anyhow!("플러그인 skills 폴더를 읽지 못했습니다"))?;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !name.starts_with(MODEL_SKILL_PREFIX) || expected_dirs.contains(name) {
            continue;
        }
        let target = skills_dir.join(name);
        let Ok(tmeta) = std::fs::symlink_metadata(&target) else {
            continue;
        };
        if tmeta.file_type().is_symlink() {
            continue;
        }
        if tmeta.is_dir() {
            std::fs::remove_dir_all(&target)
                .map_err(|_| anyhow!("사라진 모델 명령 폴더를 정리하지 못했습니다"))?;
        }
    }
    Ok(())
}

fn materialize_plugin_with_models_and_agent(
    plugin_dir: &Path,
    exe: &Path,
    agent_model: &str,
    models: &[AccountModelSummary],
) -> Result<Vec<ModelShortcut>> {
    let exe_cmd = validated_exe_command(exe)?;
    let hook_cmd = format!("\"{exe_cmd}\" agy gemini-mcp relay-hook");
    let skills_dir = plugin_dir.join("skills");
    refuse_symlinks(plugin_dir)?;
    refuse_symlinks(&skills_dir)?;

    let shortcuts = build_model_shortcuts(models);
    let manifest = render_plugin_manifest()?;
    let hooks = render_hooks_json(&hook_cmd)?;
    let readme = render_readme(&shortcuts);
    let agent_md = render_agent_md(agent_model);
    let skill_on_md = render_skill_on_md(&exe_cmd);
    let skill_off_md = render_skill_off_md(&exe_cmd);
    let skill_effort_md = render_skill_effort_md(&exe_cmd);
    let skill_new_md = render_skill_new_md(&exe_cmd);

    write_plugin_file(&plugin_dir.join("plugin.json"), &manifest)?;
    write_plugin_file(&plugin_dir.join("hooks.json"), &hooks)?;
    write_plugin_file(&plugin_dir.join("README.md"), &readme)?;
    write_plugin_file(
        &plugin_dir
            .join("agents")
            .join(format!("{RELAY_AGENT_NAME}.md")),
        &agent_md,
    )?;
    write_plugin_file(
        &skills_dir.join(BASE_SKILL_ON).join("SKILL.md"),
        &skill_on_md,
    )?;
    write_plugin_file(
        &skills_dir.join(BASE_SKILL_OFF).join("SKILL.md"),
        &skill_off_md,
    )?;
    write_plugin_file(
        &skills_dir.join(BASE_SKILL_EFFORT).join("SKILL.md"),
        &skill_effort_md,
    )?;
    write_plugin_file(
        &skills_dir.join(BASE_SKILL_NEW).join("SKILL.md"),
        &skill_new_md,
    )?;

    let mut expected_dirs: HashSet<String> = [
        BASE_SKILL_ON.to_string(),
        BASE_SKILL_OFF.to_string(),
        BASE_SKILL_EFFORT.to_string(),
        BASE_SKILL_NEW.to_string(),
    ]
    .into_iter()
    .collect();
    for sc in &shortcuts {
        let md = render_skill_model_md(&exe_cmd, sc);
        write_plugin_file(&skills_dir.join(&sc.skill_name).join("SKILL.md"), &md)?;
        expected_dirs.insert(sc.skill_name.clone());
    }
    prune_stale_model_skills(&skills_dir, &expected_dirs)?;
    Ok(shortcuts)
}

/// Generate all base plugin files (plus any model shortcut skills from `models`) inside
/// `plugin_dir` using atomic writes, pruning stale model skills inside `plugin_dir/skills/` only.
/// Never writes `mcp_config.json`.
pub fn materialize_plugin_with_models(
    plugin_dir: &Path,
    exe: &Path,
    models: &[AccountModelSummary],
) -> Result<Vec<ModelShortcut>> {
    materialize_plugin_with_models_and_agent(plugin_dir, exe, DEFAULT_AGENT_MODEL, models)
}

/// Generate the base plugin files inside `plugin_dir` (no model shortcuts) using atomic writes.
/// Never writes `mcp_config.json`.
pub fn materialize_plugin(plugin_dir: &Path, exe: &Path) -> Result<()> {
    materialize_plugin_with_models_and_agent(plugin_dir, exe, DEFAULT_AGENT_MODEL, &[])?;
    Ok(())
}

/// Output captured from running an `agy` CLI subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyCmdOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Abstraction over running `agy plugin ...` so installation, removal and status checks stay
/// 100% unit-testable offline.
pub trait AgyPluginRunner: Send + Sync {
    fn run(&self, args: &[&str]) -> Result<AgyCmdOutput>;
}

/// Real `agy` CLI runner with a bounded timeout and concurrent stdout/stderr draining.
#[derive(Debug, Clone)]
pub struct SystemAgyRunner {
    pub bin: PathBuf,
    pub timeout: Duration,
    #[cfg(test)]
    extra_env: Vec<(String, String)>,
}

impl SystemAgyRunner {
    pub fn new(bin: PathBuf) -> Self {
        Self {
            bin,
            timeout: DEFAULT_AGY_TIMEOUT,
            #[cfg(test)]
            extra_env: Vec::new(),
        }
    }

    pub fn with_timeout(bin: PathBuf, timeout: Duration) -> Self {
        Self {
            bin,
            timeout,
            #[cfg(test)]
            extra_env: Vec::new(),
        }
    }
}

/// Bounded grace window for draining stdout/stderr reader channels after `agy` exits or is killed
/// so a lingering grandchild holding an inherited pipe never blocks `SystemAgyRunner::run`.
const AGY_PIPE_DRAIN_GRACE: Duration = Duration::from_millis(200);

fn spawn_capped_reader<R: Read + Send + 'static>(
    mut stream: R,
    cap: usize,
) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut sent = 0usize;
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let room = cap.saturating_sub(sent);
                    if room > 0 {
                        let take = n.min(room);
                        sent += take;
                        if tx.send(buf[..take].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });
    rx
}

/// Drains chunks from `rx` up to `cap` bytes until EOF (`Disconnected`) or `grace` elapses.
/// Returns `(collected_bytes, reached_eof)`.
fn drain_reader(
    rx: Option<std::sync::mpsc::Receiver<Vec<u8>>>,
    cap: usize,
    grace: Duration,
) -> (Vec<u8>, bool) {
    let Some(rx) = rx else {
        return (Vec::new(), true);
    };
    let mut out = Vec::new();
    let deadline = Instant::now() + grace;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(chunk) => {
                let room = cap.saturating_sub(out.len());
                if room > 0 {
                    out.extend_from_slice(&chunk[..chunk.len().min(room)]);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return (out, true),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return (out, false),
        }
    }
}

fn kill_and_reap(
    child: &mut std::process::Child,
    pid: u32,
    out_rx: Option<std::sync::mpsc::Receiver<Vec<u8>>>,
    err_rx: Option<std::sync::mpsc::Receiver<Vec<u8>>>,
) {
    teamproxy_platform::kill_process_tree(pid);
    let _ = child.kill();
    let _ = child.wait();
    let _ = drain_reader(out_rx, MAX_AGY_OUTPUT_BYTES, AGY_PIPE_DRAIN_GRACE);
    let _ = drain_reader(err_rx, MAX_AGY_OUTPUT_BYTES, AGY_PIPE_DRAIN_GRACE);
}

impl AgyPluginRunner for SystemAgyRunner {
    fn run(&self, args: &[&str]) -> Result<AgyCmdOutput> {
        let mut cmd = std::process::Command::new(&self.bin);
        cmd.args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .env_remove("TEAMCLAUDE_PROVIDER")
            .env_remove("TEAMCLAUDE_CONFIG");
        teamproxy_platform::configure_isolated_process_group(&mut cmd);
        teamproxy_platform::configure_hidden_command(&mut cmd);
        #[cfg(test)]
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }

        let mut child = cmd
            .spawn()
            .map_err(|_| anyhow!("Antigravity CLI(agy) 실행에 실패했습니다"))?;
        let pid = child.id();

        let out_rx = child
            .stdout
            .take()
            .map(|s| spawn_capped_reader(s, MAX_AGY_OUTPUT_BYTES));
        let err_rx = child
            .stderr
            .take()
            .map(|s| spawn_capped_reader(s, MAX_AGY_OUTPUT_BYTES));

        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    let now = Instant::now();
                    if now >= deadline {
                        kill_and_reap(&mut child, pid, out_rx, err_rx);
                        bail!("Antigravity CLI(agy) 응답 시간이 초과되어 중단했습니다");
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    std::thread::sleep(AGY_WAIT_POLL.min(remaining));
                }
                Err(_) => {
                    kill_and_reap(&mut child, pid, out_rx, err_rx);
                    bail!("Antigravity CLI(agy) 종료 상태를 확인하지 못했습니다");
                }
            }
        };

        let (stdout_bytes, out_eof) =
            drain_reader(out_rx, MAX_AGY_OUTPUT_BYTES, AGY_PIPE_DRAIN_GRACE);
        let (stderr_bytes, err_eof) =
            drain_reader(err_rx, MAX_AGY_OUTPUT_BYTES, AGY_PIPE_DRAIN_GRACE);
        if !out_eof || !err_eof {
            teamproxy_platform::kill_process_tree(pid);
        }

        Ok(AgyCmdOutput {
            success: status.success(),
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        })
    }
}

fn find_agy_bin_with(
    env_override: Option<std::ffi::OsString>,
    fallback: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(raw) = env_override.filter(|v| !v.to_string_lossy().trim().is_empty()) {
        let path = PathBuf::from(raw);
        return path.is_file().then_some(path);
    }
    fallback()
}

/// Locate the installed `agy` binary: when `TEAMAGY_AGY_BIN` is set (non-blank), strictly check
/// only that path without falling back to `PATH`; otherwise check
/// [`crate::providers::agy::resolve_agy_bin`] and `PATH`.
pub fn find_agy_bin() -> Option<PathBuf> {
    find_agy_bin_with(std::env::var_os("TEAMAGY_AGY_BIN"), || {
        let bin = crate::providers::agy::resolve_agy_bin();
        if bin.is_file() {
            return Some(bin);
        }
        teamproxy_platform::resolve_binary_in_path("agy")
    })
}

/// Installation and activation status of the Gemini Web relay plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RelayStatus {
    pub plugin_name: String,
    pub agy_available: bool,
    pub staged: bool,
    pub installed: bool,
    pub enabled: bool,
    pub detail: String,
    #[serde(default)]
    pub model_commands: Vec<String>,
    /// Non-`None` when `agy plugin list --json` failed, timed out, or returned unreadable output
    /// (distinguishing an unknown state from a confirmed "not installed").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_error: Option<String>,
}

fn summarize_cmd_output(out: &AgyCmdOutput) -> String {
    let stderr = out.stderr.trim();
    let stdout = out.stdout.trim();
    let combined = match (stderr.is_empty(), stdout.is_empty()) {
        (false, true) => stderr.to_string(),
        (true, false) => stdout.to_string(),
        (false, false) => format!("{stderr} | {stdout}"),
        (true, true) => "출력 없음".to_string(),
    };
    let compact: String = combined.split_whitespace().collect::<Vec<_>>().join(" ");
    const MAX_CHARS: usize = 300;
    if compact.chars().count() > MAX_CHARS {
        let head: String = compact.chars().take(MAX_CHARS).collect();
        format!("{head}…")
    } else {
        compact
    }
}

fn should_fallback_agent_model(out: &AgyCmdOutput) -> bool {
    let combined = format!("{} {}", out.stdout, out.stderr).to_ascii_lowercase();
    combined.contains("flash_lite") || combined.contains("model")
}

fn is_not_installed_output(out: &AgyCmdOutput) -> bool {
    let combined = format!("{} {}", out.stdout, out.stderr).to_ascii_lowercase();
    [
        "not installed",
        "not found",
        "does not exist",
        "no such plugin",
        "unknown plugin",
        "설치되어 있지",
        "찾을 수 없",
    ]
    .iter()
    .any(|needle| combined.contains(needle))
}

fn is_model_skill_name(name: &str) -> bool {
    name.starts_with(MODEL_SKILL_PREFIX)
        && !matches!(
            name,
            BASE_SKILL_ON | BASE_SKILL_OFF | BASE_SKILL_EFFORT | BASE_SKILL_NEW
        )
        && name.len() > MODEL_SKILL_PREFIX.len()
}

fn extract_model_commands_from_skills(skills: &[String]) -> Vec<String> {
    let mut cmds: Vec<String> = skills
        .iter()
        .map(|s| s.trim().trim_start_matches('/'))
        .filter(|s| is_model_skill_name(s))
        .map(|s| format!("/{s}"))
        .collect();
    cmds.sort();
    cmds.dedup();
    cmds
}

fn read_staged_model_commands(plugin_dir: &Path) -> Vec<String> {
    if refuse_symlinks(plugin_dir).is_err() {
        return Vec::new();
    }
    let skills_dir = plugin_dir.join("skills");
    if refuse_symlinks(&skills_dir).is_err() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(&skills_dir) else {
        return Vec::new();
    };
    let mut cmds = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !is_model_skill_name(name) {
            continue;
        }
        let dir_path = skills_dir.join(name);
        if std::fs::symlink_metadata(&dir_path)
            .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
            && std::fs::symlink_metadata(dir_path.join("SKILL.md"))
                .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
        {
            cmds.push(format!("/{name}"));
        }
    }
    cmds.sort();
    cmds.dedup();
    cmds
}

fn parse_skills_field(obj: &serde_json::Map<String, Value>) -> Option<Vec<String>> {
    obj.get("skills").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    })
}

fn parse_plugin_entry(entry: &Value) -> Option<(bool, Option<Vec<String>>)> {
    match entry {
        Value::String(name) if name == PLUGIN_NAME => Some((true, None)),
        Value::Object(obj) => {
            let matched = obj.get("name").and_then(Value::as_str) == Some(PLUGIN_NAME)
                || obj.get("id").and_then(Value::as_str) == Some(PLUGIN_NAME);
            if !matched {
                return None;
            }
            let enabled = obj
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| !obj.get("disabled").and_then(Value::as_bool).unwrap_or(false));
            Some((enabled, parse_skills_field(obj)))
        }
        _ => None,
    }
}

fn parse_plugin_list_json(stdout: &str) -> Result<(bool, bool, Option<Vec<String>>)> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok((false, false, None));
    }
    let val: Value = serde_json::from_str(trimmed)
        .map_err(|e| anyhow!("플러그인 목록 JSON 형식이 올바르지 않습니다: {e}"))?;
    match &val {
        Value::Array(items) => {
            for item in items {
                if let Some((enabled, skills)) = parse_plugin_entry(item) {
                    return Ok((true, enabled, skills));
                }
            }
            Ok((false, false, None))
        }
        Value::Object(map) => {
            if let Some(items) = map.get("plugins").and_then(Value::as_array) {
                for item in items {
                    if let Some((enabled, skills)) = parse_plugin_entry(item) {
                        return Ok((true, enabled, skills));
                    }
                }
                return Ok((false, false, None));
            }
            if let Some(entry) = map.get(PLUGIN_NAME) {
                let (enabled, skills) = match entry {
                    Value::Bool(b) => (*b, None),
                    Value::Object(obj) => {
                        let en = obj
                            .get("enabled")
                            .and_then(Value::as_bool)
                            .unwrap_or_else(|| {
                                !obj.get("disabled").and_then(Value::as_bool).unwrap_or(false)
                            });
                        (en, parse_skills_field(obj))
                    }
                    _ => (true, None),
                };
                return Ok((true, enabled, skills));
            }
            Ok((false, false, None))
        }
        _ => bail!("플러그인 목록 JSON의 최상위가 배열 또는 객체가 아닙니다."),
    }
}

fn remove_staging_dir_if_real(dir: &Path) -> Result<()> {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if dir
        .ancestors()
        .skip(1)
        .take(CHECKED_PARENTS)
        .any(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()))
    {
        return Ok(());
    }
    if meta.is_dir() {
        std::fs::remove_dir_all(dir)
            .map_err(|_| anyhow!("플러그인 스테이징 폴더를 지우지 못했습니다"))?;
    }
    Ok(())
}

fn read_enabled_models_at(path: &Path) -> Vec<AccountModelSummary> {
    AccountsRegistry::read(path)
        .ok()
        .flatten()
        .map(|reg| reg.enabled_models_union())
        .unwrap_or_default()
}

fn stage_validate_and_install(
    dir: &Path,
    exe: &Path,
    runner: &dyn AgyPluginRunner,
    models: &[AccountModelSummary],
) -> Result<()> {
    let dir_str = dir
        .to_str()
        .ok_or_else(|| anyhow!("플러그인 스테이징 경로를 UTF-8로 읽을 수 없습니다"))?;

    materialize_plugin_with_models_and_agent(dir, exe, DEFAULT_AGENT_MODEL, models)?;

    let mut validation = runner.run(&["plugin", "validate", "--strict", "--json", dir_str])?;
    if !validation.success && should_fallback_agent_model(&validation) {
        materialize_plugin_with_models_and_agent(dir, exe, FALLBACK_AGENT_MODEL, models)?;
        validation = runner.run(&["plugin", "validate", "--strict", "--json", dir_str])?;
    }
    if !validation.success {
        bail!(
            "Antigravity 플러그인 검증에 실패했습니다: {}",
            summarize_cmd_output(&validation)
        );
    }

    let installed = runner.run(&["plugin", "install", dir_str])?;
    if !installed.success {
        bail!(
            "Antigravity 플러그인 설치에 실패했습니다: {}",
            summarize_cmd_output(&installed)
        );
    }
    Ok(())
}

fn plugin_op_lock_path(config_dir: &Path) -> PathBuf {
    config_dir
        .join("teamproxy")
        .join("locks")
        .join("gemini-relay-plugin.lock")
}

/// Serialize plugin install / refresh / uninstall across processes and GUI tasks so a scan-end
/// refresh can never reinstall a plugin that a concurrent uninstall just removed.
fn acquire_plugin_op_lock(config_dir: &Path) -> Result<crate::config::ConfigLockGuard> {
    let tp_dir = config_dir.join("teamproxy");
    if std::fs::symlink_metadata(&tp_dir).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!(
            "중계 설정·플러그인 경로가 심볼릭 링크라 따라가지 않고 멈췄습니다 — 실제 파일·폴더로 바꾼 뒤 다시 하세요"
        );
    }
    let lock_path = plugin_op_lock_path(config_dir);
    refuse_symlinks(&lock_path)?;
    if let Some(parent) = lock_path.parent() {
        teamproxy_platform::create_private_dir_all(parent)
            .map_err(|_| anyhow!("중계 플러그인 잠금 폴더를 만들지 못했습니다"))?;
    }
    crate::config::acquire_config_lock(&lock_path, PLUGIN_OP_LOCK_TIMEOUT).map_err(|_| {
        anyhow!("다른 중계 플러그인 작업이 진행 중입니다 — 잠시 뒤 다시 시도하세요")
    })
}

/// Stage (with the supplied model shortcuts), validate, install, and enable the relay plugin
/// using `runner`.
///
/// If strict validation fails with a `flash_lite` / `model` complaint, re-renders the subagent
/// with `model: flash` and validates once more before failing or installing.
pub fn install_with_models(
    config_dir: &Path,
    exe: &Path,
    runner: &dyn AgyPluginRunner,
    models: &[AccountModelSummary],
) -> Result<RelayStatus> {
    let _lock = acquire_plugin_op_lock(config_dir)?;
    let dir = plugin_dir(config_dir);
    stage_validate_and_install(&dir, exe, runner, models)?;

    let enabled = runner.run(&["plugin", "enable", PLUGIN_NAME])?;
    if !enabled.success {
        bail!(
            "Antigravity 플러그인 활성화에 실패했습니다: {}",
            summarize_cmd_output(&enabled)
        );
    }

    Ok(status_with(config_dir, true, Some(runner)))
}

/// Stage, validate, install, and enable the relay plugin using `runner`, automatically loading
/// enabled account models from `<config_dir>/teamproxy/gemini-web-accounts.json` when present.
pub fn install_with(
    config_dir: &Path,
    exe: &Path,
    runner: &dyn AgyPluginRunner,
) -> Result<RelayStatus> {
    let models = read_enabled_models_at(&accounts::default_accounts_path(config_dir));
    install_with_models(config_dir, exe, runner, &models)
}

/// When the relay plugin is already installed in Antigravity, regenerate its staged skills from
/// `models` (pruning removed model shortcuts inside our plugin folder only), validate strictly,
/// and reinstall in place (preserving the plugin's enabled/disabled state). Returns `Ok(None)`
/// without writing any files when the plugin is not installed, and the reason when that could not
/// be told.
pub fn refresh_if_installed_with(
    config_dir: &Path,
    exe: &Path,
    runner: &dyn AgyPluginRunner,
    models: &[AccountModelSummary],
) -> Result<Option<RelayStatus>> {
    // A plugin list that could not be read says nothing about being installed: report it.
    let installed = || match status_with(config_dir, true, Some(runner)) {
        RelayStatus { status_error: Some(e), .. } => Err(anyhow!(e)),
        st => Ok(st.installed),
    };
    // Fast read-only check before creating any lock directory when not installed.
    if !installed()? {
        return Ok(None);
    }
    let _lock = acquire_plugin_op_lock(config_dir)?;
    // Re-check under the shared plugin op lock so a concurrent uninstall is never undone.
    if !installed()? {
        return Ok(None);
    }
    let dir = plugin_dir(config_dir);
    stage_validate_and_install(&dir, exe, runner, models)?;
    Ok(Some(status_with(config_dir, true, Some(runner))))
}

/// Uninstall only our plugin (`teamproxy-gemini-relay`) from Antigravity and remove our staging
/// folder (never following symlinks).
pub fn uninstall_with(config_dir: &Path, runner: &dyn AgyPluginRunner) -> Result<RelayStatus> {
    let _lock = acquire_plugin_op_lock(config_dir)?;
    let removed = runner.run(&["plugin", "uninstall", PLUGIN_NAME])?;
    if !removed.success && !is_not_installed_output(&removed) {
        bail!(
            "Antigravity 플러그인 제거에 실패했습니다: {}",
            summarize_cmd_output(&removed)
        );
    }
    remove_staging_dir_if_real(&plugin_dir(config_dir))?;
    Ok(status_with(config_dir, true, Some(runner)))
}

fn relay_status(
    agy_available: bool,
    staged: bool,
    installed: bool,
    enabled: bool,
    detail: impl Into<String>,
    model_commands: Vec<String>,
) -> RelayStatus {
    RelayStatus {
        plugin_name: PLUGIN_NAME.to_string(),
        agy_available,
        staged,
        installed,
        enabled,
        detail: detail.into(),
        model_commands,
        status_error: None,
    }
}

fn relay_status_error(
    staged: bool,
    detail: impl Into<String>,
    model_commands: Vec<String>,
) -> RelayStatus {
    let detail = detail.into();
    RelayStatus {
        plugin_name: PLUGIN_NAME.to_string(),
        agy_available: true,
        staged,
        installed: false,
        enabled: false,
        status_error: Some(detail.clone()),
        detail,
        model_commands,
    }
}

/// Read-only inspection of the relay plugin's staging, installation and enabled state.
/// Performs zero file writes.
pub fn status_with(
    config_dir: &Path,
    agy_available: bool,
    runner: Option<&dyn AgyPluginRunner>,
) -> RelayStatus {
    let dir = plugin_dir(config_dir);
    let manifest = dir.join("plugin.json");
    let staged = refuse_symlinks(&dir).is_ok()
        && std::fs::symlink_metadata(&manifest).is_ok_and(|m| m.is_file());
    let staged_cmds = if staged {
        read_staged_model_commands(&dir)
    } else {
        Vec::new()
    };

    if !agy_available {
        return relay_status(
            false,
            staged,
            false,
            false,
            "Antigravity CLI(agy)를 찾지 못했습니다",
            staged_cmds,
        );
    }

    let Some(runner) = runner else {
        return relay_status_error(
            staged,
            "Antigravity CLI 실행기를 사용할 수 없습니다",
            staged_cmds,
        );
    };

    let output = match runner.run(&["plugin", "list", "--json"]) {
        Ok(out) => out,
        Err(err) => {
            return relay_status_error(
                staged,
                format!("Antigravity 플러그인 목록을 확인하지 못했습니다: {err}"),
                staged_cmds,
            );
        }
    };

    if !output.success {
        return relay_status_error(
            staged,
            format!(
                "Antigravity 플러그인 목록 조회 실패: {}",
                summarize_cmd_output(&output)
            ),
            staged_cmds,
        );
    }

    match parse_plugin_list_json(&output.stdout) {
        Ok((installed, enabled, skills)) => {
            let detail = match (installed, enabled, staged) {
                (true, true, _) => "설치됨 (활성화됨)",
                (true, false, _) => "설치됨 (비활성화됨)",
                (false, _, true) => "플러그인 파일은 준비되었으나 Antigravity에 설치되지 않았습니다",
                (false, _, false) => "설치되지 않음",
            };
            let model_commands = if installed {
                match skills {
                    Some(list) => extract_model_commands_from_skills(&list),
                    None => staged_cmds,
                }
            } else {
                staged_cmds
            };
            relay_status(true, staged, installed, enabled, detail, model_commands)
        }
        Err(err) => relay_status_error(
            staged,
            format!("Antigravity 플러그인 목록을 해석하지 못했습니다: {err}"),
            staged_cmds,
        ),
    }
}

/// Install and enable the relay plugin using the default config dir, active accounts registry,
/// and detected `agy` binary.
pub fn install(exe: &Path) -> Result<RelayStatus> {
    let Some(bin) = find_agy_bin() else {
        bail!("Antigravity CLI(agy)를 찾지 못했습니다. 먼저 Antigravity CLI를 설치하세요.");
    };
    let runner = SystemAgyRunner::new(bin);
    let models = read_enabled_models_at(&accounts::accounts_path());
    install_with_models(&teamproxy_platform::default_config_dir(), exe, &runner, &models)
}

/// Refresh model shortcut skills when the relay plugin is already installed, using `registry`'s
/// enabled accounts model union. No-op (`Ok(None)`) when `agy` is missing or the plugin is not
/// installed.
pub fn refresh_if_installed(
    exe: &Path,
    registry: &AccountsRegistry,
) -> Result<Option<RelayStatus>> {
    let Some(bin) = find_agy_bin() else {
        return Ok(None);
    };
    let runner = SystemAgyRunner::new(bin);
    let models = registry.enabled_models_union();
    refresh_if_installed_with(&teamproxy_platform::default_config_dir(), exe, &runner, &models)
}

/// Uninstall the relay plugin and remove its staging folder using the default config dir and `agy`.
pub fn uninstall() -> Result<RelayStatus> {
    let Some(bin) = find_agy_bin() else {
        bail!("Antigravity CLI(agy)를 찾지 못했습니다. 먼저 Antigravity CLI를 설치하세요.");
    };
    let runner = SystemAgyRunner::new(bin);
    uninstall_with(&teamproxy_platform::default_config_dir(), &runner)
}

/// Return `true` when the staged relay plugin files under `config_dir` are older than this
/// binary (missing the `/gemini-web-new` skill or recording a different `plugin.json` version),
/// so `relay status` can advise refreshing an already-installed plugin after an upgrade.
pub fn staged_plugin_needs_refresh(config_dir: &Path) -> bool {
    let dir = plugin_dir(config_dir);
    if refuse_symlinks(&dir).is_err() {
        return false;
    }
    let new_skill = dir.join("skills").join(BASE_SKILL_NEW).join("SKILL.md");
    if refuse_symlinks(&new_skill).is_err() {
        return false;
    }
    if !new_skill.is_file() {
        return true;
    }
    let manifest_path = dir.join("plugin.json");
    if refuse_symlinks(&manifest_path).is_err() {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(&manifest_path) else {
        return true;
    };
    let Ok(val) = serde_json::from_str::<Value>(&text) else {
        return true;
    };
    val.get("version").and_then(Value::as_str) != Some(env!("CARGO_PKG_VERSION"))
}

/// Inspect the relay plugin status using the default config dir and detected `agy` binary.
pub fn status() -> RelayStatus {
    let config_dir = teamproxy_platform::default_config_dir();
    match find_agy_bin() {
        Some(bin) => {
            let runner = SystemAgyRunner::with_timeout(bin, STATUS_AGY_TIMEOUT);
            status_with(&config_dir, true, Some(&runner))
        }
        None => status_with(&config_dir, false, None),
    }
}

enum SlashCmdKind<'a> {
    OnOrOff,
    New,
    Effort(&'a str),
    ModelShortcut(&'a str),
}

fn classify_gemini_web_slash_cmd(input: &str) -> Option<SlashCmdKind<'_>> {
    let (head, tail) = split_first_token(input);
    let head_lower = head.to_ascii_lowercase();
    let rest = head_lower.strip_prefix("/gemini-web")?;
    if rest.is_empty() {
        return Some(SlashCmdKind::OnOrOff);
    }
    let suffix = rest.strip_prefix('-')?;
    if suffix.is_empty()
        || suffix.starts_with('-')
        || suffix.ends_with('-')
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return None;
    }
    Some(match suffix {
        "off" => SlashCmdKind::OnOrOff,
        "new" => SlashCmdKind::New,
        "effort" => SlashCmdKind::Effort(tail),
        _ => SlashCmdKind::ModelShortcut(tail),
    })
}

fn format_slash_context(
    safe_key: &str,
    state: Option<&RelaySessionState>,
    from_default: bool,
    kind: SlashCmdKind<'_>,
) -> String {
    let base = format_relay_context(safe_key, state, from_default);
    let extra = match kind {
        SlashCmdKind::OnOrOff | SlashCmdKind::New => None,
        SlashCmdKind::Effort(tail) => match parse_effort_command_args(tail) {
            Ok(parsed) => Some(format!("parsed_effort={}", parsed.effort.as_str())),
            Err(err) => Some(format!("effort_error={}", sanitize_single_line(&err.to_string()))),
        },
        SlashCmdKind::ModelShortcut(tail) => match parse_shortcut_command_args(tail) {
            Ok(ShortcutCommandArgs {
                effort: Some(e), ..
            }) => Some(format!("parsed_effort={}", e.as_str())),
            Ok(ShortcutCommandArgs { effort: None, .. }) => None,
            Err(err) => Some(format!("effort_error={}", sanitize_single_line(&err.to_string()))),
        },
    };
    match extra {
        Some(tag) => {
            let trimmed = base.strip_suffix(']').unwrap_or(&base);
            format!("{trimmed} | {tag}]")
        }
        None => base,
    }
}

fn format_opt_field(value: Option<&str>) -> String {
    match value.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect(),
        None => "auto".to_string(),
    }
}

fn inject_system_message(msg: String) -> Value {
    json!({
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": msg
                }
            }
        ]
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelaySource {
    Session,
    Default,
}

fn format_relay_context(
    safe_key: &str,
    state: Option<&RelaySessionState>,
    from_default: bool,
) -> String {
    let enabled = state.is_some_and(|s| s.enabled);
    let account = format_opt_field(state.and_then(|s| s.account.as_deref()));
    let model = format_opt_field(state.and_then(|s| s.model.as_deref()));
    let effort = format_opt_field(state.and_then(|s| s.effort.as_deref()));
    let source = if from_default {
        " | source=default"
    } else {
        ""
    };
    format!(
        "[TeamProxy Gemini 중계 문맥 | conversation_key={safe_key} | enabled={enabled} | account={account} | model={model} | effort={effort}{source}]"
    )
}

fn format_relay_instruction(
    safe_key: &str,
    active: &RelaySessionState,
    source: RelaySource,
) -> String {
    let account = format_opt_field(active.account.as_deref());
    let model = format_opt_field(active.model.as_deref());
    let effort = format_opt_field(active.effort.as_deref());
    let source_tag = match source {
        RelaySource::Session => "",
        RelaySource::Default => " | source=default",
    };
    format!(
        "[TeamProxy Gemini 중계 켜짐 | conversation_key={safe_key} | account={account} | model={model} | effort={effort}{source_tag}]\n\
이 대화는 Gemini 웹 중계 모드가 켜져 있습니다. Antigravity가 직접 답변하지 말고, 이번 사용자 요청을 `{RELAY_AGENT_NAME}` 서브에이전트(`invoke_subagent`, `TypeName=\"{RELAY_AGENT_NAME}\"`)에 맡겨 전역 `teamproxy-gemini` MCP로 처리한 뒤 Gemini 웹의 답변을 그대로 보여 주세요.\n\
- `{RELAY_AGENT_NAME}` 서브에이전트를 호출할 때 반드시 `conversation_key={safe_key}`를 넘겨 같은 Gemini 웹 대화를 이어 가세요.\n\
- 사용자가 이미지를 첨부했으면(`<ADDITIONAL_METADATA>`의 `The user has uploaded N image(s):` 아래 절대 경로 목록 또는 메시지에 적힌 로컬 이미지 경로) 그 파일 경로들을 함께 넘겨 `images` 인자로 전달하게 하세요.\n\
- 메인 에이전트에서 직접 폴링하지 말고 `{RELAY_AGENT_NAME}` 서브에이전트가 끝날 때까지 기다립니다.\n\
- `needs_approval` 응답이 오면 절대 대신 승인하거나 재전송하지 말고 사용자에게 Gemini 웹에서 직접 확인하도록 안내하세요.\n\
- 같은 대화에서 Gemini 웹 대화만 새로 시작하려면 `/{BASE_SKILL_NEW}`, 중계 모드를 끄려면 `/{BASE_SKILL_OFF}`를 입력하면 됩니다."
    )
}

/// Return `true` when the `TEAMPROXY_GEMINI_RELAY` value disables the relay hook for this run
/// (`off`, `0`, or `false`, ASCII case-insensitive after trimming). Any other value, empty string,
/// non-UTF-8 value, or `None` leaves relay behavior unchanged.
pub fn relay_disabled_by_env(value: Option<&OsStr>) -> bool {
    let Some(raw) = value.and_then(OsStr::to_str) else {
        return false;
    };
    let trimmed = raw.trim();
    trimmed.eq_ignore_ascii_case("off")
        || trimmed == "0"
        || trimmed.eq_ignore_ascii_case("false")
}

/// Process an Antigravity `PreInvocation` hook stdin JSON payload using an explicit global
/// always-relay default file path and optional `TEAMPROXY_GEMINI_RELAY` environment value.
///
/// Priority:
/// 0. Process opt-out: when `relay_env` is `off`, `0`, or `false` (ASCII case-insensitive),
///    always return `{}` immediately regardless of input, session state, or global default.
/// 1. Non-initial invocations (`invocationNum != 0`), subagent conversations
///    (`parentConversationId` present or `rootConversationId != conversationId`), and invalid or
///    blank payloads always fail open (`{}`).
/// 2. An explicit per-conversation state file (`<state_dir>/<safe_key>.json`) wins — both ON and
///    OFF (so `/gemini-web-off` stays off even when the global default is ON).
/// 3. When no per-conversation file exists, falls back to `default_path` (missing, malformed, or
///    symlinked default files are treated as OFF).
/// 4. Otherwise returns `{}`.
pub fn handle_pre_invocation_with_default(
    state_dir: &Path,
    default_path: Option<&Path>,
    stdin_json: &str,
    relay_env: Option<&OsStr>,
) -> Value {
    if relay_disabled_by_env(relay_env) {
        return json!({});
    }
    let trimmed = stdin_json.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(trimmed) else {
        return json!({});
    };

    if payload
        .get("invocationNum")
        .is_some_and(|inv| inv.as_i64() != Some(0))
    {
        return json!({});
    }

    if payload
        .get("parentConversationId")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return json!({});
    }

    let conv_id = payload
        .get("conversationId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if conv_id.is_empty() {
        return json!({});
    }

    if payload
        .get("rootConversationId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|root_id| root_id != conv_id)
    {
        return json!({});
    }

    let last_input = payload
        .get("lastUserInput")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if last_input.is_empty() {
        return json!({});
    }

    let Some(safe_key) = normalize_conversation_key(conv_id) else {
        return json!({});
    };

    let (effective, from_default) =
        match read_session_wire(&session_state_path(state_dir, &safe_key)) {
            Ok(Some(wire)) if wire.has_preference() => (Some(wire.into_session_state()), false),
            Ok(Some(_)) | Ok(None) => {
                let def = default_path
                    .and_then(|p| read_state_file(p).ok().flatten())
                    .filter(|s| s.enabled);
                let is_def = def.is_some();
                (def, is_def)
            }
            Err(_) => (None, false),
        };
    if let Some(kind) = classify_gemini_web_slash_cmd(last_input) {
        return inject_system_message(format_slash_context(
            &safe_key,
            effective.as_ref(),
            from_default,
            kind,
        ));
    }

    let Some(active) = effective.filter(|s| s.enabled) else {
        return json!({});
    };

    let source = if from_default {
        RelaySource::Default
    } else {
        RelaySource::Session
    };
    inject_system_message(format_relay_instruction(&safe_key, &active, source))
}

/// Process an Antigravity `PreInvocation` hook stdin JSON payload and return the stdout JSON.
///
/// Always returns `{}` when `relay_env` (`TEAMPROXY_GEMINI_RELAY`) opts out (`off`, `0`, or
/// `false`, ASCII case-insensitive). Otherwise looks for the sibling global default file
/// (`<state_dir>/../gemini-relay-default.json`) when a conversation has no per-conversation state
/// file, failing open (`{}`) on malformed input, non-initial invocations (`invocationNum != 0`),
/// subagent conversations, missing/blank inputs, or when relay mode is off.
pub fn handle_pre_invocation(
    state_dir: &Path,
    stdin_json: &str,
    relay_env: Option<&OsStr>,
) -> Value {
    let default_path = state_dir
        .parent()
        .map(|parent| parent.join(RELAY_DEFAULT_FILENAME));
    handle_pre_invocation_with_default(state_dir, default_path.as_deref(), stdin_json, relay_env)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn fake_exe(dir: &Path) -> PathBuf {
        dir.join("bin").join("teamproxy")
    }

    struct FakeAgyRunner {
        calls: Mutex<Vec<Vec<String>>>,
        validate_outcomes: Mutex<Vec<AgyCmdOutput>>,
        list_override: Mutex<Option<AgyCmdOutput>>,
        uninstall_override: Mutex<Option<AgyCmdOutput>>,
        installed: Mutex<bool>,
        enabled: Mutex<bool>,
    }

    impl FakeAgyRunner {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                validate_outcomes: Mutex::new(Vec::new()),
                list_override: Mutex::new(None),
                uninstall_override: Mutex::new(None),
                installed: Mutex::new(false),
                enabled: Mutex::new(false),
            }
        }

        fn with_validate_outcomes(outcomes: Vec<AgyCmdOutput>) -> Self {
            let r = Self::new();
            *r.validate_outcomes.lock().unwrap() = outcomes;
            r
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl AgyPluginRunner for FakeAgyRunner {
        fn run(&self, args: &[&str]) -> Result<AgyCmdOutput> {
            self.calls
                .lock()
                .unwrap()
                .push(args.iter().map(|s| (*s).to_string()).collect());
            let sub = args.get(1).copied().unwrap_or("");
            match sub {
                "validate" => {
                    let mut queue = self.validate_outcomes.lock().unwrap();
                    if !queue.is_empty() {
                        Ok(queue.remove(0))
                    } else {
                        Ok(AgyCmdOutput {
                            success: true,
                            stdout: r#"{"findings":[]}"#.to_string(),
                            stderr: String::new(),
                        })
                    }
                }
                "install" => {
                    *self.installed.lock().unwrap() = true;
                    Ok(AgyCmdOutput {
                        success: true,
                        stdout: "installed".to_string(),
                        stderr: String::new(),
                    })
                }
                "enable" => {
                    *self.enabled.lock().unwrap() = true;
                    Ok(AgyCmdOutput {
                        success: true,
                        stdout: "enabled".to_string(),
                        stderr: String::new(),
                    })
                }
                "uninstall" => {
                    if let Some(ov) = self.uninstall_override.lock().unwrap().clone() {
                        return Ok(ov);
                    }
                    *self.installed.lock().unwrap() = false;
                    *self.enabled.lock().unwrap() = false;
                    Ok(AgyCmdOutput {
                        success: true,
                        stdout: "uninstalled".to_string(),
                        stderr: String::new(),
                    })
                }
                "list" => {
                    if let Some(ov) = self.list_override.lock().unwrap().clone() {
                        return Ok(ov);
                    }
                    let inst = *self.installed.lock().unwrap();
                    let en = *self.enabled.lock().unwrap();
                    let body = if inst {
                        json!([{ "name": PLUGIN_NAME, "enabled": en }]).to_string()
                    } else {
                        "[]".to_string()
                    };
                    Ok(AgyCmdOutput {
                        success: true,
                        stdout: body,
                        stderr: String::new(),
                    })
                }
                _ => Ok(AgyCmdOutput {
                    success: false,
                    stdout: String::new(),
                    stderr: format!("unexpected subcommand: {sub}"),
                }),
            }
        }
    }

    #[test]
    fn normalize_conversation_key_keeps_safe_keys_and_hashes_unsafe_ones() {
        assert_eq!(normalize_conversation_key(""), None);
        assert_eq!(normalize_conversation_key("   \t\n "), None);
        assert_eq!(
            normalize_conversation_key("  ec33ebf9-0cba_4100  "),
            Some("ec33ebf9-0cba_4100".to_string())
        );
        // Keys that differ only in case stay two conversations, on any file system.
        let keys: std::collections::HashSet<String> = ["TaskA", "taska", "TASKA"]
            .iter()
            .map(|k| normalize_conversation_key(k).unwrap())
            .collect();
        assert_eq!(keys.len(), 3, "{keys:?}");
        assert!(keys.iter().all(|k| *k == k.to_ascii_lowercase()), "{keys:?}");

        let exact_80 = "a".repeat(80);
        assert_eq!(normalize_conversation_key(&exact_80), Some(exact_80));

        let over_80 = "a".repeat(81);
        for unsafe_key in [
            "../evil",
            "a/b",
            r"a\b",
            "has space",
            "dot.name",
            "line\nbreak",
            "한글대화",
            over_80.as_str(),
        ] {
            let norm = normalize_conversation_key(unsafe_key).unwrap();
            assert!(norm.starts_with("k_"), "{unsafe_key} -> {norm}");
            assert_eq!(norm.len(), 34, "{unsafe_key} -> {norm}");
            assert!(
                norm.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "{unsafe_key} -> {norm}"
            );
            // Idempotent: re-normalizing the hashed key yields the exact same key.
            assert_eq!(normalize_conversation_key(&norm), Some(norm));
        }
    }

    #[test]
    fn session_state_round_trip_is_private_atomic_and_rejects_broken_json_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = relay_state_dir(dir.path());

        assert_eq!(read_session_state(&state_dir, "missing").unwrap(), None);
        assert_eq!(read_session_state(&state_dir, "   ").unwrap(), None);
        assert!(write_session_state(&state_dir, "   ", &RelaySessionState::default()).is_err());

        let state = RelaySessionState {
            enabled: true,
            account: Some("work".to_string()),
            model: Some("gemini-3-pro".to_string()),
            effort: Some("high".to_string()),
            thread: None,
            updated_at_ms: 1_700_000_000_000,
        };
        let key = write_session_state(&state_dir, "conv_abc-1", &state).unwrap();
        assert_eq!(key, "conv_abc-1");

        let path = session_state_path(&state_dir, &key);
        assert_ne!(teamproxy_platform::file_is_private(&path), Some(false));
        assert!(
            !PathBuf::from(format!("{}.lock", path.display())).exists(),
            "lock must be released"
        );
        assert_eq!(read_session_state(&state_dir, "conv_abc-1").unwrap(), Some(state));

        // Broken JSON is reported as an error.
        let broken = session_state_path(&state_dir, "broken");
        std::fs::write(&broken, "{not json").unwrap();
        assert!(read_session_state(&state_dir, "broken").is_err());

        // Symlinked state folder and symlinked file are refused without following.
        let real_dir = dir.path().join("real_state");
        std::fs::create_dir_all(&real_dir).unwrap();
        let real_file = real_dir.join("target.json");
        std::fs::write(&real_file, r#"{"enabled":false}"#).unwrap();

        let links = dir.path().join("links");
        let linked_dir =
            teamproxy_platform::create_multicall_link(&real_dir, &links, "linked_dir").unwrap();
        let linked_file =
            teamproxy_platform::create_multicall_link(&real_file, &state_dir, "symkey.json")
                .unwrap();
        let is_link =
            |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());

        if is_link(&linked_dir) {
            let err = read_session_state(&linked_dir, "target").unwrap_err();
            assert!(err.to_string().contains("심볼릭 링크"), "{err}");
            let err = write_session_state(&linked_dir, "target", &RelaySessionState::default())
                .unwrap_err();
            assert!(err.to_string().contains("심볼릭 링크"), "{err}");
        }
        if is_link(&linked_file) {
            let err = read_session_state(&state_dir, "symkey").unwrap_err();
            assert!(err.to_string().contains("심볼릭 링크"), "{err}");
            let err = write_session_state(&state_dir, "symkey", &RelaySessionState::default())
                .unwrap_err();
            assert!(err.to_string().contains("심볼릭 링크"), "{err}");
        }
        assert_eq!(
            std::fs::read_to_string(&real_file).unwrap(),
            r#"{"enabled":false}"#
        );
    }

    #[test]
    fn materialize_plugin_writes_six_expected_files_without_mcp_config_or_foreign_names() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("my apps").join("teamproxy");
        let pdir = plugin_dir(dir.path());

        // Unsafe executable paths (quote / control char / non-teamproxy) are refused.
        assert!(hook_command_for(&dir.path().join("a\"b").join("teamproxy")).is_err());
        assert!(hook_command_for(&dir.path().join("a\nb").join("teamproxy")).is_err());
        assert!(hook_command_for(&dir.path().join("node")).is_err());

        materialize_plugin(&pdir, &exe).unwrap();

        // Must never generate mcp_config.json.
        assert!(!pdir.join("mcp_config.json").exists());

        let expected_files = [
            pdir.join("plugin.json"),
            pdir.join("hooks.json"),
            pdir.join("README.md"),
            pdir.join("agents").join("gemini-web.md"),
            pdir.join("skills").join("gemini-web").join("SKILL.md"),
            pdir.join("skills").join("gemini-web-off").join("SKILL.md"),
            pdir.join("skills").join("gemini-web-effort").join("SKILL.md"),
            pdir.join("skills").join("gemini-web-new").join("SKILL.md"),
        ];
        for file in &expected_files {
            assert!(file.is_file(), "missing {}", file.display());
            let body = std::fs::read_to_string(file).unwrap();
            assert!(
                !body.to_ascii_lowercase().contains("agx"),
                "foreign project reference leaked in {}",
                file.display()
            );
        }

        let manifest: Value =
            serde_json::from_str(&std::fs::read_to_string(pdir.join("plugin.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["name"], PLUGIN_NAME);
        assert_eq!(manifest["displayName"], "TeamProxy Gemini Web Relay");
        assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(manifest["author"]["name"], "TeamProxy");
        assert_eq!(
            manifest["suggestedPrompts"],
            json!(["/gemini-web", "/gemini-web-off", "/gemini-web-effort"])
        );
        assert!(
            manifest["description"]
                .as_str()
                .unwrap()
                .contains("/gemini-web-new"),
            "{}",
            manifest["description"]
        );

        let hooks: Value =
            serde_json::from_str(&std::fs::read_to_string(pdir.join("hooks.json")).unwrap())
                .unwrap();
        let hook_entry = &hooks[RELAY_HOOK_NAME];
        assert_eq!(hook_entry["enabled"], true);
        let pre = &hook_entry["PreInvocation"][0];
        assert_eq!(pre["type"], "command");
        assert_eq!(pre["timeout"], 5);
        let cmd = pre["command"].as_str().unwrap();
        assert_eq!(cmd, hook_command_for(&exe).unwrap());
        assert!(cmd.contains(exe.to_str().unwrap()));
        assert!(cmd.ends_with(" agy gemini-mcp relay-hook"));

        let agent = std::fs::read_to_string(pdir.join("agents").join("gemini-web.md")).unwrap();
        assert!(agent.starts_with("---\n"));
        assert!(agent.contains("name: gemini-web\n"));
        assert!(agent.contains("model: flash_lite\n"));
        assert!(agent.contains("mainAgent: false\n"));
        assert!(agent.contains("subagent: true\n"));
        assert!(agent.contains("inheritMcp: true\n"));
        assert!(agent.contains("gemini_task_start"));
        assert!(agent.contains("gemini_task_status"));
        assert!(agent.contains("needs_approval"));
        assert!(agent.contains("conversation_key"));
        assert!(agent.contains("images"));
        assert!(agent.contains("thread_reason"));

        let skill_on =
            std::fs::read_to_string(pdir.join("skills").join("gemini-web").join("SKILL.md"))
                .unwrap();
        assert!(skill_on.starts_with("---\n"));
        assert!(skill_on.contains("name: gemini-web\n"));
        assert!(skill_on.contains("description:"));
        assert!(skill_on.contains("agy gemini-mcp relay on"));
        assert!(skill_on.contains("항상 중계가 켜져 있으면 이미 중계 중"));

        let skill_off = std::fs::read_to_string(
            pdir.join("skills").join("gemini-web-off").join("SKILL.md"),
        )
        .unwrap();
        assert!(skill_off.starts_with("---\n"));
        assert!(skill_off.contains("name: gemini-web-off\n"));
        assert!(skill_off.contains("description:"));
        assert!(skill_off.contains("agy gemini-mcp relay off"));
        assert!(skill_off.contains("이 대화만 끈다(항상 중계가 켜져 있어도 이 대화는 Antigravity가 직접 답함)"));

        let skill_effort = std::fs::read_to_string(
            pdir.join("skills").join("gemini-web-effort").join("SKILL.md"),
        )
        .unwrap();
        assert!(skill_effort.starts_with("---\n"));
        assert!(skill_effort.contains("name: gemini-web-effort\n"));
        assert!(skill_effort.contains("agy gemini-mcp relay effort"));

        let skill_new = std::fs::read_to_string(
            pdir.join("skills").join("gemini-web-new").join("SKILL.md"),
        )
        .unwrap();
        assert!(skill_new.starts_with("---\n"));
        assert!(skill_new.contains("name: gemini-web-new\n"));
        assert!(skill_new.contains("agy gemini-mcp relay new"));
    }

    #[test]
    fn plugin_markdown_frontmatter_keeps_valid_yaml_indentation() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_exe(dir.path());
        let pdir = plugin_dir(dir.path());
        let sample_models = vec![
            AccountModelSummary {
                id: "1d44b34bcaa1c04d".into(),
                title: "자동 모드".into(),
                english_title: Some("Auto".into()),
                mode_category: Some("MODE_CATEGORY_FLASH_LITE".into()),
            },
            AccountModelSummary {
                id: "95a4c0abcba24364".into(),
                title: "카본".into(),
                english_title: Some("Carbon".into()),
                mode_category: Some("MODE_CATEGORY_ULTRA".into()),
            },
        ];
        materialize_plugin_with_models(&pdir, &exe, &sample_models).unwrap();

        for rel in [
            "agents/gemini-web.md",
            "skills/gemini-web/SKILL.md",
            "skills/gemini-web-off/SKILL.md",
            "skills/gemini-web-effort/SKILL.md",
            "skills/gemini-web-new/SKILL.md",
            "skills/gemini-web-auto/SKILL.md",
            "skills/gemini-web-carbon/SKILL.md",
        ] {
            let text = std::fs::read_to_string(pdir.join(rel)).unwrap();
            let rest = text
                .strip_prefix("---\n")
                .unwrap_or_else(|| panic!("{rel}: missing opening ---"));
            let (fm, _) = rest
                .split_once("\n---\n")
                .unwrap_or_else(|| panic!("{rel}: missing closing ---"));
            let mut in_folded = false;
            let mut saw_folded_body = false;
            for (idx, line) in fm.lines().enumerate() {
                if in_folded {
                    if line.starts_with("  ") {
                        saw_folded_body = true;
                        continue;
                    }
                    assert!(
                        saw_folded_body,
                        "{rel} frontmatter line {}: folded scalar body lost indentation: {line:?}",
                        idx + 2
                    );
                    in_folded = false;
                }
                assert!(
                    line.contains(':'),
                    "{rel} frontmatter line {}: expected YAML key:value, got {line:?}",
                    idx + 2
                );
                if line.trim_end().ends_with(">-") {
                    in_folded = true;
                    saw_folded_body = false;
                }
            }
            if in_folded {
                assert!(
                    saw_folded_body,
                    "{rel}: folded scalar ended without indented body"
                );
            }
        }
    }

    #[test]
    fn install_validates_installs_enables_and_falls_back_from_flash_lite_to_flash() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_exe(dir.path());
        let pdir = plugin_dir(dir.path());
        let pdir_str = pdir.to_str().unwrap().to_string();

        // Happy path: validate -> install -> enable -> list
        let runner = FakeAgyRunner::new();
        let st = install_with(dir.path(), &exe, &runner).unwrap();
        assert!(st.agy_available);
        assert!(st.staged);
        assert!(st.installed);
        assert!(st.enabled);
        let calls = runner.calls();
        let actual: Vec<Vec<&str>> = calls
            .iter()
            .map(|row| row.iter().map(String::as_str).collect())
            .collect();
        let expected: &[&[&str]] = &[
            &["plugin", "validate", "--strict", "--json", pdir_str.as_str()],
            &["plugin", "install", pdir_str.as_str()],
            &["plugin", "enable", PLUGIN_NAME],
            &["plugin", "list", "--json"],
        ];
        assert_eq!(actual, expected);

        // Fallback path: flash_lite rejected -> regenerate with flash -> re-validate -> install -> enable
        let fallback_runner = FakeAgyRunner::with_validate_outcomes(vec![
            AgyCmdOutput {
                success: false,
                stdout: r#"{"findings":[{"severity":"warning","message":"unknown model flash_lite"}]}"#
                    .to_string(),
                stderr: String::new(),
            },
            AgyCmdOutput {
                success: true,
                stdout: r#"{"findings":[]}"#.to_string(),
                stderr: String::new(),
            },
        ]);
        let st2 = install_with(dir.path(), &exe, &fallback_runner).unwrap();
        assert!(st2.installed && st2.enabled);
        let agent = std::fs::read_to_string(pdir.join("agents").join("gemini-web.md")).unwrap();
        assert!(agent.contains("model: flash\n"));
        assert!(!agent.contains("model: flash_lite\n"));
        let fcalls = fallback_runner.calls();
        assert_eq!(fcalls[0][1], "validate");
        assert_eq!(fcalls[1][1], "validate");
        assert_eq!(fcalls[2][1], "install");
        assert_eq!(fcalls[3][1], "enable");

        // Validation failure unrelated to model aborts before calling install.
        let failing_runner = FakeAgyRunner::with_validate_outcomes(vec![AgyCmdOutput {
            success: false,
            stdout: String::new(),
            stderr: "hooks.json parse error".to_string(),
        }]);
        let err = install_with(dir.path(), &exe, &failing_runner).unwrap_err();
        assert!(err.to_string().contains("검증에 실패"), "{err}");
        let fail_calls = failing_runner.calls();
        assert_eq!(fail_calls.len(), 1);
        assert_eq!(fail_calls[0][1], "validate");
    }

    #[test]
    fn uninstall_removes_only_our_plugin_and_staging_dir_and_status_is_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_exe(dir.path());
        let pdir = plugin_dir(dir.path());

        // status_with on an empty config dir must perform zero writes.
        let unavailable = status_with(dir.path(), false, None);
        assert!(!unavailable.agy_available);
        assert!(!unavailable.staged);
        assert!(!unavailable.installed);
        assert!(!unavailable.enabled);

        let empty_runner = FakeAgyRunner::new();
        let before = status_with(dir.path(), true, Some(&empty_runner));
        assert!(!before.staged);
        assert!(!before.installed);
        assert!(!before.enabled);
        assert!(!dir.path().join("teamproxy").exists());

        // status_with parses array-of-strings, object-with-plugins, and disabled entries.
        for (raw, want_installed, want_enabled) in [
            (r#"["teamproxy-gemini-relay"]"#, true, true),
            (
                r#"{"plugins":[{"id":"teamproxy-gemini-relay","disabled":true}]}"#,
                true,
                false,
            ),
            (
                r#"{"plugins":[{"name":"other-plugin","enabled":true}]}"#,
                false,
                false,
            ),
        ] {
            *empty_runner.list_override.lock().unwrap() = Some(AgyCmdOutput {
                success: true,
                stdout: raw.to_string(),
                stderr: String::new(),
            });
            let st = status_with(dir.path(), true, Some(&empty_runner));
            assert_eq!(st.installed, want_installed, "{raw}");
            assert_eq!(st.enabled, want_enabled, "{raw}");
        }
        assert!(!dir.path().join("teamproxy").exists(), "status must stay read-only");

        // Install, put an unrelated sibling plugin folder next to ours, then uninstall.
        let runner = FakeAgyRunner::new();
        install_with(dir.path(), &exe, &runner).unwrap();
        let sibling = pdir.parent().unwrap().join("other-plugin");
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("plugin.json"), r#"{"name":"other-plugin"}"#).unwrap();

        let after = uninstall_with(dir.path(), &runner).unwrap();
        assert!(!after.staged);
        assert!(!after.installed);
        assert!(!after.enabled);
        assert!(!pdir.exists(), "our staging folder should be removed");
        assert!(sibling.join("plugin.json").is_file(), "other plugins stay untouched");
        assert!(runner.calls().iter().any(|c| {
            c.iter()
                .map(String::as_str)
                .eq(["plugin", "uninstall", PLUGIN_NAME])
        }));

        // Symlinked plugin staging dir is refused by materialize_plugin and never deleted on uninstall.
        let outside = dir.path().join("outside_real");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep.txt"), "keep").unwrap();
        let link_pdir = teamproxy_platform::create_multicall_link(
            &outside,
            pdir.parent().unwrap(),
            PLUGIN_NAME,
        )
        .unwrap();
        if std::fs::symlink_metadata(&link_pdir).is_ok_and(|m| m.file_type().is_symlink()) {
            let err = materialize_plugin(&pdir, &exe).unwrap_err();
            assert!(err.to_string().contains("심볼릭 링크"), "{err}");
            uninstall_with(dir.path(), &runner).unwrap();
            assert!(outside.join("keep.txt").is_file(), "symlink target must stay intact");
        }

        // Already-uninstalled response from agy is treated idempotently.
        *runner.uninstall_override.lock().unwrap() = Some(AgyCmdOutput {
            success: false,
            stdout: String::new(),
            stderr: "plugin teamproxy-gemini-relay is not installed".to_string(),
        });
        let again = uninstall_with(dir.path(), &runner).unwrap();
        assert!(!again.installed && !again.staged);
    }

    #[test]
    fn handle_pre_invocation_guards_and_injects_context_or_relay_instructions() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = relay_state_dir(dir.path());

        // Broken / empty / non-object JSON -> fail-open {}.
        for bad in ["", "   ", "{bad", "[1,2]", "42"] {
            assert_eq!(handle_pre_invocation(&state_dir, bad, None), json!({}), "{bad}");
        }

        // No state file -> {}.
        let base_payload = json!({
            "conversationId": "conv-1",
            "invocationNum": 0,
            "lastUserInput": "안녕"
        })
        .to_string();
        assert_eq!(handle_pre_invocation(&state_dir, &base_payload, None), json!({}));

        // Disabled state -> {}.
        write_session_state(
            &state_dir,
            "conv-1",
            &RelaySessionState {
                enabled: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(handle_pre_invocation(&state_dir, &base_payload, None), json!({}));

        // Enable state with explicit options.
        write_session_state(
            &state_dir,
            "conv-1",
            &RelaySessionState {
                enabled: true,
                account: Some("main".to_string()),
                model: Some("gemini-3-pro".to_string()),
                effort: Some("high".to_string()),
                thread: None,
                updated_at_ms: 100,
            },
        )
        .unwrap();

        // invocationNum != 0 or non-integer -> {}.
        for bad_inv in [json!(1), json!(-1), json!("0"), json!(null), json!(0.5)] {
            let p = json!({
                "conversationId": "conv-1",
                "invocationNum": bad_inv,
                "lastUserInput": "안녕"
            })
            .to_string();
            assert_eq!(handle_pre_invocation(&state_dir, &p, None), json!({}), "{bad_inv}");
        }

        // Subagent payloads (parentConversationId present or rootConversationId != conversationId) -> {}.
        let with_parent = json!({
            "conversationId": "conv-1",
            "parentConversationId": "parent-0",
            "invocationNum": 0,
            "lastUserInput": "안녕"
        })
        .to_string();
        assert_eq!(handle_pre_invocation(&state_dir, &with_parent, None), json!({}));

        let mismatched_root = json!({
            "conversationId": "conv-1",
            "rootConversationId": "root-other",
            "invocationNum": 0,
            "lastUserInput": "안녕"
        })
        .to_string();
        assert_eq!(
            handle_pre_invocation(&state_dir, &mismatched_root, None),
            json!({})
        );

        // Normal user turn when enabled -> relay instruction injected.
        let out = handle_pre_invocation(&state_dir, &base_payload, None);
        let msg = out["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("injected systemMessage");
        assert!(msg.contains(
            "[TeamProxy Gemini 중계 켜짐 | conversation_key=conv-1 | account=main | model=gemini-3-pro | effort=high]"
        ));
        assert!(msg.contains("invoke_subagent"));
        assert!(msg.contains("gemini-web"));
        assert!(msg.contains("needs_approval"));

        // Slash command /gemini-web-off while enabled -> context only, no forced relay!
        let off_payload = json!({
            "conversationId": "conv-1",
            "rootConversationId": "conv-1",
            "invocationNum": 0,
            "lastUserInput": "/gemini-web-off"
        })
        .to_string();
        let off_out = handle_pre_invocation(&state_dir, &off_payload, None);
        let off_msg = off_out["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("context systemMessage");
        assert_eq!(
            off_msg,
            "[TeamProxy Gemini 중계 문맥 | conversation_key=conv-1 | enabled=true | account=main | model=gemini-3-pro | effort=high]"
        );
        assert!(!off_msg.contains("직접 답변하지 말고"));

        // Slash command /gemini-web while no state exists -> context with enabled=false & auto.
        let on_payload = json!({
            "conversationId": "fresh-chat",
            "invocationNum": 0,
            "lastUserInput": "/gemini-web 오늘 날씨 알려줘"
        })
        .to_string();
        let on_out = handle_pre_invocation(&state_dir, &on_payload, None);
        let on_msg = on_out["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("context systemMessage");
        assert_eq!(
            on_msg,
            "[TeamProxy Gemini 중계 문맥 | conversation_key=fresh-chat | enabled=false | account=auto | model=auto | effort=auto]"
        );
    }

    #[test]
    fn find_agy_bin_override_never_falls_back_to_path() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("fake-agy");
        std::fs::write(&existing, "bin").unwrap();
        let missing = dir.path().join("missing-agy");
        let subdir = dir.path().join("agy-dir");
        std::fs::create_dir_all(&subdir).unwrap();

        // Missing or directory override returns None and never invokes the PATH fallback.
        assert_eq!(
            find_agy_bin_with(Some(missing.into_os_string()), || {
                panic!("missing TEAMAGY_AGY_BIN must never fall back to PATH")
            }),
            None
        );
        assert_eq!(
            find_agy_bin_with(Some(subdir.into_os_string()), || {
                panic!("directory TEAMAGY_AGY_BIN must never fall back to PATH")
            }),
            None
        );
        assert_eq!(
            find_agy_bin_with(Some(existing.clone().into_os_string()), || {
                panic!("existing TEAMAGY_AGY_BIN must not invoke fallback")
            }),
            Some(existing.clone())
        );

        // Unset or blank override uses the fallback.
        assert_eq!(
            find_agy_bin_with(None, || Some(existing.clone())),
            Some(existing.clone())
        );
        assert_eq!(
            find_agy_bin_with(Some(std::ffi::OsString::from("   ")), || Some(existing.clone())),
            Some(existing)
        );
    }

    #[test]
    fn relay_errors_never_leak_local_paths() {
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();
        let state_dir = relay_state_dir(dir.path());
        std::fs::create_dir_all(&state_dir).unwrap();

        // Broken JSON error omits the local path.
        let broken = session_state_path(&state_dir, "broken");
        std::fs::write(&broken, "{not json").unwrap();
        let berr = read_session_state(&state_dir, "broken").unwrap_err().to_string();
        assert!(!berr.contains(&dir_str), "broken JSON leaked path: {berr}");

        // State directory creation failure (blocked by a regular file) omits the local path.
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, "x").unwrap();
        let werr = write_session_state(&blocker, "conv", &RelaySessionState::default())
            .unwrap_err()
            .to_string();
        assert!(!werr.contains(&dir_str), "write_session_state leaked path: {werr}");

        // Plugin file write failure (a directory sits at plugin.json) omits the local path.
        let exe = fake_exe(dir.path());
        let pdir = plugin_dir(dir.path());
        std::fs::create_dir_all(pdir.join("plugin.json")).unwrap();
        let perr = materialize_plugin(&pdir, &exe).unwrap_err().to_string();
        assert!(!perr.contains(&dir_str), "materialize_plugin leaked path: {perr}");

        // SystemAgyRunner spawn failure omits both the binary path and path arguments.
        let missing_bin = dir.path().join("missing-agy-cli");
        let rerr = SystemAgyRunner::new(missing_bin)
            .run(&["plugin", "install", &dir_str])
            .unwrap_err()
            .to_string();
        assert!(!rerr.contains(&dir_str), "SystemAgyRunner leaked path: {rerr}");
        assert!(!rerr.contains("missing-agy-cli"), "SystemAgyRunner leaked binary name: {rerr}");

        // Symlink errors omit paths, while a symlinked top-level config dir (~/.config) is allowed.
        let real_cfg = dir.path().join("real-cfg");
        std::fs::create_dir_all(&real_cfg).unwrap();
        let sym_cfg =
            teamproxy_platform::create_multicall_link(&real_cfg, dir.path(), "sym-cfg").unwrap();
        let is_link =
            |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
        if is_link(&sym_cfg) {
            let sym_state_dir = relay_state_dir(&sym_cfg);
            assert_eq!(read_session_state(&sym_state_dir, "c1").unwrap(), None);
            write_session_state(
                &sym_state_dir,
                "c1",
                &RelaySessionState {
                    enabled: true,
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(read_session_state(&sym_state_dir, "c1").unwrap().unwrap().enabled);

            let runner = FakeAgyRunner::new();
            let st = install_with(&sym_cfg, &exe, &runner).unwrap();
            assert!(st.installed && st.enabled && st.staged);

            // Direct symlink at gemini-relay is still refused without leaking paths.
            let linked_state = teamproxy_platform::create_multicall_link(
                &real_cfg,
                dir.path(),
                "linked-relay-state",
            )
            .unwrap();
            if is_link(&linked_state) {
                let serr = read_session_state(&linked_state, "c1").unwrap_err().to_string();
                assert!(serr.contains("심볼릭 링크"), "{serr}");
                assert!(!serr.contains(&dir_str), "symlink error leaked path: {serr}");
            }
        }
    }

    #[test]
    fn default_state_is_private_outside_session_dir_refuses_symlinks_and_never_collides() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path();
        let dir_str = cfg.to_string_lossy().to_string();
        let state_dir = relay_state_dir(cfg);
        let default_path = relay_default_path(cfg);

        // Missing file reads as None / disabled and creates nothing.
        assert_eq!(read_default_state(cfg).unwrap(), None);
        assert!(!read_default_state_or_off(cfg).enabled);
        assert!(!default_path.exists());
        assert!(!cfg.join("teamproxy").exists());

        // Path lives under <config>/teamproxy/gemini-relay-default.json, outside gemini-relay/.
        assert_eq!(default_path.parent().unwrap(), cfg.join("teamproxy"));
        assert_ne!(default_path.parent().unwrap(), state_dir.as_path());

        let def_state = RelaySessionState {
            enabled: true,
            account: Some("Profile A".to_string()),
            model: Some("gemini-3-pro".to_string()),
            effort: Some("high".to_string()),
            thread: None,
            updated_at_ms: 1_700_000_000_123,
        };
        write_default_state(cfg, &def_state).unwrap();
        assert_ne!(teamproxy_platform::file_is_private(&default_path), Some(false));
        assert!(
            !PathBuf::from(format!("{}.lock", default_path.display())).exists(),
            "lock must be released"
        );
        assert_eq!(read_default_state(cfg).unwrap(), Some(def_state.clone()));
        assert_eq!(read_default_state_or_off(cfg), def_state);

        // Conversation keys named `gemini-relay-default` live under `gemini-relay/` and never
        // collide with the global default file.
        for tricky_key in ["gemini-relay-default", "GEMINI-RELAY-DEFAULT", "../gemini-relay-default"] {
            let safe = write_session_state(
                &state_dir,
                tricky_key,
                &RelaySessionState {
                    enabled: false,
                    ..Default::default()
                },
            )
            .unwrap();
            let sess_path = session_state_path(&state_dir, &safe);
            assert_ne!(sess_path, default_path);
            assert_eq!(read_default_state(cfg).unwrap(), Some(def_state.clone()));
            assert!(!read_session_state(&state_dir, tricky_key).unwrap().unwrap().enabled);
        }

        // Conversation `gemini-relay-default` stays OFF while an unrelated conversation uses default ON.
        let tricky_payload = json!({
            "conversationId": "gemini-relay-default",
            "invocationNum": 0,
            "lastUserInput": "안녕"
        })
        .to_string();
        assert_eq!(handle_pre_invocation(&state_dir, &tricky_payload, None), json!({}));

        let fresh_payload = json!({
            "conversationId": "other-chat",
            "invocationNum": 0,
            "lastUserInput": "안녕"
        })
        .to_string();
        let fresh_out = handle_pre_invocation(&state_dir, &fresh_payload, None);
        let fresh_msg = fresh_out["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("default relay injection");
        assert!(fresh_msg.contains("source=default"), "{fresh_msg}");
        assert!(fresh_msg.contains("account=Profile A"), "{fresh_msg}");

        // Malformed JSON -> read_default_state errors without leaking paths; fail-open helper is OFF.
        std::fs::write(&default_path, "{broken json").unwrap();
        let berr = read_default_state(cfg).unwrap_err().to_string();
        assert!(berr.contains("JSON"), "{berr}");
        assert!(!berr.contains(&dir_str), "broken default JSON leaked path: {berr}");
        assert!(!read_default_state_or_off(cfg).enabled);

        // Symlinked default file and symlinked `teamproxy` folder are refused without leaking paths,
        // while a symlinked top-level config dir (~/.config) is still allowed.
        let real_target = cfg.join("outside-default.json");
        std::fs::write(&real_target, r#"{"enabled":true}"#).unwrap();
        let sym_cfg_root = cfg.join("sym-file-test");
        std::fs::create_dir_all(sym_cfg_root.join("teamproxy")).unwrap();
        let linked_default = teamproxy_platform::create_multicall_link(
            &real_target,
            &sym_cfg_root.join("teamproxy"),
            RELAY_DEFAULT_FILENAME,
        )
        .unwrap();
        let is_link =
            |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
        if is_link(&linked_default) {
            let err = read_default_state(&sym_cfg_root).unwrap_err().to_string();
            assert!(err.contains("심볼릭 링크"), "{err}");
            assert!(!err.contains(&dir_str), "{err}");
            let err = write_default_state(&sym_cfg_root, &RelaySessionState::default())
                .unwrap_err()
                .to_string();
            assert!(err.contains("심볼릭 링크"), "{err}");
            assert!(!err.contains(&dir_str), "{err}");
            assert!(!read_default_state_or_off(&sym_cfg_root).enabled);
            assert_eq!(std::fs::read_to_string(&real_target).unwrap(), r#"{"enabled":true}"#);
        }

        let real_tp = cfg.join("real-tp-dir");
        std::fs::create_dir_all(&real_tp).unwrap();
        let sym_parent_cfg = cfg.join("sym-parent-test");
        std::fs::create_dir_all(&sym_parent_cfg).unwrap();
        let linked_tp =
            teamproxy_platform::create_multicall_link(&real_tp, &sym_parent_cfg, "teamproxy")
                .unwrap();
        if is_link(&linked_tp) {
            let err = read_default_state(&sym_parent_cfg).unwrap_err().to_string();
            assert!(err.contains("심볼릭 링크"), "{err}");
            let err = write_default_state(&sym_parent_cfg, &RelaySessionState::default())
                .unwrap_err()
                .to_string();
            assert!(err.contains("심볼릭 링크"), "{err}");
        }

        let real_top = cfg.join("real-top-cfg");
        std::fs::create_dir_all(&real_top).unwrap();
        let sym_top =
            teamproxy_platform::create_multicall_link(&real_top, cfg, "sym-top-cfg").unwrap();
        if is_link(&sym_top) {
            write_default_state(&sym_top, &def_state).unwrap();
            assert_eq!(read_default_state(&sym_top).unwrap(), Some(def_state));
        }
    }

    #[test]
    fn handle_pre_invocation_full_priority_matrix_with_global_default() {
        #[derive(Clone, Copy)]
        enum SessionCase {
            On,
            Off,
            Missing,
        }
        #[derive(Clone, Copy)]
        enum DefaultCase {
            On,
            Off,
            Missing,
            Broken,
        }

        let session_on = RelaySessionState {
            enabled: true,
            account: Some("sess-acc".to_string()),
            model: Some("sess-model".to_string()),
            effort: Some("high".to_string()),
            thread: None,
            updated_at_ms: 200,
        };
        let default_on = RelaySessionState {
            enabled: true,
            account: Some("def-acc".to_string()),
            model: Some("def-model".to_string()),
            effort: Some("deep".to_string()),
            thread: None,
            updated_at_ms: 100,
        };

        for sess in [SessionCase::On, SessionCase::Off, SessionCase::Missing] {
            for def in [
                DefaultCase::On,
                DefaultCase::Off,
                DefaultCase::Missing,
                DefaultCase::Broken,
            ] {
                let dir = tempfile::tempdir().unwrap();
                let cfg = dir.path();
                let state_dir = relay_state_dir(cfg);
                let default_path = relay_default_path(cfg);

                match sess {
                    SessionCase::On => {
                        write_session_state(&state_dir, "conv-m", &session_on).unwrap();
                    }
                    SessionCase::Off => {
                        write_session_state(
                            &state_dir,
                            "conv-m",
                            &RelaySessionState {
                                enabled: false,
                                ..Default::default()
                            },
                        )
                        .unwrap();
                    }
                    SessionCase::Missing => {}
                }

                match def {
                    DefaultCase::On => write_default_state(cfg, &default_on).unwrap(),
                    DefaultCase::Off => write_default_state(
                        cfg,
                        &RelaySessionState {
                            enabled: false,
                            account: Some("def-acc".to_string()),
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                    DefaultCase::Missing => {}
                    DefaultCase::Broken => {
                        std::fs::create_dir_all(default_path.parent().unwrap()).unwrap();
                        std::fs::write(&default_path, "{not json").unwrap();
                    }
                }

                let turn = json!({
                    "conversationId": "conv-m",
                    "rootConversationId": "conv-m",
                    "invocationNum": 0,
                    "lastUserInput": "질문"
                })
                .to_string();
                let out = handle_pre_invocation(&state_dir, &turn, None);

                match (sess, def) {
                    (SessionCase::On, _) => {
                        let msg = out["injectSteps"][0]["systemMessage"]["systemMessage"]
                            .as_str()
                            .expect("session ON must inject");
                        assert!(
                            msg.contains("[TeamProxy Gemini 중계 켜짐 | conversation_key=conv-m | account=sess-acc | model=sess-model | effort=high]"),
                            "{msg}"
                        );
                        assert!(!msg.contains("source=default"), "{msg}");
                    }
                    (SessionCase::Off, _) => {
                        assert_eq!(out, json!({}), "explicit session OFF must win over default");
                    }
                    (SessionCase::Missing, DefaultCase::On) => {
                        let msg = out["injectSteps"][0]["systemMessage"]["systemMessage"]
                            .as_str()
                            .expect("global default ON must inject");
                        assert!(
                            msg.contains("[TeamProxy Gemini 중계 켜짐 | conversation_key=conv-m | account=def-acc | model=def-model | effort=deep | source=default]"),
                            "{msg}"
                        );
                        assert!(msg.contains("invoke_subagent"), "{msg}");
                        assert!(msg.contains(RELAY_AGENT_NAME), "{msg}");
                    }
                    (SessionCase::Missing, DefaultCase::Off | DefaultCase::Missing | DefaultCase::Broken) => {
                        assert_eq!(out, json!({}));
                    }
                }
            }
        }

        // Guards (invocationNum != 0, parentConversationId, mismatched rootConversationId)
        // must still return `{}` even when the global default is ON.
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path();
        let state_dir = relay_state_dir(cfg);
        write_default_state(cfg, &default_on).unwrap();

        for guarded in [
            json!({"conversationId": "conv-g", "invocationNum": 1, "lastUserInput": "질문"}),
            json!({"conversationId": "conv-g", "invocationNum": -1, "lastUserInput": "질문"}),
            json!({"conversationId": "conv-g", "parentConversationId": "parent-1", "invocationNum": 0, "lastUserInput": "질문"}),
            json!({"conversationId": "conv-g", "rootConversationId": "other-root", "invocationNum": 0, "lastUserInput": "질문"}),
        ] {
            assert_eq!(
                handle_pre_invocation(&state_dir, &guarded.to_string(), None),
                json!({}),
                "{guarded}"
            );
        }

        // Slash commands while default is ON and conversation has no file -> context with
        // source=default (no forced relay instruction, so `/gemini-web-off` can run).
        for slash in ["/gemini-web", "/gemini-web-off"] {
            let p = json!({
                "conversationId": "conv-slash",
                "invocationNum": 0,
                "lastUserInput": slash
            })
            .to_string();
            let out = handle_pre_invocation(&state_dir, &p, None);
            let msg = out["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .expect("slash context");
            assert_eq!(
                msg,
                "[TeamProxy Gemini 중계 문맥 | conversation_key=conv-slash | enabled=true | account=def-acc | model=def-model | effort=deep | source=default]"
            );
            assert!(!msg.contains("직접 답변하지 말고"), "{msg}");
        }

        // Broken per-conversation file fails open even when global default is ON.
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(session_state_path(&state_dir, "conv-broken"), "{bad").unwrap();
        let broken_turn = json!({
            "conversationId": "conv-broken",
            "invocationNum": 0,
            "lastUserInput": "질문"
        })
        .to_string();
        assert_eq!(handle_pre_invocation(&state_dir, &broken_turn, None), json!({}));
    }

    #[test]
    fn handle_pre_invocation_respects_relay_env_opt_out() {
        for off in ["off", "OFF", "Off", " off ", "0", " 0 ", "false", "FALSE", "False", " false "] {
            assert!(relay_disabled_by_env(Some(OsStr::new(off))), "{off:?}");
        }
        assert!(!relay_disabled_by_env(None));
        for active in ["", "   ", "on", "ON", "1", "true", "no", "00", "off1"] {
            assert!(!relay_disabled_by_env(Some(OsStr::new(active))), "{active:?}");
        }

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path();
        let state_dir = relay_state_dir(cfg);

        // Both global always-relay default ON and per-conversation state ON.
        write_default_state(
            cfg,
            &RelaySessionState {
                enabled: true,
                account: Some("def-acc".to_string()),
                model: Some("def-model".to_string()),
                effort: Some("high".to_string()),
                thread: None,
                updated_at_ms: 100,
            },
        )
        .unwrap();
        write_session_state(
            &state_dir,
            "conv-both",
            &RelaySessionState {
                enabled: true,
                account: Some("sess-acc".to_string()),
                model: Some("sess-model".to_string()),
                effort: Some("deep".to_string()),
                thread: None,
                updated_at_ms: 200,
            },
        )
        .unwrap();

        let both_turn = json!({
            "conversationId": "conv-both",
            "rootConversationId": "conv-both",
            "invocationNum": 0,
            "lastUserInput": "질문"
        })
        .to_string();
        let default_only_turn = json!({
            "conversationId": "conv-default",
            "rootConversationId": "conv-default",
            "invocationNum": 0,
            "lastUserInput": "질문"
        })
        .to_string();
        let slash_on = json!({
            "conversationId": "conv-both",
            "invocationNum": 0,
            "lastUserInput": "/gemini-web"
        })
        .to_string();
        let slash_off = json!({
            "conversationId": "conv-both",
            "invocationNum": 0,
            "lastUserInput": "/gemini-web-off"
        })
        .to_string();

        // Any opt-out value returns `{}` regardless of session ON, default ON, or slash commands.
        for off in ["off", "OFF", "0", "false", "FALSE", " off "] {
            let env_val = Some(OsStr::new(off));
            for payload in [&both_turn, &default_only_turn, &slash_on, &slash_off] {
                assert_eq!(
                    handle_pre_invocation(&state_dir, payload, env_val),
                    json!({}),
                    "env={off:?} payload={payload}"
                );
            }
        }

        // `on`, blank, unset, or other values keep normal relay behavior unchanged.
        for keep in [None, Some(""), Some("   "), Some("on"), Some("1"), Some("true")] {
            let env_val = keep.map(OsStr::new);

            let out_both = handle_pre_invocation(&state_dir, &both_turn, env_val);
            let msg_both = out_both["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .unwrap_or_else(|| panic!("env={keep:?} must inject for session ON: {out_both}"));
            assert!(msg_both.contains("account=sess-acc"), "{keep:?}: {msg_both}");
            assert!(!msg_both.contains("source=default"), "{keep:?}: {msg_both}");

            let out_def = handle_pre_invocation(&state_dir, &default_only_turn, env_val);
            let msg_def = out_def["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .unwrap_or_else(|| panic!("env={keep:?} must inject for default ON: {out_def}"));
            assert!(msg_def.contains("account=def-acc"), "{keep:?}: {msg_def}");
            assert!(msg_def.contains("source=default"), "{keep:?}: {msg_def}");

            let out_slash = handle_pre_invocation(&state_dir, &slash_off, env_val);
            let msg_slash = out_slash["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .unwrap_or_else(|| panic!("env={keep:?} must inject slash context: {out_slash}"));
            assert!(
                msg_slash.contains("[TeamProxy Gemini 중계 문맥 | conversation_key=conv-both"),
                "{keep:?}: {msg_slash}"
            );
        }
    }

    fn model_summary(
        id: &str,
        title: &str,
        english_title: Option<&str>,
        mode_category: Option<&str>,
    ) -> AccountModelSummary {
        AccountModelSummary {
            id: id.to_string(),
            title: title.to_string(),
            english_title: english_title.map(str::to_string),
            mode_category: mode_category.map(str::to_string),
        }
    }

    #[test]
    fn model_shortcuts_derive_names_from_english_tier_fallback_and_disambiguate_collisions() {
        // 1) Real-world observed shape: localized Korean titles + English titles + generation numbers.
        let observed = vec![
            model_summary("1d44b34bcaa1c04d", "자동 모드", Some("Auto"), Some("MODE_CATEGORY_FLASH_LITE")),
            model_summary("56fdd199312815e2", "4 Hydrogen", Some("4 Hydrogen"), Some("MODE_CATEGORY_FAST")),
            model_summary("797f3d0293f288ad", "Neon", Some("Neon"), Some("MODE_CATEGORY_PRO")),
            model_summary("95a4c0abcba24364", "카본", Some("Carbon"), Some("MODE_CATEGORY_ULTRA")),
        ];
        let shortcuts = build_model_shortcuts(&observed);
        let cmds: Vec<&str> = shortcuts.iter().map(|s| s.command.as_str()).collect();
        assert_eq!(
            cmds,
            [
                "/gemini-web-auto",
                "/gemini-web-hydrogen",
                "/gemini-web-neon",
                "/gemini-web-carbon",
            ]
        );
        assert_eq!(shortcuts[3].model_id, "95a4c0abcba24364");
        assert_eq!(shortcuts[3].display_title, "카본");
        assert_eq!(shortcuts[3].tier_label.as_deref(), Some("Ultra"));

        // Leading brand + generation number and trailing `mode` are stripped mechanically.
        assert_eq!(english_name_to_slug("Gemini 4 Hydrogen").as_deref(), Some("hydrogen"));
        assert_eq!(english_name_to_slug("2.5 Pro").as_deref(), Some("pro"));
        assert_eq!(english_name_to_slug("Auto mode").as_deref(), Some("auto"));
        assert_eq!(english_name_to_slug("카본"), None);

        // 2) Missing English titles fall back to tier slugs (FAST->fast, PRO->pro, ULTRA->ultra, FLASH_LITE->auto).
        let no_english = vec![
            model_summary("id-1", "빠른 모델", None, Some("MODE_CATEGORY_FAST")),
            model_summary("id-2", "프로 모델", None, Some("MODE_CATEGORY_PRO")),
            model_summary("id-3", "울트라 모델", None, Some("MODE_CATEGORY_ULTRA")),
            model_summary("id-4", "자동 모드", None, Some("MODE_CATEGORY_FLASH_LITE")),
        ];
        let fallback = build_model_shortcuts(&no_english);
        let fallback_cmds: Vec<&str> = fallback.iter().map(|s| s.command.as_str()).collect();
        assert_eq!(
            fallback_cmds,
            [
                "/gemini-web-fast",
                "/gemini-web-pro",
                "/gemini-web-ultra",
                "/gemini-web-auto",
            ]
        );

        // 3) Colliding base names append their tier slug to disambiguate; identical base + tier falls back to id.
        let colliding = vec![
            model_summary("id-aaa111", "Spark", Some("3 Spark"), Some("MODE_CATEGORY_FAST")),
            model_summary("id-bbb222", "Spark", Some("4 Spark"), Some("MODE_CATEGORY_PRO")),
            model_summary("id-ccc333", "Nebula", Some("Nebula"), Some("MODE_CATEGORY_ULTRA")),
            model_summary("id-ddd444", "Nebula", Some("Nebula"), Some("MODE_CATEGORY_ULTRA")),
            // Reserved base names (`off`, `effort`) never collide with base commands.
            model_summary("id-eee555", "Effort", Some("Effort"), Some("MODE_CATEGORY_PRO")),
        ];
        let disamb = build_model_shortcuts(&colliding);
        let disamb_cmds: Vec<&str> = disamb.iter().map(|s| s.command.as_str()).collect();
        assert_eq!(disamb_cmds[0], "/gemini-web-spark-fast");
        assert_eq!(disamb_cmds[1], "/gemini-web-spark-pro");
        assert_ne!(disamb_cmds[2], disamb_cmds[3]);
        assert!(disamb_cmds[2].starts_with("/gemini-web-nebula-ultra-"));
        assert!(disamb_cmds[3].starts_with("/gemini-web-nebula-ultra-"));
        assert_eq!(disamb_cmds[4], "/gemini-web-effort-pro");
        let unique: HashSet<&str> = disamb_cmds.iter().copied().collect();
        assert_eq!(unique.len(), disamb_cmds.len());

        // 4) Unsafe model ids outside `[A-Za-z0-9_-]` are dropped, and overly long / hostile
        //    display titles are sanitized and capped.
        let hostile = vec![
            model_summary("$(whoami)", "Evil", Some("Evil"), Some("MODE_CATEGORY_PRO")),
            model_summary("a`id`", "Tick", Some("Tick"), Some("MODE_CATEGORY_FAST")),
            model_summary("id;echo", "Semi", Some("Semi"), Some("MODE_CATEGORY_ULTRA")),
            model_summary("has space", "Space", Some("Space"), Some("MODE_CATEGORY_PRO")),
            model_summary("bad.dot:colon", "Punct", Some("Punct"), Some("MODE_CATEGORY_PRO")),
            model_summary(
                "safe-id_12",
                &format!("`\"$title {}", "가".repeat(120)),
                Some("Safe"),
                Some("MODE_CATEGORY_PRO"),
            ),
        ];
        let safe_only = build_model_shortcuts(&hostile);
        assert_eq!(safe_only.len(), 1);
        assert_eq!(safe_only[0].model_id, "safe-id_12");
        assert_eq!(safe_only[0].command, "/gemini-web-safe");
        assert!(safe_only[0].display_title.chars().count() <= 80);
        assert!(!safe_only[0].display_title.contains('$'));
        assert!(!safe_only[0].display_title.contains('`'));
        assert!(!safe_only[0].display_title.contains('"'));

        // 5) Missing English title detection for legacy registries.
        assert!(!has_models_missing_english_title(&observed));
        assert!(has_models_missing_english_title(&no_english));
    }

    #[test]
    fn shortcut_and_effort_arg_parsing_handles_aliases_and_rejects_invalid_values() {
        // Model shortcut args: optional effort (with aliases + `deep think`) + optional prompt.
        assert_eq!(
            parse_shortcut_command_args("").unwrap(),
            ShortcutCommandArgs {
                effort: None,
                prompt: None
            }
        );
        assert_eq!(
            parse_shortcut_command_args("deep").unwrap(),
            ShortcutCommandArgs {
                effort: Some(Effort::DeepThink),
                prompt: None
            }
        );
        assert_eq!(
            parse_shortcut_command_args("xhigh 이 코드 리뷰해 줘").unwrap(),
            ShortcutCommandArgs {
                effort: Some(Effort::DeepThink),
                prompt: Some("이 코드 리뷰해 줘".to_string())
            }
        );
        assert_eq!(
            parse_shortcut_command_args("max").unwrap().effort,
            Some(Effort::DeepThink)
        );
        assert_eq!(
            parse_shortcut_command_args("deep-think 질문").unwrap(),
            ShortcutCommandArgs {
                effort: Some(Effort::DeepThink),
                prompt: Some("질문".to_string())
            }
        );
        assert_eq!(
            parse_shortcut_command_args("Deep Think 질문").unwrap(),
            ShortcutCommandArgs {
                effort: Some(Effort::DeepThink),
                prompt: Some("질문".to_string())
            }
        );
        assert_eq!(
            parse_shortcut_command_args("extended 요약해 줘").unwrap(),
            ShortcutCommandArgs {
                effort: Some(Effort::Extended),
                prompt: Some("요약해 줘".to_string())
            }
        );
        assert_eq!(
            parse_shortcut_command_args("standard").unwrap().effort,
            Some(Effort::Standard)
        );
        assert_eq!(
            parse_shortcut_command_args("오늘 날씨 알려줘").unwrap(),
            ShortcutCommandArgs {
                effort: None,
                prompt: Some("오늘 날씨 알려줘".to_string())
            }
        );
        assert_eq!(
            parse_shortcut_command_args("--effort=high 분석해 줘").unwrap(),
            ShortcutCommandArgs {
                effort: Some(Effort::Extended),
                prompt: Some("분석해 줘".to_string())
            }
        );
        assert_eq!(
            parse_shortcut_command_args("--effort turbo").unwrap_err().kind(),
            "invalid_request"
        );
        assert_eq!(
            parse_shortcut_command_args("--effort=ultra").unwrap_err().kind(),
            "invalid_request"
        );
        assert_eq!(
            parse_shortcut_command_args("--effort").unwrap_err().kind(),
            "invalid_request"
        );

        // `/gemini-web-effort` requires a valid effort value and rejects blank/unknown values.
        assert_eq!(
            parse_effort_command_args("").unwrap_err().kind(),
            "invalid_request"
        );
        assert_eq!(
            parse_effort_command_args("   ").unwrap_err().kind(),
            "invalid_request"
        );
        assert_eq!(
            parse_effort_command_args("turbo").unwrap_err().kind(),
            "invalid_request"
        );
        assert_eq!(
            parse_effort_command_args("ultra 질문").unwrap_err().kind(),
            "invalid_request"
        );
        assert_eq!(
            parse_effort_command_args("deep-think").unwrap(),
            EffortCommandArgs {
                effort: Effort::DeepThink,
                prompt: None
            }
        );
        assert_eq!(
            parse_effort_command_args("Deep Think 이어서 답해 줘").unwrap(),
            EffortCommandArgs {
                effort: Effort::DeepThink,
                prompt: Some("이어서 답해 줘".to_string())
            }
        );
        assert_eq!(
            parse_effort_command_args("xhigh").unwrap().effort,
            Effort::DeepThink
        );
        assert_eq!(
            parse_effort_command_args("minimal").unwrap().effort,
            Effort::Standard
        );
        assert_eq!(
            parse_effort_command_args("default").unwrap().effort,
            Effort::Auto
        );
    }

    #[test]
    fn update_session_effort_preserves_model_and_account_or_seeds_from_default() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path();
        let state_dir = relay_state_dir(cfg);

        // 1) Existing ON session preserves enabled=true, account & model while changing only effort.
        write_session_state(
            &state_dir,
            "conv-existing",
            &RelaySessionState {
                enabled: true,
                account: Some("Profile A".to_string()),
                model: Some("95a4c0abcba24364".to_string()),
                effort: Some("low".to_string()),
                thread: None,
                updated_at_ms: 100,
            },
        )
        .unwrap();
        let (key, updated) =
            update_session_effort(cfg, "conv-existing", "xhigh", 200).unwrap();
        assert_eq!(key, "conv-existing");
        assert!(updated.enabled);
        assert_eq!(updated.account.as_deref(), Some("Profile A"));
        assert_eq!(updated.model.as_deref(), Some("95a4c0abcba24364"));
        assert_eq!(updated.effort.as_deref(), Some("deep"));

        // 2) Existing OFF session preserves enabled=false (never silently re-enables relay!).
        write_session_state(
            &state_dir,
            "conv-off",
            &RelaySessionState {
                enabled: false,
                account: Some("Profile A".to_string()),
                model: Some("95a4c0abcba24364".to_string()),
                effort: Some("low".to_string()),
                thread: None,
                updated_at_ms: 110,
            },
        )
        .unwrap();
        let (_, kept_off) = update_session_effort(cfg, "conv-off", "high", 210).unwrap();
        assert!(!kept_off.enabled, "effort update must never re-enable an OFF conversation");
        assert_eq!(kept_off.account.as_deref(), Some("Profile A"));
        assert_eq!(kept_off.model.as_deref(), Some("95a4c0abcba24364"));
        assert_eq!(kept_off.effort.as_deref(), Some("high"));
        let off_turn = json!({
            "conversationId": "conv-off",
            "invocationNum": 0,
            "lastUserInput": "안녕"
        })
        .to_string();
        assert_eq!(handle_pre_invocation(&state_dir, &off_turn, None), json!({}));

        // 3) Conversation with no session file and no/OFF global default stays enabled=false.
        let (_, no_def) = update_session_effort(cfg, "conv-no-default", "deep", 220).unwrap();
        assert!(!no_def.enabled, "missing global default must not turn relay ON");
        assert_eq!(no_def.effort.as_deref(), Some("deep"));
        let no_def_turn = json!({
            "conversationId": "conv-no-default",
            "invocationNum": 0,
            "lastUserInput": "안녕"
        })
        .to_string();
        assert_eq!(handle_pre_invocation(&state_dir, &no_def_turn, None), json!({}));

        write_default_state(
            cfg,
            &RelaySessionState {
                enabled: false,
                account: Some("Profile B".to_string()),
                model: Some("797f3d0293f288ad".to_string()),
                effort: Some("low".to_string()),
                thread: None,
                updated_at_ms: 140,
            },
        )
        .unwrap();
        let (_, seeded_off) = update_session_effort(cfg, "conv-def-off", "medium", 230).unwrap();
        assert!(!seeded_off.enabled, "OFF global default must keep enabled=false");
        assert_eq!(seeded_off.account.as_deref(), Some("Profile B"));
        assert_eq!(seeded_off.model.as_deref(), Some("797f3d0293f288ad"));
        assert_eq!(seeded_off.effort.as_deref(), Some("medium"));

        // 4) Conversation without a session file inherits enabled=true, account & model from ON default.
        write_default_state(
            cfg,
            &RelaySessionState {
                enabled: true,
                account: Some("Profile B".to_string()),
                model: Some("797f3d0293f288ad".to_string()),
                effort: Some("medium".to_string()),
                thread: None,
                updated_at_ms: 150,
            },
        )
        .unwrap();
        let (key2, seeded) = update_session_effort(cfg, "conv-fresh", "high", 300).unwrap();
        assert_eq!(key2, "conv-fresh");
        assert!(seeded.enabled);
        assert_eq!(seeded.account.as_deref(), Some("Profile B"));
        assert_eq!(seeded.model.as_deref(), Some("797f3d0293f288ad"));
        assert_eq!(seeded.effort.as_deref(), Some("high"));

        // 5) Invalid or blank effort values are rejected without modifying the saved state.
        for bad in ["", "   ", "turbo", "ultra"] {
            assert!(update_session_effort(cfg, "conv-existing", bad, 400).is_err(), "{bad:?}");
        }
        assert_eq!(
            read_session_state(&state_dir, "conv-existing").unwrap().unwrap().effort.as_deref(),
            Some("deep")
        );
    }

    #[test]
    fn set_default_enabled_preserves_fields_and_refuses_malformed_json() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path();

        // Missing file + target None -> flips false -> true cleanly.
        let first = set_default_enabled_with(cfg, None, 100).unwrap();
        assert!(first.enabled);

        // Preserve account/model/effort across explicit and toggle updates.
        write_default_state(
            cfg,
            &RelaySessionState {
                enabled: true,
                account: Some("Profile A".to_string()),
                model: Some("id-carbon".to_string()),
                effort: Some("deep".to_string()),
                thread: None,
                updated_at_ms: 150,
            },
        )
        .unwrap();
        let off = set_default_enabled_with(cfg, Some(false), 200).unwrap();
        assert!(!off.enabled);
        assert_eq!(off.account.as_deref(), Some("Profile A"));
        assert_eq!(off.model.as_deref(), Some("id-carbon"));
        assert_eq!(off.effort.as_deref(), Some("deep"));

        let flipped = set_default_enabled_with(cfg, None, 300).unwrap();
        assert!(flipped.enabled);
        assert_eq!(flipped.model.as_deref(), Some("id-carbon"));

        // Broken JSON must return Err and never overwrite/wipe the file.
        let def_path = relay_default_path(cfg);
        std::fs::write(&def_path, "{broken json").unwrap();
        let err = set_default_enabled_with(cfg, Some(false), 400).unwrap_err();
        assert!(err.to_string().contains("JSON"), "{err}");
        assert_eq!(std::fs::read_to_string(&def_path).unwrap(), "{broken json");
    }

    #[test]
    fn refresh_if_installed_updates_model_skills_prunes_stale_and_leaves_outside_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path();
        let exe = fake_exe(cfg);
        let pdir = plugin_dir(cfg);
        let outside = pdir.parent().unwrap().join("other-plugin");
        std::fs::create_dir_all(&outside).unwrap();
        let outside_file = outside.join("keep.txt");
        std::fs::write(&outside_file, "untouched").unwrap();

        let models_v1 = vec![
            model_summary("id-auto", "자동 모드", Some("Auto"), Some("MODE_CATEGORY_FLASH_LITE")),
            model_summary("id-carbon", "카본", Some("Carbon"), Some("MODE_CATEGORY_ULTRA")),
            model_summary("id-old", "옛 모델", Some("Legacy"), Some("MODE_CATEGORY_PRO")),
        ];

        // When NOT installed, refresh_if_installed_with is a read-only no-op.
        let runner = FakeAgyRunner::new();
        assert_eq!(
            refresh_if_installed_with(cfg, &exe, &runner, &models_v1).unwrap(),
            None
        );
        assert!(!pdir.exists(), "not-installed refresh must not stage files");
        assert!(outside_file.is_file());

        // Install with no accounts yet -> base 4 skills only, empty model_commands.
        let st_empty = install_with(cfg, &exe, &runner).unwrap();
        assert!(st_empty.installed && st_empty.enabled);
        assert!(st_empty.model_commands.is_empty());
        assert!(pdir.join("skills").join("gemini-web").join("SKILL.md").is_file());
        assert!(pdir.join("skills").join("gemini-web-off").join("SKILL.md").is_file());
        assert!(pdir.join("skills").join("gemini-web-effort").join("SKILL.md").is_file());
        assert!(pdir.join("skills").join("gemini-web-new").join("SKILL.md").is_file());

        // Refresh after first scan -> model skills generated and visible in status.
        let st_v1 = refresh_if_installed_with(cfg, &exe, &runner, &models_v1)
            .unwrap()
            .expect("installed plugin should refresh");
        assert_eq!(
            st_v1.model_commands,
            ["/gemini-web-auto", "/gemini-web-carbon", "/gemini-web-legacy"]
        );
        let carbon_skill = std::fs::read_to_string(
            pdir.join("skills").join("gemini-web-carbon").join("SKILL.md"),
        )
        .unwrap();
        assert!(carbon_skill.contains("카본 (Ultra)"), "{carbon_skill}");
        assert!(carbon_skill.contains("--model \"id-carbon\""), "{carbon_skill}");
        assert!(
            carbon_skill.contains("parsed_effort") && carbon_skill.contains("effort_error"),
            "{carbon_skill}"
        );
        assert!(!carbon_skill.to_ascii_lowercase().contains("agx"));

        let effort_skill = std::fs::read_to_string(
            pdir.join("skills").join("gemini-web-effort").join("SKILL.md"),
        )
        .unwrap();
        assert!(
            effort_skill.contains("parsed_effort") && effort_skill.contains("effort_error"),
            "{effort_skill}"
        );

        // Refresh after second scan where `Legacy` disappeared and `Neon` appeared:
        // stale `gemini-web-legacy` is deleted, base skills and sibling plugin stay intact.
        let models_v2 = vec![
            model_summary("id-auto", "자동 모드", Some("Auto"), Some("MODE_CATEGORY_FLASH_LITE")),
            model_summary("id-neon", "Neon", Some("Neon"), Some("MODE_CATEGORY_PRO")),
            model_summary("id-carbon", "카본", Some("Carbon"), Some("MODE_CATEGORY_ULTRA")),
        ];
        // Also simulate a disabled plugin: refresh must not re-enable it.
        *runner.enabled.lock().unwrap() = false;
        let st_v2 = refresh_if_installed_with(cfg, &exe, &runner, &models_v2)
            .unwrap()
            .expect("installed plugin should refresh even when disabled");
        assert!(!st_v2.enabled, "refresh must preserve disabled state");
        assert_eq!(
            st_v2.model_commands,
            ["/gemini-web-auto", "/gemini-web-carbon", "/gemini-web-neon"]
        );
        assert!(!pdir.join("skills").join("gemini-web-legacy").exists());
        assert!(pdir.join("skills").join("gemini-web-neon").join("SKILL.md").is_file());
        assert!(pdir.join("skills").join("gemini-web-effort").join("SKILL.md").is_file());
        assert!(pdir.join("skills").join("gemini-web-new").join("SKILL.md").is_file());
        assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), "untouched");

        // When `agy plugin list --json` returns explicit `skills`, status prefers them.
        *runner.list_override.lock().unwrap() = Some(AgyCmdOutput {
            success: true,
            stdout: json!([{
                "name": PLUGIN_NAME,
                "enabled": true,
                "skills": ["gemini-web", "gemini-web-off", "gemini-web-effort", "gemini-web-new", "gemini-web-carbon", "gemini-web-hydrogen"]
            }])
            .to_string(),
            stderr: String::new(),
        });
        let st_live = status_with(cfg, true, Some(&runner));
        assert_eq!(
            st_live.model_commands,
            ["/gemini-web-carbon", "/gemini-web-hydrogen"]
        );

        // After uninstall, refresh must observe not-installed under the shared plugin op lock
        // and never reinstall the plugin; the lock file is also released cleanly.
        *runner.list_override.lock().unwrap() = None;
        let after_un = uninstall_with(cfg, &runner).unwrap();
        assert!(!after_un.installed && !pdir.exists());
        assert_eq!(
            refresh_if_installed_with(cfg, &exe, &runner, &models_v2).unwrap(),
            None
        );
        assert!(!pdir.exists(), "refresh after uninstall must never restage or reinstall");
        assert!(
            !PathBuf::from(format!("{}.lock", plugin_op_lock_path(cfg).display())).exists(),
            "plugin op lock must be released"
        );
    }

    #[test]
    fn refresh_reports_a_failed_plugin_list_instead_of_not_installed() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path();
        let runner = FakeAgyRunner::new();
        *runner.installed.lock().unwrap() = true;
        *runner.list_override.lock().unwrap() = Some(AgyCmdOutput {
            success: false,
            stdout: String::new(),
            stderr: "list exploded".to_string(),
        });
        let err = refresh_if_installed_with(cfg, &fake_exe(cfg), &runner, &[]).unwrap_err();
        assert!(err.to_string().contains("플러그인 목록 조회 실패"), "{err}");
        assert!(!plugin_dir(cfg).exists(), "nothing staged");
        assert_eq!(runner.calls().len(), 1, "only the list was asked for");
    }

    #[test]
    fn plugin_op_lock_serializes_install_uninstall_and_rechecks_refresh() {
        use std::sync::{mpsc, Arc};
        use teamproxy_testkit::{HANG_GUARD, NEVER_HAPPENS};

        struct GatedAgyRunner {
            inner: Arc<FakeAgyRunner>,
            on_first_list: Mutex<Option<mpsc::Sender<()>>>,
            uninstall_gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
        }

        impl AgyPluginRunner for GatedAgyRunner {
            fn run(&self, args: &[&str]) -> Result<AgyCmdOutput> {
                let sub = args.get(1).copied().unwrap_or("");
                if sub == "uninstall" {
                    if let Some((entered_tx, release_rx)) =
                        self.uninstall_gate.lock().unwrap().take()
                    {
                        let _ = entered_tx.send(());
                        release_rx
                            .recv_timeout(HANG_GUARD)
                            .expect("uninstall gate should be released");
                    }
                }
                let out = self.inner.run(args)?;
                if sub == "list" {
                    if let Some(tx) = self.on_first_list.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                }
                Ok(out)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().to_path_buf();
        let exe = fake_exe(&cfg);
        let pdir = plugin_dir(&cfg);
        let models_v1 = vec![model_summary(
            "id-auto",
            "자동 모드",
            Some("Auto"),
            Some("MODE_CATEGORY_FLASH_LITE"),
        )];
        let models_v2 = vec![model_summary(
            "id-carbon",
            "카본",
            Some("Carbon"),
            Some("MODE_CATEGORY_ULTRA"),
        )];

        // 1) Initial install so we have an active plugin to race uninstall vs refresh against.
        let inner = Arc::new(FakeAgyRunner::new());
        let st = install_with_models(&cfg, &exe, inner.as_ref(), &models_v1).unwrap();
        assert!(st.installed && st.enabled && pdir.is_dir());

        // 2) Concurrent `uninstall_with` + `refresh_if_installed_with`:
        //    - `uninstall_with` holds the op lock while paused inside `agy plugin uninstall`
        //      (before `installed` flips to false).
        //    - `refresh_if_installed_with` passes the fast unlocked `list` (sees `installed == true`),
        //      then MUST block on the shared op lock rather than validating/reinstalling.
        //    - Once uninstall finishes and releases the lock, refresh re-checks under the lock,
        //      observes `installed == false`, returns `Ok(None)`, and never restages `pdir`.
        let (un_entered_tx, un_entered_rx) = mpsc::channel();
        let (un_release_tx, un_release_rx) = mpsc::channel();
        let un_runner = GatedAgyRunner {
            inner: Arc::clone(&inner),
            on_first_list: Mutex::new(None),
            uninstall_gate: Mutex::new(Some((un_entered_tx, un_release_rx))),
        };
        let (un_done_tx, un_done_rx) = mpsc::channel();
        let cfg_un = cfg.clone();
        let un_thread = std::thread::spawn(move || {
            let _ = un_done_tx.send(uninstall_with(&cfg_un, &un_runner));
        });
        un_entered_rx
            .recv_timeout(HANG_GUARD)
            .expect("uninstall should acquire op lock and enter runner");

        let (list_seen_tx, list_seen_rx) = mpsc::channel();
        let ref_runner = GatedAgyRunner {
            inner: Arc::clone(&inner),
            on_first_list: Mutex::new(Some(list_seen_tx)),
            uninstall_gate: Mutex::new(None),
        };
        let calls_before_refresh = inner.calls().len();
        let (ref_done_tx, ref_done_rx) = mpsc::channel();
        let cfg_ref = cfg.clone();
        let exe_ref = exe.clone();
        let models_ref = models_v2.clone();
        let ref_thread = std::thread::spawn(move || {
            let _ = ref_done_tx.send(refresh_if_installed_with(
                &cfg_ref,
                &exe_ref,
                &ref_runner,
                &models_ref,
            ));
        });
        list_seen_rx
            .recv_timeout(HANG_GUARD)
            .expect("refresh fast-path list check should observe installed=true");

        assert!(
            ref_done_rx.recv_timeout(NEVER_HAPPENS).is_err(),
            "refresh_if_installed_with must wait for uninstall_with's plugin op lock"
        );
        let calls_while_blocked = inner.calls();
        assert!(
            !calls_while_blocked[calls_before_refresh..]
                .iter()
                .any(|c| matches!(c.get(1).map(String::as_str), Some("validate" | "install"))),
            "refresh must not run validate/install while uninstall holds the lock: {:?}",
            &calls_while_blocked[calls_before_refresh..]
        );

        un_release_tx.send(()).unwrap();
        let un_res = un_done_rx
            .recv_timeout(HANG_GUARD)
            .expect("uninstall should finish after release")
            .unwrap();
        assert!(!un_res.installed && !pdir.exists());

        let ref_res = ref_done_rx
            .recv_timeout(HANG_GUARD)
            .expect("refresh should finish after lock release")
            .unwrap();
        assert_eq!(
            ref_res, None,
            "refresh must re-check under the op lock and return None after concurrent uninstall"
        );
        assert!(
            !pdir.exists(),
            "refresh after concurrent uninstall must never restage or reinstall the plugin"
        );
        assert!(
            !inner.calls()[calls_before_refresh..]
                .iter()
                .any(|c| matches!(c.get(1).map(String::as_str), Some("validate" | "install"))),
            "refresh must not invoke validate/install after seeing uninstalled under the lock"
        );
        un_thread.join().unwrap();
        ref_thread.join().unwrap();

        // 3) `install_with_models` must wait while another holder owns the plugin op lock.
        let held_for_install = acquire_plugin_op_lock(&cfg).unwrap();
        let (inst_done_tx, inst_done_rx) = mpsc::channel();
        let cfg_inst = cfg.clone();
        let exe_inst = exe.clone();
        let inner_inst = Arc::clone(&inner);
        let models_inst = models_v2.clone();
        let inst_thread = std::thread::spawn(move || {
            let _ = inst_done_tx.send(install_with_models(
                &cfg_inst,
                &exe_inst,
                inner_inst.as_ref(),
                &models_inst,
            ));
        });
        assert!(
            inst_done_rx.recv_timeout(NEVER_HAPPENS).is_err(),
            "install_with_models must block while the plugin op lock is held"
        );
        assert!(
            !pdir.exists(),
            "install_with_models must not stage files before acquiring the plugin op lock"
        );
        drop(held_for_install);
        let inst_res = inst_done_rx
            .recv_timeout(HANG_GUARD)
            .expect("install should finish once lock is released")
            .unwrap();
        assert!(inst_res.installed && inst_res.enabled && pdir.is_dir());
        assert_eq!(inst_res.model_commands, ["/gemini-web-carbon"]);
        inst_thread.join().unwrap();

        // 4) `uninstall_with` must also wait while another holder owns the plugin op lock.
        let held_for_uninstall = acquire_plugin_op_lock(&cfg).unwrap();
        let (un2_done_tx, un2_done_rx) = mpsc::channel();
        let cfg_un2 = cfg.clone();
        let inner_un2 = Arc::clone(&inner);
        let un2_thread = std::thread::spawn(move || {
            let _ = un2_done_tx.send(uninstall_with(&cfg_un2, inner_un2.as_ref()));
        });
        assert!(
            un2_done_rx.recv_timeout(NEVER_HAPPENS).is_err(),
            "uninstall_with must block while the plugin op lock is held"
        );
        assert!(
            pdir.is_dir(),
            "uninstall_with must not remove staging before acquiring the plugin op lock"
        );
        drop(held_for_uninstall);
        let un2_res = un2_done_rx
            .recv_timeout(HANG_GUARD)
            .expect("uninstall should finish once lock is released")
            .unwrap();
        assert!(!un2_res.installed && !pdir.exists());
        un2_thread.join().unwrap();

        assert!(
            !PathBuf::from(format!("{}.lock", plugin_op_lock_path(&cfg).display())).exists(),
            "plugin op lock must be released after all operations"
        );
    }

    #[test]
    fn handle_pre_invocation_recognizes_model_shortcut_and_effort_slash_commands() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = relay_state_dir(dir.path());
        write_session_state(
            &state_dir,
            "conv-sc",
            &RelaySessionState {
                enabled: true,
                account: Some("Profile A".to_string()),
                model: Some("id-neon".to_string()),
                effort: Some("medium".to_string()),
                thread: None,
                updated_at_ms: 100,
            },
        )
        .unwrap();

        let base = "[TeamProxy Gemini 중계 문맥 | conversation_key=conv-sc | enabled=true | account=Profile A | model=id-neon | effort=medium";
        for (slash, expected_suffix) in [
            ("/gemini-web-effort deep", " | parsed_effort=deep]"),
            ("/gemini-web-effort xhigh 질문", " | parsed_effort=deep]"),
            ("/gemini-web-carbon deep 이 코드 분석해 줘", " | parsed_effort=deep]"),
            ("/gemini-web-hydrogen", "]"),
            ("/gemini-web-auto low", " | parsed_effort=low]"),
        ] {
            let p = json!({
                "conversationId": "conv-sc",
                "invocationNum": 0,
                "lastUserInput": slash
            })
            .to_string();
            let out = handle_pre_invocation(&state_dir, &p, None);
            let msg = out["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .unwrap_or_else(|| panic!("{slash}: missing context"));
            assert_eq!(msg, format!("{base}{expected_suffix}"), "{slash}");
            assert!(!msg.contains("직접 답변하지 말고"), "{slash}: {msg}");
        }

        // Invalid effort arguments surface `effort_error=` directly from the hook parser.
        for bad_slash in ["/gemini-web-effort turbo", "/gemini-web-effort", "/gemini-web-carbon --effort=ultra"] {
            let p = json!({
                "conversationId": "conv-sc",
                "invocationNum": 0,
                "lastUserInput": bad_slash
            })
            .to_string();
            let out = handle_pre_invocation(&state_dir, &p, None);
            let msg = out["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .unwrap();
            assert!(msg.contains("effort_error="), "{bad_slash}: {msg}");
            assert!(!msg.contains("직접 답변하지 말고"), "{bad_slash}: {msg}");
        }

        // Malformed prefix is NOT treated as a slash command, so active relay still injects.
        for non_slash in ["/gemini-web- foo", "/gemini-web2", "/gemini-web-"] {
            let p = json!({
                "conversationId": "conv-sc",
                "invocationNum": 0,
                "lastUserInput": non_slash
            })
            .to_string();
            let out = handle_pre_invocation(&state_dir, &p, None);
            let msg = out["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .unwrap();
            assert!(msg.contains("[TeamProxy Gemini 중계 켜짐"), "{non_slash}: {msg}");
        }
    }

    fn sample_thread(cid: &str, rid: &str, rcid: &str) -> RelayThreadState {
        RelayThreadState {
            account_profile_id: Some("Profile 1".to_string()),
            account_email_sha256: Some(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
            ),
            conversation_id: cid.to_string(),
            parent_request_id: rid.to_string(),
            parent_response_id: rcid.to_string(),
            updated_at_ms: 1_700_000_000_500,
        }
    }

    #[test]
    fn relay_thread_state_validation_and_legacy_json_compat_without_leaking_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = relay_state_dir(dir.path());
        std::fs::create_dir_all(&state_dir).unwrap();

        // 1) RelayThreadState::is_valid boundaries.
        assert!(sample_thread("c_abc123", "r_def456", "rc_ghi789").is_valid());
        assert!(sample_thread("  c_abc123  ", "r_def456", &"a".repeat(200)).is_valid());
        for bad in [
            sample_thread("", "r_1", "rc_1"),
            sample_thread("   ", "r_1", "rc_1"),
            sample_thread("c_1", "", "rc_1"),
            sample_thread("c_1", "r_1", "\t\n"),
            sample_thread(&"c".repeat(201), "r_1", "rc_1"),
            sample_thread("c_1", &"r".repeat(201), "rc_1"),
            sample_thread("c_1", "r_1", &"x".repeat(201)),
            sample_thread("c 1", "r_1", "rc_1"),
            sample_thread("c_1", "r\n1", "rc_1"),
            sample_thread("c_1", "r_1", "rc\x00a"),
        ] {
            assert!(!bad.is_valid(), "expected invalid thread: {bad:?}");
        }

        // 2) Legacy JSON without `thread` field reads losslessly with `thread == None`.
        let legacy_path = session_state_path(&state_dir, "legacy-conv");
        std::fs::write(
            &legacy_path,
            r#"{"enabled":true,"account":"work","model":"id-pro","effort":"high","updatedAtMs":100}"#,
        )
        .unwrap();
        let legacy = read_session_state(&state_dir, "legacy-conv")
            .unwrap()
            .expect("legacy state");
        assert!(legacy.enabled);
        assert_eq!(legacy.account.as_deref(), Some("work"));
        assert_eq!(legacy.model.as_deref(), Some("id-pro"));
        assert_eq!(legacy.effort.as_deref(), Some("high"));
        assert_eq!(legacy.thread, None);
        assert_eq!(legacy.updated_at_ms, 100);

        // 3) Serializing `thread: None` omits the `thread` key.
        let serialized_none = serde_json::to_string(&legacy).unwrap();
        assert!(!serialized_none.contains("thread"), "{serialized_none}");

        // 4) Persisting `thread` uses 0600 atomic write and stores only hashes/ids — never raw email or prompt text.
        let thread = sample_thread("c_999", "r_888", "rc_777");
        let with_thread = RelaySessionState {
            enabled: true,
            account: Some("Profile 1".to_string()),
            model: Some("id-carbon".to_string()),
            effort: Some("deep".to_string()),
            thread: Some(thread.clone()),
            updated_at_ms: 1_700_000_000_600,
        };
        let key = write_session_state(&state_dir, "Thread_Conv", &with_thread).unwrap();
        let saved_path = session_state_path(&state_dir, &key);
        assert_ne!(teamproxy_platform::file_is_private(&saved_path), Some(false));
        let raw_json = std::fs::read_to_string(&saved_path).unwrap();
        assert!(raw_json.contains("\"accountProfileId\": \"Profile 1\""), "{raw_json}");
        assert!(raw_json.contains("\"accountEmailSha256\""), "{raw_json}");
        assert!(raw_json.contains("\"conversationId\": \"c_999\""), "{raw_json}");
        assert!(raw_json.contains("\"parentRequestId\": \"r_888\""), "{raw_json}");
        assert!(raw_json.contains("\"parentResponseId\": \"rc_777\""), "{raw_json}");
        assert!(!raw_json.contains('@'), "raw email must never be persisted: {raw_json}");
        assert_eq!(
            read_session_state(&state_dir, "Thread_Conv").unwrap(),
            Some(with_thread)
        );
    }

    #[test]
    fn save_session_thread_keeps_default_dynamic_preserves_explicit_and_refuses_broken_or_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path();
        let dir_str = cfg.to_string_lossy().to_string();
        let state_dir = relay_state_dir(cfg);
        let default_path = relay_default_path(cfg);

        // 1) Existing explicit session file preserves enabled/account/model/effort while updating thread.
        write_session_state(
            &state_dir,
            "conv-keep",
            &RelaySessionState {
                enabled: true,
                account: Some("Profile A".to_string()),
                model: Some("id-neon".to_string()),
                effort: Some("high".to_string()),
                thread: None,
                updated_at_ms: 100,
            },
        )
        .unwrap();
        let t1 = sample_thread("c_1", "r_1", "rc_1");
        let (k1, saved1) =
            save_session_thread_with(&state_dir, "conv-keep", Some(t1.clone()), 200).unwrap();
        assert_eq!(k1, "conv-keep");
        assert!(saved1.enabled);
        assert_eq!(saved1.account.as_deref(), Some("Profile A"));
        assert_eq!(saved1.model.as_deref(), Some("id-neon"));
        assert_eq!(saved1.effort.as_deref(), Some("high"));
        assert_eq!(saved1.thread.as_ref(), Some(&t1));
        assert_eq!(saved1.updated_at_ms, 200);
        let p1 = session_state_path(&state_dir, &k1);
        assert_ne!(teamproxy_platform::file_is_private(&p1), Some(false));
        assert!(!PathBuf::from(format!("{}.lock", p1.display())).exists());

        // 2) Finding 1 (ON -> save thread -> default changed -> OFF):
        //    Saving a thread when no explicit per-conversation preference exists writes ONLY
        //    `thread` + `updatedAtMs` (never freezing `enabled`/`account`/`model`/`effort`), so
        //    the hook follows global default edits and stops relaying once default is turned OFF.
        write_default_state(
            cfg,
            &RelaySessionState {
                enabled: true,
                account: Some("Def Account".to_string()),
                model: Some("id-carbon".to_string()),
                effort: Some("deep".to_string()),
                thread: None,
                updated_at_ms: 150,
            },
        )
        .unwrap();
        let t2 = sample_thread("c_2", "r_2", "rc_2");
        let (k2, saved_thread_only) =
            save_session_thread_with(&state_dir, "conv-default-dyn", Some(t2.clone()), 300)
                .unwrap();
        assert_eq!(saved_thread_only.thread.as_ref(), Some(&t2));
        let raw_disk = std::fs::read_to_string(session_state_path(&state_dir, &k2)).unwrap();
        let disk_json: Value = serde_json::from_str(&raw_disk).unwrap();
        assert!(disk_json.get("enabled").is_none(), "must not freeze enabled: {raw_disk}");
        assert!(disk_json.get("account").is_none(), "must not freeze account: {raw_disk}");
        assert!(disk_json.get("model").is_none(), "must not freeze model: {raw_disk}");
        assert!(disk_json.get("effort").is_none(), "must not freeze effort: {raw_disk}");
        assert_eq!(disk_json["thread"]["conversationId"], "c_2");

        let hook_payload = json!({
            "conversationId": "conv-default-dyn",
            "invocationNum": 0,
            "lastUserInput": "다음 질문"
        })
        .to_string();
        let out_on = handle_pre_invocation_with_default(
            &state_dir,
            Some(&default_path),
            &hook_payload,
            None,
        );
        let msg_on = out_on["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("must still relay via global default");
        assert!(msg_on.contains("source=default"), "{msg_on}");
        assert!(msg_on.contains("model=id-carbon"), "{msg_on}");

        // Global default model change is picked up immediately by the existing conversation.
        write_default_state(
            cfg,
            &RelaySessionState {
                enabled: true,
                account: Some("Def Account 2".to_string()),
                model: Some("id-neon".to_string()),
                effort: Some("low".to_string()),
                thread: None,
                updated_at_ms: 320,
            },
        )
        .unwrap();
        let out_edited = handle_pre_invocation_with_default(
            &state_dir,
            Some(&default_path),
            &hook_payload,
            None,
        );
        let msg_edited = out_edited["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("must reflect updated global default");
        assert!(msg_edited.contains("source=default"), "{msg_edited}");
        assert!(msg_edited.contains("model=id-neon"), "{msg_edited}");

        // Turning global always-relay OFF stops relaying for this conversation immediately.
        set_default_enabled_with(cfg, Some(false), 350).unwrap();
        let out_off = handle_pre_invocation_with_default(
            &state_dir,
            Some(&default_path),
            &hook_payload,
            None,
        );
        assert_eq!(
            out_off,
            json!({}),
            "turning global always-relay OFF must stop relaying thread-only conversations"
        );

        // 3) Reverse direction (default OFF -> save thread -> default ON -> hook relays via default).
        let t3 = sample_thread("c_3", "r_3", "rc_3");
        save_session_thread_with(&state_dir, "conv-off-then-on", Some(t3.clone()), 400).unwrap();
        let rev_payload = json!({
            "conversationId": "conv-off-then-on",
            "invocationNum": 0,
            "lastUserInput": "안녕"
        })
        .to_string();
        assert_eq!(
            handle_pre_invocation_with_default(&state_dir, Some(&default_path), &rev_payload, None),
            json!({})
        );
        set_default_enabled_with(cfg, Some(true), 450).unwrap();
        let rev_on =
            handle_pre_invocation_with_default(&state_dir, Some(&default_path), &rev_payload, None);
        let rev_msg = rev_on["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("turning global always-relay ON must relay thread-only conversations");
        assert!(rev_msg.contains("source=default"), "{rev_msg}");

        // 4) update_session_effort on a thread-only file seeds from global default and preserves thread.
        let (_, eff_seeded) =
            update_session_effort(cfg, "conv-off-then-on", "deep", 460).unwrap();
        assert!(eff_seeded.enabled, "inherits enabled=true from active global default");
        assert_eq!(eff_seeded.model.as_deref(), Some("id-neon"));
        assert_eq!(eff_seeded.effort.as_deref(), Some("deep"));
        assert_eq!(eff_seeded.thread.as_ref(), Some(&t3));

        // 5) save_session_thread_if_unchanged skips write when on-disk thread changed concurrently.
        let t4 = sample_thread("c_4", "r_4", "rc_4");
        save_session_thread_with(&state_dir, "conv-cas", Some(t1.clone()), 470).unwrap();
        let (_, applied_mismatch) = save_session_thread_if_unchanged(
            &state_dir,
            "conv-cas",
            Some(&t2),
            Some(t4.clone()),
            480,
        )
        .unwrap();
        assert!(!applied_mismatch, "stale expected thread must not overwrite");
        assert_eq!(
            read_session_state(&state_dir, "conv-cas").unwrap().unwrap().thread.as_ref(),
            Some(&t1)
        );
        let (_, applied_match) = save_session_thread_if_unchanged(
            &state_dir,
            "conv-cas",
            Some(&t1),
            Some(t4.clone()),
            490,
        )
        .unwrap();
        assert!(applied_match);
        assert_eq!(
            read_session_state(&state_dir, "conv-cas").unwrap().unwrap().thread.as_ref(),
            Some(&t4)
        );

        // 6) Broken JSON and empty `{}` JSON are rejected without overwriting and without leaking paths.
        let broken_path = session_state_path(&state_dir, "conv-broken");
        std::fs::write(&broken_path, "{broken").unwrap();
        let err = save_session_thread_with(&state_dir, "conv-broken", Some(t1.clone()), 500)
            .unwrap_err()
            .to_string();
        assert!(err.contains("JSON"), "{err}");
        assert!(!err.contains(&dir_str), "{err}");
        assert_eq!(std::fs::read_to_string(&broken_path).unwrap(), "{broken");

        let empty_obj_path = session_state_path(&state_dir, "conv-empty-obj");
        std::fs::write(&empty_obj_path, "{}").unwrap();
        assert!(read_session_state(&state_dir, "conv-empty-obj").is_err());
        assert!(save_session_thread_with(&state_dir, "conv-empty-obj", Some(t1.clone()), 510).is_err());
        assert_eq!(std::fs::read_to_string(&empty_obj_path).unwrap(), "{}");

        // 7) Symlinked session file is refused without touching target.
        let real_target = cfg.join("real-thread-target.json");
        std::fs::write(&real_target, r#"{"enabled":false}"#).unwrap();
        let linked = teamproxy_platform::create_multicall_link(
            &real_target,
            &state_dir,
            "sym-thread.json",
        )
        .unwrap();
        if std::fs::symlink_metadata(&linked).is_ok_and(|m| m.file_type().is_symlink()) {
            let err = save_session_thread_with(&state_dir, "sym-thread", Some(t1), 600)
                .unwrap_err()
                .to_string();
            assert!(err.contains("심볼릭 링크"), "{err}");
            assert!(!err.contains(&dir_str), "{err}");
            assert_eq!(
                std::fs::read_to_string(&real_target).unwrap(),
                r#"{"enabled":false}"#
            );
        }
    }

    #[test]
    fn session_on_off_and_effort_updates_preserve_existing_thread() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path();
        let state_dir = relay_state_dir(cfg);

        let thread = sample_thread("c_keep", "r_keep", "rc_keep");
        save_session_thread_with(&state_dir, "conv-preserve", Some(thread.clone()), 100).unwrap();

        // 1) set_session_on_with switches model/account/effort while preserving existing thread.
        let (key_on, after_on) = set_session_on_with(
            &state_dir,
            "conv-preserve",
            Some("Profile B".to_string()),
            Some("id-carbon".to_string()),
            Some("high".to_string()),
            200,
        )
        .unwrap();
        assert_eq!(key_on, "conv-preserve");
        assert!(after_on.enabled);
        assert_eq!(after_on.account.as_deref(), Some("Profile B"));
        assert_eq!(after_on.model.as_deref(), Some("id-carbon"));
        assert_eq!(after_on.effort.as_deref(), Some("high"));
        assert_eq!(after_on.thread.as_ref(), Some(&thread));

        // 2) update_session_effort_with preserves existing thread.
        let (_, after_effort) =
            update_session_effort(cfg, "conv-preserve", "deep", 300).unwrap();
        assert!(after_effort.enabled);
        assert_eq!(after_effort.account.as_deref(), Some("Profile B"));
        assert_eq!(after_effort.model.as_deref(), Some("id-carbon"));
        assert_eq!(after_effort.effort.as_deref(), Some("deep"));
        assert_eq!(after_effort.thread.as_ref(), Some(&thread));

        // 3) set_session_off_with preserves account/model/effort and existing thread.
        let (_, after_off) = set_session_off_with(&state_dir, "conv-preserve", 400).unwrap();
        assert!(!after_off.enabled);
        assert_eq!(after_off.account.as_deref(), Some("Profile B"));
        assert_eq!(after_off.model.as_deref(), Some("id-carbon"));
        assert_eq!(after_off.effort.as_deref(), Some("deep"));
        assert_eq!(after_off.thread.as_ref(), Some(&thread));
        assert_eq!(
            read_session_state(&state_dir, "conv-preserve").unwrap(),
            Some(after_off)
        );

        // 4) Broken JSON is rejected by set_session_on_with and set_session_off_with without overwrite.
        let broken = session_state_path(&state_dir, "conv-bad");
        std::fs::write(&broken, "{bad json").unwrap();
        assert!(set_session_on_with(&state_dir, "conv-bad", None, None, None, 500).is_err());
        assert!(set_session_off_with(&state_dir, "conv-bad", 500).is_err());
        assert_eq!(std::fs::read_to_string(&broken).unwrap(), "{bad json");

        // 5) set_default_enabled_with never stores a thread in the global default file.
        write_default_state(
            cfg,
            &RelaySessionState {
                enabled: false,
                account: Some("Def".to_string()),
                model: None,
                effort: None,
                thread: Some(thread),
                updated_at_ms: 550,
            },
        )
        .unwrap();
        let def_on = set_default_enabled_with(cfg, Some(true), 600).unwrap();
        assert!(def_on.enabled);
        assert_eq!(def_on.thread, None);
    }

    #[test]
    fn clear_session_thread_clears_only_thread_and_never_creates_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path();
        let state_dir = relay_state_dir(cfg);
        let default_path = relay_default_path(cfg);

        // 1) Missing session file + global default ON -> does NOT create a session file,
        //    returns cleared=false with default state, and keeps global default relay working.
        write_default_state(
            cfg,
            &RelaySessionState {
                enabled: true,
                account: Some("Global Acc".to_string()),
                model: Some("id-neon".to_string()),
                effort: Some("medium".to_string()),
                thread: None,
                updated_at_ms: 100,
            },
        )
        .unwrap();
        let (missing_key, cleared_missing, state_missing) =
            clear_session_thread(cfg, "fresh_chat", 200).unwrap();
        assert_eq!(missing_key, "fresh_chat");
        assert!(!cleared_missing);
        assert!(state_missing.enabled);
        assert_eq!(state_missing.account.as_deref(), Some("Global Acc"));
        assert_eq!(state_missing.thread, None);
        assert!(
            !session_state_path(&state_dir, &missing_key).exists(),
            "clear must not create a missing session file"
        );
        assert!(!state_dir.exists(), "clear must not create state_dir when absent");

        let default_turn = json!({
            "conversationId": "fresh_chat",
            "invocationNum": 0,
            "lastUserInput": "안녕"
        })
        .to_string();
        let out = handle_pre_invocation(&state_dir, &default_turn, None);
        let msg = out["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("global default relay must stay active");
        assert!(msg.contains("source=default"), "{msg}");

        // 2) Existing session with thread -> clears only thread, keeps enabled/account/model/effort.
        let thread = sample_thread("c_old", "r_old", "rc_old");
        write_session_state(
            &state_dir,
            "conv-active",
            &RelaySessionState {
                enabled: true,
                account: Some("Profile A".to_string()),
                model: Some("id-carbon".to_string()),
                effort: Some("deep".to_string()),
                thread: Some(thread),
                updated_at_ms: 250,
            },
        )
        .unwrap();
        let (k_active, cleared_active, next_active) =
            clear_session_thread(cfg, "conv-active", 300).unwrap();
        assert_eq!(k_active, "conv-active");
        assert!(cleared_active);
        assert!(next_active.enabled);
        assert_eq!(next_active.account.as_deref(), Some("Profile A"));
        assert_eq!(next_active.model.as_deref(), Some("id-carbon"));
        assert_eq!(next_active.effort.as_deref(), Some("deep"));
        assert_eq!(next_active.thread, None);
        assert_eq!(next_active.updated_at_ms, 300);
        let active_path = session_state_path(&state_dir, &k_active);
        assert_ne!(teamproxy_platform::file_is_private(&active_path), Some(false));
        assert!(!PathBuf::from(format!("{}.lock", active_path.display())).exists());
        assert_eq!(
            read_session_state(&state_dir, "conv-active").unwrap(),
            Some(next_active)
        );

        // 3) Calling clear again when thread is already None returns cleared=false and keeps fields.
        let (_, cleared_again, next_again) =
            clear_session_thread_with(&state_dir, Some(&default_path), "conv-active", 400)
                .unwrap();
        assert!(!cleared_again);
        assert!(next_again.enabled);
        assert_eq!(next_again.model.as_deref(), Some("id-carbon"));
        assert_eq!(next_again.thread, None);

        // 4) Thread-only file cleared via relay new removes the file and keeps global default active.
        let thread_only = sample_thread("c_only", "r_only", "rc_only");
        save_session_thread_with(&state_dir, "conv-thread-only", Some(thread_only), 450).unwrap();
        let to_path = session_state_path(&state_dir, "conv-thread-only");
        assert!(to_path.exists());
        let (_, cleared_to, state_to) =
            clear_session_thread(cfg, "conv-thread-only", 460).unwrap();
        assert!(cleared_to);
        assert!(state_to.enabled, "reports effective global default state");
        assert_eq!(state_to.account.as_deref(), Some("Global Acc"));
        assert_eq!(state_to.thread, None);
        assert!(!to_path.exists(), "thread-only file is removed on clear");
        let (_, cleared_to_again, _) =
            clear_session_thread(cfg, "conv-thread-only", 470).unwrap();
        assert!(!cleared_to_again);

        // 5) Broken regular JSON is safely reset/removed by `relay new` so the conversation is
        //    never permanently stuck.
        let broken = session_state_path(&state_dir, "conv-broken");
        std::fs::write(&broken, "{not json").unwrap();
        let (_, recovered, _) = clear_session_thread(cfg, "conv-broken", 500).unwrap();
        assert!(recovered);
        assert!(!broken.exists());
    }

    #[test]
    fn staged_plugin_needs_refresh_detects_missing_new_skill_and_version_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path();
        let exe = fake_exe(cfg);
        let pdir = plugin_dir(cfg);

        // Empty staging dir -> needs refresh.
        assert!(staged_plugin_needs_refresh(cfg));

        // Freshly staged plugin matches current binary version and includes /gemini-web-new.
        let runner = FakeAgyRunner::new();
        install_with_models(cfg, &exe, &runner, &[]).unwrap();
        assert!(!staged_plugin_needs_refresh(cfg));

        // Older version in plugin.json -> needs refresh.
        let manifest = pdir.join("plugin.json");
        let original = std::fs::read_to_string(&manifest).unwrap();
        let outdated = original.replace(env!("CARGO_PKG_VERSION"), "0.0.1");
        std::fs::write(&manifest, outdated).unwrap();
        assert!(staged_plugin_needs_refresh(cfg));

        // Restoring version but removing /gemini-web-new skill (same version upgrade) -> needs refresh.
        std::fs::write(&manifest, original).unwrap();
        assert!(!staged_plugin_needs_refresh(cfg));
        std::fs::remove_file(pdir.join("skills").join(BASE_SKILL_NEW).join("SKILL.md")).unwrap();
        assert!(staged_plugin_needs_refresh(cfg));
    }

    #[test]
    fn gemini_web_new_skill_reserved_slug_and_pre_invocation_context() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path();
        let exe = fake_exe(cfg);
        let pdir = plugin_dir(cfg);
        let state_dir = relay_state_dir(cfg);

        // Model literally named "New" must avoid colliding with reserved base skill `/gemini-web-new`.
        let models = vec![
            model_summary("id-new", "New", Some("New"), Some("MODE_CATEGORY_PRO")),
            model_summary("id-carbon", "카본", Some("Carbon"), Some("MODE_CATEGORY_ULTRA")),
        ];
        let shortcuts = materialize_plugin_with_models(&pdir, &exe, &models).unwrap();
        let shortcut_cmds: Vec<&str> = shortcuts.iter().map(|s| s.command.as_str()).collect();
        assert_eq!(shortcut_cmds, ["/gemini-web-new-pro", "/gemini-web-carbon"]);
        assert!(!shortcut_cmds.contains(&"/gemini-web-new"));

        // Staged plugin contains gemini-web-new, keeps 3 suggestedPrompts, and documents thread + images.
        assert!(pdir.join("skills").join("gemini-web-new").join("SKILL.md").is_file());
        let manifest: Value =
            serde_json::from_str(&std::fs::read_to_string(pdir.join("plugin.json")).unwrap())
                .unwrap();
        assert_eq!(
            manifest["suggestedPrompts"],
            json!(["/gemini-web", "/gemini-web-off", "/gemini-web-effort"])
        );
        assert!(manifest["description"]
            .as_str()
            .unwrap()
            .contains("/gemini-web-new"));

        let agent = std::fs::read_to_string(pdir.join("agents").join("gemini-web.md")).unwrap();
        assert!(agent.contains("conversation_key"), "{agent}");
        assert!(agent.contains("images"), "{agent}");
        assert!(agent.contains("thread_reason"), "{agent}");

        let new_skill =
            std::fs::read_to_string(pdir.join("skills").join("gemini-web-new").join("SKILL.md"))
                .unwrap();
        assert!(new_skill.contains("name: gemini-web-new\n"), "{new_skill}");
        assert!(new_skill.contains("agy gemini-mcp relay new"), "{new_skill}");
        assert!(new_skill.contains("conversation_key"), "{new_skill}");

        let readme = std::fs::read_to_string(pdir.join("README.md")).unwrap();
        assert!(readme.contains("/gemini-web-new"), "{readme}");
        assert!(readme.contains("images"), "{readme}");

        // Staged model_commands excludes base `/gemini-web-new`.
        let st = status_with(cfg, false, None);
        assert_eq!(st.model_commands, ["/gemini-web-carbon", "/gemini-web-new-pro"]);

        // PreInvocation hook treats `/gemini-web-new [prompt]` as context (never model shortcut/effort).
        write_session_state(
            &state_dir,
            "conv-new",
            &RelaySessionState {
                enabled: true,
                account: Some("Profile A".to_string()),
                model: Some("id-carbon".to_string()),
                effort: Some("high".to_string()),
                thread: Some(sample_thread("c_1", "r_1", "rc_1")),
                updated_at_ms: 100,
            },
        )
        .unwrap();

        let expected_ctx = "[TeamProxy Gemini 중계 문맥 | conversation_key=conv-new | enabled=true | account=Profile A | model=id-carbon | effort=high]";
        for input in [
            "/gemini-web-new",
            "/gemini-web-new 새 주제로 이야기하자",
            "/gemini-web-new --effort=ultra 질문",
        ] {
            let payload = json!({
                "conversationId": "conv-new",
                "invocationNum": 0,
                "lastUserInput": input
            })
            .to_string();
            let out = handle_pre_invocation(&state_dir, &payload, None);
            let msg = out["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .unwrap_or_else(|| panic!("{input}: missing context"));
            assert_eq!(msg, expected_ctx, "{input}");
            assert!(!msg.contains("직접 답변하지 말고"), "{input}: {msg}");
        }

        // Normal relayed turn instruction includes conversation_key, images, and `/gemini-web-new`.
        let turn_payload = json!({
            "conversationId": "conv-new",
            "invocationNum": 0,
            "lastUserInput": "이 사진 분석해 줘"
        })
        .to_string();
        let turn_out = handle_pre_invocation(&state_dir, &turn_payload, None);
        let turn_msg = turn_out["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("relay instruction");
        assert!(turn_msg.contains("conversation_key=conv-new"), "{turn_msg}");
        assert!(turn_msg.contains("images"), "{turn_msg}");
        assert!(turn_msg.contains("/gemini-web-new"), "{turn_msg}");
    }

    const FAKE_AGY_SCENARIO_ENV: &str = "TEAMPROXY_FAKE_AGY_SCENARIO";
    const FAKE_AGY_PID_ENV: &str = "TEAMPROXY_FAKE_AGY_PID";
    const FAKE_AGY_GC_EXITED_ENV: &str = "TEAMPROXY_FAKE_AGY_GC_EXITED";

    struct KillTreeOnDrop(Option<u32>);

    impl Drop for KillTreeOnDrop {
        fn drop(&mut self) {
            if let Some(pid) = self.0.take() {
                if teamproxy_platform::is_process_alive(pid) {
                    teamproxy_platform::kill_process_tree(pid);
                }
            }
        }
    }

    #[test]
    fn fake_agy_grandchild_entry() {
        let Some(scenario) = std::env::var_os(FAKE_AGY_SCENARIO_ENV) else {
            return;
        };
        let scenario = scenario.to_string_lossy();
        if scenario == "grandchild_park" {
            if let Some(pid_path) = std::env::var_os(FAKE_AGY_PID_ENV) {
                let _ = std::fs::write(pid_path, std::process::id().to_string());
            }
            let cap = teamproxy_testkit::HANG_GUARD * 2;
            std::thread::park_timeout(cap);
            if let Some(exited_path) = std::env::var_os(FAKE_AGY_GC_EXITED_ENV) {
                let _ = std::fs::write(exited_path, "self-exited");
            }
            std::process::exit(0);
        }
        let pid_path = std::env::var_os(FAKE_AGY_PID_ENV).unwrap();
        let mut gc = std::process::Command::new(std::env::current_exe().unwrap());
        gc.arg("fake_agy_grandchild_entry")
            .env(FAKE_AGY_SCENARIO_ENV, "grandchild_park")
            .env_remove(FAKE_AGY_PID_ENV)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit());
        let mut child = gc.spawn().unwrap();
        std::fs::write(&pid_path, child.id().to_string()).unwrap();
        let _ = child.try_wait();
        if scenario == "exit_with_lingering_grandchild" {
            use std::io::Write as _;
            let mut out = std::io::stdout();
            writeln!(out, "hello-from-agy").unwrap();
            out.flush().unwrap();
            std::process::exit(0);
        }
        let cap = teamproxy_testkit::HANG_GUARD * 2;
        std::thread::park_timeout(cap);
        let _ = child.wait();
        std::process::exit(0);
    }

    #[test]
    fn system_agy_runner_timeout_kills_grandchild_and_bounds_pipe_drain() {
        // The hung child never exits on its own (`HANG_GUARD * 2`), so the runner timeout is a
        // never-happens deadline; if a busy machine fires the shortest deadline before the
        // grandchild records its pid, retry with a longer never-happens bound so the grandchild
        // kill is always verified. The channel wait for the runner thread itself uses `HANG_GUARD`.
        let exe = std::env::current_exe().unwrap();
        let mut checked = false;
        for runner_timeout in [
            teamproxy_testkit::NEVER_HAPPENS,
            teamproxy_testkit::NEVER_HAPPENS * 4,
            teamproxy_testkit::NEVER_HAPPENS * 16,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let pid_file = dir.path().join("gc.pid");
            let mut runner = SystemAgyRunner::with_timeout(exe.clone(), runner_timeout);
            runner.extra_env = vec![
                (FAKE_AGY_SCENARIO_ENV.into(), "timeout_with_grandchild".into()),
                (FAKE_AGY_PID_ENV.into(), pid_file.to_string_lossy().into_owned()),
            ];

            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(runner.run(&["fake_agy_grandchild_entry"]));
            });
            let res = rx.recv_timeout(teamproxy_testkit::HANG_GUARD);
            let gc_pid: Option<u32> = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|s| s.trim().parse().ok());
            let _cleanup = KillTreeOnDrop(gc_pid);
            let res = res.expect("SystemAgyRunner::run hung past HANG_GUARD because grandchild held pipes");
            let err = res.expect_err("timed-out agy must fail").to_string();
            assert!(err.contains("시간이 초과"), "{err}");
            if let Some(pid) = gc_pid {
                teamproxy_testkit::wait_until_blocking("grandchild killed on agy timeout", || {
                    !teamproxy_platform::is_process_alive(pid)
                });
                checked = true;
                break;
            }
        }
        assert!(checked, "grandchild never started within the longest timeout bound");
    }

    #[test]
    fn system_agy_runner_exit_does_not_hang_when_grandchild_holds_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("gc.pid");
        let exited_marker = dir.path().join("gc-self-exited");
        let exe = std::env::current_exe().unwrap();
        let mut runner = SystemAgyRunner::with_timeout(exe, teamproxy_testkit::HANG_GUARD);
        runner.extra_env = vec![
            (FAKE_AGY_SCENARIO_ENV.into(), "exit_with_lingering_grandchild".into()),
            (FAKE_AGY_PID_ENV.into(), pid_file.to_string_lossy().into_owned()),
            (FAKE_AGY_GC_EXITED_ENV.into(), exited_marker.to_string_lossy().into_owned()),
        ];

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(runner.run(&["fake_agy_grandchild_entry"]));
        });
        let res = rx.recv_timeout(teamproxy_testkit::HANG_GUARD);
        let gc_pid: Option<u32> = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|s| s.trim().parse().ok());
        let _cleanup = KillTreeOnDrop(gc_pid);
        let out = res
            .expect("SystemAgyRunner::run hung past HANG_GUARD when grandchild held pipe")
            .expect("SystemAgyRunner::run must succeed when child exits cleanly");
        assert!(out.success);
        assert!(out.stdout.contains("hello-from-agy"), "{:?}", out.stdout);
        let gc_pid = gc_pid.expect("grandchild pid recorded");
        assert!(
            !exited_marker.exists(),
            "grandchild must not have self-exited; runner must return without waiting for pipe EOF"
        );
        teamproxy_testkit::wait_until_blocking("lingering agy grandchild cleaned up", || {
            !teamproxy_platform::is_process_alive(gc_pid)
        });
    }

    #[test]
    fn plugin_op_lock_timeout_exceeds_worst_case_locked_agy_steps() {
        // Worst-case locked sequences (`install_with_models`: validate*2 + install + enable + list;
        // `refresh_if_installed_with`: list + validate*2 + install + list) execute 5 sequential
        // `agy` calls bounded by `DEFAULT_AGY_TIMEOUT`.
        let worst_case = DEFAULT_AGY_TIMEOUT * 5;
        assert!(
            PLUGIN_OP_LOCK_TIMEOUT > worst_case,
            "PLUGIN_OP_LOCK_TIMEOUT ({PLUGIN_OP_LOCK_TIMEOUT:?}) must exceed worst-case 5-step agy run ({worst_case:?})"
        );
    }

    #[test]
    fn corrupted_session_file_error_guides_recovery_and_relay_new_recovers_regular_file_only() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path();
        let state_dir = relay_state_dir(cfg);
        std::fs::create_dir_all(&state_dir).unwrap();

        let broken = session_state_path(&state_dir, "conv-broken");
        std::fs::write(&broken, "{not json").unwrap();

        // 1. Read error names the relative path (never absolute dir) and recovery steps.
        let err = read_session_state(&state_dir, "conv-broken")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("teamproxy/gemini-relay/conv-broken.json"),
            "missing relative path in error: {err}"
        );
        assert!(
            err.contains("relay new") && err.contains("삭제"),
            "missing recovery instructions in error: {err}"
        );
        assert!(
            !err.contains(&cfg.display().to_string()),
            "must not leak absolute config path: {err}"
        );

        // 2. `clear_session_thread` (`relay new`) safely removes the corrupted regular file and
        //    unblocks the conversation.
        let (safe_key, cleared, state) = clear_session_thread(cfg, "conv-broken", 500)
            .expect("relay new must recover corrupted regular session file");
        assert_eq!(safe_key, "conv-broken");
        assert!(cleared);
        assert_eq!(state.thread, None);
        assert!(!broken.exists(), "corrupted regular session file must be removed");
        assert_eq!(read_session_state(&state_dir, "conv-broken").unwrap(), None);

        // 3. A symlinked session file is STILL strictly refused and untouched by `relay new`.
        let target = dir.path().join("outside-target.json");
        std::fs::write(&target, "{not json").unwrap();
        let link = teamproxy_platform::create_multicall_link(&target, &state_dir, "conv-sym.json")
            .unwrap();
        if link.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
            let sym_err = clear_session_thread(cfg, "conv-sym", 600)
                .unwrap_err()
                .to_string();
            assert!(sym_err.contains("심볼릭 링크"), "{sym_err}");
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "{not json");
        }
    }

    #[test]
    fn set_default_on_replaces_on_explicit_flag_preserves_on_empty_and_corrupt_guides_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path();

        // Seed all three options.
        let seeded = set_default_on_with(
            cfg,
            Some("Profile A".into()),
            Some("m-pro".into()),
            Some("deep".into()),
            100,
        )
        .unwrap();
        assert!(seeded.enabled);
        assert_eq!(seeded.account.as_deref(), Some("Profile A"));
        assert_eq!(seeded.model.as_deref(), Some("m-pro"));
        assert_eq!(seeded.effort.as_deref(), Some("deep"));

        // 1) No flags after off -> preserves all saved options.
        let off = set_default_enabled_with(cfg, Some(false), 150).unwrap();
        assert!(!off.enabled);
        assert_eq!(off.account.as_deref(), Some("Profile A"));
        let kept = set_default_on_with(cfg, None, None, None, 200).unwrap();
        assert!(kept.enabled);
        assert_eq!(kept.account.as_deref(), Some("Profile A"));
        assert_eq!(kept.model.as_deref(), Some("m-pro"));
        assert_eq!(kept.effort.as_deref(), Some("deep"));

        // 2) Specifying even one option replaces all three (matching `set_session_on_with`),
        //    so omitted options reset to None (auto).
        let replaced = set_default_on_with(cfg, None, Some("m-chat".into()), None, 300).unwrap();
        assert!(replaced.enabled);
        assert_eq!(replaced.account, None);
        assert_eq!(replaced.model.as_deref(), Some("m-chat"));
        assert_eq!(replaced.effort, None);

        // Specifying `--effort auto` resets account & model back to None (auto).
        let reset_auto = set_default_on_with(cfg, None, None, Some("auto".into()), 350).unwrap();
        assert!(reset_auto.enabled);
        assert_eq!(reset_auto.account, None);
        assert_eq!(reset_auto.model, None);
        assert_eq!(reset_auto.effort.as_deref(), Some("auto"));

        // 3) Corrupt default JSON error includes relative path + recovery guide, never absolute path.
        let def_path = relay_default_path(cfg);
        std::fs::write(&def_path, "{broken default json").unwrap();
        for err in [
            read_default_state(cfg).unwrap_err().to_string(),
            set_default_on_with(cfg, None, None, None, 400)
                .unwrap_err()
                .to_string(),
            set_default_enabled_with(cfg, Some(false), 450)
                .unwrap_err()
                .to_string(),
        ] {
            assert!(
                err.contains("teamproxy/gemini-relay-default.json"),
                "missing relative path: {err}"
            );
            assert!(
                err.contains("삭제") && err.contains("relay default"),
                "missing recovery guidance: {err}"
            );
            assert!(
                !err.contains(&cfg.display().to_string()),
                "must not leak absolute config path: {err}"
            );
        }

        // 4) Deleting the default file and running `relay default on` with no flags starts clean (all None).
        std::fs::remove_file(&def_path).unwrap();
        let fresh = set_default_on_with(cfg, None, None, None, 500).unwrap();
        assert!(fresh.enabled);
        assert_eq!(fresh.account, None);
        assert_eq!(fresh.model, None);
        assert_eq!(fresh.effort, None);
    }
}
