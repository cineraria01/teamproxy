//! Work ChatGPT hands over: Codex does it in a throwaway copy of an allowed folder, and the person
//! at this computer decides whether the result goes into the real one.
//!
//! - `copy.rs` makes the copy and reads what changed in it; `run.rs` runs Codex there, locked in by
//!   `profile.rs`; `store.rs` keeps the records; `apply.rs` writes into the real folder.
//! - [`Tasks`] is the server's side: one task at a time, started once however often it is asked
//!   for, stopped as soon as its permission ends, never started again by itself.
//! - `tool.rs` is what ChatGPT sees of it. It has no way to apply anything.
//! - The CLI and the app use [`list`], [`show`], [`apply`], [`discard`] and [`request_cancel`].

mod apply;
mod copy;
mod profile;
mod run;
mod store;
pub(super) mod tool;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use teamproxy_platform::PrivateFileLock;
use tokio::sync::{watch, Notify};

pub use apply::{apply, discard, ApplyError, Conflict, ConflictKind};
pub use store::{list, Change, ChangeKind, TaskRecord, TaskState};

use super::access::{is_invisible, Deny};
use super::config::{self, AllowedFolder};
use super::owner::{self, Owner};
use crate::config::now_ms;
use run::{End, Job};

/// Longest a task may run.
const TASK_LIMIT: Duration = Duration::from_secs(60 * 60);
/// A task does not start with less free space than this: builds in the copy take gigabytes.
const MIN_FREE_BYTES: u64 = 10 * 1024 * 1024 * 1024;
/// How long a server on its way out waits for its task to be gone.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(20);

/// How tasks are run on this computer.
#[derive(Debug, Clone)]
pub struct Runtime {
    /// Port of the `teamcodex` server the tasks' Codex goes through.
    pub port: u16,
    /// The Codex program; `None` looks it up when a task starts.
    pub codex: Option<PathBuf>,
    /// The settings of the user's own Codex. Only its model is taken from there.
    pub codex_config: PathBuf,
    pub limit: Duration,
    pub min_free_bytes: u64,
}

impl Runtime {
    pub fn new(port: u16) -> Self {
        Self {
            port,
            codex: None,
            codex_config: teamproxy_platform::home_dir().join(".codex").join("config.toml"),
            limit: TASK_LIMIT,
            min_free_bytes: MIN_FREE_BYTES,
        }
    }
}

/// Why a running task is stopped from outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stop {
    /// By ChatGPT or the person at this computer.
    Cancelled,
    /// A switch was turned off, the folder removed or the account reset.
    NotAllowed,
    /// The server is going away.
    Shutdown,
}

struct Running {
    id: String,
    folder: PathBuf,
    owner: String,
    instructions_sha256: String,
    stop: watch::Sender<Option<Stop>>,
}

/// What is asked for.
pub(super) struct Order {
    pub folder: AllowedFolder,
    pub owner: String,
    pub instructions: String,
    pub request_id: Option<String>,
}

pub(super) struct Started {
    pub task: TaskRecord,
    /// It was asked for before: nothing new was started.
    pub again: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum StartError {
    Deny(Deny),
    /// This other task is still running.
    Busy(String),
}

impl From<Deny> for StartError {
    fn from(deny: Deny) -> Self {
        Self::Deny(deny)
    }
}

/// The tasks of one state folder, run by this server.
pub struct Tasks {
    dir: PathBuf,
    runtime: Runtime,
    running: Mutex<Option<Running>>,
    /// Tasks at work, for the upgrade watcher (see [`Tasks::count`]).
    at_work: AtomicUsize,
    closed: AtomicBool,
    /// The server's own flag: once set, nothing new starts.
    draining: Arc<AtomicBool>,
    changed: Notify,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Held by the server that runs a task, for as long as it does. Whoever gets it knows that a
/// record still saying `running` belongs to a server that is gone.
fn run_lock(dir: &Path) -> anyhow::Result<Option<PrivateFileLock>> {
    teamproxy_platform::create_private_dir_all(&store::tasks_dir(dir))?;
    Ok(teamproxy_platform::try_lock_private_file(&store::tasks_dir(dir).join("run.lock"))?)
}

/// Stop what a server that is gone left running, and say so in the records. A copy it had no time
/// to delete goes too.
fn settle_orphans(dir: &Path, _held: &PrivateFileLock) {
    for task in list(dir) {
        if task.state != TaskState::Running {
            if let Err(e) = store::remove_work(dir, &task.id) {
                tracing::warn!("[ChatGPT tools] could not delete the copy of an ended task: {e:#}");
            }
            continue;
        }
        let pid = task.process.as_ref().filter(|p| p.is_alive()).map(|p| p.pid);
        run::stop_processes(dir, &task.id, pid);
        let settled = store::remove_work(dir, &task.id)
            .and_then(|()| store::remove_changes(dir, &task.id))
            .and_then(|()| finish(dir, &task.id, End::Stopped(Stop::Shutdown)));
        if let Err(e) = settled {
            tracing::warn!("[ChatGPT tools] could not settle an interrupted task: {e:#}");
        }
    }
}

fn finish(dir: &Path, id: &str, end: End) -> anyhow::Result<()> {
    let (state, why) = match &end {
        End::Completed { .. } => (TaskState::Completed, None),
        End::Failed(why) => (TaskState::Failed, Some((why.reason, why.message))),
        End::TimedOut => (TaskState::TimedOut, Some(("timed_out", "제한 시간을 넘겨 멈췄습니다."))),
        End::Stopped(Stop::Cancelled) => (TaskState::Cancelled, Some(("cancelled", "취소했습니다."))),
        End::Stopped(Stop::NotAllowed) => (
            TaskState::Cancelled,
            Some(("not_allowed", "맡기기나 보기가 꺼졌거나, 폴더나 연결한 계정이 바뀌어 멈췄습니다.")),
        ),
        End::Stopped(Stop::Shutdown) => (
            TaskState::Interrupted,
            Some(("interrupted", "teamcodex 서버가 내려가 멈췄습니다. 저절로 다시 하지 않습니다.")),
        ),
    };
    store::update(dir, id, |t| {
        t.state = state;
        t.reason = why.map(|(code, _)| code.to_string());
        t.message = why.map(|(_, message)| message.to_string());
        t.ended_at_ms = Some(now_ms());
        t.process = None;
        match end {
            End::Completed { summary, changes } => {
                t.summary = summary;
                t.changes = changes.list;
                t.secret_files = changes.secret_files;
                t.left_out = changes.left_out;
            }
            End::Failed(why) => t.detail = Some(why.detail),
            End::TimedOut | End::Stopped(_) => {}
        }
        Ok(())
    })?;
    Ok(())
}

impl Tasks {
    /// `draining` is the server's flag for "going away": no task starts once it is set.
    pub fn new(dir: PathBuf, runtime: Runtime, draining: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            dir,
            runtime,
            running: Mutex::new(None),
            at_work: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            draining,
            changed: Notify::new(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// How many tasks are at work (0 or 1). Whoever sets the `draining` flag and then sees 0 can
    /// rely on it: a start counts itself first and looks at the flag after.
    pub fn count(&self) -> usize {
        self.at_work.load(Ordering::SeqCst)
    }

    /// After a start of the server: settle what an earlier one left behind.
    pub fn recover(&self) {
        if list(&self.dir).is_empty() {
            return;
        }
        if let Ok(Some(held)) = run_lock(&self.dir) {
            settle_orphans(&self.dir, &held);
        }
    }

    /// Start a task, or find the one that this very order already started. Blocks: call it off the
    /// async threads (but inside the runtime, where the task is going to run).
    pub(super) fn start(self: &Arc<Self>, order: &Order) -> Result<Started, StartError> {
        let request_sha256 = order.request_id.as_ref().map(|id| copy::sha256(id.as_bytes()));
        let instructions_sha256 = copy::sha256(order.instructions.as_bytes());
        let mut running = lock(&self.running);

        let mine = |t: &TaskRecord| t.owner == order.owner && t.folder == order.folder.path;
        let known = list(&self.dir).into_iter().find(|t| {
            mine(t) && t.request_sha256.is_some() && t.request_sha256 == request_sha256
                && t.instructions_sha256 == instructions_sha256
        });
        if let Some(task) = known {
            return Ok(Started { task, again: true });
        }
        if let Some(now) = running.as_ref() {
            let same = now.folder == order.folder.path
                && now.owner == order.owner
                && now.instructions_sha256 == instructions_sha256;
            return match store::load(&self.dir, &now.id).filter(|_| same) {
                Some(task) => Ok(Started { task, again: true }),
                None => Err(StartError::Busy(now.id.clone())),
            };
        }

        self.at_work.fetch_add(1, Ordering::SeqCst);
        let started = self.start_new(order, request_sha256, instructions_sha256);
        match started {
            Ok((task, job)) => {
                *running = Some(job);
                Ok(Started { task, again: false })
            }
            Err(e) => {
                self.at_work.fetch_sub(1, Ordering::SeqCst);
                Err(e)
            }
        }
    }

    fn start_new(
        self: &Arc<Self>,
        order: &Order,
        request_sha256: Option<String>,
        instructions_sha256: String,
    ) -> Result<(TaskRecord, Running), StartError> {
        if self.draining.load(Ordering::SeqCst) || self.closed.load(Ordering::SeqCst) {
            return Err(Deny::ServerStopping.into());
        }
        let Some(held) = run_lock(&self.dir).map_err(|_| Deny::TaskFailed)? else {
            // Another server works on the same state folder.
            let other = list(&self.dir).into_iter().find(|t| t.state == TaskState::Running);
            return Err(other.map_or(StartError::Deny(Deny::TaskFailed), |t| StartError::Busy(t.id)));
        };
        settle_orphans(&self.dir, &held);
        let free = teamproxy_platform::available_disk_bytes(&self.dir);
        if free.is_none_or(|free| free < self.runtime.min_free_bytes) {
            return Err(Deny::DiskLow.into());
        }
        store::prune(&self.dir);

        let task = TaskRecord {
            id: store::new_id(),
            project: order.folder.name.clone(),
            folder: order.folder.path.clone(),
            state: TaskState::Running,
            started_at_ms: now_ms(),
            ended_at_ms: None,
            owner: order.owner.to_string(),
            request_sha256,
            instructions_sha256: instructions_sha256.clone(),
            reason: None,
            message: None,
            detail: None,
            summary: None,
            changes: Vec::new(),
            secret_files: 0,
            left_out: 0,
            process: None,
            cancel_requested: false,
        };
        store::create(&self.dir, &task, &order.instructions).map_err(|_| Deny::TaskFailed)?;
        let (stop, stopped) = watch::channel(None);
        let job = Job {
            dir: self.dir.clone(),
            id: task.id.clone(),
            folder: task.folder.clone(),
            instructions: order.instructions.to_string(),
            runtime: self.runtime.clone(),
        };
        let me = self.clone();
        tokio::spawn(async move { me.work(job, stopped, held).await });
        let running = Running {
            id: task.id.clone(),
            folder: task.folder.clone(),
            owner: task.owner.clone(),
            instructions_sha256,
            stop,
        };
        Ok((task, running))
    }

    /// One task from its start to its record's last state.
    async fn work(self: Arc<Self>, job: Job, stopped: watch::Receiver<Option<Stop>>, held: PrivateFileLock) {
        let end = run::run(&job, stopped).await;
        let (dir, id) = (job.dir.clone(), job.id.clone());
        let settled = tokio::task::spawn_blocking(move || {
            // The record first says what became of the task; a copy that cannot be deleted now
            // goes with the record later.
            let kept = finish(&dir, &id, end);
            store::remove_work(&dir, &id).and(kept)
        })
        .await;
        if let Err(e) = settled.map_err(anyhow::Error::from).and_then(|r| r) {
            tracing::warn!("[ChatGPT tools] could not finish a task's record: {e:#}");
        }
        drop(held);
        *lock(&self.running) = None;
        self.at_work.fetch_sub(1, Ordering::SeqCst);
        self.changed.notify_waiters();
    }

    /// Wait until the task `id` is no longer at work here, for at most `limit`.
    pub(super) async fn wait(&self, id: &str, limit: Duration) {
        let ended = async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                // Counted as waiting before the look, so an end in between is not missed.
                changed.as_mut().enable();
                if lock(&self.running).as_ref().is_none_or(|r| r.id != id) {
                    return;
                }
                changed.await;
            }
        };
        let _ = tokio::time::timeout(limit, ended).await;
    }

    fn stop(&self, id: &str, why: Stop) {
        if let Some(now) = lock(&self.running).as_ref().filter(|r| r.id == id) {
            // The first reason counts.
            now.stop.send_if_modified(|stop| {
                let first = stop.is_none();
                if first {
                    *stop = Some(why);
                }
                first
            });
        }
    }

    pub(super) fn cancel(&self, id: &str) {
        self.stop(id, Stop::Cancelled);
    }

    /// Look at the settings of this moment and stop the running task when they no longer allow
    /// it, or when the person at this computer asked for that. Called every second.
    pub fn check(&self) {
        let Some((id, owner)) = lock(&self.running).as_ref().map(|r| (r.id.clone(), r.owner.clone())) else {
            return;
        };
        let Some(task) = store::load(&self.dir, &id) else {
            return self.stop(&id, Stop::NotAllowed);
        };
        if task.cancel_requested {
            return self.stop(&id, Stop::Cancelled);
        }
        let allowed = config::load(&self.dir)
            .is_ok_and(|cfg| cfg.tools_enabled && cfg.tasks_enabled && task.is_for(&cfg.folders))
            && owner::load(&self.dir) == Owner::Pinned(owner);
        if !allowed {
            self.stop(&id, Stop::NotAllowed);
        }
    }

    /// The server goes away: stop the running task with everything it started, and wait for that.
    pub async fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let running = lock(&self.running).as_ref().map(|r| r.id.clone());
        if let Some(id) = running {
            self.stop(&id, Stop::Shutdown);
            // No longer than whoever stops this server waits for it: what is not settled by then is
            // settled by the next one.
            self.wait(&id, SHUTDOWN_WAIT).await;
        }
    }
}

/// One task with everything the person at this computer decides on.
#[derive(Debug, Clone)]
pub struct TaskDetails {
    pub task: TaskRecord,
    pub instructions: String,
    pub diff: String,
}

pub fn show(dir: &Path, id: &str) -> Option<TaskDetails> {
    Some(TaskDetails {
        task: store::load(dir, id)?,
        instructions: store::instructions(dir, id).unwrap_or_default(),
        diff: store::diff(dir, id),
    })
}

/// Ask the server to stop the task `id` (it looks every second). A task whose server is gone is
/// settled right here.
pub fn request_cancel(dir: &Path, id: &str) -> Result<TaskRecord, ApplyError> {
    let task = store::load(dir, id).ok_or(ApplyError::NotFound)?;
    if task.state != TaskState::Running {
        return Err(ApplyError::NotReady(task.state));
    }
    if let Some(held) = run_lock(dir)? {
        settle_orphans(dir, &held);
        return store::load(dir, id).ok_or(ApplyError::NotFound);
    }
    Ok(store::update(dir, id, |t| {
        t.cancel_requested = true;
        Ok(())
    })?)
}

/// `text` as it can be shown to a person who has to judge it: characters that move the cursor,
/// recolor or reorder text (terminal escapes, bidirectional marks) appear as `\u{…}`.
pub fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if is_invisible(c) || (c.is_control() && !matches!(c, '\n' | '\t')) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}
