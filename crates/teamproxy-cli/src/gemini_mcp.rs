//! Gemini web MCP for Antigravity: `teamagy gemini-mcp …` (= `teamproxy agy gemini-mcp …`).
//!
//! - `serve`: a stdio MCP server ([`rpc`]) whose tools let the Antigravity agent hand a job the
//!   user asked for to the Gemini web agent or plain chat, keep working, and collect the result
//!   later. Jobs live in this process ([`jobs`]); each asks the web once through
//!   `teamproxy_core::gemini_mcp::GeminiWeb` — directly, never through the TeamProxy server.
//! - `install|status|uninstall`: the `teamproxy-gemini` entry in Antigravity's MCP config
//!   (`teamproxy_core::gemini_mcp::registration`, shared with the GUI). That entry is the ON/OFF
//!   switch: the server checks it before every browser run.
//! - `accounts`: multi-account registry management (`scan`, `list`, `usage`, `enable`, `disable`,
//!   `priority`) over the user's EGO browser profiles without ever emitting raw emails, hashes,
//!   tokens, cookies, or registry file paths.
//! - `relay` / `relay-hook`: Antigravity Gemini web relay plugin management (`install`,
//!   `uninstall`, `status`), global always-relay default (`default on|off|status`),
//!   per-conversation toggles (`on`, `off`, `effort`, `new`), and the fail-open `PreInvocation` hook entry point.
//!
//! Separate from the Codex statusline MCP (`statusline --mcp`). Nothing is approved on the
//! user's behalf: a web confirmation stops the job as `needs_approval`.

pub mod backend;
pub mod jobs;
pub mod rpc;

pub use backend::{
    AskRequest, BoxFuture, Gate, ModelsReply, SendCheck, WebBackend, WebFailure, WebReply,
    GATE_CLOSED,
};
pub use jobs::{JobStatus, Limits, StartJob};
pub use rpc::{
    handle_line, parse_tool_request, plan_message, serve, serve_until, tool_definitions,
    GeminiService, Plan, ToolRequest, MAX_WAIT_SECONDS, PROTOCOL_VERSIONS, TOOL_NAMES,
};

use serde_json::{json, Value};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::commands::{
    flag_value_before_sep, has_flag_before_double_dash, json_error_line, positional_args,
};
use teamproxy_core::config::{now_ms, PoolKind};
use teamproxy_core::gemini_mcp::accounts;
use teamproxy_core::gemini_mcp::registration::{self, Change, Registration, SERVER_NAME};
use teamproxy_core::gemini_mcp::relay;
use teamproxy_core::gemini_mcp::{
    format_usage_summary_ko, refresh_ego_usage, scan_ego_accounts, AccountPublicView,
    AccountUsageOutcome, AccountsRegistry, Effort, GeminiError, GeminiWeb, GeminiWebAccount,
    RelaySessionState, RunGate, SendLatch, TurnRequest, UsageRefreshResult, WebModel,
};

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

    fn accounts_status(&self) -> Result<Option<Vec<AccountPublicView>>, String> {
        let path = accounts::accounts_path();
        AccountsRegistry::read(&path)
            .map(|reg| reg.map(|r| r.public_views()))
            .map_err(|e| redact_accounts_path(&e.to_string(), &path))
    }

    fn list_models(
        &self,
        check: SendCheck,
        account: Option<String>,
    ) -> BoxFuture<'_, Result<ModelsReply, WebFailure>> {
        Box::pin(async move {
            let web = gated_web(check)?;
            let res = web
                .list_models_for(account.as_deref())
                .await
                .map_err(|e| failure(&e))?;
            Ok(ModelsReply {
                mode: res.mode,
                account: res.account,
                models: res.models.iter().map(model_json).collect(),
            })
        })
    }

    fn ask(
        &self,
        check: SendCheck,
        latch: SendLatch,
        req: AskRequest,
    ) -> BoxFuture<'_, Result<WebReply, WebFailure>> {
        // Capture the task deadline synchronously before the caller's outer `TASK_TIMEOUT` starts
        // polling, so this deadline is always `<=` the outer timeout and `EgoTransport` refuses to
        // launch a turn once fewer than `send_run_limit` remain.
        let task_deadline = std::time::Instant::now() + teamproxy_core::gemini_mcp::TASK_TIMEOUT;
        Box::pin(async move {
            let effort = match req.effort.as_deref() {
                Some(e) => Effort::parse(e).map_err(|e| failure(&e))?,
                None => Effort::default(),
            };
            let web = gated_web(check)?
                .with_send_latch(latch)
                .with_task_deadline(task_deadline);
            let image_paths: Vec<PathBuf> = req.images.iter().map(PathBuf::from).collect();
            let turn_req = TurnRequest {
                account: req.account.as_deref(),
                model: req.model.as_deref(),
                prompt: &req.prompt,
                effort,
                conversation_key: req.conversation_key.as_deref(),
                images: &image_paths,
            };
            let answer = web.ask_turn_detailed(&turn_req).await.map_err(|te| {
                WebFailure::new(te.error.kind(), te.message())
                    .maybe_sent(te.maybe_sent)
                    .with_context(te.mode, te.account)
            })?;
            Ok(WebReply {
                mode: answer.mode,
                account: answer.account,
                answered_by: answer.answered_by,
                thread: answer.thread,
                thread_reason: answer.thread_reason,
                text: answer.text,
            })
        })
    }
}

// ── CLI ──────────────────────────────────────────────────────────────────

const USAGE: &str = "사용법: teamagy gemini-mcp install|status|uninstall|accounts|relay [--json] | teamagy gemini-mcp serve";
const ACCOUNTS_USAGE: &str = "사용법: teamagy gemini-mcp accounts [scan|list|usage [<계정>]|enable <계정>|disable <계정>|priority <계정> <n>] [--json]";
const RELAY_USAGE: &str = "사용법: teamagy gemini-mcp relay install|uninstall|status [--json] | teamagy gemini-mcp relay default on|off|status [--account <계정>] [--model <모델>] [--effort <강도>] [--json] | teamagy gemini-mcp relay on <대화키> [--account <계정>] [--model <모델>] [--effort <강도>] [--json] | teamagy gemini-mcp relay off <대화키> [--json] | teamagy gemini-mcp relay effort <대화키> <강도> [--json] | teamagy gemini-mcp relay new <대화키> [--json]";
const RELAY_DEFAULT_USAGE: &str = "사용법: teamagy gemini-mcp relay default on [--account <계정>] [--model <모델>] [--effort <강도>] [--json] | teamagy gemini-mcp relay default off|status [--json]";
const RELAY_INSTALL_NOTICE: &str =
    "중계 플러그인이 설치되지 않아 아직 동작하지 않습니다 — `teamagy gemini-mcp relay install`을 실행하세요";
const RELAY_VALUE_FLAGS: &[&str] = &["--account", "--model", "--effort"];
const RELAY_HOOK_MAX_STDIN: u64 = 4 * 1024 * 1024;
const NO_ACCOUNTS_HINT: &str =
    "등록된 계정이 없습니다 — `teamagy gemini-mcp accounts scan`으로 EGO 프로필을 찾으세요";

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

fn registration_result_json(res: &anyhow::Result<Registration>) -> Value {
    match res {
        Ok(reg) => registration_json(reg),
        Err(e) => json!({ "state": "error", "active": false, "label": e.to_string() }),
    }
}

fn redact_accounts_path(msg: &str, path: &Path) -> String {
    let mut out = msg.to_string();
    for ancestor in path.ancestors().take(3) {
        let text = ancestor.display().to_string();
        if text.len() > 1 {
            let label = ancestor
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("gemini-web-accounts.json");
            out = out.replace(&text, label);
        }
    }
    out
}

fn print_result(
    as_json: bool,
    changed: Option<Change>,
    reg: &Registration,
    path: &Path,
    exe: &Path,
    headline: &str,
) {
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

fn print_accounts_table(accounts: &[AccountPublicView]) {
    let now = now_ms();
    for acc in accounts {
        let state = if acc.enabled { "켜짐" } else { "꺼짐" };
        let email = if acc.masked_email.is_empty() {
            "-"
        } else {
            acc.masked_email.as_str()
        };
        let status = if acc.status_reason.is_empty() {
            acc.status.label_ko().to_string()
        } else {
            format!("{} ({})", acc.status.label_ko(), acc.status_reason)
        };
        println!(
            "#{} [{}] {} ({}) | {} | {} | 모델 {}개 | {}",
            acc.priority,
            state,
            acc.profile_name,
            acc.profile_id,
            email,
            acc.mode.label_ko(),
            acc.model_count,
            status,
        );
        if let Some(usage) = &acc.usage {
            println!("  사용량: {}", format_usage_summary_ko(usage, now));
        }
    }
}

fn format_usage_outcome_detail(item: &AccountUsageOutcome, now: i64) -> String {
    if item.ok {
        return match &item.usage {
            Some(usage) => format_usage_summary_ko(usage, now),
            None => "사용량 미확인".to_string(),
        };
    }
    let err = item.error.as_deref().map(str::trim).filter(|s| !s.is_empty());
    match (&item.usage, err) {
        (Some(usage), Some(err)) if usage.has_measurements() => {
            if usage
                .last_error
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            {
                format_usage_summary_ko(usage, now)
            } else {
                format!("{} · 오류: {err}", format_usage_summary_ko(usage, now))
            }
        }
        (_, Some(err)) => format!("실패: {err}"),
        (Some(usage), None) => format_usage_summary_ko(usage, now),
        (None, None) => "실패: 사용량을 읽지 못함".to_string(),
    }
}

fn format_usage_results_text(res: &UsageRefreshResult, now: i64) -> String {
    use std::fmt::Write as _;

    let mut out = format!(
        "사용량 조회 완료: 전체 {}개 (갱신 {}, 실패 {})",
        res.total, res.updated, res.failed
    );
    for item in &res.results {
        let email = if item.account.masked_email.is_empty() {
            "-"
        } else {
            item.account.masked_email.as_str()
        };
        let _ = write!(
            out,
            "\n#{} {} ({}) | {} | {} | {}",
            item.account.n,
            item.account.profile_name,
            item.account.profile_id,
            email,
            item.account.mode.label_ko(),
            format_usage_outcome_detail(item, now),
        );
    }
    out
}

fn render_accounts_usage_outcome_at(
    res: &UsageRefreshResult,
    as_json: bool,
    now: i64,
) -> (String, i32) {
    let all_failed = res.total > 0 && res.updated == 0 && res.failed > 0;
    let code = if all_failed { 1 } else { 0 };
    let text = if as_json {
        let views = res.registry.public_views();
        let mut obj = json!({
            "ok": !all_failed,
            "total": res.total,
            "updated": res.updated,
            "failed": res.failed,
            "accounts": views,
            "results": res.results,
        });
        if all_failed {
            let summary = format!(
                "사용량 조회 실패: 전체 {}개 중 실패 {}개",
                res.total, res.failed
            );
            let message = match res.results.iter().find_map(|r| r.error.as_deref()) {
                Some(first) if !first.is_empty() => format!("{summary} ({first})"),
                _ => summary,
            };
            if let Some(map) = obj.as_object_mut() {
                map.insert("error".to_string(), json!("usage_refresh_failed"));
                map.insert("message".to_string(), json!(message));
            }
        }
        obj.to_string()
    } else {
        format_usage_results_text(res, now)
    };
    (text, code)
}

fn render_accounts_usage_outcome(res: &UsageRefreshResult, as_json: bool) -> (String, i32) {
    render_accounts_usage_outcome_at(res, as_json, now_ms())
}

/// Renders `accounts usage` output as `(text, to_stderr, exit_code)`.
fn render_accounts_usage_result(
    res: Result<UsageRefreshResult, GeminiError>,
    as_json: bool,
    path: &Path,
) -> (String, bool, i32) {
    match res {
        Ok(outcome) => {
            let (text, code) = render_accounts_usage_outcome(&outcome, as_json);
            (text, false, code)
        }
        Err(e) => {
            let message = redact_accounts_path(&e.to_string(), path);
            if as_json {
                (json_error_line(e.kind(), &message), false, 1)
            } else {
                (message, true, 1)
            }
        }
    }
}

/// Resolves on the first signal to end this process (Ctrl-C, SIGTERM, a closed terminal), caught
/// from this call on: call it before starting anything a signal must stop.
fn stop_signal() -> impl std::future::Future<Output = ()> {
    let mut watcher = teamproxy_platform::SignalWatcher::new();
    async move {
        watcher.next().await;
    }
}

const STOPPED: &str = "신호를 받아 중단했습니다 — 진행 중이던 EGO 실행도 멈췄습니다";

/// `work`, or `None` once this process is told to stop: dropping it ends its `ego-browser` run,
/// which a plain exit would leave behind, still moving the page.
async fn until_stopped<T>(work: impl std::future::Future<Output = T>) -> Option<T> {
    let stop = stop_signal();
    tokio::select! {
        out = work => Some(out),
        _ = stop => None,
    }
}

/// `gemini-mcp accounts [scan|list|usage [<계정>]|enable|disable|priority] [--json]`
async fn cmd_accounts(args: &[String], as_json: bool) -> i32 {
    let positional = positional_args(args, &[]);
    let action = positional.get(1).map(String::as_str).unwrap_or("list");
    let path = accounts::accounts_path();
    match action {
        "scan" => {
            if positional.len() > 2 {
                return fail(as_json, "usage", ACCOUNTS_USAGE);
            }
            let scan_and_refresh = async {
                let scan = scan_ego_accounts(true).await?;
                // `agy` runs block: off this task, so a signal still ends the command meanwhile.
                let registry = scan.registry.clone();
                let relay_refresh = tokio::task::spawn_blocking(move || match this_exe().ok() {
                    Some(exe) => relay::refresh_if_installed(&exe, &registry),
                    None => Ok(None),
                })
                .await
                .unwrap_or_else(|e| Err(e.into()));
                Ok::<_, GeminiError>((scan, relay_refresh))
            };
            let Some(scanned) = until_stopped(scan_and_refresh).await else {
                return fail(as_json, "cancelled", STOPPED);
            };
            match scanned {
                Ok((scan, relay_refresh)) => {
                    let views = scan.registry.public_views();
                    if as_json {
                        let mut v = json!({
                            "ok": true,
                            "total": scan.total,
                            "ready": scan.ready,
                            "needs_login": scan.needs_login,
                            "failed": scan.failed,
                            "accounts": views,
                        });
                        match relay_refresh {
                            Ok(Some(st)) => {
                                v["relay_refreshed"] = json!(true);
                                v["relay"] = json!(st);
                            }
                            Ok(None) => {}
                            Err(e) => {
                                v["relay_refreshed"] = json!(false);
                                v["relay_refresh_error"] = json!(e.to_string());
                            }
                        }
                        println!("{v}");
                    } else {
                        println!(
                            "EGO 계정 스캔 완료: 전체 {}개 (정상 {}, 로그인 필요 {}, 실패 {})",
                            scan.total, scan.ready, scan.needs_login, scan.failed
                        );
                        print_accounts_table(&views);
                        match relay_refresh {
                            Ok(Some(st)) => {
                                if !st.model_commands.is_empty() {
                                    println!(
                                        "중계 모델 바로가기 갱신됨: {}",
                                        st.model_commands.join(", ")
                                    );
                                } else {
                                    println!(
                                        "중계 플러그인 명령 목록을 갱신했습니다(모델 바로가기 없음)"
                                    );
                                }
                            }
                            Ok(None) => {}
                            Err(e) => {
                                eprintln!(
                                    "안내: 중계 플러그인 모델 목록 갱신에 실패했습니다: {e}"
                                );
                            }
                        }
                    }
                    0
                }
                Err(e) => fail(as_json, e.kind(), &redact_accounts_path(&e.to_string(), &path)),
            }
        }
        "list" => {
            if positional.len() > 2 {
                return fail(as_json, "usage", ACCOUNTS_USAGE);
            }
            match AccountsRegistry::read(&path) {
                Ok(None) => {
                    if as_json {
                        println!("{}", json!({ "ok": true, "has_registry": false, "accounts": [] }));
                    } else {
                        println!("{NO_ACCOUNTS_HINT}");
                    }
                    0
                }
                Ok(Some(reg)) => {
                    let views = reg.public_views();
                    if as_json {
                        println!("{}", json!({ "ok": true, "has_registry": true, "accounts": views }));
                    } else if views.is_empty() {
                        println!("{NO_ACCOUNTS_HINT}");
                    } else {
                        print_accounts_table(&views);
                    }
                    0
                }
                Err(e) => fail(as_json, "error", &redact_accounts_path(&e.to_string(), &path)),
            }
        }
        "usage" => {
            if positional.len() > 3 {
                return fail(as_json, "usage", ACCOUNTS_USAGE);
            }
            let selector = positional
                .get(2)
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(refreshed) = until_stopped(refresh_ego_usage(selector, true)).await else {
                return fail(as_json, "cancelled", STOPPED);
            };
            let (out, to_stderr, code) = render_accounts_usage_result(refreshed, as_json, &path);
            if to_stderr {
                eprintln!("{out}");
            } else {
                println!("{out}");
            }
            code
        }
        "enable" | "disable" => {
            if positional.len() != 3 {
                return fail(as_json, "usage", ACCOUNTS_USAGE);
            }
            let selector = positional[2].trim();
            if selector.is_empty() {
                return fail(as_json, "usage", ACCOUNTS_USAGE);
            }
            let enabled = action == "enable";
            match AccountsRegistry::set_enabled_at(&path, selector, enabled) {
                Ok(reg) => {
                    let changed = reg.resolve(selector).map(GeminiWebAccount::public_view);
                    let views = reg.public_views();
                    if as_json {
                        println!("{}", json!({ "ok": true, "account": changed, "accounts": views }));
                    } else {
                        let label = if enabled { "켜짐" } else { "꺼짐" };
                        if let Some(acc) = &changed {
                            println!(
                                "계정 #{} {}({})을(를) {label} 상태로 변경했습니다",
                                acc.priority, acc.profile_name, acc.profile_id
                            );
                        }
                        print_accounts_table(&views);
                    }
                    0
                }
                Err(e) => fail(as_json, e.kind(), &redact_accounts_path(&e.to_string(), &path)),
            }
        }
        "priority" => {
            if positional.len() != 4 {
                return fail(as_json, "usage", ACCOUNTS_USAGE);
            }
            let selector = positional[2].trim();
            if selector.is_empty() {
                return fail(as_json, "usage", ACCOUNTS_USAGE);
            }
            let n = match positional[3].trim().parse::<usize>() {
                Ok(n) if n >= 1 => n,
                _ => return fail(as_json, "usage", "우선순위 <n>은 1 이상의 정수여야 합니다"),
            };
            match AccountsRegistry::set_priority_at(&path, selector, n) {
                Ok(reg) => {
                    let changed = reg.accounts.get(n - 1).map(GeminiWebAccount::public_view);
                    let views = reg.public_views();
                    if as_json {
                        println!("{}", json!({ "ok": true, "account": changed, "accounts": views }));
                    } else {
                        if let Some(acc) = &changed {
                            println!(
                                "계정 {}({})의 우선순위를 {}번으로 변경했습니다",
                                acc.profile_name, acc.profile_id, acc.priority
                            );
                        }
                        print_accounts_table(&views);
                    }
                    0
                }
                Err(e) => fail(as_json, e.kind(), &redact_accounts_path(&e.to_string(), &path)),
            }
        }
        other => fail(
            as_json,
            "usage",
            &format!("알 수 없는 accounts 명령입니다: {other}\n{ACCOUNTS_USAGE}"),
        ),
    }
}

fn parse_relay_opt_flag(args: &[String], flag: &str, max_chars: usize) -> Result<Option<String>, String> {
    let raw = flag_value_before_sep(args, flag);
    if raw.is_none() && has_flag_before_double_dash(args, flag) {
        return Err(format!("{flag} 옵션의 값이 필요합니다"));
    }
    match raw {
        None => Ok(None),
        Some(v) => {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                return Err(format!("{flag} 값은 비어 있을 수 없습니다"));
            }
            if trimmed.chars().count() > max_chars || trimmed.chars().any(char::is_control) {
                return Err(format!("{flag} 값 형식이 올바르지 않습니다"));
            }
            Ok(Some(trimmed.to_string()))
        }
    }
}

struct RelayOptions {
    account: Option<String>,
    model: Option<String>,
    effort: Option<String>,
}

fn parse_relay_options(args: &[String]) -> Result<RelayOptions, String> {
    let account = parse_relay_opt_flag(args, "--account", 160)?;
    let model = parse_relay_opt_flag(args, "--model", 200)?;
    let effort = match parse_relay_opt_flag(args, "--effort", 64)? {
        None => None,
        Some(raw) => Some(
            Effort::parse(&raw)
                .map_err(|e| e.to_string())?
                .as_str()
                .to_string(),
        ),
    };
    Ok(RelayOptions {
        account,
        model,
        effort,
    })
}

fn format_relay_state_options(state: &RelaySessionState) -> String {
    let account = state
        .account
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("자동");
    let model = state
        .model
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("웹 기본");
    let effort = state
        .effort
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("auto");
    format!("(계정: {account}, 모델: {model}, 추론 강도: {effort})")
}

fn format_relay_default_summary(state: &RelaySessionState) -> String {
    let toggle = if state.enabled { "켜짐" } else { "꺼짐" };
    format!(
        "항상 중계(기본값): {toggle} {}",
        format_relay_state_options(state)
    )
}

fn cmd_relay_on(conv_key: &str, args: &[String], as_json: bool) -> i32 {
    let opts = match parse_relay_options(args) {
        Ok(v) => v,
        Err(msg) => return fail(as_json, "usage", &msg),
    };
    let state_dir = relay::default_relay_state_dir();
    match relay::set_session_on_with(
        &state_dir,
        conv_key,
        opts.account,
        opts.model,
        opts.effort,
        now_ms(),
    ) {
        Ok((safe_key, state)) => {
            if as_json {
                println!("{}", json!({ "ok": true, "conversation_key": safe_key, "state": state }));
            } else {
                println!(
                    "대화({safe_key})의 Gemini 웹 중계 모드를 켰습니다 {}",
                    format_relay_state_options(&state)
                );
            }
            0
        }
        Err(e) => fail(as_json, "error", &e.to_string()),
    }
}

fn cmd_relay_off(conv_key: &str, as_json: bool) -> i32 {
    let state_dir = relay::default_relay_state_dir();
    match relay::set_session_off_with(&state_dir, conv_key, now_ms()) {
        Ok((safe_key, state)) => {
            if as_json {
                println!("{}", json!({ "ok": true, "conversation_key": safe_key, "state": state }));
            } else {
                println!(
                    "대화({safe_key})의 Gemini 웹 중계 모드를 껐습니다 — 다음 턴부터 Antigravity가 직접 답변합니다"
                );
            }
            0
        }
        Err(e) => fail(as_json, "error", &e.to_string()),
    }
}

fn cmd_relay_new(conv_key: &str, as_json: bool) -> i32 {
    let config_dir = teamproxy_platform::default_config_dir();
    match relay::clear_session_thread(&config_dir, conv_key, now_ms()) {
        Ok((safe_key, cleared, state)) => {
            if as_json {
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "conversation_key": safe_key,
                        "cleared": cleared,
                        "state": state,
                    })
                );
            } else {
                let opts = format_relay_state_options(&state);
                if cleared {
                    println!(
                        "대화({safe_key})의 Gemini 웹 대화 연결을 초기화했습니다 — 다음 턴부터 새 Gemini 대화로 시작합니다 {opts}"
                    );
                } else {
                    println!(
                        "대화({safe_key})에 이어 쓸 Gemini 웹 대화가 없습니다 — 다음 턴부터 새 Gemini 대화로 시작합니다 {opts}"
                    );
                }
            }
            0
        }
        Err(e) => fail(as_json, "error", &e.to_string()),
    }
}

fn cmd_relay_effort(conv_key: &str, raw_effort: &str, as_json: bool) -> i32 {
    let parsed = match Effort::parse_strict(raw_effort) {
        Ok(effort) => effort,
        Err(e) => return fail(as_json, "usage", &e.to_string()),
    };
    let config_dir = teamproxy_platform::default_config_dir();
    match relay::update_session_effort(&config_dir, conv_key, raw_effort, now_ms()) {
        Ok((safe_key, state)) => {
            if as_json {
                println!("{}", json!({ "ok": true, "conversation_key": safe_key, "state": state }));
            } else {
                let effort = state.effort.as_deref().unwrap_or_else(|| parsed.as_str());
                let off_note = if state.enabled {
                    ""
                } else {
                    " (중계는 꺼져 있음 — /gemini-web으로 켜기)"
                };
                println!(
                    "대화({safe_key})의 Gemini 웹 중계 추론 강도를 {effort}로 바꿨습니다 {}{off_note}",
                    format_relay_state_options(&state)
                );
            }
            0
        }
        Err(e) => fail(as_json, "error", &e.to_string()),
    }
}

fn cmd_relay_default_on(args: &[String], as_json: bool) -> i32 {
    let opts = match parse_relay_options(args) {
        Ok(v) => v,
        Err(msg) => return fail(as_json, "usage", &msg),
    };
    let config_dir = teamproxy_platform::default_config_dir();
    let state = match relay::set_default_on_with(
        &config_dir,
        opts.account,
        opts.model,
        opts.effort,
        now_ms(),
    ) {
        Ok(s) => s,
        Err(e) => return fail(as_json, "error", &e.to_string()),
    };
    let plugin_st = relay::status();
    let needs_relay_install = !(plugin_st.installed && plugin_st.enabled);
    let install_notice = match &plugin_st.status_error {
        Some(e) => format!("중계 플러그인의 설치 상태를 확인하지 못했습니다 — {e}"),
        None => RELAY_INSTALL_NOTICE.to_string(),
    };
    if as_json {
        let mut v = json!({
            "ok": true,
            "scope": "default",
            "state": state,
            "relay": plugin_st,
            "needs_relay_install": needs_relay_install,
        });
        if needs_relay_install {
            v["notice"] = json!(install_notice);
        }
        println!("{v}");
    } else {
        println!(
            "항상 중계(기본값)를 켰습니다 {}",
            format_relay_state_options(&state)
        );
        if needs_relay_install {
            println!("안내: {install_notice}");
        }
    }
    0
}

fn cmd_relay_default_off(as_json: bool) -> i32 {
    let config_dir = teamproxy_platform::default_config_dir();
    match relay::set_default_enabled_with(&config_dir, Some(false), now_ms()) {
        Ok(state) => {
            if as_json {
                println!("{}", json!({ "ok": true, "scope": "default", "state": state }));
            } else {
                println!(
                    "항상 중계(기본값)를 껐습니다 — 이제 /gemini-web으로 켠 대화만 중계됩니다"
                );
            }
            0
        }
        Err(e) => fail(as_json, "error", &e.to_string()),
    }
}

fn cmd_relay_default_status(as_json: bool) -> i32 {
    let config_dir = teamproxy_platform::default_config_dir();
    let state = match relay::read_default_state(&config_dir) {
        Ok(opt) => opt.unwrap_or_default(),
        Err(e) => return fail(as_json, "error", &e.to_string()),
    };
    if as_json {
        println!("{}", json!({ "ok": true, "scope": "default", "state": state }));
    } else {
        println!("{}", format_relay_default_summary(&state));
    }
    0
}

fn cmd_relay_default(positional: &[String], args: &[String], as_json: bool) -> i32 {
    let Some(sub) = positional.get(2).map(String::as_str) else {
        return fail(as_json, "usage", RELAY_DEFAULT_USAGE);
    };
    match sub {
        "on" => {
            if positional.len() != 3 {
                return fail(as_json, "usage", RELAY_DEFAULT_USAGE);
            }
            cmd_relay_default_on(args, as_json)
        }
        "off" => {
            if positional.len() != 3 {
                return fail(as_json, "usage", RELAY_DEFAULT_USAGE);
            }
            cmd_relay_default_off(as_json)
        }
        "status" => {
            if positional.len() != 3 {
                return fail(as_json, "usage", RELAY_DEFAULT_USAGE);
            }
            cmd_relay_default_status(as_json)
        }
        other => fail(
            as_json,
            "usage",
            &format!("알 수 없는 relay default 명령입니다: {other}\n{RELAY_DEFAULT_USAGE}"),
        ),
    }
}

/// `gemini-mcp relay install|uninstall|status|default|on|off|effort|new [--json]`
fn cmd_relay(args: &[String], as_json: bool) -> i32 {
    let positional = positional_args(args, RELAY_VALUE_FLAGS);
    let Some(action) = positional.get(1).map(String::as_str) else {
        return fail(as_json, "usage", RELAY_USAGE);
    };
    match action {
        "install" => {
            if positional.len() != 2 {
                return fail(as_json, "usage", RELAY_USAGE);
            }
            let exe = match this_exe() {
                Ok(exe) => exe,
                Err(e) => return fail(as_json, "error", &format!("실행 파일 경로를 알 수 없습니다: {e}")),
            };
            let mcp_reg = registration::status(&registration::config_path(), &exe);
            let needs_mcp_install = !mcp_reg.as_ref().is_ok_and(Registration::is_active);
            match relay::install(&exe) {
                Ok(st) => {
                    let notice = "전역 teamproxy-gemini MCP가 아직 활성화되어 있지 않습니다 — `teamagy gemini-mcp install`도 함께 실행하세요";
                    let missing_english_titles = AccountsRegistry::read(&accounts::accounts_path())
                        .ok()
                        .flatten()
                        .is_some_and(|reg| {
                            relay::has_models_missing_english_title(&reg.enabled_models_union())
                        });
                    let english_notice = "일부 모델의 영어 이름이 없어 등급 이름으로 바로가기가 생성되었습니다 — `teamagy gemini-mcp accounts scan`으로 영어 이름 바로가기로 갱신할 수 있습니다";
                    if as_json {
                        let mut v = json!({
                            "ok": true,
                            "relay": st,
                            "mcp_registration": registration_result_json(&mcp_reg),
                            "needs_mcp_install": needs_mcp_install,
                            "needs_rescan_for_english_names": missing_english_titles,
                        });
                        if needs_mcp_install {
                            v["notice"] = json!(notice);
                        }
                        if missing_english_titles {
                            v["english_names_notice"] = json!(english_notice);
                        }
                        println!("{v}");
                    } else {
                        println!("Antigravity 중계 플러그인({})을 설치·활성화했습니다", st.plugin_name);
                        println!("중계 상태: {}", st.detail);
                        if !st.model_commands.is_empty() {
                            println!("모델 바로가기: {}", st.model_commands.join(", "));
                        }
                        if missing_english_titles {
                            println!("안내: {english_notice}");
                        }
                        if needs_mcp_install {
                            println!("안내: {notice}");
                        }
                    }
                    0
                }
                Err(e) => fail(as_json, "error", &e.to_string()),
            }
        }
        "uninstall" => {
            if positional.len() != 2 {
                return fail(as_json, "usage", RELAY_USAGE);
            }
            match relay::uninstall() {
                Ok(st) => {
                    if as_json {
                        println!("{}", json!({ "ok": true, "relay": st }));
                    } else {
                        println!("Antigravity 중계 플러그인({})을 제거했습니다", st.plugin_name);
                        println!("중계 상태: {}", st.detail);
                    }
                    0
                }
                Err(e) => fail(as_json, "error", &e.to_string()),
            }
        }
        "status" => {
            if positional.len() != 2 {
                return fail(as_json, "usage", RELAY_USAGE);
            }
            let st = relay::status();
            let config_dir = teamproxy_platform::default_config_dir();
            let (def_state, default_error) = match relay::read_default_state(&config_dir) {
                Ok(opt) => (opt.unwrap_or_default(), None),
                Err(e) => (RelaySessionState::default(), Some(e.to_string())),
            };
            let reg_path = registration::config_path();
            let mcp_reg = this_exe().and_then(|exe| registration::status(&reg_path, &exe));
            let needs_mcp_install = !mcp_reg.as_ref().is_ok_and(Registration::is_active);
            let needs_plugin_refresh =
                st.installed && relay::staged_plugin_needs_refresh(&config_dir);
            if as_json {
                let mut v = json!({
                    "ok": true,
                    "relay": st,
                    "default": def_state,
                    "mcp_registration": registration_result_json(&mcp_reg),
                    "needs_mcp_install": needs_mcp_install,
                    "needs_plugin_refresh": needs_plugin_refresh,
                });
                if let Some(err) = &default_error {
                    v["default_error"] = json!(err);
                }
                println!("{v}");
            } else {
                println!("Gemini 웹 중계 플러그인({})", st.plugin_name);
                println!("상태: {}", st.detail);
                if st.installed {
                    println!(
                        "기본 명령: /{}, /{}, /{}, /{}",
                        relay::BASE_SKILL_ON,
                        relay::BASE_SKILL_NEW,
                        relay::BASE_SKILL_EFFORT,
                        relay::BASE_SKILL_OFF
                    );
                }
                if !st.model_commands.is_empty() {
                    println!("모델 바로가기: {}", st.model_commands.join(", "));
                } else if st.installed {
                    println!("모델 바로가기: 없음 (계정 스캔 후 자동 생성)");
                }
                if let Some(err) = &default_error {
                    println!("항상 중계(기본값): 오류 — {err}");
                } else {
                    println!("{}", format_relay_default_summary(&def_state));
                }
                println!(
                    "Antigravity CLI(agy): {}",
                    if st.agy_available { "설치됨" } else { "없음" }
                );
                let mcp_label = match &mcp_reg {
                    Ok(reg) => reg.label_ko(),
                    Err(e) => e.to_string(),
                };
                println!("전역 MCP({SERVER_NAME}): {mcp_label}");
                if needs_plugin_refresh {
                    println!(
                        "안내: 설치된 중계 플러그인이 이전 판입니다 — `teamagy gemini-mcp accounts scan` 또는 `teamagy gemini-mcp relay install`로 새 명령(/{})과 대화 이어 쓰기 안내를 반영하세요",
                        relay::BASE_SKILL_NEW
                    );
                }
                if needs_mcp_install {
                    println!("안내: `teamagy gemini-mcp install`로 전역 MCP를 함께 등록해야 중계가 동작합니다");
                }
            }
            0
        }
        "default" => cmd_relay_default(&positional, args, as_json),
        "on" => {
            if positional.len() != 3 || positional[2].trim().is_empty() {
                return fail(as_json, "usage", RELAY_USAGE);
            }
            cmd_relay_on(positional[2].trim(), args, as_json)
        }
        "off" => {
            if positional.len() != 3 || positional[2].trim().is_empty() {
                return fail(as_json, "usage", RELAY_USAGE);
            }
            cmd_relay_off(positional[2].trim(), as_json)
        }
        "new" => {
            if positional.len() != 3 || positional[2].trim().is_empty() {
                return fail(as_json, "usage", RELAY_USAGE);
            }
            cmd_relay_new(positional[2].trim(), as_json)
        }
        "effort" => {
            let conv_key = positional.get(2).map(String::as_str).unwrap_or("").trim();
            if conv_key.is_empty() {
                return fail(as_json, "usage", RELAY_USAGE);
            }
            let raw_effort = match positional.len() {
                4 => positional[3].trim().to_string(),
                5 => {
                    let first = positional[3].trim();
                    let second = positional[4].trim();
                    if first.is_empty() || second.is_empty() {
                        return fail(as_json, "usage", RELAY_USAGE);
                    }
                    format!("{first} {second}")
                }
                _ => return fail(as_json, "usage", RELAY_USAGE),
            };
            if raw_effort.is_empty() {
                return fail(as_json, "usage", RELAY_USAGE);
            }
            cmd_relay_effort(conv_key, &raw_effort, as_json)
        }
        other => fail(
            as_json,
            "usage",
            &format!("알 수 없는 relay 명령입니다: {other}\n{RELAY_USAGE}"),
        ),
    }
}

/// `gemini-mcp relay-hook`: Antigravity `PreInvocation` hook entry point (always fails open with
/// single-line JSON on stdout and exit code 0). Reads `TEAMPROXY_GEMINI_RELAY` once here and
/// passes it to core so tests never depend on process environment state.
fn cmd_relay_hook() -> i32 {
    let relay_env = std::env::var_os(relay::RELAY_ENV);
    let mut buf = Vec::new();
    let _ = std::io::stdin()
        .take(RELAY_HOOK_MAX_STDIN)
        .read_to_end(&mut buf);
    let raw = String::from_utf8_lossy(&buf);
    let out = relay::handle_pre_invocation(
        &relay::default_relay_state_dir(),
        &raw,
        relay_env.as_deref(),
    );
    println!("{out}");
    0
}

/// `gemini-mcp install|status|uninstall|accounts|relay|relay-hook|serve` (Agy pool only).
pub async fn cmd_gemini_mcp(pool: PoolKind, args: &[String]) -> i32 {
    let as_json = has_flag_before_double_dash(args, "--json");
    if pool != PoolKind::Agy {
        return fail(
            as_json,
            "usage",
            "gemini-mcp는 Antigravity(Agy) 풀 명령입니다 — `teamagy gemini-mcp …` 또는 `teamproxy agy gemini-mcp …`로 실행하세요",
        );
    }
    let positional = positional_args(args, RELAY_VALUE_FLAGS);
    let sub = positional.first().map(String::as_str);
    match sub {
        Some("serve") => return cmd_serve().await,
        Some("accounts") => return cmd_accounts(args, as_json).await,
        Some("relay") => return cmd_relay(args, as_json),
        Some("relay-hook") => return cmd_relay_hook(),
        _ => {}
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
                Change::Written => format!("Antigravity MCP에서 {SERVER_NAME}를 해제했습니다 — 이미 떠 있는 서버도 진행 중인 EGO 실행 하나를 끝으로 Gemini 웹에 보내지 않습니다"),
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

/// `gemini-mcp serve`: the stdio MCP server, until stdin closes or a signal ends it.
async fn cmd_serve() -> i32 {
    let exe = this_exe().ok().or_else(|| std::env::current_exe().ok()).unwrap_or_default();
    let gate = Gate::new(registration::config_path(), exe);
    let service = Arc::new(GeminiService::new(Arc::new(LiveWeb), gate, Limits::default()));
    let stop = stop_signal();
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    serve_until(stdin, tokio::io::stdout(), service, stop).await;
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use teamproxy_core::gemini_mcp::{
        AccountHealth, AccountMode, AccountRef, AccountUsage, UsagePct, UsageWindow,
    };

    const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    /// A signal is caught before the work it must stop first runs: one sent before `stop_signal` is
    /// first polled is not lost, and one the work sends in its very first step ends the wait.
    #[tokio::test]
    async fn a_signal_is_caught_before_the_work_starts() {
        let pid = std::process::id().to_string();
        let interrupt = || {
            let sent = std::process::Command::new("kill").args(["-INT", &pid]).status();
            sent.is_ok_and(|s| s.success())
        };
        let stop = stop_signal();
        if !interrupt() {
            return; // No signals on this OS.
        }
        teamproxy_testkit::within("a signal sent before the first poll", stop).await;

        let work = async {
            assert!(interrupt());
            std::future::pending::<()>().await
        };
        assert_eq!(teamproxy_testkit::within("a signal sent by the work", until_stopped(work)).await, None);
    }

    fn sample_ref() -> AccountRef {
        AccountRef {
            n: 1,
            profile_id: "Profile A".to_string(),
            profile_name: "알파".to_string(),
            masked_email: "al…@example.com".to_string(),
            mode: AccountMode::Agent,
            usage: None,
        }
    }

    fn sample_web_account(
        priority: usize,
        profile_id: &str,
        profile_name: &str,
        masked_email: &str,
        email_sha256: &str,
    ) -> GeminiWebAccount {
        GeminiWebAccount {
            profile_id: profile_id.to_string(),
            profile_name: profile_name.to_string(),
            is_default_profile: priority == 1,
            masked_email: masked_email.to_string(),
            email_sha256: email_sha256.to_string(),
            mode: AccountMode::Agent,
            enabled: true,
            priority,
            status: AccountHealth::Ready,
            status_reason: String::new(),
            last_checked_ms: 1_766_000_000_000,
            models: Vec::new(),
            usage: None,
        }
    }

    fn sample_measured_usage(now: i64, five_hour_bps: u32) -> AccountUsage {
        AccountUsage {
            five_hour: Some(UsageWindow {
                percent_used: UsagePct::from_bps(five_hour_bps),
                remaining_credits: Some(850),
                reset_at_ms: Some(now + 3_600_000),
            }),
            fetched_at_ms: now,
            ..AccountUsage::default()
        }
    }

    #[test]
    fn format_usage_outcome_detail_covers_ok_and_error_cases() {
        let now = 1_766_000_000_000i64;
        let measured = AccountUsage {
            five_hour: Some(UsageWindow {
                percent_used: UsagePct::from_bps(1_500),
                remaining_credits: Some(850),
                reset_at_ms: Some(now + 3_600_000),
            }),
            fetched_at_ms: now,
            ..AccountUsage::default()
        };

        let ok_item = AccountUsageOutcome {
            account: sample_ref(),
            ok: true,
            usage: Some(measured.clone()),
            error: None,
        };
        let ok_text = format_usage_outcome_detail(&ok_item, now);
        assert!(ok_text.contains("5시간 15%"), "{ok_text}");

        let ok_missing = AccountUsageOutcome {
            account: sample_ref(),
            ok: true,
            usage: None,
            error: None,
        };
        assert_eq!(format_usage_outcome_detail(&ok_missing, now), "사용량 미확인");

        let mut failed_with_prev = measured;
        failed_with_prev.last_error = Some("사용량을 읽지 못함(로그인 필요)".to_string());
        let fail_prev_item = AccountUsageOutcome {
            account: sample_ref(),
            ok: false,
            usage: Some(failed_with_prev),
            error: Some("사용량을 읽지 못함(로그인 필요)".to_string()),
        };
        let fail_prev_text = format_usage_outcome_detail(&fail_prev_item, now);
        assert!(
            fail_prev_text.contains("5시간 15%")
                && fail_prev_text.contains("오류: 사용량을 읽지 못함(로그인 필요)"),
            "{fail_prev_text}"
        );
        assert_eq!(
            fail_prev_text.matches("오류:").count(),
            1,
            "must not duplicate error suffix: {fail_prev_text}"
        );

        let fail_only_item = AccountUsageOutcome {
            account: sample_ref(),
            ok: false,
            usage: Some(AccountUsage {
                last_error: Some("사용량을 읽지 못함(요청 시간 초과)".to_string()),
                ..AccountUsage::default()
            }),
            error: Some("사용량을 읽지 못함(요청 시간 초과)".to_string()),
        };
        assert_eq!(
            format_usage_outcome_detail(&fail_only_item, now),
            "실패: 사용량을 읽지 못함(요청 시간 초과)"
        );
    }

    #[test]
    fn accounts_usage_all_succeeded_contract() {
        let now = 1_766_000_000_000i64;
        let path = PathBuf::from("secret-home")
            .join(".config")
            .join("teamproxy")
            .join("gemini-web-accounts.json");

        let mut acc1 = sample_web_account(1, "Profile A", "알파", "al…@example.com", HASH_A);
        acc1.usage = Some(sample_measured_usage(now, 1_500));
        let mut acc2 = sample_web_account(2, "Profile B", "베타", "bo…@example.com", HASH_B);
        acc2.mode = AccountMode::Chat;
        acc2.usage = Some(sample_measured_usage(now, 4_000));

        let res = UsageRefreshResult {
            registry: AccountsRegistry {
                accounts: vec![acc1.clone(), acc2.clone()],
                ..AccountsRegistry::default()
            },
            total: 2,
            updated: 2,
            failed: 0,
            results: vec![
                AccountUsageOutcome {
                    account: acc1.account_ref(),
                    ok: true,
                    usage: acc1.usage.clone(),
                    error: None,
                },
                AccountUsageOutcome {
                    account: acc2.account_ref(),
                    ok: true,
                    usage: acc2.usage.clone(),
                    error: None,
                },
            ],
        };

        let (json_out, to_stderr, code) =
            render_accounts_usage_result(Ok(res.clone()), true, &path);
        assert!(!to_stderr);
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&json_out).expect("valid JSON");
        assert_eq!(v["ok"], true);
        assert_eq!(v["total"], 2);
        assert_eq!(v["updated"], 2);
        assert_eq!(v["failed"], 0);
        assert_eq!(v["accounts"].as_array().unwrap().len(), 2);
        assert_eq!(v["results"].as_array().unwrap().len(), 2);
        assert_eq!(v["results"][0]["ok"], true);
        assert_eq!(v["results"][1]["ok"], true);
        for secret in ["alice@example.com", "bob@example.com", HASH_A, HASH_B, "email_sha256"] {
            assert!(!json_out.contains(secret), "secret {secret} leaked in JSON: {json_out}");
        }

        let (text_out, text_code) = render_accounts_usage_outcome_at(&res, false, now);
        assert_eq!(text_code, 0);
        assert!(text_out.contains("사용량 조회 완료: 전체 2개 (갱신 2, 실패 0)"), "{text_out}");
        assert!(text_out.contains("#1 알파 (Profile A) | al…@example.com"), "{text_out}");
        assert!(text_out.contains("#2 베타 (Profile B) | bo…@example.com"), "{text_out}");
        for secret in ["alice@example.com", "bob@example.com", HASH_A, HASH_B] {
            assert!(!text_out.contains(secret), "secret {secret} leaked in text: {text_out}");
        }

        // Empty result (total == 0) is also ok and exits 0.
        let empty = UsageRefreshResult {
            registry: AccountsRegistry::default(),
            total: 0,
            updated: 0,
            failed: 0,
            results: Vec::new(),
        };
        let (empty_json, empty_stderr, empty_code) =
            render_accounts_usage_result(Ok(empty), true, &path);
        assert!(!empty_stderr);
        assert_eq!(empty_code, 0);
        let ev: Value = serde_json::from_str(&empty_json).unwrap();
        assert_eq!(ev["ok"], true);
        assert_eq!(ev["total"], 0);
    }

    #[test]
    fn accounts_usage_partial_failure_contract() {
        let now = 1_766_000_000_000i64;
        let path = PathBuf::from("secret-home")
            .join(".config")
            .join("teamproxy")
            .join("gemini-web-accounts.json");

        let mut acc1 = sample_web_account(1, "Profile A", "알파", "al…@example.com", HASH_A);
        acc1.usage = Some(sample_measured_usage(now, 2_500));
        let mut acc2 = sample_web_account(2, "Profile B", "베타", "bo…@example.com", HASH_B);
        acc2.usage = Some(AccountUsage {
            last_error: Some("사용량을 읽지 못함(로그인 필요)".to_string()),
            ..AccountUsage::default()
        });

        let res = UsageRefreshResult {
            registry: AccountsRegistry {
                accounts: vec![acc1.clone(), acc2.clone()],
                ..AccountsRegistry::default()
            },
            total: 2,
            updated: 1,
            failed: 1,
            results: vec![
                AccountUsageOutcome {
                    account: acc1.account_ref(),
                    ok: true,
                    usage: acc1.usage.clone(),
                    error: None,
                },
                AccountUsageOutcome {
                    account: acc2.account_ref(),
                    ok: false,
                    usage: acc2.usage.clone(),
                    error: Some("사용량을 읽지 못함(로그인 필요)".to_string()),
                },
            ],
        };

        let (json_out, to_stderr, code) =
            render_accounts_usage_result(Ok(res.clone()), true, &path);
        assert!(!to_stderr);
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&json_out).expect("valid JSON");
        assert_eq!(v["ok"], true);
        assert_eq!(v["total"], 2);
        assert_eq!(v["updated"], 1);
        assert_eq!(v["failed"], 1);
        assert_eq!(v["results"].as_array().unwrap().len(), 2);
        assert_eq!(v["results"][0]["ok"], true);
        assert!(v["results"][0].get("error").is_none());
        assert_eq!(v["results"][1]["ok"], false);
        assert_eq!(v["results"][1]["error"], "사용량을 읽지 못함(로그인 필요)");

        let (text_out, text_code) = render_accounts_usage_outcome_at(&res, false, now);
        assert_eq!(text_code, 0);
        assert!(text_out.contains("사용량 조회 완료: 전체 2개 (갱신 1, 실패 1)"), "{text_out}");
        assert!(text_out.contains("실패: 사용량을 읽지 못함(로그인 필요)"), "{text_out}");
    }

    #[test]
    fn accounts_usage_all_failed_contract() {
        let now = 1_766_000_000_000i64;
        let path = PathBuf::from("secret-home")
            .join(".config")
            .join("teamproxy")
            .join("gemini-web-accounts.json");

        let acc1 = sample_web_account(1, "Profile A", "알파", "al…@example.com", HASH_A);
        let acc2 = sample_web_account(2, "Profile B", "베타", "bo…@example.com", HASH_B);

        let res = UsageRefreshResult {
            registry: AccountsRegistry {
                accounts: vec![acc1.clone(), acc2.clone()],
                ..AccountsRegistry::default()
            },
            total: 2,
            updated: 0,
            failed: 2,
            results: vec![
                AccountUsageOutcome {
                    account: acc1.account_ref(),
                    ok: false,
                    usage: None,
                    error: Some("사용량을 읽지 못함(요청 시간 초과)".to_string()),
                },
                AccountUsageOutcome {
                    account: acc2.account_ref(),
                    ok: false,
                    usage: None,
                    error: Some("사용량을 읽지 못함(로그인 필요)".to_string()),
                },
            ],
        };

        let (json_out, to_stderr, code) =
            render_accounts_usage_result(Ok(res.clone()), true, &path);
        assert!(!to_stderr);
        assert_eq!(code, 1);
        let v: Value = serde_json::from_str(&json_out).expect("valid JSON");
        assert_eq!(v["ok"], false);
        assert_eq!(v["error"], "usage_refresh_failed");
        let msg = v["message"].as_str().expect("top-level summary message on all_failed");
        assert!(msg.contains("전체 2개") && msg.contains("실패 2"), "{msg}");
        assert_eq!(v["total"], 2);
        assert_eq!(v["updated"], 0);
        assert_eq!(v["failed"], 2);
        assert_eq!(v["accounts"].as_array().unwrap().len(), 2);
        assert_eq!(v["results"].as_array().unwrap().len(), 2);
        assert_eq!(v["results"][0]["ok"], false);
        assert_eq!(v["results"][1]["ok"], false);

        let (text_out, text_code) = render_accounts_usage_outcome_at(&res, false, now);
        assert_eq!(text_code, 1);
        assert!(text_out.contains("사용량 조회 완료: 전체 2개 (갱신 0, 실패 2)"), "{text_out}");
    }

    #[test]
    fn accounts_usage_error_contract_redacts_path_and_exits_one() {
        let path = PathBuf::from("secret-home")
            .join(".config")
            .join("teamproxy")
            .join("gemini-web-accounts.json");
        let raw_err = format!("레지스트리 읽기 실패: {}", path.display());

        let (json_out, to_stderr, code) = render_accounts_usage_result(
            Err(GeminiError::NeedsUser(raw_err.clone())),
            true,
            &path,
        );
        assert!(!to_stderr);
        assert_eq!(code, 1);
        let v: Value = serde_json::from_str(&json_out).expect("valid JSON error");
        assert_eq!(v["ok"], false);
        assert_eq!(v["error"], "needs_user");
        let msg = v["message"].as_str().unwrap();
        assert!(!msg.contains("secret-home"), "path leaked in JSON message: {msg}");
        assert!(msg.contains("gemini-web-accounts.json"), "{msg}");

        let (text_out, text_stderr, text_code) =
            render_accounts_usage_result(Err(GeminiError::NeedsUser(raw_err)), false, &path);
        assert!(text_stderr);
        assert_eq!(text_code, 1);
        assert!(!text_out.contains("secret-home"), "path leaked in stderr: {text_out}");
        assert!(text_out.contains("gemini-web-accounts.json"), "{text_out}");

        let (ego_out, ego_stderr, ego_code) =
            render_accounts_usage_result(Err(GeminiError::EgoUnavailable), true, &path);
        assert!(!ego_stderr);
        assert_eq!(ego_code, 1);
        let ev: Value = serde_json::from_str(&ego_out).expect("valid JSON error");
        assert_eq!(ev["ok"], false);
        assert_eq!(ev["error"], "ego_unavailable");
    }
}
