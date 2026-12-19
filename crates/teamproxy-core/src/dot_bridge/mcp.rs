//! Dual-era (`2026-07-28` modern + `2025-11-25`..`2024-11-05` legacy) stdio JSON-RPC 2.0 MCP
//! server launched by OpenAI's official `tunnel-client` (`teamcodex dot mcp-serve`).

use anyhow::Result;
use rand::RngCore;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinSet;

use super::config::{load_dot_config, spool_dir};
use super::events::{EventsRpcError, SubscriptionStore, ERR_FORBIDDEN};
use super::spool::{
    BridgeSpool, DotToolCall, CONTEXT_PAGE_CHARS, MAX_DOT_REPLY_CHARS, MAX_TOOL_CALLS_PER_TURN,
};
use crate::config::now_ms;

const MAX_FRAME_BYTES: usize = 1024 * 1024;
const MODERN_VERSION: &str = "2026-07-28";
const LEGACY_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const VERSION_META_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_CAPS_META_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO_META_KEY: &str = "io.modelcontextprotocol/serverInfo";
const MAX_WAIT_SECONDS: u64 = 20;
const PROBE_MAX_REPLY_BYTES: usize = 512 * 1024;
const PROBE_MAX_UPLOAD_CHARS: usize = 900 * 1024;
const PROBE_MAX_DELAY_SECONDS: u64 = 180;

fn server_identity() -> Value {
    json!({
        "name": "teamproxy-dot-bridge",
        "version": env!("CARGO_PKG_VERSION"),
    })
}

fn server_capabilities() -> Value {
    json!({
        "tools": { "listChanged": false },
        "events": {},
    })
}

fn supported_versions() -> Vec<&'static str> {
    let mut v = Vec::with_capacity(1 + LEGACY_VERSIONS.len());
    v.push(MODERN_VERSION);
    v.extend_from_slice(LEGACY_VERSIONS);
    v
}

fn rpc_error(id: Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut err = Map::new();
    err.insert("code".into(), json!(code));
    err.insert("message".into(), json!(message));
    if let Some(d) = data {
        err.insert("data".into(), d);
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": err,
    })
}

fn rpc_success(id: Value, mut result: Map<String, Value>, modern: bool) -> Value {
    if modern {
        result.insert("resultType".into(), json!("complete"));
        let mut meta = Map::new();
        meta.insert(SERVER_INFO_META_KEY.into(), server_identity());
        result.insert("_meta".into(), Value::Object(meta));
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn tool_result(id: Value, data: Value, structured: bool, modern: bool) -> Value {
    let compact = serde_json::to_string(&data).unwrap_or_else(|_| "{}".into());
    let mut res = Map::new();
    res.insert("isError".into(), json!(false));
    res.insert(
        "content".into(),
        json!([{ "type": "text", "text": compact }]),
    );
    if structured {
        res.insert("structuredContent".into(), data);
    }
    rpc_success(id, res, modern)
}

fn tool_error(id: Value, message: &str, modern: bool) -> Value {
    let mut res = Map::new();
    res.insert("isError".into(), json!(true));
    res.insert(
        "content".into(),
        json!([{ "type": "text", "text": message }]),
    );
    rpc_success(id, res, modern)
}

fn tools_catalog(structured: bool) -> Vec<Value> {
    let full = vec![
        json!({
            "name": "dot_canary_ping",
            "description": "Read-only MCP transport test. Pass a 16-64 lowercase hex nonce; returns DOT_CANARY_OK.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "nonce": { "type": "string", "pattern": "^[0-9a-f]{16,64}$", "minLength": 16, "maxLength": 64 }
                },
                "required": ["nonce"],
                "additionalProperties": false
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "marker": { "type": "string", "const": "DOT_CANARY_OK" },
                    "nonce": { "type": "string" },
                    "scope": { "type": "string", "const": "transport-only" },
                    "server_model_calls": { "type": "integer", "const": 0 }
                },
                "required": ["marker", "nonce", "scope", "server_model_calls"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
        }),
        json!({
            "name": "gjc_send",
            "description": "Send Dot's answer (or host tool_calls for mode=tools turns) back to TeamCodex. Set reply_to to the turn seq. For mode=tools turns emitting tool_calls, immediately call gjc_receive(after_seq=<returned seq>, wait_seconds=20) to continue seamlessly in the same run.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string", "maxLength": MAX_DOT_REPLY_CHARS },
                    "reply_to": { "type": "integer", "minimum": 1 },
                    "tool_calls": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_TOOL_CALLS_PER_TURN,
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": { "type": "string" },
                                "arguments": { "type": "object" }
                            },
                            "required": ["name", "arguments"],
                            "additionalProperties": false
                        }
                    }
                },
                "additionalProperties": false
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "seq": { "type": "integer" },
                    "status": { "type": "string", "const": "stored" },
                    "tool_calls": { "type": "array", "items": { "type": "string" } },
                    "server_model_calls": { "type": "integer", "const": 0 }
                },
                "required": ["seq", "status", "server_model_calls"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false }
        }),
        json!({
            "name": "gjc_receive",
            "description": "Read TeamCodex turns with seq > after_seq, waiting up to wait_seconds (max 20) when none are ready.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "after_seq": { "type": "integer", "minimum": 0 },
                    "wait_seconds": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_SECONDS }
                },
                "required": ["after_seq"],
                "additionalProperties": false
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "messages": { "type": "array", "items": { "type": "object" } },
                    "last_seq": { "type": "integer" },
                    "server_model_calls": { "type": "integer", "const": 0 }
                },
                "required": ["messages", "last_seq", "server_model_calls"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
        }),
        json!({
            "name": "gjc_context",
            "description": "Page through stored context of a turn: part is new, messages, system, or tools.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "seq": { "type": "integer", "minimum": 1 },
                    "part": { "type": "string", "enum": ["new", "messages", "system", "tools"] },
                    "offset": { "type": "integer", "minimum": 0 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": CONTEXT_PAGE_CHARS }
                },
                "required": ["seq", "part"],
                "additionalProperties": false
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "seq": { "type": "integer" },
                    "part": { "type": "string" },
                    "total_chars": { "type": "integer" },
                    "offset": { "type": "integer" },
                    "next_offset": { "type": ["integer", "null"] },
                    "text": { "type": "string" },
                    "server_model_calls": { "type": "integer", "const": 0 }
                },
                "required": ["seq", "part", "total_chars", "offset", "next_offset", "text", "server_model_calls"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
        }),
        json!({
            "name": "dot_probe",
            "description": "Transport measurement probe only.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "reply_bytes": { "type": "integer", "minimum": 0, "maximum": PROBE_MAX_REPLY_BYTES },
                    "delay_seconds": { "type": "integer", "minimum": 0, "maximum": PROBE_MAX_DELAY_SECONDS },
                    "upload": { "type": "string", "maxLength": PROBE_MAX_UPLOAD_CHARS }
                },
                "additionalProperties": false
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "reply_bytes": { "type": "integer" },
                    "delay_seconds": { "type": "integer" },
                    "upload_chars": { "type": "integer" },
                    "upload_sha256_prefix": { "type": "string" },
                    "filler": { "type": "string" },
                    "server_model_calls": { "type": "integer", "const": 0 }
                },
                "required": ["reply_bytes", "delay_seconds", "upload_chars", "upload_sha256_prefix", "filler", "server_model_calls"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
        }),
    ];
    if structured {
        return full;
    }
    full.into_iter()
        .map(|mut t| {
            if let Some(obj) = t.as_object_mut() {
                obj.remove("outputSchema");
                obj.remove("annotations");
            }
            t
        })
        .collect()
}

struct SessionState {
    legacy_version: Option<String>,
}

pub struct DotMcpServer {
    dot_dir: PathBuf,
    spool: BridgeSpool,
    state: std::sync::Mutex<SessionState>,
}

impl DotMcpServer {
    pub fn new(dot_dir: PathBuf) -> Self {
        let sdir = spool_dir(&dot_dir);
        Self {
            dot_dir,
            spool: BridgeSpool::new(sdir),
            state: std::sync::Mutex::new(SessionState {
                legacy_version: None,
            }),
        }
    }

    fn subscription_store(&self) -> SubscriptionStore {
        let allow_loopback = load_dot_config(&self.dot_dir)
            .map(|c| c.allow_loopback_webhooks)
            .unwrap_or(false);
        SubscriptionStore::new(self.spool.dir().to_path_buf(), allow_loopback)
    }

    pub async fn handle_frame(&self, raw: &[u8]) -> Option<Value> {
        let msg: Value = match serde_json::from_slice(raw) {
            Ok(v) => v,
            Err(_) => return Some(rpc_error(Value::Null, -32700, "Parse error", None)),
        };
        self.handle_value(&msg).await
    }

    pub async fn handle_value(&self, msg: &Value) -> Option<Value> {
        let Some(obj) = msg.as_object() else {
            return Some(rpc_error(
                Value::Null,
                -32600,
                "Expected a JSON-RPC request object",
                None,
            ));
        };
        let has_id = obj.contains_key("id");
        let id = obj.get("id").cloned().unwrap_or(Value::Null);
        let id_valid = id.is_i64()
            || id.is_u64()
            || id
                .as_str()
                .is_some_and(|s| !s.is_empty() && s.len() <= 128);
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return Some(rpc_error(
                if has_id && id_valid { id } else { Value::Null },
                -32600,
                "Invalid Request",
                None,
            ));
        };
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || (has_id && !id_valid) {
            return Some(rpc_error(
                if has_id && id_valid { id } else { Value::Null },
                -32600,
                "Invalid Request",
                None,
            ));
        }

        if !has_id {
            // JSON-RPC notifications (e.g. `notifications/initialized`) never emit responses.
            return None;
        }

        let empty_params = Map::new();
        let params = match obj.get("params") {
            None => &empty_params,
            Some(Value::Object(m)) => m,
            Some(_) => return Some(rpc_error(id, -32602, "Params must be an object", None)),
        };
        let meta = match params.get("_meta") {
            None => None,
            Some(Value::Object(m)) => Some(m),
            Some(_) => return Some(rpc_error(id, -32602, "Metadata must be an object", None)),
        };

        let is_modern = method == "server/discover"
            || meta.is_some_and(|m| {
                m.contains_key(VERSION_META_KEY) || m.contains_key(CLIENT_CAPS_META_KEY)
            });

        if is_modern {
            let requested = meta
                .and_then(|m| m.get(VERSION_META_KEY))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if requested != MODERN_VERSION {
                return Some(rpc_error(
                    id,
                    -32022,
                    "Unsupported protocol version",
                    Some(json!({
                        "supported": supported_versions(),
                        "requested": requested,
                    })),
                ));
            }
            if method == "server/discover" {
                let mut res = Map::new();
                res.insert("supportedVersions".into(), json!(supported_versions()));
                res.insert("capabilities".into(), server_capabilities());
                return Some(rpc_success(id, res, true));
            }
        } else if method == "initialize" {
            let offered = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(LEGACY_VERSIONS[0]);
            let negotiated = if LEGACY_VERSIONS.contains(&offered) {
                offered
            } else {
                LEGACY_VERSIONS[0]
            };
            self.state.lock().unwrap().legacy_version = Some(negotiated.to_string());
            let mut res = Map::new();
            res.insert("protocolVersion".into(), json!(negotiated));
            res.insert("capabilities".into(), server_capabilities());
            res.insert("serverInfo".into(), server_identity());
            return Some(rpc_success(id, res, false));
        }

        if method == "ping" {
            return Some(rpc_success(id, Map::new(), is_modern));
        }

        if matches!(
            method,
            "events/list" | "events/subscribe" | "events/unsubscribe"
        ) {
            let principal = match self.spool.authorize_caller(meta, true) {
                Ok(p) => p,
                Err(e) => {
                    return Some(rpc_error(id, ERR_FORBIDDEN, &e.to_string(), None));
                }
            };
            let store = self.subscription_store();
            return Some(match store.handle_rpc(method, params, &principal).await {
                Ok(Value::Object(map)) => rpc_success(id, map, is_modern),
                Ok(other) => {
                    let mut m = Map::new();
                    m.insert("data".into(), other);
                    rpc_success(id, m, is_modern)
                }
                Err(EventsRpcError {
                    code,
                    message,
                    data,
                }) => rpc_error(id, code, &message, data),
            });
        }

        let structured = is_modern || {
            let ver = self.state.lock().unwrap().legacy_version.clone();
            matches!(ver.as_deref(), None | Some("2025-11-25" | "2025-06-18"))
        };

        if method == "tools/list" {
            let mut res = Map::new();
            res.insert("tools".into(), json!(tools_catalog(structured)));
            return Some(rpc_success(id, res, is_modern));
        }

        if method == "tools/call" {
            return Some(
                self.handle_tool_call(id, params, meta, structured, is_modern)
                    .await,
            );
        }

        Some(rpc_error(id, -32601, "Method not found", None))
    }

    async fn handle_tool_call(
        &self,
        id: Value,
        params: &Map<String, Value>,
        meta: Option<&Map<String, Value>>,
        structured: bool,
        is_modern: bool,
    ) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return rpc_error(id, -32602, "Missing tool name", None);
        };
        let empty_args = Map::new();
        let args = match params.get("arguments") {
            None => &empty_args,
            Some(Value::Object(m)) => m,
            Some(_) => return rpc_error(id, -32602, "Tool arguments must be an object", None),
        };

        match name {
            "dot_canary_ping" => {
                let nonce = args.get("nonce").and_then(Value::as_str).unwrap_or_default();
                let valid = (16..=64).contains(&nonce.len())
                    && nonce
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
                if !valid {
                    return tool_error(
                        id,
                        "Use a synthetic nonce of 16 to 64 lowercase hexadecimal characters.",
                        is_modern,
                    );
                }
                tool_result(
                    id,
                    json!({
                        "marker": "DOT_CANARY_OK",
                        "nonce": nonce,
                        "scope": "transport-only",
                        "server_model_calls": 0,
                    }),
                    structured,
                    is_modern,
                )
            }
            "dot_probe" => {
                let reply_bytes = args.get("reply_bytes").and_then(Value::as_u64).unwrap_or(0) as usize;
                let delay_secs = args.get("delay_seconds").and_then(Value::as_u64).unwrap_or(0);
                let upload = args.get("upload").and_then(Value::as_str).unwrap_or("");
                if reply_bytes > PROBE_MAX_REPLY_BYTES
                    || delay_secs > PROBE_MAX_DELAY_SECONDS
                    || upload.len() > PROBE_MAX_UPLOAD_CHARS
                {
                    return tool_error(id, "Probe arguments exceed bounds.", is_modern);
                }
                if delay_secs > 0 {
                    tokio::time::sleep(Duration::from_secs(delay_secs)).await;
                }
                let mut h = Sha256::new();
                h.update(upload.as_bytes());
                let digest = hex::encode(h.finalize());
                let filler: String = "0123456789abcdef"
                    .chars()
                    .cycle()
                    .take(reply_bytes)
                    .collect();
                tool_result(
                    id,
                    json!({
                        "reply_bytes": reply_bytes,
                        "delay_seconds": delay_secs,
                        "upload_chars": upload.chars().count(),
                        "upload_sha256_prefix": &digest[..16],
                        "filler": filler,
                        "server_model_calls": 0,
                    }),
                    structured,
                    is_modern,
                )
            }
            "gjc_receive" => {
                if let Err(e) = self.spool.authorize_caller(meta, true) {
                    return tool_error(id, &e.to_string(), is_modern);
                }
                let Some(after_seq) = args.get("after_seq").and_then(Value::as_u64) else {
                    return tool_error(id, "after_seq must be a non-negative integer", is_modern);
                };
                let wait_secs = match args.get("wait_seconds") {
                    None => MAX_WAIT_SECONDS,
                    Some(v) => match v.as_u64() {
                        Some(s) if s <= MAX_WAIT_SECONDS => s,
                        _ => {
                            return tool_error(
                                id,
                                "wait_seconds must be an integer from 0 to 20",
                                is_modern,
                            )
                        }
                    },
                };
                let (initial, last) = self.spool.read_gjc_messages_after(after_seq);
                if !initial.is_empty() || wait_secs == 0 {
                    return tool_result(
                        id,
                        json!({
                            "messages": initial,
                            "last_seq": last,
                            "server_model_calls": 0,
                        }),
                        structured,
                        is_modern,
                    );
                }

                let mut tok_bytes = [0u8; 8];
                rand::rng().fill_bytes(&mut tok_bytes);
                let token = format!("w_{}", hex::encode(tok_bytes));
                let exp_ms = now_ms() + (wait_secs as i64) * 1000 + 500;
                self.spool.set_waiter(&token, Some(exp_ms));
                let deadline = Instant::now() + Duration::from_secs(wait_secs);
                let (messages, final_last) = loop {
                    let (msgs, l) = self.spool.read_gjc_messages_after(after_seq);
                    if !msgs.is_empty() || Instant::now() >= deadline {
                        break (msgs, l);
                    }
                    tokio::time::sleep(Duration::from_millis(120)).await;
                };
                self.spool.set_waiter(&token, None);
                tool_result(
                    id,
                    json!({
                        "messages": messages,
                        "last_seq": final_last,
                        "server_model_calls": 0,
                    }),
                    structured,
                    is_modern,
                )
            }
            "gjc_context" => {
                if let Err(e) = self.spool.authorize_caller(meta, true) {
                    return tool_error(id, &e.to_string(), is_modern);
                }
                let Some(seq) = args.get("seq").and_then(Value::as_u64) else {
                    return tool_error(id, "seq must be a positive integer", is_modern);
                };
                let Some(part) = args.get("part").and_then(Value::as_str) else {
                    return tool_error(id, "part is required", is_modern);
                };
                let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(CONTEXT_PAGE_CHARS as u64) as usize;
                match self.spool.read_context_page(seq, part, offset, limit) {
                    Ok(data) => tool_result(id, data, structured, is_modern),
                    Err(e) => tool_error(id, &e.to_string(), is_modern),
                }
            }
            "gjc_send" => {
                if let Err(e) = self.spool.authorize_caller(meta, true) {
                    return tool_error(id, &e.to_string(), is_modern);
                }
                let reply_to = match args.get("reply_to") {
                    None | Some(Value::Null) => None,
                    Some(v) => match v.as_u64().filter(|n| *n >= 1) {
                        Some(n) => Some(n),
                        None => return tool_error(id, "reply_to must be a positive integer", is_modern),
                    },
                };
                let text = args.get("text").and_then(Value::as_str);
                let parsed_calls = match parse_tool_calls_arg(args.get("tool_calls")) {
                    Ok(c) => c,
                    Err(msg) => return tool_error(id, &msg, is_modern),
                };
                match self.spool.record_dot_send(reply_to, text, parsed_calls, meta) {
                    Ok(data) => tool_result(id, data, structured, is_modern),
                    Err(e) => tool_error(id, &e.to_string(), is_modern),
                }
            }
            _ => rpc_error(id, -32602, "Unknown tool", None),
        }
    }
}

fn parse_tool_calls_arg(raw: Option<&Value>) -> std::result::Result<Option<Vec<DotToolCall>>, String> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let arr = val
        .as_array()
        .ok_or_else(|| "tool_calls must be an array".to_string())?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| "each tool_call must be an object".to_string())?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "tool_call.name must be a non-empty string".to_string())?
            .to_string();
        let arguments = match obj.get("arguments") {
            Some(Value::Object(m)) => m.clone(),
            Some(Value::String(s)) => serde_json::from_str::<Map<String, Value>>(s)
                .map_err(|_| format!("tool_call '{name}' arguments string is not a JSON object"))?,
            None => Map::new(),
            _ => return Err(format!("tool_call '{name}' arguments must be a JSON object")),
        };
        out.push(DotToolCall { name, arguments });
    }
    Ok(Some(out))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WireFraming {
    LineJson,
    ContentLength,
}

async fn read_next_mcp_frame<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<Option<(Vec<u8>, WireFraming)>> {
    loop {
        let mut line = Vec::new();
        let n = reader.read_until(b'\n', &mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        if line.len() > MAX_FRAME_BYTES + 64 {
            anyhow::bail!("MCP frame exceeds {MAX_FRAME_BYTES} bytes");
        }
        while matches!(line.last(), Some(b'\n' | b'\r')) {
            line.pop();
        }
        if line.is_empty() {
            continue;
        }
        if line.len() >= 15 && line[..15].eq_ignore_ascii_case(b"content-length:") {
            let len_str = std::str::from_utf8(&line[15..])?.trim();
            let content_len: usize = len_str.parse()?;
            if content_len > MAX_FRAME_BYTES {
                anyhow::bail!("MCP Content-Length {content_len} exceeds {MAX_FRAME_BYTES}");
            }
            loop {
                let mut hdr = String::new();
                let hn = reader.read_line(&mut hdr).await?;
                if hn == 0 || hdr == "\n" || hdr == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0u8; content_len];
            reader.read_exact(&mut body).await?;
            return Ok(Some((body, WireFraming::ContentLength)));
        }
        return Ok(Some((line, WireFraming::LineJson)));
    }
}

async fn write_mcp_frame<W: AsyncWrite + Unpin>(
    writer: &Arc<AsyncMutex<W>>,
    value: &Value,
    framing: WireFraming,
) -> Result<()> {
    let payload = serde_json::to_vec(value)?;
    let mut out = writer.lock().await;
    match framing {
        WireFraming::LineJson => {
            out.write_all(&payload).await?;
            out.write_all(b"\n").await?;
        }
        WireFraming::ContentLength => {
            let header = format!("Content-Length: {}\r\n\r\n", payload.len());
            out.write_all(header.as_bytes()).await?;
            out.write_all(&payload).await?;
        }
    }
    out.flush().await?;
    Ok(())
}

/// Serve the Dot MCP protocol over `reader` / `writer` concurrently (so a long-polling
/// `gjc_receive(wait_seconds=20)` never blocks incoming `gjc_send` or `events/subscribe` frames).
pub async fn serve_mcp_io<R, W>(dot_dir: PathBuf, reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let server = Arc::new(DotMcpServer::new(dot_dir));
    let out = Arc::new(AsyncMutex::new(writer));
    let mut buf_reader = BufReader::new(reader);
    let mut tasks: JoinSet<()> = JoinSet::new();

    while let Some((frame, framing)) = read_next_mcp_frame(&mut buf_reader).await? {
        while tasks.try_join_next().is_some() {}
        let srv = server.clone();
        let writer_ref = out.clone();
        tasks.spawn(async move {
            if let Some(reply) = srv.handle_frame(&frame).await {
                let _ = write_mcp_frame(&writer_ref, &reply, framing).await;
            }
        });
    }

    while tasks.join_next().await.is_some() {}
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::spool::TurnSubmission;
    use teamproxy_testkit::{wait_until, within};

    #[tokio::test]
    async fn mcp_server_handles_modern_discover_canary_and_concurrent_receive_send() {
        let tmp = tempfile::tempdir().unwrap();
        let dot_dir = tmp.path().join("codex-dot");
        let spool = BridgeSpool::new(spool_dir(&dot_dir));

        let (client_read, server_write) = tokio::io::duplex(64 * 1024);
        let (server_read, mut client_write) = tokio::io::duplex(64 * 1024);
        let mut client_lines = BufReader::new(client_read).lines();

        let srv_dir = dot_dir.clone();
        let srv_task = tokio::spawn(async move {
            serve_mcp_io(srv_dir, server_read, server_write).await.unwrap();
        });

        // 1. Modern 2026-07-28 `server/discover` advertises both tools and events.
        let discover = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "server/discover",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        });
        client_write
            .write_all(format!("{discover}\n").as_bytes())
            .await
            .unwrap();
        let line1 = within("discover reply", client_lines.next_line())
            .await
            .unwrap()
            .unwrap();
        let v1: Value = serde_json::from_str(&line1).unwrap();
        assert_eq!(v1["result"]["resultType"], "complete");
        assert!(v1["result"]["capabilities"].get("events").is_some());

        // 2. Start a long-polling `gjc_receive(wait_seconds=10)` BEFORE submitting a turn.
        let recv_req = json!({
            "jsonrpc": "2.0",
            "id": "recv-1",
            "method": "tools/call",
            "params": {
                "name": "gjc_receive",
                "arguments": { "after_seq": 0, "wait_seconds": 10 },
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                    "openai/subject": "owner-subj-1"
                }
            }
        });
        client_write
            .write_all(format!("{recv_req}\n").as_bytes())
            .await
            .unwrap();

        wait_until("active waiter registered", || {
            spool.health_summary().waiter_active
        })
        .await;

        // 3. Submit a turn: the waiting `gjc_receive` picks it up immediately.
        let submitted = spool
            .submit_turn(TurnSubmission {
                request_id: "r1".into(),
                mode: "agent".into(),
                session: None,
                tool_choice: None,
                prompt_text: "Say PONG".into(),
                full_messages_text: "Say PONG".into(),
                system_text: String::new(),
                tools: Vec::new(),
            })
            .unwrap();
        assert!(submitted.waiter_active);

        let recv_line = within("gjc_receive wakeup", client_lines.next_line())
            .await
            .unwrap()
            .unwrap();
        let recv_val: Value = serde_json::from_str(&recv_line).unwrap();
        assert_eq!(recv_val["id"], "recv-1");
        assert_eq!(
            recv_val["result"]["structuredContent"]["messages"][0]["text"],
            "Say PONG"
        );

        // 4. Send reply via `gjc_send(reply_to=1)`.
        let send_req = json!({
            "jsonrpc": "2.0",
            "id": "send-1",
            "method": "tools/call",
            "params": {
                "name": "gjc_send",
                "arguments": { "reply_to": 1, "text": "PONG" },
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                    "openai/subject": "owner-subj-1"
                }
            }
        });
        client_write
            .write_all(format!("{send_req}\n").as_bytes())
            .await
            .unwrap();
        let send_line = within("gjc_send reply", client_lines.next_line())
            .await
            .unwrap()
            .unwrap();
        let send_val: Value = serde_json::from_str(&send_line).unwrap();
        assert_eq!(send_val["result"]["structuredContent"]["status"], "stored");
        assert_eq!(spool.find_reply_for(1).unwrap().text, "PONG");

        drop(client_write);
        within("mcp server shutdown", srv_task).await.unwrap();
    }
}
