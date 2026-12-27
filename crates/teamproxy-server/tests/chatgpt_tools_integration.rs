//! End to end over a loopback fake of OpenAI's Secure MCP Tunnel: ChatGPT looks at the allowed
//! folders through the `teamcodex` server, and everything outside the rules is refused. Also:
//! nothing left on disk by the removed Dot mode changes where Codex requests go.

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use teamproxy_core::chatgpt_tools::access::Deny;
use teamproxy_core::chatgpt_tools::mcp::{Origin, ToolsMcpServer};
use teamproxy_core::chatgpt_tools::tasks::{self, Runtime, Tasks};
use teamproxy_core::chatgpt_tools::{audit, config, owner};
use teamproxy_core::config::{now_ms, AccountConfig, PoolKind, TeamProxyConfig};
use teamproxy_server::start_proxy_server;
use teamproxy_server::upgrade_watcher::UpgradeHost;
use teamproxy_testkit::{wait_until, wait_until_async, within, HANG_GUARD};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

struct Loopback {
    port: u16,
    shut_tx: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
}

impl Loopback {
    /// Serve `answer(request) -> (status, JSON body)` until [`Loopback::stop`].
    async fn serve<F, Fut>(answer: F) -> Self
    where
        F: Fn(Request<Bytes>) -> Fut + Clone + Send + Sync + 'static,
        Fut: std::future::Future<Output = (StatusCode, Value)> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (shut_tx, mut shut_rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            loop {
                let stream = tokio::select! {
                    _ = shut_rx.changed() => break,
                    got = listener.accept() => got.unwrap().0,
                };
                let answer = answer.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                        let answer = answer.clone();
                        async move {
                            let (head, body) = req.into_parts();
                            let body = body.collect().await.unwrap().to_bytes();
                            let (status, reply) = answer(Request::from_parts(head, body)).await;
                            let reply = if reply.is_null() { Bytes::new() } else { Bytes::from(reply.to_string()) };
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(status)
                                    .header("content-type", "application/json")
                                    .body(Full::new(reply))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
                });
            }
        });
        Self { port, shut_tx, handle }
    }

    async fn stop(self) {
        let _ = self.shut_tx.send(true);
        within("loopback server stop", self.handle).await.unwrap();
    }
}

/// A Codex upstream that counts the model requests it gets — not the usage poll the server sends on
/// its own after one, whenever that arrives.
async fn fake_codex(hits: Arc<AtomicUsize>) -> Loopback {
    Loopback::serve(move |req| {
        let hits = hits.clone();
        async move {
            if req.uri().path().ends_with("/responses") {
                hits.fetch_add(1, Ordering::SeqCst);
            }
            (StatusCode::OK, json!({ "id": "r1", "object": "response", "status": "completed", "output_text": "FROM_CODEX_UPSTREAM" }))
        }
    })
    .await
}

fn codex_config(upstream_port: u16, state_dir: &Path) -> TeamProxyConfig {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
    cfg.proxy.host = Some("127.0.0.1".into());
    cfg.proxy.port = 0;
    cfg.warmup_interval_ms = Some(0);
    cfg.upstream = Some(format!("http://127.0.0.1:{upstream_port}/backend-api/codex"));
    cfg.extra.insert("dotDir".into(), Value::String(state_dir.to_string_lossy().into_owned()));
    cfg.accounts.push(AccountConfig {
        name: "codex-1".into(),
        account_type: "oauth".into(),
        provider: Some("codex".into()),
        access_token: Some("tok-codex-1".into()),
        refresh_token: Some("rt-1".into()),
        account_id: Some("acct-1".into()),
        expires_at: Some(now_ms() + 3_600_000),
        enabled: Some(true),
        ..Default::default()
    });
    cfg
}

/// The fake tunnel's end of the line: hands commands to whoever polls and collects the answers.
struct FakeTunnel {
    server: Loopback,
    commands: mpsc::UnboundedSender<Value>,
    answers: mpsc::UnboundedReceiver<Value>,
    polls: Arc<AtomicUsize>,
    next: usize,
}

const TUNNEL_ID: &str = "tunnel_e2e";
const TUNNEL_KEY: &str = "sk-e2e-tunnel-key";

impl FakeTunnel {
    async fn start() -> Self {
        let (commands, waiting) = mpsc::unbounded_channel::<Value>();
        let waiting = Arc::new(tokio::sync::Mutex::new(waiting));
        let (tx, answers) = mpsc::unbounded_channel();
        let polls = Arc::new(AtomicUsize::new(0));
        let seen = polls.clone();
        let server = Loopback::serve(move |req: Request<Bytes>| {
            let (waiting, tx, seen) = (waiting.clone(), tx.clone(), seen.clone());
            async move {
                assert_eq!(req.headers()["authorization"], format!("Bearer {TUNNEL_KEY}"));
                let path = req.uri().path().to_string();
                if path == format!("/v1/tunnels/{TUNNEL_ID}/response") {
                    let answer: Value = serde_json::from_slice(req.body()).unwrap();
                    // Refused as OpenAI's own fake server does: a notification is acknowledged,
                    // everything else is answered with a result or error.
                    let wanted = if answer["resp_json"].is_null() { "notify_ack" } else { "jsonrpc_response" };
                    if answer["resp_type"] != wanted {
                        return (StatusCode::BAD_REQUEST, Value::Null);
                    }
                    let _ = tx.send(answer);
                    return (StatusCode::OK, Value::Null);
                }
                assert_eq!(path, format!("/v1/tunnels/{TUNNEL_ID}/poll"));
                seen.fetch_add(1, Ordering::SeqCst);
                let next = waiting.lock().await.recv().await.unwrap();
                (StatusCode::OK, json!({ "commands": [next] }))
            }
        })
        .await;
        Self { server, commands, answers, polls, next: 0 }
    }

    /// Call a tool as ChatGPT would and wait for its MCP result. `headers` go beside the message.
    async fn call_with(&mut self, meta: Value, headers: Value, tool: &str, args: Value) -> Value {
        self.next += 1;
        let id = format!("req_{}", self.next);
        self.commands
            .send(json!({
                "request_id": id, "command_type": "jsonrpc", "channel": "main", "response_timeout": "120s",
                "headers": headers,
                "jsonrpc": {
                    "jsonrpc": "2.0", "id": self.next, "method": "tools/call",
                    "params": { "name": tool, "arguments": args, "_meta": meta }
                }
            }))
            .unwrap();
        let mut answer = within("the tool's answer", self.answers.recv()).await.unwrap();
        assert_eq!((answer["request_id"].as_str(), answer["resp_code"].as_u64()), (Some(id.as_str()), Some(200)));
        answer["resp_json"]["result"].take()
    }

    async fn call(&mut self, subject: &str, tool: &str, args: Value) -> Value {
        self.call_with(json!({ "openai/subject": subject }), Value::Null, tool, args).await
    }

    /// An allowed call's data.
    async fn allowed(&mut self, tool: &str, args: Value) -> Value {
        let mut result = self.call(OWNER, tool, args.clone()).await;
        assert_eq!(result["isError"], false, "{tool} {args}: {result}");
        assert_eq!(result["content"][0]["text"], result["structuredContent"].to_string());
        result["structuredContent"].take()
    }

    async fn refused(&mut self, tool: &str, args: Value, why: Deny) {
        let result = self.call(OWNER, tool, args.clone()).await;
        assert_refused(&result, why, &format!("{tool} {args}"));
    }
}

fn assert_refused(result: &Value, why: Deny, what: &str) {
    assert_eq!(result["isError"], true, "{what}: {result}");
    assert_eq!(result["content"], json!([{ "type": "text", "text": why.message() }]), "{what}");
    assert!(result.get("structuredContent").is_none(), "{what}");
}

const OWNER: &str = "user-owner";
const OUTSIDE_TEXT: &str = "OUTSIDE_SECRET_TEXT";

fn run(program: &str, args: &[&str], dir: &Path) {
    let status = std::process::Command::new(program).args(args).current_dir(dir).status().unwrap();
    assert!(status.success(), "{program} {args:?}");
}

/// Links are made with `ln`, so what needs them is only tried where that is.
fn posix() -> bool {
    teamproxy_platform::current_os_installer_kind() == teamproxy_platform::InstallerKind::PosixShell
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A repository with one of everything the rules are about.
fn sample_repo(root: &Path) -> PathBuf {
    let repo = root.join("app");
    write(&root.join("outside.txt"), OUTSIDE_TEXT);
    write(&root.join("outside-dir/inner.txt"), OUTSIDE_TEXT);
    write(&repo.join("src/main.rs"), "fn main() {\n    let token = read_token();\n    // --upload-pack=touch pwned\n}\n");
    write(&repo.join("dir/inner.txt"), "inside\n");
    write(&repo.join("swap.txt"), "inside\n");
    let big: String = (1..=1000).map(|n| format!("row {n}\n")).collect();
    write(&repo.join("big.txt"), &big);
    write(&repo.join("leak.txt"), &format!("key = \"ghp_{}\"\nend\n", "a1B2c3D4".repeat(5)));
    write(&repo.join("certs/server.pem"), "PEM_BODY_TEXT\n");
    write(&repo.join("prod.env"), "PROD_ENV_TEXT\n");
    write(&repo.join(".gitignore"), "ignored.txt\n");
    write(&repo.join("ignored.txt"), "IGNORED_TEXT\n");
    write(&repo.join("image.bin"), "a\0b");
    run("git", &["init", "-q"], &repo);
    if posix() {
        run("ln", &["-s", "../outside.txt", "link.txt"], &repo);
    }
    run("git", &["add", "."], &repo);
    let commit = "1111111111111111111111111111111111111111";
    run("git", &["update-index", "--add", "--cacheinfo", &format!("160000,{commit},sub")], &repo);
    write(&repo.join("sub/file.txt"), "SUBMODULE_TEXT\n");
    write(&repo.join("untracked.txt"), "UNTRACKED_TEXT\n");
    // What the repository's own config asks git to run must never run.
    run("git", &["config", "core.fsmonitor", "touch fsmonitor-ran"], &repo);
    repo
}

/// Settings as the CLI leaves them after `setup`, `folders add` and `on`.
async fn set_up(state: &Path, repo: &Path, tunnel_port: u16) {
    config::set_tunnel_id(state, TUNNEL_ID).unwrap();
    config::set_api_key(state, TUNNEL_KEY).unwrap();
    config::update(state, |cfg| {
        cfg.control_plane_base_url = Some(format!("http://127.0.0.1:{tunnel_port}"));
        Ok(())
    })
    .unwrap();
    assert_eq!(config::add_folder(state, repo).await.unwrap().name, "app");
    config::set_enabled(state, true).unwrap();
}

struct World {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
    state: PathBuf,
}

fn world() -> World {
    let tmp = tempfile::tempdir().unwrap();
    let root = teamproxy_platform::strip_windows_verbatim(&std::fs::canonicalize(tmp.path()).unwrap());
    World { repo: sample_repo(&root), state: root.join("codex-dot"), root, _tmp: tmp }
}

/// ChatGPT, the tunnel, the `teamcodex` server and a repository, all the way through.
#[tokio::test]
async fn chatgpt_reads_only_what_the_rules_allow_through_the_tunnel() {
    let w = world();
    let mut chat = FakeTunnel::start().await;
    set_up(&w.state, &w.repo, chat.server.port).await;
    let cfg = codex_config(chat.server.port, &w.state);
    let key = cfg.proxy.api_key.clone().unwrap_or_default();
    let proxy = start_proxy_server(cfg, Some(w.root.join("teamcodex.json")), false).await.unwrap();

    // A connection begins with `initialize` and the notification behind it.
    for (id, rpc) in [
        ("hello", json!({ "jsonrpc": "2.0", "id": "h", "method": "initialize", "params": { "protocolVersion": "2025-06-18" } })),
        ("ready", json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })),
    ] {
        chat.commands.send(json!({ "request_id": id, "command_type": "jsonrpc", "jsonrpc": rpc })).unwrap();
        let answer = within("the start of the connection", chat.answers.recv()).await.unwrap();
        assert_eq!(answer["request_id"], id);
        assert_eq!(answer["resp_json"]["result"]["protocolVersion"].as_str(), (id == "hello").then_some("2025-06-18"));
    }

    // Who may call: nobody before pairing, then only the first identified caller.
    let projects = json!({});
    assert_refused(&chat.call(OWNER, "projects", projects.clone()).await, Deny::NoOwner, "before pairing");
    owner::open_pairing(&w.state).unwrap();
    let nobody = chat.call_with(json!({}), Value::Null, "projects", projects.clone()).await;
    assert_refused(&nobody, Deny::NoIdentity, "no identifier");
    let two = json!({ "openai-subject": ["someone-else"] });
    let mixed = chat.call_with(json!({ "openai/subject": OWNER }), two, "projects", projects.clone()).await;
    assert_refused(&mixed, Deny::IdentityConflict, "two identifiers");
    assert_eq!(chat.allowed("projects", projects.clone()).await, json!({ "projects": [{ "name": "app" }] }));
    assert_refused(&chat.call("someone-else", "projects", projects.clone()).await, Deny::NotOwner, "another account");
    let by_header = json!({ "OpenAI-Subject": [OWNER] });
    assert_eq!(chat.call_with(json!({}), by_header, "projects", projects.clone()).await["isError"], false);

    // Reading: pages join up, source code is untouched, token shapes are hidden.
    let read = |path: &str| json!({ "project": "app", "path": path });
    let main = chat.allowed("read_file", read("src/main.rs")).await;
    assert!(main["text"].as_str().unwrap().contains("let token = read_token();"), "{main}");
    let first = chat.allowed("read_file", read("big.txt")).await;
    assert_eq!((first["lines"].as_u64(), first["next_offset"].as_u64()), (Some(400), Some(401)));
    assert_eq!((first["truncated"].as_bool(), first["total_lines"].as_u64()), (Some(true), Some(1000)));
    let rest = json!({ "project": "app", "path": "big.txt", "offset": 401, "limit": 2000 });
    let rest = chat.allowed("read_file", rest).await;
    assert_eq!((rest["truncated"].as_bool(), rest["next_offset"].as_u64()), (Some(false), None));
    let joined = format!("{}{}", first["text"].as_str().unwrap(), rest["text"].as_str().unwrap());
    assert_eq!(joined, std::fs::read_to_string(w.repo.join("big.txt")).unwrap());
    let leak = chat.allowed("read_file", read("leak.txt")).await;
    assert_eq!(leak["text"], "key = \"[가림:비밀값]\"\nend\n");
    assert_eq!((&leak["hidden"], &main["hidden"]), (&json!(true), &json!(false)));

    // Everything outside the rules.
    for (path, why) in [
        ("/etc/hosts", Deny::AbsolutePath),
        ("../outside.txt", Deny::ParentPath),
        ("src/../../outside.txt", Deny::ParentPath),
        (".git/config", Deny::GitInternal),
        ("certs/server.pem", Deny::SecretFile),
        ("prod.env", Deny::SecretFile),
        ("ignored.txt", Deny::NotTracked),
        ("untracked.txt", Deny::NotTracked),
        ("nothing.txt", Deny::NotTracked),
        ("SRC/main.rs", Deny::NotTracked),
        ("src", Deny::NotTracked),
        ("sub", Deny::Submodule),
        ("sub/file.txt", Deny::Submodule),
        ("image.bin", Deny::Binary),
    ] {
        chat.refused("read_file", read(path), why).await;
    }
    let outside = w.root.to_string_lossy().into_owned();
    for project in ["other", "", outside.as_str()] {
        chat.refused("read_file", json!({ "project": project, "path": "big.txt" }), Deny::UnknownProject).await;
    }
    for args in [
        json!({ "project": "app" }),
        json!({ "project": "app", "path": "big.txt", "offset": 0 }),
        json!({ "project": "app", "path": "big.txt", "limit": 2001 }),
        json!({ "project": "app", "path": "big.txt", "root": "/" }),
        json!([]),
    ] {
        chat.refused("read_file", args, Deny::BadArguments).await;
    }
    chat.refused("write_file", read("big.txt"), Deny::UnknownTool).await;

    // Searching: text that looks like an option is only text, and nothing refused is found.
    let search = |query: &str| json!({ "project": "app", "query": query });
    let found = chat.allowed("search", search("--upload-pack=touch pwned")).await;
    assert_eq!(found["matches"], json!([{ "path": "src/main.rs", "line": 3, "text": "    // --upload-pack=touch pwned", "cut": false, "hidden": false }]));
    assert_eq!(chat.allowed("search", search("key = ")).await["matches"][0]["hidden"], true);
    assert_eq!(found["truncated"], false);
    assert!(!w.repo.join("pwned").exists() && !w.repo.join("fsmonitor-ran").exists());
    for hidden in ["PEM_BODY_TEXT", "PROD_ENV_TEXT", "IGNORED_TEXT", "UNTRACKED_TEXT", "SUBMODULE_TEXT", "ghp_a1B2", OUTSIDE_TEXT] {
        assert_eq!(chat.allowed("search", search(hidden)).await["matches"], json!([]), "{hidden}");
    }
    let few = chat.allowed("search", json!({ "project": "app", "query": "ROW", "path_glob": "*.txt", "max_results": 3 })).await;
    assert_eq!((few["matches"].as_array().unwrap().len(), few["truncated"].as_bool()), (3, Some(true)));
    assert_eq!(chat.allowed("search", search("MAIN.rs")).await["paths"], json!(["src/main.rs"]));

    // Swapped after git recorded them: a file, and a folder on the way to one.
    if posix() {
        chat.refused("read_file", read("link.txt"), Deny::Link).await;
        std::fs::remove_file(w.repo.join("swap.txt")).unwrap();
        run("ln", &["-s", "../outside.txt", "swap.txt"], &w.repo);
        std::fs::remove_dir_all(w.repo.join("dir")).unwrap();
        run("ln", &["-s", "../outside-dir", "dir"], &w.repo);
        chat.refused("read_file", read("swap.txt"), Deny::Link).await;
        chat.refused("read_file", read("dir/inner.txt"), Deny::Link).await;
        assert_eq!(chat.allowed("search", search(OUTSIDE_TEXT)).await["matches"], json!([]));
    }

    // The status names no secret, and is not for other computers.
    let status = |remote: bool| {
        let mut req = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{}/teamproxy/chatgpt-tools/status", proxy.port))
            .header("x-api-key", &key);
        if remote {
            req = req.header("tailscale-user-login", "someone@example.com");
        }
        async move { within("status", req.send()).await.unwrap() }
    };
    let seen = within("status body", status(false).await.text()).await.unwrap();
    assert!(seen.contains("\"connected\":true") && !seen.contains(TUNNEL_ID) && !seen.contains(TUNNEL_KEY), "{seen}");
    assert!(!status(true).await.status().is_success());

    // The log: every call, without what was read, searched for, or who asked.
    let log = std::fs::read_to_string(audit::log_path(&w.state)).unwrap();
    assert_eq!(log.lines().count(), chat.next);
    for private in ["upload-pack", "PEM_BODY", OWNER, "someone-else", "row 1", outside.as_str()] {
        assert!(!log.contains(private), "{private}");
    }
    let last_refusals = audit::recent(&w.state, usize::MAX).unwrap();
    assert!(last_refusals.iter().any(|e| e.path.as_deref() == Some("prod.env") && e.reason.as_deref() == Some("secret_file")));
    assert_ne!(teamproxy_platform::file_is_private(&audit::log_path(&w.state)), Some(false));

    // Off: the poller goes away and stays away; on again: a new one comes.
    let running = |want: bool| {
        let status = &status;
        wait_until_async("the poller to follow the switch", move || async move {
            let st: Value = status(false).await.json().await.unwrap();
            st["running"] == want
        })
    };
    config::set_enabled(&w.state, false).unwrap();
    running(false).await;
    let polls = chat.polls.load(Ordering::SeqCst);
    config::set_enabled(&w.state, true).unwrap();
    running(true).await;
    assert_eq!(chat.allowed("projects", projects.clone()).await["projects"][0]["name"], "app");
    assert!(chat.polls.load(Ordering::SeqCst) > polls);
    write(&w.state.join("config.json"), "{ broken");
    running(false).await;

    proxy.shutdown(HANG_GUARD).await;
    chat.server.stop().await;
}

/// Handed-over work is quiet for minutes, with no request in flight: the server must not take
/// that for its chance to hand over to a new version, nor start work once it does.
#[tokio::test]
async fn no_upgrade_comes_between_a_task_and_its_end() {
    if !posix() {
        return;
    }
    let w = world();
    let fake = w.root.join("fake");
    let codex = r#"#!/bin/sh
D=$(dirname "$0")
case " $* " in *" sandbox "*) while [ "$1" != -- ]; do shift; done; cat "$6"; exit 0 ;; esac
cat > /dev/null
mkfifo "$D/gate" && cat "$D/gate"
echo '{"type":"turn.completed"}'
"#;
    write(&fake.join("codex.src"), codex);
    run("install", &["-m", "755", "codex.src", "codex"], &fake);
    std::env::set_var("TEAMCODEX_CODEX_BIN", fake.join("codex"));

    let mut chat = FakeTunnel::start().await;
    set_up(&w.state, &w.repo, chat.server.port).await;
    config::set_tasks_enabled(&w.state, true).unwrap();
    owner::open_pairing(&w.state).unwrap();
    let cfg = codex_config(chat.server.port, &w.state);
    let proxy = start_proxy_server(cfg, Some(w.root.join("teamcodex.json")), false).await.unwrap();
    let order = json!({ "project": "app", "instructions": "wait" });
    let started = chat.allowed("task_start", order.clone()).await;
    let gate = fake.join("gate");
    wait_until("the task to be at work", || gate.exists()).await;

    assert_eq!((proxy.active_requests(), UpgradeHost::active(&proxy)), (0, 1));
    assert!(!UpgradeHost::try_begin_upgrade_drain(&proxy));

    tokio::task::spawn_blocking(move || std::fs::write(gate, "go\n").unwrap()).await.unwrap();
    let ended = json!({ "task_id": started["task_id"], "wait_seconds": 60 });
    assert_eq!(chat.allowed("task_status", ended).await["status"], "completed", "{:?}", tasks::list(&w.state));
    wait_until("the server to be idle", || UpgradeHost::active(&proxy) == 0).await;
    assert!(UpgradeHost::try_begin_upgrade_drain(&proxy));
    chat.refused("task_start", order, Deny::ServerStopping).await;

    proxy.shutdown(HANG_GUARD).await;
    chat.server.stop().await;
}

/// The gate itself, without a tunnel in between: each call reads the settings of its moment.
#[tokio::test]
async fn every_call_is_judged_by_the_settings_of_its_moment() {
    let w = world();
    set_up(&w.state, &w.repo, 9).await;
    let server = ToolsMcpServer::new(Tasks::new(w.state.clone(), Runtime::new(0), Arc::default()));
    let none = Origin::default();
    let call = |subject: &'static str| {
        let msg = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "projects", "_meta": { "openai/subject": subject } }
        });
        let (server, none) = (&server, &none);
        async move { server.handle(&msg, none, Instant::now() + HANG_GUARD).await.unwrap()["result"].take() }
    };
    let list = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
    let soon = || Instant::now() + HANG_GUARD;

    owner::open_pairing(&w.state).unwrap();
    assert_eq!(call(OWNER).await["isError"], false);
    let listed = server.handle(&list, &none, soon()).await.unwrap();
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 3);
    assert!(tools.iter().all(|t| t["annotations"]["readOnlyHint"] == true), "{listed}");

    // Off, and unreadable settings, refuse everything at once.
    config::set_enabled(&w.state, false).unwrap();
    assert_refused(&call(OWNER).await, Deny::Off, "off");
    assert_eq!(server.handle(&list, &none, soon()).await.unwrap()["error"]["message"], Deny::Off.message());
    config::set_enabled(&w.state, true).unwrap();
    assert_eq!(call(OWNER).await["isError"], false);
    let good = std::fs::read_to_string(config::config_path(&w.state)).unwrap();
    for broken in ["{\"toolsEnabled\": true", "{\"toolsEnabled\": \"yes\"}", ""] {
        write(&config::config_path(&w.state), broken);
        assert_refused(&call(OWNER).await, Deny::ConfigUnreadable, broken);
    }
    write(&config::config_path(&w.state), &good);

    // Without an owner, or with a record that is not one account, nobody passes.
    let owner_file = w.state.join("spool/security.json");
    owner::reset(&w.state).unwrap();
    assert_refused(&call(OWNER).await, Deny::NoOwner, "after reset-owner");
    let two = json!({ "allowedSubjects": ["ab".repeat(32), "cd".repeat(32)] }).to_string();
    for damaged in ["{", "{\"allowedSubjects\": [\"\"]}", two.as_str()] {
        write(&owner_file, damaged);
        assert_refused(&call(OWNER).await, Deny::OwnerUnreadable, damaged);
    }
    owner::reset(&w.state).unwrap();
    // A window that ended, or one the clock moved far ahead, does not pair.
    for until in [now_ms() - 1, now_ms() + 24 * 3_600_000] {
        write(&w.state.join("pairing.json"), &json!({ "untilMs": until }).to_string());
        assert_refused(&call(OWNER).await, Deny::NoOwner, "closed window");
    }
    owner::open_pairing(&w.state).unwrap();
    assert_eq!(call("second-account").await["isError"], false);
    assert_refused(&call(OWNER).await, Deny::NotOwner, "the earlier account");
    assert!(owner::open_pairing(&w.state).is_err(), "an owner is never replaced by pairing");

    // A call that cannot be written down is not answered.
    std::fs::remove_file(audit::log_path(&w.state)).unwrap();
    std::fs::create_dir(audit::log_path(&w.state)).unwrap();
    assert_refused(&call("second-account").await, Deny::LogFailed, "no log");
}

/// `teamcodex` always goes to Codex: a state folder the Dot mode left switched on (either of its
/// transports) changes nothing, and it is no reason to start without an account either.
#[tokio::test]
async fn a_leftover_enabled_dot_config_never_takes_codex_requests() {
    for transport in ["ego", "tunnel"] {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("codex-dot");
        std::fs::create_dir_all(&state_dir).unwrap();
        let old = json!({ "enabled": true, "transport": transport, "tunnelId": "tunnel_old", "autoStartTunnel": true });
        std::fs::write(state_dir.join("config.json"), old.to_string()).unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let upstream = fake_codex(hits.clone()).await;
        let cfg = codex_config(upstream.port, &state_dir);

        let no_account = TeamProxyConfig { accounts: Vec::new(), ..cfg.clone() };

        let proxy = start_proxy_server(cfg, Some(tmp.path().join("teamcodex.json")), false).await.unwrap();
        let resp = within(
            "POST /codex/responses",
            reqwest::Client::new()
                .post(format!("http://127.0.0.1:{}/codex/responses", proxy.port))
                .json(&json!({ "model": "gpt-6-astra", "input": "hello" }))
                .send(),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK, "{transport}");
        let body: Value = within("body", resp.json()).await.unwrap();
        assert_eq!(body["output_text"], "FROM_CODEX_UPSTREAM", "{transport}");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "{transport}");
        assert!(
            start_proxy_server(no_account, Some(tmp.path().join("empty.json")), false).await.is_err(),
            "{transport}: started without an account"
        );

        proxy.shutdown(HANG_GUARD).await;
        upstream.stop().await;
    }
}
