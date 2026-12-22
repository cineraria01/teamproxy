//! Antigravity's MCP server list (`~/.gemini/config/mcp_config.json`): register, inspect and
//! remove the `teamproxy-gemini` entry that starts `<teamproxy> agy gemini-mcp serve`, so the
//! Antigravity agent can hand an explicit job to the Gemini web agent. Shared by the CLI
//! (`teamagy gemini-mcp install|status|uninstall`) and the GUI.
//!
//! The entry is the ON/OFF switch: the MCP server checks [`status`] before every browser run, so
//! removing the entry (or Antigravity's `"disabled": true`) lets at most the run under way finish.
//!
//! Ownership: an entry is ours when its `command` is an absolute path whose **whole file name**
//! is a TeamProxy binary that routes to the Agy pool (`teamproxy`, `teamagy`, or their `.exe`)
//! and its `args` are exactly [`SERVE_ARGS`], with no remote address (`url`, `serverUrl`,
//! `httpUrl`) mixed in. It is ON ([`Registration::is_active`]) only when its command is the
//! running binary (links resolved) and `disabled` is absent, `null` or `false` — any other
//! `disabled` value counts as off. Any other field inside our entry (Antigravity's
//! `disabled`, a user's `env`, …) is kept as it is. Anything else under our name is a
//! [`Registration::Conflict`]: never overwritten, never removed, never shown as registered.
//!
//! Writes: lossless for everything that is not `command`/`args` of our entry (serde_json is
//! built without `preserve_order`, so object keys are written back sorted), only when something
//! changes, under the shared config lock, atomic, `0600` (other servers' `env` may carry
//! tokens). Broken JSON and symlinked files or folders are refused, never followed. The entry
//! carries the binary path and fixed arguments only — no key, session, token or env.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Key of our entry under `mcpServers`.
pub const SERVER_NAME: &str = "teamproxy-gemini";
/// Environment variable that replaces the MCP config path (tests always set a temp path).
pub const CONFIG_ENV: &str = "TEAMPROXY_AGY_MCP_CONFIG";
/// Arguments right after the executable (the `agy` pool prefix routes a plain `teamproxy`).
pub const SERVE_ARGS: [&str; 3] = ["agy", "gemini-mcp", "serve"];
/// File names (compared ASCII-case-insensitively) a command of ours may have.
const OWN_FILE_NAMES: [&str; 4] = ["teamproxy", "teamagy", "teamproxy.exe", "teamagy.exe"];
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
/// How many folders above the config file are checked for symlinks (`config`, `.gemini`).
const CHECKED_PARENTS: usize = 2;

/// Antigravity's MCP config under `home`: `<home>/.gemini/config/mcp_config.json`.
pub fn default_config_path(home: &Path) -> PathBuf {
    home.join(".gemini").join("config").join("mcp_config.json")
}

/// `env_override` (non-empty, `~` expanded against `home`) or the default under `home`. Pure —
/// [`config_path`] supplies the real environment.
pub fn resolve_config_path(env_override: Option<&str>, home: &Path) -> PathBuf {
    match env_override.map(str::trim).filter(|v| !v.is_empty()) {
        Some("~") => home.to_path_buf(),
        Some(raw) => match raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
            Some(rest) => home.join(rest),
            None => PathBuf::from(raw),
        },
        None => default_config_path(home),
    }
}

/// The MCP config path for this process (`TEAMPROXY_AGY_MCP_CONFIG`, else the default).
pub fn config_path() -> PathBuf {
    let env = std::env::var(CONFIG_ENV).ok();
    resolve_config_path(env.as_deref(), &teamproxy_platform::home_dir())
}

/// `\\?\C:\…` (what Windows `canonicalize` returns) as the plain `C:\…` a host can spawn.
fn plain_path(exe: &str) -> &str {
    match exe.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest,
        _ => exe,
    }
}

/// An absolute path whose whole file name is one of ours. `/opt/teamproxy.py` and
/// `/tmp/teamagy.sh` are not ours (the extension is part of the name).
pub fn is_own_command(command: &str) -> bool {
    let p = Path::new(command);
    p.is_absolute()
        && p.file_name()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase)
            .is_some_and(|name| OWN_FILE_NAMES.contains(&name.as_str()))
}

/// The `command` written for `exe` (refused unless it is an absolute TeamProxy binary path).
/// Also what a caller shows as "the registered command", so display and file always agree
/// (`\\?\` dropped on Windows).
pub fn command_for(exe: &Path) -> Result<String> {
    let raw = exe
        .to_str()
        .ok_or_else(|| anyhow!("실행 파일 경로를 UTF-8로 읽을 수 없습니다: {}", exe.display()))?;
    let command = plain_path(raw);
    if !is_own_command(command) {
        bail!("TeamProxy 실행 파일(teamproxy·teamagy)의 절대 경로가 아닙니다: {command}");
    }
    Ok(command.to_string())
}

/// What a write did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The file was written.
    Written,
    /// Nothing to change; the file was not touched.
    Unchanged,
}

/// Our entry in the MCP config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Registration {
    /// No file, or no `teamproxy-gemini` entry.
    Missing,
    /// Our entry. `current` = its command is the given binary; `disabled` = Antigravity turned
    /// it off (`"disabled": true`, e.g. `agy mcp disable`).
    Registered { current: bool, disabled: bool },
    /// Something else under our name: left alone. `reason` never quotes the foreign command.
    Conflict { reason: String },
}

impl Registration {
    /// Stable wire name (`missing` / `registered` / `outdated` / `disabled` / `conflict`).
    pub fn key(&self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Registered { disabled: true, .. } => "disabled",
            Self::Registered { current: true, .. } => "registered",
            Self::Registered { current: false, .. } => "outdated",
            Self::Conflict { .. } => "conflict",
        }
    }

    /// Ours and not turned off: the MCP server may send web requests.
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Registered { current: true, disabled: false })
    }

    /// One Korean line for people.
    pub fn label_ko(&self) -> String {
        match self {
            Self::Missing => "등록 안 됨".to_string(),
            Self::Registered { disabled: true, .. } => {
                "등록됨 — Antigravity에서 꺼 둠(또는 Antigravity 설정의 disabled 값이 올바르지 않아 꺼진 것으로 봅니다). Antigravity MCP 설정에서 켜면 다시 씁니다".to_string()
            }
            Self::Registered { current: true, .. } => "등록됨".to_string(),
            Self::Registered { current: false, .. } => {
                "등록됨 — 실행 파일 경로가 지금과 달라 다시 등록하면 고쳐집니다".to_string()
            }
            Self::Conflict { reason } => reason.clone(),
        }
    }
}

fn conflict(detail: &str) -> Registration {
    Registration::Conflict {
        reason: format!(
            "같은 이름({SERVER_NAME})의 MCP 항목이 TeamProxy가 만든 것이 아닙니다({detail}). 바꾸거나 지우지 않았습니다 — Antigravity MCP 설정에서 직접 정리하세요"
        ),
    }
}

/// Is `entry` ours (see the module docs)? `exe_command` = the command this binary writes
/// (`None` when only ownership matters).
fn classify(entry: &Value, exe_command: Option<&str>) -> Registration {
    let Some(obj) = entry.as_object() else {
        return conflict("객체가 아님");
    };
    let Some(command) = obj.get("command").and_then(Value::as_str) else {
        return conflict("command 없음");
    };
    if !is_own_command(command) {
        return conflict("command가 TeamProxy 실행 파일이 아님");
    }
    let args_ours = obj
        .get("args")
        .and_then(Value::as_array)
        .is_some_and(|a| a.len() == SERVE_ARGS.len() && a.iter().zip(SERVE_ARGS).all(|(v, w)| v == w));
    if !args_ours {
        return conflict("args가 다름");
    }
    if let Some(key) = REMOTE_KEYS.iter().find(|k| obj.contains_key(**k)) {
        return conflict(&format!("원격 주소 {key}가 섞여 있음"));
    }
    Registration::Registered {
        current: exe_command.is_some_and(|c| same_binary(command, c)),
        // Anything but a plain `false`/`null` (a string, a number, …) counts as off.
        disabled: !matches!(obj.get("disabled"), None | Some(Value::Null | Value::Bool(false))),
    }
}

/// Fields that make an MCP entry a remote server: never ours, never overwritten.
const REMOTE_KEYS: [&str; 3] = ["url", "serverUrl", "httpUrl"];

/// The same executable: equal paths, or both resolve (links followed, `\\?\` dropped) to one
/// file — `~/.local/bin/teamagy` → the real `teamproxy` is the binary running as that.
fn same_binary(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let resolve = |p: &str| {
        std::fs::canonicalize(p)
            .ok()
            .and_then(|c| c.to_str().map(|s| plain_path(s).to_string()))
    };
    matches!((resolve(a), resolve(b)), (Some(x), Some(y)) if x == y)
}

/// Refuse when `path` or one of its [`CHECKED_PARENTS`] nearest folders is a symlink.
fn refuse_symlinks(path: &Path) -> Result<()> {
    for p in path.ancestors().take(CHECKED_PARENTS + 1) {
        if std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
            bail!(
                "심볼릭 링크라 따라가지 않고 멈췄습니다: {} — 실제 파일·폴더로 바꾼 뒤 다시 하세요",
                p.display()
            );
        }
    }
    Ok(())
}

/// Read the config root. `Ok(None)` = no file; an empty file reads as `{}`. Broken JSON, a
/// non-object root or a non-object `mcpServers` is an error (the file is then never written).
fn read_root(path: &Path) -> Result<Option<Map<String, Value>>> {
    refuse_symlinks(path)?;
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(e).with_context(|| format!("MCP 설정을 읽지 못했습니다: {}", path.display()))
        }
    };
    if text.trim().is_empty() {
        return Ok(Some(Map::new()));
    }
    let value: Value = serde_json::from_str(&text).map_err(|e| {
        anyhow!(
            "MCP 설정이 올바른 JSON이 아니라 건드리지 않았습니다 ({}, {}행 {}열) — 파일을 고친 뒤 다시 하세요",
            path.display(),
            e.line(),
            e.column()
        )
    })?;
    let Value::Object(root) = value else {
        bail!("MCP 설정의 최상위가 JSON 객체가 아니라 건드리지 않았습니다: {}", path.display());
    };
    if root.get("mcpServers").is_some_and(|s| !s.is_object()) {
        bail!("MCP 설정의 mcpServers가 객체가 아니라 건드리지 않았습니다: {}", path.display());
    }
    Ok(Some(root))
}

fn write_root(path: &Path, root: &Map<String, Value>) -> Result<()> {
    refuse_symlinks(path)?;
    let mut text = serde_json::to_string_pretty(root)?;
    text.push('\n');
    teamproxy_platform::write_atomic_file(path, text.as_bytes(), true)
        .with_context(|| format!("MCP 설정을 저장하지 못했습니다: {}", path.display()))
}

fn our_entry(root: &Map<String, Value>) -> Option<&Value> {
    root.get("mcpServers").and_then(Value::as_object).and_then(|s| s.get(SERVER_NAME))
}

/// Where `teamproxy-gemini` stands in the config at `path`, relative to the binary `exe`.
pub fn status(path: &Path, exe: &Path) -> Result<Registration> {
    let command = command_for(exe)?;
    Ok(match read_root(path)? {
        Some(root) => our_entry(&root).map_or(Registration::Missing, |e| classify(e, Some(&command))),
        None => Registration::Missing,
    })
}

/// Register `exe` (or point our existing entry at it). Creates the file and its folders when
/// missing; writes nothing when the entry already names `exe`; keeps every other field of our
/// entry (`disabled` stays as Antigravity set it); refuses a conflict.
pub fn register(path: &Path, exe: &Path) -> Result<Change> {
    let command = command_for(exe)?;
    refuse_symlinks(path)?;
    if let Some(root) = read_root(path)? {
        if let Some(e) = our_entry(&root) {
            match classify(e, Some(&command)) {
                Registration::Registered { current: true, .. } => return Ok(Change::Unchanged),
                Registration::Conflict { reason } => bail!(reason),
                Registration::Missing | Registration::Registered { current: false, .. } => {}
            }
        }
    }
    let _lock = crate::config::acquire_config_lock(path, LOCK_TIMEOUT)?;
    // Read again under the lock: another writer may have changed the file meanwhile.
    let mut root = read_root(path)?.unwrap_or_default();
    let servers = root
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| anyhow!("MCP 설정의 mcpServers가 객체가 아닙니다"))?;
    match servers.get_mut(SERVER_NAME) {
        None => {
            servers.insert(SERVER_NAME.to_string(), json!({ "command": command, "args": SERVE_ARGS }));
        }
        Some(entry) => match classify(entry, Some(&command)) {
            Registration::Registered { current: true, .. } => return Ok(Change::Unchanged),
            Registration::Conflict { reason } => bail!(reason),
            _ => {
                if let Some(obj) = entry.as_object_mut() {
                    obj.insert("command".to_string(), json!(command));
                }
            }
        },
    }
    write_root(path, &root)?;
    Ok(Change::Written)
}

/// Remove `teamproxy-gemini` when it is ours; everything else stays. No file / no entry =
/// `Unchanged` (the file is never created); a conflicting entry is refused.
pub fn unregister(path: &Path) -> Result<Change> {
    match read_root(path)? {
        None => return Ok(Change::Unchanged),
        Some(root) => match our_entry(&root).map(|e| classify(e, None)) {
            None => return Ok(Change::Unchanged),
            Some(Registration::Conflict { reason }) => bail!(reason),
            Some(_) => {}
        },
    }
    let _lock = crate::config::acquire_config_lock(path, LOCK_TIMEOUT)?;
    let Some(mut root) = read_root(path)? else {
        return Ok(Change::Unchanged);
    };
    let Some(servers) = root.get_mut("mcpServers").and_then(Value::as_object_mut) else {
        return Ok(Change::Unchanged);
    };
    match servers.get(SERVER_NAME).map(|e| classify(e, None)) {
        None => return Ok(Change::Unchanged),
        Some(Registration::Conflict { reason }) => bail!(reason),
        Some(_) => {}
    }
    servers.remove(SERVER_NAME);
    write_root(path, &root)?;
    Ok(Change::Written)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn exe(dir: &Path) -> PathBuf {
        dir.join("bin").join("teamproxy")
    }

    fn ours(exe: &Path) -> Value {
        json!({ "command": exe.to_str().unwrap(), "args": SERVE_ARGS })
    }

    fn cfg_path(dir: &Path) -> PathBuf {
        dir.join("gem").join("config").join("mcp_config.json")
    }

    fn put(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn path_defaults_under_home_and_env_overrides_it() {
        let home = Path::new("/h");
        let want = home.join(".gemini").join("config").join("mcp_config.json");
        assert_eq!(default_config_path(home), want);
        assert_eq!(resolve_config_path(None, home), want);
        assert_eq!(resolve_config_path(Some("  "), home), want);
        assert_eq!(resolve_config_path(Some("/tmp/x.json"), home), PathBuf::from("/tmp/x.json"));
        assert_eq!(resolve_config_path(Some("~/m.json"), home), home.join("m.json"));
    }

    #[test]
    fn only_whole_teamproxy_file_names_are_ours() {
        let dir = tempfile::tempdir().unwrap();
        let abs = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        for name in ["teamproxy", "teamagy", "teamproxy.exe", "TeamAgy.EXE"] {
            assert!(is_own_command(&abs(name)), "{name}");
        }
        for name in ["teamproxy.py", "teamagy.sh", "teamproxy.cmd", "teamclaude", "node", "teamproxy-gui"] {
            assert!(!is_own_command(&abs(name)), "{name}");
        }
        assert!(!is_own_command("teamproxy"), "relative paths are not ours");
        assert!(!is_own_command(""));
        assert_eq!(plain_path(r"\\?\C:\bin\teamproxy.exe"), r"C:\bin\teamproxy.exe");
        assert_eq!(plain_path(r"\\?\UNC\srv\teamproxy.exe"), r"\\?\UNC\srv\teamproxy.exe");
        assert_eq!(plain_path("/usr/bin/teamproxy"), "/usr/bin/teamproxy");
    }

    #[test]
    fn register_refuses_a_binary_that_is_not_teamproxy() {
        let dir = tempfile::tempdir().unwrap();
        let path = cfg_path(dir.path());
        for bad in [dir.path().join("teamproxy.py"), dir.path().join("teamclaude"), PathBuf::from("teamproxy")] {
            assert!(register(&path, &bad).is_err(), "{}", bad.display());
            assert!(status(&path, &bad).is_err(), "{}", bad.display());
        }
        assert!(!path.exists(), "nothing written");
    }

    #[test]
    fn register_creates_missing_file_and_folders_with_command_and_args_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = cfg_path(dir.path());
        let exe = exe(dir.path());
        assert_eq!(status(&path, &exe).unwrap(), Registration::Missing);
        assert_eq!(register(&path, &exe).unwrap(), Change::Written);
        assert_eq!(read(&path), json!({ "mcpServers": { SERVER_NAME: ours(&exe) } }));
        let st = status(&path, &exe).unwrap();
        assert_eq!(st, Registration::Registered { current: true, disabled: false });
        assert!(st.is_active());
        assert_eq!(st.key(), "registered");
        assert!(!PathBuf::from(format!("{}.lock", path.display())).exists(), "the lock is released");
    }

    #[test]
    fn the_written_file_is_private_to_its_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = cfg_path(dir.path());
        put(&path, r#"{"mcpServers":{"other":{"command":"/bin/o","env":{"TOKEN":"t"}}}}"#);
        register(&path, &exe(dir.path())).unwrap();
        // Unix: mode 0600 (other servers' env may carry tokens). Windows reports `None`
        // (ACLs, not mode bits).
        assert_ne!(teamproxy_platform::file_is_private(&path), Some(false));
        unregister(&path).unwrap();
        assert_ne!(teamproxy_platform::file_is_private(&path), Some(false));
    }

    #[test]
    fn other_servers_env_and_unknown_fields_keep_their_exact_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = cfg_path(dir.path());
        let exe = exe(dir.path());
        let other = r#"{"args":["-y","@x/srv@1.2.3"],"command":"/usr/bin/npx","disabled":true,"env":{"API_KEY":"sk-é😀\"q\\","N":"0012"},"timeout":18446744073709551615,"ratio":0.125,"note":"한글 메모\n둘째 줄","nested":{"a":[null,true,{"b":-7}]}}"#;
        let top = r#"{"futureField":{"x":[1,2.5,"c"]},"emptyObj":{},"emptyArr":[]}"#;
        put(&path, &format!(r#"{{"mcpServers":{{"other":{other}}},"top":{top}}}"#));
        let canon = |s: &str| serde_json::to_string(&serde_json::from_str::<Value>(s).unwrap()).unwrap();
        for step in ["register", "unregister"] {
            if step == "register" {
                register(&path, &exe).unwrap();
            } else {
                unregister(&path).unwrap();
            }
            let v = read(&path);
            assert_eq!(serde_json::to_string(&v["mcpServers"]["other"]).unwrap(), canon(other), "{step}");
            assert_eq!(serde_json::to_string(&v["top"]).unwrap(), canon(top), "{step}");
        }
    }

    #[test]
    fn a_symlinked_gemini_folder_is_refused_and_left_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let exe = exe(dir.path());
        let real_gemini = dir.path().join("elsewhere");
        let real_file = real_gemini.join("config").join("mcp_config.json");
        put(&real_file, r#"{"mcpServers":{}}"#);
        let home = dir.path().join("home");
        let link = teamproxy_platform::create_multicall_link(&real_gemini, &home, ".gemini").unwrap();
        let path = default_config_path(&home);
        if std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
            for err in [register(&path, &exe).unwrap_err(), unregister(&path).unwrap_err(), status(&path, &exe).unwrap_err()] {
                assert!(err.to_string().contains("심볼릭 링크"), "{err}");
            }
        }
        assert_eq!(std::fs::read_to_string(&real_file).unwrap(), r#"{"mcpServers":{}}"#);
        assert_eq!(std::fs::read_dir(real_gemini.join("config")).unwrap().count(), 1, "no lock or temp file left there");
    }

    #[test]
    fn same_registration_does_not_rewrite_the_file_and_is_repeat_safe() {
        let dir = tempfile::tempdir().unwrap();
        let path = cfg_path(dir.path());
        let exe = exe(dir.path());
        assert_eq!(register(&path, &exe).unwrap(), Change::Written);
        // Trailing blanks the writer would drop if it rewrote the file.
        let marked = format!("{}   \n", std::fs::read_to_string(&path).unwrap());
        std::fs::write(&path, &marked).unwrap();
        for _ in 0..3 {
            assert_eq!(register(&path, &exe).unwrap(), Change::Unchanged);
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), marked);
    }

    #[test]
    fn outdated_entry_is_repointed_and_other_servers_and_fields_survive() {
        let dir = tempfile::tempdir().unwrap();
        let path = cfg_path(dir.path());
        let exe = exe(dir.path());
        let old = dir.path().join("old").join("teamagy");
        let original = json!({
            "mcpServers": {
                "codegraph": {"command": "/bin/cg", "args": ["serve"], "env": {"TOKEN": "t"}, "disabled": true},
                SERVER_NAME: {"command": old.to_str().unwrap(), "args": SERVE_ARGS, "env": {"X": "1"}, "note": [1, 2]}
            },
            "futureField": {"x": [1, 2]}
        });
        put(&path, &serde_json::to_string_pretty(&original).unwrap());
        let st = status(&path, &exe).unwrap();
        assert_eq!(st, Registration::Registered { current: false, disabled: false });
        assert_eq!(st.key(), "outdated");
        assert!(!st.is_active(), "a server started from the old path must not send web requests");
        assert_eq!(register(&path, &exe).unwrap(), Change::Written);
        let v = read(&path);
        assert_eq!(v["mcpServers"]["codegraph"], original["mcpServers"]["codegraph"]);
        assert_eq!(v["futureField"], original["futureField"]);
        let mut want = original["mcpServers"][SERVER_NAME].clone();
        want["command"] = json!(exe.to_str().unwrap());
        assert_eq!(v["mcpServers"][SERVER_NAME], want);
    }

    #[test]
    fn antigravity_disabled_flag_is_kept_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = cfg_path(dir.path());
        let exe = exe(dir.path());
        let mut entry = ours(&exe);
        entry["disabled"] = json!(true);
        let body = serde_json::to_string_pretty(&json!({"mcpServers": {SERVER_NAME: entry}})).unwrap();
        put(&path, &body);
        let st = status(&path, &exe).unwrap();
        assert_eq!(st, Registration::Registered { current: true, disabled: true });
        assert_eq!(st.key(), "disabled");
        assert!(!st.is_active());
        assert!(st.label_ko().contains("Antigravity에서 꺼 둠"));
        assert_eq!(register(&path, &exe).unwrap(), Change::Unchanged, "install never flips disabled");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);

        // Repointing an outdated, disabled entry keeps it disabled.
        let other = exe.with_file_name("teamagy");
        assert_eq!(register(&path, &other).unwrap(), Change::Written);
        assert_eq!(read(&path)["mcpServers"][SERVER_NAME]["disabled"], json!(true));
        assert_eq!(unregister(&path).unwrap(), Change::Written, "our disabled entry can be removed");
    }

    #[test]
    fn only_the_current_binary_enabled_is_active() {
        let p = Path::new("/x/teamproxy");
        assert!(Registration::Registered { current: true, disabled: false }.is_active());
        assert!(!Registration::Registered { current: false, disabled: false }.is_active());
        assert!(!Registration::Registered { current: true, disabled: true }.is_active());
        assert!(!Registration::Missing.is_active());
        assert!(!conflict("x").is_active());
        assert!(is_own_command(p.to_str().unwrap()));
    }

    #[test]
    fn a_link_to_this_binary_is_current_and_not_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real").join("teamproxy");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, b"bin").unwrap();
        let link = teamproxy_platform::create_multicall_link(&real, &dir.path().join("bin"), "teamagy").unwrap();
        let is_link = std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink());
        let path = cfg_path(dir.path());
        let body = serde_json::to_string_pretty(&json!({"mcpServers": {SERVER_NAME: ours(&link)}})).unwrap();
        put(&path, &body);
        let real = std::fs::canonicalize(&real).unwrap();
        if is_link {
            // Windows makes `.cmd` shims (another file), not links: there the shim is not this binary.
            assert_eq!(status(&path, &real).unwrap(), Registration::Registered { current: true, disabled: false });
            assert_eq!(register(&path, &real).unwrap(), Change::Unchanged);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        }
        // A different binary is not current, even with the same file name.
        let other = dir.path().join("other").join("teamproxy");
        assert_eq!(status(&path, &other).unwrap(), Registration::Registered { current: false, disabled: false });
    }

    #[test]
    fn a_disabled_value_of_the_wrong_type_counts_as_off_and_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let exe = exe(dir.path());
        for (i, value) in [json!("true"), json!(1), json!("false"), json!({}), json!([true])].into_iter().enumerate() {
            let path = dir.path().join(format!("d{i}")).join("mcp_config.json");
            let mut entry = ours(&exe);
            entry["disabled"] = value.clone();
            let body = serde_json::to_string_pretty(&json!({"mcpServers": {SERVER_NAME: entry}})).unwrap();
            put(&path, &body);
            let st = status(&path, &exe).unwrap();
            assert!(!st.is_active(), "#{i} {value}: {st:?}");
            assert_eq!(st.key(), "disabled", "#{i}");
            assert!(st.label_ko().contains("값이 올바르지 않아 꺼진 것으로 봅니다"), "#{i}: {}", st.label_ko());
            assert_eq!(register(&path, &exe).unwrap(), Change::Unchanged, "#{i}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body, "#{i} untouched");
        }
        // `null` and `false` are plain "on".
        for value in [Value::Null, json!(false)] {
            let path = dir.path().join("on").join("mcp_config.json");
            let mut entry = ours(&exe);
            entry["disabled"] = value;
            put(&path, &json!({"mcpServers": {SERVER_NAME: entry}}).to_string());
            assert!(status(&path, &exe).unwrap().is_active());
        }
    }

    #[test]
    fn a_remote_address_mixed_into_our_entry_is_a_conflict_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let exe = exe(dir.path());
        for key in ["url", "serverUrl", "httpUrl"] {
            let path = dir.path().join(key).join("mcp_config.json");
            let mut entry = ours(&exe);
            entry[key] = json!("https://example.com/mcp");
            let body = serde_json::to_string_pretty(&json!({"mcpServers": {SERVER_NAME: entry}, "keep": 1})).unwrap();
            put(&path, &body);
            let st = status(&path, &exe).unwrap();
            assert!(matches!(st, Registration::Conflict { .. }), "{key}: {st:?}");
            assert!(!st.is_active());
            assert!(!st.label_ko().contains("example.com"), "{key}");
            assert!(register(&path, &exe).is_err(), "{key}");
            assert!(unregister(&path).is_err(), "{key}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body, "{key} untouched");
        }
    }

    #[test]
    fn a_foreign_entry_under_our_name_is_never_overwritten_removed_or_shown_registered() {
        let dir = tempfile::tempdir().unwrap();
        let exe = exe(dir.path());
        let abs = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        for (i, foreign) in [
            json!({"command": "/usr/bin/node", "args": SERVE_ARGS}),
            json!({"command": abs("teamproxy.py"), "args": SERVE_ARGS}),
            json!({"command": abs("teamagy.sh"), "args": SERVE_ARGS}),
            json!({"command": "teamproxy", "args": SERVE_ARGS}),
            json!({"command": exe.to_str().unwrap(), "args": ["agy", "gemini-mcp", "serve", "--x"]}),
            json!({"command": exe.to_str().unwrap()}),
            json!({"serverUrl": "https://example.com/mcp"}),
            json!("not an object"),
        ]
        .into_iter()
        .enumerate()
        {
            let path = dir.path().join(format!("c{i}")).join("mcp_config.json");
            let body = serde_json::to_string_pretty(&json!({"mcpServers": {SERVER_NAME: foreign}})).unwrap();
            put(&path, &body);
            let st = status(&path, &exe).unwrap();
            assert!(matches!(st, Registration::Conflict { .. }), "#{i}: {st:?}");
            assert_eq!(st.key(), "conflict");
            assert!(!st.is_active());
            let label = st.label_ko();
            assert!(!label.contains("node") && !label.contains(".py") && !label.contains(".sh"), "#{i}: {label}");
            let err = register(&path, &exe).unwrap_err().to_string();
            assert!(err.contains("바꾸거나 지우지 않았습니다"), "#{i}: {err}");
            assert!(unregister(&path).is_err(), "#{i}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body, "#{i} must stay as it was");
        }
    }

    #[test]
    fn unregister_removes_only_our_entry_and_never_creates_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = cfg_path(dir.path());
        let exe = exe(dir.path());
        assert_eq!(unregister(&path).unwrap(), Change::Unchanged, "no file");
        assert!(!path.exists(), "unregister never creates the file");
        put(&path, r#"{"mcpServers":{"other":{"command":"o"}},"keep":1}"#);
        assert_eq!(unregister(&path).unwrap(), Change::Unchanged, "no entry");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), r#"{"mcpServers":{"other":{"command":"o"}},"keep":1}"#);
        register(&path, &exe).unwrap();
        assert_eq!(unregister(&path).unwrap(), Change::Written);
        assert_eq!(read(&path), json!({"mcpServers": {"other": {"command": "o"}}, "keep": 1}));
        assert_eq!(status(&path, &exe).unwrap(), Registration::Missing);
        assert_eq!(unregister(&path).unwrap(), Change::Unchanged, "repeat safe");
    }

    #[test]
    fn broken_or_foreign_shaped_json_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let exe = exe(dir.path());
        for (name, body) in [
            ("broken.json", "{\"mcpServers\": {"),
            ("array.json", "[1,2]"),
            ("servers.json", "{\"mcpServers\": [1]}"),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            let err = register(&path, &exe).unwrap_err().to_string();
            assert!(err.contains("건드리지 않았습니다"), "{name}: {err}");
            assert!(status(&path, &exe).is_err(), "{name}");
            assert!(unregister(&path).is_err(), "{name}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body, "{name} must stay as it was");
        }
    }

    #[test]
    fn empty_file_reads_as_an_empty_object() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp_config.json");
        std::fs::write(&path, "  \n").unwrap();
        let exe = exe(dir.path());
        assert_eq!(status(&path, &exe).unwrap(), Registration::Missing);
        assert_eq!(register(&path, &exe).unwrap(), Change::Written);
        assert_eq!(status(&path, &exe).unwrap(), Registration::Registered { current: true, disabled: false });
    }

    #[test]
    fn symlinked_files_and_folders_are_refused_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let exe = exe(dir.path());
        let real_dir = dir.path().join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let real_file = real_dir.join("mcp_config.json");
        std::fs::write(&real_file, "{}").unwrap();
        let sibling = real_dir.join("other.json");
        std::fs::write(&sibling, "{\"a\":1}").unwrap();

        let links = dir.path().join("links");
        let link_file = teamproxy_platform::create_multicall_link(&real_file, &links, "link_file").unwrap();
        let link_dir = teamproxy_platform::create_multicall_link(&real_dir, &links, "link_dir").unwrap();
        let is_link = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
        // Windows makes `.cmd` shims instead of symlinks; there these paths are plain files and
        // folders, which the other tests cover — the target must stay untouched either way.
        for path in [link_file.clone(), link_dir.join("mcp_config.json")] {
            if is_link(&link_file) {
                let err = register(&path, &exe).unwrap_err().to_string();
                assert!(err.contains("심볼릭 링크"), "{}: {err}", path.display());
                assert!(unregister(&path).is_err());
                assert!(status(&path, &exe).is_err());
            }
        }
        assert_eq!(std::fs::read_to_string(&real_file).unwrap(), "{}", "the target is untouched");
        assert_eq!(std::fs::read_to_string(&sibling).unwrap(), "{\"a\":1}");
    }

    #[test]
    fn concurrent_register_and_unregister_preserve_other_servers_and_valid_json() {
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().unwrap();
        let path = cfg_path(dir.path());
        let exe = exe(dir.path());
        let other_entry = json!({
            "command": "/usr/local/bin/other-mcp",
            "args": ["--serve"],
            "env": { "API_TOKEN": "keep-this-token-intact" }
        });
        let extra = json!({ "keep": true, "nested": [1, 2, 3] });
        put(
            &path,
            &serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "other-mcp": other_entry
                },
                "extraSetting": extra
            }))
            .unwrap(),
        );

        let workers = 6;
        let rounds = 8;
        let barrier = Arc::new(Barrier::new(workers));
        let mut handles = Vec::with_capacity(workers);
        for idx in 0..workers {
            let p = path.clone();
            let e = exe.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                for r in 0..rounds {
                    if (idx + r) % 2 == 0 {
                        register(&p, &e).expect("concurrent register must succeed");
                    } else {
                        unregister(&p).expect("concurrent unregister must succeed");
                    }
                }
            }));
        }
        for h in handles {
            h.join().expect("worker thread must not panic");
        }

        let raw = std::fs::read_to_string(&path).expect("config file must remain readable");
        let parsed: Value = serde_json::from_str(&raw).expect("config file must remain valid JSON");
        assert_eq!(parsed["mcpServers"]["other-mcp"], other_entry);
        assert_eq!(parsed["extraSetting"], extra);
        let st = status(&path, &exe).expect("status must parse after concurrent contention");
        let has_ours = parsed["mcpServers"].get(SERVER_NAME).is_some();
        assert_eq!(
            st,
            if has_ours {
                Registration::Registered { current: true, disabled: false }
            } else {
                Registration::Missing
            }
        );
    }
}
