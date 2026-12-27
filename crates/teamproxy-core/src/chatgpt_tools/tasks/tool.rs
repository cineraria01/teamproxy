//! `task_start`, `task_status` and `task_cancel` as ChatGPT sees them. What leaves here is only
//! about tasks of the calling account in folders that are still allowed, and has passed
//! `redact.rs`.

use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::super::access::Deny;
use super::super::config::ToolsConfig;
use super::super::mcp::Refusal;
use super::super::redact::redact_tokens;
use super::super::tools::{blocking, bounded, find_project, page, parse_args, Tool};
use super::store::{self, TaskRecord, TaskState};
use super::{Order, StartError, Tasks};
use crate::config::now_ms;

const MAX_INSTRUCTION_CHARS: usize = 20_000;
/// The tunnel gives a call 90 seconds until its answer must be ready.
const MAX_WAIT_SECONDS: usize = 60;
/// An answer is out this long before its deadline, however long it was asked to wait.
const WAIT_RESERVE: Duration = Duration::from_secs(10);
/// How long a cancel waits for the task to be gone.
const CANCEL_WAIT: Duration = Duration::from_secs(20);
const LISTED_TASKS: usize = 20;
const LISTED_FILES: usize = 300;
const DIFF_PAGE_LINES: usize = 1500;

/// The tools as MCP `tools/list` describes them.
pub(in super::super) fn catalog() -> Vec<Value> {
    let hints = |read_only: bool, again: bool| {
        json!({ "readOnlyHint": read_only, "destructiveHint": false, "idempotentHint": again, "openWorldHint": false })
    };
    vec![
        json!({
            "name": Tool::TaskStart.name(),
            "title": "일 맡기기",
            "description": "Hand work on a project to Codex on the user's computer. It works in a throwaway copy without network access; the project folder itself is NOT changed until the user applies the result on their computer. Returns a `task_id` at once: follow it with `task_status`. One task runs at a time. Write complete instructions: Codex sees only these and the project's files.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "A name from `projects`." },
                    "instructions": { "type": "string", "minLength": 1, "maxLength": MAX_INSTRUCTION_CHARS, "description": "What to do, and how to check that it is done." }
                },
                "required": ["project", "instructions"],
                "additionalProperties": false
            },
            "annotations": hints(false, true)
        }),
        json!({
            "name": Tool::TaskStatus.name(),
            "title": "맡긴 일 보기",
            "description": "How a task is doing and, once it is done, its summary, changed files and diff. Without `task_id`: the recent tasks. When `next_diff_offset` is not null there is more of the diff: call again with it as `diff_offset`. `hidden` is true when text that looks like a secret was replaced.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "From `task_start`." },
                    "wait_seconds": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_SECONDS, "description": "Wait up to this long for a running task to end (default 0)." },
                    "diff_offset": { "type": "integer", "minimum": 1, "description": "First line of the diff to show, from 1 (default 1)." }
                },
                "additionalProperties": false
            },
            "annotations": hints(true, true)
        }),
        json!({
            "name": Tool::TaskCancel.name(),
            "title": "맡긴 일 멈추기",
            "description": "Stop a running task. Its unfinished work is thrown away; the project folder was never touched.",
            "inputSchema": {
                "type": "object",
                "properties": { "task_id": { "type": "string", "description": "From `task_start`." } },
                "required": ["task_id"],
                "additionalProperties": false
            },
            "annotations": hints(false, true)
        }),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartArgs {
    project: String,
    instructions: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusArgs {
    task_id: Option<String>,
    wait_seconds: Option<usize>,
    diff_offset: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelArgs {
    task_id: String,
}

/// Who asks, already authorized, and with which settings.
pub(in super::super) struct Asked<'a> {
    pub cfg: &'a ToolsConfig,
    pub owner: &'a str,
    pub request_id: Option<&'a str>,
    pub deadline: Instant,
}

impl Asked<'_> {
    /// The task `id`, if this caller may know of it.
    pub fn find(&self, dir: &Path, id: &str) -> Option<TaskRecord> {
        store::load(dir, id).filter(|t| self.may_see(t))
    }

    fn may_see(&self, task: &TaskRecord) -> bool {
        task.owner == self.owner && task.is_for(&self.cfg.folders)
    }
}

pub(in super::super) async fn run(
    tool: Tool,
    tasks: &Arc<Tasks>,
    asked: &Asked<'_>,
    args: &Map<String, Value>,
) -> Result<Value, Refusal> {
    match tool {
        Tool::TaskStart => start(tasks, asked, parse_args(args)?).await,
        Tool::TaskStatus => status(tasks, asked, parse_args(args)?).await,
        Tool::TaskCancel => {
            let CancelArgs { task_id } = parse_args(args)?;
            asked.find(tasks.dir(), &task_id).ok_or(Deny::UnknownTask)?;
            tasks.cancel(&task_id);
            tasks.wait(&task_id, CANCEL_WAIT).await;
            let task = asked.find(tasks.dir(), &task_id).ok_or(Deny::UnknownTask)?;
            Ok(brief(&task))
        }
        Tool::Projects | Tool::ReadFile | Tool::Search => Err(Deny::UnknownTool.into()),
    }
}

async fn start(tasks: &Arc<Tasks>, asked: &Asked<'_>, args: StartArgs) -> Result<Value, Refusal> {
    let text = args.instructions.trim();
    if text.is_empty() || text.contains('\0') || text.chars().count() > MAX_INSTRUCTION_CHARS {
        return Err(Deny::BadArguments.into());
    }
    let order = Order {
        folder: find_project(asked.cfg, &args.project)?.clone(),
        owner: asked.owner.to_string(),
        instructions: text.to_string(),
        request_id: asked.request_id.map(str::to_string),
    };
    // Files are read, and what a dead server left may have to be stopped first.
    let me = tasks.clone();
    let started = blocking(move || Ok(me.start(&order))).await?;
    let started = started.map_err(|e| match e {
        StartError::Deny(deny) => Refusal::from(deny),
        // Named only to the account and for the folders it belongs to.
        StartError::Busy(id) => Refusal {
            deny: Deny::TaskBusy,
            data: asked.find(tasks.dir(), &id).map(|t| json!({ "running_task_id": t.id })),
        },
    })?;
    let mut answer = brief(&started.task);
    answer["already_started"] = json!(started.again);
    answer["note"] = json!(note(&started.task));
    Ok(answer)
}

async fn status(tasks: &Arc<Tasks>, asked: &Asked<'_>, args: StatusArgs) -> Result<Value, Refusal> {
    let wait = match args.wait_seconds {
        None | Some(0) => 0,
        given => bounded(given, 0, MAX_WAIT_SECONDS)?,
    };
    let offset = args.diff_offset.unwrap_or(1);
    if offset == 0 {
        return Err(Deny::BadArguments.into());
    }
    let dir = tasks.dir().to_path_buf();
    let Some(id) = args.task_id else {
        let mine: Vec<Value> =
            store::list(&dir).iter().filter(|t| asked.may_see(t)).take(LISTED_TASKS).map(brief).collect();
        return Ok(json!({ "tasks": mine }));
    };
    asked.find(&dir, &id).ok_or(Deny::UnknownTask)?;
    let left = asked.deadline.saturating_duration_since(Instant::now()).saturating_sub(WAIT_RESERVE);
    tasks.wait(&id, Duration::from_secs(wait as u64).min(left)).await;
    let task = asked.find(&dir, &id).ok_or(Deny::UnknownTask)?;
    Ok(blocking(move || Ok(whole(&dir, &task, offset))).await?)
}

/// What one line about a task says.
fn brief(task: &TaskRecord) -> Value {
    let end = task.ended_at_ms.unwrap_or_else(now_ms);
    let mut out = json!({
        "task_id": task.id,
        "project": task.project,
        "status": task.state,
        "elapsed_seconds": (end - task.started_at_ms).max(0) / 1000,
    });
    if let Some(reason) = &task.reason {
        out["error"] = json!({ "type": reason, "message": task.message });
    }
    out
}

fn note(task: &TaskRecord) -> String {
    match task.state {
        TaskState::Running => "Codex가 사본에서 일하는 중입니다. 원래 폴더는 바뀌지 않습니다.".into(),
        TaskState::Completed if task.changes.is_empty() => "바뀐 파일이 없습니다.".into(),
        TaskState::Completed => format!(
            "아직 원래 폴더는 그대로입니다. 사용자가 컴퓨터에서 적용해야 바뀝니다: `teamproxy chatgpt-tools tasks apply {}`",
            task.id
        ),
        TaskState::Applying => "사용자가 원래 폴더에 적용하는 중이거나, 적용이 도중에 멈췄습니다.".into(),
        TaskState::Applied => "사용자가 원래 폴더에 적용했습니다.".into(),
        TaskState::Discarded => "사용자가 결과를 버렸습니다. 원래 폴더는 그대로입니다.".into(),
        TaskState::Failed | TaskState::Cancelled | TaskState::TimedOut | TaskState::Interrupted => {
            "결과가 남지 않았습니다. 원래 폴더는 그대로입니다.".into()
        }
    }
}

fn whole(dir: &Path, task: &TaskRecord, offset: usize) -> Value {
    let mut out = brief(task);
    out["note"] = json!(note(task));
    if !matches!(task.state, TaskState::Completed | TaskState::Applying | TaskState::Applied) {
        return out;
    }
    let mut hidden = false;
    let mut clean = |text: &str| {
        let shown = redact_tokens(text);
        hidden |= shown != text;
        shown.into_owned()
    };
    let summary = task.summary.as_deref().map(&mut clean);
    let files: Vec<Value> = task
        .changes
        .iter()
        .take(LISTED_FILES)
        .map(|c| {
            json!({ "path": clean(&c.path), "change": c.kind, "binary": c.binary, "executable_changed": c.executable_changed })
        })
        .collect();
    let diff = clean(&store::diff(dir, &task.id));
    let shown = page("", "", &diff, offset, DIFF_PAGE_LINES);
    out["summary"] = json!(summary);
    out["files"] = json!(files);
    out["files_total"] = json!(task.changes.len());
    out["secret_files_left_out"] = json!(task.secret_files);
    out["other_files_left_out"] = json!(task.left_out);
    out["diff"] = shown["text"].clone();
    out["diff_offset"] = shown["offset"].clone();
    out["diff_total_lines"] = shown["total_lines"].clone();
    out["diff_truncated"] = shown["truncated"].clone();
    out["next_diff_offset"] = shown["next_offset"].clone();
    out["hidden"] = json!(hidden);
    out
}
