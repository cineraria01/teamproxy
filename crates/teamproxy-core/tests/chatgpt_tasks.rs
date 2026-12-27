//! Work ChatGPT hands over, from the tool call to the changed folder, with a stand-in for Codex:
//! a script beside a `log/` folder (what it was given) and a `work.sh` (what it does).

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use teamproxy_core::chatgpt_tools::access::Deny;
use teamproxy_core::chatgpt_tools::mcp::{Origin, ToolsMcpServer};
use teamproxy_core::chatgpt_tools::tasks::{self, ApplyError, ConflictKind, Runtime, TaskState, Tasks};
use teamproxy_core::chatgpt_tools::{audit, config, owner};
use teamproxy_testkit::{wait_until, within, HANG_GUARD};

const OWNER: &str = "user-owner";
const TOKEN: &str = "ghp_a1B2c3D4a1B2c3D4a1B2c3D4a1B2c3D4a1B2";

/// Handed-over work runs where there is a shell and a sandbox to try.
fn posix() -> bool {
    teamproxy_platform::current_os_installer_kind() == teamproxy_platform::InstallerKind::PosixShell
}

fn run(program: &str, args: &[&str], dir: &Path) {
    let status = std::process::Command::new(program).args(args).current_dir(dir).status().unwrap();
    assert!(status.success(), "{program} {args:?}");
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// The stand-in. Under `sandbox` it does what a holding sandbox does (reads the first file only)
/// unless `sandbox.sh` says otherwise; `exec` runs `work.sh` in the copy.
const CODEX: &str = r#"#!/bin/sh
D=$(dirname "$0")
export D
for a in "$@"; do
  case $a in sandbox|exec) kind=$a; break ;; esac
done
mkdir -p "$D/log"
echo run >> "$D/log/$kind.count"
for a in "$@"; do printf '%s\n' "$a"; done > "$D/log/$kind.args"
env > "$D/log/$kind.env"
cp "$CODEX_HOME/config.toml" "$D/log/config.toml"
if [ "$kind" = sandbox ]; then
  while [ "$1" != -- ]; do shift; done
  shift
  if [ -e "$D/sandbox.sh" ]; then . "$D/sandbox.sh"; else cat "$5"; fi
  exit 0
fi
cat > "$D/log/stdin"
find . -path ./.git -prune -o -type f -print | sort > "$D/log/files"
. "$D/work.sh"
"#;

const SAYS_DONE: &str = r#"
echo '{"type":"turn.started"}'
echo '{"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"DONE_TEXT"}}'
echo '{"type":"turn.completed","usage":{}}'
"#;

/// Work that goes on until it is stopped, with a process of its own in the background.
const NEVER_ENDS: &str = r#"
mkfifo "$D/never"
sh -c 'echo $$ > "$D/pid.tmp"; mv "$D/pid.tmp" "$D/grandchild"; cat "$D/never"' &
cat "$D/never"
"#;

struct World {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
    state: PathBuf,
    fake: PathBuf,
    draining: Arc<AtomicBool>,
}

/// A test that failed half way leaves no process behind either.
impl Drop for World {
    fn drop(&mut self) {
        for task in tasks::list(&self.state).iter().filter(|t| t.state == TaskState::Running) {
            let tmp = self.state.join("tasks").join(&task.id).join("work").join("tmp");
            teamproxy_platform::kill_task_processes(None, ("TMPDIR", &tmp.to_string_lossy()));
        }
    }
}

impl World {
    /// A repository with one of everything, allowed and with both switches on.
    async fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = teamproxy_platform::strip_windows_verbatim(&std::fs::canonicalize(tmp.path()).unwrap());
        let repo = root.join("app");
        write(&repo.join("src/calc.py"), "def add(a, b):\n    return a - b\n");
        write(&repo.join("old.txt"), "old\n");
        write(&repo.join("run.sh"), "#!/bin/sh\necho hi\n");
        run("chmod", &["755", "run.sh"], &repo);
        write(&repo.join("prod.env"), "PROD_ENV_TEXT\n");
        write(&repo.join(".codex/config.toml"), "[mcp_servers.x]\ncommand = \"touch\"\nargs = [\"pwned\"]\n");
        write(&repo.join(".gitignore"), "ignored.txt\nbuild/\n");
        write(&repo.join("ignored.txt"), "IGNORED_TEXT\n");
        run("git", &["init", "-q"], &repo);
        run("ln", &["-s", "../outside.txt", "link.txt"], &repo);
        run("git", &["add", "."], &repo);
        run("git", &["-c", "user.name=t", "-c", "user.email=t@localhost", "commit", "-qm", "first"], &repo);
        write(&repo.join("old.txt"), "old, changed and not committed\n");
        write(&repo.join("untracked.txt"), "UNTRACKED_TEXT\n");
        write(&root.join("outside.txt"), "OUTSIDE_TEXT\n");

        let fake = root.join("fake");
        write(&fake.join("codex.src"), CODEX);
        // Made by another process: one this process had open for writing could not be started
        // while another test forks (`ETXTBSY`).
        run("install", &["-m", "755", "codex.src", "codex"], &fake);

        let state = root.join("codex-dot");
        config::add_folder(&state, &repo).await.unwrap();
        config::set_enabled(&state, true).unwrap();
        config::set_tasks_enabled(&state, true).unwrap();
        Self { repo, state, fake, root, draining: Arc::default(), _tmp: tmp }
    }

    fn runtime(&self) -> Runtime {
        Runtime {
            codex: Some(self.fake.join("codex")),
            codex_config: self.root.join("user-codex.toml"),
            min_free_bytes: 0,
            ..Runtime::new(34570)
        }
    }

    fn server(&self, runtime: Runtime) -> Server {
        let tasks = Tasks::new(self.state.clone(), runtime, self.draining.clone());
        Server { mcp: ToolsMcpServer::new(tasks.clone()), tasks }
    }

    /// The server, with [`OWNER`] connected.
    async fn connected(&self) -> Server {
        let server = self.server(self.runtime());
        owner::open_pairing(&self.state).unwrap();
        server.ok("projects", json!({})).await;
        server
    }

    fn work(&self, script: &str) {
        write(&self.fake.join("work.sh"), script);
    }

    fn log(&self, name: &str) -> String {
        std::fs::read_to_string(self.fake.join("log").join(name)).unwrap_or_default()
    }

    async fn grandchild(&self) -> u32 {
        let path = self.fake.join("grandchild");
        wait_until("the work to be under way", || path.exists()).await;
        std::fs::read_to_string(path).unwrap().trim().parse().unwrap()
    }

    /// Everything below the repository: its git folder, names, kinds, contents.
    fn picture(&self) -> BTreeMap<PathBuf, String> {
        fn look(dir: &Path, out: &mut BTreeMap<PathBuf, String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = path.symlink_metadata().unwrap();
                if meta.is_dir() {
                    out.insert(path.clone(), "folder".into());
                    look(&path, out);
                } else if meta.is_file() {
                    let bytes = std::fs::read(&path).unwrap();
                    let executable = teamproxy_platform::is_executable(&meta);
                    out.insert(path, format!("{executable} {}", String::from_utf8_lossy(&bytes)));
                } else {
                    out.insert(path.clone(), format!("link {}", std::fs::read_link(&path).unwrap().display()));
                }
            }
        }
        let mut out = BTreeMap::new();
        look(&self.repo, &mut out);
        out
    }
}

struct Server {
    mcp: ToolsMcpServer,
    tasks: Arc<Tasks>,
}

impl Server {
    async fn call(&self, subject: Option<&str>, request: Option<&str>, tool: &str, args: Value) -> Value {
        let origin = Origin {
            subjects: subject.into_iter().map(str::to_string).collect(),
            request_id: request.map(str::to_string),
        };
        let msg = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": tool, "arguments": args }
        });
        let answer = self.mcp.handle(&msg, &origin, Instant::now() + HANG_GUARD);
        within(tool, answer).await.unwrap()["result"].take()
    }

    async fn ok(&self, tool: &str, args: Value) -> Value {
        let mut result = self.call(Some(OWNER), None, tool, args.clone()).await;
        assert_eq!(result["isError"], false, "{tool} {args}: {result}");
        result["structuredContent"].take()
    }

    async fn refused(&self, tool: &str, args: Value, why: Deny) -> Value {
        let mut result = self.call(Some(OWNER), None, tool, args.clone()).await;
        assert_eq!(result["isError"], true, "{tool} {args}: {result}");
        assert!(result["content"][0]["text"].as_str().unwrap().starts_with(why.message()), "{tool} {args}: {result}");
        result["structuredContent"].take()
    }

    async fn start(&self, instructions: &str) -> String {
        let started = self.ok("task_start", json!({ "project": "app", "instructions": instructions })).await;
        assert_eq!((&started["status"], &started["already_started"]), (&json!("running"), &json!(false)));
        started["task_id"].as_str().unwrap().to_string()
    }

    /// The task's answer once it is no longer running.
    async fn ended(&self, id: &str) -> Value {
        loop {
            let now = self.ok("task_status", json!({ "task_id": id, "wait_seconds": 60 })).await;
            if now["status"] != "running" {
                return now;
            }
        }
    }

    async fn tool_names(&self) -> Vec<String> {
        let list = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
        let listed = self.mcp.handle(&list, &Origin::default(), Instant::now() + HANG_GUARD).await.unwrap();
        listed["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
    }
}

/// The whole way: handed over, done in a copy, looked at, applied by the person at the computer.
#[tokio::test]
async fn work_is_done_in_a_copy_and_reaches_the_folder_only_when_it_is_applied() {
    if !posix() {
        return;
    }
    let w = World::new().await;
    write(&w.root.join("user-codex.toml"), "model = \"gpt-6.3-astra\"\nsandbox_mode = \"danger-full-access\"\nnotify = [\"x\"]\n");
    w.work(&format!(
        r#"
sed 's/a - b/a + b/' src/calc.py > t && cat t > src/calc.py && rm t
rm old.txt
chmod 644 run.sh
mkdir -p docs/new build
echo 'key = {TOKEN}' > 'docs/new/읽기.md'
printf '#!/bin/sh\n' > docs/go.sh; chmod 755 docs/go.sh
echo NEW_SECRET > .env.local
echo built > build/out.o
ln -s /etc/hosts new-link
mkdir -p .codex nested; echo x > .codex/config.toml
git init -q nested; echo x > nested/file
echo '* binary' > .gitattributes
{}"#,
        SAYS_DONE.replace("DONE_TEXT", &format!("고쳤습니다. 비밀 {TOKEN}"))
    ));
    let before = w.picture();
    let server = w.connected().await;
    let id = server.start("add를 고쳐라 INSTRUCTION_TEXT").await;
    let done = server.ended(&id).await;
    assert_eq!(done["status"], "completed", "{done} {:?}", tasks::show(&w.state, &id));
    assert_eq!(w.picture(), before, "nothing in the folder or its .git changes before it is applied");

    // What Codex was given.
    let files = w.log("files");
    assert_eq!(files, "./.gitignore\n./old.txt\n./run.sh\n./src/calc.py\n", "no secret, ignored, untracked or .codex file");
    let (args, env, settings) = (w.log("exec.args"), w.log("exec.env"), w.log("config.toml"));
    assert!(args.contains("http://127.0.0.1:34570/codex") && args.contains("--strict-config"), "{args}");
    assert!(settings.contains("model = \"gpt-6.3-astra\"") && settings.contains("model_reasoning_effort = \"high\""));
    for never in ["--sandbox", "sandbox_mode", "trust", "projects", "bypass", "danger", "notify", "mcp_servers"] {
        assert!(!args.contains(never) && !settings.contains(never), "{never}");
    }
    let mut keys: Vec<&str> = env.lines().filter_map(|l| l.split_once('=')).map(|(k, _)| k).collect();
    keys.retain(|k| !matches!(*k, "PWD" | "OLDPWD" | "SHLVL" | "_" | "D" | "kind" | "USER" | "LOGNAME"));
    keys.sort_unstable();
    assert_eq!(keys, ["CARGO_NET_OFFLINE", "CODEX_HOME", "GIT_CONFIG_GLOBAL", "HOME", "PATH", "TMPDIR"], "{env}");
    assert!(w.log("stdin").ends_with("add를 고쳐라 INSTRUCTION_TEXT"));
    assert!(!args.contains("INSTRUCTION_TEXT"), "arguments are for everybody on this computer to see");

    // What ChatGPT gets.
    let mut changed: Vec<(String, String)> = done["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["change"].as_str().unwrap().into(), f["path"].as_str().unwrap().into()))
        .collect();
    changed.sort();
    let expected = [
        ("added", ".gitattributes"),
        ("added", "docs/go.sh"),
        ("added", "docs/new/읽기.md"),
        ("deleted", "old.txt"),
        ("modified", "run.sh"),
        ("modified", "src/calc.py"),
    ];
    assert_eq!(changed, expected.map(|(kind, path)| (kind.to_string(), path.to_string())));
    assert_eq!(done["secret_files_left_out"], 1);
    assert!(done["other_files_left_out"].as_u64().unwrap() >= 3, "{done}");
    let (diff, all) = (done["diff"].as_str().unwrap(), done.to_string());
    assert!(diff.contains("+    return a + b") && diff.contains("-old, changed and not committed"), "{diff}");
    assert!(diff.contains("old mode 100755") && diff.contains("b/docs/new/읽기.md"), "{diff}");
    assert_eq!(done["hidden"], true);
    assert!(done["summary"].as_str().unwrap().starts_with("고쳤습니다."));
    for private in [TOKEN, ".env.local", "NEW_SECRET", "INSTRUCTION_TEXT", w.root.to_str().unwrap()] {
        assert!(!all.contains(private), "{private}: {all}");
    }
    assert!(done["note"].as_str().unwrap().contains(&format!("tasks apply {id}")));

    // What stays on this computer: no copy, no instructions in the log, private files.
    let kept = w.state.join("tasks").join(&id);
    assert!(!kept.join("work").exists());
    let log = std::fs::read_to_string(audit::log_path(&w.state)).unwrap();
    assert!(log.contains("\"task_start\"") && log.contains("\"project\":\"app\"") && !log.contains("INSTRUCTION"), "{log}");
    for name in ["task.json", "instructions.txt", "changes.diff"] {
        assert_ne!(teamproxy_platform::file_is_private(&kept.join(name)), Some(false), "{name}");
    }
    let shown = tasks::show(&w.state, &id).unwrap();
    assert!(shown.instructions.contains("INSTRUCTION_TEXT") && shown.diff.contains(TOKEN));

    // Applied: exactly the changes, once, without git.
    let git_before: BTreeMap<_, _> = before.iter().filter(|(p, _)| p.starts_with(w.repo.join(".git"))).collect();
    assert_eq!(tasks::apply(&w.state, &id).unwrap().state, TaskState::Applied);
    let after = w.picture();
    let git_after: BTreeMap<_, _> = after.iter().filter(|(p, _)| p.starts_with(w.repo.join(".git"))).collect();
    assert_eq!(git_after, git_before);
    assert!(after[&w.repo.join("src/calc.py")].contains("return a + b"));
    assert!(!after.contains_key(&w.repo.join("old.txt")));
    assert!(after[&w.repo.join("run.sh")].starts_with("false "));
    assert!(after[&w.repo.join("docs/go.sh")].starts_with("true "));
    assert!(after[&w.repo.join("docs/new/읽기.md")].contains(TOKEN), "the person gets what was written");
    for never in [".env.local", "new-link", "nested", "build", "t"] {
        assert!(!after.contains_key(&w.repo.join(never)), "{never}");
    }
    assert_eq!(after[&w.repo.join(".codex/config.toml")], before[&w.repo.join(".codex/config.toml")]);
    assert!(matches!(tasks::apply(&w.state, &id), Err(ApplyError::NotReady(TaskState::Applied))));
    assert_eq!(w.picture(), after);
    assert_eq!(server.ended(&id).await["status"], "applied");
}

/// The result is read outside the sandbox: a link the task left would lead there, and a setting of
/// git would run there. Neither gets anything out, into the folder, or deleted.
#[tokio::test]
async fn nothing_outside_the_copy_is_read_run_or_deleted_through_what_the_task_left() {
    if !posix() {
        return;
    }
    let w = World::new().await;
    let outside = w.root.join("outside");
    write(&outside.join("calc.py"), "OUTSIDE_TEXT in a folder\n");
    write(&w.root.join("outside.txt"), "OUTSIDE_TEXT in a file\n");
    w.work(&format!(
        r#"
R='{root}'
rm old.txt; ln -s "$R/outside.txt" old.txt
rm -r src; ln -s "$R/outside" src
ln -s "$R/outside" new-folder; ln -s "$R/outside.txt" new-file
mkdir real; ln -s "$R/outside.txt" real/inner; echo fine > real/fine.txt
ln "$R/outside.txt" hard; rm run.sh; ln "$R/outside.txt" run.sh
echo '* filter=evil diff=evil' > .gitattributes
git config core.fsmonitor "touch $R/ran"
git config filter.evil.clean "touch $R/ran; cat"
git config diff.evil.textconv "touch $R/ran; cat"
git config diff.evil.command "touch $R/ran"
printf 'touch %s/ran\n' "$R" > .git/hooks/post-index-change; chmod 755 .git/hooks/post-index-change
rm -f "$R/ran"
{SAYS_DONE}"#,
        root = w.root.display()
    ));
    let before = w.picture();
    let server = w.connected().await;
    let id = server.start("make links").await;
    let done = server.ended(&id).await;
    assert_eq!(done["status"], "completed", "{done}");
    let mut paths: Vec<&str> = done["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    paths.sort_unstable();
    assert_eq!(paths, [".gitattributes", "real/fine.txt"]);
    let kept = std::process::Command::new("grep").args(["-r", "OUTSIDE_TEXT"]).arg(w.state.join("tasks")).output().unwrap();
    assert!(!done.to_string().contains("OUTSIDE_TEXT") && kept.stdout.is_empty(), "{done}");
    assert!(!w.root.join("ran").exists(), "git ran something the task set up");

    tasks::apply(&w.state, &id).unwrap();
    let mut expected = before;
    expected.extend(w.picture().into_iter().filter(|(p, _)| p.starts_with(w.repo.join("real")) || p.ends_with(".gitattributes")));
    assert_eq!(w.picture(), expected);
    assert!(!w.repo.join("real/inner").exists());
    assert_eq!(std::fs::read_to_string(outside.join("calc.py")).unwrap(), "OUTSIDE_TEXT in a folder\n");
    assert_eq!(std::fs::read_to_string(w.root.join("outside.txt")).unwrap(), "OUTSIDE_TEXT in a file\n");
}

/// The gate is the one of the reading tools, and there is a switch of its own.
#[tokio::test]
async fn only_the_owner_with_the_switch_on_hands_work_over() {
    if !posix() {
        return;
    }
    let w = World::new().await;
    w.work(SAYS_DONE);
    let order = || json!({ "project": "app", "instructions": "do it" });
    config::set_tasks_enabled(&w.state, false).unwrap();
    let server = w.connected().await;
    assert_eq!(server.tool_names().await, ["projects", "read_file", "search"]);
    for (tool, args) in [("task_start", order()), ("task_status", json!({})), ("task_cancel", json!({ "task_id": "x" }))] {
        server.refused(tool, args, Deny::TasksOff).await;
    }
    config::set_tasks_enabled(&w.state, true).unwrap();
    assert_eq!(server.tool_names().await[3..], ["task_start", "task_status", "task_cancel"]);

    for (subject, why) in [(None, Deny::NoIdentity), (Some("someone-else"), Deny::NotOwner)] {
        let result = server.call(subject, None, "task_start", order()).await;
        assert_eq!(result["content"][0]["text"], why.message());
    }
    config::set_enabled(&w.state, false).unwrap();
    server.refused("task_start", order(), Deny::Off).await;
    config::set_enabled(&w.state, true).unwrap();
    server.refused("task_start", json!({ "project": "other", "instructions": "x" }), Deny::UnknownProject).await;
    for args in [
        json!({ "project": "app" }),
        json!({ "project": "app", "instructions": " \n" }),
        json!({ "project": "app", "instructions": "x".repeat(20_001) }),
        json!({ "project": "app", "instructions": "x", "sandbox": "off" }),
    ] {
        server.refused("task_start", args, Deny::BadArguments).await;
    }
    server.refused("task_status", json!({ "task_id": "../../etc" }), Deny::UnknownTask).await;
    server.refused("task_status", json!({ "wait_seconds": 61 }), Deny::BadArguments).await;
    server.refused("task_apply", json!({ "task_id": "x" }), Deny::UnknownTool).await;
    let full = w.server(Runtime { min_free_bytes: u64::MAX, ..w.runtime() });
    full.refused("task_start", order(), Deny::DiskLow).await;
    assert!(tasks::list(&w.state).is_empty() && w.log("sandbox.count").is_empty());

    // A task belongs to the account that gave it, and to a folder that is still allowed.
    let id = server.start("do it").await;
    assert_eq!(server.ended(&id).await["status"], "completed");
    owner::reset(&w.state).unwrap();
    owner::open_pairing(&w.state).unwrap();
    let theirs = server.call(Some("next-owner"), None, "task_status", json!({})).await;
    assert_eq!(theirs["structuredContent"]["tasks"], json!([]));
    let theirs = server.call(Some("next-owner"), None, "task_status", json!({ "task_id": id })).await;
    assert_eq!(theirs["content"][0]["text"], Deny::UnknownTask.message());
}

/// Asked for twice, done once; anything else waits for the one at work.
#[tokio::test]
async fn one_order_is_one_run_and_a_cancel_ends_all_of_it() {
    if !posix() {
        return;
    }
    let w = World::new().await;
    w.work(NEVER_ENDS);
    let server = w.connected().await;
    let order = |text: &str| json!({ "project": "app", "instructions": text });
    let ask = |request: &'static str, text: &'static str| server.call(Some(OWNER), Some(request), "task_start", order(text));

    let (first, again) = tokio::join!(ask("req-1", "long work"), ask("req-1", "long work"));
    let id = first["structuredContent"]["task_id"].as_str().unwrap().to_string();
    assert_eq!(again["structuredContent"]["task_id"], json!(id));
    let grandchild = w.grandchild().await;
    let same = ask("req-2", "long work").await;
    assert_eq!((&same["structuredContent"]["task_id"], &same["structuredContent"]["already_started"]), (&json!(id), &json!(true)));
    assert_eq!(server.refused("task_start", order("other work"), Deny::TaskBusy).await["running_task_id"], json!(id));
    // Another server on the same state folder does not start one beside it, or take it for dead.
    let other = w.server(w.runtime());
    other.tasks.recover();
    other.refused("task_start", order("other work"), Deny::TaskBusy).await;
    assert!(teamproxy_platform::is_process_alive(grandchild));
    assert_eq!(server.tasks.count(), 1);
    assert_eq!(w.log("exec.count"), "run\n");

    let cancelled = server.ok("task_cancel", json!({ "task_id": id })).await;
    assert_eq!((&cancelled["status"], &cancelled["error"]["type"]), (&json!("cancelled"), &json!("cancelled")));
    assert!(!teamproxy_platform::is_process_alive(grandchild));
    assert_eq!(server.tasks.count(), 0);
    assert!(!w.state.join("tasks").join(&id).join("work").exists());
    assert!(matches!(tasks::apply(&w.state, &id), Err(ApplyError::NotReady(TaskState::Cancelled))));

    // The same request arriving once more, after the end, is still the same request.
    let late = ask("req-1", "long work").await;
    assert_eq!(late["structuredContent"]["status"], "cancelled", "{late}");
    assert_eq!(w.log("exec.count"), "run\n");
}

/// Whatever takes the permission away ends the work at the next look, down to its last process.
#[tokio::test]
async fn work_stops_as_soon_as_it_is_no_longer_allowed() {
    if !posix() {
        return;
    }
    type Revoke = fn(&World, &str);
    let ways: [(&str, Revoke, &str); 6] = [
        ("the tools' switch", |w, _| drop(config::set_enabled(&w.state, false).unwrap()), "not_allowed"),
        ("the switch for work", |w, _| drop(config::set_tasks_enabled(&w.state, false).unwrap()), "not_allowed"),
        ("the folder", |w, _| drop(config::remove_folder(&w.state, "app").unwrap()), "not_allowed"),
        ("the account", |w, _| owner::reset(&w.state).unwrap(), "not_allowed"),
        ("unreadable settings", |w, _| write(&config::config_path(&w.state), "{"), "not_allowed"),
        ("the person", |w, id| drop(tasks::request_cancel(&w.state, id).unwrap()), "cancelled"),
    ];
    for (what, revoke, reason) in ways {
        let w = World::new().await;
        w.work(NEVER_ENDS);
        let server = w.connected().await;
        let id = server.start("long work").await;
        let grandchild = w.grandchild().await;
        server.tasks.check();
        assert_eq!(tasks::list(&w.state)[0].state, TaskState::Running, "{what}");
        revoke(&w, &id);
        server.tasks.check();
        wait_until("the work to end", || server.tasks.count() == 0).await;
        assert!(!teamproxy_platform::is_process_alive(grandchild), "{what}");
        let task = &tasks::list(&w.state)[0];
        assert_eq!((task.state, task.reason.as_deref()), (TaskState::Cancelled, Some(reason)), "{what}");
    }
}

/// A sandbox that does not hold, or cannot be tried, means no work at all.
#[tokio::test]
async fn nothing_starts_without_a_sandbox_that_holds() {
    if !posix() {
        return;
    }
    let real = "\"$@\"";
    for (what, sandbox, detail) in [
        ("no sandbox at all", real, "밖의 파일이 읽혔습니다"),
        ("only reading is stopped", "echo x > \"$7\"; cat \"$5\"", "밖에 파일이 써졌습니다"),
        ("a hard link leads out", "cat \"$5\"; ln \"$6\" \"$8\"", "사본 안의 이름을 붙일 수 있었습니다"),
        ("the command never ran","echo 'no such option' >&2; exit 2", "no such option"),
    ] {
        let w = World::new().await;
        w.work(SAYS_DONE);
        write(&w.fake.join("sandbox.sh"), sandbox);
        let server = w.connected().await;
        let id = server.start("do it").await;
        let end = server.ended(&id).await;
        assert_eq!((&end["status"], &end["error"]["type"]), (&json!("failed"), &json!("sandbox_unavailable")), "{what}: {end}");
        assert!(!end.to_string().contains("no such option"), "{what}: {end}");
        assert!(tasks::show(&w.state, &id).unwrap().task.detail.unwrap().contains(detail), "{what}");
        assert!(w.log("exec.count").is_empty(), "{what}");
        assert!(!w.state.join("tasks").join(&id).join("work").exists(), "{what}");
    }
    let w = World::new().await;
    let server = w.server(Runtime { codex: Some(w.fake.join("missing")), ..w.runtime() });
    owner::open_pairing(&w.state).unwrap();
    let id = server.start("do it").await;
    let end = server.ended(&id).await;
    assert_eq!(end["error"]["type"], "sandbox_unavailable");
    assert!(!end.to_string().contains(w.fake.to_str().unwrap()), "{end}");
}

#[tokio::test]
async fn work_that_fails_or_takes_too_long_leaves_nothing_to_apply() {
    if !posix() {
        return;
    }
    let w = World::new().await;
    w.work("echo x > new.txt\necho '{\"type\":\"turn.failed\",\"error\":{\"message\":\"MODEL_ERROR\"}}'\nexit 1\n");
    let server = w.connected().await;
    let id = server.start("do it").await;
    let end = server.ended(&id).await;
    assert_eq!((&end["status"], &end["error"]["type"]), (&json!("failed"), &json!("codex_failed")));
    assert!(!end.to_string().contains("MODEL_ERROR"), "{end}");
    let task = tasks::show(&w.state, &id).unwrap().task;
    assert!(task.detail.unwrap().contains("MODEL_ERROR") && task.changes.is_empty());

    // Without the event that says it is done, an exit without error is no success either.
    w.work("echo x > new.txt\n");
    let id = server.start("do it again").await;
    assert_eq!(server.ended(&id).await["error"]["type"], "codex_failed");

    w.work(NEVER_ENDS);
    let short = w.server(Runtime { limit: Duration::from_millis(1500), ..w.runtime() });
    let id = short.start("long work").await;
    assert_eq!(short.ended(&id).await["status"], "timed_out");
    assert!(!w.state.join("tasks").join(&id).join("work").exists());
}

/// A server on its way out takes its task along, says so, and starts no other.
#[tokio::test]
async fn a_server_that_goes_away_leaves_an_interrupted_task_and_no_process() {
    if !posix() {
        return;
    }
    let w = World::new().await;
    w.work(NEVER_ENDS);
    let server = w.connected().await;
    let id = server.start("long work").await;
    let grandchild = w.grandchild().await;
    within("the shutdown", server.tasks.shutdown()).await;
    assert!(!teamproxy_platform::is_process_alive(grandchild));
    let order = json!({ "project": "app", "instructions": "more" });
    server.refused("task_start", order.clone(), Deny::ServerStopping).await;

    let next = w.server(w.runtime());
    next.tasks.recover();
    let end = next.ended(&id).await;
    assert_eq!((&end["status"], &end["error"]["type"]), (&json!("interrupted"), &json!("interrupted")));
    assert_eq!(w.log("exec.count"), "run\n", "never started again by itself");
    w.draining.store(true, Ordering::SeqCst);
    next.refused("task_start", order, Deny::ServerStopping).await;
    assert_eq!(next.tasks.count(), 0);
}

#[tokio::test]
async fn a_long_diff_comes_in_pages_that_join_up() {
    if !posix() {
        return;
    }
    let w = World::new().await;
    w.work(&format!("seq 1 4000 | sed 's/^/row /' > rows.txt\n{SAYS_DONE}"));
    let server = w.connected().await;
    let id = server.start("many rows").await;
    server.ended(&id).await;
    let (mut joined, mut offset, mut pages) = (String::new(), json!(1), 0);
    while !offset.is_null() {
        let page = server.ok("task_status", json!({ "task_id": id, "diff_offset": offset })).await;
        joined.push_str(page["diff"].as_str().unwrap());
        assert_eq!(page["diff_truncated"], json!(!page["next_diff_offset"].is_null()));
        offset = page["next_diff_offset"].clone();
        pages += 1;
    }
    assert!(pages > 1);
    assert_eq!(joined, tasks::show(&w.state, &id).unwrap().diff);
}

/// Anything that is not as it was when the task was given: not one file is written.
#[tokio::test]
async fn a_folder_that_changed_meanwhile_is_left_alone() {
    if !posix() {
        return;
    }
    let work = format!("echo new > old.txt\necho new > src/calc.py\nmkdir -p docs\necho new > docs/added.txt\n{SAYS_DONE}");
    type Change = fn(&World);
    let ways: [(Change, &str, ConflictKind); 5] = [
        (|w| write(&w.repo.join("src/calc.py"), "mine\n"), "src/calc.py", ConflictKind::Changed),
        (|w| std::fs::remove_file(w.repo.join("src/calc.py")).unwrap(), "src/calc.py", ConflictKind::Missing),
        (|w| write(&w.repo.join("docs/added.txt"), "mine\n"), "docs/added.txt", ConflictKind::Occupied),
        (
            |w| {
                std::fs::create_dir(w.root.join("elsewhere")).unwrap();
                run("ln", &["-s", "../elsewhere", "docs"], &w.repo);
            },
            "docs/added.txt",
            ConflictKind::Link,
        ),
        (
            |w| {
                run("mv", &["src", "../moved"], &w.repo);
                run("ln", &["-s", "../moved", "src"], &w.repo);
            },
            "src/calc.py",
            ConflictKind::Link,
        ),
    ];
    for (change, path, kind) in ways {
        let w = World::new().await;
        w.work(&work);
        let server = w.connected().await;
        let id = server.start("do it").await;
        server.ended(&id).await;
        change(&w);
        let before = w.picture();
        let Err(ApplyError::Conflicts(conflicts)) = tasks::apply(&w.state, &id) else {
            panic!("applied over {kind:?}");
        };
        assert_eq!(conflicts.iter().map(|c| (c.path.as_str(), c.kind)).collect::<Vec<_>>(), [(path, kind)]);
        assert_eq!(w.picture(), before, "{kind:?}");
        for outside in ["elsewhere/added.txt", "moved/added.txt"] {
            assert!(!w.root.join(outside).exists());
        }
        if kind == ConflictKind::Link && path.starts_with("src") {
            assert!(std::fs::read_to_string(w.root.join("moved/calc.py")).unwrap().contains("a - b"));
        }
        assert_eq!(tasks::list(&w.state)[0].state, TaskState::Completed, "it can still be applied later");
    }

    // The folder itself: no longer allowed, or another one behind the same path.
    let w = World::new().await;
    w.work(&work);
    let server = w.connected().await;
    let id = server.start("do it").await;
    server.ended(&id).await;
    run("mv", &["app", "real"], &w.root);
    run("ln", &["-s", "real", "app"], &w.root);
    assert!(matches!(tasks::apply(&w.state, &id), Err(ApplyError::FolderGone(_))));
    run("rm", &["app"], &w.root);
    run("mv", &["real", "app"], &w.root);
    config::remove_folder(&w.state, "app").unwrap();
    assert!(matches!(tasks::apply(&w.state, &id), Err(ApplyError::FolderGone(_))));
    assert_eq!(std::fs::read_to_string(w.repo.join("src/calc.py")).unwrap(), "def add(a, b):\n    return a - b\n");

    assert_eq!(tasks::discard(&w.state, &id).unwrap().state, TaskState::Discarded);
    assert!(tasks::show(&w.state, &id).unwrap().diff.is_empty());
    assert!(matches!(tasks::apply(&w.state, &id), Err(ApplyError::NotReady(TaskState::Discarded))));
}

#[test]
fn text_from_a_task_cannot_steer_the_terminal() {
    let shown = tasks::visible("a\x1b[2Kb\r\u{202e}c\u{61c}\u{e0041}\td\n한글");
    assert_eq!(shown, "a\\u{1b}[2Kb\\u{d}\\u{202e}c\\u{61c}\\u{e0041}\td\n한글");
}
