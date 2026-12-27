//! What is kept of every task: `<state folder>/tasks/<id>/` (0700) with `task.json`, the
//! instructions, and — once it is done — the diff and the new content of the changed files. The
//! copy Codex works in (`work/`) is deleted as soon as the task ends.

use anyhow::{anyhow, bail, Context as _, Result};
use rand::RngCore as _;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::super::config::{with_state_lock, write_json, AllowedFolder};
use super::copy::{sha256, Changes};
use crate::config::now_ms;

/// Ended tasks kept: the newest ones, and none older than this.
const KEEP_TASKS: usize = 30;
const KEEP_FOR: Duration = Duration::from_secs(14 * 24 * 3600);
const ID_PREFIX: &str = "task-";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Running,
    /// Done; its changes wait for the person at this computer.
    Completed,
    Failed,
    Cancelled,
    TimedOut,
    /// The server went away while it ran. Never started again by itself.
    Interrupted,
    /// Its changes are being written, or that was cut short: `apply` again finishes it.
    Applying,
    Applied,
    /// Its changes were thrown away.
    Discarded,
}

impl TaskState {
    pub fn label_ko(self) -> &'static str {
        match self {
            Self::Running => "하는 중",
            Self::Completed => "끝남(적용 전)",
            Self::Failed => "실패",
            Self::Cancelled => "취소됨",
            Self::TimedOut => "시간 초과",
            Self::Interrupted => "중단됨",
            Self::Applying => "적용 중(또는 적용하다 멈춤)",
            Self::Applied => "적용함",
            Self::Discarded => "버림",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

/// One file the task changed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub path: String,
    pub kind: ChangeKind,
    /// SHA-256 of the file as it was when the task was given (`None` for an added one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha256: Option<String>,
    /// SHA-256 of the new content (`None` for a deleted one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_sha256: Option<String>,
    pub executable: bool,
    /// Whether the file became executable, or stopped being so.
    #[serde(default)]
    pub executable_changed: bool,
    #[serde(default)]
    pub binary: bool,
}

/// A process as it can be recognized later: a pid alone may have been given to another one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProcessMark {
    pub pid: u32,
    pub start_token: String,
}

impl ProcessMark {
    pub fn of(pid: u32) -> Option<Self> {
        let start_token = teamproxy_platform::process_start_token(pid)?;
        Some(Self { pid, start_token })
    }

    pub fn is_alive(&self) -> bool {
        teamproxy_platform::process_started_as(self.pid, &self.start_token) == Some(true)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TaskRecord {
    pub id: String,
    pub project: String,
    pub folder: PathBuf,
    pub state: TaskState,
    pub started_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
    /// Hash of the ChatGPT account that gave it: another account never sees it.
    pub owner: String,
    /// Hash of the tunnel request that gave it: the same request again starts nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_sha256: Option<String>,
    pub instructions_sha256: String,
    /// Why it did not complete: a code, and the same in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// What exactly went wrong. It may name things of this computer: never sent to ChatGPT.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Codex's last words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default)]
    pub changes: Vec<Change>,
    /// New files whose name looks like a secret: neither shown nor applied, only counted.
    #[serde(default)]
    pub secret_files: usize,
    /// Links, submodules and the like the task made: neither shown nor applied.
    #[serde(default)]
    pub left_out: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<ProcessMark>,
    /// The person at this computer asked for it to be stopped.
    #[serde(default)]
    pub cancel_requested: bool,
}

impl TaskRecord {
    /// Whether the folder it worked for is still allowed, under the same name and path.
    pub fn is_for(&self, folders: &[AllowedFolder]) -> bool {
        folders.iter().any(|f| f.name == self.project && f.path == self.folder)
    }
}

pub fn new_id() -> String {
    let mut bytes = [0u8; 8];
    rand::rng().fill_bytes(&mut bytes);
    format!("{ID_PREFIX}{}", hex::encode(bytes))
}

/// Whether `id` can be one of ours. Checked before it becomes part of a path.
fn valid_id(id: &str) -> bool {
    id.strip_prefix(ID_PREFIX)
        .is_some_and(|hex| hex.len() == 16 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

pub(super) fn tasks_dir(dir: &Path) -> PathBuf {
    dir.join("tasks")
}

pub(super) fn task_dir(dir: &Path, id: &str) -> PathBuf {
    tasks_dir(dir).join(id)
}

pub(super) fn work_dir(dir: &Path, id: &str) -> PathBuf {
    task_dir(dir, id).join("work")
}

fn record_path(dir: &Path, id: &str) -> PathBuf {
    task_dir(dir, id).join("task.json")
}

fn instructions_path(dir: &Path, id: &str) -> PathBuf {
    task_dir(dir, id).join("instructions.txt")
}

pub(super) fn diff_path(dir: &Path, id: &str) -> PathBuf {
    task_dir(dir, id).join("changes.diff")
}

/// Where the new content of `changes[index]` is kept.
fn content_path(dir: &Path, id: &str, index: usize) -> PathBuf {
    task_dir(dir, id).join("files").join(index.to_string())
}

/// The new content of `changes[index]` (empty for a deleted file), if it is still the one kept.
pub(super) fn content(dir: &Path, id: &str, index: usize, change: &Change) -> Result<Vec<u8>> {
    let Some(sha) = &change.new_sha256 else {
        return Ok(Vec::new());
    };
    let content = fs::read(content_path(dir, id, index)).context("남겨 둔 바뀐 내용을 읽지 못했습니다")?;
    if sha256(&content) != *sha {
        bail!("남겨 둔 바뀐 내용이 깨졌습니다: {}", change.path);
    }
    Ok(content)
}

/// Keep what a task changed, for `apply` and for showing it.
pub(super) fn keep_changes(dir: &Path, id: &str, changes: &Changes) -> Result<()> {
    if changes.list.is_empty() {
        return Ok(());
    }
    teamproxy_platform::create_private_dir_all(&task_dir(dir, id).join("files"))?;
    for (i, content) in changes.contents.iter().enumerate() {
        if let Some(content) = content {
            teamproxy_platform::write_atomic_file(&content_path(dir, id, i), content, true)?;
        }
    }
    teamproxy_platform::write_atomic_file(&diff_path(dir, id), &changes.diff, true)
}

pub(super) fn create(dir: &Path, record: &TaskRecord, instructions: &str) -> Result<()> {
    teamproxy_platform::create_private_dir_all(&task_dir(dir, &record.id))?;
    teamproxy_platform::write_atomic_file(&instructions_path(dir, &record.id), instructions.as_bytes(), true)?;
    write_json(&record_path(dir, &record.id), record)
}

/// The task `id`; `None` when there is none (or its record cannot be read).
pub fn load(dir: &Path, id: &str) -> Option<TaskRecord> {
    if !valid_id(id) {
        return None;
    }
    let record: TaskRecord = serde_json::from_slice(&fs::read(record_path(dir, id)).ok()?).ok()?;
    (record.id == id).then_some(record)
}

/// Every task, newest first.
pub fn list(dir: &Path) -> Vec<TaskRecord> {
    let mut all: Vec<TaskRecord> = fs::read_dir(tasks_dir(dir))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| load(dir, entry.file_name().to_str()?))
        .collect();
    all.sort_by(|a, b| (b.started_at_ms, &b.id).cmp(&(a.started_at_ms, &a.id)));
    all
}

/// Change the record of `id` while nobody else does. An error from `change` leaves it as it was.
pub(super) fn update(
    dir: &Path,
    id: &str,
    change: impl FnOnce(&mut TaskRecord) -> Result<()>,
) -> Result<TaskRecord> {
    with_state_lock(dir, || {
        let mut record = load(dir, id).ok_or_else(|| anyhow!("작업 기록을 읽지 못했습니다: {id}"))?;
        change(&mut record)?;
        write_json(&record_path(dir, id), &record)?;
        Ok(record)
    })
}

pub fn instructions(dir: &Path, id: &str) -> Option<String> {
    load(dir, id)?;
    fs::read_to_string(instructions_path(dir, id)).ok()
}

/// The whole diff as it is on disk; empty when the task left none.
pub fn diff(dir: &Path, id: &str) -> String {
    let bytes = load(dir, id).and_then(|_| fs::read(diff_path(dir, id)).ok()).unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn remove_dir(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Delete the copy the task worked in, with everything built in it.
pub(super) fn remove_work(dir: &Path, id: &str) -> Result<()> {
    remove_dir(&work_dir(dir, id))
}

/// Delete the changes a task left; its record stays.
pub(super) fn remove_changes(dir: &Path, id: &str) -> Result<()> {
    remove_dir(&task_dir(dir, id).join("files"))?;
    match fs::remove_file(diff_path(dir, id)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Delete ended tasks beyond [`KEEP_TASKS`] or older than [`KEEP_FOR`].
pub(super) fn prune(dir: &Path) {
    let oldest = now_ms() - KEEP_FOR.as_millis() as i64;
    let ended = list(dir).into_iter().filter(|t| !matches!(t.state, TaskState::Running | TaskState::Applying));
    for (i, task) in ended.enumerate() {
        if i >= KEEP_TASKS || task.ended_at_ms.unwrap_or(task.started_at_ms) < oldest {
            if let Err(e) = remove_dir(&task_dir(dir, &task.id)) {
                tracing::warn!("[ChatGPT tools] could not delete an old task: {e:#}");
            }
        }
    }
}

#[cfg(test)]
pub(super) fn sample(project: &str, folder: &Path) -> TaskRecord {
    TaskRecord {
        id: new_id(),
        project: project.into(),
        folder: folder.into(),
        state: TaskState::Completed,
        started_at_ms: now_ms(),
        ended_at_ms: Some(now_ms()),
        owner: "ab".repeat(32),
        request_sha256: None,
        instructions_sha256: "cd".repeat(32),
        reason: None,
        message: None,
        detail: None,
        summary: None,
        changes: Vec::new(),
        secret_files: 0,
        left_out: 0,
        process: None,
        cancel_requested: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_never_leads_out_of_the_tasks_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let task = sample("p", tmp.path());
        create(tmp.path(), &task, "do it").unwrap();
        assert_eq!(load(tmp.path(), &task.id), Some(task.clone()));
        assert_eq!(instructions(tmp.path(), &task.id).as_deref(), Some("do it"));
        for path in [record_path(tmp.path(), &task.id), instructions_path(tmp.path(), &task.id)] {
            assert_ne!(teamproxy_platform::file_is_private(&path), Some(false));
        }
        let up = format!("../tasks/{}", task.id);
        for id in ["", "..", "task-", "task-../../../../etc", "TASK-0123456789abcdef", up.as_str()] {
            assert_eq!(load(tmp.path(), id), None, "{id}");
        }
    }

    #[test]
    fn old_and_surplus_tasks_go_but_never_one_at_work() {
        let tmp = tempfile::tempdir().unwrap();
        let old = now_ms() - KEEP_FOR.as_millis() as i64 - 60_000;
        let add = |state: TaskState, at: i64| {
            let task = TaskRecord { state, started_at_ms: at, ended_at_ms: Some(at), ..sample("p", tmp.path()) };
            create(tmp.path(), &task, "x").unwrap();
            task.id
        };
        let kept = [add(TaskState::Running, old), add(TaskState::Applying, old)];
        let gone = add(TaskState::Completed, old);
        for i in 0..KEEP_TASKS as i64 + 3 {
            add(TaskState::Applied, now_ms() - i);
        }
        prune(tmp.path());
        let left: Vec<String> = list(tmp.path()).into_iter().map(|t| t.id).collect();
        assert_eq!(left.len(), KEEP_TASKS + kept.len());
        assert!(kept.iter().all(|id| left.contains(id)) && !left.contains(&gone));
    }
}
