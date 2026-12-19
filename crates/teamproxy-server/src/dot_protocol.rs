//! Wire translation between OpenAI Responses API (`/codex/responses`, `/v1/responses`) / Chat
//! Completions (`/v1/chat/completions`) and the local ChatGPT Dot bridge spool.

use anyhow::{anyhow, bail, Result};
use rand::RngCore;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

use teamproxy_core::config::now_ms;
use teamproxy_core::dot_bridge::{
    resolve_dot_spec, DotBridgeConfig, DotToolCall, DotToolSchema, DotTransportMode, DotTurnReply,
    ResolvedDotSpec, TurnSubmission,
};

const MAX_INLINE_PROMPT_CHARS: usize = 42_000;
const MAX_SINGLE_OUTPUT_CHARS: usize = 14_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DotRoute {
    Models,
    Responses,
    ChatCompletions,
    Unsupported,
}

pub fn classify_dot_route(method: &http::Method, pathname: &str) -> DotRoute {
    let trimmed = pathname.trim_end_matches('/');
    let norm = if trimmed.is_empty() { "/" } else { trimmed };
    if *method == http::Method::GET
        && matches!(
            norm,
            "/models" | "/v1/models" | "/codex/models" | "/codex/v1/models"
        )
    {
        return DotRoute::Models;
    }
    if *method == http::Method::POST {
        if matches!(
            norm,
            "/responses" | "/v1/responses" | "/codex/responses" | "/codex/v1/responses"
        ) {
            return DotRoute::Responses;
        }
        if matches!(
            norm,
            "/chat/completions"
                | "/v1/chat/completions"
                | "/codex/chat/completions"
                | "/codex/v1/chat/completions"
        ) {
            return DotRoute::ChatCompletions;
        }
    }
    DotRoute::Unsupported
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientToolKind {
    Function,
    Custom,
}

#[derive(Debug, Clone)]
pub struct ParsedDotRequest {
    pub stream: bool,
    pub spec: ResolvedDotSpec,
    pub submission: TurnSubmission,
    pub tool_kinds: BTreeMap<String, ClientToolKind>,
    pub estimated_input_tokens: u64,
}

fn random_hex(bytes_len: usize) -> String {
    let mut buf = vec![0u8; bytes_len];
    rand::rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

fn short_session_label(headers: &http::HeaderMap, body: &Value) -> Option<String> {
    for hname in [
        "x-teamcodex-invocation",
        "session_id",
        "x-session-id",
        "conversation_id",
    ] {
        if let Some(val) = headers
            .get(hname)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mut h = Sha256::new();
            h.update(val.as_bytes());
            return Some(format!("s{}", &hex::encode(h.finalize())[..8]));
        }
    }
    if let Some(prev) = body
        .get("previous_response_id")
        .or_else(|| body.get("prompt_cache_key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut h = Sha256::new();
        h.update(prev.as_bytes());
        return Some(format!("s{}", &hex::encode(h.finalize())[..8]));
    }
    None
}

fn extract_content_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    let Some(arr) = content.as_array() else {
        return String::new();
    };
    let mut parts = Vec::new();
    for item in arr {
        if let Some(s) = item.as_str() {
            if !s.trim().is_empty() {
                parts.push(s.to_string());
            }
            continue;
        }
        let Some(obj) = item.as_object() else {
            continue;
        };
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" | "input_text" | "output_text" => {
                if let Some(t) = obj.get("text").and_then(Value::as_str) {
                    parts.push(t.to_string());
                }
            }
            "image_url" | "input_image" | "image" => {
                parts.push("[image omitted: ChatGPT Dot bridge is text-only]".to_string());
            }
            _ => {
                if let Some(t) = obj.get("text").and_then(Value::as_str) {
                    parts.push(t.to_string());
                }
            }
        }
    }
    parts.join("\n")
}

fn extract_effort_from_body(body: &Value) -> Option<&str> {
    body.get("reasoning_effort")
        .and_then(Value::as_str)
        .or_else(|| {
            body.get("reasoning")
                .and_then(Value::as_object)
                .and_then(|r| r.get("effort"))
                .and_then(Value::as_str)
        })
}

fn normalize_tool_choice_str(raw: Option<&Value>) -> String {
    let Some(val) = raw else {
        return "auto".to_string();
    };
    if let Some(s) = val.as_str() {
        return match s {
            "none" | "auto" | "required" => s.to_string(),
            _ => "auto".to_string(),
        };
    }
    if let Some(obj) = val.as_object() {
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| {
                obj.get("function")
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("")
            .trim();
        if !name.is_empty() {
            return format!("function:{name}");
        }
    }
    "auto".to_string()
}

fn parse_tools_array(
    raw_tools: Option<&Value>,
) -> (Vec<DotToolSchema>, BTreeMap<String, ClientToolKind>) {
    let mut schemas = Vec::new();
    let mut kinds = BTreeMap::new();
    let Some(arr) = raw_tools.and_then(Value::as_array) else {
        return (schemas, kinds);
    };
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let ttype = obj.get("type").and_then(Value::as_str).unwrap_or("function");
        if ttype == "custom" {
            let Some(name) = obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let desc = obj
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("Custom freeform client tool")
                .trim();
            schemas.push(DotToolSchema {
                name: name.to_string(),
                description: format!(
                    "{desc} (Custom freeform tool: pass {{\"input\": \"<raw string input>\"}} as arguments)"
                ),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "input": {
                            "type": "string",
                            "description": "Exact raw text input for this custom tool (for apply_patch, the full *** Begin Patch ... *** End Patch block)."
                        }
                    },
                    "required": ["input"],
                    "additionalProperties": false
                }),
            });
            kinds.insert(name.to_string(), ClientToolKind::Custom);
            continue;
        }
        if ttype != "function" {
            continue;
        }
        let fn_obj = obj
            .get("function")
            .and_then(Value::as_object)
            .unwrap_or(obj);
        let Some(name) = fn_obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let desc = fn_obj
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let params = fn_obj
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        schemas.push(DotToolSchema {
            name: name.to_string(),
            description: desc,
            parameters: params,
        });
        kinds.insert(name.to_string(), ClientToolKind::Function);
    }
    (schemas, kinds)
}

fn middle_truncate(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    let head_len = (max_chars * 2 / 3).max(120);
    let tail_len = max_chars.saturating_sub(head_len + 48).max(80);
    if head_len + tail_len >= chars.len() {
        return text.to_string();
    }
    let head: String = chars[..head_len].iter().collect();
    let tail: String = chars[chars.len() - tail_len..].iter().collect();
    let omitted = chars.len() - head_len - tail_len;
    format!("{head}\n...[truncated {omitted} chars]...\n{tail}")
}

fn build_dot_prompt(
    transport: DotTransportMode,
    spec: &ResolvedDotSpec,
    system_text: &str,
    turns: &[String],
    tools: &[DotToolSchema],
    tool_choice: &str,
) -> String {
    let mut header = vec![
        format!(
            "[TeamCodex -> ChatGPT Dot Turn]\nSub-lane spec: model={}, reasoning_effort={}, task_name={}, fork_turns=\"{}\"",
            spec.dot_model, spec.reasoning_effort, spec.task_name, spec.fork_turns
        ),
        match transport {
            DotTransportMode::Ego => "SESSION ISOLATION: Answer ONLY the instructions, conversation, and tool outputs inside THIS message. Ignore unrelated earlier topics in the Dot chat room.".to_string(),
            DotTransportMode::Tunnel => "SESSION ISOLATION: Use ONLY the instructions, conversation, and tool outputs in THIS turn (or gjc_context for this seq). Ignore unrelated earlier Dot chat topics.".to_string(),
        },
    ];

    if !tools.is_empty() && tool_choice != "none" {
        match transport {
            DotTransportMode::Ego => {
                let mut catalog = vec![
                    "HOST TOOLS AVAILABLE (local TeamCodex client tools):\n\
                     - When you need one or more local host tools (file reads, `apply_patch` edits, shell commands, etc.), emit a fenced block in this EXACT format:\n\
                     ```teamproxy-tool-calls\n\
                     {\"tool_calls\":[{\"name\":\"<tool_name>\",\"arguments\":{...}}]}\n\
                     ```\n\
                     - Do NOT run local host tools inside your cloud container; output the `teamproxy-tool-calls` block so the local TeamCodex client runs them and returns `[tool_output ...]` on the next turn.\n\
                     - When no host tool call is needed, answer directly in plain text without a `teamproxy-tool-calls` block."
                        .to_string(),
                ];
                for t in tools.iter().take(32) {
                    let short_desc: String = t.description.chars().take(160).collect();
                    let schema_compact = serde_json::to_string(&t.parameters)
                        .unwrap_or_else(|_| "{}".to_string());
                    let short_schema = middle_truncate(&schema_compact, 600);
                    catalog.push(format!(
                        "- {} — {}\n  parameters: {}",
                        t.name, short_desc, short_schema
                    ));
                }
                if tools.len() > 32 {
                    catalog.push(format!("... (+{} more tools)", tools.len() - 32));
                }
                if tool_choice != "auto" {
                    catalog.push(format!("Requested tool_choice: {tool_choice}"));
                }
                header.push(catalog.join("\n"));
            }
            DotTransportMode::Tunnel => {
                let mut catalog = vec![
                    "HOST TOOLS AVAILABLE (mode=\"tools\"): When you need local file reads, edits/patches, or shell commands, answer via `gjc_send(reply_to=<seq>, tool_calls=[{\"name\": \"...\", \"arguments\": {...}}])` and immediately call `gjc_receive(after_seq=<returned_seq>, wait_seconds=20)` to continue with the host tool output in the same run.".to_string(),
                ];
                for t in tools.iter().take(32) {
                    let short_desc: String = t.description.chars().take(140).collect();
                    catalog.push(format!("- {}: {}", t.name, short_desc));
                }
                if tools.len() > 32 {
                    catalog.push(format!(
                        "... (+{} more tools; inspect full schemas via gjc_context(seq=<seq>, part=\"tools\"))",
                        tools.len() - 32
                    ));
                }
                if tool_choice != "auto" {
                    catalog.push(format!("Requested tool_choice: {tool_choice}"));
                }
                header.push(catalog.join("\n"));
            }
        }
    }

    if !system_text.trim().is_empty() {
        let sys_cap = match transport {
            DotTransportMode::Ego => 8_000,
            DotTransportMode::Tunnel => 4_000,
        };
        let sys_excerpt = middle_truncate(system_text.trim(), sys_cap);
        let label = match transport {
            DotTransportMode::Ego => "[System Instructions]",
            DotTransportMode::Tunnel => {
                "[System Instructions (full text in gjc_context part=\"system\")]"
            }
        };
        header.push(format!("{label}\n{sys_excerpt}"));
    }

    let prefix = header.join("\n\n");
    let budget = MAX_INLINE_PROMPT_CHARS.saturating_sub(prefix.chars().count() + 128).max(4_000);

    let mut selected_rev = Vec::new();
    let mut used = 0usize;
    for turn in turns.iter().rev() {
        let t_chars = turn.chars().count();
        if !selected_rev.is_empty() && used + t_chars + 4 > budget {
            break;
        }
        selected_rev.push(middle_truncate(turn, budget));
        used += t_chars + 2;
    }
    selected_rev.reverse();
    let skipped = turns.len().saturating_sub(selected_rev.len());
    let conv_block = if skipped > 0 {
        match transport {
            DotTransportMode::Ego => format!(
                "...[{skipped} earlier items omitted]...\n\n{}",
                selected_rev.join("\n\n")
            ),
            DotTransportMode::Tunnel => format!(
                "...[{skipped} earlier items omitted; full history in gjc_context(seq=<seq>, part=\"messages\")]...\n\n{}",
                selected_rev.join("\n\n")
            ),
        }
    } else {
        selected_rev.join("\n\n")
    };

    format!("{prefix}\n\n[Conversation]\n{conv_block}")
}

/// Parse an OpenAI `/codex/responses` (or `/v1/responses`) JSON request into a Dot turn submission.
pub fn parse_responses_request(
    body_bytes: &[u8],
    headers: &http::HeaderMap,
    cfg: &DotBridgeConfig,
) -> Result<ParsedDotRequest> {
    let body: Value = serde_json::from_slice(body_bytes)
        .map_err(|e| anyhow!("Invalid Responses JSON body: {e}"))?;
    let obj = body
        .as_object()
        .ok_or_else(|| anyhow!("Responses request body must be a JSON object"))?;

    let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let session = short_session_label(headers, &body);
    let spec = resolve_dot_spec(
        obj.get("model").and_then(Value::as_str),
        extract_effort_from_body(&body),
        &cfg.default_dot_model,
        &cfg.default_effort,
        session.as_deref(),
    );

    let mut system_parts = Vec::new();
    if let Some(instr) = obj.get("instructions").and_then(Value::as_str) {
        if !instr.trim().is_empty() {
            system_parts.push(instr.trim().to_string());
        }
    }

    let mut turns = Vec::new();
    let mut call_names: BTreeMap<String, String> = BTreeMap::new();
    match obj.get("input") {
        Some(Value::String(s)) => {
            if !s.trim().is_empty() {
                turns.push(format!("[user]\n{}", s.trim()));
            }
        }
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(s) = item.as_str() {
                    if !s.trim().is_empty() {
                        turns.push(format!("[user]\n{}", s.trim()));
                    }
                    continue;
                }
                let Some(it) = item.as_object() else {
                    continue;
                };
                let itype = it.get("type").and_then(Value::as_str).unwrap_or("message");
                match itype {
                    "function_call" => {
                        let cid = it.get("call_id").and_then(Value::as_str).unwrap_or("");
                        let name = it.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let args = it.get("arguments").and_then(Value::as_str).unwrap_or("{}");
                        if !cid.is_empty() {
                            call_names.insert(cid.to_string(), name.to_string());
                        }
                        turns.push(format!(
                            "[assistant_tool_call id={cid} name={name}]\n{}",
                            middle_truncate(args, 4_000)
                        ));
                    }
                    "custom_tool_call" => {
                        let cid = it.get("call_id").and_then(Value::as_str).unwrap_or("");
                        let name = it.get("name").and_then(Value::as_str).unwrap_or("custom_tool");
                        let inp = it.get("input").and_then(Value::as_str).unwrap_or("");
                        if !cid.is_empty() {
                            call_names.insert(cid.to_string(), name.to_string());
                        }
                        turns.push(format!(
                            "[assistant_custom_tool_call id={cid} name={name}]\n{}",
                            middle_truncate(inp, 6_000)
                        ));
                    }
                    "function_call_output" | "custom_tool_call_output" => {
                        let cid = it.get("call_id").and_then(Value::as_str).unwrap_or("");
                        let name = call_names
                            .get(cid)
                            .map(String::as_str)
                            .unwrap_or("tool");
                        let out_val = it.get("output").unwrap_or(&Value::Null);
                        let out_txt = if let Some(s) = out_val.as_str() {
                            s.to_string()
                        } else {
                            extract_content_text(out_val)
                        };
                        let rendered = if out_txt.trim().is_empty() {
                            "(empty tool output)".to_string()
                        } else {
                            middle_truncate(&out_txt, MAX_SINGLE_OUTPUT_CHARS)
                        };
                        turns.push(format!("[tool_output call_id={cid} name={name}]\n{rendered}"));
                    }
                    _ => {
                        let role = it.get("role").and_then(Value::as_str).unwrap_or("user");
                        let txt = it
                            .get("content")
                            .map(extract_content_text)
                            .or_else(|| it.get("text").and_then(Value::as_str).map(str::to_string))
                            .unwrap_or_default();
                        if txt.trim().is_empty() {
                            continue;
                        }
                        if matches!(role, "system" | "developer") {
                            system_parts.push(txt.trim().to_string());
                        } else {
                            turns.push(format!("[{role}]\n{}", txt.trim()));
                        }
                    }
                }
            }
        }
        _ => {}
    }

    if turns.is_empty() && system_parts.is_empty() {
        bail!("Responses request contains no input messages.");
    }
    if turns.is_empty() {
        turns.push("[user]\nProceed with the instructions above.".to_string());
    }

    let tool_choice = normalize_tool_choice_str(obj.get("tool_choice"));
    let (tools, tool_kinds) = if tool_choice == "none" {
        (Vec::new(), BTreeMap::new())
    } else {
        parse_tools_array(obj.get("tools"))
    };
    let mode = if tools.is_empty() { "agent" } else { "tools" }.to_string();
    let system_text = system_parts.join("\n\n");
    let full_messages_text = turns.join("\n\n");
    let prompt_text = build_dot_prompt(
        cfg.transport,
        &spec,
        &system_text,
        &turns,
        &tools,
        &tool_choice,
    );
    let estimated_input_tokens = ((prompt_text.len() / 4) as u64).max(1);

    Ok(ParsedDotRequest {
        stream,
        spec,
        submission: TurnSubmission {
            request_id: format!("req_dot_{}", random_hex(8)),
            mode,
            session,
            tool_choice: (!tools.is_empty()).then_some(tool_choice),
            prompt_text,
            full_messages_text,
            system_text,
            tools,
        },
        tool_kinds,
        estimated_input_tokens,
    })
}

/// Parse an OpenAI `/v1/chat/completions` JSON request into a Dot turn submission.
pub fn parse_chat_completions_request(
    body_bytes: &[u8],
    headers: &http::HeaderMap,
    cfg: &DotBridgeConfig,
) -> Result<ParsedDotRequest> {
    let body: Value = serde_json::from_slice(body_bytes)
        .map_err(|e| anyhow!("Invalid Chat Completions JSON body: {e}"))?;
    let obj = body
        .as_object()
        .ok_or_else(|| anyhow!("Chat Completions request body must be a JSON object"))?;
    let messages = obj
        .get("messages")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| anyhow!("messages must be a non-empty array"))?;

    let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let session = short_session_label(headers, &body);
    let spec = resolve_dot_spec(
        obj.get("model").and_then(Value::as_str),
        extract_effort_from_body(&body),
        &cfg.default_dot_model,
        &cfg.default_effort,
        session.as_deref(),
    );

    let mut system_parts = Vec::new();
    let mut turns = Vec::new();
    let mut call_names: BTreeMap<String, String> = BTreeMap::new();

    for m in messages {
        let Some(m_obj) = m.as_object() else {
            continue;
        };
        let role = m_obj.get("role").and_then(Value::as_str).unwrap_or("user");
        let txt = m_obj
            .get("content")
            .map(extract_content_text)
            .unwrap_or_default();

        match role {
            "system" | "developer" => {
                if !txt.trim().is_empty() {
                    system_parts.push(txt.trim().to_string());
                }
            }
            "assistant" => {
                if !txt.trim().is_empty() {
                    turns.push(format!("[assistant]\n{}", txt.trim()));
                }
                if let Some(tcs) = m_obj.get("tool_calls").and_then(Value::as_array) {
                    for tc in tcs {
                        let cid = tc.get("id").and_then(Value::as_str).unwrap_or("");
                        let fn_obj = tc.get("function").and_then(Value::as_object);
                        let name = fn_obj
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("tool");
                        let args = fn_obj
                            .and_then(|f| f.get("arguments"))
                            .and_then(Value::as_str)
                            .unwrap_or("{}");
                        if !cid.is_empty() {
                            call_names.insert(cid.to_string(), name.to_string());
                        }
                        turns.push(format!(
                            "[assistant_tool_call id={cid} name={name}]\n{}",
                            middle_truncate(args, 4_000)
                        ));
                    }
                }
            }
            "tool" => {
                let cid = m_obj
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let name = m_obj
                    .get("name")
                    .and_then(Value::as_str)
                    .or_else(|| call_names.get(cid).map(String::as_str))
                    .unwrap_or("tool");
                let rendered = if txt.trim().is_empty() {
                    "(empty tool output)".to_string()
                } else {
                    middle_truncate(&txt, MAX_SINGLE_OUTPUT_CHARS)
                };
                turns.push(format!("[tool_output call_id={cid} name={name}]\n{rendered}"));
            }
            other => {
                if !txt.trim().is_empty() {
                    turns.push(format!("[{other}]\n{}", txt.trim()));
                }
            }
        }
    }

    if turns.is_empty() {
        bail!("messages contains no user or tool turns.");
    }

    let tool_choice = normalize_tool_choice_str(obj.get("tool_choice"));
    let (tools, tool_kinds) = if tool_choice == "none" {
        (Vec::new(), BTreeMap::new())
    } else {
        parse_tools_array(obj.get("tools"))
    };
    let mode = if tools.is_empty() { "agent" } else { "tools" }.to_string();
    let system_text = system_parts.join("\n\n");
    let full_messages_text = turns.join("\n\n");
    let prompt_text = build_dot_prompt(
        cfg.transport,
        &spec,
        &system_text,
        &turns,
        &tools,
        &tool_choice,
    );
    let estimated_input_tokens = ((prompt_text.len() / 4) as u64).max(1);

    Ok(ParsedDotRequest {
        stream,
        spec,
        submission: TurnSubmission {
            request_id: format!("req_dot_{}", random_hex(8)),
            mode,
            session,
            tool_choice: (!tools.is_empty()).then_some(tool_choice),
            prompt_text,
            full_messages_text,
            system_text,
            tools,
        },
        tool_kinds,
        estimated_input_tokens,
    })
}

fn extract_custom_tool_input(args: &Map<String, Value>) -> String {
    for key in ["input", "patch", "content", "text", "raw"] {
        if let Some(s) = args.get(key).and_then(Value::as_str) {
            return s.to_string();
        }
    }
    if args.len() == 1 {
        if let Some(v) = args.values().next().and_then(Value::as_str) {
            return v.to_string();
        }
    }
    serde_json::to_string(args).unwrap_or_default()
}

/// Build the completed OpenAI Responses API JSON object and its ordered SSE frames.
pub fn build_responses_reply(
    model: &str,
    reply: &DotTurnReply,
    tool_kinds: &BTreeMap<String, ClientToolKind>,
    input_tokens: u64,
) -> (Value, Vec<String>) {
    let resp_id = format!("resp_dot_{}", random_hex(8));
    let created_at = now_ms() / 1000;
    let out_tokens = ((reply.text.len() / 4) as u64)
        .saturating_add((reply.tool_calls.len() as u64) * 24)
        .max(1);

    let mut output_items: Vec<Value> = Vec::new();
    let mut sse_events: Vec<(String, Value)> = Vec::new();
    let mut seq_num = 0u64;
    let mut next_seq = || {
        let s = seq_num;
        seq_num += 1;
        s
    };

    let base_in_progress = json!({
        "id": resp_id,
        "object": "response",
        "created_at": created_at,
        "status": "in_progress",
        "model": model,
        "output": [],
        "usage": Value::Null,
    });
    sse_events.push((
        "response.created".into(),
        json!({
            "type": "response.created",
            "sequence_number": next_seq(),
            "response": base_in_progress,
        }),
    ));
    sse_events.push((
        "response.in_progress".into(),
        json!({
            "type": "response.in_progress",
            "sequence_number": next_seq(),
            "response": base_in_progress,
        }),
    ));

    if !reply.text.is_empty() || reply.tool_calls.is_empty() {
        let output_index = output_items.len();
        let msg_id = format!("msg_dot_{}", random_hex(6));
        let completed_item = json!({
            "id": msg_id,
            "type": "message",
            "status": "completed",
            "role": "assistant",
            "content": [{
                "type": "output_text",
                "text": reply.text,
                "annotations": []
            }]
        });
        sse_events.push((
            "response.output_item.added".into(),
            json!({
                "type": "response.output_item.added",
                "sequence_number": next_seq(),
                "output_index": output_index,
                "item": {
                    "id": msg_id,
                    "type": "message",
                    "status": "in_progress",
                    "role": "assistant",
                    "content": []
                }
            }),
        ));
        sse_events.push((
            "response.content_part.added".into(),
            json!({
                "type": "response.content_part.added",
                "sequence_number": next_seq(),
                "item_id": msg_id,
                "output_index": output_index,
                "content_index": 0,
                "part": { "type": "output_text", "text": "", "annotations": [] }
            }),
        ));
        if !reply.text.is_empty() {
            sse_events.push((
                "response.output_text.delta".into(),
                json!({
                    "type": "response.output_text.delta",
                    "sequence_number": next_seq(),
                    "item_id": msg_id,
                    "output_index": output_index,
                    "content_index": 0,
                    "delta": reply.text,
                }),
            ));
        }
        sse_events.push((
            "response.output_text.done".into(),
            json!({
                "type": "response.output_text.done",
                "sequence_number": next_seq(),
                "item_id": msg_id,
                "output_index": output_index,
                "content_index": 0,
                "text": reply.text,
            }),
        ));
        sse_events.push((
            "response.content_part.done".into(),
            json!({
                "type": "response.content_part.done",
                "sequence_number": next_seq(),
                "item_id": msg_id,
                "output_index": output_index,
                "content_index": 0,
                "part": { "type": "output_text", "text": reply.text, "annotations": [] }
            }),
        ));
        sse_events.push((
            "response.output_item.done".into(),
            json!({
                "type": "response.output_item.done",
                "sequence_number": next_seq(),
                "output_index": output_index,
                "item": completed_item,
            }),
        ));
        output_items.push(completed_item);
    }

    for call in &reply.tool_calls {
        append_tool_call_events(
            call,
            tool_kinds.get(&call.name).copied().unwrap_or(ClientToolKind::Function),
            &mut output_items,
            &mut sse_events,
            &mut next_seq,
        );
    }

    let completed_resp = json!({
        "id": resp_id,
        "object": "response",
        "created_at": created_at,
        "status": "completed",
        "model": model,
        "output": output_items,
        "output_text": reply.text,
        "usage": {
            "input_tokens": input_tokens,
            "input_tokens_details": { "cached_tokens": 0 },
            "output_tokens": out_tokens,
            "output_tokens_details": { "reasoning_tokens": 0 },
            "total_tokens": input_tokens + out_tokens,
        }
    });
    sse_events.push((
        "response.completed".into(),
        json!({
            "type": "response.completed",
            "sequence_number": next_seq(),
            "response": completed_resp,
        }),
    ));

    let frames = sse_events
        .into_iter()
        .map(|(ev, data)| format!("event: {ev}\ndata: {data}\n\n"))
        .collect();
    (completed_resp, frames)
}

fn append_tool_call_events(
    call: &DotToolCall,
    kind: ClientToolKind,
    output_items: &mut Vec<Value>,
    sse_events: &mut Vec<(String, Value)>,
    next_seq: &mut impl FnMut() -> u64,
) {
    let output_index = output_items.len();
    let call_id = format!("call_dot_{}", random_hex(6));
    match kind {
        ClientToolKind::Custom => {
            let item_id = format!("ctc_dot_{}", random_hex(6));
            let raw_input = extract_custom_tool_input(&call.arguments);
            let done_item = json!({
                "id": item_id,
                "type": "custom_tool_call",
                "status": "completed",
                "call_id": call_id,
                "name": call.name,
                "input": raw_input,
            });
            sse_events.push((
                "response.output_item.added".into(),
                json!({
                    "type": "response.output_item.added",
                    "sequence_number": next_seq(),
                    "output_index": output_index,
                    "item": {
                        "id": item_id,
                        "type": "custom_tool_call",
                        "status": "in_progress",
                        "call_id": call_id,
                        "name": call.name,
                        "input": ""
                    }
                }),
            ));
            sse_events.push((
                "response.custom_tool_call_input.delta".into(),
                json!({
                    "type": "response.custom_tool_call_input.delta",
                    "sequence_number": next_seq(),
                    "item_id": item_id,
                    "output_index": output_index,
                    "delta": raw_input,
                }),
            ));
            sse_events.push((
                "response.custom_tool_call_input.done".into(),
                json!({
                    "type": "response.custom_tool_call_input.done",
                    "sequence_number": next_seq(),
                    "item_id": item_id,
                    "output_index": output_index,
                    "input": raw_input,
                }),
            ));
            sse_events.push((
                "response.output_item.done".into(),
                json!({
                    "type": "response.output_item.done",
                    "sequence_number": next_seq(),
                    "output_index": output_index,
                    "item": done_item,
                }),
            ));
            output_items.push(done_item);
        }
        ClientToolKind::Function => {
            let item_id = format!("fc_dot_{}", random_hex(6));
            let args_str = serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".into());
            let done_item = json!({
                "id": item_id,
                "type": "function_call",
                "status": "completed",
                "call_id": call_id,
                "name": call.name,
                "arguments": args_str,
            });
            sse_events.push((
                "response.output_item.added".into(),
                json!({
                    "type": "response.output_item.added",
                    "sequence_number": next_seq(),
                    "output_index": output_index,
                    "item": {
                        "id": item_id,
                        "type": "function_call",
                        "status": "in_progress",
                        "call_id": call_id,
                        "name": call.name,
                        "arguments": ""
                    }
                }),
            ));
            sse_events.push((
                "response.function_call_arguments.delta".into(),
                json!({
                    "type": "response.function_call_arguments.delta",
                    "sequence_number": next_seq(),
                    "item_id": item_id,
                    "output_index": output_index,
                    "call_id": call_id,
                    "delta": args_str,
                }),
            ));
            sse_events.push((
                "response.function_call_arguments.done".into(),
                json!({
                    "type": "response.function_call_arguments.done",
                    "sequence_number": next_seq(),
                    "item_id": item_id,
                    "output_index": output_index,
                    "call_id": call_id,
                    "name": call.name,
                    "arguments": args_str,
                }),
            ));
            sse_events.push((
                "response.output_item.done".into(),
                json!({
                    "type": "response.output_item.done",
                    "sequence_number": next_seq(),
                    "output_index": output_index,
                    "item": done_item,
                }),
            ));
            output_items.push(done_item);
        }
    }
}

/// Build an OpenAI `/v1/chat/completions` JSON object and its ordered SSE frames.
pub fn build_chat_completions_reply(
    model: &str,
    reply: &DotTurnReply,
    input_tokens: u64,
) -> (Value, Vec<String>) {
    let comp_id = format!("chatcmpl_dot_{}", random_hex(8));
    let created = now_ms() / 1000;
    let out_tokens = ((reply.text.len() / 4) as u64)
        .saturating_add((reply.tool_calls.len() as u64) * 24)
        .max(1);

    let tool_calls_json: Vec<Value> = reply
        .tool_calls
        .iter()
        .enumerate()
        .map(|(idx, c)| {
            let args_str = serde_json::to_string(&c.arguments).unwrap_or_else(|_| "{}".into());
            json!({
                "index": idx,
                "id": format!("call_dot_{}", random_hex(6)),
                "type": "function",
                "function": {
                    "name": c.name,
                    "arguments": args_str,
                }
            })
        })
        .collect();

    let finish_reason = if tool_calls_json.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };

    let mut message = Map::new();
    message.insert("role".into(), json!("assistant"));
    if !reply.text.is_empty() || tool_calls_json.is_empty() {
        message.insert("content".into(), json!(reply.text));
    } else {
        message.insert("content".into(), Value::Null);
    }
    if !tool_calls_json.is_empty() {
        let non_indexed: Vec<Value> = tool_calls_json
            .iter()
            .map(|tc| {
                let mut m = tc.as_object().cloned().unwrap_or_default();
                m.remove("index");
                Value::Object(m)
            })
            .collect();
        message.insert("tool_calls".into(), json!(non_indexed));
    }

    let full = json!({
        "id": comp_id,
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason,
        }],
        "usage": {
            "prompt_tokens": input_tokens,
            "completion_tokens": out_tokens,
            "total_tokens": input_tokens + out_tokens,
        }
    });

    let mut frames = Vec::new();
    let role_chunk = json!({
        "id": comp_id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{ "index": 0, "delta": { "role": "assistant" }, "finish_reason": Value::Null }]
    });
    frames.push(format!("data: {role_chunk}\n\n"));

    if !reply.text.is_empty() {
        let text_chunk = json!({
            "id": comp_id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{ "index": 0, "delta": { "content": reply.text }, "finish_reason": Value::Null }]
        });
        frames.push(format!("data: {text_chunk}\n\n"));
    }
    if !tool_calls_json.is_empty() {
        let tc_chunk = json!({
            "id": comp_id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{ "index": 0, "delta": { "tool_calls": tool_calls_json }, "finish_reason": Value::Null }]
        });
        frames.push(format!("data: {tc_chunk}\n\n"));
    }
    let done_chunk = json!({
        "id": comp_id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{ "index": 0, "delta": {}, "finish_reason": finish_reason }],
        "usage": {
            "prompt_tokens": input_tokens,
            "completion_tokens": out_tokens,
            "total_tokens": input_tokens + out_tokens,
        }
    });
    frames.push(format!("data: {done_chunk}\n\n"));
    frames.push("data: [DONE]\n\n".to_string());

    (full, frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_translation_maps_function_and_custom_apply_patch_tools() {
        let req_body = json!({
            "model": "gpt-6-astra",
            "instructions": "Follow project rules.",
            "stream": true,
            "reasoning": { "effort": "xhigh" },
            "input": [
                { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "Fix main.rs" }] }
            ],
            "tools": [
                { "type": "function", "name": "exec_command", "description": "Run shell", "parameters": { "type": "object" } },
                { "type": "custom", "name": "apply_patch", "description": "Patch files" }
            ]
        });
        let parsed = parse_responses_request(
            &serde_json::to_vec(&req_body).unwrap(),
            &http::HeaderMap::new(),
            &DotBridgeConfig::default(),
        )
        .unwrap();
        assert!(parsed.stream);
        assert_eq!(parsed.spec.dot_model, "gpt-6.3-astra");
        assert_eq!(parsed.spec.reasoning_effort, "xhigh");
        assert_eq!(parsed.submission.mode, "tools");
        assert_eq!(parsed.tool_kinds.get("exec_command"), Some(&ClientToolKind::Function));
        assert_eq!(parsed.tool_kinds.get("apply_patch"), Some(&ClientToolKind::Custom));

        let mut patch_args = Map::new();
        patch_args.insert("input".into(), json!("*** Begin Patch\n*** End Patch"));
        let mut cmd_args = Map::new();
        cmd_args.insert("cmd".into(), json!("cargo test"));
        let reply = DotTurnReply {
            reply_seq: 2,
            text: "Applying patch and testing.".into(),
            tool_calls: vec![
                DotToolCall {
                    name: "apply_patch".into(),
                    arguments: patch_args,
                },
                DotToolCall {
                    name: "exec_command".into(),
                    arguments: cmd_args,
                },
            ],
        };
        let (completed, frames) =
            build_responses_reply(&parsed.spec.requested_model, &reply, &parsed.tool_kinds, 120);
        let outputs = completed["output"].as_array().unwrap();
        assert_eq!(outputs.len(), 3);
        assert_eq!(outputs[0]["type"], "message");
        assert_eq!(outputs[1]["type"], "custom_tool_call");
        assert_eq!(outputs[1]["input"], "*** Begin Patch\n*** End Patch");
        assert_eq!(outputs[2]["type"], "function_call");
        assert!(frames.iter().any(|f| f.contains("event: response.custom_tool_call_input.done")));
        assert!(frames.iter().any(|f| f.contains("event: response.function_call_arguments.done")));
        assert!(frames.last().unwrap().contains("event: response.completed"));
    }
}
