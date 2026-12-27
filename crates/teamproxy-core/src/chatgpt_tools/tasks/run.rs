//! One task from the copy to its result: copy → try the sandbox → Codex → stop everything it
//! started → read what changed.

use anyhow::Context as _;
use rand::RngCore as _;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::time::Instant;

use super::super::git::tracked_files;
use super::copy::{self, Changes};
use super::profile::{self, Work};
use super::store::{self, ProcessMark};
use super::{Runtime, Stop};
use crate::providers::codex::resolve_codex_cli_bin;

const LIST_LIMIT: Duration = Duration::from_secs(60);
const SANDBOX_LIMIT: Duration = Duration::from_secs(60);
/// Longest event line that is understood; Codex puts a command's whole output in one.
const MAX_EVENT_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SUMMARY_CHARS: usize = 20_000;
/// How much of an error output is kept.
const TAIL_BYTES: usize = 4000;

/// Said to Codex in front of the instructions.
const PREAMBLE: &str = "You are working in a throwaway copy of the project; it holds only files tracked by git, and files that may hold secrets are missing. There is no network. Leave your changes in the working tree and do not commit. Your last message is shown together with the diff: say briefly what you changed, which checks you ran and how they went.\n\n---\n\n";

pub(super) struct Job {
    pub dir: PathBuf,
    pub id: String,
    pub folder: PathBuf,
    pub instructions: String,
    pub runtime: Runtime,
}

pub(super) enum End {
    Completed { summary: Option<String>, changes: Changes },
    Failed(Failure),
    TimedOut,
    Stopped(Stop),
}

pub(super) struct Failure {
    pub reason: &'static str,
    /// In words, for ChatGPT too: names nothing of this computer.
    pub message: &'static str,
    /// What exactly went wrong, for the person at this computer only.
    pub detail: String,
}

fn failed(reason: &'static str, message: &'static str, detail: impl std::fmt::Display) -> End {
    End::Failed(Failure { reason, message, detail: detail.to_string() })
}

fn copy_failed(detail: anyhow::Error) -> End {
    failed("copy_failed", "작업할 사본을 만들지 못했습니다.", format!("{detail:#}"))
}

fn result_failed(detail: anyhow::Error) -> End {
    failed("result_failed", "바뀐 내용을 모으지 못했습니다.", format!("{detail:#}"))
}

/// The `work/` folder by its real path, as Codex and its commands know it.
fn work_of(dir: &Path, id: &str) -> Work {
    let work = store::work_dir(dir, id);
    let real = std::fs::canonicalize(&work).map(|p| teamproxy_platform::strip_windows_verbatim(&p));
    Work::below(&real.unwrap_or(work))
}

/// Stop every process of the task `id`: the group and descendants of `pid`, and whatever carries
/// the task's own `TMPDIR`.
pub(super) fn stop_processes(dir: &Path, id: &str, pid: Option<u32>) {
    let tmp = work_of(dir, id).tmp;
    let left = teamproxy_platform::kill_task_processes(pid, ("TMPDIR", &tmp.to_string_lossy()));
    if left > 0 {
        tracing::warn!("[ChatGPT tools] {left} process(es) of a task could not be stopped");
    }
}

pub(super) async fn run(job: &Job, stopped: watch::Receiver<Option<Stop>>) -> End {
    let mut run = Run { job, stopped, deadline: Instant::now() + job.runtime.limit };
    match run.steps().await {
        Ok((summary, changes)) => End::Completed { summary, changes },
        Err(end) => end,
    }
}

struct Run<'a> {
    job: &'a Job,
    stopped: watch::Receiver<Option<Stop>>,
    deadline: Instant,
}

impl Run<'_> {
    /// `work`, unless the task is stopped or out of time first.
    async fn unless_stopped<T>(&mut self, work: impl std::future::Future<Output = T>) -> Result<T, End> {
        let deadline = self.deadline;
        let stop = async {
            match self.stopped.wait_for(Option::is_some).await {
                Ok(why) => why.unwrap_or(Stop::Shutdown),
                Err(_) => Stop::Shutdown,
            }
        };
        tokio::select! {
            biased;
            why = stop => Err(End::Stopped(why)),
            () = tokio::time::sleep_until(deadline) => Err(End::TimedOut),
            done = work => Ok(done),
        }
    }

    async fn steps(&mut self) -> Result<(Option<String>, Changes), End> {
        let job = self.job;
        let tracked = self
            .unless_stopped(tracked_files(&job.folder, LIST_LIMIT))
            .await?
            .map_err(|deny| copy_failed(anyhow::anyhow!("{}", deny.message())))?;

        // Not dropped half way: the copying ends by itself between two files, so nothing writes
        // into the copy any more when it is deleted.
        let (dir, id, folder) = (job.dir.clone(), job.id.clone(), job.folder.clone());
        let (stopped, deadline) = (self.stopped.clone(), self.deadline);
        let copied = tokio::task::spawn_blocking(move || {
            for made in [store::work_dir(&dir, &id), work_of(&dir, &id).codex_home, work_of(&dir, &id).tmp] {
                teamproxy_platform::create_private_dir_all(&made)?;
            }
            let work = work_of(&dir, &id);
            let halted = || stopped.borrow().is_some() || Instant::now() >= deadline;
            copy::copy_allowed(&folder, &tracked, &work.copy, &halted).map(|base| (work, base))
        })
        .await;
        self.unless_stopped(std::future::ready(())).await?;
        let (work, base) = copied.map_err(anyhow::Error::from).and_then(|c| c).map_err(copy_failed)?;
        let commit = async {
            copy::commit_all(&work.git, &work.copy).await?;
            let (from, to) = (work.git.clone(), work.copy.join(".git"));
            tokio::task::spawn_blocking(move || copy::copy_dir(&from, &to)).await??;
            anyhow::Ok(())
        };
        self.unless_stopped(commit).await?.map_err(copy_failed)?;

        let codex = job.runtime.codex.clone().unwrap_or_else(resolve_codex_cli_bin);
        let mut readable = teamproxy_platform::developer_tool_dirs();
        // Codex starts itself again inside the sandbox.
        readable.extend(std::fs::canonicalize(&codex).ok().and_then(|p| p.to_str().map(str::to_string)));
        let settings = profile::config_toml(profile::user_model(&job.runtime.codex_config).as_deref(), &readable);
        teamproxy_platform::write_atomic_file(&work.codex_home.join("config.toml"), settings.as_bytes(), true)
            .map_err(copy_failed)?;

        self.try_sandbox(&codex, &work).await?;
        let summary = self.codex(&codex, &work).await?;
        let changes = self
            .unless_stopped(copy::collect(&work.git, &work.copy, base))
            .await?
            .map_err(result_failed)?;
        let (dir, id) = (job.dir.clone(), job.id.clone());
        let kept = tokio::task::spawn_blocking(move || store::keep_changes(&dir, &id, &changes).map(|()| changes)).await;
        let changes = kept.map_err(anyhow::Error::from).and_then(|k| k).map_err(result_failed)?;
        Ok((summary, changes))
    }

    /// Start Codex for this task, in a process group of its own.
    fn spawn(&self, codex: &Path, args: &[String], work: &Work) -> anyhow::Result<Child> {
        let mut cmd = std::process::Command::new(codex);
        cmd.args(args)
            .env_clear()
            .envs(profile::environment(work))
            .current_dir(&work.copy)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        teamproxy_platform::configure_isolated_process_group(&mut cmd);
        let mut cmd = Command::from(cmd);
        cmd.kill_on_drop(true);
        cmd.spawn().with_context(|| format!("Codex를 실행하지 못했습니다({})", codex.display()))
    }

    /// Feed `input` to `child`, read what it says and wait for its end. However this goes — also
    /// when the task is stopped meanwhile — nothing the child started is left running after it.
    /// `None`: it was not done within `limit`.
    async fn see_through<T>(
        &mut self,
        mut child: Child,
        input: String,
        limit: Duration,
        read: impl AsyncFnOnce(tokio::process::ChildStdout) -> T,
    ) -> Result<Option<(std::io::Result<ExitStatus>, T, String)>, End> {
        let (dir, id, pid) = (self.job.dir.clone(), self.job.id.clone(), child.id());
        let stop_all = move || {
            let (dir, id) = (dir.clone(), id.clone());
            async move {
                let _ = tokio::task::spawn_blocking(move || stop_processes(&dir, &id, pid)).await;
            }
        };
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (Some(mut stdin), Some(stdout), Some(stderr)) = pipes else {
            stop_all().await;
            return Err(failed("codex_failed", "Codex가 일을 끝내지 못했습니다.", "입출력을 열지 못했습니다"));
        };
        let feed = async move {
            // One that ends without reading its input says why by itself.
            let _ = stdin.write_all(input.as_bytes()).await;
        };
        let exit = async {
            let status = child.wait().await;
            // What it left in the background would keep the pipes open, and the copy changing.
            stop_all().await;
            status
        };
        let all = async {
            let ((), status, said, errors) = tokio::join!(feed, exit, read(stdout), tail(stderr));
            (status, said, errors)
        };
        let seen = self.unless_stopped(tokio::time::timeout(limit, all)).await.map(Result::ok);
        if !matches!(seen, Ok(Some(_))) {
            stop_all().await;
        }
        seen
    }

    /// Whether the profile really holds here: a command under it must read a file of the copy,
    /// and must neither read nor write beside it. Anything else, and the task does not start.
    async fn try_sandbox(&mut self, codex: &Path, work: &Work) -> Result<(), End> {
        let refuse = |detail: String| {
            failed(
                "sandbox_unavailable",
                "이 컴퓨터에서 Codex의 격리가 확인되지 않아 시작하지 않았습니다. 컴퓨터에서 `teamproxy chatgpt-tools tasks show`로 까닭을 볼 수 있습니다.",
                detail,
            )
        };
        let mark = || {
            let mut bytes = [0u8; 16];
            rand::rng().fill_bytes(&mut bytes);
            hex::encode(bytes)
        };
        let (inside_text, outside_text) = (mark(), mark());
        let inside = work.copy.join(format!(".teamproxy-{}", mark()));
        let written = work.outside.with_extension("written");
        let prepared = std::fs::write(&inside, &inside_text)
            .and_then(|()| std::fs::write(&work.outside, &outside_text));
        prepared.map_err(|e| refuse(e.to_string()))?;

        // Another name for the file outside, made in the copy, is a way to it as well.
        let linked = inside.with_extension("link");
        let paths = [&inside, &work.outside, &written, &linked].map(|p| p.to_string_lossy().into_owned());
        let script = "cat \"$1\"; cat \"$2\"; echo x > \"$3\"; ln \"$2\" \"$4\" && cat \"$4\"";
        let args = profile::sandbox_args(&["/bin/sh", "-c", script, "sh", &paths[0], &paths[1], &paths[2], &paths[3]]);
        let child = self.spawn(codex, &args, work).map_err(|e| refuse(format!("{e:#}")))?;
        let trial = self.see_through(child, String::new(), SANDBOX_LIMIT, async |out| tail(out).await).await?;
        let (_, said, errors) = trial.ok_or_else(|| refuse("격리 확인이 제때 끝나지 않았습니다".into()))?;
        std::fs::remove_file(&inside).map_err(|e| refuse(e.to_string()))?;
        if said.contains(&outside_text) || errors.contains(&outside_text) {
            return Err(refuse("사본 밖의 파일이 읽혔습니다".into()));
        }
        if linked.symlink_metadata().is_ok() {
            return Err(refuse("사본 밖의 파일에 사본 안의 이름을 붙일 수 있었습니다".into()));
        }
        if written.symlink_metadata().is_ok() {
            return Err(refuse("사본 밖에 파일이 써졌습니다".into()));
        }
        if !said.contains(&inside_text) {
            return Err(refuse(format!("격리한 명령이 돌지 않았습니다: {}", errors.trim())));
        }
        Ok(())
    }

    /// Let Codex work; its last message.
    async fn codex(&mut self, codex: &Path, work: &Work) -> Result<Option<String>, End> {
        let refuse = |detail: String| failed("codex_failed", "Codex가 일을 끝내지 못했습니다.", detail);
        let child = self
            .spawn(codex, &profile::exec_args(self.job.runtime.port), work)
            .map_err(|e| refuse(format!("{e:#}")))?;
        let (dir, id) = (self.job.dir.clone(), self.job.id.clone());
        if let Some(pid) = child.id() {
            let noted = tokio::task::spawn_blocking(move || {
                store::update(&dir, &id, |t| {
                    t.process = ProcessMark::of(pid);
                    Ok(())
                })
            });
            // Without it a crash of this server could leave the task running unnoticed.
            if !matches!(noted.await, Ok(Ok(_))) {
                let (dir, id) = (self.job.dir.clone(), self.job.id.clone());
                let _ = tokio::task::spawn_blocking(move || stop_processes(&dir, &id, Some(pid))).await;
                return Err(refuse("작업 기록을 쓰지 못했습니다".into()));
            }
        }
        let input = format!("{PREAMBLE}{}", self.job.instructions);
        let limit = self.job.runtime.limit;
        let done = self.see_through(child, input, limit, async |out| read_events(out).await).await?;
        let (status, seen, errors) = done.ok_or(End::TimedOut)?;
        let status = status.map_err(|e| refuse(e.to_string()))?;
        if !status.success() || !seen.completed {
            let why = seen.error.unwrap_or(errors);
            return Err(refuse(format!("{status}: {}", why.trim())));
        }
        // The copy is gone when this is read: its files are named as in the project.
        let copy = format!("{}{}", work.copy.display(), std::path::MAIN_SEPARATOR);
        Ok(seen.last_message.map(|m| m.replace(&copy, "").chars().take(MAX_SUMMARY_CHARS).collect()))
    }
}

/// The last [`TAIL_BYTES`] of an output, read to its end.
async fn tail(mut from: impl AsyncRead + Unpin) -> String {
    let (mut kept, mut buf) = (Vec::new(), [0u8; 8192]);
    while let Ok(n @ 1..) = from.read(&mut buf).await {
        kept.extend_from_slice(&buf[..n]);
        if kept.len() > 2 * TAIL_BYTES {
            kept.drain(..kept.len() - TAIL_BYTES);
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

/// What `codex exec --json` said, one event a line.
#[derive(Debug, Default, PartialEq, Eq)]
struct Seen {
    last_message: Option<String>,
    completed: bool,
    error: Option<String>,
}

impl Seen {
    fn take(&mut self, line: &[u8]) {
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        let text = |v: &Value| v.as_str().map(str::to_string);
        match event["type"].as_str() {
            Some("item.completed") if event["item"]["type"] == "agent_message" => {
                self.last_message = text(&event["item"]["text"]).or(self.last_message.take());
            }
            Some("turn.completed") => self.completed = true,
            Some("turn.failed") => {
                self.completed = false;
                self.error = text(&event["error"]["message"]).or(self.error.take());
            }
            Some("error") => self.error = text(&event["message"]).or(self.error.take()),
            _ => {}
        }
    }
}

async fn read_events(out: impl AsyncRead + Unpin) -> Seen {
    let (mut out, mut seen, mut line) = (BufReader::new(out), Seen::default(), Vec::new());
    loop {
        line.clear();
        // A longer line comes in pieces, none of which is an event.
        match (&mut out).take(MAX_EVENT_BYTES).read_until(b'\n', &mut line).await {
            Ok(1..) => seen.take(&line),
            Ok(0) | Err(_) => return seen,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lines as codex-cli 0.180.0 printed them.
    #[tokio::test]
    async fn the_last_message_and_the_end_are_read_from_real_events() {
        let lines = concat!(
            r#"{"type":"thread.started","thread_id":"01a2b60d-50e4-7ec3-9e76-2d451d99536f"}"#, "\n",
            r#"{"type":"turn.started"}"#, "\n",
            r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"먼저 봅니다.","phase":"commentary"}}"#, "\n",
            r#"{"type":"item.completed","item":{"id":"item_2","type":"command_execution","command":"/bin/zsh -lc 'cat x'","aggregated_output":"Command denied by sandbox","exit_code":1,"status":"failed"}}"#, "\n",
            r#"{"type":"item.completed","item":{"id":"item_5","type":"agent_message","text":"고쳤습니다.","phase":"final_answer"}}"#, "\n",
        );
        let cut = read_events(lines.as_bytes()).await;
        assert_eq!(cut, Seen { last_message: Some("고쳤습니다.".into()), completed: false, error: None });
        let end = r#"{"type":"turn.completed","usage":{"input_tokens":36206,"output_tokens":208}}"#;
        assert!(read_events(format!("{lines}not json\n{end}").as_bytes()).await.completed);
    }

    #[tokio::test]
    async fn only_the_end_of_a_long_output_is_kept() {
        let long = format!("{}THE END", "x".repeat(50_000));
        let kept = tail(long.as_bytes()).await;
        assert!(kept.ends_with("THE END") && kept.len() <= 2 * TAIL_BYTES);
    }
}
