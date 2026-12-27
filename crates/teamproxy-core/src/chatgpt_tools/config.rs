//! The state folder: switch, allowed folders, tunnel ID (`config.json`), the tunnel's API key
//! (`runtime.key`), and what the removed Dot mode left behind.

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

use super::owner;
use crate::config::{get_config_path, PoolKind, TeamProxyConfig};

/// Environment override pointing to an explicit state folder.
pub const STATE_DIR_ENV: &str = "TEAMPROXY_CODEX_DOT_DIR";
pub const DEFAULT_CONTROL_PLANE_URL: &str = "https://api.openai.com";

const LOCK_FILENAME: &str = "state.lock";
/// Folder of the removed Dot mode's conversations. The owner pin lives in it and is kept.
pub(super) const LEGACY_SPOOL_DIRNAME: &str = "spool";
/// Other files only the removed Dot mode wrote.
const LEGACY_FILES: &[&str] = &["ego-status.json", "ego-run.lock", "tunnel.yaml"];

/// One folder the user allowed ChatGPT to look at. `path` is the real path of a git repository's
/// top folder; ChatGPT only ever learns `name`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AllowedFolder {
    pub name: String,
    pub path: PathBuf,
}

/// `config.json` of the state folder. The Dot mode kept its settings in the same file: its
/// `enabled` and other fields stay untouched in `extra` and mean nothing here.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ToolsConfig {
    #[serde(default)]
    pub tools_enabled: bool,
    /// Whether ChatGPT may also hand over work (`tasks/`). Counts only while the tools are on.
    #[serde(default)]
    pub tasks_enabled: bool,
    #[serde(default)]
    pub folders: Vec<AllowedFolder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_plane_base_url: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ToolsConfig {
    pub fn tunnel_id(&self) -> Option<&str> {
        non_empty(self.tunnel_id.as_deref())
    }

    pub fn organization_id(&self) -> Option<&str> {
        non_empty(self.organization_id.as_deref())
    }

    pub fn control_plane_url(&self) -> &str {
        non_empty(self.control_plane_base_url.as_deref()).unwrap_or(DEFAULT_CONTROL_PLANE_URL)
    }
}

fn non_empty(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

/// The state folder of the pool config at `config_path`.
///
/// - `dotDir` in the pool config wins, then [`STATE_DIR_ENV`].
/// - A config other than the default one gets a `<name>.dot` folder beside it, so a second server
///   never touches the user's own state.
/// - Otherwise `<config dir>/teamproxy/codex-dot`. The names are the Dot mode's: the tunnel ID,
///   API key and owner pin saved there keep working.
pub fn resolve_state_dir(cfg: Option<&TeamProxyConfig>, config_path: Option<&Path>) -> PathBuf {
    if let Some(explicit) = non_empty(cfg.and_then(|c| c.extra.get("dotDir")).and_then(Value::as_str)) {
        return teamproxy_platform::expand_tilde(explicit);
    }
    if let Some(env_dir) = std::env::var_os(STATE_DIR_ENV).filter(|v| !v.is_empty()) {
        return teamproxy_platform::expand_tilde(&env_dir.to_string_lossy());
    }
    if let Some(path) = config_path.filter(|p| *p != get_config_path(Some(PoolKind::Codex))) {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("teamcodex");
        return path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("{stem}.dot"));
    }
    teamproxy_platform::default_config_dir()
        .join("teamproxy")
        .join("codex-dot")
}

pub fn config_path(dir: &Path) -> PathBuf {
    dir.join("config.json")
}

fn api_key_path(dir: &Path) -> PathBuf {
    dir.join("runtime.key")
}

/// Read `config.json`. No file yet is the default (off, no folder); a file that cannot be read or
/// understood is an error, which every caller must treat as off.
pub fn load(dir: &Path) -> Result<ToolsConfig> {
    let path = config_path(dir);
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ToolsConfig::default()),
        Err(e) => bail!("설정을 읽지 못했습니다({}): {e}", path.display()),
    };
    serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text))
        .map_err(|e| anyhow!("설정 형식이 잘못됐습니다({}): {e}", path.display()))
}

/// Run `f` while no other process or thread changes this state folder.
pub(super) fn with_state_lock<T>(dir: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    teamproxy_platform::create_private_dir_all(dir)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(LOCK_FILENAME))?;
    lock.lock()?;
    f()
}

pub(super) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    teamproxy_platform::write_atomic_file(path, &bytes, true)
}

/// Change `config.json` (0600). An unreadable file is an error and stays as it is.
pub fn update(dir: &Path, change: impl FnOnce(&mut ToolsConfig) -> Result<()>) -> Result<ToolsConfig> {
    with_state_lock(dir, || {
        let mut cfg = load(dir)?;
        change(&mut cfg)?;
        write_json(&config_path(dir), &cfg)?;
        Ok(cfg)
    })
}

/// Turn the tools on or off. Off also ends a pairing window that is still open.
pub fn set_enabled(dir: &Path, enabled: bool) -> Result<ToolsConfig> {
    if !enabled {
        owner::close_pairing(dir)?;
    }
    update(dir, |cfg| {
        cfg.tools_enabled = enabled;
        Ok(())
    })
}

/// Let ChatGPT hand over work, or stop that: a task at work is ended within a second or so.
pub fn set_tasks_enabled(dir: &Path, enabled: bool) -> Result<ToolsConfig> {
    update(dir, |cfg| {
        cfg.tasks_enabled = enabled;
        Ok(())
    })
}

/// Save an OpenAI tunnel ID (`tunnel_…`). Only characters that keep it one URL path segment.
pub fn set_tunnel_id(dir: &Path, raw: &str) -> Result<()> {
    let id = raw.trim();
    if id.is_empty()
        || id.len() > 160
        || !id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        bail!("터널 ID 형식이 올바르지 않습니다(영문·숫자·_·-만).");
    }
    update(dir, |cfg| {
        cfg.tunnel_id = Some(id.to_string());
        Ok(())
    })?;
    Ok(())
}

/// Save the tunnel's API key (Tunnels Read + Use) in its own 0600 file.
pub fn set_api_key(dir: &Path, raw: &str) -> Result<()> {
    let key = raw.trim();
    if key.is_empty() || key.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("API 키가 비었거나 공백·제어 문자가 들어 있습니다.");
    }
    teamproxy_platform::create_private_dir_all(dir)?;
    teamproxy_platform::write_atomic_file(&api_key_path(dir), format!("{key}\n").as_bytes(), true)
}

/// The tunnel's API key, for the poller only (never shown or logged).
pub fn read_api_key(dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(api_key_path(dir)).ok()?;
    non_empty(Some(&raw)).map(str::to_string)
}

/// Allow the git repository whose top folder is `raw`. Returns the added entry.
pub async fn add_folder(dir: &Path, raw: &Path) -> Result<AllowedFolder> {
    let real = fs::canonicalize(raw).map_err(|e| anyhow!("폴더를 찾을 수 없습니다({}): {e}", raw.display()))?;
    let path = teamproxy_platform::strip_windows_verbatim(&real);
    super::git::tracked_files(&path, std::time::Duration::from_secs(60))
        .await
        .map_err(|_| {
            anyhow!(
                "git 저장소의 맨 위 폴더만 더할 수 있습니다(git이 추적하는 파일만 보여 주기 때문): {}",
                path.display()
            )
        })?;
    let base = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.chars().any(char::is_control))
        .ok_or_else(|| anyhow!("폴더 이름을 쓸 수 없습니다: {}", path.display()))?
        .to_string();
    let mut added = None;
    update(dir, |cfg| {
        if cfg.folders.iter().any(|f| f.path == path) {
            bail!("이미 허용한 폴더입니다: {}", path.display());
        }
        let taken = |name: &str| cfg.folders.iter().any(|f| f.name == name);
        let mut name = base.clone();
        let mut n = 2;
        while taken(&name) {
            name = format!("{base}-{n}");
            n += 1;
        }
        let folder = AllowedFolder { name, path: path.clone() };
        cfg.folders.push(folder.clone());
        added = Some(folder);
        Ok(())
    })?;
    added.ok_or_else(|| anyhow!("폴더를 더하지 못했습니다."))
}

/// Stop allowing a folder, named by its path (also when it no longer exists) or its name.
pub fn remove_folder(dir: &Path, raw: &str) -> Result<AllowedFolder> {
    let given = teamproxy_platform::expand_tilde(raw);
    let real = fs::canonicalize(&given).map(|p| teamproxy_platform::strip_windows_verbatim(&p));
    let mut removed = None;
    update(dir, |cfg| {
        let at = cfg
            .folders
            .iter()
            .position(|f| f.path == given || real.as_ref().is_ok_and(|r| *r == f.path))
            .or_else(|| cfg.folders.iter().position(|f| f.name == raw))
            .ok_or_else(|| anyhow!("허용한 폴더가 아닙니다: {raw}"))?;
        removed = Some(cfg.folders.remove(at));
        Ok(())
    })?;
    removed.ok_or_else(|| anyhow!("폴더를 빼지 못했습니다."))
}

/// What the removed Dot mode left in the state folder: every entry of its conversation folder
/// except the owner pin, and its own files. Links are named, never followed.
fn legacy_entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let spool = dir.join(LEGACY_SPOOL_DIRNAME);
    let mut out = Vec::new();
    match fs::symlink_metadata(&spool) {
        Ok(meta) if meta.is_dir() => {
            for entry in fs::read_dir(&spool)? {
                let path = entry?.path();
                if path != owner::owner_path(dir) {
                    out.push(path);
                }
            }
        }
        Ok(_) => bail!("옛 기록 폴더가 폴더가 아닙니다: {}", spool.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    out.extend(
        LEGACY_FILES
            .iter()
            .map(|name| dir.join(name))
            .filter(|p| p.symlink_metadata().is_ok()),
    );
    Ok(out)
}

fn size_on_disk(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    fs::read_dir(path)
        .map(|entries| entries.flatten().map(|e| size_on_disk(&e.path())).sum())
        .unwrap_or(0)
}

/// Bytes of old Dot data still on disk (conversations and its own files, not the owner pin).
pub fn legacy_data_bytes(dir: &Path) -> Result<u64> {
    Ok(legacy_entries(dir)?.iter().map(|p| size_on_disk(p)).sum())
}

/// Delete the old Dot data and return how many bytes went. The owner pin stays.
pub fn clear_legacy_data(dir: &Path) -> Result<u64> {
    let mut freed = 0;
    for path in legacy_entries(dir)? {
        let size = size_on_disk(&path);
        if fs::symlink_metadata(&path)?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
        freed += size;
    }
    Ok(freed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_non_default_config_keeps_its_state_beside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let custom = tmp.path().join("test-codex.json");
        assert_eq!(resolve_state_dir(None, Some(&custom)), tmp.path().join("test-codex.dot"));
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        let chosen = tmp.path().join("chosen").to_string_lossy().into_owned();
        cfg.extra.insert("dotDir".into(), Value::String(chosen.clone()));
        assert_eq!(resolve_state_dir(Some(&cfg), Some(&custom)), PathBuf::from(chosen));
    }
}
