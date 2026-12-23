//! The stdio MCP server: JSON-RPC 2.0, one message per line, stdout carries the protocol only.
//! Tools: `gemini_status`, `gemini_models`, `gemini_task_start`, `gemini_task_status`,
//! `gemini_task_cancel`.

use serde_json::{json, Map, Value};
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use super::backend::{Gate, WebBackend};
use super::jobs::{Jobs, Limits, StartJob};
use teamproxy_core::gemini_mcp::registration::SERVER_NAME;
use teamproxy_core::gemini_mcp::MAX_IMAGES;

/// MCP protocol versions this server speaks; the first is offered when the client asks for
/// another one.
pub const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
/// Longest wait one tool call may ask for (`wait_seconds`).
pub const MAX_WAIT_SECONDS: u64 = 25;
/// The tool names, as `tools/list` shows them.
pub const TOOL_NAMES: [&str; 5] =
    ["gemini_status", "gemini_models", "gemini_task_start", "gemini_task_status", "gemini_task_cancel"];
const INSTRUCTIONS: &str = "Gemini 웹 에이전트에 사용자가 명시적으로 맡긴 일만 보냅니다. 긴 일은 gemini_task_start로 맡기고 하던 일을 계속하다가 gemini_task_status로 확인하세요. 상태가 needs_approval이면 사용자에게 Gemini 웹에서 직접 확인하라고 안내하고, 대신 승인하거나 다시 보내지 마세요.\nSends only jobs the user explicitly asked to hand to the Gemini web agent. Start long jobs with gemini_task_start, keep working, then poll gemini_task_status. On needs_approval, ask the user to confirm in Gemini web themselves; never approve or resend on their behalf.";
/// How long a server told to stop by a signal still waits for its client to read the last answers.
const STOP_FLUSH_GRACE: std::time::Duration = std::time::Duration::from_secs(1);
const MAX_TASK_ID_CHARS: usize = 200;
const MAX_ACCOUNT_CHARS: usize = 160;
const MAX_CONVERSATION_KEY_CHARS: usize = 200;
const MAX_IMAGE_PATH_CHARS: usize = 4096;
const NOT_FOUND: &str = "그 task_id의 작업이 없습니다(끝난 지 오래돼 정리됐거나 MCP 서버가 다시 시작됨) — gemini_task_status로 목록을 보세요";

// ── Tool requests ────────────────────────────────────────────────────────

/// A validated tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolRequest {
    Status,
    Models {
        account: Option<String>,
    },
    Start {
        prompt: String,
        account: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        conversation_key: Option<String>,
        images: Vec<String>,
        wait_seconds: u64,
    },
    Task { task_id: Option<String>, wait_seconds: u64 },
    Cancel { task_id: String },
}

fn wait_schema(what: &str) -> Value {
    json!({"type": "integer", "minimum": 0, "maximum": MAX_WAIT_SECONDS, "description": what})
}

/// The tools, as `tools/list` shows them.
pub fn tool_definitions() -> Value {
    let no_args = json!({"type": "object", "properties": {}, "additionalProperties": false});
    let account = json!({
        "type": "string",
        "minLength": 1,
        "maxLength": MAX_ACCOUNT_CHARS,
        "description": "계정 지정(프로필 id 또는 목록 번호, 생략 시 자동). / Optional account (profile id or 1-based number; auto when omitted)."
    });
    let task_id = json!({"type": "string", "minLength": 1, "maxLength": MAX_TASK_ID_CHARS, "description": "gemini_task_start가 준 task_id. / The task_id gemini_task_start returned."});
    json!([
        {
            "name": "gemini_status",
            "title": "Gemini 웹 연결 상태",
            "description": "Antigravity MCP 등록 상태, EGO 설치 여부, 등록된 계정 요약(가린 값·방식·켜짐·상태·사용량 요약, 비밀·네트워크 없음). / Registration state, EGO availability, and registered account summary (masked display, mode, enabled, status, usage summary; no secrets, no network).",
            "inputSchema": no_args,
            "annotations": {"readOnlyHint": true, "idempotentHint": true, "openWorldHint": false}
        },
        {
            "name": "gemini_models",
            "title": "Gemini 웹 모델 목록",
            "description": "로그인된 계정이 지금 Gemini 웹에서 쓸 수 있는 모델(실측)과 계정 요약(가린 이메일·사용량). / Models the signed-in account offers in Gemini web right now, along with its masked account and usage summary.",
            "inputSchema": {
                "type": "object",
                "properties": {"account": account.clone()},
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": true, "idempotentHint": true, "openWorldHint": true}
        },
        {
            "name": "gemini_task_start",
            "title": "Gemini 웹에 작업 맡기기",
            "description": "사용자가 맡기라고 한 일을 Gemini 웹 에이전트에 보내고 바로 task_id를 돌려줍니다(wait_seconds만큼 기다릴 수 있음). 끝나지 않았으면 gemini_task_status로 나중에 확인하세요. / Hand a job the user asked for to the Gemini web agent; returns a task_id at once (or after wait_seconds).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": {"type": "string", "minLength": 1, "description": "맡길 일. / The job."},
                    "account": account,
                    "model": {"type": "string", "minLength": 1, "description": "gemini_models의 id(생략 시 웹 기본). / A model id from gemini_models (default: the web's)."},
                    "effort": {"type": "string", "enum": ["auto", "low", "medium", "high", "deep"], "description": "추론 강도(생략 시 auto, deep = Deep Think). / Reasoning effort (auto when omitted; deep = Deep Think)."},
                    "conversation_key": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_CONVERSATION_KEY_CHARS,
                        "description": "대화 키(같은 대화 키로 보내면 같은 Gemini 웹 대화를 이어 감, 생략 시 매번 새 대화). / Optional conversation key (reusing the same key continues the same Gemini web conversation; omitted starts a new conversation)."
                    },
                    "images": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": MAX_IMAGE_PATH_CHARS
                        },
                        "maxItems": MAX_IMAGES,
                        "description": "첨부할 로컬 이미지 절대 경로 목록(png/jpg/jpeg/webp/gif, 최대 10개, 파일당 20MB 이하, 일반 파일만 허용). / Optional local absolute image file paths (png/jpg/jpeg/webp/gif, max 10 files, 20MB each, regular files only)."
                    },
                    "wait_seconds": wait_schema("기다릴 최대 초(0~25, 기본 0). / Seconds to wait (0-25, default 0).")
                },
                "required": ["prompt"],
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true}
        },
        {
            "name": "gemini_task_status",
            "title": "Gemini 웹 작업 확인",
            "description": "task_id를 주면 그 작업의 상태·결과를, 없으면 최근 작업 목록을 봅니다. / One task's status and result, or the recent tasks without task_id.",
            "inputSchema": {
                "type": "object",
                "properties": {"task_id": task_id.clone(), "wait_seconds": wait_schema("끝나기를 기다릴 최대 초(0~25, 기본 0). / Seconds to wait for it to finish (0-25, default 0).")},
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": true, "idempotentHint": true, "openWorldHint": false}
        },
        {
            "name": "gemini_task_cancel",
            "title": "Gemini 웹 작업 취소",
            "description": "진행 중인 작업을 취소합니다(웹 읽기도 멈춤). / Cancel a running task.",
            "inputSchema": {
                "type": "object",
                "properties": {"task_id": task_id},
                "required": ["task_id"],
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false}
        }
    ])
}

fn opt_string(args: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.trim().to_string())),
        Some(_) => Err(format!("{key}는 비어 있지 않은 문자열이어야 합니다")),
    }
}

fn wait_arg(args: &Map<String, Value>) -> Result<u64, String> {
    match args.get("wait_seconds") {
        None | Some(Value::Null) => Ok(0),
        Some(v) => match v.as_u64() {
            Some(n) if n <= MAX_WAIT_SECONDS => Ok(n),
            _ => Err(format!("wait_seconds는 0~{MAX_WAIT_SECONDS} 사이 정수여야 합니다")),
        },
    }
}

fn task_id_arg(args: &Map<String, Value>) -> Result<Option<String>, String> {
    match opt_string(args, "task_id")? {
        Some(s) if s.chars().count() > MAX_TASK_ID_CHARS || s.chars().any(char::is_control) => {
            Err("task_id 형식이 올바르지 않습니다".to_string())
        }
        other => Ok(other),
    }
}

fn account_arg(args: &Map<String, Value>) -> Result<Option<String>, String> {
    match opt_string(args, "account")? {
        Some(s) if s.chars().count() > MAX_ACCOUNT_CHARS || s.chars().any(char::is_control) => {
            Err("account 형식이 올바르지 않습니다".to_string())
        }
        other => Ok(other),
    }
}

fn effort_arg(args: &Map<String, Value>) -> Result<Option<String>, String> {
    match opt_string(args, "effort")? {
        None => Ok(None),
        Some(e) => teamproxy_core::gemini_mcp::Effort::parse(&e)
            .map(|e| Some(e.as_str().to_string()))
            .map_err(|e| e.to_string()),
    }
}

fn conversation_key_arg(args: &Map<String, Value>) -> Result<Option<String>, String> {
    if let Some(Value::String(raw)) = args.get("conversation_key") {
        if raw.chars().any(char::is_control) {
            return Err("conversation_key 형식이 올바르지 않습니다".to_string());
        }
    }
    match opt_string(args, "conversation_key")? {
        Some(s) if s.chars().count() > MAX_CONVERSATION_KEY_CHARS => {
            Err("conversation_key 형식이 올바르지 않습니다".to_string())
        }
        other => Ok(other),
    }
}

fn images_arg(args: &Map<String, Value>) -> Result<Vec<String>, String> {
    match args.get("images") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            if items.len() > MAX_IMAGES {
                return Err(format!("이미지는 한 번에 최대 {MAX_IMAGES}개까지 첨부할 수 있습니다"));
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(raw) = item.as_str() else {
                    return Err("images의 각 항목은 비어 있지 않은 문자열이어야 합니다".to_string());
                };
                if raw.chars().any(char::is_control) {
                    return Err("images 경로 형식이 올바르지 않습니다".to_string());
                }
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err("images의 각 항목은 비어 있지 않은 문자열이어야 합니다".to_string());
                }
                if trimmed.chars().count() > MAX_IMAGE_PATH_CHARS {
                    return Err("images 경로 형식이 올바르지 않습니다".to_string());
                }
                out.push(trimmed.to_string());
            }
            Ok(out)
        }
        Some(_) => Err("images는 이미지 파일 경로 문자열 배열이어야 합니다".to_string()),
    }
}

/// Validate `arguments` for tool `name`. `Err` is a Korean message the model can act on.
pub fn parse_tool_request(name: &str, args: &Map<String, Value>) -> Result<ToolRequest, String> {
    let allowed: &[&str] = match name {
        "gemini_status" => &[],
        "gemini_models" => &["account"],
        "gemini_task_start" => &[
            "prompt",
            "account",
            "model",
            "effort",
            "conversation_key",
            "images",
            "wait_seconds",
        ],
        "gemini_task_status" => &["task_id", "wait_seconds"],
        "gemini_task_cancel" => &["task_id"],
        _ => return Err(format!("알 수 없는 도구입니다: {name}")),
    };
    if let Some(extra) = args.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(format!("{name}에 없는 인자입니다: {extra}"));
    }
    Ok(match name {
        "gemini_status" => ToolRequest::Status,
        "gemini_models" => ToolRequest::Models { account: account_arg(args)? },
        "gemini_task_start" => ToolRequest::Start {
            prompt: match args.get("prompt") {
                Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
                _ => return Err("prompt(맡길 일)는 비어 있지 않은 문자열이어야 합니다".to_string()),
            },
            account: account_arg(args)?,
            model: opt_string(args, "model")?,
            effort: effort_arg(args)?,
            conversation_key: conversation_key_arg(args)?,
            images: images_arg(args)?,
            wait_seconds: wait_arg(args)?,
        },
        "gemini_task_status" => ToolRequest::Task { task_id: task_id_arg(args)?, wait_seconds: wait_arg(args)? },
        _ => match task_id_arg(args)? {
            Some(task_id) => ToolRequest::Cancel { task_id },
            None => return Err("task_id가 필요합니다".to_string()),
        },
    })
}

// ── Results ──────────────────────────────────────────────────────────────

/// A successful tool result: the JSON as text plus `structuredContent`.
pub fn tool_ok(value: Value) -> Value {
    let structured = if value.is_object() { value } else { json!({ "result": value }) };
    json!({
        "content": [{"type": "text", "text": structured.to_string()}],
        "structuredContent": structured,
        "isError": false
    })
}

/// A failed tool result with a Korean reason.
pub fn tool_err(message: &str) -> Value {
    json!({"content": [{"type": "text", "text": message}], "isError": true})
}

/// What the agent should do next for a task in `status` / with error `kind`.
pub fn task_hint(status: &str, kind: Option<&str>) -> Option<&'static str> {
    match (status, kind) {
        ("running", _) => Some("아직 진행 중입니다 — 하던 일을 계속하다가 gemini_task_status(task_id, wait_seconds)로 다시 확인하세요. / Still running: keep working and poll gemini_task_status."),
        ("needs_approval", _) => Some("Gemini 웹이 사용자 확인을 기다립니다 — 사용자에게 Gemini 웹에서 직접 확인하라고 안내하세요. 대신 승인하거나 다시 보내지 마세요. / Gemini web waits for the user: ask them to confirm there themselves; never approve or resend on their behalf."),
        ("failed", Some("needs_user")) => Some("사용자가 Gemini 웹(로그인 등)을 직접 확인해야 합니다 — 사용자에게 안내하세요. / The user must check Gemini web (sign-in etc.) themselves."),
        ("failed", Some("quota_exhausted" | "agent_quota_exhausted")) => Some("계정 사용 한도에 도달했습니다 — 오류 문구의 초기화 시각 이후에 다시 시도하거나 다른 계정을 사용하세요. / Account quota reached: retry after the reset time shown in the error or switch accounts."),
        ("failed", Some("overloaded")) => Some("Gemini 웹이 일시적으로 과부하 상태입니다 — 잠시 뒤 다시 시도하세요. / Gemini web is temporarily overloaded: retry shortly."),
        _ => None,
    }
}

/// The hint for a task that ended once its question may already have been sent.
const MAYBE_SENT_HINT: &str = "질문이 이미 Gemini 웹에 전송됐을 수 있습니다 — 스스로 다시 보내지 말고, 사용자에게 Gemini 웹에서 그 대화를 확인하라고 안내하세요. / The question may already have been sent: do not resend it on your own; ask the user to check that conversation in Gemini web first.";

fn with_hint(mut task: Value) -> Value {
    let status = task.get("status").and_then(Value::as_str).unwrap_or_default().to_string();
    let kind = task.pointer("/error/type").and_then(Value::as_str).map(str::to_string);
    let maybe_sent = task.pointer("/error/maybe_sent") == Some(&Value::Bool(true));
    let hint = if maybe_sent && status != "needs_approval" {
        Some(MAYBE_SENT_HINT)
    } else {
        task_hint(&status, kind.as_deref())
    };
    if let (Some(hint), Some(obj)) = (hint, task.as_object_mut()) {
        obj.insert("hint".to_string(), json!(hint));
    }
    task
}

// ── Service ──────────────────────────────────────────────────────────────

/// The tools' state: the web backend, the registration gate and the job map.
pub struct GeminiService {
    backend: Arc<dyn WebBackend>,
    gate: Gate,
    jobs: Jobs,
    /// `true` once the input closed: calls still in flight (the model list) stop.
    closing: tokio::sync::watch::Sender<bool>,
}

impl GeminiService {
    pub fn new(backend: Arc<dyn WebBackend>, gate: Gate, limits: Limits) -> Self {
        Self { backend, gate, jobs: Jobs::new(limits), closing: tokio::sync::watch::Sender::new(false) }
    }

    /// `(jobs kept, tasks still holding a handle)`.
    pub fn job_counts(&self) -> (usize, usize) {
        self.jobs.counts()
    }

    /// Cancel every running job and call in flight, and wait for the jobs' tasks.
    pub async fn shutdown(&self) {
        self.closing.send_replace(true);
        self.jobs.shutdown().await;
    }

    /// The model list, dropped (cancelling the web call) when the input closes.
    async fn models(&self, account: Option<String>) -> Result<Value, String> {
        let mut closing = self.closing.subscribe();
        tokio::select! {
            listed = self.backend.list_models(self.gate.send_check(), account) => {
                listed
                    .map(|reply| {
                        json!({
                            "models": reply.models,
                            "mode": reply.mode.as_str(),
                            "account": reply.account,
                        })
                    })
                    .map_err(|f| f.message)
            }
            _ = closing.wait_for(|closed| *closed) => Err("MCP 연결이 끝나 취소했습니다".to_string()),
        }
    }

    fn status(&self) -> Value {
        let registration = match self.gate.registration() {
            Ok(r) => json!({"state": r.key(), "active": r.is_active(), "label": r.label_ko()}),
            Err(e) => json!({"state": "error", "active": false, "label": e.to_string()}),
        };
        let ego = match self.backend.availability() {
            Ok(()) => json!({"installed": true}),
            Err(f) => json!({"installed": false, "type": f.kind, "message": f.message}),
        };
        let (has_registry, accounts, accounts_error) = match self.backend.accounts_status() {
            Ok(Some(views)) => (true, views, None),
            Ok(None) => (false, Vec::new(), None),
            Err(e) => (true, Vec::new(), Some(e)),
        };
        let mut status = json!({
            "server": SERVER_NAME,
            "version": env!("CARGO_PKG_VERSION"),
            "registration": registration,
            "config_path": self.gate.config_path().display().to_string(),
            "ego": ego,
            "has_accounts_registry": has_registry,
            "accounts": accounts,
        });
        if let Some(e) = accounts_error {
            status["accounts_error"] = json!(e);
        }
        status
    }

    /// Run one validated tool call.
    pub async fn run(&self, req: ToolRequest) -> Result<Value, String> {
        self.jobs.prune();
        match req {
            ToolRequest::Status => Ok(self.status()),
            // The gate is checked here and again by the backend right before each request.
            ToolRequest::Models { account } => {
                self.gate.check()?;
                self.models(account).await
            }
            ToolRequest::Start {
                prompt,
                account,
                model,
                effort,
                conversation_key,
                images,
                wait_seconds,
            } => {
                self.gate.check()?;
                let job = StartJob {
                    prompt,
                    account,
                    model,
                    effort,
                    conversation_key,
                    images,
                };
                let id = self.jobs.start(self.backend.clone(), self.gate.send_check(), job)?;
                let task = self.jobs.wait(&id, wait_seconds).await.ok_or(NOT_FOUND)?;
                Ok(with_hint(task))
            }
            ToolRequest::Task { task_id: None, .. } => Ok(self.jobs.list()),
            ToolRequest::Task { task_id: Some(id), wait_seconds } => {
                let task = self.jobs.wait(&id, wait_seconds).await.ok_or(NOT_FOUND)?;
                Ok(with_hint(task))
            }
            ToolRequest::Cancel { task_id } => {
                self.jobs.cancel(&task_id).map(with_hint).ok_or_else(|| NOT_FOUND.to_string())
            }
        }
    }
}

// ── JSON-RPC ─────────────────────────────────────────────────────────────

fn rpc_result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// What one JSON-RPC message needs.
#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    /// Answer right away (`None` = a notification or a client response: no answer).
    Reply(Option<Value>),
    /// Run a tool, then answer `id` with its result.
    Call { id: Value, request: Result<ToolRequest, String> },
}

/// Decide what one (non-batch) message needs without any I/O.
pub fn plan_message(msg: &Value) -> Plan {
    let Some(obj) = msg.as_object() else {
        return Plan::Reply(Some(rpc_error(&Value::Null, -32600, "Invalid Request")));
    };
    let id = obj.get("id").cloned();
    let id_ok = id.as_ref().is_none_or(|v| v.is_string() || v.is_number() || v.is_null());
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || !id_ok {
        let reply_id = id.filter(|_| id_ok).unwrap_or(Value::Null);
        return Plan::Reply(Some(rpc_error(&reply_id, -32600, "Invalid Request")));
    }
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        // A response to a request we never send, or garbage: answer only garbage that has an id.
        let is_response = obj.contains_key("result") || obj.contains_key("error");
        return Plan::Reply(match (id, is_response) {
            (Some(id), false) => Some(rpc_error(&id, -32600, "Invalid Request")),
            _ => None,
        });
    };
    let Some(id) = id else {
        return Plan::Reply(None); // notification (initialized, cancelled, …)
    };
    if id.is_null() {
        // MCP: a request id must be a string or a number.
        return Plan::Reply(Some(rpc_error(&Value::Null, -32600, "Invalid Request")));
    }
    let params = obj.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str);
            let version = asked.filter(|v| PROTOCOL_VERSIONS.contains(v)).unwrap_or(PROTOCOL_VERSIONS[0]);
            Plan::Reply(Some(rpc_result(
                &id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": SERVER_NAME, "title": "TeamProxy Gemini", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": INSTRUCTIONS
                }),
            )))
        }
        "ping" => Plan::Reply(Some(rpc_result(&id, json!({})))),
        "tools/list" => Plan::Reply(Some(rpc_result(&id, json!({ "tools": tool_definitions() })))),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Plan::Reply(Some(rpc_error(&id, -32602, "params.name이 필요합니다")));
            };
            if !TOOL_NAMES.contains(&name) {
                return Plan::Reply(Some(rpc_error(&id, -32602, &format!("알 수 없는 도구입니다: {name}"))));
            }
            let args = match params.get("arguments") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(m)) => m.clone(),
                Some(_) => return Plan::Reply(Some(rpc_error(&id, -32602, "arguments는 객체여야 합니다"))),
            };
            Plan::Call { id, request: parse_tool_request(name, &args) }
        }
        _ => Plan::Reply(Some(rpc_error(&id, -32601, "Method not found"))),
    }
}

async fn answer(msg: &Value, service: &GeminiService) -> Option<Value> {
    match plan_message(msg) {
        Plan::Reply(reply) => reply,
        Plan::Call { id, request } => {
            let result = match request {
                Ok(req) => match service.run(req).await {
                    Ok(v) => tool_ok(v),
                    Err(e) => tool_err(&e),
                },
                Err(e) => tool_err(&e),
            };
            Some(rpc_result(&id, result))
        }
    }
}

/// Answer one input line (a message or a batch). `None` = nothing to write.
pub async fn handle_line(line: &str, service: &GeminiService) -> Option<Value> {
    if line.trim().is_empty() {
        return None;
    }
    let msg: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(_) => return Some(rpc_error(&Value::Null, -32700, "Parse error")),
    };
    match msg {
        Value::Array(items) if items.is_empty() => Some(rpc_error(&Value::Null, -32600, "Invalid Request")),
        Value::Array(items) => {
            let mut out = Vec::new();
            for item in &items {
                out.extend(answer(item, service).await);
            }
            (!out.is_empty()).then_some(Value::Array(out))
        }
        single => answer(&single, service).await,
    }
}

/// Serve MCP over `reader`/`writer` until the input ends. Messages run concurrently (a long
/// `wait_seconds` never blocks a `ping`) and finished handlers are reaped as they end. At the
/// end every running job is cancelled. Each answer is one line.
pub async fn serve<R, W>(reader: R, writer: W, service: Arc<GeminiService>)
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_until(reader, writer, service, std::future::pending()).await;
}

/// [`serve`], also ending the same way once `stop` resolves (a signal to this process): the jobs'
/// browser runs must not outlive it.
pub async fn serve_until<R, W>(
    reader: R,
    writer: W,
    service: Arc<GeminiService>,
    stop: impl std::future::Future<Output = ()>,
) where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut stop = std::pin::pin!(stop);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let mut writer_task = tokio::spawn(async move {
        let mut writer = writer;
        while let Some(line) = rx.recv().await {
            if writer.write_all(line.as_bytes()).await.is_err()
                || writer.write_all(b"\n").await.is_err()
                || writer.flush().await.is_err()
            {
                break;
            }
        }
    });
    let mut reader = reader;
    // Kept across loop turns: a partly read line survives another branch winning the select.
    let mut buf = Vec::new();
    let mut calls = tokio::task::JoinSet::new();
    let mut stopped = false;
    loop {
        tokio::select! {
            read = reader.read_until(b'\n', &mut buf) => {
                if !matches!(read, Ok(n) if n > 0) {
                    break; // EOF or a read error: the client is gone
                }
                let raw = std::mem::take(&mut buf);
                let service = service.clone();
                let tx = tx.clone();
                calls.spawn(async move {
                    // A line that is not UTF-8 is a parse error for that line only.
                    let reply = match std::str::from_utf8(&raw) {
                        Ok(line) => handle_line(line.trim_end_matches(['\n', '\r']), &service).await,
                        Err(_) => Some(rpc_error(&Value::Null, -32700, "Parse error")),
                    };
                    if let Some(reply) = reply {
                        let _ = tx.send(reply.to_string());
                    }
                });
            }
            Some(_) = calls.join_next(), if !calls.is_empty() => {}
            _ = &mut stop => {
                stopped = true;
                break;
            }
        }
    }
    // Input closed (or told to stop): the client is gone — stop the jobs (their web calls drop), then let the
    // handlers still waiting on them answer and end.
    service.shutdown().await;
    while calls.join_next().await.is_some() {}
    drop(tx);
    // After EOF every answer is written however slowly it is read; a signal, then or before, ends
    // the wait for a client that does not read.
    if !stopped {
        tokio::select! {
            _ = &mut writer_task => return,
            _ = &mut stop => {}
        }
    }
    if tokio::time::timeout(STOP_FLUSH_GRACE, &mut writer_task).await.is_err() {
        writer_task.abort();
    }
}
