//! `teamproxy chatgpt-tools …`: what ChatGPT may look at on this computer, and the work it hands
//! over (`tasks`, in `chatgpt_tasks.rs`). The settings are files this command writes; the running
//! `teamcodex` server reads them again for every call, so nothing has to be restarted.

use anyhow::{anyhow, bail, Context as _, Result};
use serde_json::{json, Value};
use std::io::{BufRead as _, IsTerminal as _, Write as _};
use std::path::PathBuf;
use std::time::Duration;

use crate::chatgpt_tasks::{self, TaskCommand};
use crate::commands::{
    flag_value_before_sep, has_flag_before_double_dash, json_error_line, local_proxy_key, positional_args,
};
use crate::statusline::probe_running_server;
use teamproxy_core::chatgpt_tools::access::Deny;
use teamproxy_core::chatgpt_tools::config::{self, resolve_state_dir, ToolsConfig};
use teamproxy_core::chatgpt_tools::owner::{self, Owner, PAIRING_WINDOW_MS};
use teamproxy_core::chatgpt_tools::tasks::{visible, ApplyError};
use teamproxy_core::chatgpt_tools::tunnel_poller::TunnelStatus;
use teamproxy_core::chatgpt_tools::audit;
use teamproxy_core::config::{get_config_path, load_config, PoolKind, TeamProxyConfig};
use teamproxy_core::tls::build_http_client;

/// Printed by every `… dot …` command of the removed Dot mode.
const DOT_MOVED: &str = "ChatGPT Dot 연동은 없어졌습니다. teamcodex는 늘 원래 Codex로 가고, ChatGPT에서 이 컴퓨터의 파일을 보고 일을 맡기는 기능은 `teamproxy chatgpt-tools`입니다.";

const DEFAULT_LOG_ENTRIES: usize = 50;
const SUBCOMMANDS: &str = "status, on, off, folders [add|remove <경로>], pair, reset-owner, log, tasks, clear-old-data, setup";

pub fn cmd_dot_moved(args: &[String]) -> i32 {
    if has_flag_before_double_dash(args, "--json") {
        println!("{}", json_error_line("moved", DOT_MOVED));
    } else {
        eprintln!("{DOT_MOVED}");
    }
    2
}

pub async fn cmd_chatgpt_tools(args: &[String]) -> i32 {
    let as_json = has_flag_before_double_dash(args, "--json");
    let fail = |json_line: String, msg: &str, exit: i32| {
        if as_json {
            println!("{json_line}");
        } else {
            // It may name files a task made.
            eprintln!("[chatgpt-tools] {}", visible(msg));
        }
        exit
    };
    let command = match Command::parse(args) {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("{e} — 도움말: teamproxy chatgpt-tools --help");
            return fail(json_error_line("usage", &msg), &msg, 2);
        }
    };
    let done = async {
        let place = Place::resolve(args)?;
        run(&place, command, read_input).await
    };
    match done.await {
        Ok(out) => {
            if as_json {
                println!("{}", serde_json::to_string_pretty(&out.json).unwrap_or_default());
            } else {
                println!("{}", out.text);
            }
            0
        }
        Err(e) => {
            let msg = format!("{e:#}");
            let line = e
                .downcast_ref::<ApplyError>()
                .map_or_else(|| json_error_line("error", &msg), chatgpt_tasks::error_line);
            fail(line, &msg, 1)
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Status,
    On,
    Off,
    Folders,
    AddFolder(String),
    RemoveFolder(String),
    Pair,
    ResetOwner,
    Log(usize),
    Tasks(TaskCommand),
    ClearOldData,
    Setup,
}

impl Command {
    fn parse(args: &[String]) -> Result<Self> {
        let value_flags = ["--config", "--limit"];
        let mut skip = false;
        for a in args {
            let known = a == "--json" || value_flags.iter().any(|f| a == f || a.starts_with(&format!("{f}=")));
            if !skip && a.starts_with('-') && !known {
                bail!("모르는 옵션입니다: {a}");
            }
            skip = !skip && value_flags.contains(&a.as_str());
        }
        if skip {
            bail!("옵션에 값이 없습니다.");
        }
        let words = positional_args(args, &value_flags);
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        let limit = flag_value_before_sep(args, "--limit");
        if limit.is_some() && words != ["log"] {
            bail!("--limit은 log에만 씁니다.");
        }
        Ok(match words.as_slice() {
            [] | ["status"] => Self::Status,
            ["on"] => Self::On,
            ["off"] => Self::Off,
            ["folders"] => Self::Folders,
            ["folders", "add", path] => Self::AddFolder(path.to_string()),
            ["folders", "remove", path] => Self::RemoveFolder(path.to_string()),
            ["pair"] => Self::Pair,
            ["reset-owner"] => Self::ResetOwner,
            ["log"] => Self::Log(match limit {
                None => DEFAULT_LOG_ENTRIES,
                Some(n) => n.parse().map_err(|_| anyhow!("--limit은 숫자여야 합니다: {n}"))?,
            }),
            ["tasks", rest @ ..] => Self::Tasks(TaskCommand::parse(rest)?),
            ["clear-old-data"] => Self::ClearOldData,
            ["setup"] => Self::Setup,
            other => bail!("모르는 명령입니다: {} (지원: {SUBCOMMANDS})", other.join(" ")),
        })
    }
}

/// Where the settings are: always those of the Codex pool, whose server runs the tunnel.
struct Place {
    pool_config_path: PathBuf,
    pool_config: Option<TeamProxyConfig>,
    dir: PathBuf,
}

impl Place {
    fn resolve(args: &[String]) -> Result<Self> {
        let pool_config_path = flag_value_before_sep(args, "--config")
            .map(|p| teamproxy_platform::expand_tilde(&p))
            .unwrap_or_else(|| get_config_path(Some(PoolKind::Codex)));
        let pool_config = load_config(&pool_config_path)
            .with_context(|| format!("teamcodex 설정을 읽지 못했습니다({})", pool_config_path.display()))?;
        if pool_config.as_ref().is_some_and(|c| c.pool_kind() != PoolKind::Codex) {
            bail!("teamcodex의 설정 파일이 아닙니다: {}", pool_config_path.display());
        }
        let dir = resolve_state_dir(pool_config.as_ref(), Some(&pool_config_path));
        Ok(Self { pool_config_path, pool_config, dir })
    }

    /// The tunnel as the running server reports it; `None` when no server of this version runs.
    async fn tunnel(&self) -> Option<TunnelStatus> {
        let cfg = self.pool_config.as_ref()?;
        let (port, pid, _) = probe_running_server(&self.pool_config_path, cfg).await?;
        let client = build_http_client(Some(Duration::from_secs(3)), false).ok()?;
        let mut req = client.get(format!("http://127.0.0.1:{port}/teamproxy/chatgpt-tools/status"));
        if let Some(key) = local_proxy_key(cfg, pid) {
            req = req.header("x-api-key", key);
        }
        let resp = req.send().await.ok()?.error_for_status().ok()?;
        resp.json().await.ok()
    }
}

pub(crate) struct Output {
    pub(crate) json: Value,
    pub(crate) text: String,
}

impl Output {
    pub(crate) fn done(json: Value, text: impl Into<String>) -> Self {
        let mut json = json;
        json["ok"] = json!(true);
        Self { json, text: text.into() }
    }
}

/// Ask for one line: hidden on a terminal when `secret`, else the next line of the input.
fn read_input(prompt: &str, secret: bool) -> Result<String> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        if secret {
            return teamproxy_platform::read_hidden_line(prompt).context("입력을 읽지 못했습니다");
        }
        print!("{prompt}");
        std::io::stdout().flush()?;
    }
    let mut line = String::new();
    stdin.lock().read_line(&mut line).context("입력을 읽지 못했습니다")?;
    Ok(line.trim().to_string())
}

async fn run(
    place: &Place,
    command: Command,
    mut ask: impl FnMut(&str, bool) -> Result<String>,
) -> Result<Output> {
    let dir = place.dir.as_path();
    Ok(match command {
        Command::Status => status(place).await,
        Command::On => {
            config::set_enabled(dir, true)?;
            let now = status(place).await;
            Output::done(now.json, format!("ChatGPT 보기 도구를 켰습니다.\n{}", now.text))
        }
        Command::Off => {
            config::set_enabled(dir, false)?;
            Output::done(json!({ "enabled": false }), "ChatGPT 보기 도구를 껐습니다. 다음 호출부터 거절합니다.")
        }
        Command::Folders => {
            let cfg = config::load(dir)?;
            Output::done(json!({ "folders": cfg.folders }), folder_lines(&cfg))
        }
        Command::AddFolder(path) => {
            let added = config::add_folder(dir, &teamproxy_platform::expand_tilde(&path)).await?;
            let text = format!(
                "ChatGPT가 볼 수 있는 폴더에 더했습니다: {} ({})\n  git이 추적하는 파일만 보이고, 비밀 파일 꼴은 빠집니다.",
                added.name,
                added.path.display()
            );
            Output::done(json!({ "added": added }), text)
        }
        Command::RemoveFolder(path) => {
            let removed = config::remove_folder(dir, &path)?;
            let text = format!("폴더를 뺐습니다: {} ({})", removed.name, removed.path.display());
            Output::done(json!({ "removed": removed }), text)
        }
        Command::Pair => {
            if !config::load(dir)?.tools_enabled {
                bail!("도구가 꺼져 있습니다. 먼저 `teamproxy chatgpt-tools on`으로 켜세요.");
            }
            let until = owner::open_pairing(dir)?;
            let text = format!(
                "{}분 동안 연결을 받습니다. 지금 ChatGPT에서 이 도구를 한 번 부르세요(예: 「내 컴퓨터의 프로젝트 목록을 보여 줘」).\n처음 부른 계정 하나만 앞으로 쓸 수 있습니다. `teamproxy chatgpt-tools status`로 확인하세요.",
                PAIRING_WINDOW_MS / 60_000
            );
            Output::done(json!({ "pairingUntilMs": until }), text)
        }
        Command::ResetOwner => {
            owner::reset(dir)?;
            Output::done(
                json!({ "owner": "none" }),
                "연결된 ChatGPT 계정을 지웠습니다. 다시 `pair`로 연결할 때까지 모든 호출을 거절합니다.",
            )
        }
        Command::Log(count) => {
            let entries = audit::recent(dir, count)?;
            let lines: Vec<String> = entries.iter().map(log_line).collect();
            let text = if lines.is_empty() { "기록이 없습니다.".to_string() } else { lines.join("\n") };
            Output::done(json!({ "entries": entries }), text)
        }
        Command::Tasks(command) => {
            let dir = place.dir.clone();
            tokio::task::spawn_blocking(move || chatgpt_tasks::run(&dir, &command)).await??
        }
        Command::ClearOldData => {
            let freed = config::clear_legacy_data(dir)?;
            let text = format!("옛 Dot 대화 기록을 지웠습니다({}).", size_ko(freed));
            Output::done(json!({ "freedBytes": freed }), text)
        }
        Command::Setup => {
            let id = ask("OpenAI 터널 ID (tunnel_…, 비우면 그대로): ", false)?;
            if !id.is_empty() {
                config::set_tunnel_id(dir, &id)?;
            }
            let key = ask("터널 API 키 (Tunnels Read + Use, 비우면 그대로): ", true)?;
            if !key.is_empty() {
                config::set_api_key(dir, &key)?;
            }
            let now = status(place).await;
            Output::done(now.json, format!("터널 설정을 저장했습니다.\n{}", now.text))
        }
    })
}

async fn status(place: &Place) -> Output {
    let dir = place.dir.as_path();
    let loaded = config::load(dir);
    let problem = loaded.as_ref().err().map(|e| format!("{e:#}"));
    let cfg = loaded.unwrap_or_default();
    let has_tunnel_id = cfg.tunnel_id().is_some();
    let has_key = config::read_api_key(dir).is_some();
    let owner = owner::load(dir);
    let pairing = owner::pairing_until(dir);
    let old_bytes = config::legacy_data_bytes(dir).unwrap_or(0);
    let tunnel = place.tunnel().await;

    let connected = tunnel.as_ref().is_some_and(|t| t.connected);
    let next = if problem.is_some() {
        Some("설정 파일을 고치거나 지운 뒤 다시 설정하세요. 그동안 모든 호출을 거절합니다.")
    } else if !has_tunnel_id || !has_key {
        Some("`teamproxy chatgpt-tools setup` — 터널 ID와 API 키 넣기")
    } else if cfg.folders.is_empty() {
        Some("`teamproxy chatgpt-tools folders add <저장소 폴더>` — 보여 줄 폴더 더하기")
    } else if !cfg.tools_enabled {
        Some("`teamproxy chatgpt-tools on` — 켜기")
    } else if tunnel.is_none() {
        Some("이 판의 teamcodex 서버가 돌고 있지 않습니다. `teamcodex restart`로 띄우세요.")
    } else if owner == Owner::Unreadable {
        Some("`teamproxy chatgpt-tools reset-owner` 뒤 `pair` — 연결 계정 기록이 깨졌습니다")
    } else if owner == Owner::None && pairing.is_none() {
        Some("`teamproxy chatgpt-tools pair` — ChatGPT 계정 연결하기")
    } else {
        None
    };
    let owner_name = match owner {
        Owner::None => "none",
        Owner::Pinned(_) => "connected",
        Owner::Unreadable => "unreadable",
    };

    let mut lines = Vec::new();
    lines.push(format!("ChatGPT 보기 도구: {}", if cfg.tools_enabled { "켜짐" } else { "꺼짐(모든 호출 거절)" }));
    if let Some(problem) = &problem {
        lines.push(format!("  설정 오류: {problem}"));
    }
    lines.push(format!(
        "  터널: {}",
        match &tunnel {
            _ if !has_tunnel_id || !has_key => "설정 안 됨".to_string(),
            None => "서버가 돌고 있지 않음".to_string(),
            Some(t) if t.connected => format!("연결됨 · 답한 호출 {}건", t.answered),
            Some(t) if t.running => "연결하는 중".to_string(),
            Some(_) => "멈춤".to_string(),
        }
    ));
    if let Some(t) = &tunnel {
        if let Some(e) = &t.last_error {
            lines.push(format!("  터널 오류: {e}"));
        }
        if let Some(e) = &t.last_upload_error {
            lines.push(format!("  못 보낸 답 {}건, 마지막 까닭: {e}", t.failed_uploads));
        }
    }
    lines.push(format!(
        "  ChatGPT 계정: {}",
        match (owner_name, pairing) {
            ("connected", _) => "연결됨(이 계정만 허용)",
            ("unreadable", _) => "확인 못 함(모두 거절)",
            (_, Some(_)) => "연결 기다리는 중(처음 부른 계정으로 정함)",
            _ => "없음(모두 거절)",
        }
    ));
    let last = audit::recent(dir, 1).ok().and_then(|mut e| e.pop()).filter(|e| !e.allowed);
    if let Some(e) = &last {
        lines.push(format!("  마지막 호출({}): 거절 — {}", e.at, refusal_ko(e)));
    }
    lines.push(folder_lines(&cfg));
    let (tasks_running, tasks_waiting) = chatgpt_tasks::counts(dir);
    lines.push(format!(
        "  일 맡기기: {} · 하는 중 {tasks_running}개 · 적용을 기다림 {tasks_waiting}개",
        match (cfg.tasks_enabled, cfg.tools_enabled) {
            (true, true) => "켜짐",
            (true, false) => "켜짐(보기 도구가 꺼져 있어 거절)",
            _ => "꺼짐",
        }
    ));
    if old_bytes > 0 {
        lines.push(format!(
            "  옛 Dot 대화 기록 {}이 남아 있습니다. 지우기: `teamproxy chatgpt-tools clear-old-data`",
            size_ko(old_bytes)
        ));
    }
    if let Some(next) = next {
        lines.push(format!("다음 할 일: {next}"));
    }
    Output::done(
        json!({
            "enabled": cfg.tools_enabled,
            "configError": problem,
            "folders": cfg.folders,
            "tasksEnabled": cfg.tasks_enabled,
            "tasksRunning": tasks_running,
            "tasksWaiting": tasks_waiting,
            "tunnelIdSet": has_tunnel_id,
            "apiKeySet": has_key,
            "owner": owner_name,
            "pairingUntilMs": pairing,
            "oldDataBytes": old_bytes,
            "tunnel": tunnel,
            "lastRefusal": last.as_ref().map(|e| json!({ "at": e.at, "reason": e.reason, "message": refusal_ko(e) })),
            "ready": next.is_none() && connected && owner_name == "connected",
            "next": next,
        }),
        lines.join("\n"),
    )
}

fn folder_lines(cfg: &ToolsConfig) -> String {
    if cfg.folders.is_empty() {
        return "  보여 줄 폴더: 없음".to_string();
    }
    let mut out = format!("  보여 줄 폴더 {}개:", cfg.folders.len());
    for f in &cfg.folders {
        out.push_str(&format!("\n    - {} ({})", f.name, f.path.display()));
    }
    out
}

fn log_line(e: &audit::Entry) -> String {
    let what = [e.project.as_deref(), e.path.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    let mut line = format!("{}  {:<9}  {}", e.at, e.tool, if e.allowed { "허용" } else { "거절" });
    if !what.is_empty() {
        line.push_str(&format!("  {what}"));
    }
    if !e.allowed {
        line.push_str(&format!("  — {}", refusal_ko(e)));
    }
    line
}

/// Why a logged call was refused, in words (its code when a newer version wrote it).
fn refusal_ko(e: &audit::Entry) -> String {
    let code = e.reason.as_deref().unwrap_or("알 수 없음");
    Deny::from_code(code).map_or_else(|| code.to_string(), |d| d.message().to_string())
}

fn size_ko(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| x.to_string()).collect()
    }

    fn place(root: &Path) -> Place {
        Place {
            pool_config_path: root.join("teamcodex.json"),
            pool_config: None,
            dir: root.join("teamcodex.dot"),
        }
    }

    fn git_repo(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
        let git = std::process::Command::new("git").args(["init", "-q"]).current_dir(path).status();
        assert!(git.unwrap().success());
    }

    async fn go(place: &Place, command: Command) -> Result<Output> {
        run(place, command, |_, _| bail!("no input here")).await
    }

    #[test]
    fn only_known_words_and_options_are_taken() {
        assert_eq!(Command::parse(&s(&[])).unwrap(), Command::Status);
        assert_eq!(Command::parse(&s(&["log", "--limit", "5", "--json"])).unwrap(), Command::Log(5));
        assert_eq!(
            Command::parse(&s(&["folders", "add", "/r", "--config", "/c.json"])).unwrap(),
            Command::AddFolder("/r".into())
        );
        let id = "task-0123456789abcdef";
        for (words, wanted) in [
            (&["tasks"][..], TaskCommand::List),
            (&["tasks", "list", "--json"], TaskCommand::List),
            (&["tasks", "on"], TaskCommand::On),
            (&["tasks", "off"], TaskCommand::Off),
            (&["tasks", "show", id], TaskCommand::Show(id.into())),
            (&["tasks", "apply", id, "--json"], TaskCommand::Apply(id.into())),
            (&["tasks", "discard", id], TaskCommand::Discard(id.into())),
            (&["--json", "tasks", "cancel", id], TaskCommand::Cancel(id.into())),
        ] {
            assert_eq!(Command::parse(&s(words)).unwrap(), Command::Tasks(wanted), "{words:?}");
        }
        for bad in [
            &["tasks", "start"][..],
            &["tasks", "on", "now"],
            &["tasks", "show"],
            &["tasks", "apply", id, id],
            &["tasks", "apply", id, "--force"],
            &["tasks", "--limit", "3"],
        ] {
            assert!(Command::parse(&s(bad)).is_err(), "{bad:?}");
        }
        for bad in [
            &["onn"][..],
            &["on", "now"],
            &["folders", "add"],
            &["off", "--force"],
            &["log", "--limit"],
            &["on", "--limit", "3"],
        ] {
            assert!(Command::parse(&s(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn every_old_dot_command_only_points_at_the_new_one() {
        for args in [&[][..], &["on"], &["mcp-serve"], &["status", "--json"]] {
            assert_eq!(cmd_dot_moved(&s(args)), 2);
        }
        assert!(DOT_MOVED.contains("teamproxy chatgpt-tools") && !DOT_MOVED.contains('\n'));
    }

    /// The whole way a user sets it up; secrets stay out of every output.
    #[tokio::test]
    async fn setting_up_step_by_step_names_the_next_step() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let place = place(&root);
        let next = |out: &Output| out.json["next"].as_str().unwrap_or("").to_string();

        let first = go(&place, Command::Status).await.unwrap();
        assert_eq!(first.json["enabled"], false);
        assert_eq!(first.json["folders"], json!([]));
        assert!(next(&first).contains("setup"));
        assert_eq!(first.json["tasksEnabled"], false);
        assert!(first.text.contains("일 맡기기: 꺼짐 · 하는 중 0개 · 적용을 기다림 0개"), "{}", first.text);
        assert!(!place.dir.exists(), "looking changes nothing");
        assert!(go(&place, Command::Pair).await.is_err(), "nothing to pair with while off");

        let mut typed = vec!["sk-runtime-key-0123456789", "tunnel_abc123"];
        let set = run(&place, Command::Setup, |_, _| Ok(typed.pop().unwrap().to_string())).await.unwrap();
        for out in [&set.text, &set.json.to_string()] {
            assert!(!out.contains("tunnel_abc123") && !out.contains("sk-runtime"), "{out}");
        }
        assert!(next(&set).contains("folders add"));
        // Enter alone keeps what is there.
        run(&place, Command::Setup, |_, _| Ok(String::new())).await.unwrap();
        assert_eq!(config::load(&place.dir).unwrap().tunnel_id(), Some("tunnel_abc123"));
        assert!(config::read_api_key(&place.dir).is_some());

        let repo = root.join("app");
        git_repo(&repo);
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let add = |p: &Path| Command::AddFolder(p.to_string_lossy().into_owned());
        assert!(go(&place, add(&root)).await.is_err(), "not a repository");
        assert!(go(&place, add(&repo.join("src"))).await.is_err(), "not its top folder");
        assert_eq!(go(&place, add(&repo)).await.unwrap().json["added"]["name"], "app");
        assert!(go(&place, add(&repo)).await.is_err(), "twice");
        let other = root.join("copy/app");
        git_repo(&other);
        assert_eq!(go(&place, add(&other)).await.unwrap().json["added"]["name"], "app-2");
        std::fs::remove_dir_all(&other).unwrap();
        go(&place, Command::RemoveFolder(other.to_string_lossy().into_owned())).await.unwrap();
        assert!(next(&go(&place, Command::Status).await.unwrap()).contains(" on`"));

        assert!(next(&go(&place, Command::On).await.unwrap()).contains("teamcodex restart"));
        assert!(go(&place, Command::Pair).await.unwrap().json["pairingUntilMs"].is_i64());
        assert!(owner::pairing_until(&place.dir).is_some());
        go(&place, Command::Tasks(TaskCommand::On)).await.unwrap();
        let with_tasks = go(&place, Command::Status).await.unwrap();
        assert_eq!((&with_tasks.json["tasksEnabled"], &with_tasks.json["enabled"]), (&json!(true), &json!(true)));
        go(&place, Command::Off).await.unwrap();
        assert_eq!(owner::pairing_until(&place.dir), None, "off ends the pairing too");
        let off = go(&place, Command::Status).await.unwrap().text;
        assert!(off.contains("일 맡기기: 켜짐(보기 도구가 꺼져 있어 거절)"), "{off}");
    }

    #[tokio::test]
    async fn old_data_is_named_and_only_cleared_on_request_without_the_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let place = place(tmp.path());
        let spool = place.dir.join("spool");
        std::fs::create_dir_all(spool.join("contexts")).unwrap();
        std::fs::write(spool.join("contexts/1.json"), "x".repeat(3000)).unwrap();
        std::fs::write(spool.join("thread.json"), "{}").unwrap();
        std::fs::write(place.dir.join("ego-status.json"), "{}").unwrap();
        let pinned = json!({ "allowedSubjects": ["ab".repeat(32)], "answererSessions": [] });
        std::fs::write(spool.join("security.json"), pinned.to_string()).unwrap();
        std::fs::write(place.dir.join("config.json"), r#"{"enabled":true,"tunnelId":"tunnel_old","transport":"ego"}"#).unwrap();

        let seen = go(&place, Command::Status).await.unwrap();
        assert_eq!(seen.json["enabled"], false, "the old switch means nothing");
        assert_eq!(seen.json["oldDataBytes"], 3004);
        assert!(seen.text.contains("clear-old-data"), "{}", seen.text);
        assert!(spool.join("thread.json").exists());

        assert_eq!(go(&place, Command::ClearOldData).await.unwrap().json["freedBytes"], 3004);
        assert!(!spool.join("contexts").exists() && !place.dir.join("ego-status.json").exists());
        let after = go(&place, Command::Status).await.unwrap();
        assert_eq!(after.json["oldDataBytes"], 0);
        assert_eq!(after.json["owner"], "connected");
        assert_eq!(after.json["tunnelIdSet"], true);
        // Saving keeps the fields this version does not know.
        config::set_enabled(&place.dir, true).unwrap();
        let text = std::fs::read_to_string(place.dir.join("config.json")).unwrap();
        assert!(text.contains("\"transport\": \"ego\""), "{text}");
    }

    /// A call without an account identifier tells the user so, in the log and in the status, until
    /// a later call is allowed.
    #[tokio::test]
    async fn a_call_without_an_identifier_is_explained_to_the_user() {
        use teamproxy_core::chatgpt_tools::mcp::{Origin, ToolsMcpServer};
        use teamproxy_core::chatgpt_tools::tasks::{Runtime, Tasks};
        let tmp = tempfile::tempdir().unwrap();
        let place = place(tmp.path());
        config::set_enabled(&place.dir, true).unwrap();
        owner::open_pairing(&place.dir).unwrap();
        let server = ToolsMcpServer::new(Tasks::new(place.dir.clone(), Runtime::new(0), Default::default()));
        let msg = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "projects" } });
        let soon = std::time::Instant::now() + teamproxy_testkit::HANG_GUARD;

        server.handle(&msg, &Origin::default(), soon).await.unwrap();
        let why = "ChatGPT가 계정 식별자를 보내지 않아 거절했습니다.";
        let log = go(&place, Command::Log(5)).await.unwrap();
        assert!(log.text.ends_with(&format!("projects   거절  — {why}")), "{}", log.text);
        assert_eq!(log.json["entries"][0]["reason"], "no_identity");
        let seen = go(&place, Command::Status).await.unwrap();
        assert!(seen.text.contains(why), "{}", seen.text);
        assert_eq!(seen.json["lastRefusal"]["message"], why);

        let known = Origin { subjects: vec!["owner".to_string()], ..Origin::default() };
        server.handle(&msg, &known, soon).await.unwrap();
        assert_eq!(go(&place, Command::Status).await.unwrap().json["lastRefusal"], Value::Null);
    }

    #[tokio::test]
    async fn a_broken_settings_file_is_shown_and_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let place = place(tmp.path());
        std::fs::create_dir_all(&place.dir).unwrap();
        std::fs::write(place.dir.join("config.json"), "{\"toolsEnabled\": true,").unwrap();
        let seen = go(&place, Command::Status).await.unwrap();
        assert_eq!(seen.json["enabled"], false);
        assert!(seen.json["configError"].is_string());
        assert!(go(&place, Command::On).await.is_err());
        assert_eq!(std::fs::read_to_string(place.dir.join("config.json")).unwrap(), "{\"toolsEnabled\": true,");
    }
}
