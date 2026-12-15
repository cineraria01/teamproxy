//! Gemini web MCP for Antigravity: `teamagy gemini-mcp …` (= `teamproxy agy gemini-mcp …`).
//!
//! - `serve`: a stdio MCP server ([`rpc`]) whose tools let the Antigravity agent hand a job the
//!   user asked for to the Gemini web agent, keep working, and collect the result later. Jobs
//!   live in this process ([`jobs`]); each asks the web once through
//!   `teamproxy_core::gemini_mcp::GeminiWeb` — directly, never through the TeamProxy server.
//! - `install|status|uninstall`: the `teamproxy-gemini` entry in Antigravity's MCP config
//!   (`teamproxy_core::gemini_mcp::registration`, shared with the GUI). That entry is the ON/OFF
//!   switch: the server checks it before every web request.
//!
//! Separate from the Codex statusline MCP (`statusline --mcp`). Nothing is approved on the
//! user's behalf: a web confirmation stops the job as `needs_approval`.

pub mod backend;
pub mod jobs;
pub mod rpc;

pub use backend::{BoxFuture, Gate, SendCheck, WebBackend, WebFailure, WebReply, GATE_CLOSED};
pub use jobs::{JobStatus, Limits, StartJob};
pub use rpc::{
    handle_line, parse_tool_request, plan_message, serve, tool_definitions, GeminiService, Plan,
    ToolRequest, MAX_WAIT_SECONDS, PROTOCOL_VERSIONS, TOOL_NAMES,
};

use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

use crate::commands::{has_flag_before_double_dash, json_error_line, positional_args};
use teamproxy_core::config::PoolKind;
use teamproxy_core::gemini_mcp::registration::{self, Change, Registration, SERVER_NAME};
use teamproxy_core::gemini_mcp::{Effort, GeminiError, GeminiWeb, RunGate, WebModel};

// ── The real web ─────────────────────────────────────────────────────────

/// The Gemini web through the user's EGO browser (found again for every call, so installing
/// EGO while the MCP server runs needs no restart).
pub struct LiveWeb;

fn failure(e: &GeminiError) -> WebFailure {
    WebFailure::new(e.kind(), e.to_string())
}

/// The web with `check` asked right before every browser run (after any wait for another
/// run), so turning the switch off stops a call already under way before it sends.
fn gated_web(check: SendCheck) -> Result<GeminiWeb, WebFailure> {
    let web = GeminiWeb::discover().map_err(|e| failure(&e))?;
    Ok(web.with_gate(RunGate::new(move || check())))
}

fn model_json(m: &WebModel) -> Value {
    json!({ "id": m.id, "title": m.title, "description": m.description, "category": m.mode_category })
}

impl WebBackend for LiveWeb {
    fn availability(&self) -> Result<(), WebFailure> {
        GeminiWeb::discover().map(|_| ()).map_err(|e| failure(&e))
    }

    fn list_models(&self, check: SendCheck) -> BoxFuture<'_, Result<Vec<Value>, WebFailure>> {
        Box::pin(async move {
            let web = gated_web(check)?;
            let models = web.list_models().await.map_err(|e| failure(&e))?;
            Ok(models.iter().map(model_json).collect())
        })
    }

    fn ask(
        &self,
        check: SendCheck,
        model: Option<String>,
        prompt: String,
        effort: Option<String>,
    ) -> BoxFuture<'_, Result<WebReply, WebFailure>> {
        Box::pin(async move {
            let effort = match effort.as_deref() {
                Some(e) => Effort::parse(e).map_err(|e| failure(&e))?,
                None => Effort::default(),
            };
            let web = gated_web(check)?;
            let answer = web.ask(model.as_deref(), &prompt, effort).await.map_err(|e| failure(&e))?;
            Ok(WebReply { answered_by: answer.answered_by, text: answer.text })
        })
    }
}

// ── CLI ──────────────────────────────────────────────────────────────────

const USAGE: &str = "사용법: teamagy gemini-mcp install|status|uninstall [--json] | teamagy gemini-mcp serve";

fn fail(as_json: bool, code: &str, message: &str) -> i32 {
    if as_json {
        println!("{}", json_error_line(code, message));
    } else {
        eprintln!("{message}");
    }
    1
}

/// This binary as the registration names it (the real file, never an alias link).
fn this_exe() -> anyhow::Result<PathBuf> {
    crate::commands::canonical_current_exe()
}

fn registration_json(reg: &Registration) -> Value {
    json!({ "state": reg.key(), "active": reg.is_active(), "label": reg.label_ko() })
}

fn print_result(as_json: bool, changed: Option<Change>, reg: &Registration, path: &std::path::Path, exe: &std::path::Path, headline: &str) {
    if as_json {
        let mut v = json!({
            "ok": true,
            "server": SERVER_NAME,
            "registration": registration_json(reg),
            "config_path": path.display().to_string(),
            // The value the file holds (`\\?\` dropped on Windows), not the raw canonical path.
            "command": registration::command_for(exe).unwrap_or_else(|_| exe.display().to_string()),
        });
        if let Some(c) = changed {
            v["changed"] = json!(c == Change::Written);
        }
        println!("{v}");
    } else {
        println!("{headline}");
        println!("상태: {}", reg.label_ko());
        println!("Antigravity MCP 설정: {}", path.display());
    }
}

/// `gemini-mcp install|status|uninstall|serve` (Agy pool only).
pub async fn cmd_gemini_mcp(pool: PoolKind, args: &[String]) -> i32 {
    let as_json = has_flag_before_double_dash(args, "--json");
    if pool != PoolKind::Agy {
        return fail(
            as_json,
            "usage",
            "gemini-mcp는 Antigravity(Agy) 풀 명령입니다 — `teamagy gemini-mcp …` 또는 `teamproxy agy gemini-mcp …`로 실행하세요",
        );
    }
    let positional = positional_args(args, &[]);
    let sub = positional.first().map(String::as_str);
    if sub == Some("serve") {
        return cmd_serve().await;
    }
    let path = registration::config_path();
    let exe = match this_exe() {
        Ok(exe) => exe,
        Err(e) => return fail(as_json, "error", &format!("실행 파일 경로를 알 수 없습니다: {e}")),
    };
    let done = match sub {
        Some("install") => registration::register(&path, &exe).and_then(|c| {
            let reg = registration::status(&path, &exe)?;
            let headline = match c {
                Change::Written => format!("Antigravity MCP에 {SERVER_NAME}를 등록했습니다 — Antigravity를 다시 시작하면(또는 MCP 목록을 새로 고치면) Gemini 웹 도구가 보입니다"),
                Change::Unchanged => format!("{SERVER_NAME}가 이미 등록돼 있어 바꾸지 않았습니다"),
            };
            Ok((Some(c), reg, headline))
        }),
        Some("status") => registration::status(&path, &exe)
            .map(|reg| (None, reg, format!("Gemini 웹 MCP({SERVER_NAME})"))),
        Some("uninstall") => registration::unregister(&path).and_then(|c| {
            let reg = registration::status(&path, &exe)?;
            let headline = match c {
                Change::Written => format!("Antigravity MCP에서 {SERVER_NAME}를 해제했습니다 — 이미 떠 있는 서버도 다음 요청부터 Gemini 웹에 보내지 않습니다"),
                Change::Unchanged => format!("{SERVER_NAME}가 등록돼 있지 않아 바꾸지 않았습니다"),
            };
            Ok((Some(c), reg, headline))
        }),
        Some(other) => return fail(as_json, "usage", &format!("알 수 없는 gemini-mcp 명령입니다: {other}\n{USAGE}")),
        None => return fail(as_json, "usage", USAGE),
    };
    match done {
        Ok((changed, reg, headline)) => {
            print_result(as_json, changed, &reg, &path, &exe, &headline);
            0
        }
        Err(e) => fail(as_json, "error", &e.to_string()),
    }
}

/// `gemini-mcp serve`: the stdio MCP server, until stdin closes.
async fn cmd_serve() -> i32 {
    let exe = this_exe().ok().or_else(|| std::env::current_exe().ok()).unwrap_or_default();
    let gate = Gate::new(registration::config_path(), exe);
    let service = Arc::new(GeminiService::new(Arc::new(LiveWeb), gate, Limits::default()));
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    serve(stdin, tokio::io::stdout(), service).await;
    0
}
