//! Cursor (`teambuild`) OpenAI-compatible surface (`/v1/models`, `/v1/chat/completions`, and the
//! first address `/openai/v1/...`) and the isolated lane its `cursor-agent` children dial.
//!
//! Cursor has no public inference API — its agent stream is a private protobuf protocol — so each
//! completion runs `cursor-agent -p --mode ask` once in a lane home of its own (no user hooks, MCP
//! servers, plugins or login; tools fenced off) and maps the reply to OpenAI's shapes. The lane's
//! children reach Cursor through this same proxy under the `/teamcursor-lane` prefix: their API-key
//! exchange and plugin/skill RPCs are answered here (`cursor_lane_local_answer`), everything else
//! is forwarded with the pool's account bearer.
//!
//! Port of `src/cursor-openai.js` (b9f7cb6~1); golden: `tests/fixtures/cursor_openai_golden.json`.

use bytes::Bytes;
use http::{HeaderMap, Method, Response, StatusCode};
use http_body_util::Full;
use rand::RngCore;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;
use teamproxy_core::account_manager::AccountManager;
use teamproxy_core::cli_tools::{active_env_override, external_cli_for_pool, UnifiedCliOnly};
use teamproxy_core::config::{now_ms, redact_log_line, PoolKind, TeamProxyConfig};
use teamproxy_core::providers::cursor::{
    cursor_lane_env, cursor_openai_pathname, enforce_cursor_lane_config, lane_session_token, prepare_cursor_lane_home,
    prune_cursor_lane_chats, resolve_cursor_bin, CURSOR_LANE_CHAT_KEEP_MS,
    CURSOR_LANE_EMPTY_RPCS, CURSOR_LANE_EXCHANGE_PATH, CURSOR_LANE_FLAGS,
    CURSOR_OPENAI_DEFAULT_MODEL,
};
use teamproxy_core::providers::json_finite_f64;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{watch, Mutex as AsyncMutex, Notify};

/// Most bytes a cursor-agent run may print (stdout + stderr); a model answer is far smaller.
pub const CURSOR_AGENT_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
/// Default per-run deadline (`cursorOpenAI.timeoutMs`).
pub const CURSOR_OPENAI_DEFAULT_TIMEOUT_MS: u64 = 10 * 60 * 1000;
/// Default concurrent completions (`cursorOpenAI.maxConcurrent`).
pub const CURSOR_OPENAI_DEFAULT_MAX_CONCURRENT: usize = 4;
const MODELS_TTL_MS: i64 = 10 * 60 * 1000;
const MAX_REPLY_PARSES: usize = 64;
/// After a kill, how long the run waits for the pipes to close before giving up on them.
const KILL_GRACE: Duration = Duration::from_secs(5);

// ── Per-process lane key & lane-local answers (shared by HTTP/1.1 and h2) ─────────────────────

static LANE_API_KEY: OnceLock<String> = OnceLock::new();

/// The lane's API key: random per process, held only by this proxy's own cursor-agent children
/// (`CURSOR_API_KEY`), and the only key the lane's `/auth/exchange_user_api_key` accepts.
pub fn cursor_lane_api_key() -> &'static str {
    LANE_API_KEY.get_or_init(|| {
        let mut raw = [0u8; 24];
        rand::rng().fill_bytes(&mut raw);
        format!("key_{}", hex_lower(&raw))
    })
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A lane request the proxy answers itself (no account, no upstream).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneLocalAnswer {
    pub status: StatusCode,
    pub content_type: &'static str,
    pub body: Bytes,
}

impl LaneLocalAnswer {
    pub fn into_response(self) -> Response<Full<Bytes>> {
        Response::builder()
            .status(self.status)
            .header("content-type", self.content_type)
            .body(Full::new(self.body))
            .unwrap()
    }
}

/// Lane-only answers, for a path already stripped of `/teamcursor-lane` (see
/// `teamproxy_core::providers::cursor::strip_cursor_lane`): the API-key exchange (`POST
/// /auth/exchange_user_api_key` with `Authorization: Bearer <cursor_lane_api_key()>` → a lane
/// session token; any other key → 401) and the emptied plugin/skill/team-hook RPCs (`POST`, an
/// empty message in the request's content type: `{}` for JSON, an empty `application/proto`).
/// `None` = not a lane-local path; forward it upstream with the account's bearer.
pub fn cursor_lane_local_answer(
    method: &Method,
    pathname: &str,
    headers: &HeaderMap,
) -> Option<LaneLocalAnswer> {
    if *method != Method::POST {
        return None;
    }
    if pathname == CURSOR_LANE_EXCHANGE_PATH {
        let expected = format!("Bearer {}", cursor_lane_api_key());
        let presented = headers
            .get(http::header::AUTHORIZATION)
            .map(|v| v.as_bytes())
            .unwrap_or_default();
        if !constant_time_eq(presented, expected.as_bytes()) {
            return Some(LaneLocalAnswer {
                status: StatusCode::UNAUTHORIZED,
                content_type: "application/json",
                body: Bytes::from_static(br#"{"error":"invalid_api_key"}"#),
            });
        }
        let token = lane_session_token();
        return Some(LaneLocalAnswer {
            status: StatusCode::OK,
            content_type: "application/json",
            body: Bytes::from(json!({ "accessToken": token, "refreshToken": token }).to_string()),
        });
    }
    if CURSOR_LANE_EMPTY_RPCS.contains(&pathname) {
        let is_json = headers
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.contains("json"));
        return Some(LaneLocalAnswer {
            status: StatusCode::OK,
            content_type: if is_json {
                "application/json"
            } else {
                "application/proto"
            },
            body: if is_json {
                Bytes::from_static(b"{}")
            } else {
                Bytes::new()
            },
        });
    }
    None
}

/// HTTP/1.1 form of `cursor_lane_local_answer`.
pub fn answer_cursor_lane_http(
    method: &Method,
    pathname: &str,
    headers: &HeaderMap,
) -> Option<Response<Full<Bytes>>> {
    cursor_lane_local_answer(method, pathname, headers).map(LaneLocalAnswer::into_response)
}

// ── OpenAI request/reply mapping (pure) ───────────────────────────────────────────────────────

/// Drop ANSI CSI sequences (`ESC [ <digits;> <letter>`).
pub fn strip_ansi(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut last = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
            let mut j = i + 2;
            while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
                j += 1;
            }
            if j < bytes.len() && bytes[j].is_ascii_alphabetic() {
                out.push_str(&text[last..i]);
                i = j + 1;
                last = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[last..]);
    out
}

fn is_model_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '[' | ']' | '=' | ',' | '-')
}

/// A model id cursor-agent can take (`^[A-Za-z0-9][\w.:[\]=,-]*$`).
pub fn is_cursor_model_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) && chars.all(is_model_id_char)
}

/// One `cursor-agent --list-models` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CursorModel {
    pub id: String,
    pub name: String,
}

/// `cursor-agent --list-models` text → models (`<id> - <name>` lines), the default model first.
pub fn parse_cursor_models(text: &str) -> Vec<CursorModel> {
    let clean = strip_ansi(text);
    let mut models = Vec::new();
    for line in clean.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let rest = line.trim_start();
        let id_len = rest
            .char_indices()
            .find(|&(_, c)| !is_model_id_char(c))
            .map_or(rest.len(), |(i, _)| i);
        let id = &rest[..id_len];
        if !is_cursor_model_id(id) {
            continue;
        }
        let after_id = &rest[id_len..];
        let trimmed = after_id.trim_start();
        if trimmed.len() == after_id.len() {
            continue; // `\s+` before the dash
        }
        let Some(after_dash) = trimmed.strip_prefix('-') else {
            continue;
        };
        let name_part = after_dash.trim_start();
        if name_part.len() == after_dash.len() || name_part.trim_end().is_empty() {
            continue; // `\s+` after the dash, then a name
        }
        let name: String = name_part
            .trim_end()
            .chars()
            .filter(|c| !matches!(c, '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}'))
            .collect();
        models.push(CursorModel {
            id: id.to_string(),
            name: name.trim().to_string(),
        });
    }
    if let Some(first) = models
        .iter()
        .position(|m| m.id == CURSOR_OPENAI_DEFAULT_MODEL)
        .filter(|&i| i > 0)
    {
        let m = models.remove(first);
        models.insert(0, m);
    }
    models
}

/// JS truthiness of a JSON value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => String::new(),
        Some(Value::Array(parts)) => {
            let mut images = 0usize;
            let mut texts: Vec<String> = Vec::new();
            for part in parts {
                let kind = part.get("type").and_then(Value::as_str);
                match (kind, part.get("text")) {
                    (Some("text"), Some(Value::String(t))) => texts.push(t.clone()),
                    (Some("image_url" | "input_image"), _) => images += 1,
                    _ => {}
                }
            }
            if images > 0 {
                texts.push(format!(
                    "[{images} image(s) omitted: this connection cannot send images]"
                ));
            }
            texts.join("\n\n")
        }
        Some(other) => other.to_string(),
    }
}

fn parsed_arguments(raw: Option<&Value>) -> Value {
    match raw {
        Some(Value::String(s)) => {
            serde_json::from_str::<Value>(s).unwrap_or_else(|_| Value::String(s.clone()))
        }
        None | Some(Value::Null) => json!({}),
        Some(other) => other.clone(),
    }
}

/// The tools the prompt offers (`type: function` with a name); none when `tool_choice` is `none`.
fn offered_tools(body: &Value) -> Vec<&Value> {
    if body.get("tool_choice").and_then(Value::as_str) == Some("none") {
        return Vec::new();
    }
    body.get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter(|t| {
                    t.get("type").and_then(Value::as_str) == Some("function")
                        && truthy(t.get("function").and_then(|f| f.get("name")))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Names of the offered tools (a reply may call only these).
pub fn offered_tool_names(body: &Value) -> Vec<String> {
    offered_tools(body)
        .into_iter()
        .filter_map(|t| {
            t.get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

#[derive(Serialize)]
struct PromptToolCall {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Value>,
    arguments: Value,
}

#[derive(Serialize)]
#[serde(untagged)]
enum PromptTurn {
    Assistant {
        role: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_calls: Option<Vec<PromptToolCall>>,
    },
    Tool {
        role: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<Value>,
        content: String,
    },
    User {
        role: &'static str,
        content: String,
    },
}

#[derive(Serialize)]
struct PromptTool {
    name: Value,
    description: Value,
    parameters: Value,
}

/// JSON with `<` as `<` (the same value): text in the conversation cannot close or open a
/// prompt tag.
fn prompt_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value)
        .unwrap_or_default()
        .replace('<', "\\u003c")
}

/// OpenAI chat request → the one prompt cursor-agent gets on stdin.
pub fn build_cursor_prompt(body: &Value) -> String {
    let mut instructions: Vec<String> = Vec::new();
    let mut conversation: Vec<PromptTurn> = Vec::new();
    for message in body
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        match message.get("role").and_then(Value::as_str) {
            Some("system" | "developer") => instructions.push(content_text(message.get("content"))),
            Some("assistant") => {
                let text = content_text(message.get("content"));
                let tool_calls = message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .filter(|calls| !calls.is_empty())
                    .map(|calls| {
                        calls
                            .iter()
                            .map(|call| PromptToolCall {
                                id: call.get("id").cloned(),
                                name: call.get("function").and_then(|f| f.get("name")).cloned(),
                                arguments: parsed_arguments(
                                    call.get("function").and_then(|f| f.get("arguments")),
                                ),
                            })
                            .collect()
                    });
                conversation.push(PromptTurn::Assistant {
                    role: "assistant",
                    content: (!text.is_empty()).then_some(text),
                    tool_calls,
                });
            }
            Some("tool") => conversation.push(PromptTurn::Tool {
                role: "tool",
                tool_call_id: message.get("tool_call_id").cloned(),
                content: content_text(message.get("content")),
            }),
            _ => conversation.push(PromptTurn::User {
                role: "user",
                content: content_text(message.get("content")),
            }),
        }
    }
    let choice = body.get("tool_choice");
    let tools: Vec<PromptTool> = offered_tools(body)
        .into_iter()
        .map(|tool| {
            let f = &tool["function"];
            PromptTool {
                name: f["name"].clone(),
                description: if truthy(f.get("description")) {
                    f["description"].clone()
                } else {
                    json!("")
                },
                parameters: match f.get("parameters") {
                    None | Some(Value::Null) => json!({}),
                    Some(p) => p.clone(),
                },
            }
        })
        .collect();
    let forced = choice
        .filter(|c| c.is_object())
        .and_then(|c| c.get("function"))
        .and_then(|f| f.get("name"))
        .filter(|n| truthy(Some(n)));
    let format = body.get("response_format");
    let format_type = format.and_then(|f| f.get("type")).and_then(Value::as_str);
    let schema = (format_type == Some("json_schema"))
        .then(|| format.and_then(|f| f.get("json_schema")).and_then(|j| j.get("schema")))
        .flatten()
        .filter(|s| truthy(Some(s)));

    let mut lines: Vec<String> = vec![
        "This turn is a structured-output task for the developer's own application. The application runs a chat model through you and needs your next reply as JSON it can parse. The workspace is irrelevant: do not read files or run commands, and do not add any preamble, header or explanation outside the JSON.".to_string(),
        String::new(),
    ];
    if !tools.is_empty() {
        lines.push("The application offers the actions listed under <actions>. Choose the next step of the conversation below:".to_string());
        lines.push("- to use actions, reply exactly {\"tool_calls\":[{\"name\":\"<action>\",\"arguments\":{...}}]} (arguments must match the action's JSON schema; several calls allowed)".to_string());
        if let Some(name) = forced {
            let name = match name {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            lines.push(format!("- this turn you must call the action \"{name}\""));
        } else if choice.and_then(Value::as_str) == Some("required") {
            lines.push("- this turn you must call at least one action".to_string());
        } else {
            lines.push("- to reply with text, reply exactly {\"content\":\"<text>\"}".to_string());
        }
    } else {
        lines.push(
            "Reply exactly {\"content\":\"<text>\"} with the assistant's next message.".to_string(),
        );
    }
    if format_type == Some("json_object") {
        lines.push("- the text in \"content\" must itself be a JSON object, as a string".to_string());
    }
    if let Some(schema) = schema {
        lines.push(format!(
            "- the text in \"content\" must itself be JSON matching this schema, as a string: {}",
            prompt_json(schema)
        ));
    }
    lines.push(String::new());
    if !instructions.is_empty() {
        lines.push("<instructions>".to_string());
        lines.push(instructions.join("\n\n"));
        lines.push("</instructions>".to_string());
        lines.push(String::new());
    }
    if !tools.is_empty() {
        lines.push("<actions>".to_string());
        lines.push(prompt_json(&tools));
        lines.push("</actions>".to_string());
        lines.push(String::new());
    }
    lines.push("<conversation>".to_string());
    lines.push(prompt_json(&conversation));
    lines.push("</conversation>".to_string());
    lines.push(String::new());
    lines.push("Your reply (JSON only):".to_string());
    lines.join("\n")
}

/// One scan from `from`: balanced `{…}` spans, quotes counted only inside braces; `open` = the
/// starts never closed.
fn brace_spans(text: &[u8], from: usize) -> (Vec<(usize, usize)>, Vec<usize>) {
    let mut spans = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    let mut in_string = false;
    let mut i = from;
    while i < text.len() {
        let ch = text[i];
        if in_string {
            if ch == b'\\' {
                i += 1;
            } else if ch == b'"' {
                in_string = false;
            }
        } else if ch == b'{' {
            open.push(i);
        } else if open.is_empty() {
            // outside braces: nothing counts
        } else if ch == b'"' {
            in_string = true;
        } else if ch == b'}' {
            if let Some(start) = open.pop() {
                spans.push((start, i + 1));
            }
        }
        i += 1;
    }
    (spans, open)
}

/// The spans not inside another span of the list (they are disjoint).
fn top_level(mut spans: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    spans.sort_by_key(|s| s.0);
    let mut top = Vec::new();
    let mut covered_to: Option<usize> = None;
    for span in spans {
        if covered_to.is_some_and(|c| span.0 < c) {
            continue;
        }
        covered_to = Some(span.1);
        top.push(span);
    }
    top
}

/// The JSON objects among text's top-level balanced `{…}` spans, last first. An unclosed `{` can
/// swallow the answer, so when one is left the text after the first of them is scanned once more.
/// At most `MAX_REPLY_PARSES` spans are parsed; linear in the text.
fn json_objects(text: &str) -> Vec<Value> {
    let bytes = text.as_bytes();
    let (first_spans, first_open) = brace_spans(bytes, 0);
    let mut candidates = top_level(first_spans);
    if let Some(&first_unclosed) = first_open.first() {
        let seen: HashSet<(usize, usize)> = candidates.iter().copied().collect();
        for span in top_level(brace_spans(bytes, first_unclosed + 1).0) {
            if !seen.contains(&span) {
                candidates.push(span);
            }
        }
    }
    candidates.sort_by_key(|span| std::cmp::Reverse(span.0)); // last first (stable on ties)
    candidates
        .into_iter()
        .take(MAX_REPLY_PARSES)
        .filter_map(|(start, end)| serde_json::from_str::<Value>(&text[start..end]).ok())
        .collect()
}

/// A tool call parsed out of cursor-agent's reply.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CursorToolCall {
    pub name: String,
    pub arguments: Value,
}

/// cursor-agent's reply, mapped: text content or tool calls.
#[derive(Debug, Clone, PartialEq)]
pub enum CursorReply {
    Content(String),
    ToolCalls(Vec<CursorToolCall>),
}

impl CursorReply {
    /// The JS shape (`{content}` / `{toolCalls: [{name, arguments}]}`), for golden comparison.
    pub fn to_json(&self) -> Value {
        match self {
            Self::Content(c) => json!({ "content": c }),
            Self::ToolCalls(calls) => json!({ "toolCalls": calls }),
        }
    }
}

/// cursor-agent's reply text → content or tool calls. Text around the JSON (a rule-driven header,
/// code fences) is dropped; calls to actions that were not offered are ignored; a reply with no
/// usable JSON is the text itself.
pub fn parse_cursor_reply(text: &str, tool_names: &[String]) -> CursorReply {
    let stripped = strip_ansi(text);
    let raw = stripped.trim();
    let offered: HashSet<&str> = tool_names.iter().map(String::as_str).collect();
    for value in json_objects(raw) {
        if let Some(calls) = value.get("tool_calls").and_then(Value::as_array) {
            let calls: Vec<CursorToolCall> = calls
                .iter()
                .filter_map(|call| {
                    let name = call.get("name").and_then(Value::as_str)?;
                    offered.contains(name).then(|| CursorToolCall {
                        name: name.to_string(),
                        arguments: match call.get("arguments") {
                            None | Some(Value::Null) => json!({}),
                            Some(a) => a.clone(),
                        },
                    })
                })
                .collect();
            if !calls.is_empty() {
                return CursorReply::ToolCalls(calls);
            }
        }
        let small = value.as_object().is_some_and(|o| o.len() <= 2);
        match value.get("content") {
            Some(Value::String(s)) if small => return CursorReply::Content(s.clone()),
            Some(c @ (Value::Object(_) | Value::Array(_))) if small => {
                return CursorReply::Content(c.to_string())
            }
            _ => {}
        }
    }
    CursorReply::Content(raw.to_string())
}

fn json_count(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

/// cursor-agent's `--output-format json` usage → OpenAI usage.
pub fn cursor_usage_of(result: &Value) -> Value {
    let usage = result.get("usage").unwrap_or(&Value::Null);
    let n = |k: &str| json_finite_f64(usage.get(k)).unwrap_or(0.0);
    let cached = n("cacheReadTokens");
    let prompt = n("inputTokens") + cached + n("cacheWriteTokens");
    let completion = n("outputTokens");
    json!({
        "prompt_tokens": json_count(prompt),
        "completion_tokens": json_count(completion),
        "total_tokens": json_count(prompt + completion),
        "prompt_tokens_details": { "cached_tokens": json_count(cached) },
    })
}

fn random_call_id() -> String {
    let mut raw = [0u8; 12];
    rand::rng().fill_bytes(&mut raw);
    format!("call_{}", hex_lower(&raw))
}

/// The OpenAI `chat.completion` object for a parsed reply.
pub fn chat_completion(id: &str, created: i64, model: &str, reply: &CursorReply, usage: Value) -> Value {
    let (message, finish) = match reply {
        CursorReply::Content(c) => (json!({ "role": "assistant", "content": c }), "stop"),
        CursorReply::ToolCalls(calls) => {
            let tool_calls: Vec<Value> = calls
                .iter()
                .map(|call| {
                    let arguments = match &call.arguments {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    json!({
                        "id": random_call_id(),
                        "type": "function",
                        "function": { "name": call.name, "arguments": arguments },
                    })
                })
                .collect();
            (
                json!({ "role": "assistant", "content": null, "tool_calls": tool_calls }),
                "tool_calls",
            )
        }
    };
    json!({
        "id": id,
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{ "index": 0, "message": message, "finish_reason": finish }],
        "usage": usage,
    })
}

/// The same completion as Chat Completions SSE: one delta, the finish, usage when asked, `[DONE]`.
pub fn chat_completion_sse(completion: &Value, include_usage: bool) -> String {
    let choice = &completion["choices"][0];
    let mut delta = Map::new();
    delta.insert("role".to_string(), json!("assistant"));
    if let Some(calls) = choice["message"].get("tool_calls").and_then(Value::as_array) {
        let indexed: Vec<Value> = calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                let mut obj = call.as_object().cloned().unwrap_or_default();
                obj.insert("index".to_string(), json!(index));
                Value::Object(obj)
            })
            .collect();
        delta.insert("tool_calls".to_string(), Value::Array(indexed));
    } else {
        delta.insert("content".to_string(), choice["message"]["content"].clone());
    }
    let chunk = |choices: Value, usage: Option<&Value>| {
        let mut obj = json!({
            "id": completion["id"],
            "object": "chat.completion.chunk",
            "created": completion["created"],
            "model": completion["model"],
            "choices": choices,
        });
        if let Some(u) = usage {
            obj["usage"] = u.clone();
        }
        format!("data: {obj}\n\n")
    };
    let mut out = chunk(
        json!([{ "index": 0, "delta": Value::Object(delta), "finish_reason": null }]),
        None,
    );
    out.push_str(&chunk(
        json!([{ "index": 0, "delta": {}, "finish_reason": choice["finish_reason"] }]),
        None,
    ));
    if include_usage {
        out.push_str(&chunk(json!([]), Some(&completion["usage"])));
    }
    out.push_str("data: [DONE]\n\n");
    out
}

/// An OpenAI error for a failed cursor-agent run (used when the pool itself looks fine).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFailureClass {
    pub status: u16,
    pub kind: &'static str,
    pub retry_after: Option<u64>,
}

fn retry_seconds(lower: &str) -> Option<u64> {
    for (idx, _) in lower.match_indices("retry ") {
        let rest = &lower[idx + "retry ".len()..];
        let Some(rest) = rest.strip_prefix("in ").or_else(|| rest.strip_prefix("after ")) else {
            continue;
        };
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() {
            continue;
        }
        if rest[digits.len()..].trim_start().starts_with('s') {
            return digits.parse().ok();
        }
    }
    None
}

/// A limit named only in cursor-agent's text is a passing one: `rate_limit_error` with its
/// "Retry in Ns" when given, else 5 s; a login problem is 401; anything else 502.
pub fn classify_cursor_run_failure(message: &str) -> RunFailureClass {
    let lower = message.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| lower.contains(n));
    if has(&["resource_exhausted", "usage limit", "rate limit", "too many requests", "exhausted"]) {
        return RunFailureClass {
            status: 429,
            kind: "rate_limit_error",
            retry_after: Some(retry_seconds(&lower).filter(|&s| s > 0).unwrap_or(5)),
        };
    }
    if has(&["unauthenticated", "authentication", "sign in", "login again", "log in again", "api key"]) {
        return RunFailureClass {
            status: 401,
            kind: "authentication_error",
            retry_after: None,
        };
    }
    RunFailureClass {
        status: 502,
        kind: "upstream_error",
        retry_after: None,
    }
}

/// Why no completion can run, read from the pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorPoolProblem {
    pub status: u16,
    pub kind: &'static str,
    pub message: String,
    pub retry_after: Option<u64>,
}

/// Checked before cursor-agent starts and after it fails: the lane's dead end answers
/// `resource_exhausted` for a pool whose logins all expired (and an empty pool) — only the pool
/// can tell those apart.
pub fn cursor_pool_problem(am: &AccountManager) -> Option<CursorPoolProblem> {
    let status = am.get_status(false);
    let enabled = status["accounts"]
        .as_array()
        .map(|accts| accts.iter().filter(|a| a["enabled"] != json!(false)).count())
        .unwrap_or(0);
    if enabled == 0 {
        return Some(CursorPoolProblem {
            status: 401,
            kind: "authentication_error",
            message: "TeamBuild has no enabled account. Sign in with `teambuild login`.".to_string(),
            retry_after: None,
        });
    }
    let now = now_ms();
    let working = am.enabled_non_error_account_ids();
    let any_working = am
        .list_all_accounts()
        .iter()
        .any(|a| working.contains(&a.id) && !a.expires_at.is_some_and(|e| e <= now));
    if !any_working {
        return Some(CursorPoolProblem {
            status: 401,
            kind: "authentication_error",
            message: "No TeamBuild account is signed in and working: sign in again with `teambuild login` (see `teambuild status`).".to_string(),
            retry_after: None,
        });
    }
    if am.usable_count() > 0 {
        return None;
    }
    let retry = am
        .soonest_recovery_ms(None)
        .map(|(ms, _)| ms.div_euclid(1000).max(0) as u64 + u64::from(ms % 1000 != 0))
        .map(|s| s.max(1))
        .unwrap_or(60);
    Some(CursorPoolProblem {
        status: 429,
        kind: "insufficient_quota",
        message: format!("Every TeamBuild account is out of usage. Retry in {retry}s."),
        retry_after: Some(retry),
    })
}

// ── cursor-agent runner ───────────────────────────────────────────────────────────────────────

/// One cursor-agent run's outcome.
#[derive(Debug, Default)]
pub struct CursorAgentRun {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub too_large: bool,
    /// Spawn failure (a missing binary is `ErrorKind::NotFound`).
    pub error: Option<std::io::Error>,
    /// The lane folder itself is unusable (could not be prepared, or vanished before the spawn).
    pub lane_error: bool,
    pub killed_by_shutdown: bool,
}

/// Everything one run needs.
pub struct CursorAgentCommand<'a> {
    pub bin: &'a Path,
    pub args: Vec<String>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: &'a Path,
    pub input: String,
    pub timeout: Duration,
    pub max_output_bytes: usize,
}

struct OutputBudget {
    used: AtomicUsize,
    max: usize,
    exceeded: AtomicBool,
    notify: Notify,
}

async fn read_capped<R: AsyncRead + Unpin>(mut reader: R, budget: &OutputBudget) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        if budget.exceeded.load(Ordering::Relaxed) {
            break;
        }
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let total = budget.used.fetch_add(n, Ordering::Relaxed) + n;
                if total > budget.max {
                    budget.exceeded.store(true, Ordering::Relaxed);
                    budget.notify.notify_one();
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
        }
    }
    out
}

/// Run cursor-agent once. Killed on timeout, on `shutdown`, or when its output passes
/// `max_output_bytes`; the child is also killed when this future is dropped (client hang-up).
pub async fn run_cursor_agent(
    cmd: CursorAgentCommand<'_>,
    mut shutdown: watch::Receiver<bool>,
) -> CursorAgentRun {
    let mut command = tokio::process::Command::new(cmd.bin);
    command
        .args(&cmd.args)
        .env_clear()
        .envs(cmd.env)
        .current_dir(cmd.cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    teamproxy_platform::configure_hidden_tokio_command(&mut command);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return CursorAgentRun {
                error: Some(error),
                ..Default::default()
            }
        }
    };
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let budget = OutputBudget {
        used: AtomicUsize::new(0),
        max: cmd.max_output_bytes,
        exceeded: AtomicBool::new(false),
        notify: Notify::new(),
    };
    let input = cmd.input.into_bytes();
    let io = async {
        let write = async {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(&input).await;
                let _ = stdin.shutdown().await;
            }
        };
        let out = async {
            match stdout {
                Some(s) => read_capped(s, &budget).await,
                None => Vec::new(),
            }
        };
        let err = async {
            match stderr {
                Some(s) => read_capped(s, &budget).await,
                None => Vec::new(),
            }
        };
        let ((), out, err) = tokio::join!(write, out, err);
        (out, err)
    };
    tokio::pin!(io);
    let deadline = tokio::time::sleep(cmd.timeout);
    tokio::pin!(deadline);
    let mut run = CursorAgentRun::default();
    let mut killed = false;
    let (out, err) = loop {
        tokio::select! {
            res = &mut io => break res,
            _ = &mut deadline, if !killed => {
                run.timed_out = true;
                killed = true;
                let _ = child.start_kill();
            }
            _ = budget.notify.notified(), if !killed => {
                killed = true;
                let _ = child.start_kill();
            }
            changed = shutdown.changed(), if !killed => {
                if changed.is_err() || *shutdown.borrow() {
                    run.killed_by_shutdown = true;
                    killed = true;
                    let _ = child.start_kill();
                }
            }
            _ = tokio::time::sleep(KILL_GRACE), if killed => {
                // A grandchild still holds the pipes: stop waiting for them.
                break (Vec::new(), Vec::new());
            }
        }
    };
    run.too_large = budget.exceeded.load(Ordering::Relaxed);
    if run.too_large && !killed {
        let _ = child.start_kill();
    }
    run.code = match tokio::time::timeout(KILL_GRACE, child.wait()).await {
        Ok(Ok(status)) => status.code(),
        _ => {
            let _ = child.start_kill();
            None
        }
    };
    run.stdout = String::from_utf8_lossy(&out).into_owned();
    run.stderr = String::from_utf8_lossy(&err).into_owned();
    run
}

// ── The lane & OpenAI surface for one Cursor pool ─────────────────────────────────────────────

/// Where the cursor-agent binary came from (for the "not found" message).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorBinSource {
    /// `cursorOpenAI.bin` in the pool config.
    Config,
    /// `TEAMBUILD_CURSOR_BIN` / `TEAMCURSOR_CURSOR_BIN`, a default install dir, or `PATH`
    /// (`teamproxy_core::cli_tools::resolve_external_cli_bin`).
    Resolved,
}

/// Settings for one pool's lane (`cursorOpenAI` in the pool config).
#[derive(Debug, Clone)]
pub struct CursorLaneOptions {
    /// Lane folder (`cursorOpenAI.dir`, else `<config file without .json>.openai`).
    pub dir: PathBuf,
    /// The configured binary for [`CursorBinSource::Config`]; a `Resolved` lane looks its binary up
    /// at every run and never launches this one (the bare name).
    pub bin: PathBuf,
    pub bin_source: CursorBinSource,
    /// The pool's public port (the lane's children dial `http://localhost:<port>/teamcursor-lane`).
    pub port: u16,
    pub timeout: Duration,
    pub max_concurrent: usize,
    pub max_output_bytes: usize,
    /// Parent environment the lane whitelist reads; `None` = this process's at each run.
    pub parent_env: Option<Vec<(OsString, OsString)>>,
}

impl CursorLaneOptions {
    /// The lane for a Cursor pool config; `None` for other pools or `cursorOpenAI.enabled: false`.
    /// `cursorOpenAI` keys: `enabled`, `dir`, `bin` (cursor-agent path; else TEAMBUILD_CURSOR_BIN /
    /// TEAMCURSOR_CURSOR_BIN → default install dirs → PATH), `timeoutMs`, `maxConcurrent`.
    pub fn from_config(config: &TeamProxyConfig, config_path: Option<&Path>, port: u16) -> Option<Self> {
        if config.pool_kind() != PoolKind::Cursor {
            return None;
        }
        let opts = config.extra.get("cursorOpenAI").cloned().unwrap_or(Value::Null);
        if opts.get("enabled") == Some(&Value::Bool(false)) {
            return None;
        }
        let str_opt = |key: &str| {
            opts.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let dir = str_opt("dir")
            .map(teamproxy_platform::expand_tilde)
            .or_else(|| config_path.map(|p| p.with_extension("openai")))
            .unwrap_or_else(|| teamproxy_platform::default_config_dir().join("teambuild.openai"));
        let (bin, bin_source) = match str_opt("bin") {
            Some(b) => (teamproxy_platform::expand_tilde(b), CursorBinSource::Config),
            None => (PathBuf::from("cursor-agent"), CursorBinSource::Resolved),
        };
        // `0` would kill every run at once: non-positive means "use the default".
        let timeout_ms = json_finite_f64(opts.get("timeoutMs"))
            .filter(|v| *v > 0.0)
            .map(|v| v as u64)
            .unwrap_or(CURSOR_OPENAI_DEFAULT_TIMEOUT_MS);
        let max_concurrent = json_finite_f64(opts.get("maxConcurrent"))
            .map(|v| (v.max(1.0)) as usize)
            .unwrap_or(CURSOR_OPENAI_DEFAULT_MAX_CONCURRENT);
        Some(Self {
            dir,
            bin,
            bin_source,
            port,
            timeout: Duration::from_millis(timeout_ms),
            max_concurrent,
            max_output_bytes: CURSOR_AGENT_MAX_OUTPUT_BYTES,
            parent_env: None,
        })
    }
}

struct ModelsCache {
    at: i64,
    list: Vec<CursorModel>,
}

/// The lane and the OpenAI surface for one Cursor pool (`Arc` it; share it with the HTTP/1.1
/// handler).
pub struct CursorLane {
    opts: CursorLaneOptions,
    bin_resolver: Box<dyn Fn() -> Result<PathBuf, UnifiedCliOnly> + Send + Sync>,
    inflight: AtomicUsize,
    models: AsyncMutex<Option<ModelsCache>>,
    shutdown: watch::Sender<bool>,
    prune_started: AtomicBool,
}

struct InflightGuard<'a>(&'a AtomicUsize);
impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn error_response(
    status: u16,
    kind: &str,
    message: &str,
    retry_after: Option<u64>,
) -> Response<Full<Bytes>> {
    let mut builder = Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY))
        .header("content-type", "application/json");
    if let Some(secs) = retry_after {
        builder = builder.header("retry-after", secs.to_string());
    }
    builder
        .body(Full::new(Bytes::from(
            json!({ "error": { "message": message, "type": kind, "code": null } }).to_string(),
        )))
        .unwrap()
}

fn problem_response(p: &CursorPoolProblem) -> Response<Full<Bytes>> {
    error_response(p.status, p.kind, &p.message, p.retry_after)
}

/// Only the Grok unified build is there: nothing was started (not the same answer as "not found").
fn unified_only_response(unified: &UnifiedCliOnly) -> Response<Full<Bytes>> {
    error_response(503, "cursor_cli_unified_only", &format!("TeamBuild: {unified}"), None)
}

/// `Cursor CLI not found` text for a binary that could not be started.
pub fn cursor_cli_not_found_message(bin: &Path, source: CursorBinSource) -> String {
    if bin == Path::new("cursor-agent") {
        return "Cursor CLI (cursor-agent) not found in PATH. Install it first.".to_string();
    }
    let explicit_env = external_cli_for_pool(PoolKind::Cursor).and_then(active_env_override);
    match (source, explicit_env) {
        (CursorBinSource::Config, _) => format!(
            "Cursor CLI not found at {} — check cursorOpenAI.bin.",
            bin.display()
        ),
        (CursorBinSource::Resolved, Some(var)) => format!(
            "Cursor CLI not found at {} — check {var}.",
            bin.display()
        ),
        (CursorBinSource::Resolved, None) => {
            format!("Cursor CLI not found at {}. Install it first.", bin.display())
        }
    }
}

impl CursorLane {
    pub fn new(opts: CursorLaneOptions) -> Arc<Self> {
        Self::with_bin_resolver(opts, resolve_cursor_bin)
    }

    fn with_bin_resolver(
        opts: CursorLaneOptions,
        resolver: impl Fn() -> Result<PathBuf, UnifiedCliOnly> + Send + Sync + 'static,
    ) -> Arc<Self> {
        let (shutdown, _) = watch::channel(false);
        Arc::new(Self {
            opts,
            bin_resolver: Box::new(resolver),
            inflight: AtomicUsize::new(0),
            models: AsyncMutex::new(None),
            shutdown,
            prune_started: AtomicBool::new(false),
        })
    }

    pub fn options(&self) -> &CursorLaneOptions {
        &self.opts
    }

    fn resolve_bin(&self) -> Result<PathBuf, UnifiedCliOnly> {
        match self.opts.bin_source {
            CursorBinSource::Config => Ok(self.opts.bin.clone()),
            CursorBinSource::Resolved => (self.bin_resolver)(),
        }
    }

    /// Completions running right now.
    pub fn inflight(&self) -> usize {
        self.inflight.load(Ordering::Relaxed)
    }

    /// Take one of `max` completion slots (CAS, so a burst cannot overshoot).
    fn try_reserve_slot(&self, max: usize) -> bool {
        let mut cur = self.inflight.load(Ordering::Acquire);
        while cur < max {
            match self
                .inflight
                .compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
        false
    }

    /// Kill every cursor-agent still running and refuse new runs (proxy shutdown).
    pub fn kill_live_agents(&self) {
        self.shutdown.send_replace(true);
    }

    fn start_prune_timer(self: &Arc<Self>, home: PathBuf) {
        if self.prune_started.swap(true, Ordering::Relaxed) {
            return;
        }
        let weak: Weak<Self> = Arc::downgrade(self);
        let mut shutdown = self.shutdown.subscribe();
        tokio::spawn(async move {
            let every = Duration::from_millis((CURSOR_LANE_CHAT_KEEP_MS / 6) as u64);
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(every) => {}
                    _ = shutdown.changed() => return,
                }
                if weak.upgrade().is_none() {
                    return;
                }
                let home = home.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    prune_cursor_lane_chats(&home, now_ms(), CURSOR_LANE_CHAT_KEEP_MS)
                })
                .await;
            }
        });
    }

    async fn run(self: &Arc<Self>, bin: &Path, args: &[&str], input: String) -> CursorAgentRun {
        if *self.shutdown.borrow() {
            return CursorAgentRun {
                killed_by_shutdown: true,
                ..Default::default()
            };
        }
        let dir = self.opts.dir.clone();
        let lane = tokio::task::spawn_blocking(move || {
            let lane = prepare_cursor_lane_home(&dir)?;
            enforce_cursor_lane_config(&lane.home)?;
            Ok::<_, anyhow::Error>(lane)
        })
        .await;
        let lane = match lane {
            Ok(Ok(lane)) => lane,
            Ok(Err(e)) => {
                return CursorAgentRun {
                    error: Some(std::io::Error::other(e.to_string())),
                    lane_error: true,
                    ..Default::default()
                };
            }
            Err(e) => {
                return CursorAgentRun {
                    error: Some(std::io::Error::other(e.to_string())),
                    lane_error: true,
                    ..Default::default()
                };
            }
        };
        self.start_prune_timer(lane.home.clone());
        let parent = self
            .opts
            .parent_env
            .clone()
            .unwrap_or_else(|| std::env::vars_os().collect());
        let env = cursor_lane_env(
            parent,
            self.opts.port,
            &lane.home,
            cursor_lane_api_key(),
            teamproxy_platform::platform_name() == "windows",
        );
        let mut full_args: Vec<String> = CURSOR_LANE_FLAGS.iter().map(|s| s.to_string()).collect();
        full_args.extend(args.iter().map(|s| s.to_string()));
        full_args.push("--workspace".to_string());
        full_args.push(lane.workspace.to_string_lossy().into_owned());
        let mut result = run_cursor_agent(
            CursorAgentCommand {
                bin,
                args: full_args,
                env,
                cwd: &lane.workspace,
                input,
                timeout: self.opts.timeout,
                max_output_bytes: self.opts.max_output_bytes,
            },
            self.shutdown.subscribe(),
        )
        .await;
        // A missing cwd is reported as NotFound too: only with the workspace present is it the binary's.
        if result
            .error
            .as_ref()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            && !lane.workspace.exists()
        {
            result.lane_error = true;
        }
        let home = lane.home.clone();
        let _ = tokio::task::spawn_blocking(move || {
            prune_cursor_lane_chats(&home, now_ms(), CURSOR_LANE_CHAT_KEEP_MS)
        })
        .await;
        result
    }

    fn failure(&self, result: &CursorAgentRun, bin: &Path, am: &AccountManager) -> Response<Full<Bytes>> {
        if let Some(err) = &result.error {
            if err.kind() == std::io::ErrorKind::NotFound && !result.lane_error {
                return error_response(
                    503,
                    "cursor_cli_not_found",
                    &cursor_cli_not_found_message(bin, self.opts.bin_source),
                    None,
                );
            }
            if result.lane_error {
                return error_response(
                    502,
                    "upstream_error",
                    &format!(
                        "TeamBuild: the lane folder {} is not usable: {err}",
                        self.opts.dir.display()
                    ),
                    None,
                );
            }
            return error_response(
                502,
                "upstream_error",
                &format!("cursor-agent could not start: {err}"),
                None,
            );
        }
        if result.killed_by_shutdown {
            return error_response(
                503,
                "upstream_error",
                "TeamBuild: the proxy is shutting down; cursor-agent was stopped.",
                Some(1),
            );
        }
        if result.too_large {
            return error_response(
                502,
                "upstream_error",
                "TeamBuild: cursor-agent printed more than 16 MiB; the run was stopped.",
                None,
            );
        }
        if result.timed_out {
            return error_response(
                504,
                "timeout_error",
                &format!(
                    "cursor-agent did not answer within {} s",
                    (self.opts.timeout.as_millis() as f64 / 1000.0).round() as u64
                ),
                None,
            );
        }
        // The run may have parked or throttled the last account: the pool says why better than the CLI.
        if let Some(problem) = cursor_pool_problem(am) {
            return problem_response(&problem);
        }
        let text = if result.stderr.is_empty() {
            &result.stdout
        } else {
            &result.stderr
        };
        // The child's own output goes back to the client and the log: never with a secret in it.
        let cleaned = redact_log_line(&strip_ansi(text));
        let mut message: String = cleaned.trim().chars().take(2000).collect();
        if message.is_empty() {
            message = format!(
                "cursor-agent exited with code {}",
                result.code.map_or_else(|| "null".to_string(), |c| c.to_string())
            );
        }
        let class = classify_cursor_run_failure(&message);
        let starts_with_teambuild = message
            .strip_prefix("TeamBuild")
            .is_some_and(|rest| {
                rest.chars()
                    .next()
                    .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
            });
        let message = if starts_with_teambuild {
            message
        } else {
            format!("TeamBuild: {message}")
        };
        tracing::warn!(
            "[{}] cursor-agent run failed (exit {}, HTTP {}): {message}",
            PoolKind::Cursor.display_title(),
            result.code.map_or_else(|| "none".to_string(), |c| c.to_string()),
            class.status
        );
        error_response(class.status, class.kind, &message, class.retry_after)
    }

    async fn list_models(self: &Arc<Self>, am: &AccountManager) -> Response<Full<Bytes>> {
        // Holding the lock across the run makes concurrent lists share one cursor-agent.
        let mut cache = self.models.lock().await;
        let fresh = cache.as_ref().is_some_and(|c| now_ms() - c.at <= MODELS_TTL_MS);
        if !fresh {
            if let Some(problem) = cursor_pool_problem(am).filter(|p| p.status == 401) {
                return problem_response(&problem); // an exhausted account still lists models
            }
            let bin = match self.resolve_bin() {
                Ok(bin) => bin,
                Err(unified) => return unified_only_response(&unified),
            };
            let result = self.run(&bin, &["--list-models"], String::new()).await;
            let list = if result.code == Some(0) {
                parse_cursor_models(&result.stdout)
            } else {
                Vec::new()
            };
            if list.is_empty() {
                if result.code == Some(0) {
                    let listed_none = CursorAgentRun {
                        code: Some(1),
                        stderr: "cursor-agent listed no models".to_string(),
                        ..Default::default()
                    };
                    return self.failure(&listed_none, &bin, am);
                }
                return self.failure(&result, &bin, am);
            }
            *cache = Some(ModelsCache { at: now_ms(), list });
        }
        let data: Vec<Value> = cache
            .as_ref()
            .map(|c| {
                c.list
                    .iter()
                    .map(|m| json!({ "id": m.id, "object": "model", "created": 0, "owned_by": "cursor", "name": m.name }))
                    .collect()
            })
            .unwrap_or_default();
        json_ok(json!({ "object": "list", "data": data }), &[])
    }

    async fn complete(self: &Arc<Self>, body: &[u8], am: &AccountManager) -> Response<Full<Bytes>> {
        let body: Value = if body.iter().all(u8::is_ascii_whitespace) {
            json!({})
        } else {
            match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(_) => {
                    return error_response(400, "invalid_request_error", "The body is not JSON.", None)
                }
            }
        };
        if !body
            .get("messages")
            .and_then(Value::as_array)
            .is_some_and(|m| !m.is_empty())
        {
            return error_response(400, "invalid_request_error", "messages is required.", None);
        }
        let model = body
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or("auto")
            .to_string();
        if !is_cursor_model_id(&model) {
            return error_response(
                400,
                "invalid_request_error",
                &format!("Unknown model: {model}"),
                None,
            );
        }
        if let Some(problem) = cursor_pool_problem(am) {
            return problem_response(&problem);
        }
        let bin = match self.resolve_bin() {
            Ok(bin) => bin,
            Err(unified) => return unified_only_response(&unified),
        };
        let max = self.opts.max_concurrent.max(1);
        if !self.try_reserve_slot(max) {
            return error_response(
                429,
                "rate_limit_error",
                &format!("TeamBuild: {max} completions are already running."),
                Some(5),
            );
        }
        let _slot = InflightGuard(&self.inflight);
        let mut args = vec!["-p", "--output-format", "json", "--mode", "ask", "--trust"];
        if model != "auto" {
            args.push("--model");
            args.push(&model);
        }
        let started = now_ms();
        let result = self.run(&bin, &args, build_cursor_prompt(&body)).await;
        let parsed: Option<Value> = serde_json::from_str(result.stdout.trim()).ok();
        let is_error = parsed
            .as_ref()
            .is_some_and(|p| truthy(p.get("is_error")));
        let reply_text = parsed
            .as_ref()
            .and_then(|p| p.get("result"))
            .and_then(Value::as_str);
        let Some(reply_text) = reply_text.filter(|_| result.code == Some(0) && !is_error) else {
            if is_error {
                let msg = parsed
                    .as_ref()
                    .and_then(|p| p.get("result"))
                    .filter(|r| truthy(Some(r)))
                    .map(|r| match r {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .unwrap_or_else(|| result.stderr.clone());
                let as_error = CursorAgentRun {
                    code: result.code,
                    stderr: msg,
                    stdout: result.stdout.clone(),
                    ..Default::default()
                };
                return self.failure(&as_error, &bin, am);
            }
            return self.failure(&result, &bin, am);
        };
        let parsed = parsed.as_ref().unwrap_or(&Value::Null);
        let reply = parse_cursor_reply(reply_text, &offered_tool_names(&body));
        let completion = chat_completion(
            &format!("chatcmpl-{}", uuid::Uuid::new_v4()),
            now_ms().div_euclid(1000),
            &model,
            &reply,
            cursor_usage_of(parsed),
        );
        let run_ms = (now_ms() - started).to_string();
        let model_ms = json_finite_f64(parsed.get("duration_ms"))
            .map(json_count)
            .unwrap_or(json!(0))
            .to_string();
        let timing = [("x-teamcursor-run-ms", run_ms), ("x-teamcursor-model-ms", model_ms)];
        if truthy(body.get("stream")) {
            let include_usage =
                body.get("stream_options").and_then(|o| o.get("include_usage")) == Some(&Value::Bool(true));
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .header("cache-control", "no-cache");
            for (k, v) in &timing {
                builder = builder.header(*k, v.as_str());
            }
            return builder
                .body(Full::new(Bytes::from(chat_completion_sse(&completion, include_usage))))
                .unwrap();
        }
        json_ok(completion, &timing)
    }

    /// The OpenAI surface for a path `is_cursor_openai_path` accepts (`/v1/models`,
    /// `/v1/chat/completions`, `/openai/v1/...`; query allowed). `body` is the already-buffered
    /// request body (the caller enforces `maxRequestBytes`). When the client hangs up, the caller
    /// drops this future and the running cursor-agent is killed.
    ///
    /// A completion must say `Content-Type: application/json` (415 otherwise): a browser page can
    /// send a "simple" cross-site `text/plain` POST without a CORS preflight, never a JSON one.
    pub async fn handle_openai(
        self: &Arc<Self>,
        method: &Method,
        path: &str,
        headers: &HeaderMap,
        body: &[u8],
        am: &AccountManager,
    ) -> Response<Full<Bytes>> {
        let pathname = cursor_openai_pathname(path); // same folding as `is_cursor_openai_path`
        let route = pathname
            .strip_prefix("/openai")
            .filter(|rest| rest == &"/v1" || rest.starts_with("/v1/"))
            .unwrap_or(pathname);
        if route == "/v1/models" && *method == Method::GET {
            return self.list_models(am).await;
        }
        if route == "/v1/chat/completions" && *method == Method::POST {
            if !teamproxy_core::byok::is_json_content_type(headers) {
                return error_response(
                    415,
                    "invalid_request_error",
                    "TeamBuild: send the completion as Content-Type: application/json.",
                    None,
                );
            }
            return self.complete(body, am).await;
        }
        error_response(
            404,
            "not_found_error",
            &format!(
                "Not on the TeamBuild OpenAI surface: {method} {pathname}. Use GET /v1/models or POST /v1/chat/completions."
            ),
            None,
        )
    }
}

impl Drop for CursorLane {
    fn drop(&mut self) {
        self.shutdown.send_replace(true);
    }
}

fn json_ok(value: Value, headers: &[(&str, String)]) -> Response<Full<Bytes>> {
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json");
    for (k, v) in headers {
        builder = builder.header(*k, v.as_str());
    }
    builder.body(Full::new(Bytes::from(value.to_string()))).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use std::sync::Mutex;
    use teamproxy_core::config::AccountConfig;
    use teamproxy_testkit::HANG_GUARD;

    fn cursor_am() -> AccountManager {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Cursor);
        cfg.accounts.push(AccountConfig {
            name: "u1".to_string(),
            enabled: Some(true),
            access_token: Some("tok-u1".to_string()),
            ..Default::default()
        });
        AccountManager::from_config(&cfg)
    }

    fn test_lane_opts(dir: PathBuf, bin: PathBuf, bin_source: CursorBinSource) -> CursorLaneOptions {
        CursorLaneOptions {
            dir,
            bin,
            bin_source,
            port: 3460,
            timeout: HANG_GUARD,
            max_concurrent: 2,
            max_output_bytes: 1024 * 1024,
            parent_env: Some(vec![("PATH".into(), OsString::new())]),
        }
    }

    #[tokio::test]
    async fn resolved_cursor_bin_is_re_resolved_after_post_start_install() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("cursor-agent-not-installed-yet");
        let resolved_target = Arc::new(Mutex::new(missing.clone()));
        let resolver_calls = Arc::new(AtomicUsize::new(0));

        let target_in = resolved_target.clone();
        let calls_in = resolver_calls.clone();
        let lane = CursorLane::with_bin_resolver(
            test_lane_opts(tmp.path().join("lane"), missing.clone(), CursorBinSource::Resolved),
            move || {
                calls_in.fetch_add(1, Ordering::SeqCst);
                Ok(target_in.lock().unwrap().clone())
            },
        );
        let am = cursor_am();

        // Before install: returns 503 cursor_cli_not_found.
        let r1 = lane
            .handle_openai(&Method::GET, "/v1/models", &HeaderMap::new(), b"", &am)
            .await;
        assert_eq!(r1.status(), StatusCode::SERVICE_UNAVAILABLE);
        let b1: Value = serde_json::from_slice(&r1.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(b1["error"]["type"], "cursor_cli_not_found");

        // Now cursor-agent gets installed without restarting the server.
        *resolved_target.lock().unwrap() = std::env::current_exe().unwrap();

        let r2 = lane
            .handle_openai(&Method::GET, "/v1/models", &HeaderMap::new(), b"", &am)
            .await;
        let status2 = r2.status();
        let b2: Value = serde_json::from_slice(&r2.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_ne!(
            b2["error"]["type"], "cursor_cli_not_found",
            "resolved bin must be re-resolved on run so post-start install works without restart (status={status2}, body={b2})"
        );
        assert!(
            resolver_calls.load(Ordering::SeqCst) >= 2,
            "resolver must be consulted per run for CursorBinSource::Resolved"
        );
    }

    #[tokio::test]
    async fn only_the_unified_build_answers_503_and_starts_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let lane_dir = tmp.path().join("lane");
        let unified = UnifiedCliOnly { path: tmp.path().join("cursor-agent") };
        let refused = unified.clone();
        let lane = CursorLane::with_bin_resolver(
            test_lane_opts(lane_dir.clone(), PathBuf::from("cursor-agent"), CursorBinSource::Resolved),
            move || Err(refused.clone()),
        );
        let am = cursor_am();
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        let chat = br#"{"model":"composer-2.5","messages":[{"role":"user","content":"hi"}]}"#;
        for (method, path, body) in
            [(Method::GET, "/v1/models", &b""[..]), (Method::POST, "/v1/chat/completions", &chat[..])]
        {
            let r = lane.handle_openai(&method, path, &headers, body, &am).await;
            assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
            let b: Value = serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
            assert_eq!(b["error"]["type"], "cursor_cli_unified_only", "{path}");
            assert_eq!(b["error"]["message"], format!("TeamBuild: {unified}"), "{path}");
        }
        // A run prepares the lane folder before it spawns: none exists, so nothing was started.
        assert!(!lane_dir.exists());
        assert_eq!(lane.inflight(), 0);
    }

    #[tokio::test]
    async fn config_cursor_bin_never_overrides_explicit_path_with_resolver() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("explicit-missing-cursor-agent");
        let resolver_calls = Arc::new(AtomicUsize::new(0));
        let calls_in = resolver_calls.clone();
        let lane = CursorLane::with_bin_resolver(
            test_lane_opts(tmp.path().join("lane"), missing.clone(), CursorBinSource::Config),
            move || {
                calls_in.fetch_add(1, Ordering::SeqCst);
                Ok(std::env::current_exe().unwrap())
            },
        );
        let am = cursor_am();

        let r = lane
            .handle_openai(&Method::GET, "/v1/models", &HeaderMap::new(), b"", &am)
            .await;
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        let b: Value = serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(b["error"]["type"], "cursor_cli_not_found");
        assert_eq!(resolver_calls.load(Ordering::SeqCst), 0);
    }
}
