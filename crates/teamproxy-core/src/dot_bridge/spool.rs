//! File-locked multi-process bridge spool (`thread.jsonl`, `contexts/<seq>.json`, owner SHA-256
//! pinning, active `gjc_receive` waiter detection, and Dot reply matching).

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

use super::events::{iso_utc_from_ms, subject_hash_from_meta};
use super::redact::redact_for_dot;
use crate::config::now_ms;

pub const MAX_DOT_REPLY_CHARS: usize = 32_000;
pub const MAX_GJC_TURN_CHARS: usize = 48_000;
pub const MAX_TOOL_CALLS_PER_TURN: usize = 16;
pub const CONTEXT_PAGE_CHARS: usize = 16_000;
const MAX_STORED_MESSAGES: usize = 400;
const OPEN_TURN_WINDOW_MS: i64 = 35 * 60 * 1000;

const SPOOL_LOCK_FILE: &str = "spool.lock";
const THREAD_FILE: &str = "thread.json";
const SECURITY_FILE: &str = "security.json";
const WAITERS_FILE: &str = "waiters.json";
const CONTEXTS_DIR: &str = "contexts";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DotToolCall {
    pub name: String,
    pub arguments: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DotToolSchema {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub parameters: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredTurnContext {
    pub seq: u64,
    pub request_id: String,
    pub new_text: String,
    pub messages_text: String,
    pub system_text: String,
    pub tools_text: String,
    pub system_digest: String,
    pub tools_digest: String,
    pub allowed_tool_names: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadMessage {
    pub seq: u64,
    pub from: String,
    pub text: String,
    pub at: String,
    #[serde(rename = "tsMs")]
    pub ts_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<DotToolCall>>,
}

impl ThreadMessage {
    /// Wire representation exposed to Dot via `gjc_receive` / MCP Events (`tsMs` stripped for
    /// strict schema compatibility with `MESSAGE_SCHEMA`).
    pub fn to_mcp_value(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("seq".into(), json!(self.seq));
        obj.insert("from".into(), json!(self.from));
        obj.insert("text".into(), json!(self.text));
        obj.insert("at".into(), json!(self.at));
        if let Some(r) = self.reply_to {
            obj.insert("reply_to".into(), json!(r));
        }
        if let Some(ref k) = self.kind {
            obj.insert("kind".into(), json!(k));
        }
        if let Some(ref rid) = self.request_id {
            obj.insert("request_id".into(), json!(rid));
        }
        if let Some(ref role) = self.role {
            obj.insert("role".into(), json!(role));
        }
        if let Some(ref s) = self.session {
            obj.insert("session".into(), json!(s));
        }
        if let Some(ref m) = self.mode {
            obj.insert("mode".into(), json!(m));
        }
        if let Some(ref tc) = self.tool_choice {
            obj.insert("tool_choice".into(), json!(tc));
        }
        if let Some(ref ctx) = self.context {
            obj.insert("context".into(), ctx.clone());
        }
        if let Some(ref calls) = self.tool_calls {
            obj.insert("tool_calls".into(), json!(calls));
        }
        Value::Object(obj)
    }

    pub fn to_event_source_value(&self) -> Value {
        let mut v = self.to_mcp_value();
        if let Some(obj) = v.as_object_mut() {
            obj.insert("tsMs".into(), json!(self.ts_ms));
        }
        v
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadDoc {
    #[serde(default)]
    last_seq: u64,
    #[serde(default)]
    messages: Vec<ThreadMessage>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SecurityDoc {
    #[serde(default)]
    allowed_subjects: BTreeSet<String>,
    #[serde(default)]
    answerer_sessions: BTreeSet<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WaitersDoc {
    /// Active waiter token -> deadline epoch ms.
    #[serde(default)]
    waiters: BTreeMap<String, i64>,
    #[serde(default)]
    last_dot_activity_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct TurnSubmission {
    pub request_id: String,
    pub mode: String,
    pub session: Option<String>,
    pub tool_choice: Option<String>,
    pub prompt_text: String,
    pub full_messages_text: String,
    pub system_text: String,
    pub tools: Vec<DotToolSchema>,
}

#[derive(Debug, Clone)]
pub struct SubmittedTurn {
    pub seq: u64,
    pub message: ThreadMessage,
    pub waiter_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DotTurnReply {
    pub reply_seq: u64,
    pub text: String,
    pub tool_calls: Vec<DotToolCall>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpoolHealthSummary {
    pub last_seq: u64,
    pub outstanding_turns: Vec<u64>,
    pub owner_pinned: bool,
    pub owner_subject_prefix: Option<String>,
    pub waiter_active: bool,
    pub last_dot_activity_ms: Option<i64>,
}

fn short_sha256(text: &str) -> String {
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    hex::encode(h.finalize())[..16].to_string()
}

pub fn session_hash_from_meta(meta: Option<&Map<String, Value>>) -> Option<String> {
    for key in ["openai/session", "session", "conversationId"] {
        if let Some(raw) = meta.and_then(|m| m.get(key)).and_then(Value::as_str) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(short_sha256(trimmed));
            }
        }
    }
    None
}

/// Multi-process file-locked spool shared by `teamcodex server` and `teamcodex dot mcp-serve`.
#[derive(Debug, Clone)]
pub struct BridgeSpool {
    dir: PathBuf,
}

impl BridgeSpool {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn thread_path(&self) -> PathBuf {
        self.dir.join(THREAD_FILE)
    }

    fn security_path(&self) -> PathBuf {
        self.dir.join(SECURITY_FILE)
    }

    fn waiters_path(&self) -> PathBuf {
        self.dir.join(WAITERS_FILE)
    }

    fn context_path(&self, seq: u64) -> PathBuf {
        self.dir.join(CONTEXTS_DIR).join(format!("{seq}.json"))
    }

    fn with_lock<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        teamproxy_platform::create_private_dir_all(&self.dir)?;
        let lock_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.dir.join(SPOOL_LOCK_FILE))?;
        lock_file.lock()?;
        f()
    }

    fn load_json<T: Default + for<'de> Deserialize<'de>>(path: &Path) -> T {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save_json<T: Serialize>(path: &Path, val: &T) -> Result<()> {
        let mut bytes = serde_json::to_vec_pretty(val)?;
        bytes.push(b'\n');
        teamproxy_platform::write_atomic_file(path, &bytes, true)
    }

    /// Verify or TOFU-pin `openai/subject` from MCP `_meta`.
    ///
    /// - When `openai/subject` is present: if `allowed_subjects` is empty, the first caller's
    ///   SHA-256 is pinned automatically as the owner; subsequent calls from a different subject
    ///   are rejected.
    /// - When `openai/subject` is absent (e.g. `events/*` where ChatGPT omits user identity, or
    ///   local test harness calls): allowed only when `allow_subjectless` is `true`.
    pub fn authorize_caller(
        &self,
        meta: Option<&Map<String, Value>>,
        allow_subjectless: bool,
    ) -> Result<String> {
        self.with_lock(|| {
            let mut sec: SecurityDoc = Self::load_json(&self.security_path());
            if let Some(subj_hash) = subject_hash_from_meta(meta) {
                if sec.allowed_subjects.is_empty() {
                    sec.allowed_subjects.insert(subj_hash.clone());
                    Self::save_json(&self.security_path(), &sec)?;
                    return Ok(format!("subject:{subj_hash}"));
                }
                if sec.allowed_subjects.iter().any(|p| subj_hash.starts_with(p)) {
                    return Ok(format!("subject:{subj_hash}"));
                }
                bail!("이 ChatGPT 계정은 브리지 소유자 허용 목록과 일치하지 않습니다.");
            }
            if allow_subjectless {
                return Ok("tunnel:connection".to_string());
            }
            bail!("인증된 ChatGPT 계정 식별자(openai/subject)가 필요합니다.");
        })
    }

    /// Clear the pinned `openai/subject` owner hash so another ChatGPT account can pair.
    pub fn reset_owner_pin(&self) -> Result<()> {
        self.with_lock(|| {
            let mut sec: SecurityDoc = Self::load_json(&self.security_path());
            sec.allowed_subjects.clear();
            sec.answerer_sessions.clear();
            Self::save_json(&self.security_path(), &sec)
        })
    }

    /// Submit one new turn from `teamcodex` into the spool (redacting secrets first).
    pub fn submit_turn(&self, sub: TurnSubmission) -> Result<SubmittedTurn> {
        self.with_lock(|| {
            teamproxy_platform::create_private_dir_all(&self.dir.join(CONTEXTS_DIR))?;
            let mut doc: ThreadDoc = Self::load_json(&self.thread_path());
            let mut waiters: WaitersDoc = Self::load_json(&self.waiters_path());
            let now = now_ms();
            waiters.waiters.retain(|_, exp| *exp > now);
            let waiter_active = !waiters.waiters.is_empty();

            let seq = doc.last_seq.saturating_add(1);
            doc.last_seq = seq;

            let clean_prompt = truncate_chars(&redact_for_dot(&sub.prompt_text), MAX_GJC_TURN_CHARS);
            let clean_messages = redact_for_dot(&sub.full_messages_text);
            let clean_system = redact_for_dot(&sub.system_text);
            let clean_tools: Vec<DotToolSchema> = sub
                .tools
                .iter()
                .map(|t| DotToolSchema {
                    name: t.name.clone(),
                    description: redact_for_dot(&t.description),
                    parameters: t.parameters.clone(),
                })
                .collect();
            let tools_json = serde_json::to_string_pretty(&clean_tools).unwrap_or_else(|_| "[]".into());
            let system_digest = short_sha256(&clean_system);
            let tools_digest = short_sha256(&tools_json);

            let ctx_summary = json!({
                "system_digest": system_digest,
                "tools_digest": tools_digest,
                "tool_count": clean_tools.len(),
                "system_chars": clean_system.chars().count(),
                "messages_chars": clean_messages.chars().count(),
            });

            let stored_ctx = StoredTurnContext {
                seq,
                request_id: sub.request_id.clone(),
                new_text: clean_prompt.clone(),
                messages_text: clean_messages,
                system_text: clean_system,
                tools_text: tools_json,
                system_digest,
                tools_digest,
                allowed_tool_names: clean_tools.iter().map(|t| t.name.clone()).collect(),
            };
            Self::save_json(&self.context_path(seq), &stored_ctx)?;

            let msg = ThreadMessage {
                seq,
                from: "gjc".to_string(),
                text: clean_prompt,
                at: iso_utc_from_ms(now),
                ts_ms: now,
                reply_to: None,
                kind: Some("turn".to_string()),
                request_id: Some(sub.request_id),
                role: Some("default".to_string()),
                session: sub.session,
                mode: Some(sub.mode),
                tool_choice: sub.tool_choice,
                context: Some(ctx_summary),
                tool_calls: None,
            };
            doc.messages.push(msg.clone());
            prune_old_messages(&mut doc, &self.dir);
            Self::save_json(&self.thread_path(), &doc)?;
            Self::save_json(&self.waiters_path(), &waiters)?;

            Ok(SubmittedTurn {
                seq,
                message: msg,
                waiter_active,
            })
        })
    }

    pub fn get_turn_message(&self, seq: u64) -> Option<ThreadMessage> {
        let doc: ThreadDoc = Self::load_json(&self.thread_path());
        doc.messages
            .into_iter()
            .find(|m| m.seq == seq && m.from == "gjc")
    }

    /// Register or clear an active `gjc_receive` long-poll waiter so `submit_turn` knows Dot is
    /// already listening (`picked_up: true`).
    pub fn set_waiter(&self, token: &str, expires_at_ms: Option<i64>) {
        let _ = self.with_lock(|| {
            let mut waiters: WaitersDoc = Self::load_json(&self.waiters_path());
            let now = now_ms();
            waiters.waiters.retain(|_, exp| *exp > now);
            waiters.last_dot_activity_ms = Some(now);
            match expires_at_ms {
                Some(exp) if exp > now => {
                    waiters.waiters.insert(token.to_string(), exp);
                }
                _ => {
                    waiters.waiters.remove(token);
                }
            }
            Self::save_json(&self.waiters_path(), &waiters)
        });
    }

    /// Read GJC messages with `seq > after_seq` (for `gjc_receive`).
    pub fn read_gjc_messages_after(&self, after_seq: u64) -> (Vec<Value>, u64) {
        let doc: ThreadDoc = Self::load_json(&self.thread_path());
        let mut out = Vec::new();
        let mut total_bytes = 0usize;
        let mut last = doc.last_seq.max(after_seq);
        let candidates: Vec<&ThreadMessage> = doc
            .messages
            .iter()
            .filter(|m| m.from == "gjc" && m.seq > after_seq)
            .collect();
        for m in &candidates {
            let v = m.to_mcp_value();
            let sz = serde_json::to_vec(&v).map(|b| b.len()).unwrap_or(0);
            if !out.is_empty() && (out.len() >= 20 || total_bytes + sz > 200 * 1024) {
                if let Some(prev_seq) = out.last().and_then(|x: &Value| x.get("seq")).and_then(Value::as_u64) {
                    last = prev_seq;
                }
                break;
            }
            total_bytes += sz;
            out.push(v);
        }
        (out, last)
    }

    /// Page through stored turn context (`new`, `messages`, `system`, or `tools`) for `gjc_context`.
    pub fn read_context_page(
        &self,
        seq: u64,
        part: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Value> {
        let path = self.context_path(seq);
        let text_raw = fs::read_to_string(&path)
            .map_err(|_| anyhow!("seq {seq}에 저장된 컨텍스트가 없습니다."))?;
        let stored: StoredTurnContext = serde_json::from_str(&text_raw)
            .map_err(|_| anyhow!("seq {seq} 컨텍스트를 읽지 못했습니다."))?;
        let full = match part {
            "new" => &stored.new_text,
            "messages" => &stored.messages_text,
            "system" => &stored.system_text,
            "tools" => &stored.tools_text,
            _ => bail!("part는 new, messages, system, tools 중 하나여야 합니다."),
        };
        let chars: Vec<char> = full.chars().collect();
        let total = chars.len();
        let clamped_limit = limit.clamp(1, CONTEXT_PAGE_CHARS);
        let start = offset.min(total);
        let end = (start + clamped_limit).min(total);
        let slice: String = chars[start..end].iter().collect();
        let next_offset = if end < total {
            Value::from(end as u64)
        } else {
            Value::Null
        };
        Ok(json!({
            "seq": seq,
            "part": part,
            "total_chars": total,
            "offset": start,
            "next_offset": next_offset,
            "text": slice,
            "server_model_calls": 0,
        }))
    }

    /// Record Dot's answer (`gjc_send`) to `reply_to`, enforcing single-answer and tool allow-list.
    pub fn record_dot_send(
        &self,
        reply_to: Option<u64>,
        text: Option<&str>,
        tool_calls: Option<Vec<DotToolCall>>,
        meta: Option<&Map<String, Value>>,
    ) -> Result<Value> {
        self.with_lock(|| {
            let mut doc: ThreadDoc = Self::load_json(&self.thread_path());
            let clean_text = text.unwrap_or("").replace("\r\n", "\n");
            let has_calls = tool_calls.as_ref().is_some_and(|c| !c.is_empty());
            if clean_text.trim().is_empty() && !has_calls {
                bail!("text 또는 tool_calls 중 하나는 반드시 포함되어야 합니다.");
            }
            if clean_text.chars().count() > MAX_DOT_REPLY_CHARS {
                bail!("text는 최대 {MAX_DOT_REPLY_CHARS}자까지 허용됩니다.");
            }
            if let Some(ref calls) = tool_calls {
                if calls.is_empty() || calls.len() > MAX_TOOL_CALLS_PER_TURN {
                    bail!("tool_calls 개수는 1~{MAX_TOOL_CALLS_PER_TURN}개여야 합니다.");
                }
            }

            if let Some(target_seq) = reply_to {
                let target = doc
                    .messages
                    .iter()
                    .find(|m| m.seq == target_seq && m.from == "gjc")
                    .ok_or_else(|| anyhow!("reply_to seq {target_seq}에 해당하는 요청이 없습니다."))?;
                let already_answered = doc
                    .messages
                    .iter()
                    .any(|m| m.from == "dot" && m.reply_to == Some(target_seq));
                if already_answered {
                    bail!("seq {target_seq} 턴은 이미 답변이 제출되었습니다.");
                }
                if let Some(ref calls) = tool_calls {
                    if target.mode.as_deref() != Some("tools") {
                        bail!("tool_calls는 mode=tools 턴에서만 제출할 수 있습니다.");
                    }
                    let ctx_raw = fs::read_to_string(self.context_path(target_seq))
                        .map_err(|_| anyhow!("seq {target_seq} 도구 목록을 찾을 수 없습니다."))?;
                    let stored: StoredTurnContext = serde_json::from_str(&ctx_raw)?;
                    for call in calls {
                        if !stored.allowed_tool_names.iter().any(|n| n == &call.name) {
                            bail!("허용되지 않은 도구 호출입니다: {}", call.name);
                        }
                    }
                }
            }

            let now = now_ms();
            let seq = doc.last_seq.saturating_add(1);
            doc.last_seq = seq;

            let call_names: Option<Vec<String>> = tool_calls
                .as_ref()
                .map(|cs| cs.iter().map(|c| c.name.clone()).collect());
            let entry = ThreadMessage {
                seq,
                from: "dot".to_string(),
                text: clean_text,
                at: iso_utc_from_ms(now),
                ts_ms: now,
                reply_to,
                kind: None,
                request_id: None,
                role: None,
                session: None,
                mode: None,
                tool_choice: None,
                context: None,
                tool_calls,
            };
            doc.messages.push(entry);
            prune_old_messages(&mut doc, &self.dir);
            Self::save_json(&self.thread_path(), &doc)?;

            if let Some(sess) = session_hash_from_meta(meta) {
                let mut sec: SecurityDoc = Self::load_json(&self.security_path());
                if sec.answerer_sessions.insert(sess) {
                    let _ = Self::save_json(&self.security_path(), &sec);
                }
            }
            let mut waiters: WaitersDoc = Self::load_json(&self.waiters_path());
            waiters.last_dot_activity_ms = Some(now);
            let _ = Self::save_json(&self.waiters_path(), &waiters);

            let mut out = json!({
                "seq": seq,
                "status": "stored",
                "server_model_calls": 0,
            });
            if let Some(names) = call_names {
                out["tool_calls"] = json!(names);
            }
            Ok(out)
        })
    }

    /// Poll whether Dot has answered `turn_seq` yet.
    pub fn find_reply_for(&self, turn_seq: u64) -> Option<DotTurnReply> {
        let doc: ThreadDoc = Self::load_json(&self.thread_path());
        doc.messages
            .into_iter()
            .find(|m| m.from == "dot" && m.reply_to == Some(turn_seq))
            .map(|m| DotTurnReply {
                reply_seq: m.seq,
                text: m.text,
                tool_calls: m.tool_calls.unwrap_or_default(),
            })
    }

    pub fn health_summary(&self) -> SpoolHealthSummary {
        let now = now_ms();
        let doc: ThreadDoc = Self::load_json(&self.thread_path());
        let sec: SecurityDoc = Self::load_json(&self.security_path());
        let waiters: WaitersDoc = Self::load_json(&self.waiters_path());

        let answered: BTreeSet<u64> = doc
            .messages
            .iter()
            .filter(|m| m.from == "dot")
            .filter_map(|m| m.reply_to)
            .collect();
        let outstanding_turns: Vec<u64> = doc
            .messages
            .iter()
            .filter(|m| {
                m.from == "gjc"
                    && m.kind.as_deref() == Some("turn")
                    && !answered.contains(&m.seq)
                    && now.saturating_sub(m.ts_ms) <= OPEN_TURN_WINDOW_MS
            })
            .map(|m| m.seq)
            .collect();
        let owner_subject_prefix = sec
            .allowed_subjects
            .iter()
            .next()
            .map(|s| s[..s.len().min(12)].to_string());
        let waiter_active = waiters.waiters.values().any(|exp| *exp > now);

        SpoolHealthSummary {
            last_seq: doc.last_seq,
            outstanding_turns,
            owner_pinned: !sec.allowed_subjects.is_empty(),
            owner_subject_prefix,
            waiter_active,
            last_dot_activity_ms: waiters.last_dot_activity_ms,
        }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(64);
    let prefix: String = text.chars().take(keep).collect();
    format!("{prefix}\n...[truncated {} chars]...", count - keep)
}

fn prune_old_messages(doc: &mut ThreadDoc, spool_dir: &Path) {
    if doc.messages.len() <= MAX_STORED_MESSAGES {
        return;
    }
    let drop_count = doc.messages.len() - MAX_STORED_MESSAGES;
    let dropped: Vec<ThreadMessage> = doc.messages.drain(..drop_count).collect();
    for m in dropped {
        if m.from == "gjc" {
            let _ = fs::remove_file(spool_dir.join(CONTEXTS_DIR).join(format!("{}.json", m.seq)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spool_tofu_pins_first_owner_and_validates_tool_replies() {
        let tmp = tempfile::tempdir().unwrap();
        let spool = BridgeSpool::new(tmp.path().join("spool"));

        let mut owner_meta = Map::new();
        owner_meta.insert("openai/subject".into(), json!("user_owner_123"));
        assert!(spool.authorize_caller(Some(&owner_meta), false).is_ok());

        let mut intruder_meta = Map::new();
        intruder_meta.insert("openai/subject".into(), json!("user_other_999"));
        assert!(spool.authorize_caller(Some(&intruder_meta), false).is_err());

        let sub = TurnSubmission {
            request_id: "req_1".into(),
            mode: "tools".into(),
            session: Some("s1234".into()),
            tool_choice: Some("auto".into()),
            prompt_text: "read Cargo.toml".into(),
            full_messages_text: "[user]\nread Cargo.toml".into(),
            system_text: "You are Codex".into(),
            tools: vec![DotToolSchema {
                name: "exec_command".into(),
                description: "Run command".into(),
                parameters: json!({"type": "object"}),
            }],
        };
        let submitted = spool.submit_turn(sub).unwrap();
        assert_eq!(submitted.seq, 1);

        // Unlisted tool is rejected.
        let mut bad_args = Map::new();
        bad_args.insert("cmd".into(), json!("rm -rf /"));
        let bad = spool.record_dot_send(
            Some(1),
            None,
            Some(vec![DotToolCall {
                name: "unlisted_tool".into(),
                arguments: bad_args,
            }]),
            Some(&owner_meta),
        );
        assert!(bad.is_err());

        // Allowed tool succeeds once; duplicate reply is rejected.
        let mut ok_args = Map::new();
        ok_args.insert("cmd".into(), json!("cat Cargo.toml"));
        spool
            .record_dot_send(
                Some(1),
                Some("reading"),
                Some(vec![DotToolCall {
                    name: "exec_command".into(),
                    arguments: ok_args,
                }]),
                Some(&owner_meta),
            )
            .unwrap();
        assert!(spool
            .record_dot_send(Some(1), Some("second"), None, Some(&owner_meta))
            .is_err());

        let reply = spool.find_reply_for(1).unwrap();
        assert_eq!(reply.text, "reading");
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].name, "exec_command");
    }
}
