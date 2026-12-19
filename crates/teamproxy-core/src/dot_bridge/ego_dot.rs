//! Zero-setup ChatGPT Dot transport over the user's signed-in EGO browser (`https://chatgpt.com/dots/<id>`).
//!
//! When `DotTransportMode::Ego` (the default) is active, `teamcodex` needs zero Tunnel IDs, zero
//! OpenAI Platform API keys, zero ChatGPT Connectors registration, zero bootstrap prompts, and zero
//! `tunnel-client` binaries: checking "ChatGPT Dot 연동 사용" immediately sends turns through an
//! isolated Agent-owned EGO TaskSpace (`"TeamProxy ChatGPT Dot"`) while never reading or storing
//! cookies, tokens, or raw email addresses on disk.

use anyhow::{anyhow, bail, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

#[cfg(not(test))]
use super::config::default_dot_dir;
use super::redact::redact_for_dot;
use super::spool::{
    DotToolCall, DotToolSchema, DotTurnReply, MAX_DOT_REPLY_CHARS, MAX_TOOL_CALLS_PER_TURN,
};
use crate::config::now_ms;

pub const DOT_EGO_SPACE_NAME: &str = "TeamProxy ChatGPT Dot";
pub const CHATGPT_HOME_URL: &str = "https://chatgpt.com/";
const EGO_STATUS_FILENAME: &str = "ego-status.json";
const INPUT_SLOT: &str = "__TEAMPROXY_DOT_EGO_INPUT__";
const RESULT_MARK_PREFIX: &str = "TEAMPROXY_DOT_EGO_RESULT:";
const MAX_STREAM_BYTES: u64 = 16 * 1024 * 1024;
const PROBE_RUN_LIMIT: Duration = Duration::from_secs(45);
const START_SLACK: Duration = Duration::from_secs(20);
const RUN_LOCK_POLL: Duration = Duration::from_millis(100);

/// Serializes `ego-browser nodejs` invocations inside this process.
static DOT_EGO_PROCESS_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Public, secret-free cached EGO ChatGPT Dot connection snapshot (`<dot_dir>/ego-status.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EgoDotStatus {
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub masked_email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

pub fn ego_status_path(dot_dir: &Path) -> PathBuf {
    dot_dir.join(EGO_STATUS_FILENAME)
}

pub fn load_ego_dot_status(dot_dir: &Path) -> EgoDotStatus {
    let path = ego_status_path(dot_dir);
    let Ok(raw) = fs::read_to_string(&path) else {
        return EgoDotStatus::default();
    };
    serde_json::from_str(raw.strip_prefix('\u{feff}').unwrap_or(&raw)).unwrap_or_default()
}

pub fn save_ego_dot_status(dot_dir: &Path, status: &EgoDotStatus) -> Result<()> {
    teamproxy_platform::create_private_dir_all(dot_dir)?;
    let mut bytes = serde_json::to_vec_pretty(status)?;
    bytes.push(b'\n');
    teamproxy_platform::write_atomic_file(&ego_status_path(dot_dir), &bytes, true)?;
    Ok(())
}

fn ego_lock_path_for(dot_dir: &Path) -> PathBuf {
    #[cfg(test)]
    {
        dot_dir.join("ego-run.lock")
    }
    #[cfg(not(test))]
    {
        if dot_dir == default_dot_dir() {
            // Share the machine-wide EGO browser lock with `gemini_mcp` so two features never drive
            // `ego-browser nodejs` concurrently on the same user profile.
            teamproxy_platform::default_config_dir()
                .join("teamproxy")
                .join("locks")
                .join("gemini-ego.lock")
        } else {
            dot_dir.join("ego-run.lock")
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DotEgoScriptInput<'a> {
    op: &'a str,
    nonce: &'a str,
    space_base: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    preferred_profile_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_text: Option<&'a str>,
    timeout_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum DotEgoScriptOutput {
    ProbeOk {
        #[serde(default)]
        profile_id: Option<String>,
        #[serde(default)]
        profile_name: Option<String>,
        #[serde(default)]
        masked_email: Option<String>,
        #[serde(default)]
        plan: Option<String>,
    },
    TurnOk {
        reply_text: String,
        #[serde(default)]
        profile_id: Option<String>,
        #[serde(default)]
        profile_name: Option<String>,
        #[serde(default)]
        masked_email: Option<String>,
        #[serde(default)]
        plan: Option<String>,
    },
    NeedsLogin,
    DotUnavailable,
    SpaceInUse,
    HandedOff,
    Timeout,
    Error {
        #[serde(default)]
        message: String,
    },
}

fn random_nonce_hex() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn build_dot_ego_script(input: &DotEgoScriptInput<'_>) -> Result<(String, String)> {
    let encoded = STANDARD.encode(serde_json::to_vec(input)?);
    let script = DOT_EGO_SCRIPT.replacen(INPUT_SLOT, &encoded, 1);
    let expected_mark = format!("{RESULT_MARK_PREFIX}{} ", input.nonce);
    Ok((script, expected_mark))
}

struct ChildTreeGuard {
    child: tokio::process::Child,
    pid: Option<u32>,
}

impl ChildTreeGuard {
    fn new(child: tokio::process::Child) -> Self {
        let pid = child.id();
        Self { child, pid }
    }

    fn kill_tree(&mut self) {
        if let Some(pid) = self.pid.take() {
            teamproxy_platform::kill_process_tree(pid);
        }
        let _ = self.child.start_kill();
    }

    fn disarm(&mut self) {
        self.pid = None;
    }
}

impl Drop for ChildTreeGuard {
    fn drop(&mut self) {
        self.kill_tree();
    }
}

async fn acquire_machine_lock(
    lock_path: &Path,
    wait_limit: Duration,
) -> Result<teamproxy_platform::PrivateFileLock> {
    if let Some(parent) = lock_path.parent() {
        if parent
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            bail!("EGO 실행 잠금 폴더가 심볼릭 링크여서 거부했습니다: {}", parent.display());
        }
        teamproxy_platform::create_private_dir_all(parent)?;
    }
    let deadline = tokio::time::Instant::now() + wait_limit;
    loop {
        match teamproxy_platform::try_lock_private_file(lock_path) {
            Ok(Some(held)) => return Ok(held),
            Ok(None) => {}
            Err(e) => bail!("EGO 실행 잠금 파일을 열지 못했습니다: {e}"),
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            bail!("다른 EGO 브라우저 작업이 진행 중이어서 대기 시간이 초과되었습니다.");
        }
        tokio::time::sleep(RUN_LOCK_POLL.min(deadline - now)).await;
    }
}

async fn read_until_mark<R: tokio::io::AsyncRead + Unpin>(
    stream: Option<R>,
    max_bytes: u64,
    expected_mark: &str,
) -> Result<Option<DotEgoScriptOutput>> {
    let Some(stream) = stream else {
        return Ok(None);
    };
    let mut reader = BufReader::new(stream.take(max_bytes)).lines();
    while let Some(line) = reader.next_line().await? {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(expected_mark) {
            let parsed: DotEgoScriptOutput = serde_json::from_str(rest)
                .map_err(|e| anyhow!("EGO 결과 JSON 파싱 실패: {e}"))?;
            return Ok(Some(parsed));
        }
    }
    Ok(None)
}

async fn run_ego_script(
    ego_bin: &Path,
    dot_dir: &Path,
    input: &DotEgoScriptInput<'_>,
    run_limit: Duration,
) -> Result<DotEgoScriptOutput> {
    let (script, expected_mark) = build_dot_ego_script(input)?;
    let _proc_guard = tokio::time::timeout(run_limit, DOT_EGO_PROCESS_MUTEX.lock())
        .await
        .map_err(|_| anyhow!("이전 EGO 브라우저 요청이 아직 끝나지 않아 대기 시간이 초과되었습니다."))?;
    let lock_path = ego_lock_path_for(dot_dir);
    let _file_guard = acquire_machine_lock(&lock_path, run_limit).await?;

    let mut cmd = tokio::process::Command::new(ego_bin);
    cmd.arg("nodejs")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    teamproxy_platform::configure_isolated_process_group(cmd.as_std_mut());
    teamproxy_platform::configure_hidden_tokio_command(&mut cmd);

    let child = cmd.spawn().map_err(|e| {
        anyhow!(
            "EGO 브라우저 실행 실패({}): {e}",
            ego_bin.display()
        )
    })?;
    let mut guard = ChildTreeGuard::new(child);
    let stdin = guard.child.stdin.take();
    let stdout = guard.child.stdout.take();
    let stderr = guard.child.stderr.take();

    let io_fut = async {
        let write_fut = async {
            if let Some(mut sin) = stdin {
                let _ = sin.write_all(script.as_bytes()).await;
                let _ = sin.shutdown().await;
            }
        };
        let mut write_pin = std::pin::pin!(write_fut);
        let mut write_done = false;
        let mut out_pin =
            std::pin::pin!(read_until_mark(stdout, MAX_STREAM_BYTES, &expected_mark));
        let mut out_done = false;
        let mut err_pin =
            std::pin::pin!(read_until_mark(stderr, MAX_STREAM_BYTES, &expected_mark));
        let mut err_done = false;

        loop {
            tokio::select! {
                _ = &mut write_pin, if !write_done => {
                    write_done = true;
                }
                res = &mut out_pin, if !out_done => {
                    match res? {
                        Some(v) => return Ok::<_, anyhow::Error>(Some(v)),
                        None => {
                            out_done = true;
                            if err_done {
                                return Ok(None);
                            }
                        }
                    }
                }
                res = &mut err_pin, if !err_done => {
                    match res? {
                        Some(v) => return Ok(Some(v)),
                        None => {
                            err_done = true;
                            if out_done {
                                return Ok(None);
                            }
                        }
                    }
                }
            }
        }
    };

    match tokio::time::timeout(run_limit, io_fut).await {
        Ok(Ok(Some(out))) => {
            if tokio::time::timeout(Duration::from_secs(2), guard.child.wait())
                .await
                .is_ok()
            {
                guard.disarm();
            } else {
                guard.kill_tree();
            }
            Ok(out)
        }
        Ok(Ok(None)) => {
            guard.kill_tree();
            bail!("EGO 브라우저에서 응답을 받지 못했습니다. EGO 앱이 실행 중인지 확인하세요.")
        }
        Ok(Err(e)) => {
            guard.kill_tree();
            Err(e)
        }
        Err(_) => {
            guard.kill_tree();
            Ok(DotEgoScriptOutput::Timeout)
        }
    }
}

fn translate_script_error(out: DotEgoScriptOutput) -> anyhow::Error {
    match out {
        DotEgoScriptOutput::NeedsLogin => anyhow!(
            "EGO 브라우저에서 ChatGPT 로그인이 필요합니다. EGO에서 https://chatgpt.com 에 로그인한 뒤 다시 시도하세요."
        ),
        DotEgoScriptOutput::DotUnavailable => anyhow!(
            "로그인된 ChatGPT 계정에서 활성화된 Dot을 찾지 못했습니다(ChatGPT Plus/Pro에서 Dot을 먼저 켜 주세요)."
        ),
        DotEgoScriptOutput::SpaceInUse => anyhow!(
            "EGO 브라우저의 「TeamProxy ChatGPT Dot」 작업 공간 이름이 이미 사용자 탭에서 사용 중입니다."
        ),
        DotEgoScriptOutput::HandedOff => anyhow!(
            "EGO 브라우저의 「TeamProxy ChatGPT Dot」 작업 공간이 사용자 제어 상태입니다."
        ),
        DotEgoScriptOutput::Timeout => anyhow!(
            "EGO 브라우저 ChatGPT Dot 응답 대기 시간이 초과되었습니다."
        ),
        DotEgoScriptOutput::Error { message } => {
            let clean = message.trim();
            if clean.is_empty() {
                anyhow!("EGO 브라우저 ChatGPT Dot 작업 중 오류가 발생했습니다.")
            } else {
                anyhow!("EGO 브라우저 ChatGPT Dot 오류: {clean}")
            }
        }
        DotEgoScriptOutput::ProbeOk { .. } | DotEgoScriptOutput::TurnOk { .. } => {
            anyhow!("예기치 않은 EGO 응답 형식입니다.")
        }
    }
}

fn normalize_plan_label(raw: Option<String>) -> Option<String> {
    let trimmed = raw?.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    Some(
        match trimmed.as_str() {
            "chatgptpro" | "pro" => "Pro",
            "chatgptplus" | "plus" => "Plus",
            "chatgptteam" | "team" => "Team",
            "chatgptenterprise" | "enterprise" => "Enterprise",
            "chatgptbusiness" | "business" => "Business",
            other => return Some(other.to_string()),
        }
        .to_string(),
    )
}

/// Probe the installed EGO browser for a signed-in ChatGPT Dot session, persisting the secret-free
/// result to `<dot_dir>/ego-status.json`.
pub async fn probe_ego_dot(
    dot_dir: &Path,
    preferred_profile_id: Option<&str>,
) -> Result<EgoDotStatus> {
    let Some(ego_bin) = teamproxy_platform::find_ego_browser() else {
        let err_msg = "EGO 브라우저(ego-browser)가 설치되어 있지 않습니다.".to_string();
        let st = EgoDotStatus {
            ready: false,
            checked_at_ms: Some(now_ms()),
            last_error: Some(err_msg.clone()),
            ..EgoDotStatus::default()
        };
        let _ = save_ego_dot_status(dot_dir, &st);
        bail!("{err_msg}");
    };
    probe_ego_dot_with_bin(&ego_bin, dot_dir, preferred_profile_id).await
}

pub async fn probe_ego_dot_with_bin(
    ego_bin: &Path,
    dot_dir: &Path,
    preferred_profile_id: Option<&str>,
) -> Result<EgoDotStatus> {
    let nonce = random_nonce_hex();
    let input = DotEgoScriptInput {
        op: "probe",
        nonce: &nonce,
        space_base: DOT_EGO_SPACE_NAME,
        preferred_profile_id,
        prompt_text: None,
        timeout_ms: 30_000,
    };
    match run_ego_script(ego_bin, dot_dir, &input, PROBE_RUN_LIMIT).await {
        Ok(DotEgoScriptOutput::ProbeOk {
            profile_id,
            profile_name,
            masked_email,
            plan,
        }) => {
            let st = EgoDotStatus {
                ready: true,
                profile_id,
                profile_name,
                masked_email,
                plan: normalize_plan_label(plan),
                checked_at_ms: Some(now_ms()),
                last_error: None,
            };
            let _ = save_ego_dot_status(dot_dir, &st);
            Ok(st)
        }
        Ok(other) => {
            let err = translate_script_error(other);
            let mut st = load_ego_dot_status(dot_dir);
            st.ready = false;
            st.checked_at_ms = Some(now_ms());
            st.last_error = Some(err.to_string());
            let _ = save_ego_dot_status(dot_dir, &st);
            Err(err)
        }
        Err(err) => {
            let mut st = load_ego_dot_status(dot_dir);
            st.ready = false;
            st.checked_at_ms = Some(now_ms());
            st.last_error = Some(err.to_string());
            let _ = save_ego_dot_status(dot_dir, &st);
            Err(err)
        }
    }
}

/// Send one redacted turn directly to the user's signed-in EGO ChatGPT Dot page and parse the
/// response (including structured host tool calls such as `apply_patch` or function tools).
pub async fn execute_ego_dot_turn(
    dot_dir: &Path,
    preferred_profile_id: Option<&str>,
    prompt_text: &str,
    allowed_tools: &[DotToolSchema],
    turn_timeout: Duration,
    seq: u64,
) -> Result<DotTurnReply> {
    let Some(ego_bin) = teamproxy_platform::find_ego_browser() else {
        bail!("EGO 브라우저(ego-browser)가 설치되어 있지 않습니다.");
    };
    execute_ego_dot_turn_with_bin(
        &ego_bin,
        dot_dir,
        preferred_profile_id,
        prompt_text,
        allowed_tools,
        turn_timeout,
        seq,
    )
    .await
}

pub async fn execute_ego_dot_turn_with_bin(
    ego_bin: &Path,
    dot_dir: &Path,
    preferred_profile_id: Option<&str>,
    prompt_text: &str,
    allowed_tools: &[DotToolSchema],
    turn_timeout: Duration,
    seq: u64,
) -> Result<DotTurnReply> {
    let redacted_prompt = redact_for_dot(prompt_text);
    let cached = load_ego_dot_status(dot_dir);
    let effective_profile = preferred_profile_id.or(cached.profile_id.as_deref());
    let nonce = random_nonce_hex();
    let timeout_ms = (turn_timeout.as_millis() as u64).max(5_000);
    let input = DotEgoScriptInput {
        op: "turn",
        nonce: &nonce,
        space_base: DOT_EGO_SPACE_NAME,
        preferred_profile_id: effective_profile,
        prompt_text: Some(&redacted_prompt),
        timeout_ms,
    };
    let run_limit = turn_timeout.saturating_add(START_SLACK);

    match run_ego_script(ego_bin, dot_dir, &input, run_limit).await {
        Ok(DotEgoScriptOutput::TurnOk {
            reply_text,
            profile_id,
            profile_name,
            masked_email,
            plan,
        }) => {
            let st = EgoDotStatus {
                ready: true,
                profile_id: profile_id.or(cached.profile_id),
                profile_name: profile_name.or(cached.profile_name),
                masked_email: masked_email.or(cached.masked_email),
                plan: normalize_plan_label(plan).or(cached.plan),
                checked_at_ms: Some(now_ms()),
                last_error: None,
            };
            let _ = save_ego_dot_status(dot_dir, &st);
            Ok(parse_ego_dot_reply(&reply_text, allowed_tools, seq))
        }
        Ok(other) => {
            let err = translate_script_error(other);
            let mut st = cached;
            st.ready = false;
            st.checked_at_ms = Some(now_ms());
            st.last_error = Some(err.to_string());
            let _ = save_ego_dot_status(dot_dir, &st);
            Err(err)
        }
        Err(err) => {
            let mut st = cached;
            st.ready = false;
            st.checked_at_ms = Some(now_ms());
            st.last_error = Some(err.to_string());
            let _ = save_ego_dot_status(dot_dir, &st);
            Err(err)
        }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        text.to_string()
    } else {
        chars[..max_chars].iter().collect()
    }
}

/// Extract structured `tool_calls` (from a ```` ```teamproxy-tool-calls ```` / ```` ```json ````
/// fenced block or a top-level `{"tool_calls": [...]}` JSON reply) when every requested tool name
/// is in `allowed_tools`; otherwise preserve the entire reply as plain text.
pub fn parse_ego_dot_reply(
    raw_text: &str,
    allowed_tools: &[DotToolSchema],
    seq: u64,
) -> DotTurnReply {
    let scrubbed = truncate_chars(redact_for_dot(raw_text).trim(), MAX_DOT_REPLY_CHARS);
    if allowed_tools.is_empty() || scrubbed.is_empty() {
        return DotTurnReply {
            reply_seq: seq,
            text: scrubbed,
            tool_calls: Vec::new(),
        };
    }

    let allowed_map: BTreeMap<&str, &DotToolSchema> =
        allowed_tools.iter().map(|t| (t.name.as_str(), t)).collect();

    if let Some((outside_text, calls)) = extract_validated_tool_calls(&scrubbed, &allowed_map) {
        return DotTurnReply {
            reply_seq: seq,
            text: outside_text,
            tool_calls: calls,
        };
    }

    DotTurnReply {
        reply_seq: seq,
        text: scrubbed,
        tool_calls: Vec::new(),
    }
}

fn extract_validated_tool_calls(
    text: &str,
    allowed_map: &BTreeMap<&str, &DotToolSchema>,
) -> Option<(String, Vec<DotToolCall>)> {
    // 1. Prefer explicit ```teamproxy-tool-calls ... ``` or ```json ... ``` fenced blocks.
    for tag in ["```teamproxy-tool-calls", "```json", "```"] {
        let mut search_from = 0usize;
        while let Some(rel_start) = text[search_from..].find(tag) {
            let block_start = search_from + rel_start;
            let after_tag = block_start + tag.len();
            // Ensure tag ends at newline or whitespace so ` ``` ` does not mid-match ` ```rust `.
            let Some(nl_rel) = text[after_tag..].find('\n') else {
                break;
            };
            let header_tail = text[after_tag..after_tag + nl_rel].trim();
            if tag == "```" && !header_tail.is_empty() {
                search_from = after_tag + nl_rel + 1;
                continue;
            }
            let body_start = after_tag + nl_rel + 1;
            let Some(end_rel) = text[body_start..].find("```") else {
                break;
            };
            let body_end = body_start + end_rel;
            let candidate_json = text[body_start..body_end].trim();
            let fence_close_end = body_end + 3;

            if let Some(calls) = parse_tool_calls_json_object(candidate_json, allowed_map) {
                let mut outside = String::new();
                let before = text[..block_start].trim();
                let after = text[fence_close_end..].trim();
                if !before.is_empty() {
                    outside.push_str(before);
                }
                if !after.is_empty() {
                    if !outside.is_empty() {
                        outside.push('\n');
                    }
                    outside.push_str(after);
                }
                return Some((outside, calls));
            }
            search_from = fence_close_end;
        }
    }

    // 2. Also accept a pure JSON object body `{"tool_calls": [...]}` with no markdown fence.
    let trimmed = text.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        if let Some(calls) = parse_tool_calls_json_object(trimmed, allowed_map) {
            let inline_text = serde_json::from_str::<Value>(trimmed)
                .ok()
                .and_then(|v| {
                    v.get("text")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                })
                .unwrap_or_default();
            return Some((inline_text, calls));
        }
    }

    None
}

fn parse_tool_calls_json_object(
    raw_json: &str,
    allowed_map: &BTreeMap<&str, &DotToolSchema>,
) -> Option<Vec<DotToolCall>> {
    let val: Value = serde_json::from_str(raw_json).ok()?;
    let arr = val
        .as_object()
        .and_then(|o| o.get("tool_calls").or_else(|| o.get("toolCalls")))
        .and_then(Value::as_array)?;
    if arr.is_empty() || arr.len() > MAX_TOOL_CALLS_PER_TURN {
        return None;
    }

    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item.as_object()?;
        let name = obj.get("name").and_then(Value::as_str)?.trim();
        if name.is_empty() || !allowed_map.contains_key(name) {
            return None;
        }
        let args_val = obj.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let args_map = match args_val {
            Value::Object(m) => m,
            Value::String(s) => {
                // Support both JSON-encoded argument strings and raw freeform custom-tool input.
                if let Ok(Value::Object(parsed_map)) = serde_json::from_str::<Value>(&s) {
                    parsed_map
                } else {
                    let mut m = Map::new();
                    m.insert("input".to_string(), Value::String(s));
                    m
                }
            }
            _ => return None,
        };
        out.push(DotToolCall {
            name: name.to_string(),
            arguments: args_map,
        });
    }
    Some(out)
}

const DOT_EGO_SCRIPT: &str = r#"const MARK_PREFIX = "TEAMPROXY_DOT_EGO_RESULT:";
const CHATGPT_ORIGIN = "https://chatgpt.com";
const INPUT_B64 = "__TEAMPROXY_DOT_EGO_INPUT__";

const emit = (result, nonce) =>
  console.log("\n" + MARK_PREFIX + String(nonce || "") + " " + JSON.stringify(result));

const decodeB64 = (b64) =>
  typeof Buffer !== "undefined"
    ? Buffer.from(b64, "base64").toString("utf8")
    : new TextDecoder().decode(Uint8Array.from(atob(b64), (c) => c.charCodeAt(0)));

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const codeOf = (e) => {
  const text = [e && e.code, e && e.name, e && e.message].map((v) => String(v || "")).join(" ");
  const m = text.match(/EGO_[A-Z0-9_]{1,64}/);
  return m ? m[0] : "";
};

const maskEmail = (raw) => {
  if (typeof raw !== "string") return null;
  const t = raw.trim();
  const at = t.indexOf("@");
  if (at <= 0 || at >= t.length - 1) return null;
  const local = t.slice(0, at);
  const domain = t.slice(at + 1);
  const head = [...local][0] || "*";
  return head + "***@" + domain;
};

const isSafeDotId = (s) => typeof s === "string" && /^[A-Za-z0-9_~-]{8,160}$/.test(s);
const isSafeRoomId = (s) => typeof s === "string" && /^[A-Za-z0-9_-]{8,120}$/.test(s);

async function listOrderedProfiles(preferredId) {
  let all = [];
  try {
    if (typeof profiles === "function") {
      const p = await profiles();
      if (Array.isArray(p)) all = p;
    }
  } catch {}
  if (all.length === 0) {
    return [{ id: null, name: "기본", isDefault: true }];
  }
  const norm = all.map((p) => ({
    id: typeof p.id === "string" && p.id.trim() ? p.id.trim() : null,
    name: typeof p.name === "string" && p.name.trim() ? p.name.trim() : "프로필",
    isDefault: Boolean(p.isDefault || p.default),
  }));
  norm.sort((a, b) => {
    if (preferredId) {
      const am = a.id === preferredId ? 0 : 1;
      const bm = b.id === preferredId ? 0 : 1;
      if (am !== bm) return am - bm;
    }
    return (a.isDefault ? 0 : 1) - (b.isDefault ? 0 : 1);
  });
  return norm;
}

async function openAgentSpace(spaceBase, profile) {
  const isDefault = Boolean(profile.isDefault || !profile.id);
  const spaceName = isDefault ? spaceBase : `${spaceBase} · ${profile.id}`;
  const spaces = await listTaskSpaces();
  const existing = Array.isArray(spaces)
    ? spaces.find((s) => s && s.name === spaceName && s.state !== "closed")
    : null;
  if (existing) {
    if (existing.ownership === "user") {
      const err = new Error("EGO_TASK_SPACE_NAME_IN_USE");
      err.code = "EGO_TASK_SPACE_NAME_IN_USE";
      throw err;
    }
    if (existing.state === "user_control") {
      const err = new Error("EGO_USER_CONTROL");
      err.code = "EGO_USER_CONTROL";
      throw err;
    }
    if (existing.state === "finished") {
      return await claimTaskSpace(spaceName);
    }
    return await useTaskSpace(spaceName);
  }
  const opts = profile.id && !isDefault ? { profileId: profile.id } : undefined;
  return opts ? await createTaskSpace(spaceName, opts) : await createTaskSpace(spaceName);
}

async function inspectDotSessionOnPage(page) {
  const curUrl = String((await page.url()) || "");
  if (!curUrl.startsWith(CHATGPT_ORIGIN + "/") && curUrl !== CHATGPT_ORIGIN) {
    await page.goto(CHATGPT_ORIGIN + "/");
    await sleep(1200);
  }
  return await page.evaluate(async () => {
    const sessRes = await fetch("/api/auth/session", {
      credentials: "same-origin",
      cache: "no-store",
    });
    if (!sessRes.ok) return { state: "needsLogin" };
    const sess = await sessRes.json().catch(() => null);
    const token = sess && typeof sess.accessToken === "string" ? sess.accessToken : "";
    if (!token) return { state: "needsLogin" };

    const headers = { Authorization: "Bearer " + token };
    const tboRes = await fetch("/backend-api/tbo", {
      credentials: "same-origin",
      cache: "no-store",
      headers,
    });
    if (tboRes.status === 401 || tboRes.status === 403) {
      return { state: "needsLogin" };
    }
    if (!tboRes.ok) {
      return { state: "dotUnavailable" };
    }
    const tbo = await tboRes.json().catch(() => null);
    const items = (tbo && Array.isArray(tbo.items) ? tbo.items : []).filter(
      (it) => it && typeof it.id === "string" && typeof it.messaging_room_id === "string"
    );
    if (items.length === 0) {
      return { state: "dotUnavailable" };
    }
    const active = items.find((it) => it.status === "active") || items[0];

    let plan = null;
    try {
      const acctRes = await fetch("/backend-api/accounts/check/v4-2023-04-27", {
        credentials: "same-origin",
        cache: "no-store",
        headers,
      });
      if (acctRes.ok) {
        const acct = await acctRes.json().catch(() => null);
        if (acct && acct.accounts && typeof acct.accounts === "object") {
          for (const v of Object.values(acct.accounts)) {
            if (v && v.entitlement && typeof v.entitlement.subscription_plan === "string") {
              plan = v.entitlement.subscription_plan;
              break;
            }
          }
        }
      }
    } catch {}

    const rawEmail = sess && sess.user && typeof sess.user.email === "string" ? sess.user.email : "";
    const at = rawEmail.indexOf("@");
    const maskedEmail =
      at > 0 && at < rawEmail.length - 1
        ? ([...rawEmail.slice(0, at)][0] || "*") + "***@" + rawEmail.slice(at + 1)
        : null;

    return {
      state: "ok",
      dotId: active.id,
      roomId: active.messaging_room_id,
      selfUserId: (sess && sess.user && sess.user.id) || "",
      maskedEmail,
      plan,
    };
  });
}

async function ensureOnDotPage(page, dotId) {
  const targetUrl = CHATGPT_ORIGIN + "/dots/" + dotId;
  const curUrl = String((await page.url()) || "");
  if (!curUrl.startsWith(targetUrl)) {
    await page.goto(targetUrl);
  }
  await page.waitForSelector('css=[contenteditable="true"][role="textbox"]', {
    timeout: 20000,
  });
}

async function runMain() {
  const input = JSON.parse(decodeB64(INPUT_B64));
  const nonce = input.nonce || "";
  const spaceBase = input.spaceBase || "TeamProxy ChatGPT Dot";
  const ordered = await listOrderedProfiles(input.preferredProfileId || null);

  let lastState = "needsLogin";
  for (const prof of ordered) {
    let task;
    try {
      task = await openAgentSpace(spaceBase, prof);
    } catch (e) {
      const code = codeOf(e);
      if (code === "EGO_TASK_SPACE_NAME_IN_USE") {
        emit({ kind: "spaceInUse" }, nonce);
        return;
      }
      if (/CONTROL|DELEGATED|HANDED|HAND_OFF/.test(code)) {
        emit({ kind: "handedOff" }, nonce);
        return;
      }
      continue;
    }

    const page = task.page("p1");
    const info = await inspectDotSessionOnPage(page);
    if (!info || info.state !== "ok") {
      if (info && info.state === "dotUnavailable") lastState = "dotUnavailable";
      continue;
    }
    if (!isSafeDotId(info.dotId) || !isSafeRoomId(info.roomId)) {
      lastState = "dotUnavailable";
      continue;
    }

    await ensureOnDotPage(page, info.dotId);

    if (input.op === "probe") {
      emit(
        {
          kind: "probeOk",
          profileId: prof.id,
          profileName: prof.name,
          maskedEmail: info.maskedEmail,
          plan: info.plan,
        },
        nonce
      );
      return;
    }

    if (input.op === "turn") {
      const promptText = String(input.promptText || "");
      const timeoutMs = Math.max(5000, Number(input.timeoutMs) || 300000);
      const deadline = Date.now() + timeoutMs;

      // 1. Snapshot baseline message IDs in the Dot messaging room right before sending.
      const baseline = await page.evaluate(async (roomId) => {
        const sess = await (await fetch("/api/auth/session", { credentials: "same-origin", cache: "no-store" })).json();
        const headers = { Authorization: "Bearer " + sess.accessToken };
        const res = await fetch(`/backend-api/messaging/rooms/${roomId}/messages?limit=20`, {
          credentials: "same-origin",
          cache: "no-store",
          headers,
        });
        const data = res.ok ? await res.json() : { items: [] };
        const ids = (data.items || []).map((m) => m && m.id).filter(Boolean);
        // Clear any leftover composer draft first.
        const boxes = [...document.querySelectorAll('[contenteditable="true"][role="textbox"]')];
        const box = boxes[boxes.length - 1];
        if (box) {
          box.focus();
          document.execCommand("selectAll", false, null);
          document.execCommand("delete", false, null);
        }
        return ids;
      }, info.roomId);

      const baselineSet = new Set(Array.isArray(baseline) ? baseline : []);

      // 2. Fill full multiline prompt and submit via Enter (with composer submit-button fallback).
      const boxSel = 'css=[contenteditable="true"][role="textbox"]';
      await page.fill(boxSel, promptText);
      await sleep(150);
      await page.press(boxSel, "Enter");
      await sleep(250);

      await page.evaluate(() => {
        const boxes = [...document.querySelectorAll('[contenteditable="true"][role="textbox"]')];
        const box = boxes[boxes.length - 1];
        if (!box) return;
        const remaining = (box.innerText || "").trim();
        if (!remaining) return;
        let container = box;
        for (let i = 0; i < 6 && container && container.parentElement; i++) {
          container = container.parentElement;
          const enabledBtns = [...container.querySelectorAll("button")].filter((b) => !b.disabled);
          if (enabledBtns.length >= 2) {
            enabledBtns[enabledBtns.length - 1].click();
            break;
          }
        }
      });

      // 3. Poll room messages + responding_heartbeat until Dot completes its turn.
      let stableDigest = null;
      while (Date.now() < deadline) {
        await sleep(600);
        const poll = await page.evaluate(
          async ({ roomId, selfUserId, knownIds }) => {
            const sess = await (
              await fetch("/api/auth/session", { credentials: "same-origin", cache: "no-store" })
            ).json();
            const headers = { Authorization: "Bearer " + sess.accessToken };
            const res = await fetch(`/backend-api/messaging/rooms/${roomId}/messages?limit=20`, {
              credentials: "same-origin",
              cache: "no-store",
              headers,
            });
            if (!res.ok) return { ready: false };
            const data = await res.json();
            const known = new Set(knownIds);
            const dotMsgs = (data.items || [])
              .filter(
                (m) =>
                  m &&
                  m.id &&
                  !known.has(m.id) &&
                  m.account_user_id &&
                  m.account_user_id !== selfUserId &&
                  !m.deleted_at
              )
              .sort((a, b) => Date.parse(a.created_at || "") - Date.parse(b.created_at || ""));

            if (dotMsgs.length === 0) return { ready: false };
            const combined = dotMsgs
              .map((m) => (m.content && typeof m.content.text === "string" ? m.content.text.trim() : ""))
              .filter(Boolean)
              .join("\n\n");
            if (!combined) return { ready: false };

            const hbRes = await fetch(`/backend-api/messaging/rooms/${roomId}/responding_heartbeat`, {
              method: "POST",
              credentials: "same-origin",
              cache: "no-store",
              headers,
            });
            let idle = true;
            if (hbRes.ok) {
              const hb = await hbRes.json().catch(() => ({}));
              if (hb && typeof hb === "object" && Object.keys(hb).length > 0) {
                idle = false;
              }
            }
            const digest = dotMsgs.map((m) => `${m.id}:${m.updated_at || ""}:${(m.content?.text || "").length}`).join("|");
            return { ready: idle, combined, digest };
          },
          {
            roomId: info.roomId,
            selfUserId: info.selfUserId,
            knownIds: [...baselineSet],
          }
        );

        if (poll && poll.ready && poll.combined) {
          if (stableDigest === poll.digest) {
            emit(
              {
                kind: "turnOk",
                replyText: poll.combined,
                profileId: prof.id,
                profileName: prof.name,
                maskedEmail: info.maskedEmail,
                plan: info.plan,
              },
              nonce
            );
            return;
          }
          stableDigest = poll.digest;
        } else {
          stableDigest = null;
        }
      }

      emit({ kind: "timeout" }, nonce);
      return;
    }
  }

  emit({ kind: lastState === "dotUnavailable" ? "dotUnavailable" : "needsLogin" }, nonce);
}

runMain().catch((e) => {
  let nonce = "";
  try {
    nonce = JSON.parse(decodeB64(INPUT_B64)).nonce || "";
  } catch {}
  const code = codeOf(e);
  if (code === "EGO_TASK_SPACE_NAME_IN_USE") {
    emit({ kind: "spaceInUse" }, nonce);
  } else if (/CONTROL|DELEGATED|HANDED|HAND_OFF/.test(code)) {
    emit({ kind: "handedOff" }, nonce);
  } else if (/TIMED_OUT|TIMEOUT/.test(code)) {
    emit({ kind: "timeout" }, nonce);
  } else {
    emit({ kind: "error", message: String((e && e.message) || e || "") }, nonce);
  }
});
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tools() -> Vec<DotToolSchema> {
        vec![
            DotToolSchema {
                name: "apply_patch".into(),
                description: "Apply patch".into(),
                parameters: json!({ "type": "object" }),
            },
            DotToolSchema {
                name: "exec_command".into(),
                description: "Run shell command".into(),
                parameters: json!({ "type": "object" }),
            },
        ]
    }

    #[test]
    fn parse_ego_dot_reply_extracts_fenced_tool_calls_and_preserves_plain_answers() {
        let tools = sample_tools();

        let plain = parse_ego_dot_reply("안녕하세요! 수정을 마쳤습니다.", &tools, 7);
        assert_eq!(plain.reply_seq, 7);
        assert_eq!(plain.text, "안녕하세요! 수정을 마쳤습니다.");
        assert!(plain.tool_calls.is_empty());

        let fenced = "\
파일을 수정합니다.
```teamproxy-tool-calls
{\"tool_calls\":[{\"name\":\"apply_patch\",\"arguments\":{\"input\":\"*** Begin Patch\\n*** Update File: src/lib.rs\\n*** End Patch\"}}]}
```";
        let parsed = parse_ego_dot_reply(fenced, &tools, 8);
        assert_eq!(parsed.text, "파일을 수정합니다.");
        assert_eq!(parsed.tool_calls.len(), 1);
        assert_eq!(parsed.tool_calls[0].name, "apply_patch");
        assert_eq!(
            parsed.tool_calls[0]
                .arguments
                .get("input")
                .and_then(Value::as_str),
            Some("*** Begin Patch\n*** Update File: src/lib.rs\n*** End Patch")
        );

        // Disallowed tool names stay plain text (never forwarded as executable client tool calls).
        let unallowed = "```teamproxy-tool-calls\n{\"tool_calls\":[{\"name\":\"rm_rf\",\"arguments\":{}}]}\n```";
        let rejected = parse_ego_dot_reply(unallowed, &tools, 9);
        assert!(rejected.tool_calls.is_empty());
        assert!(rejected.text.contains("rm_rf"));
    }
}
