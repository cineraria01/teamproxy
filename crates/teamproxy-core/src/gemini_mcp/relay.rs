//! Antigravity Gemini Web relay mode: stages and manages the `teamproxy-gemini-relay` plugin
//! (subagent `gemini-web`, slash skills `/gemini-web` & `/gemini-web-off`, and a `PreInvocation`
//! hook), stores per-conversation relay state safely under `<config dir>/teamproxy/gemini-relay/`
//! and the global always-relay default at `<config dir>/teamproxy/gemini-relay-default.json`,
//! and implements the `PreInvocation` hook payload handler.
//!
//! All plugin files are materialized at runtime by pure Rust code outside the repository. The
//! plugin intentionally ships **no** `mcp_config.json` and reuses the global `teamproxy-gemini`
//! MCP entry managed by [`super::registration`].

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Plugin directory and manifest name registered with `agy plugin`.
pub const PLUGIN_NAME: &str = "teamproxy-gemini-relay";
/// Subagent name invoked for relayed turns (`agents/gemini-web.md`).
pub const RELAY_AGENT_NAME: &str = "gemini-web";
/// Top-level hook key inside `hooks.json`.
pub const RELAY_HOOK_NAME: &str = "teamproxy-gemini-relay";
/// Filename of the global always-relay default under `<config_dir>/teamproxy/`.
pub const RELAY_DEFAULT_FILENAME: &str = "gemini-relay-default.json";
/// Environment variable that disables the `PreInvocation` relay hook for a single process when
/// set to `off`, `0`, or `false` (ASCII case-insensitive after trimming).
pub const RELAY_ENV: &str = "TEAMPROXY_GEMINI_RELAY";
/// Default timeout for `agy plugin` install/uninstall/validate commands.
pub const DEFAULT_AGY_TIMEOUT: Duration = Duration::from_secs(15);
/// Shorter timeout for read-only `agy plugin list --json` status checks.
pub const STATUS_AGY_TIMEOUT: Duration = Duration::from_secs(5);

const DEFAULT_AGENT_MODEL: &str = "flash_lite";
const FALLBACK_AGENT_MODEL: &str = "flash";
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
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
/// Empty or whitespace-only inputs yield `None`. Short ASCII `[A-Za-z0-9_-]` strings (1..=80
/// bytes) are lowercased as-is; anything else (path separators, dots, whitespace, control
/// characters, non-ASCII, or strings over 80 bytes) is hashed to `k_<first 32 SHA-256 hex chars>`
/// so path traversal is impossible.
pub fn normalize_conversation_key(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s.len() <= 80
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Some(s.to_ascii_lowercase());
    }
    let digest = Sha256::digest(s.as_bytes());
    let hex_digest = hex::encode(digest);
    Some(format!("k_{}", &hex_digest[..32]))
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

fn read_state_file(path: &Path) -> Result<Option<RelaySessionState>> {
    refuse_symlinks(path)?;
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => bail!("중계 상태 파일을 읽지 못했습니다"),
    };
    let state: RelaySessionState = serde_json::from_str(&text).map_err(|e| {
        anyhow!(
            "중계 상태 파일이 올바른 JSON이 아닙니다 ({}행 {}열)",
            e.line(),
            e.column()
        )
    })?;
    Ok(Some(state))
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
    refuse_symlinks(path)?;
    let mut text = serde_json::to_string_pretty(state)
        .map_err(|_| anyhow!("중계 상태를 JSON으로 직렬화하지 못했습니다"))?;
    text.push('\n');
    teamproxy_platform::write_atomic_file(path, text.as_bytes(), true)
        .map_err(|_| anyhow!("중계 상태 파일을 저장하지 못했습니다"))?;
    Ok(())
}

/// Read the saved relay state for `raw_key`. Returns `Ok(None)` when `raw_key` is blank or no
/// state file exists; refuses symlinks and malformed JSON.
pub fn read_session_state(state_dir: &Path, raw_key: &str) -> Result<Option<RelaySessionState>> {
    let Some(safe_key) = normalize_conversation_key(raw_key) else {
        return Ok(None);
    };
    read_state_file(&session_state_path(state_dir, &safe_key))
}

/// Persist `state` for `raw_key` atomically with `0600` permissions under the shared file lock.
/// Returns the normalized safe conversation key on success.
pub fn write_session_state(
    state_dir: &Path,
    raw_key: &str,
    state: &RelaySessionState,
) -> Result<String> {
    let Some(safe_key) = normalize_conversation_key(raw_key) else {
        bail!("대화 키(conversation_key)가 비어 있어 중계 상태를 저장할 수 없습니다.");
    };
    write_state_file(&session_state_path(state_dir, &safe_key), state)?;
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
        "description": "Switch an Antigravity chat to Gemini Web via the global teamproxy-gemini MCP server (/gemini-web and /gemini-web-off).",
        "author": { "name": "TeamProxy" },
        "suggestedPrompts": ["/gemini-web", "/gemini-web-off"],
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

fn render_readme() -> &'static str {
    r#"# TeamProxy Gemini Web Relay

Antigravity 대화에서 전역 `teamproxy-gemini` MCP 서버를 통해 Gemini 웹으로 턴을 중계하는 플러그인입니다.

## Commands

- `/gemini-web` — 현재 대화의 Gemini 웹 중계 모드를 켭니다. 인자를 생략하면 등록된 계정과 모델을 선택해 저장하며, 뒤에 질문을 붙이면 즉시 `gemini-web` 서브에이전트로 전달합니다.
- `/gemini-web-off` — 현재 대화의 Gemini 웹 중계 모드를 끄고 Antigravity가 직접 답변하도록 되돌립니다.

## Notes

- 이 플러그인은 별도의 `mcp_config.json`을 생성하지 않고 전역 `teamproxy-gemini` MCP 서버를 그대로 사용합니다.
- 대화별 상태는 TeamProxy 설정 폴더(`teamproxy/gemini-relay/`)에, 항상 중계 전역 기본값은 `teamproxy/gemini-relay-default.json`에 저장됩니다.
"#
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
3. **작업 전송**: `gemini_task_start(prompt=..., account=..., model=..., effort=..., wait_seconds=25)`로 요청을 보낸다(`auto`이거나 비어 있는 옵션은 생략한다).
4. **완료 대기**: 응답의 `status == "running"`이면 이 서브에이전트 안에서 작업이 끝날 때까지 `gemini_task_status(task_id=..., wait_seconds=25)`로 확인한다.
5. **승인 대기 처리**: `status == "needs_approval"`이면 절대 대신 승인하거나 재전송하지 말고, 사용자에게 Gemini 웹에서 직접 확인하도록 안내한다.
6. **원본 결과 반환**: 완료되면 Gemini 웹의 답변(`text`)과 `mode`, `answered_by`, 가린 계정 표시(있다면 그대로)를 빠짐없이 그대로 반환한다.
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
4. 사용자가 `/gemini-web` 뒤에 바로 질문·작업을 함께 적었으면 `invoke_subagent(TypeName="{RELAY_AGENT_NAME}", ...)`로 즉시 넘겨 Gemini 웹의 답변을 그대로 보여 준다.
5. 질문 없이 켜기만 요청했으면 이 대화의 중계 모드가 켜졌음을 설정과 함께 한 줄로 알린다(끌 때는 `/gemini-web-off`).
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

fn materialize_plugin_with_model(plugin_dir: &Path, exe: &Path, agent_model: &str) -> Result<()> {
    let exe_cmd = validated_exe_command(exe)?;
    let hook_cmd = format!("\"{exe_cmd}\" agy gemini-mcp relay-hook");
    refuse_symlinks(plugin_dir)?;
    refuse_symlinks(&plugin_dir.join("skills"))?;

    let manifest = render_plugin_manifest()?;
    let hooks = render_hooks_json(&hook_cmd)?;
    let readme = render_readme();
    let agent_md = render_agent_md(agent_model);
    let skill_on_md = render_skill_on_md(&exe_cmd);
    let skill_off_md = render_skill_off_md(&exe_cmd);

    write_plugin_file(&plugin_dir.join("plugin.json"), &manifest)?;
    write_plugin_file(&plugin_dir.join("hooks.json"), &hooks)?;
    write_plugin_file(&plugin_dir.join("README.md"), readme)?;
    write_plugin_file(
        &plugin_dir
            .join("agents")
            .join(format!("{RELAY_AGENT_NAME}.md")),
        &agent_md,
    )?;
    write_plugin_file(
        &plugin_dir
            .join("skills")
            .join("gemini-web")
            .join("SKILL.md"),
        &skill_on_md,
    )?;
    write_plugin_file(
        &plugin_dir
            .join("skills")
            .join("gemini-web-off")
            .join("SKILL.md"),
        &skill_off_md,
    )?;
    Ok(())
}

/// Generate all 6 plugin files inside `plugin_dir` using atomic writes. Never writes `mcp_config.json`.
pub fn materialize_plugin(plugin_dir: &Path, exe: &Path) -> Result<()> {
    materialize_plugin_with_model(plugin_dir, exe, DEFAULT_AGENT_MODEL)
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
}

impl SystemAgyRunner {
    pub fn new(bin: PathBuf) -> Self {
        Self {
            bin,
            timeout: DEFAULT_AGY_TIMEOUT,
        }
    }

    pub fn with_timeout(bin: PathBuf, timeout: Duration) -> Self {
        Self { bin, timeout }
    }
}

fn spawn_capped_reader<R: Read + Send + 'static>(
    mut stream: R,
    cap: usize,
) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let room = cap.saturating_sub(out.len());
                    if room > 0 {
                        out.extend_from_slice(&buf[..n.min(room)]);
                    }
                }
            }
        }
        out
    })
}

fn kill_and_reap(
    child: &mut std::process::Child,
    out_handle: Option<std::thread::JoinHandle<Vec<u8>>>,
    err_handle: Option<std::thread::JoinHandle<Vec<u8>>>,
) {
    let _ = child.kill();
    let _ = child.wait();
    if let Some(h) = out_handle {
        let _ = h.join();
    }
    if let Some(h) = err_handle {
        let _ = h.join();
    }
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
        teamproxy_platform::configure_hidden_command(&mut cmd);

        let mut child = cmd
            .spawn()
            .map_err(|_| anyhow!("Antigravity CLI(agy) 실행에 실패했습니다"))?;

        let out_handle = child
            .stdout
            .take()
            .map(|s| spawn_capped_reader(s, MAX_AGY_OUTPUT_BYTES));
        let err_handle = child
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
                        kill_and_reap(&mut child, out_handle, err_handle);
                        bail!("Antigravity CLI(agy) 응답 시간이 초과되어 중단했습니다");
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    std::thread::sleep(AGY_WAIT_POLL.min(remaining));
                }
                Err(_) => {
                    kill_and_reap(&mut child, out_handle, err_handle);
                    bail!("Antigravity CLI(agy) 종료 상태를 확인하지 못했습니다");
                }
            }
        };

        let stdout_bytes = out_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let stderr_bytes = err_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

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

fn parse_plugin_entry(entry: &Value) -> Option<bool> {
    match entry {
        Value::String(name) if name == PLUGIN_NAME => Some(true),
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
            Some(enabled)
        }
        _ => None,
    }
}

fn parse_plugin_list_json(stdout: &str) -> Result<(bool, bool)> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok((false, false));
    }
    let val: Value = serde_json::from_str(trimmed)
        .map_err(|e| anyhow!("플러그인 목록 JSON 형식이 올바르지 않습니다: {e}"))?;
    match &val {
        Value::Array(items) => {
            for item in items {
                if let Some(enabled) = parse_plugin_entry(item) {
                    return Ok((true, enabled));
                }
            }
            Ok((false, false))
        }
        Value::Object(map) => {
            if let Some(items) = map.get("plugins").and_then(Value::as_array) {
                for item in items {
                    if let Some(enabled) = parse_plugin_entry(item) {
                        return Ok((true, enabled));
                    }
                }
                return Ok((false, false));
            }
            if let Some(entry) = map.get(PLUGIN_NAME) {
                let enabled = match entry {
                    Value::Bool(b) => *b,
                    Value::Object(obj) => obj
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or_else(|| {
                            !obj.get("disabled").and_then(Value::as_bool).unwrap_or(false)
                        }),
                    _ => true,
                };
                return Ok((true, enabled));
            }
            Ok((false, false))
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

/// Stage, validate, install, and enable the relay plugin using `runner`.
///
/// If strict validation fails with a `flash_lite` / `model` complaint, re-renders the subagent
/// with `model: flash` and validates once more before failing or installing.
pub fn install_with(
    config_dir: &Path,
    exe: &Path,
    runner: &dyn AgyPluginRunner,
) -> Result<RelayStatus> {
    let dir = plugin_dir(config_dir);
    let dir_str = dir
        .to_str()
        .ok_or_else(|| anyhow!("플러그인 스테이징 경로를 UTF-8로 읽을 수 없습니다"))?;

    materialize_plugin_with_model(&dir, exe, DEFAULT_AGENT_MODEL)?;

    let mut validation = runner.run(&["plugin", "validate", "--strict", "--json", dir_str])?;
    if !validation.success && should_fallback_agent_model(&validation) {
        materialize_plugin_with_model(&dir, exe, FALLBACK_AGENT_MODEL)?;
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

    let enabled = runner.run(&["plugin", "enable", PLUGIN_NAME])?;
    if !enabled.success {
        bail!(
            "Antigravity 플러그인 활성화에 실패했습니다: {}",
            summarize_cmd_output(&enabled)
        );
    }

    Ok(status_with(config_dir, true, Some(runner)))
}

/// Uninstall only our plugin (`teamproxy-gemini-relay`) from Antigravity and remove our staging
/// folder (never following symlinks).
pub fn uninstall_with(config_dir: &Path, runner: &dyn AgyPluginRunner) -> Result<RelayStatus> {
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
) -> RelayStatus {
    RelayStatus {
        plugin_name: PLUGIN_NAME.to_string(),
        agy_available,
        staged,
        installed,
        enabled,
        detail: detail.into(),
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

    if !agy_available {
        return relay_status(false, staged, false, false, "Antigravity CLI(agy)를 찾지 못했습니다");
    }

    let Some(runner) = runner else {
        return relay_status(true, staged, false, false, "Antigravity CLI 실행기를 사용할 수 없습니다");
    };

    let output = match runner.run(&["plugin", "list", "--json"]) {
        Ok(out) => out,
        Err(err) => {
            return relay_status(
                true,
                staged,
                false,
                false,
                format!("Antigravity 플러그인 목록을 확인하지 못했습니다: {err}"),
            );
        }
    };

    if !output.success {
        return relay_status(
            true,
            staged,
            false,
            false,
            format!(
                "Antigravity 플러그인 목록 조회 실패: {}",
                summarize_cmd_output(&output)
            ),
        );
    }

    match parse_plugin_list_json(&output.stdout) {
        Ok((installed, enabled)) => {
            let detail = match (installed, enabled, staged) {
                (true, true, _) => "설치됨 (활성화됨)",
                (true, false, _) => "설치됨 (비활성화됨)",
                (false, _, true) => "플러그인 파일은 준비되었으나 Antigravity에 설치되지 않았습니다",
                (false, _, false) => "설치되지 않음",
            };
            relay_status(true, staged, installed, enabled, detail)
        }
        Err(err) => relay_status(
            true,
            staged,
            false,
            false,
            format!("Antigravity 플러그인 목록을 해석하지 못했습니다: {err}"),
        ),
    }
}

/// Install and enable the relay plugin using the default config dir and detected `agy` binary.
pub fn install(exe: &Path) -> Result<RelayStatus> {
    let Some(bin) = find_agy_bin() else {
        bail!("Antigravity CLI(agy)를 찾지 못했습니다. 먼저 Antigravity CLI를 설치하세요.");
    };
    let runner = SystemAgyRunner::new(bin);
    install_with(&teamproxy_platform::default_config_dir(), exe, &runner)
}

/// Uninstall the relay plugin and remove its staging folder using the default config dir and `agy`.
pub fn uninstall() -> Result<RelayStatus> {
    let Some(bin) = find_agy_bin() else {
        bail!("Antigravity CLI(agy)를 찾지 못했습니다. 먼저 Antigravity CLI를 설치하세요.");
    };
    let runner = SystemAgyRunner::new(bin);
    uninstall_with(&teamproxy_platform::default_config_dir(), &runner)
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

fn is_slash_cmd(lower: &str, cmd: &str) -> bool {
    lower == cmd
        || lower
            .strip_prefix(cmd)
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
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
- 메인 에이전트에서 직접 폴링하지 말고 `{RELAY_AGENT_NAME}` 서브에이전트가 끝날 때까지 기다립니다.\n\
- `needs_approval` 응답이 오면 절대 대신 승인하거나 재전송하지 말고 사용자에게 Gemini 웹에서 직접 확인하도록 안내하세요.\n\
- 중계 모드를 끄려면 사용자가 `/gemini-web-off`를 입력하면 됩니다."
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

    let (effective, from_default) = match read_session_state(state_dir, &safe_key) {
        Ok(Some(session)) => (Some(session), false),
        Ok(None) => {
            let def = default_path
                .and_then(|p| read_state_file(p).ok().flatten())
                .filter(|s| s.enabled);
            let is_def = def.is_some();
            (def, is_def)
        }
        Err(_) => (None, false),
    };
    let lower = last_input.to_ascii_lowercase();

    if is_slash_cmd(&lower, "/gemini-web") || is_slash_cmd(&lower, "/gemini-web-off") {
        return inject_system_message(format_relay_context(
            &safe_key,
            effective.as_ref(),
            from_default,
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
            normalize_conversation_key("  EC33EBF9-0cba_4100  "),
            Some("ec33ebf9-0cba_4100".to_string())
        );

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
            updated_at_ms: 1_700_000_000_000,
        };
        let key = write_session_state(&state_dir, "Conv_ABC-1", &state).unwrap();
        assert_eq!(key, "conv_abc-1");

        let path = session_state_path(&state_dir, &key);
        assert_ne!(teamproxy_platform::file_is_private(&path), Some(false));
        assert!(
            !PathBuf::from(format!("{}.lock", path.display())).exists(),
            "lock must be released"
        );
        assert_eq!(read_session_state(&state_dir, "Conv_ABC-1").unwrap(), Some(state));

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
            json!(["/gemini-web", "/gemini-web-off"])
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
    }

    #[test]
    fn plugin_markdown_frontmatter_keeps_valid_yaml_indentation() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_exe(dir.path());
        let pdir = plugin_dir(dir.path());
        materialize_plugin(&pdir, &exe).unwrap();

        for rel in [
            "agents/gemini-web.md",
            "skills/gemini-web/SKILL.md",
            "skills/gemini-web-off/SKILL.md",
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
            updated_at_ms: 200,
        };
        let default_on = RelaySessionState {
            enabled: true,
            account: Some("def-acc".to_string()),
            model: Some("def-model".to_string()),
            effort: Some("deep".to_string()),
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
}
