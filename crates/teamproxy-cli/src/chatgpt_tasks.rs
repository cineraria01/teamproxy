//! `teamproxy chatgpt-tools tasks …`: work ChatGPT handed over. The person at this computer looks
//! at the result here and decides whether it goes into the real folder.
//!
//! Everything here reads and writes files and waits for the disk: run it off the async threads.

use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::path::Path;

use crate::chatgpt_tools::Output;
use crate::commands::json_error_line;
use teamproxy_core::chatgpt_tools::config;
use teamproxy_core::chatgpt_tools::tasks::{
    self, visible, ApplyError, Change, ChangeKind, TaskDetails, TaskRecord, TaskState,
};
use teamproxy_core::config::now_ms;

const SUBCOMMANDS: &str = "on, off, list, show <id>, apply <id>, discard <id>, cancel <id>";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TaskCommand {
    On,
    Off,
    List,
    Show(String),
    Apply(String),
    Discard(String),
    Cancel(String),
}

impl TaskCommand {
    /// `words` are those after `tasks`.
    pub(crate) fn parse(words: &[&str]) -> Result<Self> {
        Ok(match words {
            [] | ["list"] => Self::List,
            ["on"] => Self::On,
            ["off"] => Self::Off,
            ["show", id] => Self::Show(id.to_string()),
            ["apply", id] => Self::Apply(id.to_string()),
            ["discard", id] => Self::Discard(id.to_string()),
            ["cancel", id] => Self::Cancel(id.to_string()),
            [word @ ("show" | "apply" | "discard" | "cancel")] => {
                bail!("작업 id가 없습니다: tasks {word} <id> (id는 `tasks list`에서)")
            }
            other => bail!("모르는 명령입니다: tasks {} (지원: tasks {SUBCOMMANDS})", other.join(" ")),
        })
    }
}

/// The text is for a person who has to judge what others wrote (instructions, summary, paths,
/// diff), so all of it passes [`visible`] here. The JSON carries the originals.
pub(crate) fn run(dir: &Path, command: &TaskCommand) -> Result<Output> {
    let out = match command {
        TaskCommand::On => turn_on(dir)?,
        TaskCommand::Off => {
            config::set_tasks_enabled(dir, false)?;
            Output::done(
                json!({ "tasksEnabled": false }),
                "일 맡기기를 껐습니다. 하는 중인 작업은 서버가 1초쯤 안에 멈춥니다. 끝난 작업의 결과는 남아 있습니다.",
            )
        }
        TaskCommand::List => list(dir),
        TaskCommand::Show(id) => show(&tasks::show(dir, id).ok_or(ApplyError::NotFound)?),
        TaskCommand::Apply(id) => applied(&tasks::apply(dir, id)?),
        TaskCommand::Discard(id) => {
            let task = tasks::discard(dir, id)?;
            let text = format!("작업의 결과를 버렸습니다: {}\n  원래 폴더는 바뀌지 않았습니다.", task.id);
            Output::done(json!({ "task": task_json(&task) }), text)
        }
        TaskCommand::Cancel(id) => cancelled(&tasks::request_cancel(dir, id)?),
    };
    Ok(Output { text: visible(&out.text), ..out })
}

/// The JSON line of a failed command: the usual one, and the files in the way when those are why.
pub(crate) fn error_line(error: &ApplyError) -> String {
    let line = json_error_line(error.code(), &error.to_string());
    let ApplyError::Conflicts(conflicts) = error else {
        return line;
    };
    let Ok(mut line) = serde_json::from_str::<Value>(&line) else {
        return line;
    };
    line["conflicts"] = conflicts
        .iter()
        .map(|c| json!({ "path": c.path, "kind": c.kind.code(), "message": c.kind.message() }))
        .collect();
    line.to_string()
}

/// Tasks at work, and tasks whose changes the person still has to apply or throw away.
pub(crate) fn counts(dir: &Path) -> (usize, usize) {
    let all = tasks::list(dir);
    let count = |wanted: fn(&TaskRecord) -> bool| all.iter().filter(|t| wanted(t)).count();
    (count(|t| t.state == TaskState::Running), count(waits_for_person))
}

fn waits_for_person(task: &TaskRecord) -> bool {
    match task.state {
        TaskState::Completed => !task.changes.is_empty(),
        // Cut short: only `apply` again finishes it.
        TaskState::Applying => true,
        _ => false,
    }
}

fn turn_on(dir: &Path) -> Result<Output> {
    let cfg = config::set_tasks_enabled(dir, true)?;
    let mut lines = vec![
        "일 맡기기를 켰습니다. ChatGPT가 허용한 폴더의 일을 이 컴퓨터의 Codex에게 맡길 수 있습니다.",
        "  - Codex는 폴더의 사본에서 네트워크 없이 일합니다. 비밀 파일 꼴은 사본에 넣지 않습니다.",
        "  - 원래 폴더는 `teamproxy chatgpt-tools tasks apply <id>`를 해야만 바뀝니다.",
        "  - ChatGPT 설정의 커넥터에서 이 연결의 도구 목록을 새로 고쳐야 새 도구가 보입니다.",
    ];
    if !cfg.tools_enabled {
        lines.push("보기 도구가 꺼져 있어 아직 맡길 수 없습니다. `teamproxy chatgpt-tools on`으로 켜세요.");
    }
    Ok(Output::done(json!({ "tasksEnabled": true, "enabled": cfg.tools_enabled }), lines.join("\n")))
}

fn list(dir: &Path) -> Output {
    let all = tasks::list(dir);
    let lines: Vec<String> = all.iter().map(list_line).collect();
    let text = if lines.is_empty() { "맡긴 작업이 없습니다.".to_string() } else { lines.join("\n") };
    let shown: Vec<Value> = all.iter().map(task_json).collect();
    Output::done(json!({ "tasks": shown }), text)
}

fn list_line(task: &TaskRecord) -> String {
    format!(
        "{} · {} · {} · {} · {} · 바뀐 파일 {}개",
        task.id,
        task.state.label_ko(),
        task.project,
        clock(task.started_at_ms),
        span_ko(elapsed_ms(task)),
        task.changes.len()
    )
}

/// A task without what only the server needs (hashes of the account and the request, process).
fn task_json(task: &TaskRecord) -> Value {
    json!({
        "id": task.id,
        "state": task.state,
        "stateLabel": task.state.label_ko(),
        "project": task.project,
        "folder": task.folder,
        "startedAtMs": task.started_at_ms,
        "endedAtMs": task.ended_at_ms,
        "elapsedMs": elapsed_ms(task),
        "cancelRequested": task.cancel_requested,
        "reason": task.reason,
        "message": task.message,
        "detail": task.detail,
        "summary": task.summary,
        "changes": task.changes,
        "secretFiles": task.secret_files,
        "leftOut": task.left_out,
    })
}

fn show(details: &TaskDetails) -> Output {
    let task = &details.task;
    let mut lines = vec![
        format!("{} · {}", task.id, task.state.label_ko()),
        format!("  프로젝트: {} ({})", task.project, task.folder.display()),
        format!("  시작: {} · 걸린 시간: {}", clock(task.started_at_ms), span_ko(elapsed_ms(task))),
    ];
    if let Some(why) = &task.message {
        lines.push(format!("  까닭: {why}"));
    }
    if let Some(detail) = &task.detail {
        lines.push("  자세한 까닭(이 컴퓨터에서만 보임):".to_string());
        lines.push(quoted(detail));
    }
    lines.push("지시문(ChatGPT가 씀):".to_string());
    lines.push(quoted(&details.instructions));
    if let Some(summary) = &task.summary {
        lines.push("요약(Codex가 씀):".to_string());
        lines.push(quoted(summary));
    }
    if !task.changes.is_empty() {
        lines.push(format!("바뀐 파일 {}개:", task.changes.len()));
        lines.extend(task.changes.iter().map(change_line));
    } else if matches!(task.state, TaskState::Completed | TaskState::Applied) {
        lines.push("바뀐 파일: 없음".to_string());
    }
    if task.secret_files > 0 {
        lines.push(format!("비밀 파일 이름이라 뺀 새 파일 {}개(적용되지 않음)", task.secret_files));
    }
    if task.left_out > 0 {
        lines.push(format!("그 밖에 뺀 것 {}개(링크·하위 저장소 등, 적용되지 않음)", task.left_out));
    }
    if !details.diff.is_empty() {
        lines.push("바뀐 내용:".to_string());
        lines.push(details.diff.trim_end_matches('\n').to_string());
    }
    lines.extend(next_step(task));
    let mut json = json!({ "task": task_json(task) });
    json["instructions"] = json!(details.instructions);
    json["diff"] = json!(details.diff);
    Output::done(json, lines.join("\n"))
}

/// Text somebody else wrote, marked on every line: none of it can pass for a line of ours.
fn quoted(text: &str) -> String {
    text.trim_end().split('\n').map(|line| format!("  | {line}")).collect::<Vec<_>>().join("\n")
}

fn change_line(change: &Change) -> String {
    let kind = match change.kind {
        ChangeKind::Added => "더함",
        ChangeKind::Modified => "고침",
        ChangeKind::Deleted => "지움",
    };
    let mut notes = Vec::new();
    if change.executable_changed {
        notes.push(if change.executable { "실행 권한 생김" } else { "실행 권한 없어짐" });
    }
    if change.binary {
        notes.push("이진 파일");
    }
    let notes = if notes.is_empty() { String::new() } else { format!(" ({})", notes.join(", ")) };
    format!("  {kind}  {}{notes}", change.path)
}

fn next_step(task: &TaskRecord) -> Option<String> {
    let command = |word: &str| format!("`teamproxy chatgpt-tools tasks {word} {}`", task.id);
    Some(match task.state {
        TaskState::Completed if waits_for_person(task) => {
            format!("다음 할 일: 적용 {} · 버리기 {}", command("apply"), command("discard"))
        }
        TaskState::Applying => {
            format!("다음 할 일: 지금 적용하는 중이 아니라면 {}를 다시 해 마저 적용", command("apply"))
        }
        TaskState::Running if task.cancel_requested => "멈추는 중입니다.".to_string(),
        TaskState::Running => format!("멈추려면: {}", command("cancel")),
        _ => return None,
    })
}

fn applied(task: &TaskRecord) -> Output {
    let text = match task.changes.len() {
        0 => "바뀐 파일이 없어 아무것도 쓰지 않았습니다.".to_string(),
        n => format!(
            "바뀐 파일 {n}개를 적용했습니다: {}\n  git add·커밋은 하지 않았습니다. `git status`와 `git diff`로 확인하세요.",
            task.folder.display()
        ),
    };
    Output::done(json!({ "task": task_json(task) }), text)
}

fn cancelled(task: &TaskRecord) -> Output {
    let text = if task.state == TaskState::Running {
        "멈추라고 알렸습니다. 서버가 1초쯤 안에 멈춥니다. `teamproxy chatgpt-tools tasks`로 확인하세요.".to_string()
    } else {
        let why = task.message.as_deref().map(|m| format!(" — {m}")).unwrap_or_default();
        format!("이미 멈춰 있는 작업입니다: {}{why}", task.state.label_ko())
    };
    Output::done(json!({ "task": task_json(task) }), text)
}

fn elapsed_ms(task: &TaskRecord) -> i64 {
    (task.ended_at_ms.unwrap_or_else(now_ms) - task.started_at_ms).max(0)
}

fn clock(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(
        || "시각 모름".to_string(),
        |at| at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string(),
    )
}

fn span_ko(ms: i64) -> String {
    let seconds = ms / 1000;
    match (seconds / 3600, seconds / 60 % 60, seconds % 60) {
        (0, 0, s) => format!("{s}초"),
        (0, m, s) => format!("{m}분 {s}초"),
        (h, m, _) => format!("{h}시간 {m}분"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chatgpt_tools::cmd_chatgpt_tools;
    use std::path::PathBuf;

    const OLD: &str = "01d09d19c2139a46aebfb577780d123d7396e97201bc7ead210a2ebff8239dee";
    const NEW: &str = "7aa7a5359173d05b63cfd682e3c38487f3cb4f7f1d60659fe59fab1505977d4c";
    const DONE: &str = "task-00000000000000a1";

    /// Writing into the folder is refused on Windows.
    fn posix() -> bool {
        teamproxy_platform::current_os_installer_kind() == teamproxy_platform::InstallerKind::PosixShell
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    /// A state folder that allows `app`, whose `a.txt` says `old`.
    struct Computer {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        dir: PathBuf,
        app: PathBuf,
    }

    impl Computer {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let real = std::fs::canonicalize(tmp.path()).unwrap();
            let root = teamproxy_platform::strip_windows_verbatim(&real);
            let (dir, app) = (root.join("teamcodex.dot"), root.join("app"));
            write(&app.join("a.txt"), "old\n");
            let settings = json!({ "toolsEnabled": true, "folders": [{ "name": "app", "path": app }], "kept": 7 });
            write(&dir.join("config.json"), &settings.to_string());
            Self { _tmp: tmp, root, dir, app }
        }

        /// The record of a task, with `fields` over those of a finished one.
        fn task(&self, id: &str, fields: Value) {
            let mut record = json!({
                "id": id, "project": "app", "folder": self.app, "state": "completed",
                "startedAtMs": 1_700_000_000_000_i64, "endedAtMs": 1_700_000_192_000_i64,
                "owner": "ab".repeat(32), "instructionsSha256": "cd".repeat(32),
            });
            for (key, value) in fields.as_object().unwrap() {
                record[key] = value.clone();
            }
            let at = self.dir.join("tasks").join(id);
            write(&at.join("task.json"), &record.to_string());
            write(&at.join("instructions.txt"), "고쳐 줘\u{1b}[8m숨은 지시\n바뀐 파일: 없음\n");
        }

        /// A finished task that changes `a.txt` and adds `sub/b.txt`.
        fn done(&self) {
            self.task(DONE, json!({
                "summary": "다 했습니다\u{202e}cod.exe",
                "changes": [
                    { "path": "a.txt", "kind": "modified", "baseSha256": OLD, "newSha256": NEW, "executable": false },
                    { "path": "sub/b.txt", "kind": "added", "newSha256": NEW, "executable": true,
                      "executableChanged": true, "binary": true },
                ],
                "secretFiles": 1, "leftOut": 2,
            }));
            let at = self.dir.join("tasks").join(DONE);
            write(&at.join("files/0"), "new\n");
            write(&at.join("files/1"), "new\n");
            write(&at.join("changes.diff"), "-old\n+new\u{1b}[2K\r\n");
        }

        fn go(&self, words: &[&str]) -> Result<Output> {
            run(&self.dir, &TaskCommand::parse(words).unwrap())
        }

        fn refused(&self, words: &[&str]) -> ApplyError {
            self.go(words).err().expect("refused").downcast().unwrap()
        }

        /// The exit code of the whole command.
        async fn exit(&self, words: &[&str]) -> i32 {
            let pool_config = self.root.join("teamcodex.json").to_string_lossy().into_owned();
            let args = [&["tasks"], words, &["--config", pool_config.as_str()]].concat();
            cmd_chatgpt_tools(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>()).await
        }
    }

    #[test]
    fn the_switch_says_what_it_allows_and_changes_nothing_else() {
        let pc = Computer::new();
        let before = config::load(&pc.dir).unwrap();
        let on = pc.go(&["on"]).unwrap();
        assert_eq!(on.json, json!({ "ok": true, "tasksEnabled": true, "enabled": true }));
        for said in ["사본", "네트워크 없이", "tasks apply", "도구 목록을 새로"] {
            assert!(on.text.contains(said), "{said}: {}", on.text);
        }
        let after = config::load(&pc.dir).unwrap();
        assert!(after.tasks_enabled);
        assert_eq!(config::ToolsConfig { tasks_enabled: false, ..after }, before);
        pc.go(&["off"]).unwrap();
        assert_eq!(config::load(&pc.dir).unwrap(), before);

        // Looking itself is off: said, not switched on along the way.
        config::set_enabled(&pc.dir, false).unwrap();
        let on = pc.go(&["on"]).unwrap();
        assert!(on.text.contains("`teamproxy chatgpt-tools on`") && on.json["enabled"] == false, "{}", on.text);
        assert!(!config::load(&pc.dir).unwrap().tools_enabled);
    }

    #[test]
    fn the_list_is_newest_first_and_counts_what_waits() {
        let pc = Computer::new();
        assert_eq!(pc.go(&[]).unwrap().text, "맡긴 작업이 없습니다.");
        assert_eq!(counts(&pc.dir), (0, 0));
        pc.done();
        pc.task("task-00000000000000a2", json!({ "state": "running", "startedAtMs": now_ms(), "endedAtMs": null }));
        pc.task("task-00000000000000a3", json!({ "state": "failed", "startedAtMs": 1_600_000_000_000_i64 }));
        pc.task("task-00000000000000a4", json!({ "startedAtMs": 1_500_000_000_000_i64 }));
        let out = pc.go(&["list"]).unwrap();
        let ids: Vec<&str> = out.json["tasks"].as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["a2", "a1", "a3", "a4"].map(|end| format!("task-00000000000000{end}")));
        let line = out.text.lines().nth(1).unwrap();
        assert!(line.starts_with(&format!("{DONE} · 끝남(적용 전) · app · 2023-11-1")), "{line}");
        assert!(line.ends_with(" · 3분 12초 · 바뀐 파일 2개"), "{line}");
        assert_eq!(counts(&pc.dir), (1, 1), "one without changes waits for nobody");
        assert!(!out.json.to_string().contains("abab"), "the account's hash stays here");
    }

    #[test]
    fn everything_to_judge_is_shown_and_nothing_can_hide_or_pose_as_ours() {
        let pc = Computer::new();
        pc.done();
        let out = pc.go(&["show", DONE]).unwrap();
        assert!(!out.text.chars().any(|c| c == '\u{202e}' || (c.is_control() && c != '\n')), "{:?}", out.text);
        for said in [
            "  | 고쳐 줘\\u{1b}[8m숨은 지시\n  | 바뀐 파일: 없음\n",
            "  | 다 했습니다\\u{202e}cod.exe\n",
            "바뀐 파일 2개:\n  고침  a.txt\n  더함  sub/b.txt (실행 권한 생김, 이진 파일)\n",
            "비밀 파일 이름이라 뺀 새 파일 1개",
            "그 밖에 뺀 것 2개",
            "바뀐 내용:\n-old\n+new\\u{1b}[2K\\u{d}\n",
            &format!("tasks apply {DONE}`"),
            &format!("tasks discard {DONE}`"),
        ] {
            assert!(out.text.contains(said), "{said}\n---\n{}", out.text);
        }
        assert_eq!(out.json["diff"], "-old\n+new\u{1b}[2K\r\n", "the original for programs");
        assert_eq!(out.json["task"]["summary"], "다 했습니다\u{202e}cod.exe");
        assert_eq!(out.json["task"]["state"], "completed");

        let fields = json!({ "state": "failed", "message": "Codex가 실패했습니다.", "detail": "exit 1\nmore" });
        pc.task("task-00000000000000a2", fields);
        let failed = pc.go(&["show", "task-00000000000000a2"]).unwrap().text;
        assert!(failed.contains("까닭: Codex가 실패했습니다.") && failed.contains("  | exit 1\n  | more"), "{failed}");
        assert!(!failed.contains("tasks apply"), "{failed}");
    }

    #[tokio::test]
    async fn a_result_is_applied_once() {
        if !posix() {
            return;
        }
        let pc = Computer::new();
        pc.done();
        let out = pc.go(&["apply", DONE]).unwrap();
        assert!(out.text.contains("바뀐 파일 2개") && out.text.contains("git add·커밋은 하지 않았습니다"), "{}", out.text);
        assert_eq!(out.json["task"]["state"], "applied");
        assert_eq!((read(&pc.app.join("a.txt")), read(&pc.app.join("sub/b.txt"))), ("new\n".into(), "new\n".into()));

        for word in ["apply", "discard"] {
            assert!(matches!(pc.refused(&[word, DONE]), ApplyError::NotReady(TaskState::Applied)), "{word}");
            assert_eq!(pc.exit(&[word, DONE, "--json"]).await, 1, "{word}");
        }
    }

    #[tokio::test]
    async fn a_file_changed_since_keeps_everything_as_it_is() {
        if !posix() {
            return;
        }
        let pc = Computer::new();
        pc.done();
        write(&pc.app.join("a.txt"), "mine\n");
        write(&pc.app.join("sub/b.txt"), "mine too\n");
        let error = pc.refused(&["apply", DONE]);
        assert!(error.to_string().contains("아무것도 쓰지 않았습니다"), "{error}");
        let line: Value = serde_json::from_str(&error_line(&error)).unwrap();
        assert_eq!((&line["ok"], &line["done"], &line["error"]), (&json!(false), &json!(true), &json!("conflicts")));
        assert_eq!(line["conflicts"][0]["path"], "a.txt");
        assert_eq!(line["conflicts"][0]["kind"], "changed");
        assert_eq!(line["conflicts"][1]["kind"], "occupied");
        assert!(line["conflicts"][1]["message"].as_str().is_some_and(|m| line["message"].as_str().unwrap().contains(m)));

        assert_eq!(pc.exit(&["apply", DONE]).await, 1);
        assert_eq!(read(&pc.app.join("a.txt")), "mine\n");
        assert_eq!(read(&pc.app.join("sub/b.txt")), "mine too\n");
        assert_eq!(counts(&pc.dir), (0, 1), "it can still be applied later");
    }

    #[tokio::test]
    async fn a_discarded_result_is_gone_and_the_folder_untouched() {
        let pc = Computer::new();
        pc.done();
        assert_eq!(pc.go(&["discard", DONE]).unwrap().json["task"]["state"], "discarded");
        assert_eq!(read(&pc.app.join("a.txt")), "old\n");
        let shown = pc.go(&["show", DONE]).unwrap();
        assert_eq!(shown.json["diff"], "");
        assert!(!shown.text.contains("tasks apply"), "{}", shown.text);
        assert!(matches!(pc.refused(&["apply", DONE]), ApplyError::NotReady(TaskState::Discarded)));
    }

    #[test]
    fn a_cancel_is_left_to_the_server_or_settled_here_when_that_is_gone() {
        let pc = Computer::new();
        pc.task(DONE, json!({ "state": "running", "endedAtMs": null }));
        // What a server at work holds.
        let server = teamproxy_platform::try_lock_private_file(&pc.dir.join("tasks/run.lock")).unwrap().unwrap();
        let asked = pc.go(&["cancel", DONE]).unwrap();
        assert!(asked.text.contains("1초쯤 안에") && asked.json["task"]["cancelRequested"] == true, "{}", asked.text);
        assert!(pc.go(&["show", DONE]).unwrap().text.ends_with("멈추는 중입니다."));

        drop(server);
        let settled = pc.go(&["cancel", DONE]).unwrap();
        assert_eq!(settled.json["task"]["state"], "interrupted");
        assert!(settled.text.contains("이미 멈춰 있는 작업입니다: 중단됨"), "{}", settled.text);
        assert!(matches!(pc.refused(&["cancel", DONE]), ApplyError::NotReady(TaskState::Interrupted)));
    }

    #[tokio::test]
    async fn an_unknown_task_and_a_wrong_command_line_end_differently() {
        let pc = Computer::new();
        for word in ["show", "apply", "discard", "cancel"] {
            for id in [DONE, "../../app"] {
                assert_eq!(pc.refused(&[word, id]).code(), "not_found", "{word} {id}");
            }
            assert_eq!(pc.exit(&[word, DONE]).await, 1, "{word}");
            assert_eq!(pc.exit(&[word]).await, 2, "{word} without an id");
            assert_eq!(pc.exit(&[word, DONE, "now"]).await, 2, "{word} with too much");
        }
        assert_eq!(pc.exit(&["start"]).await, 2);
        assert_eq!(pc.exit(&["--json"]).await, 0);
    }

    #[test]
    fn times_read_as_a_person_says_them() {
        assert_eq!([0, 59_999, 60_000, 3_725_000].map(span_ko), ["0초", "59초", "1분 0초", "1시간 2분"]);
    }
}
