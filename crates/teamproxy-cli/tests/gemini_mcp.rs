//! `gemini-mcp`: the Gemini web stdio MCP server (JSON-RPC rules, tools, job map, the
//! registration ON/OFF gate) with a fake web backend, and the `teamagy gemini-mcp …` commands
//! on the real binary. Offline: no EGO, no network, no TeamProxy server; every config path is a
//! temp path.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Semaphore;

use teamproxy_cli::gemini_mcp::{
    handle_line, parse_tool_request, serve, tool_definitions, AskRequest, BoxFuture, Gate,
    GeminiService, Limits, ModelsReply, SendCheck, ToolRequest, WebBackend, WebFailure, WebReply,
    GATE_CLOSED, PROTOCOL_VERSIONS, TOOL_NAMES,
};
use teamproxy_core::gemini_mcp::accounts::{
    self, hash_email, mask_email, AccountHealth, AccountMode, AccountModelSummary,
    AccountPublicView, AccountRef, AccountsRegistry, GeminiWebAccount,
};
use teamproxy_core::gemini_mcp::registration::{self, SERVE_ARGS, SERVER_NAME};
use teamproxy_core::gemini_mcp::relay::{
    self, RelaySessionState, RelayThreadState, BASE_SKILL_NEW, RELAY_AGENT_NAME,
};
use teamproxy_core::gemini_mcp::{
    AccountUsage, BudgetWarningLevel, DisabledModeInfo, GeminiError, QuotaScope, SendLatch, ThreadKind,
    UsagePct, UsageWindow, MAX_IMAGES,
};
use teamproxy_testkit::{wait_child, wait_until, wait_until_blocking, within};

// ── Fake web ─────────────────────────────────────────────────────────────

#[derive(Default)]
struct Calls {
    asks: AtomicUsize,
    models: AtomicUsize,
    /// Requests that passed the send check and went out (what the web saw).
    sends: AtomicUsize,
    /// `ask` / `list_models` futures dropped before they finished (cancelled).
    dropped: AtomicUsize,
    model_accounts: Mutex<Vec<Option<String>>>,
    ask_accounts: Mutex<Vec<Option<String>>>,
    ask_requests: Mutex<Vec<AskRequest>>,
}

/// The fake's one "send": the registration check right before it, exactly where the live web
/// checks it (after any wait), the question's latch, then the count.
fn send(calls: &Calls, check: &SendCheck, latch: Option<&SendLatch>) -> Result<(), WebFailure> {
    check().map_err(|m| WebFailure::new("disabled", m))?;
    if latch.is_some_and(|l| !l.launch()) {
        return Err(WebFailure::new("disabled", "멈춘 작업"));
    }
    calls.sends.fetch_add(1, Ordering::SeqCst);
    Ok(())
}

/// Counts a drop unless disarmed (the future finished on its own).
struct DropProbe {
    calls: Arc<Calls>,
    armed: bool,
}

impl Drop for DropProbe {
    fn drop(&mut self) {
        if self.armed {
            self.calls.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }
}

fn fake_account_for(selector: Option<&str>) -> (AccountMode, Option<AccountRef>) {
    match selector {
        Some("Profile B") | Some("2") => (
            AccountMode::Chat,
            Some(AccountRef {
                n: 2,
                profile_id: "Profile B".to_string(),
                profile_name: "베타".to_string(),
                masked_email: "be…@example.com".to_string(),
                mode: AccountMode::Chat,
                usage: None,
            }),
        ),
        Some("Profile A") | Some("1") => (
            AccountMode::Agent,
            Some(AccountRef {
                n: 1,
                profile_id: "Profile A".to_string(),
                profile_name: "알파".to_string(),
                masked_email: "al…@example.com".to_string(),
                mode: AccountMode::Agent,
                usage: None,
            }),
        ),
        _ => (AccountMode::Agent, None),
    }
}

fn attach_usage(
    mut acc_ref: Option<AccountRef>,
    usages: &HashMap<String, AccountUsage>,
) -> Option<AccountRef> {
    if let Some(acc) = acc_ref.as_mut() {
        acc.usage = usages.get(&acc.profile_id).cloned();
    }
    acc_ref
}

/// Prompt `hold` waits for a `release` permit (like a turn waiting for the browser), `hold_sent`
/// waits once its question went out (like a turn waiting for the answer), `approve`
/// asks the user, `fail` is rate limited, anything else answers at once. With `hold_models`
/// the model list waits for a permit too.
struct FakeWeb {
    calls: Arc<Calls>,
    release: Arc<Semaphore>,
    installed: bool,
    hold_models: Arc<AtomicBool>,
    has_registry: bool,
    accounts: Vec<AccountPublicView>,
    account_usages: HashMap<String, AccountUsage>,
}

impl FakeWeb {
    fn new() -> Self {
        Self {
            calls: Arc::default(),
            release: Arc::new(Semaphore::new(0)),
            installed: true,
            hold_models: Arc::default(),
            has_registry: false,
            accounts: Vec::new(),
            account_usages: HashMap::new(),
        }
    }
}

impl WebBackend for FakeWeb {
    fn availability(&self) -> Result<(), WebFailure> {
        if self.installed {
            Ok(())
        } else {
            Err(WebFailure::new("ego_unavailable", "EGO 브라우저가 없습니다"))
        }
    }

    fn accounts_status(&self) -> Result<Option<Vec<AccountPublicView>>, String> {
        Ok(self.has_registry.then(|| self.accounts.clone()))
    }

    fn list_models(
        &self,
        check: SendCheck,
        account: Option<String>,
    ) -> BoxFuture<'_, Result<ModelsReply, WebFailure>> {
        self.calls.models.fetch_add(1, Ordering::SeqCst);
        self.calls.model_accounts.lock().unwrap().push(account.clone());
        let calls = self.calls.clone();
        let release = self.release.clone();
        let hold = self.hold_models.load(Ordering::SeqCst);
        let account_usages = self.account_usages.clone();
        Box::pin(async move {
            let mut probe = DropProbe { calls: calls.clone(), armed: true };
            if hold {
                release.acquire().await.unwrap().forget();
            }
            let (mode, acc_ref) = fake_account_for(account.as_deref());
            let acc_ref = attach_usage(acc_ref, &account_usages);
            let models = if mode == AccountMode::Chat {
                vec![json!({"id": "m-chat", "title": "Chat Fast"})]
            } else {
                vec![json!({"id": "m-fast", "title": "Fast"}), json!({"id": "m-pro", "title": "Pro"})]
            };
            let out = send(&calls, &check, None).map(|()| ModelsReply {
                mode,
                account: acc_ref,
                models,
            });
            probe.armed = false;
            out
        })
    }

    fn ask(
        &self,
        check: SendCheck,
        latch: SendLatch,
        req: AskRequest,
    ) -> BoxFuture<'_, Result<WebReply, WebFailure>> {
        self.calls.asks.fetch_add(1, Ordering::SeqCst);
        self.calls
            .ask_accounts
            .lock()
            .unwrap()
            .push(req.account.clone());
        self.calls
            .ask_requests
            .lock()
            .unwrap()
            .push(req.clone());
        let calls = self.calls.clone();
        let release = self.release.clone();
        let account_usages = self.account_usages.clone();
        Box::pin(async move {
            let mut probe = DropProbe { calls: calls.clone(), armed: true };
            if req.prompt == "hold" {
                release.acquire().await.unwrap().forget();
            }
            let (mode, acc_ref) = fake_account_for(req.account.as_deref());
            let acc_ref = attach_usage(acc_ref, &account_usages);
            let sent = send(&calls, &check, Some(&latch));
            if req.prompt == "hold_sent" {
                release.acquire().await.unwrap().forget();
            }
            let out = sent.and_then(|()| match req.prompt.as_str() {
                "hold" => Ok(WebReply {
                    mode,
                    account: acc_ref,
                    answered_by: None,
                    thread: ThreadKind::New,
                    thread_reason: None,
                    text: "released".to_string(),
                }),
                "approve" => Err(
                    WebFailure::new("action_required", "Gemini 웹이 사용자 확인을 기다립니다")
                        .with_context(Some(mode), acc_ref),
                ),
                "fail" => Err(
                    WebFailure::new("rate_limited", "요청이 너무 많습니다")
                        .with_context(Some(mode), acc_ref),
                ),
                "cut_off" => Err(WebFailure::new("needs_user", "Gemini 요청이 막혔습니다")
                    .maybe_sent(true)
                    .with_context(Some(mode), acc_ref)),
                "quota_query" => {
                    let err = GeminiError::QuotaExhausted {
                        scope: QuotaScope::Query,
                        reset_at_ms: Some(teamproxy_core::config::now_ms() + 90 * 60_000),
                        codes: vec![1037],
                    };
                    Err(WebFailure::new(err.kind(), err.to_string())
                        .with_context(Some(mode), acc_ref))
                }
                "quota_agent" => {
                    let err = GeminiError::QuotaExhausted {
                        scope: QuotaScope::Agent,
                        reset_at_ms: Some(teamproxy_core::config::now_ms() + 120 * 60_000),
                        codes: vec![1173],
                    };
                    Err(WebFailure::new(err.kind(), err.to_string())
                        .with_context(Some(mode), acc_ref))
                }
                "overloaded" => {
                    let err = GeminiError::Overloaded { codes: vec![1088] };
                    Err(WebFailure::new(err.kind(), err.to_string())
                        .with_context(Some(mode), acc_ref))
                }
                "fail_unknown" => Err(WebFailure::new("no_usable_account", "쓸 수 있는 계정이 없습니다")),
                "continue_thread" => Ok(WebReply {
                    mode,
                    account: acc_ref,
                    answered_by: Some("Web Pro".to_string()),
                    thread: ThreadKind::Continued,
                    thread_reason: None,
                    text: format!(
                        "continued:{}",
                        req.conversation_key.as_deref().unwrap_or("none")
                    ),
                }),
                "reset_thread" => Ok(WebReply {
                    mode,
                    account: acc_ref,
                    answered_by: Some("Web Pro".to_string()),
                    thread: ThreadKind::New,
                    thread_reason: Some(
                        "이전 계정을 사용할 수 없어 다른 계정에서 새 Gemini 대화를 시작했습니다"
                            .to_string(),
                    ),
                    text: format!(
                        "reset:{}",
                        req.conversation_key.as_deref().unwrap_or("none")
                    ),
                }),
                _ => Ok(WebReply {
                    mode,
                    account: acc_ref,
                    // The web may answer with another model than the one asked for.
                    answered_by: req.model.as_ref().map(|_| "Web Flash".to_string()),
                    thread: ThreadKind::New,
                    thread_reason: None,
                    text: format!(
                        "echo:{}:{}",
                        req.prompt,
                        req.effort.unwrap_or_else(|| "none".to_string())
                    ),
                }),
            });
            probe.armed = false;
            out
        })
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────

struct Setup {
    _dir: tempfile::TempDir,
    config: PathBuf,
    exe: PathBuf,
    calls: Arc<Calls>,
    release: Arc<Semaphore>,
    hold_models: Arc<AtomicBool>,
    service: Arc<GeminiService>,
}

fn setup_with_accounts(
    registered: bool,
    installed: bool,
    limits: Limits,
    has_registry: bool,
    accounts: Vec<AccountPublicView>,
) -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gemini").join("config").join("mcp_config.json");
    let exe = dir.path().join("bin").join("teamproxy");
    if registered {
        registration::register(&config, &exe).unwrap();
    }
    let mut web = FakeWeb::new();
    web.installed = installed;
    web.has_registry = has_registry;
    web.accounts = accounts;
    let (calls, release, hold_models) = (web.calls.clone(), web.release.clone(), web.hold_models.clone());
    let service = Arc::new(GeminiService::new(Arc::new(web), Gate::new(config.clone(), exe.clone()), limits));
    Setup { _dir: dir, config, exe, calls, release, hold_models, service }
}

fn setup_with(registered: bool, installed: bool, limits: Limits) -> Setup {
    setup_with_accounts(registered, installed, limits, false, Vec::new())
}

fn seed_test_accounts(path: &Path) -> (String, String, AccountsRegistry) {
    let raw_a = "alpha.secret@example.com";
    let raw_b = "beta.secret@example.com";
    let hash_a = hash_email(raw_a);
    let hash_b = hash_email(raw_b);
    let reg = AccountsRegistry {
        version: 1,
        accounts: vec![
            GeminiWebAccount {
                profile_id: "Profile A".to_string(),
                profile_name: "알파".to_string(),
                is_default_profile: true,
                masked_email: mask_email(raw_a),
                email_sha256: hash_a.clone(),
                mode: AccountMode::Agent,
                enabled: true,
                priority: 1,
                status: AccountHealth::Ready,
                status_reason: String::new(),
                last_checked_ms: 1_700_000_000_000,
                models: vec![
                    AccountModelSummary {
                        id: "m-fast".to_string(),
                        title: "Fast".to_string(),
                        english_title: Some("Fast".to_string()),
                        mode_category: Some("MODE_CATEGORY_FAST".to_string()),
                    },
                    AccountModelSummary {
                        id: "m-pro".to_string(),
                        title: "Pro".to_string(),
                        english_title: Some("Pro".to_string()),
                        mode_category: None,
                    },
                ],
                usage: None,
            },
            GeminiWebAccount {
                profile_id: "Profile B".to_string(),
                profile_name: "베타".to_string(),
                is_default_profile: false,
                masked_email: mask_email(raw_b),
                email_sha256: hash_b.clone(),
                mode: AccountMode::Chat,
                enabled: true,
                priority: 2,
                status: AccountHealth::Ready,
                status_reason: String::new(),
                last_checked_ms: 1_700_000_000_000,
                models: vec![AccountModelSummary {
                    id: "m-chat".to_string(),
                    title: "Chat Fast".to_string(),
                    english_title: Some("Chat Fast".to_string()),
                    mode_category: None,
                }],
                usage: None,
            },
        ],
    };
    AccountsRegistry::write(path, &reg).unwrap();
    (hash_a, hash_b, reg)
}

fn assert_no_account_leaks(text: &str, accounts_path: &Path, hashes: &[&str]) {
    let path_str = accounts_path.display().to_string();
    assert!(!text.contains("alpha.secret@example.com"), "raw email leaked: {text}");
    assert!(!text.contains("beta.secret@example.com"), "raw email leaked: {text}");
    assert!(!text.contains("email_sha256"), "email_sha256 key leaked: {text}");
    assert!(!text.contains(&path_str), "accounts path leaked: {text}");
    for h in hashes {
        assert!(!text.contains(h), "email hash leaked: {text}");
    }
}

fn setup() -> Setup {
    setup_with(true, true, Limits::default())
}

async fn rpc(service: &GeminiService, msg: Value) -> Option<Value> {
    handle_line(&msg.to_string(), service).await
}

/// `tools/call name(args)` → the `result` object.
async fn call(service: &GeminiService, name: &str, args: Value) -> Value {
    let reply = rpc(service, json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": name, "arguments": args}}))
        .await
        .expect("a request is answered");
    assert_eq!(reply["id"], 7);
    reply["result"].clone()
}

fn structured(result: &Value) -> &Value {
    assert_eq!(result["isError"], false, "{result}");
    let text: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, result["structuredContent"], "text and structuredContent agree");
    &result["structuredContent"]
}

fn error_text(result: &Value) -> String {
    assert_eq!(result["isError"], true, "{result}");
    result["content"][0]["text"].as_str().unwrap().to_string()
}

// ── JSON-RPC ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn json_rpc_framing_errors_follow_the_spec() {
    let s = setup();
    let svc = &s.service;
    assert_eq!(handle_line("{not json", svc).await.unwrap()["error"]["code"], -32700);
    assert_eq!(handle_line("[]", svc).await.unwrap()["error"]["code"], -32600);
    assert_eq!(handle_line("   ", svc).await, None, "a blank line is skipped");
    assert_eq!(rpc(svc, json!(5)).await.unwrap()["error"]["code"], -32600);
    let wrong_version = rpc(svc, json!({"jsonrpc": "1.0", "id": 1, "method": "ping"})).await.unwrap();
    assert_eq!((wrong_version["error"]["code"].clone(), wrong_version["id"].clone()), (json!(-32600), json!(1)));
    let object_id = rpc(svc, json!({"jsonrpc": "2.0", "id": {"x": 1}, "method": "ping"})).await.unwrap();
    assert_eq!((object_id["error"]["code"].clone(), object_id["id"].clone()), (json!(-32600), Value::Null));
    assert_eq!(rpc(svc, json!({"jsonrpc": "2.0", "id": 2, "method": "nope"})).await.unwrap()["error"]["code"], -32601);
    assert_eq!(rpc(svc, json!({"jsonrpc": "2.0", "id": 3})).await.unwrap()["error"]["code"], -32600);
    // Notifications and responses to requests we never sent get no answer.
    assert_eq!(rpc(svc, json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await, None);
    assert_eq!(rpc(svc, json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 1}})).await, None);
    assert_eq!(rpc(svc, json!({"jsonrpc": "2.0", "id": 4, "result": {}})).await, None);
    assert_eq!(rpc(svc, json!({"jsonrpc": "2.0", "method": "tools/call", "params": {"name": "gemini_models"}})).await, None);
    assert_eq!(s.calls.models.load(Ordering::SeqCst), 0, "a notification never runs a tool");
}

#[tokio::test]
async fn a_request_with_a_null_id_is_invalid_and_never_runs() {
    let s = setup();
    let r = rpc(&s.service, json!({"jsonrpc": "2.0", "id": null, "method": "tools/call", "params": {"name": "gemini_models"}}))
        .await
        .unwrap();
    assert_eq!((r["error"]["code"].clone(), r["id"].clone()), (json!(-32600), Value::Null));
    let ping = rpc(&s.service, json!({"jsonrpc": "2.0", "id": null, "method": "ping"})).await.unwrap();
    assert_eq!(ping["error"]["code"], -32600);
    // A client's error response may carry a null id: still no answer.
    assert_eq!(rpc(&s.service, json!({"jsonrpc": "2.0", "id": null, "error": {"code": 1, "message": "x"}})).await, None);
    assert_eq!(s.calls.models.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_line_that_is_not_utf8_gets_a_parse_error_and_the_server_keeps_going() {
    let s = setup();
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server);
    let served = tokio::spawn(serve(BufReader::new(server_read), server_write, s.service.clone()));
    let (client_read, mut client_write) = tokio::io::split(client);
    let mut replies = BufReader::new(client_read).lines();
    client_write.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"p\xff\xfeing\"}\n").await.unwrap();
    let line = within("parse error answer", replies.next_line()).await.unwrap().unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!((reply["error"]["code"].clone(), reply["id"].clone()), (json!(-32700), Value::Null));
    client_write.write_all(format!("{}\r\n", json!({"jsonrpc": "2.0", "id": 2, "method": "ping"})).as_bytes()).await.unwrap();
    let line = within("ping answer", replies.next_line()).await.unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["id"], 2, "still serving after the bad line");
    client_write.shutdown().await.unwrap();
    within("serve ends", served).await.unwrap();
}

#[tokio::test]
async fn initialize_negotiates_the_version_and_names_the_server() {
    let s = setup();
    for (asked, want) in [
        (json!("2025-03-26"), "2025-03-26"),
        (json!("2024-11-05"), "2024-11-05"),
        (json!("2025-06-18"), "2025-06-18"),
        (json!("1999-01-01"), PROTOCOL_VERSIONS[0]),
        (Value::Null, PROTOCOL_VERSIONS[0]),
    ] {
        let r = rpc(&s.service, json!({"jsonrpc": "2.0", "id": "a", "method": "initialize", "params": {"protocolVersion": asked}}))
            .await
            .unwrap();
        assert_eq!(r["result"]["protocolVersion"], want);
        assert_eq!(r["result"]["serverInfo"]["name"], SERVER_NAME);
        assert!(r["result"]["capabilities"]["tools"].is_object());
        let instructions = r["result"]["instructions"].as_str().unwrap();
        assert!(instructions.contains("gemini_task_start") && instructions.contains("gemini_task_status"));
        assert!(instructions.contains("대신 승인") && instructions.contains("never approve"));
    }
    let ping = rpc(&s.service, json!({"jsonrpc": "2.0", "id": 9, "method": "ping"})).await.unwrap();
    assert_eq!(ping["result"], json!({}));
}

#[tokio::test]
async fn tools_list_has_exactly_the_five_tools() {
    let s = setup();
    let r = rpc(&s.service, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).await.unwrap();
    let names: Vec<&str> = r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, TOOL_NAMES);
    for t in r["result"]["tools"].as_array().unwrap() {
        assert_eq!(t["inputSchema"]["type"], "object", "{}", t["name"]);
        assert_eq!(t["inputSchema"]["additionalProperties"], false);
    }
}

#[tokio::test]
async fn bad_calls_are_protocol_or_tool_errors_and_never_reach_the_web() {
    let s = setup();
    let svc = &s.service;
    let unknown = rpc(svc, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "gemini_unknown"}})).await.unwrap();
    assert_eq!(unknown["error"]["code"], -32602);
    let no_name = rpc(svc, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {}})).await.unwrap();
    assert_eq!(no_name["error"]["code"], -32602);
    let bad_args = rpc(svc, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "gemini_models", "arguments": [1]}})).await.unwrap();
    assert_eq!(bad_args["error"]["code"], -32602);

    for (name, args, needle) in [
        ("gemini_task_start", json!({}), "prompt"),
        ("gemini_task_start", json!({"prompt": "  "}), "prompt"),
        ("gemini_task_start", json!({"prompt": "x", "effort": "ultra"}), "effort"),
        ("gemini_task_start", json!({"prompt": "x", "wait_seconds": 26}), "wait_seconds"),
        ("gemini_task_start", json!({"prompt": "x", "approve": true}), "approve"),
        ("gemini_task_cancel", json!({}), "task_id"),
        ("gemini_task_status", json!({"task_id": "a\u{0007}b"}), "task_id"),
        ("gemini_models", json!({"x": 1}), "x"),
    ] {
        let text = error_text(&call(svc, name, args.clone()).await);
        assert!(text.contains(needle), "{name} {args}: {text}");
    }
    assert_eq!(s.calls.asks.load(Ordering::SeqCst), 0);
    assert_eq!(s.calls.models.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_batch_answers_each_request_and_skips_notifications() {
    let s = setup();
    let batch = json!([
        {"jsonrpc": "2.0", "id": 1, "method": "ping"},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "gemini_status"}},
        7
    ]);
    let out = handle_line(&batch.to_string(), &s.service).await.unwrap();
    let out = out.as_array().unwrap();
    assert_eq!(out.len(), 3);
    assert_eq!(out[0]["id"], 1);
    assert_eq!(out[1]["id"], 2);
    assert_eq!(out[2]["error"]["code"], -32600);
    let only_notes = json!([{"jsonrpc": "2.0", "method": "notifications/initialized"}]);
    assert_eq!(handle_line(&only_notes.to_string(), &s.service).await, None);
}

// ── Status and the ON/OFF gate ───────────────────────────────────────────

#[tokio::test]
async fn status_reads_registration_and_ego_without_calling_the_web() {
    let s = setup_with(false, false, Limits::default());
    let st = call(&s.service, "gemini_status", json!({})).await;
    let st = structured(&st);
    assert_eq!(st["server"], SERVER_NAME);
    assert_eq!(st["registration"]["state"], "missing");
    assert_eq!(st["registration"]["active"], false);
    assert_eq!(st["ego"]["installed"], false);
    assert_eq!(st["ego"]["type"], "ego_unavailable");
    assert_eq!(st["config_path"], s.config.display().to_string());

    registration::register(&s.config, &s.exe).unwrap();
    let st = call(&s.service, "gemini_status", json!({})).await;
    assert_eq!(structured(&st)["registration"]["state"], "registered");
    assert_eq!(s.calls.asks.load(Ordering::SeqCst) + s.calls.models.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_registration_is_the_switch_even_for_a_running_server() {
    let s = setup_with(false, true, Limits::default());
    let svc = &s.service;
    let blocked = error_text(&call(svc, "gemini_models", json!({})).await);
    assert!(blocked.contains(GATE_CLOSED), "{blocked}");
    let blocked = error_text(&call(svc, "gemini_task_start", json!({"prompt": "hi"})).await);
    assert!(blocked.contains(GATE_CLOSED), "{blocked}");
    assert!(!s.config.exists(), "the gate only reads");

    registration::register(&s.config, &s.exe).unwrap();
    let models = call(svc, "gemini_models", json!({})).await;
    assert_eq!(structured(&models)["models"][1]["id"], "m-pro");
    let done = call(svc, "gemini_task_start", json!({"prompt": "hi", "wait_seconds": 25})).await;
    assert_eq!(structured(&done)["status"], "completed");

    // Antigravity's own off switch closes the gate too.
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&s.config).unwrap()).unwrap();
    v["mcpServers"][SERVER_NAME]["disabled"] = json!(true);
    std::fs::write(&s.config, v.to_string()).unwrap();
    let off = error_text(&call(svc, "gemini_task_start", json!({"prompt": "hi"})).await);
    assert!(off.contains(GATE_CLOSED) && off.contains("Antigravity에서 꺼 둠"), "{off}");

    // Removed: the same process stops at the next call.
    v["mcpServers"][SERVER_NAME].as_object_mut().unwrap().remove("disabled");
    std::fs::write(&s.config, v.to_string()).unwrap();
    registration::unregister(&s.config).unwrap();
    assert!(error_text(&call(svc, "gemini_models", json!({})).await).contains(GATE_CLOSED));
    assert_eq!(s.calls.asks.load(Ordering::SeqCst), 1, "only the call made while registered reached the web");
    assert_eq!(s.calls.models.load(Ordering::SeqCst), 1);

    // Reading old tasks needs no web and stays open.
    let list = call(svc, "gemini_task_status", json!({})).await;
    assert_eq!(structured(&list)["tasks"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_server_started_from_an_old_path_is_blocked_after_reregistration() {
    let s = setup();
    // The entry now names another binary (re-registered from a new install).
    let newer = s.exe.parent().unwrap().join("new").join("teamproxy");
    registration::register(&s.config, &newer).unwrap();
    let text = error_text(&call(&s.service, "gemini_task_start", json!({"prompt": "hi"})).await);
    assert!(text.contains(GATE_CLOSED), "{text}");
    assert!(error_text(&call(&s.service, "gemini_models", json!({})).await).contains(GATE_CLOSED));
    assert_eq!(s.calls.asks.load(Ordering::SeqCst) + s.calls.models.load(Ordering::SeqCst), 0);
    let st = call(&s.service, "gemini_status", json!({})).await;
    assert_eq!(structured(&st)["registration"]["state"], "outdated");
    assert_eq!(structured(&st)["registration"]["active"], false);
}

#[tokio::test]
async fn broken_mcp_config_closes_the_gate() {
    let s = setup();
    std::fs::write(&s.config, "{oops").unwrap();
    let text = error_text(&call(&s.service, "gemini_task_start", json!({"prompt": "hi"})).await);
    assert!(text.contains(GATE_CLOSED), "{text}");
    assert_eq!(std::fs::read_to_string(&s.config).unwrap(), "{oops");
}

// ── Tasks ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_task_completes_with_its_model_effort_and_text() {
    let s = setup();
    let r = call(&s.service, "gemini_task_start", json!({"prompt": "sum", "model": "m-pro", "effort": "Deep-Think", "wait_seconds": 25})).await;
    let t = structured(&r);
    assert_eq!(t["status"], "completed");
    assert_eq!(t["text"], "echo:sum:deep", "effort is passed on in its canonical form");
    assert_eq!(t["model"], "m-pro", "the requested model, as asked");
    assert_eq!(t["answered_by"], "Web Flash", "what the web reported, kept apart");
    assert_eq!(t["effort"], "deep");
    assert!(t.get("hint").is_none());
    let again = call(&s.service, "gemini_task_status", json!({"task_id": t["task_id"]})).await;
    assert_eq!(structured(&again)["text"], "echo:sum:deep");

    // No model asked and none reported: both stay null, never filled in from each other.
    let r = call(&s.service, "gemini_task_start", json!({"prompt": "plain", "wait_seconds": 25})).await;
    let t = structured(&r);
    assert_eq!((t["model"].clone(), t["answered_by"].clone()), (Value::Null, Value::Null), "{t}");
}

#[tokio::test]
async fn unregistering_while_a_task_waits_stops_it_before_anything_is_sent() {
    let s = setup();
    let t = call(&s.service, "gemini_task_start", json!({"prompt": "hold"})).await;
    let id = structured(&t)["task_id"].clone();
    wait_until("the task waits for the browser", || s.calls.asks.load(Ordering::SeqCst) == 1).await;
    registration::unregister(&s.config).unwrap();
    s.release.add_permits(1);
    let done = call(&s.service, "gemini_task_status", json!({"task_id": id, "wait_seconds": 25})).await;
    let done = structured(&done);
    assert_eq!(done["status"], "failed");
    assert_eq!(done["error"]["type"], "disabled");
    assert!(done["error"]["message"].as_str().unwrap().contains(GATE_CLOSED), "{done}");
    assert_eq!(s.calls.sends.load(Ordering::SeqCst), 0, "nothing reached the web");
}

#[tokio::test]
async fn a_model_list_waiting_for_the_browser_stops_when_turned_off() {
    let s = setup();
    s.hold_models.store(true, Ordering::SeqCst);
    let svc = s.service.clone();
    let pending = tokio::spawn(async move { call(&svc, "gemini_models", json!({})).await });
    wait_until("the model list waits", || s.calls.models.load(Ordering::SeqCst) == 1).await;
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&s.config).unwrap()).unwrap();
    v["mcpServers"][SERVER_NAME]["disabled"] = json!(true);
    std::fs::write(&s.config, v.to_string()).unwrap();
    s.release.add_permits(1);
    let text = error_text(&within("model list ends", pending).await.unwrap());
    assert!(text.contains(GATE_CLOSED), "{text}");
    assert_eq!(s.calls.sends.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn needs_approval_is_reported_once_and_never_retried() {
    let s = setup();
    let r = call(&s.service, "gemini_task_start", json!({"prompt": "approve", "wait_seconds": 25})).await;
    let t = structured(&r);
    assert_eq!(t["status"], "needs_approval");
    assert_eq!(t["error"]["type"], "action_required");
    assert!(t["hint"].as_str().unwrap().contains("Gemini 웹에서 직접 확인"));
    assert!(t.get("text").is_none());
    let again = call(&s.service, "gemini_task_status", json!({"task_id": t["task_id"], "wait_seconds": 1})).await;
    assert_eq!(structured(&again)["status"], "needs_approval");
    assert_eq!(s.calls.asks.load(Ordering::SeqCst), 1, "no automatic resend");
}

#[tokio::test]
async fn a_failed_task_keeps_its_kind() {
    let s = setup();
    let t = call(&s.service, "gemini_task_start", json!({"prompt": "fail", "wait_seconds": 25})).await;
    let t = structured(&t);
    assert_eq!(t["status"], "failed");
    assert_eq!(t["error"]["type"], "rate_limited");
}

#[tokio::test]
async fn a_question_that_may_have_been_sent_says_not_to_resend_it() {
    let s = setup();
    let start = |prompt: &'static str| {
        let svc = s.service.clone();
        async move {
            let r = call(&svc, "gemini_task_start", json!({"prompt": prompt, "wait_seconds": 25})).await;
            structured(&r).clone()
        }
    };
    let cut = start("cut_off").await;
    assert_eq!(cut["error"]["type"], "needs_user", "the kind is unchanged");
    assert_eq!(cut["error"]["maybe_sent"], true);
    assert!(cut["hint"].as_str().unwrap().contains("다시 보내지 말고"), "{cut}");

    // A refused question carries neither.
    let refused = start("fail").await;
    assert!(refused["error"].get("maybe_sent").is_none(), "{refused}");
    assert!(refused.get("hint").is_none(), "{refused}");

    // Stopped from outside: it says so only once the question may have gone out, and says that
    // nothing was sent only when nothing was and nothing will be.
    let limits = Limits { task_timeout: Duration::from_millis(1), ..Limits::default() };
    let slow = setup_with(true, true, limits);
    for (prompt, sends) in [("hold_sent", 1), ("hold", 0)] {
        let (calls, slow_calls) = (s.calls.clone(), slow.calls.clone());
        let before = (calls.sends.load(Ordering::SeqCst), slow_calls.sends.load(Ordering::SeqCst));
        let asks = calls.asks.load(Ordering::SeqCst);
        let held = call(&s.service, "gemini_task_start", json!({"prompt": prompt})).await;
        wait_until("the fake web is asked", || {
            calls.asks.load(Ordering::SeqCst) == asks + 1
                && calls.sends.load(Ordering::SeqCst) == before.0 + sends
        })
        .await;
        let id = structured(&held)["task_id"].clone();
        let cancelled = call(&s.service, "gemini_task_cancel", json!({"task_id": id})).await;
        let timed_out =
            call(&slow.service, "gemini_task_start", json!({"prompt": prompt, "wait_seconds": 25})).await;
        assert_eq!(slow_calls.sends.load(Ordering::SeqCst), before.1 + sends, "{prompt}");
        for (r, kind) in [(&cancelled, "cancelled"), (&timed_out, "timed_out")] {
            let t = structured(r);
            assert_eq!(t["error"]["type"], kind);
            let message = t["error"]["message"].as_str().unwrap();
            if sends == 1 {
                assert_eq!(t["error"]["maybe_sent"], true, "{t}");
                assert!(message.contains("이미 Gemini 웹에 전송됐을 수 있습니다"), "{t}");
                assert!(t["hint"].as_str().unwrap().contains("다시 보내지 말고"), "{t}");
            } else {
                assert!(t["error"].get("maybe_sent").is_none(), "{t}");
                assert!(message.ends_with("질문은 보내지 않았습니다."), "{t}");
            }
        }
    }
}

/// Cancelled in the very moment before the question goes out: it is not sent any more, so
/// 「보내지 않았습니다」 stays true.
#[tokio::test]
async fn a_task_cancelled_before_its_question_never_sends_it() {
    let s = setup();
    let t = call(&s.service, "gemini_task_start", json!({"prompt": "hold"})).await;
    let id = structured(&t)["task_id"].clone();
    wait_until("the fake web is asked", || s.calls.asks.load(Ordering::SeqCst) == 1).await;
    s.release.add_permits(1);
    let c = call(&s.service, "gemini_task_cancel", json!({"task_id": id})).await;
    wait_until("the web call is dropped", || s.calls.dropped.load(Ordering::SeqCst) == 1).await;
    let t = structured(&c);
    assert!(t["error"]["message"].as_str().unwrap().contains("보내지 않았습니다"), "{t}");
    assert_eq!(s.calls.sends.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_running_task_is_collected_later() {
    let s = setup();
    let started = call(&s.service, "gemini_task_start", json!({"prompt": "hold"})).await;
    let started = structured(&started).clone();
    assert_eq!(started["status"], "running");
    assert!(started["hint"].as_str().unwrap().contains("gemini_task_status"));
    let id = started["task_id"].clone();

    let svc = s.service.clone();
    let id2 = id.clone();
    let waiter = tokio::spawn(async move { call(&svc, "gemini_task_status", json!({"task_id": id2, "wait_seconds": 25})).await });
    s.release.add_permits(1);
    let done = within("task finishes", waiter).await.unwrap();
    assert_eq!(structured(&done)["status"], "completed");
    assert_eq!(structured(&done)["text"], "released");
    assert_eq!(s.service.job_counts(), (1, 0), "the finished task holds no handle");
    let list = call(&s.service, "gemini_task_status", json!({})).await;
    assert_eq!(structured(&list)["tasks"][0]["task_id"], id);
}

#[tokio::test]
async fn cancel_drops_the_web_call() {
    let s = setup();
    let t = call(&s.service, "gemini_task_start", json!({"prompt": "hold"})).await;
    let id = structured(&t)["task_id"].clone();
    wait_until("the fake web is asked", || s.calls.asks.load(Ordering::SeqCst) == 1).await;
    let c = call(&s.service, "gemini_task_cancel", json!({"task_id": id})).await;
    assert_eq!(structured(&c)["status"], "cancelled");
    wait_until("the ask future is dropped", || s.calls.dropped.load(Ordering::SeqCst) == 1).await;
    assert_eq!(s.service.job_counts(), (1, 0));
    // Cancelling again, or a finished task, keeps it as it is.
    let c2 = call(&s.service, "gemini_task_cancel", json!({"task_id": id})).await;
    assert_eq!(structured(&c2)["status"], "cancelled");
    let missing = error_text(&call(&s.service, "gemini_task_cancel", json!({"task_id": "gem-0-99"})).await);
    assert!(missing.contains("작업이 없습니다"));
}

#[tokio::test]
async fn one_task_runs_at_a_time_and_a_second_is_refused_as_busy() {
    let defaults = Limits::default();
    assert_eq!(defaults.max_running, 1, "one browser, one task");
    assert_eq!(defaults.task_timeout, teamproxy_core::gemini_mcp::TASK_TIMEOUT, "the core's one bound");

    let s = setup();
    let first = call(&s.service, "gemini_task_start", json!({"prompt": "hold"})).await;
    let first_id = structured(&first)["task_id"].as_str().unwrap().to_string();
    wait_until("the first task asks the web", || s.calls.asks.load(Ordering::SeqCst) == 1).await;
    let busy = error_text(&call(&s.service, "gemini_task_start", json!({"prompt": "second"})).await);
    assert!(busy.contains("다른 작업") && busy.contains(&first_id) && busy.contains("gemini_task_status"), "{busy}");
    assert_eq!(s.calls.asks.load(Ordering::SeqCst), 1, "the refused task never asked the web");
    assert_eq!(s.service.job_counts().0, 1, "and is not kept as a task");

    s.release.add_permits(1);
    let svc = s.service.clone();
    wait_until("the first task ends", move || svc.job_counts().1 == 0).await;
    let next = call(&s.service, "gemini_task_start", json!({"prompt": "quick", "wait_seconds": 25})).await;
    assert_eq!(structured(&next)["status"], "completed");
}

#[tokio::test]
async fn a_task_past_its_time_limit_fails_as_timed_out() {
    let limits = Limits { task_timeout: Duration::from_millis(1), ..Limits::default() };
    let s = setup_with(true, true, limits);
    let t = call(&s.service, "gemini_task_start", json!({"prompt": "hold", "wait_seconds": 25})).await;
    let t = structured(&t);
    assert_eq!(t["status"], "failed");
    assert_eq!(t["error"]["type"], "timed_out");
    wait_until("the timed-out ask is dropped", || s.calls.dropped.load(Ordering::SeqCst) == 1).await;
}

#[tokio::test]
async fn finished_tasks_are_released_at_once_and_the_map_stays_bounded() {
    let limits = Limits { max_kept: 5, ..Limits::default() };
    let s = setup_with(true, true, limits);
    for i in 0..12 {
        let t = call(&s.service, "gemini_task_start", json!({"prompt": format!("p{i}"), "wait_seconds": 25})).await;
        assert_eq!(structured(&t)["status"], "completed");
        assert_eq!(s.service.job_counts().1, 0, "no finished task keeps a handle (#{i})");
    }
    let list = call(&s.service, "gemini_task_status", json!({})).await;
    let tasks = structured(&list)["tasks"].as_array().unwrap().len();
    assert!(tasks <= 5, "{tasks} kept");
    assert!(s.service.job_counts().0 <= 5);
}

// ── stdio serve ──────────────────────────────────────────────────────────

#[tokio::test]
async fn closing_stdin_cancels_running_tasks_and_ends_the_server() {
    let s = setup();
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server);
    let svc = s.service.clone();
    let served = tokio::spawn(serve(BufReader::new(server_read), server_write, svc));
    let (client_read, mut client_write) = tokio::io::split(client);
    let mut replies = BufReader::new(client_read).lines();

    let start = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "gemini_task_start", "arguments": {"prompt": "hold"}}});
    client_write.write_all(format!("{start}\n").as_bytes()).await.unwrap();
    let line = within("start answer", replies.next_line()).await.unwrap().unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["result"]["structuredContent"]["status"], "running");

    // A long wait does not block a ping.
    let wait = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "gemini_task_status", "arguments": {"task_id": reply["result"]["structuredContent"]["task_id"], "wait_seconds": 25}}});
    client_write.write_all(format!("{wait}\n{}\n", json!({"jsonrpc": "2.0", "id": 3, "method": "ping"})).as_bytes()).await.unwrap();
    let line = within("ping answer", replies.next_line()).await.unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["id"], 3);

    client_write.shutdown().await.unwrap();
    drop(client_write);
    // The waiting status call answers with the cancelled task, then the server ends.
    let line = within("wait answer", replies.next_line()).await.unwrap().unwrap();
    let waited: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(waited["id"], 2);
    assert_eq!(waited["result"]["structuredContent"]["status"], "cancelled");
    within("serve ends", served).await.unwrap();
    assert_eq!(s.calls.dropped.load(Ordering::SeqCst), 1, "the web call was dropped");
    assert_eq!(s.service.job_counts(), (1, 0));
    // After shutdown no new task starts.
    registration::register(&s.config, &s.exe).unwrap();
    let late = error_text(&call(&s.service, "gemini_task_start", json!({"prompt": "x"})).await);
    assert!(late.contains("끝나는 중"), "{late}");
}

#[tokio::test]
async fn closing_stdin_also_cancels_a_model_list_in_flight() {
    let s = setup();
    s.hold_models.store(true, Ordering::SeqCst);
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server);
    let served = tokio::spawn(serve(BufReader::new(server_read), server_write, s.service.clone()));
    let (_client_read, mut client_write) = tokio::io::split(client);
    let models = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "gemini_models"}});
    client_write.write_all(format!("{models}\n").as_bytes()).await.unwrap();
    wait_until("the model list waits", || s.calls.models.load(Ordering::SeqCst) == 1).await;
    client_write.shutdown().await.unwrap();
    // Never released: the server ends only because EOF cancels the call.
    within("serve ends", served).await.unwrap();
    assert_eq!(s.calls.dropped.load(Ordering::SeqCst), 1, "the model list call was dropped");
    assert_eq!(s.calls.sends.load(Ordering::SeqCst), 0);
}

// ── The real binary ──────────────────────────────────────────────────────

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_teamproxy")
}

fn cli(home: &Path, config: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(bin());
    cmd.args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join("xdg-config"))
        .env("APPDATA", home.join("appdata"))
        .env("LOCALAPPDATA", home.join("localappdata"))
        .env("PATH", home.join("empty-path"))
        .env(registration::CONFIG_ENV, config)
        .env(accounts::ACCOUNTS_ENV, home.join("no-accounts.json"))
        // Missing paths: never touch the real EGO browser or real agy CLI.
        .env(teamproxy_platform::EGO_BROWSER_ENV, home.join("no-ego-browser"))
        .env("TEAMAGY_AGY_BIN", home.join("no-agy"))
        .env_remove("TEAMCLAUDE_PROVIDER")
        .env_remove("TEAMCLAUDE_CONFIG")
        .env_remove(relay::RELAY_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn run_json(home: &Path, config: &Path, args: &[&str]) -> (i32, Value) {
    let out = wait_child(cli(home, config, args).spawn().unwrap());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let v = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("{args:?}: {e}: {stdout}"));
    (out.status.code().unwrap_or(-1), v)
}

fn run_text(home: &Path, config: &Path, args: &[&str]) -> (i32, String, String) {
    let out = wait_child(cli(home, config, args).spawn().unwrap());
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn run_relay_hook_with_env(
    home: &Path,
    config: &Path,
    stdin_payload: &str,
    relay_env: Option<&str>,
) -> Value {
    let mut cmd = cli(home, config, &["agy", "gemini-mcp", "relay-hook"]);
    if let Some(val) = relay_env {
        cmd.env(relay::RELAY_ENV, val);
    }
    let mut child = cmd.stdin(Stdio::piped()).spawn().unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(stdin_payload.as_bytes()).unwrap();
    }
    let out = wait_child(child);
    assert_eq!(
        out.status.code(),
        Some(0),
        "relay-hook must always exit 0: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "relay-hook must emit one JSON line: {stdout:?}");
    serde_json::from_str(lines[0]).unwrap_or_else(|e| panic!("{e}: {stdout}"))
}

fn run_relay_hook(home: &Path, config: &Path, stdin_payload: &str) -> Value {
    run_relay_hook_with_env(home, config, stdin_payload, None)
}

#[test]
fn cli_install_status_uninstall_round_trip_keeps_other_servers() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("gem").join("mcp_config.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, r#"{"mcpServers":{"other":{"command":"/bin/o","env":{"K":"v"}}},"theme":"dark"}"#).unwrap();
    let real_bin = std::fs::canonicalize(bin()).unwrap();

    let (code, st) = run_json(home.path(), &config, &["agy", "gemini-mcp", "status", "--json"]);
    assert_eq!((code, st["registration"]["state"].clone()), (0, json!("missing")));

    let (code, inst) = run_json(home.path(), &config, &["agy", "gemini-mcp", "install", "--json"]);
    assert_eq!(code, 0, "{inst}");
    assert_eq!(inst["changed"], true);
    assert_eq!(inst["registration"]["state"], "registered");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    let entry = &v["mcpServers"][SERVER_NAME];
    assert_eq!(Path::new(entry["command"].as_str().unwrap()), real_bin.as_path());
    assert_eq!(inst["command"], entry["command"], "--json shows exactly what the file holds");
    assert_eq!(entry["args"], json!(SERVE_ARGS));
    assert_eq!(entry.as_object().unwrap().len(), 2, "command and args only: {entry}");
    assert_eq!(v["mcpServers"]["other"], json!({"command": "/bin/o", "env": {"K": "v"}}));
    assert_eq!(v["theme"], "dark");

    let before = std::fs::read(&config).unwrap();
    let (code, again) = run_json(home.path(), &config, &["agy", "gemini-mcp", "install", "--json"]);
    assert_eq!((code, again["changed"].clone()), (0, json!(false)));
    assert_eq!(std::fs::read(&config).unwrap(), before, "a repeat install writes nothing");

    let (code, un) = run_json(home.path(), &config, &["agy", "gemini-mcp", "uninstall", "--json"]);
    assert_eq!((code, un["changed"].clone(), un["registration"]["state"].clone()), (0, json!(true), json!("missing")));
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    assert_eq!(v, json!({"mcpServers": {"other": {"command": "/bin/o", "env": {"K": "v"}}}, "theme": "dark"}));
    assert!(!home.path().join(".gemini").exists(), "the real default path is never touched");
}

#[test]
fn cli_refuses_other_pools_and_foreign_entries() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("mcp_config.json");
    let out = wait_child(cli(home.path(), &config, &["gemini-mcp", "install"]).spawn().unwrap());
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Agy"), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!config.exists());

    let foreign = format!(r#"{{"mcpServers":{{"{SERVER_NAME}":{{"command":"/opt/teamproxy.py","args":["agy","gemini-mcp","serve"]}}}}}}"#);
    std::fs::write(&config, &foreign).unwrap();
    for sub in ["install", "uninstall"] {
        let (code, v) = run_json(home.path(), &config, &["agy", "gemini-mcp", sub, "--json"]);
        assert_eq!((code, v["ok"].clone()), (1, json!(false)), "{sub}: {v}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), foreign, "{sub} leaves it as it was");
    }
    let (code, st) = run_json(home.path(), &config, &["agy", "gemini-mcp", "status", "--json"]);
    assert_eq!((code, st["registration"]["state"].clone()), (0, json!("conflict")));
    assert!(!st.to_string().contains("teamproxy.py"), "the foreign command is not echoed: {st}");
}

#[test]
fn serve_speaks_mcp_on_stdout_with_no_server_and_stops_at_eof() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("mcp_config.json");
    let mut child = cli(home.path(), &config, &["agy", "gemini-mcp", "serve"]).stdin(Stdio::piped()).spawn().unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        for msg in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "gemini_task_start", "arguments": {"prompt": "hi"}}}),
        ] {
            writeln!(stdin, "{msg}").unwrap();
        }
    } // stdin closed: the server ends
    let out = wait_child(child);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut replies: Vec<Value> = stdout.lines().map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}"))).collect();
    replies.sort_by_key(|r| r["id"].as_i64());
    assert_eq!(replies.len(), 3, "{stdout}");
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 5);
    assert_eq!(replies[2]["result"]["isError"], true);
    assert!(replies[2]["result"]["content"][0]["text"].as_str().unwrap().contains(GATE_CLOSED));
    assert!(!config.exists(), "serve never writes the MCP config");
}

/// File the fake `ego-browser` appends its pid to before it hangs.
const FAKE_EGO_PIDS_ENV: &str = "TEAMPROXY_TEST_FAKE_EGO_PIDS";

/// The fake `ego-browser` of the signal test: this test binary re-run as `<test binary> nodejs`
/// (libtest reads `nodejs` as a name filter that selects only this test). It never answers.
#[test]
fn fake_ego_browser_nodejs_entry() {
    let Some(pids) = std::env::var_os(FAKE_EGO_PIDS_ENV) else {
        return;
    };
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(pids).unwrap();
    writeln!(f, "{}", std::process::id()).unwrap();
    drop(f);
    loop {
        std::thread::park();
    }
}

/// `serve` in the middle of writing one answer line far larger than any pipe holds: its first byte
/// was read, so the write is under way and stays blocked until somebody reads on.
fn serve_blocked_on_its_output(home: &Path) -> std::process::Child {
    use std::io::Read as _;
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let batch = Value::Array(vec![list; 200]);
    let mut child = cli(home, &home.join("mcp_config.json"), &["agy", "gemini-mcp", "serve"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.as_mut().unwrap(), "{batch}").unwrap();
    let mut first = [0u8; 1];
    child.stdout.as_mut().unwrap().read_exact(&mut first).unwrap();
    assert_eq!(&first, b"[");
    child
}

#[test]
fn a_signal_ends_a_server_whose_output_nobody_reads() {
    for signal in ["-TERM", "-INT"] {
        for stdin_closed in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let mut child = serve_blocked_on_its_output(home.path());
            let stdin = child.stdin.take().filter(|_| !stdin_closed);
            let sent = Command::new("kill").args([signal, &child.id().to_string()]).status();
            if !sent.is_ok_and(|s| s.success()) {
                // No signals on this OS.
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            // Its stdout stays open and unread until it has ended.
            let out = wait_child(child);
            assert_eq!(out.status.code(), Some(0), "{signal}, stdin closed: {stdin_closed}");
            drop(stdin);
        }
    }
}

#[test]
fn closing_stdin_still_writes_the_whole_answer_to_a_slow_reader() {
    use std::io::Read as _;
    let home = tempfile::tempdir().unwrap();
    let mut child = serve_blocked_on_its_output(home.path());
    drop(child.stdin.take());
    let mut rest = String::from("[");
    child.stdout.take().unwrap().read_to_string(&mut rest).unwrap();
    assert!(rest.len() > 256 * 1024, "larger than a pipe: {}", rest.len());
    let answers: Value = serde_json::from_str(rest.trim_end()).unwrap();
    assert_eq!(answers.as_array().unwrap().len(), 200);
    assert_eq!(wait_child(child).status.code(), Some(0));
}

#[test]
fn a_signal_stops_the_running_ego_browser_too() {
    /// Ends the fake browser this test started even when the assertion fails.
    struct KillFake(u32);
    impl Drop for KillFake {
        fn drop(&mut self) {
            teamproxy_platform::kill_process_tree(self.0);
        }
    }
    let ask = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "gemini_task_start", "arguments": {"prompt": "hi"}}});
    for (args, signal, want_code) in [
        (&["agy", "gemini-mcp", "serve"][..], "-TERM", 0),
        (&["agy", "gemini-mcp", "serve"][..], "-INT", 0),
        (&["agy", "gemini-mcp", "accounts", "scan", "--json"][..], "-INT", 1),
        (&["agy", "gemini-mcp", "accounts", "usage", "--json"][..], "-TERM", 1),
    ] {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join("mcp_config.json");
        registration::register(&config, &std::fs::canonicalize(bin()).unwrap()).unwrap();
        let accounts_path = home.path().join("accounts").join("gemini-web-accounts.json");
        seed_test_accounts(&accounts_path);
        let pids = home.path().join("ego.pids");
        let mut child = cli(home.path(), &config, args)
            .env(accounts::ACCOUNTS_ENV, &accounts_path)
            .env(teamproxy_platform::EGO_BROWSER_ENV, std::env::current_exe().unwrap())
            .env(FAKE_EGO_PIDS_ENV, &pids)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        // Kept open: only the signal may end the server.
        let mut stdin = child.stdin.take().unwrap();
        if args.contains(&"serve") {
            writeln!(stdin, "{ask}").unwrap();
        }
        let mut ego = None;
        wait_until_blocking("the fake ego-browser runs", || {
            let text = std::fs::read_to_string(&pids).unwrap_or_default();
            ego = text.strip_suffix('\n').and_then(|l| l.parse::<u32>().ok());
            ego.is_some()
        });
        let ego = ego.unwrap();
        let _cleanup = KillFake(ego);
        let sent = Command::new("kill").args([signal, &child.id().to_string()]).status();
        if !sent.is_ok_and(|s| s.success()) {
            // No signals on this OS.
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        let signalled = std::time::Instant::now();
        let out = wait_child(child);
        wait_until_blocking(&format!("{args:?} {signal}: the fake ego-browser is gone"), || {
            !teamproxy_platform::is_process_alive(ego)
        });
        // libtest itself ends an orphaned fake after a minute (its "running for over 60 seconds"
        // line hits the closed pipe): that would not be the signal's doing.
        assert!(signalled.elapsed() < teamproxy_testkit::HANG_GUARD / 2, "{args:?} {signal}: orphaned");
        assert_eq!(out.status.code(), Some(want_code), "{args:?} {signal}");
        if want_code != 0 {
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!((v["ok"].clone(), v["error"].clone()), (json!(false), json!("cancelled")), "{v}");
        }
        drop(stdin);
    }
}

#[test]
fn status_reports_a_registry_it_cannot_read_instead_of_no_registry() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("mcp_config.json");
    let folder = home.path().join("private-secret-folder");
    std::fs::create_dir_all(&folder).unwrap();
    let broken = folder.join("gemini-web-accounts.json");
    let status_with = |accounts_path: &Path| {
        let mut child = cli(home.path(), &config, &["agy", "gemini-mcp", "serve"])
            .env(accounts::ACCOUNTS_ENV, accounts_path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let ask = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "gemini_status"}});
        writeln!(child.stdin.take().unwrap(), "{ask}").unwrap();
        let out = wait_child(child);
        let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
        structured(&reply["result"]).clone()
    };
    std::fs::write(&broken, "{broken json").unwrap();
    let st = status_with(&broken);
    assert!(
        st["accounts_error"].as_str().is_some_and(|e| e.contains("올바른 JSON이 아니라")),
        "{st}"
    );
    assert_eq!(st["accounts"], json!([]));
    assert!(!st.to_string().contains("private-secret-folder"), "{st}");

    let missing = status_with(&folder.join("missing.json"));
    assert_eq!(missing["has_accounts_registry"], false);
    assert!(missing.get("accounts_error").is_none(), "{missing}");
}

// ── Multi-account MCP & CLI + Relay hook ─────────────────────────────────

#[tokio::test]
async fn status_exposes_registered_accounts_without_leaking_secrets_or_paths() {
    let reg_dir = tempfile::tempdir().unwrap();
    let accounts_path = reg_dir.path().join("gemini-web-accounts.json");
    let (hash_a, hash_b, reg) = seed_test_accounts(&accounts_path);

    let s = setup_with_accounts(true, true, Limits::default(), true, reg.public_views());
    let raw_reply = call(&s.service, "gemini_status", json!({})).await;
    let st = structured(&raw_reply);
    assert_eq!(st["has_accounts_registry"], true);
    let list = st["accounts"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["profile_id"], "Profile A");
    assert_eq!(list[0]["mode"], "agent");
    assert_eq!(list[0]["masked_email"], "al…@example.com");
    assert_eq!(list[0]["enabled"], true);
    assert_eq!(list[0]["priority"], 1);
    assert_eq!(list[0]["model_count"], 2);
    assert_eq!(list[1]["profile_id"], "Profile B");
    assert_eq!(list[1]["mode"], "chat");
    assert_eq!(list[1]["masked_email"], "be…@example.com");
    assert_no_account_leaks(&raw_reply.to_string(), &accounts_path, &[&hash_a, &hash_b]);
    assert_eq!(s.calls.asks.load(Ordering::SeqCst) + s.calls.models.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn models_and_task_start_forward_account_report_mode_and_reject_bad_account() {
    let s = setup();
    let svc = &s.service;

    // Schema exposes optional `account` on gemini_models and gemini_task_start.
    let list_reply = rpc(svc, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).await.unwrap();
    for tool_name in ["gemini_models", "gemini_task_start"] {
        let tool = list_reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == tool_name)
            .unwrap();
        assert_eq!(tool["inputSchema"]["properties"]["account"]["type"], "string", "{tool_name}");
        assert_eq!(tool["inputSchema"]["properties"]["account"]["maxLength"], 160, "{tool_name}");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{tool_name}");
    }

    // gemini_models with explicit agent & chat accounts.
    let m_agent = call(svc, "gemini_models", json!({"account": "Profile A"})).await;
    let m_agent = structured(&m_agent);
    assert_eq!(m_agent["mode"], "agent");
    assert_eq!(m_agent["account"]["profile_id"], "Profile A");
    assert_eq!(m_agent["account"]["masked_email"], "al…@example.com");
    assert_eq!(m_agent["models"][0]["id"], "m-fast");

    let m_chat = call(svc, "gemini_models", json!({"account": "2"})).await;
    let m_chat = structured(&m_chat);
    assert_eq!(m_chat["mode"], "chat");
    assert_eq!(m_chat["account"]["profile_id"], "Profile B");
    assert_eq!(m_chat["account"]["mode"], "chat");
    assert_eq!(m_chat["models"][0]["id"], "m-chat");

    // gemini_task_start forwards account and surfaces mode, answered_by, and public AccountRef.
    let t_chat = call(
        svc,
        "gemini_task_start",
        json!({"prompt": "질문", "account": "2", "model": "m-chat", "wait_seconds": 25}),
    )
    .await;
    let t_chat_s = structured(&t_chat);
    assert_eq!(t_chat_s["status"], "completed");
    assert_eq!(t_chat_s["mode"], "chat");
    assert_eq!(t_chat_s["requested_account"], "2");
    assert_eq!(t_chat_s["answered_by"], "Web Flash");
    assert_eq!(t_chat_s["account"]["profile_id"], "Profile B");
    assert_eq!(t_chat_s["account"]["n"], 2);
    assert_eq!(t_chat_s["account"]["masked_email"], "be…@example.com");
    assert!(!t_chat.to_string().contains("email_sha256"));

    let t_agent = call(
        svc,
        "gemini_task_start",
        json!({"prompt": "작업", "account": "Profile A", "wait_seconds": 25}),
    )
    .await;
    let t_agent_s = structured(&t_agent);
    assert_eq!(t_agent_s["status"], "completed");
    assert_eq!(t_agent_s["mode"], "agent");
    assert_eq!(t_agent_s["requested_account"], "Profile A");
    assert_eq!(t_agent_s["account"]["profile_id"], "Profile A");

    assert_eq!(
        *s.calls.model_accounts.lock().unwrap(),
        vec![Some("Profile A".to_string()), Some("2".to_string())]
    );
    assert_eq!(
        *s.calls.ask_accounts.lock().unwrap(),
        vec![Some("2".to_string()), Some("Profile A".to_string())]
    );

    // Reject empty, non-string, control-char, and overly long account values before reaching backend.
    let models_before = s.calls.models.load(Ordering::SeqCst);
    let asks_before = s.calls.asks.load(Ordering::SeqCst);
    let too_long = "a".repeat(161);
    for bad in [
        json!(""),
        json!("   "),
        json!(123),
        json!("a\u{0007}b"),
        json!("a\nb"),
        json!(too_long),
    ] {
        let m_err = error_text(&call(svc, "gemini_models", json!({"account": bad.clone()})).await);
        assert!(m_err.contains("account"), "models {bad}: {m_err}");
        let s_err = error_text(
            &call(svc, "gemini_task_start", json!({"prompt": "hi", "account": bad.clone()})).await,
        );
        assert!(s_err.contains("account"), "start {bad}: {s_err}");
    }
    assert_eq!(s.calls.models.load(Ordering::SeqCst), models_before);
    assert_eq!(s.calls.asks.load(Ordering::SeqCst), asks_before);
}

#[test]
fn serve_status_reads_live_accounts_registry_without_leaking_secrets_or_path() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("mcp_config.json");
    let accounts_path = home.path().join("secret-dir").join("gemini-web-accounts.json");
    let (hash_a, hash_b, _) = seed_test_accounts(&accounts_path);

    let mut child = cli(home.path(), &config, &["agy", "gemini-mcp", "serve"])
        .env(accounts::ACCOUNTS_ENV, &accounts_path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "gemini_status", "arguments": {}}});
        writeln!(stdin, "{req}").unwrap();
    }
    let out = wait_child(child);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_no_account_leaks(&stdout, &accounts_path, &[&hash_a, &hash_b]);
    assert_no_account_leaks(&stderr, &accounts_path, &[&hash_a, &hash_b]);

    let reply: Value = serde_json::from_str(stdout.trim()).unwrap();
    let st = &reply["result"]["structuredContent"];
    assert_eq!(st["has_accounts_registry"], true);
    assert_eq!(st["accounts"].as_array().unwrap().len(), 2);
    assert_eq!(st["accounts"][0]["profile_id"], "Profile A");
    assert_eq!(st["accounts"][0]["masked_email"], "al…@example.com");
    assert_eq!(st["accounts"][1]["profile_id"], "Profile B");
    assert_eq!(st["accounts"][1]["mode"], "chat");
}

#[test]
fn cli_accounts_list_enable_disable_priority_and_secret_hygiene() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("mcp_config.json");
    let accounts_path = home.path().join("reg-dir").join("gemini-web-accounts.json");

    let run_acc = |args: &[&str]| -> (i32, Value, String, String) {
        let out = wait_child(
            cli(home.path(), &config, args)
                .env(accounts::ACCOUNTS_ENV, &accounts_path)
                .spawn()
                .unwrap(),
        );
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let v = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("{args:?}: {e}\nstdout: {stdout}\nstderr: {stderr}"));
        (out.status.code().unwrap_or(-1), v, stdout, stderr)
    };

    // Missing registry: both `accounts list` and bare `accounts` succeed read-only.
    for args in [
        &["agy", "gemini-mcp", "accounts", "list", "--json"][..],
        &["agy", "gemini-mcp", "accounts", "--json"][..],
    ] {
        let (code, v, _, _) = run_acc(args);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["ok"], true);
        assert_eq!(v["has_registry"], false);
        assert_eq!(v["accounts"], json!([]));
    }
    assert!(!accounts_path.exists(), "list must stay read-only");

    // Seed two accounts and exercise list / disable / enable / priority.
    let (hash_a, hash_b, _) = seed_test_accounts(&accounts_path);
    let hashes = [hash_a.as_str(), hash_b.as_str()];

    let (code, listed, out, err) = run_acc(&["agy", "gemini-mcp", "accounts", "list", "--json"]);
    assert_eq!(code, 0, "{listed}");
    assert_eq!(listed["has_registry"], true);
    assert_eq!(listed["accounts"][0]["profile_id"], "Profile A");
    assert_eq!(listed["accounts"][1]["profile_id"], "Profile B");
    assert_no_account_leaks(&out, &accounts_path, &hashes);
    assert_no_account_leaks(&err, &accounts_path, &hashes);

    let (code, dis, out, err) =
        run_acc(&["agy", "gemini-mcp", "accounts", "disable", "Profile A", "--json"]);
    assert_eq!(code, 0, "{dis}");
    assert_eq!(dis["account"]["profile_id"], "Profile A");
    assert_eq!(dis["account"]["enabled"], false);
    assert_eq!(dis["accounts"][0]["enabled"], false);
    assert_no_account_leaks(&out, &accounts_path, &hashes);
    assert_no_account_leaks(&err, &accounts_path, &hashes);

    let (code, en, out, err) = run_acc(&["agy", "gemini-mcp", "accounts", "enable", "1", "--json"]);
    assert_eq!(code, 0, "{en}");
    assert_eq!(en["account"]["profile_id"], "Profile A");
    assert_eq!(en["account"]["enabled"], true);
    assert_no_account_leaks(&out, &accounts_path, &hashes);
    assert_no_account_leaks(&err, &accounts_path, &hashes);

    // Move Profile B to priority 1 by profile_id.
    let (code, prio, out, err) =
        run_acc(&["agy", "gemini-mcp", "accounts", "priority", "Profile B", "1", "--json"]);
    assert_eq!(code, 0, "{prio}");
    assert_eq!(prio["account"]["profile_id"], "Profile B");
    assert_eq!(prio["account"]["priority"], 1);
    assert_eq!(prio["accounts"][0]["profile_id"], "Profile B");
    assert_eq!(prio["accounts"][1]["profile_id"], "Profile A");
    assert_no_account_leaks(&out, &accounts_path, &hashes);
    assert_no_account_leaks(&err, &accounts_path, &hashes);

    // Move #2 (Profile A) back to priority 1 by 1-based number: `account` still reports Profile A.
    let (code, prio2, out, err) =
        run_acc(&["agy", "gemini-mcp", "accounts", "priority", "2", "1", "--json"]);
    assert_eq!(code, 0, "{prio2}");
    assert_eq!(prio2["account"]["profile_id"], "Profile A");
    assert_eq!(prio2["account"]["priority"], 1);
    assert_eq!(prio2["accounts"][0]["profile_id"], "Profile A");
    assert_no_account_leaks(&out, &accounts_path, &hashes);
    assert_no_account_leaks(&err, &accounts_path, &hashes);

    // Reject invalid priorities and missing accounts without leaking secrets/paths.
    for (args, expected_err) in [
        (&["agy", "gemini-mcp", "accounts", "priority", "Profile A", "0", "--json"][..], "usage"),
        (&["agy", "gemini-mcp", "accounts", "priority", "Profile A", "-1", "--json"][..], "usage"),
        (&["agy", "gemini-mcp", "accounts", "priority", "Profile A", "abc", "--json"][..], "usage"),
        (&["agy", "gemini-mcp", "accounts", "priority", "Profile A", "9", "--json"][..], "invalid_request"),
        (&["agy", "gemini-mcp", "accounts", "enable", "NoSuchProfile", "--json"][..], "account_not_found"),
    ] {
        let (code, v, out, err) = run_acc(args);
        assert_eq!(code, 1, "{args:?}: {v}");
        assert_eq!(v["ok"], false, "{args:?}: {v}");
        assert_eq!(v["error"], expected_err, "{args:?}: {v}");
        assert_no_account_leaks(&out, &accounts_path, &hashes);
        assert_no_account_leaks(&err, &accounts_path, &hashes);
    }
}

#[test]
fn cli_relay_on_off_and_hook_stdin_stdout_pipe() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("mcp_config.json");

    // Read-only relay status when agy CLI is missing.
    let (code, st) = run_json(home.path(), &config, &["agy", "gemini-mcp", "relay", "status", "--json"]);
    assert_eq!(code, 0, "{st}");
    assert_eq!(st["ok"], true);
    assert_eq!(st["relay"]["agy_available"], false);
    assert_eq!(st["relay"]["installed"], false);
    assert_eq!(st["needs_mcp_install"], true);

    let run_hook = |stdin_payload: &str| run_relay_hook(home.path(), &config, stdin_payload);

    // Relay off by default -> empty object.
    assert_eq!(
        run_hook(r#"{"conversationId":"conv-42","invocationNum":0,"lastUserInput":"안녕"}"#),
        json!({})
    );

    // Reject invalid --effort.
    let (code, bad_eff) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "on", "conv-42", "--effort", "ultra", "--json"],
    );
    assert_eq!(code, 1, "{bad_eff}");
    assert_eq!(bad_eff["ok"], false);
    assert_eq!(bad_eff["error"], "usage");

    // Turn relay ON with explicit account, model, effort.
    let (code, on) = run_json(
        home.path(),
        &config,
        &[
            "agy",
            "gemini-mcp",
            "relay",
            "on",
            "conv-42",
            "--account",
            "Profile B",
            "--model",
            "m-chat",
            "--effort",
            "Deep-Think",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{on}");
    assert_eq!(on["ok"], true);
    assert_eq!(on["conversation_key"], "conv-42");
    assert_eq!(on["state"]["enabled"], true);
    assert_eq!(on["state"]["account"], "Profile B");
    assert_eq!(on["state"]["model"], "m-chat");
    assert_eq!(on["state"]["effort"], "deep");

    // Relay ON + invocationNum 0 + main conversation -> injectSteps systemMessage.
    let injected = run_hook(
        r#"{"conversationId":"conv-42","rootConversationId":"conv-42","invocationNum":0,"lastUserInput":"요약해 줘"}"#,
    );
    let msg = injected["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("injectSteps systemMessage");
    assert!(msg.contains("conversation_key=conv-42"), "{msg}");
    assert!(msg.contains("account=Profile B"), "{msg}");
    assert!(msg.contains("model=m-chat"), "{msg}");
    assert!(msg.contains("effort=deep"), "{msg}");
    assert!(msg.contains(RELAY_AGENT_NAME), "{msg}");

    // invocationNum != 0 -> {}.
    assert_eq!(
        run_hook(r#"{"conversationId":"conv-42","invocationNum":1,"lastUserInput":"요약해 줘"}"#),
        json!({})
    );

    // Subagent (parentConversationId present) -> {}.
    assert_eq!(
        run_hook(r#"{"conversationId":"conv-42","parentConversationId":"conv-parent","invocationNum":0,"lastUserInput":"요약해 줘"}"#),
        json!({})
    );

    // Mismatched rootConversationId -> {}.
    assert_eq!(
        run_hook(r#"{"conversationId":"conv-42","rootConversationId":"conv-other","invocationNum":0,"lastUserInput":"요약해 줘"}"#),
        json!({})
    );

    // `/gemini-web-off` input injects relay context even while ON.
    let off_ctx = run_hook(
        r#"{"conversationId":"conv-42","invocationNum":0,"lastUserInput":"/gemini-web-off"}"#,
    );
    let off_msg = off_ctx["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("slash context");
    assert!(
        off_msg.contains("[TeamProxy Gemini 중계 문맥 | conversation_key=conv-42 | enabled=true | account=Profile B | model=m-chat | effort=deep]"),
        "{off_msg}"
    );

    // Turn relay OFF -> state.enabled becomes false.
    let (code, off) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "off", "conv-42", "--json"],
    );
    assert_eq!(code, 0, "{off}");
    assert_eq!(off["ok"], true);
    assert_eq!(off["state"]["enabled"], false);

    // Normal prompt after OFF -> {}.
    assert_eq!(
        run_hook(r#"{"conversationId":"conv-42","invocationNum":0,"lastUserInput":"일반 질문"}"#),
        json!({})
    );

    // `/gemini-web` after OFF still injects context with enabled=false.
    let on_ctx = run_hook(r#"{"conversationId":"conv-42","invocationNum":0,"lastUserInput":"/gemini-web"}"#);
    let on_msg = on_ctx["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("slash context");
    assert!(on_msg.contains("conversation_key=conv-42 | enabled=false"), "{on_msg}");

    // Malformed JSON -> fail-open {} with exit 0.
    assert_eq!(run_hook("{not valid json"), json!({}));
}

#[test]
fn cli_relay_default_on_off_status_and_hook_priority() {
    let home = tempfile::tempdir().unwrap();
    let xdg = home.path().join("xdg-config");
    let config = home.path().join("mcp_config.json");
    let default_file = relay::relay_default_path(&xdg);
    let run_hook = |stdin_payload: &str| run_relay_hook(home.path(), &config, stdin_payload);

    // 1. Initial read-only status (default status + relay status, JSON & text): OFF and zero files created.
    let (code, init_st) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "default", "status", "--json"],
    );
    assert_eq!(code, 0, "{init_st}");
    assert_eq!(init_st["ok"], true);
    assert_eq!(init_st["scope"], "default");
    assert_eq!(init_st["state"]["enabled"], false);
    assert!(!default_file.exists(), "relay default status must stay read-only");

    let (code, init_txt, _) = run_text(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "default", "status"],
    );
    assert_eq!(code, 0, "{init_txt}");
    assert!(init_txt.contains("항상 중계(기본값): 꺼짐"), "{init_txt}");
    assert!(!default_file.exists(), "text default status must stay read-only");

    let (code, rs_init_json) =
        run_json(home.path(), &config, &["agy", "gemini-mcp", "relay", "status", "--json"]);
    assert_eq!(code, 0, "{rs_init_json}");
    assert_eq!(rs_init_json["default"]["enabled"], false);

    let (code, rs_init_txt, _) =
        run_text(home.path(), &config, &["agy", "gemini-mcp", "relay", "status"]);
    assert_eq!(code, 0, "{rs_init_txt}");
    assert!(rs_init_txt.contains("항상 중계(기본값): 꺼짐"), "{rs_init_txt}");
    assert!(!default_file.exists(), "relay status must stay read-only");

    // 2. `relay default on --json` without plugin installed: saves default & warns without auto-installing.
    let (code, on_json) = run_json(
        home.path(),
        &config,
        &[
            "agy",
            "gemini-mcp",
            "relay",
            "default",
            "on",
            "--account",
            "Profile B",
            "--model",
            "m-chat",
            "--effort",
            "Deep-Think",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{on_json}");
    assert_eq!(on_json["ok"], true);
    assert_eq!(on_json["scope"], "default");
    assert_eq!(on_json["state"]["enabled"], true);
    assert_eq!(on_json["state"]["account"], "Profile B");
    assert_eq!(on_json["state"]["model"], "m-chat");
    assert_eq!(on_json["state"]["effort"], "deep");
    assert_eq!(on_json["relay"]["installed"], false);
    assert_eq!(on_json["relay"]["enabled"], false);
    assert_eq!(on_json["needs_relay_install"], true);
    let notice = on_json["notice"].as_str().expect("missing install notice");
    assert!(
        notice.contains("중계 플러그인이 설치되지 않아 아직 동작하지 않습니다")
            && notice.contains("relay install"),
        "{notice}"
    );
    assert!(default_file.is_file(), "default state file must be written");
    assert!(
        !relay::plugin_dir(&xdg).exists(),
        "relay default on must never auto-install or stage the plugin"
    );

    // 3. Text mode `relay default on`, `relay default status`, and `relay status` (JSON & text).
    let (code, on_txt, _) = run_text(
        home.path(),
        &config,
        &[
            "agy",
            "gemini-mcp",
            "relay",
            "default",
            "on",
            "--account",
            "Profile B",
            "--model",
            "m-chat",
            "--effort",
            "Deep-Think",
        ],
    );
    assert_eq!(code, 0, "{on_txt}");
    assert!(on_txt.contains("항상 중계(기본값)를 켰습니다"), "{on_txt}");
    assert!(
        on_txt.contains("계정: Profile B")
            && on_txt.contains("모델: m-chat")
            && on_txt.contains("추론 강도: deep"),
        "{on_txt}"
    );
    assert!(
        on_txt.contains("중계 플러그인이 설치되지 않아 아직 동작하지 않습니다")
            && on_txt.contains("relay install"),
        "{on_txt}"
    );

    let (code, def_st_txt, _) = run_text(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "default", "status"],
    );
    assert_eq!(code, 0, "{def_st_txt}");
    assert!(
        def_st_txt.contains("항상 중계(기본값): 켜짐")
            && def_st_txt.contains("계정: Profile B")
            && def_st_txt.contains("모델: m-chat")
            && def_st_txt.contains("추론 강도: deep"),
        "{def_st_txt}"
    );

    let (code, rs_on_json) =
        run_json(home.path(), &config, &["agy", "gemini-mcp", "relay", "status", "--json"]);
    assert_eq!(code, 0, "{rs_on_json}");
    assert_eq!(rs_on_json["default"]["enabled"], true);
    assert_eq!(rs_on_json["default"]["account"], "Profile B");
    assert_eq!(rs_on_json["default"]["model"], "m-chat");
    assert_eq!(rs_on_json["default"]["effort"], "deep");

    let (code, rs_on_txt, _) =
        run_text(home.path(), &config, &["agy", "gemini-mcp", "relay", "status"]);
    assert_eq!(code, 0, "{rs_on_txt}");
    assert!(
        rs_on_txt.contains("항상 중계(기본값): 켜짐")
            && rs_on_txt.contains("계정: Profile B")
            && rs_on_txt.contains("모델: m-chat")
            && rs_on_txt.contains("추론 강도: deep"),
        "{rs_on_txt}"
    );

    // 4. `relay-hook` priority & safety gates via real stdin/stdout pipe.
    // Default ON + no per-conversation file -> injects `source=default` with saved options.
    let injected = run_hook(
        r#"{"conversationId":"conv-d1","rootConversationId":"conv-d1","invocationNum":0,"lastUserInput":"요약해 줘"}"#,
    );
    let msg = injected["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("injectSteps systemMessage");
    assert!(msg.contains("conversation_key=conv-d1"), "{msg}");
    assert!(msg.contains("account=Profile B | model=m-chat | effort=deep"), "{msg}");
    assert!(msg.contains("source=default"), "{msg}");
    assert!(msg.contains(RELAY_AGENT_NAME), "{msg}");

    // Default ON + invocationNum != 0 -> {}.
    assert_eq!(
        run_hook(r#"{"conversationId":"conv-d1","invocationNum":1,"lastUserInput":"요약해 줘"}"#),
        json!({})
    );

    // Default ON + subagent (`parentConversationId` present) -> {}.
    assert_eq!(
        run_hook(
            r#"{"conversationId":"conv-d1","parentConversationId":"conv-parent","invocationNum":0,"lastUserInput":"요약해 줘"}"#
        ),
        json!({})
    );

    // Default ON + `/gemini-web-off` -> injects context (`enabled=true`, `source=default`) without forced relay instruction.
    let off_ctx = run_hook(
        r#"{"conversationId":"conv-d1","invocationNum":0,"lastUserInput":"/gemini-web-off"}"#,
    );
    let off_msg = off_ctx["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("slash context");
    assert!(
        off_msg.contains(
            "[TeamProxy Gemini 중계 문맥 | conversation_key=conv-d1 | enabled=true | account=Profile B | model=m-chat | effort=deep | source=default]"
        ),
        "{off_msg}"
    );
    assert!(
        !off_msg.contains("이 대화는 Gemini 웹 중계 모드가 켜져 있습니다"),
        "slash command must not inject forced relay instruction: {off_msg}"
    );

    // Per-conversation `relay off conv-d1` overrides default ON for conv-d1, while conv-d2 still inherits default.
    let (code, conv_off) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "off", "conv-d1", "--json"],
    );
    assert_eq!(code, 0, "{conv_off}");
    assert_eq!(conv_off["state"]["enabled"], false);
    assert_eq!(
        run_hook(r#"{"conversationId":"conv-d1","invocationNum":0,"lastUserInput":"일반 질문"}"#),
        json!({})
    );

    let d2_injected = run_hook(
        r#"{"conversationId":"conv-d2","invocationNum":0,"lastUserInput":"새 대화 질문"}"#,
    );
    let d2_msg = d2_injected["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("conv-d2 default injection");
    assert!(d2_msg.contains("conversation_key=conv-d2"), "{d2_msg}");
    assert!(d2_msg.contains("account=Profile B | model=m-chat | effort=deep"), "{d2_msg}");
    assert!(d2_msg.contains("source=default"), "{d2_msg}");

    // 5. `relay default off --json` disables default while preserving account/model/effort; conv-d2 stops relaying.
    let (code, off_def) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "default", "off", "--json"],
    );
    assert_eq!(code, 0, "{off_def}");
    assert_eq!(off_def["ok"], true);
    assert_eq!(off_def["scope"], "default");
    assert_eq!(off_def["state"]["enabled"], false);
    assert_eq!(off_def["state"]["account"], "Profile B");
    assert_eq!(off_def["state"]["model"], "m-chat");
    assert_eq!(off_def["state"]["effort"], "deep");
    assert_eq!(
        run_hook(r#"{"conversationId":"conv-d2","invocationNum":0,"lastUserInput":"꺼진 뒤 질문"}"#),
        json!({})
    );

    let (code, off_def_txt, _) = run_text(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "default", "off"],
    );
    assert_eq!(code, 0, "{off_def_txt}");
    assert!(
        off_def_txt.contains("항상 중계(기본값)를 껐습니다 — 이제 /gemini-web으로 켠 대화만 중계됩니다"),
        "{off_def_txt}"
    );

    let (code, rs_off_txt, _) =
        run_text(home.path(), &config, &["agy", "gemini-mcp", "relay", "status"]);
    assert_eq!(code, 0, "{rs_off_txt}");
    assert!(
        rs_off_txt.contains("항상 중계(기본값): 꺼짐")
            && rs_off_txt.contains("계정: Profile B")
            && rs_off_txt.contains("모델: m-chat"),
        "{rs_off_txt}"
    );

    // 6. Invalid effort, unknown default action, missing action, and extra positionals fail with usage.
    for args in [
        &["agy", "gemini-mcp", "relay", "default", "on", "--effort", "ultra", "--json"][..],
        &["agy", "gemini-mcp", "relay", "default", "nope", "--json"][..],
        &["agy", "gemini-mcp", "relay", "default", "--json"][..],
        &["agy", "gemini-mcp", "relay", "default", "on", "extra", "--json"][..],
        &["agy", "gemini-mcp", "relay", "default", "off", "extra", "--json"][..],
        &["agy", "gemini-mcp", "relay", "default", "status", "extra", "--json"][..],
    ] {
        let (code, err) = run_json(home.path(), &config, args);
        assert_eq!(code, 1, "{args:?}: {err}");
        assert_eq!(err["ok"], false, "{args:?}: {err}");
        assert_eq!(err["error"], "usage", "{args:?}: {err}");
    }
}

#[test]
fn cli_relay_hook_env_opt_out_overrides_default_and_session() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("mcp_config.json");

    // Enable both global always-relay default AND per-conversation relay.
    let (code, def_on) = run_json(
        home.path(),
        &config,
        &[
            "agy",
            "gemini-mcp",
            "relay",
            "default",
            "on",
            "--account",
            "Profile B",
            "--model",
            "m-chat",
            "--effort",
            "high",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{def_on}");

    let (code, sess_on) = run_json(
        home.path(),
        &config,
        &[
            "agy",
            "gemini-mcp",
            "relay",
            "on",
            "conv-both",
            "--account",
            "Profile A",
            "--model",
            "m-pro",
            "--effort",
            "deep",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{sess_on}");

    let both_turn = r#"{"conversationId":"conv-both","rootConversationId":"conv-both","invocationNum":0,"lastUserInput":"요약해 줘"}"#;
    let default_only_turn = r#"{"conversationId":"conv-def","rootConversationId":"conv-def","invocationNum":0,"lastUserInput":"요약해 줘"}"#;
    let slash_on = r#"{"conversationId":"conv-both","invocationNum":0,"lastUserInput":"/gemini-web"}"#;
    let slash_off = r#"{"conversationId":"conv-both","invocationNum":0,"lastUserInput":"/gemini-web-off"}"#;

    // `TEAMPROXY_GEMINI_RELAY` set to off / OFF / 0 / false -> always `{}` via real CLI binary.
    for off in ["off", "OFF", "0", "false", "FALSE", " off "] {
        for payload in [both_turn, default_only_turn, slash_on, slash_off] {
            let out = run_relay_hook_with_env(home.path(), &config, payload, Some(off));
            assert_eq!(out, json!({}), "env={off:?} payload={payload}");
        }
    }

    // `on`, blank, or unset -> normal relay injection via real CLI binary.
    for keep in [None, Some(""), Some("   "), Some("on")] {
        let out_both = run_relay_hook_with_env(home.path(), &config, both_turn, keep);
        let msg_both = out_both["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap_or_else(|| panic!("env={keep:?} must inject session ON: {out_both}"));
        assert!(msg_both.contains("conversation_key=conv-both"), "{keep:?}: {msg_both}");
        assert!(msg_both.contains("account=Profile A | model=m-pro | effort=deep"), "{keep:?}: {msg_both}");
        assert!(!msg_both.contains("source=default"), "{keep:?}: {msg_both}");

        let out_def = run_relay_hook_with_env(home.path(), &config, default_only_turn, keep);
        let msg_def = out_def["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap_or_else(|| panic!("env={keep:?} must inject default ON: {out_def}"));
        assert!(msg_def.contains("conversation_key=conv-def"), "{keep:?}: {msg_def}");
        assert!(msg_def.contains("account=Profile B | model=m-chat | effort=high"), "{keep:?}: {msg_def}");
        assert!(msg_def.contains("source=default"), "{keep:?}: {msg_def}");
    }
}

#[tokio::test]
async fn failed_and_needs_approval_tasks_always_report_mode_and_account() {
    let s = setup();
    let svc = &s.service;

    // Post-send failure on an explicit chat account carries both `mode: "chat"` and `account`.
    let failed = call(
        svc,
        "gemini_task_start",
        json!({"prompt": "fail", "account": "2", "wait_seconds": 25}),
    )
    .await;
    let failed_s = structured(&failed);
    assert_eq!(failed_s["status"], "failed");
    assert_eq!(failed_s["error"]["type"], "rate_limited");
    assert_eq!(failed_s["mode"], "chat");
    assert_eq!(failed_s["account"]["profile_id"], "Profile B");
    assert_eq!(failed_s["account"]["mode"], "chat");

    // `needs_approval` on an agent account tells the caller which profile/mode needs user action.
    let approval = call(
        svc,
        "gemini_task_start",
        json!({"prompt": "approve", "account": "Profile A", "wait_seconds": 25}),
    )
    .await;
    let approval_s = structured(&approval);
    assert_eq!(approval_s["status"], "needs_approval");
    assert_eq!(approval_s["mode"], "agent");
    assert_eq!(approval_s["account"]["profile_id"], "Profile A");
    let polled = call(svc, "gemini_task_status", json!({"task_id": approval_s["task_id"]})).await;
    assert_eq!(structured(&polled)["mode"], "agent");
    assert_eq!(structured(&polled)["account"]["profile_id"], "Profile A");

    // Pre-selection failure still always includes `"mode": null` and `"account": null` keys.
    let unknown = call(
        svc,
        "gemini_task_start",
        json!({"prompt": "fail_unknown", "wait_seconds": 25}),
    )
    .await;
    let unknown_s = structured(&unknown);
    assert_eq!(unknown_s["status"], "failed");
    assert_eq!(unknown_s.get("mode"), Some(&Value::Null));
    assert_eq!(unknown_s.get("account"), Some(&Value::Null));
}

#[test]
fn serve_errors_with_broken_or_symlinked_accounts_registry_never_leak_path() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("mcp_config.json");
    let real_bin = std::fs::canonicalize(bin()).unwrap();
    registration::register(&config, &real_bin).unwrap();
    // Point EGO override at an existing dummy file so `GeminiWeb::discover()` succeeds and reaches
    // `AccountsRegistry::read()` before any browser run.
    let dummy_ego = home.path().join("dummy-ego-bin");
    std::fs::write(&dummy_ego, b"").unwrap();
    // Use the test binary itself (always runnable on all 3 OSes) as the dummy EGO path:
    // the broken/symlinked registry fails BEFORE EGO is ever spawned.
    let runnable_ego = real_bin.clone();

    let broken_dir = home.path().join("private-secret-folder");
    std::fs::create_dir_all(&broken_dir).unwrap();
    let broken_accounts = broken_dir.join("gemini-web-accounts.json");
    std::fs::write(&broken_accounts, "{broken json").unwrap();

    let run_serve_calls = |accounts_path: &Path| -> (String, String) {
        use std::io::BufRead as _;
        let mut child = cli(home.path(), &config, &["agy", "gemini-mcp", "serve"])
            .env(teamproxy_platform::EGO_BROWSER_ENV, &runnable_ego)
            .env(accounts::ACCOUNTS_ENV, accounts_path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut replies = String::new();
        for req in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "gemini_models", "arguments": {}}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "gemini_task_start", "arguments": {"prompt": "hi", "wait_seconds": 25}}}),
        ] {
            writeln!(stdin, "{req}").unwrap();
            stdin.flush().unwrap();
            let mut line = String::new();
            let n = reader.read_line(&mut line).unwrap();
            assert!(n > 0, "expected a JSON-RPC reply line for {req}");
            replies.push_str(&line);
        }
        drop(stdin);
        let out = wait_child(child);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        (replies, String::from_utf8_lossy(&out.stderr).into_owned())
    };

    let (stdout, stderr) = run_serve_calls(&broken_accounts);
    assert!(stdout.contains("올바른 JSON이 아니라"), "{stdout}");
    assert_no_account_leaks(&stdout, &broken_accounts, &[]);
    assert_no_account_leaks(&stderr, &broken_accounts, &[]);
    assert!(
        !stdout.contains("private-secret-folder"),
        "registry folder path leaked in MCP error: {stdout}"
    );

    // Symlinked accounts registry file must also fail without leaking the path.
    let real_target = broken_dir.join("real-target.json");
    std::fs::write(&real_target, r#"{"version":1,"accounts":[]}"#).unwrap();
    let link_dir = home.path().join("symlink-secret-folder");
    let link_accounts =
        teamproxy_platform::create_multicall_link(&real_target, &link_dir, "gemini-web-accounts.json")
            .unwrap();
    if std::fs::symlink_metadata(&link_accounts).is_ok_and(|m| m.file_type().is_symlink()) {
        let (stdout, stderr) = run_serve_calls(&link_accounts);
        assert!(stdout.contains("심볼릭 링크"), "{stdout}");
        assert_no_account_leaks(&stdout, &link_accounts, &[]);
        assert_no_account_leaks(&stderr, &link_accounts, &[]);
        assert!(
            !stdout.contains("symlink-secret-folder"),
            "symlinked registry folder leaked in MCP error: {stdout}"
        );
    }
    let _ = dummy_ego;
}

#[test]
fn cli_relay_effort_preserves_model_and_account_seeds_default_and_rejects_invalid() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("mcp_config.json");
    let run_hook = |stdin_payload: &str| run_relay_hook(home.path(), &config, stdin_payload);

    // 1. Existing conversation state: `relay effort` updates only effort while keeping account & model.
    let (code, on) = run_json(
        home.path(),
        &config,
        &[
            "agy",
            "gemini-mcp",
            "relay",
            "on",
            "conv-42",
            "--account",
            "Profile A",
            "--model",
            "m-pro",
            "--effort",
            "low",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{on}");

    let (code, xhigh) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "effort", "conv-42", "xhigh", "--json"],
    );
    assert_eq!(code, 0, "{xhigh}");
    assert_eq!(xhigh["ok"], true);
    assert_eq!(xhigh["conversation_key"], "conv-42");
    assert_eq!(xhigh["state"]["enabled"], true);
    assert_eq!(xhigh["state"]["account"], "Profile A");
    assert_eq!(xhigh["state"]["model"], "m-pro");
    assert_eq!(xhigh["state"]["effort"], "deep");

    // Text mode round-trip (`medium`) before testing two-word `deep think` so effort visibly changes.
    let (code, med_txt, _) = run_text(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "effort", "conv-42", "medium"],
    );
    assert_eq!(code, 0, "{med_txt}");
    assert!(
        med_txt.contains("대화(conv-42)의 Gemini 웹 중계 추론 강도를 medium로 바꿨습니다")
            && med_txt.contains("계정: Profile A")
            && med_txt.contains("모델: m-pro")
            && med_txt.contains("추론 강도: medium"),
        "{med_txt}"
    );

    // Two-word `deep think` maps to canonical `deep`.
    let (code, dt) = run_json(
        home.path(),
        &config,
        &[
            "agy",
            "gemini-mcp",
            "relay",
            "effort",
            "conv-42",
            "deep",
            "think",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{dt}");
    assert_eq!(dt["ok"], true);
    assert_eq!(dt["conversation_key"], "conv-42");
    assert_eq!(dt["state"]["enabled"], true);
    assert_eq!(dt["state"]["account"], "Profile A");
    assert_eq!(dt["state"]["model"], "m-pro");
    assert_eq!(dt["state"]["effort"], "deep");

    // 2. New conversation with no state file seeds account & model from global default.
    let (code, def_on) = run_json(
        home.path(),
        &config,
        &[
            "agy",
            "gemini-mcp",
            "relay",
            "default",
            "on",
            "--account",
            "Profile B",
            "--model",
            "m-chat",
            "--effort",
            "low",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{def_on}");

    let (code, seeded) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "effort", "conv-new", "high", "--json"],
    );
    assert_eq!(code, 0, "{seeded}");
    assert_eq!(seeded["ok"], true);
    assert_eq!(seeded["conversation_key"], "conv-new");
    assert_eq!(seeded["state"]["enabled"], true);
    assert_eq!(seeded["state"]["account"], "Profile B");
    assert_eq!(seeded["state"]["model"], "m-chat");
    assert_eq!(seeded["state"]["effort"], "high");

    // 3. Reject invalid effort values, blank arguments, missing arguments, and invalid two-word values.
    for args in [
        &["agy", "gemini-mcp", "relay", "effort", "conv-42", "turbo", "--json"][..],
        &["agy", "gemini-mcp", "relay", "effort", "conv-42", "ultra", "--json"][..],
        &["agy", "gemini-mcp", "relay", "effort", "conv-42", "", "--json"][..],
        &["agy", "gemini-mcp", "relay", "effort", "conv-42", "   ", "--json"][..],
        &["agy", "gemini-mcp", "relay", "effort", "conv-42", "--json"][..],
        &["agy", "gemini-mcp", "relay", "effort", "--json"][..],
        &["agy", "gemini-mcp", "relay", "effort", "", "high", "--json"][..],
        &["agy", "gemini-mcp", "relay", "effort", "conv-42", "deep", "extra", "--json"][..],
        &["agy", "gemini-mcp", "relay", "effort", "conv-42", "deep", "think", "extra", "--json"][..],
    ] {
        let (code, err) = run_json(home.path(), &config, args);
        assert_eq!(code, 1, "{args:?}: {err}");
        assert_eq!(err["ok"], false, "{args:?}: {err}");
        assert_eq!(err["error"], "usage", "{args:?}: {err}");
    }

    // 4. `relay-hook` recognizes model shortcut & effort slash commands, parses effort arguments
    //    into the hook context, and never injects forced relay instructions.
    for (input, expected_parsed) in [
        ("/gemini-web-carbon deep 질문", "parsed_effort=deep"),
        ("/gemini-web-effort high", "parsed_effort=high"),
    ] {
        let payload = json!({
            "conversationId": "conv-42",
            "invocationNum": 0,
            "lastUserInput": input,
        })
        .to_string();
        let out = run_hook(&payload);
        let msg = out["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap_or_else(|| panic!("{input}: expected slash context: {out}"));
        assert!(
            msg.contains(
                "[TeamProxy Gemini 중계 문맥 | conversation_key=conv-42 | enabled=true | account=Profile A | model=m-pro | effort=deep"
            ) && msg.contains(expected_parsed),
            "{input}: {msg}"
        );
        assert!(
            !msg.contains("이 대화는 Gemini 웹 중계 모드가 켜져 있습니다"),
            "{input}: slash command must not inject forced relay instruction: {msg}"
        );
    }
    let bad_effort_hook = run_hook(
        r#"{"conversationId":"conv-42","invocationNum":0,"lastUserInput":"/gemini-web-effort turbo"}"#,
    );
    let bad_msg = bad_effort_hook["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("invalid effort slash context");
    assert!(bad_msg.contains("effort_error="), "{bad_msg}");

    // 5. Disabling a conversation and then changing effort must keep `enabled: false` and warn
    //    in text output; normal turns stay un-relayed (`{}`).
    let (code, off_res) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "off", "conv-42", "--json"],
    );
    assert_eq!(code, 0, "{off_res}");

    let (code, off_eff_txt, _) = run_text(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "effort", "conv-42", "high"],
    );
    assert_eq!(code, 0, "{off_eff_txt}");
    assert!(
        off_eff_txt.contains("추론 강도를 high로 바꿨습니다")
            && off_eff_txt.contains("중계는 꺼져 있음"),
        "{off_eff_txt}"
    );
    let (code, off_eff_json) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "effort", "conv-42", "low", "--json"],
    );
    assert_eq!(code, 0, "{off_eff_json}");
    assert_eq!(off_eff_json["state"]["enabled"], false);
    assert_eq!(off_eff_json["state"]["account"], "Profile A");
    assert_eq!(off_eff_json["state"]["model"], "m-pro");
    assert_eq!(off_eff_json["state"]["effort"], "low");
    assert_eq!(
        run_hook(
            r#"{"conversationId":"conv-42","rootConversationId":"conv-42","invocationNum":0,"lastUserInput":"안녕"}"#
        ),
        json!({})
    );

    // 6. When the global default is OFF, `relay effort` on a fresh conversation stores the effort
    //    with `enabled: false` and does NOT turn relay ON.
    let (code, def_off) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "default", "off", "--json"],
    );
    assert_eq!(code, 0, "{def_off}");

    let (code, fresh_off) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "effort", "conv-fresh-off", "deep", "--json"],
    );
    assert_eq!(code, 0, "{fresh_off}");
    assert_eq!(fresh_off["state"]["enabled"], false);
    assert_eq!(fresh_off["state"]["account"], "Profile B");
    assert_eq!(fresh_off["state"]["model"], "m-chat");
    assert_eq!(fresh_off["state"]["effort"], "deep");
    assert_eq!(
        run_hook(
            r#"{"conversationId":"conv-fresh-off","rootConversationId":"conv-fresh-off","invocationNum":0,"lastUserInput":"안녕"}"#
        ),
        json!({})
    );

    // Verify seeded conversation state (created while default was ON) is reflected in normal turn
    // hook injection.
    let seeded_turn = run_hook(
        r#"{"conversationId":"conv-new","rootConversationId":"conv-new","invocationNum":0,"lastUserInput":"확인"}"#,
    );
    let seeded_msg = seeded_turn["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("seeded conv-new relay instruction");
    assert!(
        seeded_msg.contains("conversation_key=conv-new")
            && seeded_msg.contains("account=Profile B | model=m-chat | effort=high")
            && !seeded_msg.contains("source=default"),
        "{seeded_msg}"
    );

    // 7. `relay default off` refuses to overwrite a corrupted default file (preserves on-disk bytes).
    let default_path = home
        .path()
        .join("xdg-config")
        .join("teamproxy")
        .join(relay::RELAY_DEFAULT_FILENAME);
    std::fs::write(&default_path, "{corrupted json").unwrap();
    let (code, broken_off) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "default", "off", "--json"],
    );
    assert_eq!(code, 1, "{broken_off}");
    assert_eq!(broken_off["ok"], false);
    assert_eq!(
        std::fs::read_to_string(&default_path).unwrap(),
        "{corrupted json"
    );
}

#[test]
fn cli_relay_default_status_and_on_surface_corrupt_default_and_preserve_options() {
    let home = tempfile::tempdir().unwrap();
    let xdg = home.path().join("xdg-config");
    let config = home.path().join("mcp_config.json");
    let default_path = relay::relay_default_path(&xdg);

    // 1. `relay default on` without flags preserves saved account/model/effort across off -> on.
    let (code, on1) = run_json(
        home.path(),
        &config,
        &[
            "agy",
            "gemini-mcp",
            "relay",
            "default",
            "on",
            "--account",
            "Profile A",
            "--model",
            "m-pro",
            "--effort",
            "high",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{on1}");
    let (code, off1) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "default", "off", "--json"],
    );
    assert_eq!(code, 0, "{off1}");
    let (code, on2) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "default", "on", "--json"],
    );
    assert_eq!(code, 0, "{on2}");
    assert_eq!(on2["state"]["enabled"], true);
    assert_eq!(on2["state"]["account"], "Profile A");
    assert_eq!(on2["state"]["model"], "m-pro");
    assert_eq!(on2["state"]["effort"], "high");

    // 2. Corrupted default JSON: `relay default status` fails with exit 1, `relay status`
    // surfaces `default_error`/warning, `relay default on` refuses to overwrite, and
    // `relay-hook` stays fail-open (`{}`).
    std::fs::write(&default_path, "{corrupted json").unwrap();

    let (code, dst_json) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "default", "status", "--json"],
    );
    assert_eq!(code, 1, "broken default file must fail default status: {dst_json}");
    assert_eq!(dst_json["ok"], false);
    assert!(dst_json["error"].as_str().is_some_and(|s| !s.is_empty()), "{dst_json}");

    let (code, _out, dst_err) = run_text(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "default", "status"],
    );
    assert_eq!(code, 1);
    assert!(!dst_err.trim().is_empty(), "text default status must report error on stderr");

    let (code, rst_json) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "status", "--json"],
    );
    assert_eq!(code, 0, "{rst_json}");
    assert!(
        rst_json["default_error"].as_str().is_some_and(|s| !s.is_empty()),
        "relay status --json must expose default_error: {rst_json}"
    );

    let (code, rst_txt, _) = run_text(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "status"],
    );
    assert_eq!(code, 0, "{rst_txt}");
    assert!(
        rst_txt.contains("항상 중계(기본값): 오류"),
        "relay status text must surface broken default error: {rst_txt}"
    );

    let (code, broken_on) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "default", "on", "--json"],
    );
    assert_eq!(code, 1, "relay default on must refuse broken JSON: {broken_on}");
    assert_eq!(broken_on["ok"], false);
    assert_eq!(
        std::fs::read_to_string(&default_path).unwrap(),
        "{corrupted json",
        "broken default file must not be overwritten"
    );

    // PreInvocation hook remains fail-open (`{}`).
    let hook_out = run_relay_hook(
        home.path(),
        &config,
        r#"{"conversationId":"conv-corrupt-def","rootConversationId":"conv-corrupt-def","invocationNum":0,"lastUserInput":"안녕"}"#,
    );
    assert_eq!(hook_out, json!({}));
}

#[test]
fn cli_relay_status_surfaces_staged_model_commands() {
    let home = tempfile::tempdir().unwrap();
    let xdg = home.path().join("xdg-config");
    let config = home.path().join("mcp_config.json");
    let real_bin = std::fs::canonicalize(bin()).unwrap();

    let models = [
        AccountModelSummary {
            id: "1d44b34bcaa1c04d".to_string(),
            title: "자동 모드".to_string(),
            english_title: Some("Auto".to_string()),
            mode_category: Some("MODE_CATEGORY_FLASH_LITE".to_string()),
        },
        AccountModelSummary {
            id: "m-hydrogen".to_string(),
            title: "4 Hydrogen".to_string(),
            english_title: Some("4 Hydrogen".to_string()),
            mode_category: Some("MODE_CATEGORY_FAST".to_string()),
        },
        AccountModelSummary {
            id: "m-neon".to_string(),
            title: "Neon".to_string(),
            english_title: Some("Neon".to_string()),
            mode_category: Some("MODE_CATEGORY_PRO".to_string()),
        },
        AccountModelSummary {
            id: "95a4c0abcba24364".to_string(),
            title: "카본".to_string(),
            english_title: Some("Carbon".to_string()),
            mode_category: Some("MODE_CATEGORY_ULTRA".to_string()),
        },
    ];
    let shortcuts =
        relay::materialize_plugin_with_models(&relay::plugin_dir(&xdg), &real_bin, &models)
            .unwrap();
    assert_eq!(shortcuts.len(), 4);

    let expected_cmds = [
        "/gemini-web-auto",
        "/gemini-web-carbon",
        "/gemini-web-hydrogen",
        "/gemini-web-neon",
    ];

    let (code, st) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "status", "--json"],
    );
    assert_eq!(code, 0, "{st}");
    assert_eq!(st["ok"], true);
    assert_eq!(st["relay"]["staged"], true);
    assert_eq!(st["relay"]["model_commands"], json!(expected_cmds));

    let (code, txt, _) = run_text(home.path(), &config, &["agy", "gemini-mcp", "relay", "status"]);
    assert_eq!(code, 0, "{txt}");
    assert!(
        txt.contains(
            "모델 바로가기: /gemini-web-auto, /gemini-web-carbon, /gemini-web-hydrogen, /gemini-web-neon"
        ),
        "{txt}"
    );
}

// ── Thread continuation & image attachments ──────────────────────────────

#[tokio::test]
async fn task_start_schema_and_validation_for_conversation_key_and_images() {
    // 1. `tool_definitions()` exposes `conversation_key` and `images` on `gemini_task_start`.
    let defs = tool_definitions();
    let start_tool = defs
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "gemini_task_start")
        .expect("gemini_task_start definition");
    let props = &start_tool["inputSchema"]["properties"];
    assert_eq!(props["conversation_key"]["type"], "string");
    assert_eq!(props["conversation_key"]["minLength"], 1);
    assert_eq!(props["conversation_key"]["maxLength"], 200);
    assert_eq!(props["images"]["type"], "array");
    assert_eq!(props["images"]["maxItems"], MAX_IMAGES);
    assert_eq!(props["images"]["items"]["type"], "string");
    assert_eq!(props["images"]["items"]["minLength"], 1);
    assert_eq!(props["images"]["items"]["maxLength"], 4096);
    assert_eq!(start_tool["inputSchema"]["additionalProperties"], false);

    // 2. Valid `parse_tool_request` cases (omitted, null, empty images, 10 images + trimmed key).
    let parsed_default = parse_tool_request(
        "gemini_task_start",
        json!({"prompt": "hi"}).as_object().unwrap(),
    )
    .unwrap();
    assert_eq!(
        parsed_default,
        ToolRequest::Start {
            prompt: "hi".to_string(),
            account: None,
            model: None,
            effort: None,
            conversation_key: None,
            images: Vec::new(),
            wait_seconds: 0,
        }
    );

    let parsed_nulls = parse_tool_request(
        "gemini_task_start",
        json!({"prompt": "hi", "conversation_key": null, "images": null})
            .as_object()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(parsed_nulls, parsed_default);

    let ten_images: Vec<String> = (0..MAX_IMAGES)
        .map(|i| format!("/tmp/sample-{i}.png"))
        .collect();
    let parsed_full = parse_tool_request(
        "gemini_task_start",
        json!({
            "prompt": "분석해 줘",
            "conversation_key": "  conv-alpha  ",
            "images": ten_images,
        })
        .as_object()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        parsed_full,
        ToolRequest::Start {
            prompt: "분석해 줘".to_string(),
            account: None,
            model: None,
            effort: None,
            conversation_key: Some("conv-alpha".to_string()),
            images: ten_images,
            wait_seconds: 0,
        }
    );

    // 3. Reject malformed `conversation_key` and `images` before reaching the backend.
    let s = setup();
    let svc = &s.service;
    let too_long_key = "k".repeat(201);
    for bad_key in [
        json!(""),
        json!("   "),
        json!(123),
        json!("conv\u{0007}1"),
        json!("conv\n1"),
        json!("conv-end\n"),
        json!(too_long_key),
    ] {
        let args = json!({"prompt": "hi", "conversation_key": bad_key.clone()});
        let parse_err = parse_tool_request("gemini_task_start", args.as_object().unwrap())
            .expect_err("bad conversation_key must fail");
        assert!(
            parse_err.contains("conversation_key"),
            "{bad_key}: {parse_err}"
        );
        let rpc_err = error_text(&call(svc, "gemini_task_start", args).await);
        assert!(rpc_err.contains("conversation_key"), "{bad_key}: {rpc_err}");
    }

    let eleven_images: Vec<String> = (0..=MAX_IMAGES)
        .map(|i| format!("/tmp/too-many-{i}.png"))
        .collect();
    let too_long_path = format!("/{}", "a".repeat(4096));
    for (bad_images, needle) in [
        (json!("/tmp/a.png"), "배열"),
        (json!(42), "배열"),
        (json!({"path": "/tmp/a.png"}), "배열"),
        (json!(eleven_images), "최대 10개"),
        (json!([123]), "문자열"),
        (json!([null]), "문자열"),
        (json!([""]), "비어 있지 않은 문자열"),
        (json!(["   "]), "비어 있지 않은 문자열"),
        (json!(["/tmp/a\u{0007}.png"]), "형식"),
        (json!(["/tmp/a\nb.png"]), "형식"),
        (json!(["/tmp/a.png\n"]), "형식"),
        (json!([too_long_path]), "형식"),
    ] {
        let args = json!({"prompt": "hi", "images": bad_images.clone()});
        let parse_err = parse_tool_request("gemini_task_start", args.as_object().unwrap())
            .expect_err("bad images must fail");
        assert!(
            parse_err.contains(needle),
            "{bad_images}: expected {needle:?} in {parse_err}"
        );
        let rpc_err = error_text(&call(svc, "gemini_task_start", args).await);
        assert!(
            rpc_err.contains(needle),
            "{bad_images}: expected {needle:?} in {rpc_err}"
        );
    }
    assert_eq!(
        s.calls.asks.load(Ordering::SeqCst),
        0,
        "invalid inputs must never reach the backend"
    );
}

#[tokio::test]
async fn task_results_surface_thread_kind_and_optional_thread_reason() {
    let s = setup();
    let svc = &s.service;

    // 1. Continued thread without reset reason: `thread == "continued"`, `thread_reason` omitted.
    let continued = call(
        svc,
        "gemini_task_start",
        json!({
            "prompt": "continue_thread",
            "account": "Profile A",
            "conversation_key": "conv-77",
            "images": ["/tmp/shot-1.png", "/tmp/shot-2.webp"],
            "wait_seconds": 25
        }),
    )
    .await;
    let continued_s = structured(&continued);
    assert_eq!(continued_s["status"], "completed");
    assert_eq!(continued_s["thread"], "continued");
    assert!(
        continued_s.get("thread_reason").is_none(),
        "thread_reason must be omitted when None: {continued_s}"
    );
    assert_eq!(continued_s["text"], "continued:conv-77");

    let polled_continued = call(
        svc,
        "gemini_task_status",
        json!({"task_id": continued_s["task_id"]}),
    )
    .await;
    let polled_continued_s = structured(&polled_continued);
    assert_eq!(polled_continued_s["thread"], "continued");
    assert!(polled_continued_s.get("thread_reason").is_none());

    // 2. Reset/failover thread with reason: `thread == "new"` and `thread_reason` populated.
    let reset = call(
        svc,
        "gemini_task_start",
        json!({
            "prompt": "reset_thread",
            "account": "2",
            "conversation_key": "conv-77",
            "wait_seconds": 25
        }),
    )
    .await;
    let reset_s = structured(&reset);
    assert_eq!(reset_s["status"], "completed");
    assert_eq!(reset_s["thread"], "new");
    let reason = reset_s["thread_reason"]
        .as_str()
        .expect("thread_reason must be present on reset");
    assert!(reason.contains("새 Gemini 대화"), "{reason}");

    let polled_reset = call(
        svc,
        "gemini_task_status",
        json!({"task_id": reset_s["task_id"]}),
    )
    .await;
    let polled_reset_s = structured(&polled_reset);
    assert_eq!(polled_reset_s["thread"], "new");
    assert_eq!(polled_reset_s["thread_reason"], reason);

    // 3. Plain new turn without `conversation_key`: `thread == "new"`, `thread_reason` omitted.
    let fresh = call(
        svc,
        "gemini_task_start",
        json!({"prompt": "plain", "wait_seconds": 25}),
    )
    .await;
    let fresh_s = structured(&fresh);
    assert_eq!(fresh_s["status"], "completed");
    assert_eq!(fresh_s["thread"], "new");
    assert!(fresh_s.get("thread_reason").is_none());

    // 4. Failed turn omits both `thread` and `thread_reason`.
    let failed = call(
        svc,
        "gemini_task_start",
        json!({"prompt": "fail", "wait_seconds": 25}),
    )
    .await;
    let failed_s = structured(&failed);
    assert_eq!(failed_s["status"], "failed");
    assert!(failed_s.get("thread").is_none());
    assert!(failed_s.get("thread_reason").is_none());

    // Verify backend received exact `conversation_key` and `images`.
    let recorded = s.calls.ask_requests.lock().unwrap();
    assert_eq!(recorded.len(), 4);
    assert_eq!(recorded[0].conversation_key.as_deref(), Some("conv-77"));
    assert_eq!(
        recorded[0].images,
        vec!["/tmp/shot-1.png".to_string(), "/tmp/shot-2.webp".to_string()]
    );
    assert_eq!(recorded[1].conversation_key.as_deref(), Some("conv-77"));
    assert!(recorded[1].images.is_empty());
    assert_eq!(recorded[2].conversation_key, None);
}

fn sample_thread() -> RelayThreadState {
    RelayThreadState {
        account_profile_id: Some("Profile A".to_string()),
        account_email_sha256: Some("a".repeat(64)),
        conversation_id: "c_thread123".to_string(),
        parent_request_id: "r_req456".to_string(),
        parent_response_id: "rc_resp789".to_string(),
        updated_at_ms: 1_700_000_000_000,
    }
}

#[test]
fn cli_relay_new_clears_only_thread_and_stays_noop_without_file() {
    let home = tempfile::tempdir().unwrap();
    let xdg = home.path().join("xdg-config");
    let state_dir = relay::relay_state_dir(&xdg);
    let config = home.path().join("mcp_config.json");

    // 1. Conversation with no state file: `cleared: false` and no file is created.
    let missing_path = relay::session_state_path(&state_dir, "conv-missing");
    let (code, none_json) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "new", "conv-missing", "--json"],
    );
    assert_eq!(code, 0, "{none_json}");
    assert_eq!(none_json["ok"], true);
    assert_eq!(none_json["conversation_key"], "conv-missing");
    assert_eq!(none_json["cleared"], false);
    assert!(none_json["state"].get("thread").is_none());
    assert!(
        !missing_path.exists(),
        "relay new must not create a state file for a missing conversation"
    );

    let (code, none_txt, _) = run_text(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "new", "conv-missing"],
    );
    assert_eq!(code, 0, "{none_txt}");
    assert!(
        none_txt.contains("대화(conv-missing)에 이어 쓸 Gemini 웹 대화가 없습니다"),
        "{none_txt}"
    );
    assert!(!missing_path.exists());

    // 2. Existing state file with a thread: removes only `thread` while preserving all other fields.
    let seeded = RelaySessionState {
        enabled: true,
        account: Some("Profile A".to_string()),
        model: Some("m-pro".to_string()),
        effort: Some("high".to_string()),
        thread: Some(sample_thread()),
        updated_at_ms: 1_700_000_000_000,
    };
    relay::write_session_state(&state_dir, "conv-thread", &seeded).unwrap();

    let (code, cleared_json) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "new", "conv-thread", "--json"],
    );
    assert_eq!(code, 0, "{cleared_json}");
    assert_eq!(cleared_json["ok"], true);
    assert_eq!(cleared_json["conversation_key"], "conv-thread");
    assert_eq!(cleared_json["cleared"], true);
    assert_eq!(cleared_json["state"]["enabled"], true);
    assert_eq!(cleared_json["state"]["account"], "Profile A");
    assert_eq!(cleared_json["state"]["model"], "m-pro");
    assert_eq!(cleared_json["state"]["effort"], "high");
    assert!(cleared_json["state"].get("thread").is_none());

    let on_disk = relay::read_session_state(&state_dir, "conv-thread")
        .unwrap()
        .expect("state file kept");
    assert!(on_disk.enabled);
    assert_eq!(on_disk.account.as_deref(), Some("Profile A"));
    assert_eq!(on_disk.model.as_deref(), Some("m-pro"));
    assert_eq!(on_disk.effort.as_deref(), Some("high"));
    assert_eq!(on_disk.thread, None);

    // 3. Running `relay new` again reports `cleared: false` and keeps settings intact.
    let (code, second_json) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "new", "conv-thread", "--json"],
    );
    assert_eq!(code, 0, "{second_json}");
    assert_eq!(second_json["cleared"], false);
    assert_eq!(second_json["state"]["enabled"], true);
    assert_eq!(second_json["state"]["account"], "Profile A");
    assert_eq!(second_json["state"]["model"], "m-pro");
    assert_eq!(second_json["state"]["effort"], "high");

    // 4. Text mode when clearing an existing thread prints reset confirmation + preserved options.
    relay::write_session_state(&state_dir, "conv-thread", &seeded).unwrap();
    let (code, cleared_txt, _) = run_text(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "new", "conv-thread"],
    );
    assert_eq!(code, 0, "{cleared_txt}");
    assert!(
        cleared_txt.contains("대화(conv-thread)의 Gemini 웹 대화 연결을 초기화했습니다")
            && cleared_txt.contains("계정: Profile A")
            && cleared_txt.contains("모델: m-pro")
            && cleared_txt.contains("추론 강도: high"),
        "{cleared_txt}"
    );

    // 5. Usage errors for missing, blank, or extra arguments.
    for args in [
        &["agy", "gemini-mcp", "relay", "new", "--json"][..],
        &["agy", "gemini-mcp", "relay", "new", "", "--json"][..],
        &["agy", "gemini-mcp", "relay", "new", "   ", "--json"][..],
        &["agy", "gemini-mcp", "relay", "new", "conv-thread", "extra", "--json"][..],
    ] {
        let (code, err) = run_json(home.path(), &config, args);
        assert_eq!(code, 1, "{args:?}: {err}");
        assert_eq!(err["ok"], false, "{args:?}: {err}");
        assert_eq!(err["error"], "usage", "{args:?}: {err}");
    }
}

#[test]
fn cli_relay_on_effort_off_preserve_existing_thread() {
    let home = tempfile::tempdir().unwrap();
    let xdg = home.path().join("xdg-config");
    let state_dir = relay::relay_state_dir(&xdg);
    let config = home.path().join("mcp_config.json");

    let expected_thread = sample_thread();
    let seeded = RelaySessionState {
        enabled: true,
        account: Some("Profile A".to_string()),
        model: Some("m-fast".to_string()),
        effort: Some("low".to_string()),
        thread: Some(expected_thread.clone()),
        updated_at_ms: 1_700_000_000_000,
    };
    relay::write_session_state(&state_dir, "conv-keep", &seeded).unwrap();

    // `relay on` switching model & effort keeps the existing thread tuple.
    let (code, on) = run_json(
        home.path(),
        &config,
        &[
            "agy",
            "gemini-mcp",
            "relay",
            "on",
            "conv-keep",
            "--account",
            "Profile A",
            "--model",
            "m-pro",
            "--effort",
            "medium",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{on}");
    assert_eq!(on["state"]["enabled"], true);
    assert_eq!(on["state"]["model"], "m-pro");
    assert_eq!(on["state"]["effort"], "medium");
    assert_eq!(on["state"]["thread"]["conversationId"], "c_thread123");
    assert_eq!(on["state"]["thread"]["parentRequestId"], "r_req456");
    assert_eq!(on["state"]["thread"]["parentResponseId"], "rc_resp789");

    // `relay effort` keeps the existing thread tuple.
    let (code, eff) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "effort", "conv-keep", "deep", "--json"],
    );
    assert_eq!(code, 0, "{eff}");
    assert_eq!(eff["state"]["effort"], "deep");
    assert_eq!(eff["state"]["thread"]["conversationId"], "c_thread123");

    // `relay off` disables relay while preserving account, model, effort, and thread tuple.
    let (code, off) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "off", "conv-keep", "--json"],
    );
    assert_eq!(code, 0, "{off}");
    assert_eq!(off["state"]["enabled"], false);
    assert_eq!(off["state"]["account"], "Profile A");
    assert_eq!(off["state"]["model"], "m-pro");
    assert_eq!(off["state"]["effort"], "deep");
    assert_eq!(off["state"]["thread"]["conversationId"], "c_thread123");

    let on_disk = relay::read_session_state(&state_dir, "conv-keep")
        .unwrap()
        .expect("state file kept");
    assert_eq!(on_disk.thread, Some(expected_thread));
}

#[test]
fn cli_relay_hook_handles_new_command_and_mentions_thread_and_images() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("mcp_config.json");
    let run_hook = |stdin_payload: &str| run_relay_hook(home.path(), &config, stdin_payload);

    // 1. `/gemini-web-new` when relay is OFF still injects relay context with `enabled=false`.
    let off_new = run_hook(
        r#"{"conversationId":"conv-hook","invocationNum":0,"lastUserInput":"/gemini-web-new"}"#,
    );
    let off_msg = off_new["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("/gemini-web-new context while off");
    assert!(
        off_msg.contains("[TeamProxy Gemini 중계 문맥 | conversation_key=conv-hook | enabled=false"),
        "{off_msg}"
    );
    assert!(
        !off_msg.contains("이 대화는 Gemini 웹 중계 모드가 켜져 있습니다"),
        "{off_msg}"
    );

    // 2. Turn relay ON for `conv-hook`.
    let (code, on) = run_json(
        home.path(),
        &config,
        &[
            "agy",
            "gemini-mcp",
            "relay",
            "on",
            "conv-hook",
            "--account",
            "Profile A",
            "--model",
            "m-pro",
            "--effort",
            "high",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{on}");

    // 3. `/gemini-web-new` and `/gemini-web-new 새 질문` inject slash context without forced relay.
    for input in ["/gemini-web-new", "/gemini-web-new 새 질문"] {
        let payload = json!({
            "conversationId": "conv-hook",
            "invocationNum": 0,
            "lastUserInput": input,
        })
        .to_string();
        let out = run_hook(&payload);
        let msg = out["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap_or_else(|| panic!("{input}: expected slash context: {out}"));
        assert!(
            msg.contains(
                "[TeamProxy Gemini 중계 문맥 | conversation_key=conv-hook | enabled=true | account=Profile A | model=m-pro | effort=high]"
            ),
            "{input}: {msg}"
        );
        assert!(
            !msg.contains("이 대화는 Gemini 웹 중계 모드가 켜져 있습니다"),
            "{input}: must not inject forced relay instruction: {msg}"
        );
    }

    // 4. Normal relayed turn instruction guides forwarding `conversation_key` and `images`.
    let normal = run_hook(
        r#"{"conversationId":"conv-hook","rootConversationId":"conv-hook","invocationNum":0,"lastUserInput":"이 스크린샷 분석해 줘"}"#,
    );
    let msg = normal["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("normal relayed turn instruction");
    assert!(msg.contains("이 대화는 Gemini 웹 중계 모드가 켜져 있습니다"), "{msg}");
    assert!(msg.contains("conversation_key=conv-hook"), "{msg}");
    assert!(msg.contains("같은 Gemini 웹 대화를 이어 가세요"), "{msg}");
    assert!(msg.contains("images") && msg.contains("이미지를 첨부했으면"), "{msg}");
    assert!(msg.contains(&format!("/{BASE_SKILL_NEW}")), "{msg}");
}

// ── Usage surface (MCP & CLI) and quota / overloaded error hints ─────────

fn sample_account_usage(now: i64) -> AccountUsage {
    AccountUsage {
        five_hour: Some(UsageWindow {
            percent_used: UsagePct::from_bps(2_550),
            remaining_credits: Some(745),
            reset_at_ms: Some(now + 2 * 3_600_000),
        }),
        weekly: Some(UsageWindow {
            percent_used: UsagePct::from_bps(125),
            remaining_credits: Some(24_688),
            reset_at_ms: Some(now + 3 * 86_400_000),
        }),
        daily_remaining: Some(18),
        subscription_tier: Some("AI_ULTRA".to_string()),
        disabled_modes: vec![DisabledModeInfo {
            mode_category: "MODE_CATEGORY_PRO".to_string(),
            disabled_thinking_levels: vec!["THINKING_LEVEL_DEEP_THINK".to_string()],
            hosts: vec!["agent".to_string()],
            refill_at_ms: Some(now + 3_600_000),
        }],
        refill_at_ms: Some(now + 3_600_000),
        budget_warning: BudgetWarningLevel::Low,
        fetched_at_ms: now,
        last_error: None,
        quota_limited_until_ms: None,
        quota_limited_scope: None,
        quota_recorded_at_ms: None,
        unresolved_limit_at_ms: None,
        unresolved_limit_signal: None,
    }
}

#[tokio::test]
async fn status_and_models_expose_account_usage_without_leaking_secrets_or_paths() {
    let defs = tool_definitions();
    let status_def = defs
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "gemini_status")
        .unwrap();
    let status_desc = status_def["description"].as_str().unwrap();
    assert!(
        status_desc.contains("사용량") && status_desc.contains("usage"),
        "{status_desc}"
    );
    let models_def = defs
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "gemini_models")
        .unwrap();
    let models_desc = models_def["description"].as_str().unwrap();
    assert!(
        models_desc.contains("가린 이메일")
            && models_desc.contains("사용량")
            && models_desc.contains("usage"),
        "{models_desc}"
    );

    let now = teamproxy_core::config::now_ms();
    let usage = sample_account_usage(now);
    let reg_dir = tempfile::tempdir().unwrap();
    let accounts_path = reg_dir.path().join("usage-secret-dir").join("gemini-web-accounts.json");
    let (hash_a, hash_b, mut reg) = seed_test_accounts(&accounts_path);
    reg.accounts[0].usage = Some(usage.clone());
    AccountsRegistry::write(&accounts_path, &reg).unwrap();
    let hashes = [hash_a.as_str(), hash_b.as_str()];

    // Setup FakeWeb with both public_views and account_usages populated.
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gemini").join("config").join("mcp_config.json");
    let exe = dir.path().join("bin").join("teamproxy");
    registration::register(&config, &exe).unwrap();
    let mut web = FakeWeb::new();
    web.has_registry = true;
    web.accounts = reg.public_views();
    web.account_usages.insert("Profile A".to_string(), usage);
    let service = Arc::new(GeminiService::new(
        Arc::new(web),
        Gate::new(config.clone(), exe.clone()),
        Limits::default(),
    ));

    // 1. `gemini_status` exposes full structured usage and leaks nothing.
    let status_raw = call(&service, "gemini_status", json!({})).await;
    let st = structured(&status_raw);
    assert_eq!(st["has_accounts_registry"], true);
    let acc0_usage = &st["accounts"][0]["usage"];
    assert_eq!(acc0_usage["fiveHour"]["percentUsed"], 25.5);
    assert_eq!(acc0_usage["fiveHour"]["remainingCredits"], 745);
    assert_eq!(acc0_usage["fiveHour"]["resetAtMs"], now + 2 * 3_600_000);
    assert_eq!(acc0_usage["weekly"]["percentUsed"], 1.25);
    assert_eq!(acc0_usage["weekly"]["remainingCredits"], 24_688);
    assert_eq!(acc0_usage["weekly"]["resetAtMs"], now + 3 * 86_400_000);
    assert_eq!(acc0_usage["dailyRemaining"], 18);
    assert_eq!(acc0_usage["subscriptionTier"], "AI_ULTRA");
    assert_eq!(acc0_usage["disabledModes"][0]["modeCategory"], "MODE_CATEGORY_PRO");
    assert_eq!(
        acc0_usage["disabledModes"][0]["disabledThinkingLevels"],
        json!(["THINKING_LEVEL_DEEP_THINK"])
    );
    assert_eq!(acc0_usage["disabledModes"][0]["hosts"], json!(["agent"]));
    assert_eq!(acc0_usage["fetchedAtMs"], now);
    assert!(st["accounts"][1].get("usage").is_none());
    assert_no_account_leaks(&status_raw.to_string(), &accounts_path, &hashes);

    // 2. `gemini_models` exposes `account.usage` for the selected account with zero leaks.
    let models_raw = call(&service, "gemini_models", json!({"account": "Profile A"})).await;
    let models_s = structured(&models_raw);
    assert_eq!(models_s["account"]["profile_id"], "Profile A");
    assert_eq!(models_s["account"]["masked_email"], "al…@example.com");
    let m_usage = &models_s["account"]["usage"];
    assert_eq!(m_usage["fiveHour"]["percentUsed"], 25.5);
    assert_eq!(m_usage["weekly"]["percentUsed"], 1.25);
    assert_eq!(m_usage["dailyRemaining"], 18);
    assert_eq!(m_usage["disabledModes"][0]["modeCategory"], "MODE_CATEGORY_PRO");
    assert_eq!(m_usage["fetchedAtMs"], now);
    assert_no_account_leaks(&models_raw.to_string(), &accounts_path, &hashes);

    // Account without usage omits the field cleanly.
    let models_b = call(&service, "gemini_models", json!({"account": "2"})).await;
    assert!(structured(&models_b)["account"].get("usage").is_none());

    // 3. Real `serve` subprocess reading seeded `accounts.json` surfaces `usage` with zero leaks.
    let home = tempfile::tempdir().unwrap();
    let serve_cfg = home.path().join("mcp_config.json");
    let mut child = cli(home.path(), &serve_cfg, &["agy", "gemini-mcp", "serve"])
        .env(accounts::ACCOUNTS_ENV, &accounts_path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "gemini_status", "arguments": {}}});
        writeln!(stdin, "{req}").unwrap();
    }
    let out = wait_child(child);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_no_account_leaks(&stdout, &accounts_path, &hashes);
    assert_no_account_leaks(&stderr, &accounts_path, &hashes);
    let reply: Value = serde_json::from_str(stdout.trim()).unwrap();
    let live_usage = &reply["result"]["structuredContent"]["accounts"][0]["usage"];
    assert_eq!(live_usage["fiveHour"]["percentUsed"], 25.5);
    assert_eq!(live_usage["weekly"]["percentUsed"], 1.25);
    assert_eq!(live_usage["dailyRemaining"], 18);
    assert_eq!(live_usage["disabledModes"][0]["modeCategory"], "MODE_CATEGORY_PRO");
    assert_eq!(live_usage["fetchedAtMs"], now);
}

#[tokio::test]
async fn task_errors_surface_quota_exhausted_agent_quota_and_overloaded_with_hints() {
    let s = setup();
    let svc = &s.service;

    const EXPECTED_QUOTA_HINT: &str = "계정 사용 한도에 도달했습니다 — 오류 문구의 초기화 시각 이후에 다시 시도하거나 다른 계정을 사용하세요. / Account quota reached: retry after the reset time shown in the error or switch accounts.";

    // 1. General query quota exhausted (`quota_exhausted`).
    let q_start = call(
        svc,
        "gemini_task_start",
        json!({"prompt": "quota_query", "account": "Profile A", "wait_seconds": 25}),
    )
    .await;
    let q = structured(&q_start);
    assert_eq!(q["status"], "failed");
    assert_eq!(q["error"]["type"], "quota_exhausted");
    let q_msg = q["error"]["message"].as_str().unwrap();
    assert!(
        q_msg.contains("한도 도달 · ") && q_msg.contains("(오류 코드 1037)"),
        "{q_msg}"
    );
    assert_eq!(q["hint"], EXPECTED_QUOTA_HINT);
    assert_eq!(q["mode"], "agent");
    assert_eq!(q["account"]["profile_id"], "Profile A");

    let q_poll = call(svc, "gemini_task_status", json!({"task_id": q["task_id"]})).await;
    let qp = structured(&q_poll);
    assert_eq!(qp["error"]["type"], "quota_exhausted");
    assert_eq!(qp["error"]["message"], q_msg);
    assert_eq!(qp["hint"], EXPECTED_QUOTA_HINT);

    // 2. Remy agent quota exhausted (`agent_quota_exhausted`).
    let a_start = call(
        svc,
        "gemini_task_start",
        json!({"prompt": "quota_agent", "account": "Profile A", "wait_seconds": 25}),
    )
    .await;
    let a = structured(&a_start);
    assert_eq!(a["status"], "failed");
    assert_eq!(a["error"]["type"], "agent_quota_exhausted");
    let a_msg = a["error"]["message"].as_str().unwrap();
    assert!(
        a_msg.contains("에이전트(Remy) 한도 도달 · ") && a_msg.contains("(오류 코드 1173)"),
        "{a_msg}"
    );
    assert_eq!(a["hint"], EXPECTED_QUOTA_HINT);

    let a_poll = call(svc, "gemini_task_status", json!({"task_id": a["task_id"]})).await;
    let ap = structured(&a_poll);
    assert_eq!(ap["error"]["type"], "agent_quota_exhausted");
    assert_eq!(ap["error"]["message"], a_msg);
    assert_eq!(ap["hint"], EXPECTED_QUOTA_HINT);

    // 3. Transient capacity overload (`overloaded`).
    let o_start = call(
        svc,
        "gemini_task_start",
        json!({"prompt": "overloaded", "account": "2", "wait_seconds": 25}),
    )
    .await;
    let o = structured(&o_start);
    assert_eq!(o["status"], "failed");
    assert_eq!(o["error"]["type"], "overloaded");
    let o_msg = o["error"]["message"].as_str().unwrap();
    assert!(
        o_msg.contains("일시 과부하 상태입니다") && o_msg.contains("(오류 코드 1088)"),
        "{o_msg}"
    );
    let o_hint = o["hint"].as_str().expect("overloaded hint");
    assert!(
        o_hint.contains("과부하") && o_hint.contains("temporarily overloaded"),
        "{o_hint}"
    );
    assert_eq!(o["mode"], "chat");
    assert_eq!(o["account"]["profile_id"], "Profile B");

    let o_poll = call(svc, "gemini_task_status", json!({"task_id": o["task_id"]})).await;
    let op = structured(&o_poll);
    assert_eq!(op["error"]["type"], "overloaded");
    assert_eq!(op["error"]["message"], o_msg);
    assert_eq!(op["hint"], o_hint);
}

#[test]
fn cli_accounts_list_surfaces_usage_and_accounts_usage_help_and_errors() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("mcp_config.json");
    let accounts_path = home.path().join("usage-cli-secret").join("gemini-web-accounts.json");
    let real_bin = std::fs::canonicalize(bin()).unwrap();

    // 1. `gemini-mcp --help` and `accounts usage --help` advertise `usage [<계정>]`.
    for args in [
        &["agy", "gemini-mcp", "--help"][..],
        &["agy", "gemini-mcp", "accounts", "usage", "--help"][..],
    ] {
        let (code, stdout, stderr) = run_text(home.path(), &config, args);
        assert_eq!(code, 0, "{args:?}: stderr={stderr}");
        assert!(stdout.contains("usage [<계정>]"), "{args:?}: {stdout}");
        assert!(stdout.contains("사용량 조회"), "{args:?}: {stdout}");
    }

    // 2. Missing EGO browser -> `ego_unavailable` error.
    let (code, no_ego) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "accounts", "usage", "--json"],
    );
    assert_eq!(code, 1, "{no_ego}");
    assert_eq!(no_ego["ok"], false);
    assert_eq!(no_ego["error"], "ego_unavailable");

    // 3. Too many arguments -> `usage` error with updated ACCOUNTS_USAGE.
    let (code, extra_args) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "accounts", "usage", "ProfileA", "extra", "--json"],
    );
    assert_eq!(code, 1, "{extra_args}");
    assert_eq!(extra_args["ok"], false);
    assert_eq!(extra_args["error"], "usage");
    assert!(
        extra_args["message"]
            .as_str()
            .unwrap()
            .contains("usage [<계정>]"),
        "{extra_args}"
    );

    // 4. Missing registry (with a runnable dummy EGO path so `discover()` reaches `read()`):
    //    both JSON and text fail cleanly with `account_not_found` and never leak the path.
    let run_with_dummy_ego = |args: &[&str]| -> (i32, String, String) {
        let out = wait_child(
            cli(home.path(), &config, args)
                .env(accounts::ACCOUNTS_ENV, &accounts_path)
                .env(teamproxy_platform::EGO_BROWSER_ENV, &real_bin)
                .spawn()
                .unwrap(),
        );
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let (code, out, err) =
        run_with_dummy_ego(&["agy", "gemini-mcp", "accounts", "usage", "--json"]);
    assert_eq!(code, 1, "stdout={out} stderr={err}");
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"], "account_not_found");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("등록된 Gemini 웹 계정이 없습니다"),
        "{v}"
    );
    assert_no_account_leaks(&out, &accounts_path, &[]);
    assert_no_account_leaks(&err, &accounts_path, &[]);

    let (code, out, err) = run_with_dummy_ego(&["agy", "gemini-mcp", "accounts", "usage"]);
    assert_eq!(code, 1, "stdout={out} stderr={err}");
    assert!(err.contains("등록된 Gemini 웹 계정이 없습니다"), "{err}");
    assert_no_account_leaks(&out, &accounts_path, &[]);
    assert_no_account_leaks(&err, &accounts_path, &[]);

    // 5. Seed accounts without usage: `accounts list` keeps single-line format without `사용량:`.
    let (hash_a, hash_b, mut reg) = seed_test_accounts(&accounts_path);
    let hashes = [hash_a.as_str(), hash_b.as_str()];
    let (code, list_no_usage, err) = {
        let out = wait_child(
            cli(home.path(), &config, &["agy", "gemini-mcp", "accounts", "list"])
                .env(accounts::ACCOUNTS_ENV, &accounts_path)
                .spawn()
                .unwrap(),
        );
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    assert_eq!(code, 0, "stderr={err}");
    assert!(
        !list_no_usage.contains("사용량:"),
        "accounts without usage must keep single-line format: {list_no_usage}"
    );
    assert_no_account_leaks(&list_no_usage, &accounts_path, &hashes);

    // 6. Seed usage on Profile A only: `accounts list` (text & JSON) surfaces usage with zero leaks.
    let now = teamproxy_core::config::now_ms();
    reg.accounts[0].usage = Some(sample_account_usage(now));
    AccountsRegistry::write(&accounts_path, &reg).unwrap();

    let (code, list_txt, list_err) = {
        let out = wait_child(
            cli(home.path(), &config, &["agy", "gemini-mcp", "accounts", "list"])
                .env(accounts::ACCOUNTS_ENV, &accounts_path)
                .spawn()
                .unwrap(),
        );
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    assert_eq!(code, 0, "stderr={list_err}");
    assert_eq!(
        list_txt.matches("  사용량: ").count(),
        1,
        "only Profile A has usage: {list_txt}"
    );
    assert!(
        list_txt.contains("5시간 25.5%")
            && list_txt.contains("주간 1.25%")
            && list_txt.contains("일일 남음 18회")
            && list_txt.contains("잠긴 모드:")
            && list_txt.contains("확인 "),
        "{list_txt}"
    );
    assert_no_account_leaks(&list_txt, &accounts_path, &hashes);
    assert_no_account_leaks(&list_err, &accounts_path, &hashes);

    let (code, list_json_out, list_json_err) = {
        let out = wait_child(
            cli(
                home.path(),
                &config,
                &["agy", "gemini-mcp", "accounts", "list", "--json"],
            )
            .env(accounts::ACCOUNTS_ENV, &accounts_path)
            .spawn()
            .unwrap(),
        );
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    assert_eq!(code, 0, "stderr={list_json_err}");
    let listed: Value = serde_json::from_str(list_json_out.trim()).unwrap();
    assert_eq!(listed["ok"], true);
    assert_eq!(listed["has_registry"], true);
    assert_eq!(listed["accounts"][0]["usage"]["fiveHour"]["percentUsed"], 25.5);
    assert_eq!(listed["accounts"][0]["usage"]["weekly"]["percentUsed"], 1.25);
    assert_eq!(listed["accounts"][0]["usage"]["dailyRemaining"], 18);
    assert_eq!(
        listed["accounts"][0]["usage"]["disabledModes"][0]["modeCategory"],
        "MODE_CATEGORY_PRO"
    );
    assert_eq!(listed["accounts"][0]["usage"]["fetchedAtMs"], now);
    assert!(listed["accounts"][1].get("usage").is_none());
    assert_no_account_leaks(&list_json_out, &accounts_path, &hashes);
    assert_no_account_leaks(&list_json_err, &accounts_path, &hashes);

    // 7. Unknown account selector on `accounts usage` fails with `account_not_found` and zero leaks.
    let (code, out, err) = run_with_dummy_ego(&[
        "agy",
        "gemini-mcp",
        "accounts",
        "usage",
        "NoSuchProfile",
        "--json",
    ]);
    assert_eq!(code, 1, "stdout={out} stderr={err}");
    let missing: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(missing["ok"], false);
    assert_eq!(missing["error"], "account_not_found");
    assert_no_account_leaks(&out, &accounts_path, &hashes);
    assert_no_account_leaks(&err, &accounts_path, &hashes);

    // 8. Broken registry JSON on `accounts usage` fails without leaking the file path.
    std::fs::write(&accounts_path, "{broken").unwrap();
    let (code, out, err) =
        run_with_dummy_ego(&["agy", "gemini-mcp", "accounts", "usage", "--json"]);
    assert_eq!(code, 1, "stdout={out} stderr={err}");
    let broken: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(broken["ok"], false);
    assert_eq!(broken["error"], "needs_user");
    assert_no_account_leaks(&out, &accounts_path, &hashes);
    assert_no_account_leaks(&err, &accounts_path, &hashes);
    assert!(
        !out.contains("usage-cli-secret") && !err.contains("usage-cli-secret"),
        "registry folder path leaked: stdout={out} stderr={err}"
    );
}

#[test]
fn cli_relay_default_on_replaces_options_and_corrupt_default_guides_recovery() {
    let home = tempfile::tempdir().unwrap();
    let xdg = home.path().join("xdg-config");
    let config = home.path().join("mcp_config.json");
    let default_path = relay::relay_default_path(&xdg);

    // 1. Seed all three options, then confirm no-flag `relay default on` preserves them.
    let (code, seeded) = run_json(
        home.path(),
        &config,
        &[
            "agy",
            "gemini-mcp",
            "relay",
            "default",
            "on",
            "--account",
            "Profile A",
            "--model",
            "m-pro",
            "--effort",
            "deep",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{seeded}");
    let (code, off) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "default", "off", "--json"],
    );
    assert_eq!(code, 0, "{off}");
    let (code, kept) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "default", "on", "--json"],
    );
    assert_eq!(code, 0, "{kept}");
    assert_eq!(kept["state"]["enabled"], true);
    assert_eq!(kept["state"]["account"], "Profile A");
    assert_eq!(kept["state"]["model"], "m-pro");
    assert_eq!(kept["state"]["effort"], "deep");

    // 2. Passing any single flag replaces all three (matching per-conversation `relay on`).
    let (code, replaced) = run_json(
        home.path(),
        &config,
        &[
            "agy",
            "gemini-mcp",
            "relay",
            "default",
            "on",
            "--model",
            "m-chat",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{replaced}");
    assert_eq!(replaced["state"]["enabled"], true);
    assert!(replaced["state"]["account"].is_null(), "{replaced}");
    assert_eq!(replaced["state"]["model"], "m-chat");
    assert!(replaced["state"]["effort"].is_null(), "{replaced}");

    // Passing `--effort auto` resets account & model to auto/default as well.
    let (code, auto_reset) = run_json(
        home.path(),
        &config,
        &[
            "agy",
            "gemini-mcp",
            "relay",
            "default",
            "on",
            "--effort",
            "auto",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{auto_reset}");
    assert!(auto_reset["state"]["account"].is_null(), "{auto_reset}");
    assert!(auto_reset["state"]["model"].is_null(), "{auto_reset}");
    assert_eq!(auto_reset["state"]["effort"], "auto");

    // 3. Corrupted default file error names the relative path and recovery guidance (no absolute path).
    std::fs::write(&default_path, "{broken default json").unwrap();
    let (code, st_err) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "default", "status", "--json"],
    );
    assert_eq!(code, 1, "{st_err}");
    let msg = st_err["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("teamproxy/gemini-relay-default.json")
            && msg.contains("삭제")
            && msg.contains("relay default"),
        "unexpected corrupt default message: {st_err}"
    );
    assert!(
        !msg.contains(&xdg.display().to_string()),
        "must not leak absolute config path: {st_err}"
    );

    let (code, rs_json) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "status", "--json"],
    );
    assert_eq!(code, 0, "{rs_json}");
    let def_err = rs_json["default_error"].as_str().unwrap_or("");
    assert!(
        def_err.contains("teamproxy/gemini-relay-default.json")
            && def_err.contains("삭제")
            && def_err.contains("relay default"),
        "relay status default_error must guide recovery: {rs_json}"
    );

    // 4. Removing the broken file and running `relay default on` recovers cleanly with all auto.
    std::fs::remove_file(&default_path).unwrap();
    let (code, recovered) = run_json(
        home.path(),
        &config,
        &["agy", "gemini-mcp", "relay", "default", "on", "--json"],
    );
    assert_eq!(code, 0, "{recovered}");
    assert_eq!(recovered["state"]["enabled"], true);
    assert!(recovered["state"]["account"].is_null(), "{recovered}");
    assert!(recovered["state"]["model"].is_null(), "{recovered}");
    assert!(recovered["state"]["effort"].is_null(), "{recovered}");
}

/// #98 audit atq9pwf 중간 2: an account moved behind the healthy ones stays visibly marked in
/// `accounts list` (text and `--json`) even after a refresh reported it `Ready`.
#[test]
fn cli_accounts_list_shows_auto_select_mark_even_when_status_is_ready() {
    use teamproxy_core::gemini_mcp::usage::UnresolvedLimitSignal;

    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("mcp_config.json");
    let accounts_path = home.path().join("mark-cli").join("gemini-web-accounts.json");
    let (hash_a, hash_b, mut reg) = seed_test_accounts(&accounts_path);
    let now = teamproxy_core::config::now_ms();
    let mut usage = sample_account_usage(now);
    usage.unresolved_limit_at_ms = Some(now - 60_000);
    usage.unresolved_limit_signal = Some(UnresolvedLimitSignal::Unknown);
    reg.accounts[0].status = AccountHealth::Ready;
    reg.accounts[0].status_reason = String::new();
    reg.accounts[0].usage = Some(usage);
    AccountsRegistry::write(&accounts_path, &reg).unwrap();

    let run = |args: &[&str]| -> (i32, String, String) {
        let out = wait_child(
            cli(home.path(), &config, args)
                .env(accounts::ACCOUNTS_ENV, &accounts_path)
                .spawn()
                .unwrap(),
        );
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let (code, text, err) = run(&["agy", "gemini-mcp", "accounts", "list"]);
    assert_eq!(code, 0, "stderr={err}");
    assert_eq!(text.matches("자동 선택에서 뒤로 밀림").count(), 1, "{text}");
    assert!(text.contains("끄고 켜면 풀림") && text.contains("원인 미확인"), "{text}");
    assert_no_account_leaks(&text, &accounts_path, &[&hash_a, &hash_b]);

    let (code, out, err) = run(&["agy", "gemini-mcp", "accounts", "list", "--json"]);
    assert_eq!(code, 0, "stderr={err}");
    let listed: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(listed["accounts"][0]["status"], "ready");
    assert_eq!(listed["accounts"][0]["status_reason"], "");
    let note = listed["accounts"][0]["auto_select_note"].as_str().unwrap_or("");
    assert!(note.contains("자동 선택에서 뒤로 밀림"), "{listed}");
    assert!(listed["accounts"][1].get("auto_select_note").is_none(), "{listed}");
}
