//! Work ChatGPT hands over, with the real `teamproxy` program as the server and as the person's
//! command line: a loopback tunnel in place of OpenAI's, a script in place of Codex.

use serde_json::{json, Value};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use teamproxy_core::chatgpt_tools::tasks::{self, TaskState};
use teamproxy_core::chatgpt_tools::{config, owner};
use teamproxy_core::config::{save_config_atomic, PoolKind, TeamProxyConfig};
use teamproxy_testkit::{closed_port, wait_child, wait_until_blocking, HANG_GUARD};

const OWNER: &str = "user-owner";

/// Hands each command to whoever polls next and passes the answers on.
struct Tunnel {
    port: u16,
    commands: Sender<Value>,
    answers: Receiver<Value>,
    sent: usize,
}

impl Tunnel {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (commands, waiting) = channel::<Value>();
        let (tx, answers) = channel();
        let waiting = Arc::new(Mutex::new(waiting));
        // The threads end with the test process.
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (waiting, tx) = (waiting.clone(), tx.clone());
                std::thread::spawn(move || serve(stream, &waiting, &tx));
            }
        });
        Self { port, commands, answers, sent: 0 }
    }

    fn call(&mut self, tool: &str, args: Value) -> Value {
        self.sent += 1;
        let id = format!("req_{}", self.sent);
        let rpc = json!({
            "jsonrpc": "2.0", "id": self.sent, "method": "tools/call",
            "params": { "name": tool, "arguments": args, "_meta": { "openai/subject": OWNER } }
        });
        self.commands.send(json!({ "request_id": id, "command_type": "jsonrpc", "jsonrpc": rpc })).unwrap();
        let mut answer = self.answers.recv_timeout(2 * HANG_GUARD).expect("the tool's answer");
        assert_eq!(answer["request_id"], json!(id));
        let mut result = answer["resp_json"]["result"].take();
        assert_eq!(result["isError"], false, "{tool}: {result}");
        result["structuredContent"].take()
    }

    fn ended(&mut self, id: &str) -> Value {
        loop {
            let now = self.call("task_status", json!({ "task_id": id, "wait_seconds": 30 }));
            if now["status"] != "running" {
                return now;
            }
        }
    }
}

fn serve(stream: TcpStream, waiting: &Mutex<Receiver<Value>>, answers: &Sender<Value>) {
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    loop {
        let (mut first, mut length) = (String::new(), 0);
        if reader.read_line(&mut first).unwrap_or(0) == 0 {
            return;
        }
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
            if line.trim().is_empty() {
                break;
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let reply = if first.starts_with("GET ") {
            // One poll at a time; one whose server is gone must not take a command with it.
            let waiting = waiting.lock().unwrap();
            let mut next = None;
            wait_until_blocking("a command, or the end of the poll", || {
                is_closed(&writer) || {
                    next = waiting.try_recv().ok();
                    next.is_some()
                }
            });
            let Some(next) = next else { return };
            json!({ "commands": [next] }).to_string()
        } else {
            let _ = answers.send(serde_json::from_slice(&body).unwrap());
            String::new()
        };
        let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", reply.len());
        if writer.write_all((head + &reply).as_bytes()).is_err() {
            return;
        }
    }
}

fn is_closed(stream: &TcpStream) -> bool {
    stream.set_nonblocking(true).unwrap();
    let closed = match stream.peek(&mut [0]) {
        Ok(n) => n == 0,
        Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
    };
    stream.set_nonblocking(false).unwrap();
    closed
}

/// What a killed server leaves running, ended also when the test fails half way.
struct Leftovers(PathBuf);

impl Drop for Leftovers {
    fn drop(&mut self) {
        for task in tasks::list(&self.0).iter().filter(|t| t.state == TaskState::Running) {
            let tmp = self.0.join("tasks").join(&task.id).join("work").join("tmp");
            teamproxy_platform::kill_task_processes(None, ("TMPDIR", &tmp.to_string_lossy()));
        }
    }
}

/// A server that is killed the hard way when the test is done with it.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Place {
    home: PathBuf,
    config: PathBuf,
    fake: PathBuf,
}

impl Place {
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_teamproxy"));
        cmd.args(args)
            .arg("--config")
            .arg(&self.config)
            .env("HOME", &self.home)
            .env("TEAMPROXY_BYOK_CONFIG", self.home.join("teamproxy-byok.json"))
            .env("TEAMPROXY_DISABLE_AUTO_UPDATE", "1")
            .env("TEAMCODEX_CODEX_BIN", self.fake.join("codex"))
            .env_remove("TEAMCLAUDE_PROVIDER")
            .env_remove("TEAMCLAUDE_CONFIG")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null());
        cmd
    }

    fn server(&self) -> Server {
        let mut cmd = self.command(&["codex", "server", "--port", "0"]);
        // What the server says stands in the output of a failed test.
        Server(cmd.stdout(Stdio::null()).stderr(Stdio::inherit()).spawn().unwrap())
    }

    fn tasks(&self, args: &[&str]) -> (bool, Value) {
        let mut cmd = self.command(&[&["chatgpt-tools", "tasks"], args, &["--json"]].concat());
        let out = wait_child(cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        (out.status.success(), serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}")))
    }
}

fn run(program: &str, args: &[&str], dir: &Path) {
    assert!(Command::new(program).args(args).current_dir(dir).status().unwrap().success(), "{program} {args:?}");
}

/// Holds as a sandbox does; its first piece of work never ends, the ones after it change a file.
const CODEX: &str = r#"#!/bin/sh
D=$(dirname "$0")
for a in "$@"; do
  case $a in sandbox|exec) kind=$a; break ;; esac
done
if [ "$kind" = sandbox ]; then
  while [ "$1" != -- ]; do shift; done
  cat "$6"
  exit 0
fi
cat > /dev/null
if mkdir "$D/began" 2>/dev/null; then
  mkfifo "$D/never"
  sh -c 'echo $$ > "$1/pid.tmp"; mv "$1/pid.tmp" "$1/grandchild"; cat "$1/never"' sh "$D" &
  cat "$D/never"
fi
echo changed > file.txt
echo '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
echo '{"type":"turn.completed"}'
"#;

/// A server killed in the middle of a task: the next one ends what is left of it and says so, and
/// goes on with new work, which the person then applies.
#[test]
fn a_task_of_a_killed_server_is_ended_and_told_by_the_next() {
    if teamproxy_platform::current_os_installer_kind() != teamproxy_platform::InstallerKind::PosixShell {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let (home, repo, fake) = (root.join("home"), root.join("app"), root.join("fake"));
    for dir in [&home, &repo, &fake] {
        std::fs::create_dir(dir).unwrap();
    }
    std::fs::write(repo.join("file.txt"), "before\n").unwrap();
    run("git", &["init", "-q"], &repo);
    run("git", &["add", "."], &repo);
    std::fs::write(fake.join("codex.src"), CODEX).unwrap();
    // Made by another process, so none this one starts meanwhile holds it open for writing.
    run("install", &["-m", "755", "codex.src", "codex"], &fake);

    let mut tunnel = Tunnel::start();
    let place = Place { config: root.join("teamcodex.json"), home, fake };
    let mut pool = TeamProxyConfig::create_default(PoolKind::Codex);
    pool.proxy.allow_no_accounts = Some(true);
    pool.upstream = Some(format!("http://127.0.0.1:{}", closed_port()));
    save_config_atomic(&place.config, &pool).unwrap();
    let state = config::resolve_state_dir(Some(&pool), Some(&place.config));
    let _leftovers = Leftovers(state.clone());
    config::set_tunnel_id(&state, "tunnel_e2e").unwrap();
    config::set_api_key(&state, "sk-e2e").unwrap();
    config::update(&state, |cfg| {
        cfg.control_plane_base_url = Some(format!("http://127.0.0.1:{}", tunnel.port));
        cfg.folders.push(config::AllowedFolder { name: "app".into(), path: repo.clone() });
        cfg.tools_enabled = true;
        Ok(())
    })
    .unwrap();
    assert!(place.tasks(&["on"]).0);
    owner::open_pairing(&state).unwrap();

    let first = place.server();
    let order = |text: &str| json!({ "project": "app", "instructions": text });
    let id = tunnel.call("task_start", order("long work"))["task_id"].as_str().unwrap().to_string();
    let grandchild = place.fake.join("grandchild");
    wait_until_blocking("the work to be under way", || grandchild.exists());
    let grandchild: u32 = std::fs::read_to_string(grandchild).unwrap().trim().parse().unwrap();
    drop(first);
    assert!(teamproxy_platform::is_process_alive(grandchild), "nobody was there to end it");

    let _second = place.server();
    let end = tunnel.ended(&id);
    assert_eq!((&end["status"], &end["error"]["type"]), (&json!("interrupted"), &json!("interrupted")));
    assert!(!teamproxy_platform::is_process_alive(grandchild));
    assert!(!state.join("tasks").join(&id).join("work").exists());
    assert!(!place.tasks(&["apply", &id]).0, "nothing to apply");

    let id = tunnel.call("task_start", order("short work"))["task_id"].as_str().unwrap().to_string();
    let end = tunnel.ended(&id);
    assert_eq!(end["status"], "completed", "{end}");
    assert_eq!(std::fs::read_to_string(repo.join("file.txt")).unwrap(), "before\n");
    let (applied, answer) = place.tasks(&["apply", &id]);
    assert!(applied, "{answer}");
    assert_eq!(std::fs::read_to_string(repo.join("file.txt")).unwrap(), "changed\n");
    assert_eq!(tunnel.ended(&id)["status"], "applied");
}
