//! The MCP process's job map: each task is one tokio task asking the Gemini web once.
//! Cancelling aborts the task, which drops the web call (the EGO child dies with it).
//!
//! Limits: one task at a time by default — the user's EGO browser runs one turn at a time, so a
//! second task is refused at once as busy (naming the running one) instead of queueing behind
//! it, and a task's time bound never includes waiting for another. Each ends after
//! `task_timeout` (the core's [`TASK_TIMEOUT`]), finished tasks are dropped after `keep_finished` and beyond `max_kept`. Every
//! task keeps its `JoinHandle` only while it runs: a finished task lets go of it in
//! [`Jobs`]'s own finish step, so tokio frees it at once (nothing waits for the next message or
//! for EOF to be reaped). [`Jobs::shutdown`] (stdin closed) cancels everything still running
//! and waits for those tasks to end.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::backend::{AskRequest, SendCheck, WebBackend, WebFailure, WebReply};
use teamproxy_core::gemini_mcp::{AccountMode, AccountRef, SendLatch, ThreadKind, TASK_TIMEOUT};

/// Bounds of the job map.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Tasks running at once (1: the browser runs one turn at a time).
    pub max_running: usize,
    /// Finished tasks kept for `gemini_task_status`.
    pub max_kept: usize,
    pub keep_finished: Duration,
    /// Longest a task may run before it fails as `timed_out`.
    pub task_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_running: 1,
            max_kept: 50,
            keep_finished: Duration::from_secs(3600),
            task_timeout: TASK_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Completed,
    Failed,
    NeedsApproval,
    Cancelled,
}

impl JobStatus {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::NeedsApproval => "needs_approval",
            Self::Cancelled => "cancelled",
        }
    }
}

/// What a new task asks.
#[derive(Debug, Clone)]
pub struct StartJob {
    pub prompt: String,
    pub account: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub conversation_key: Option<String>,
    pub images: Vec<String>,
}

struct Job {
    status: JobStatus,
    /// Optional account selector asked for (`None` = auto).
    requested_account: Option<String>,
    /// The model asked for, as given (`None` = the web's default).
    requested_model: Option<String>,
    /// Operating mode of the account that answered (`"agent"` or `"chat"`).
    mode: Option<AccountMode>,
    /// Public account reference of the account that answered (never raw email or hash).
    account: Option<AccountRef>,
    /// The model name the web reported for the answer, kept apart from the request.
    answered_by: Option<String>,
    /// Whether the turn continued a Gemini web thread (`"continued"`) or started a new one (`"new"`).
    thread: Option<ThreadKind>,
    /// Optional Korean explanation when a thread was reset or failed over to another account.
    thread_reason: Option<String>,
    effort: Option<String>,
    text: String,
    error: Option<WebFailure>,
    created_ms: i64,
    updated_ms: i64,
    seq: u64,
    finished: Option<Instant>,
    handle: Option<JoinHandle<()>>,
    /// Whether the question may have gone out, for a task stopped from outside.
    latch: SendLatch,
}

#[derive(Default)]
struct State {
    jobs: HashMap<String, Job>,
    seq: u64,
    closed: bool,
}

#[derive(Clone)]
pub struct Jobs {
    state: Arc<Mutex<State>>,
    changed: Arc<Notify>,
    limits: Limits,
    id_prefix: String,
}

fn now_ms() -> i64 {
    teamproxy_core::config::now_ms()
}

impl Jobs {
    pub fn new(limits: Limits) -> Self {
        Self {
            state: Arc::default(),
            changed: Arc::default(),
            limits,
            id_prefix: format!("gem-{:x}", now_ms() & 0xff_ffff),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Drop old finished jobs (past `keep_finished`, then the oldest beyond `max_kept`).
    pub fn prune(&self) {
        let mut st = self.lock();
        let keep = self.limits.keep_finished;
        st.jobs.retain(|_, j| j.finished.is_none_or(|t| t.elapsed() < keep));
        if st.jobs.len() > self.limits.max_kept {
            let mut finished: Vec<(u64, String)> = st
                .jobs
                .iter()
                .filter(|(_, j)| j.finished.is_some())
                .map(|(id, j)| (j.seq, id.clone()))
                .collect();
            finished.sort();
            let excess = st.jobs.len() - self.limits.max_kept;
            for (_, id) in finished.into_iter().take(excess) {
                st.jobs.remove(&id);
            }
        }
    }

    /// `(jobs in the map, tasks still holding a JoinHandle)`.
    pub fn counts(&self) -> (usize, usize) {
        let st = self.lock();
        (st.jobs.len(), st.jobs.values().filter(|j| j.handle.is_some()).count())
    }

    /// Start a task. Refused at once — before anything reaches the web — after shutdown or
    /// while `max_running` tasks run (busy: the message names the running task).
    pub fn start(&self, backend: Arc<dyn WebBackend>, check: SendCheck, job: StartJob) -> Result<String, String> {
        let mut st = self.lock();
        if st.closed {
            return Err("MCP 서버가 끝나는 중입니다".to_string());
        }
        let mut running: Vec<(u64, &String)> =
            st.jobs.iter().filter(|(_, j)| j.status == JobStatus::Running).map(|(id, j)| (j.seq, id)).collect();
        if running.len() >= self.limits.max_running {
            running.sort();
            let ids: Vec<&str> = running.iter().map(|(_, id)| id.as_str()).collect();
            return Err(format!(
                "Gemini 웹이 다른 작업({})을 처리 중입니다. 끝난 뒤(gemini_task_status로 확인) 다시 맡기세요",
                ids.join(", ")
            ));
        }
        st.seq += 1;
        let seq = st.seq;
        let id = format!("{}-{seq}", self.id_prefix);
        let now = now_ms();
        // Spawned while the map is locked: the task's own finish step waits until the job is in.
        let latch = SendLatch::default();
        let handle =
            tokio::spawn(run_job(self.clone(), backend, check, latch.clone(), id.clone(), job.clone()));
        st.jobs.insert(
            id.clone(),
            Job {
                status: JobStatus::Running,
                requested_account: job.account,
                requested_model: job.model,
                mode: None,
                account: None,
                answered_by: None,
                thread: None,
                thread_reason: None,
                effort: job.effort,
                text: String::new(),
                error: None,
                created_ms: now,
                updated_ms: now,
                seq,
                finished: None,
                handle: Some(handle),
                latch,
            },
        );
        Ok(id)
    }

    /// End a running job (a job already ended — cancelled — stays as it is).
    fn finish(&self, id: &str, status: JobStatus, reply: Option<WebReply>, error: Option<WebFailure>) {
        let mut st = self.lock();
        let Some(j) = st.jobs.get_mut(id).filter(|j| j.status == JobStatus::Running) else {
            return;
        };
        j.status = status;
        if let Some(reply) = reply {
            j.mode = Some(reply.mode);
            j.account = reply.account;
            j.answered_by = reply.answered_by;
            j.thread = Some(reply.thread);
            j.thread_reason = reply.thread_reason;
            j.text = reply.text;
        } else if let Some(err) = &error {
            if j.mode.is_none() {
                j.mode = err.mode;
            }
            if j.account.is_none() {
                j.account = err.account.as_deref().cloned();
            }
        }
        j.error = error;
        j.updated_ms = now_ms();
        j.finished = Some(Instant::now());
        // Let go of the task: when this is the task itself, tokio frees it as soon as it returns.
        j.handle = None;
        drop(st);
        self.changed.notify_waiters();
    }

    fn job_json(id: &str, j: &Job) -> Value {
        let mut v = json!({
            "task_id": id,
            "status": j.status.wire(),
            "created_at": j.created_ms,
            "updated_at": j.updated_ms,
            "model": j.requested_model,
            "mode": j.mode.map(AccountMode::as_str),
            "account": j.account,
            "answered_by": j.answered_by,
        });
        if let Some(a) = &j.requested_account {
            v["requested_account"] = json!(a);
        }
        if let Some(e) = &j.effort {
            v["effort"] = json!(e);
        }
        if let Some(t) = j.thread {
            v["thread"] = json!(t.as_str());
        }
        if let Some(r) = &j.thread_reason {
            v["thread_reason"] = json!(r);
        }
        if j.status == JobStatus::Completed {
            v["text"] = json!(j.text);
        }
        if let Some(e) = &j.error {
            v["error"] = json!({ "type": e.kind, "message": e.message });
            if e.maybe_sent {
                v["error"]["maybe_sent"] = json!(true);
            }
        }
        v
    }

    pub fn get(&self, id: &str) -> Option<Value> {
        self.lock().jobs.get(id).map(|j| Self::job_json(id, j))
    }

    /// The 20 most recent tasks, newest first (no answer text).
    pub fn list(&self) -> Value {
        let st = self.lock();
        let mut all: Vec<(&String, &Job)> = st.jobs.iter().collect();
        all.sort_by_key(|(_, j)| std::cmp::Reverse(j.seq));
        let tasks: Vec<Value> = all
            .into_iter()
            .take(20)
            .map(|(id, j)| json!({"task_id": id, "status": j.status.wire(), "updated_at": j.updated_ms}))
            .collect();
        json!({ "tasks": tasks })
    }

    /// Wait up to `secs` for the job to leave `running`; then its state.
    pub async fn wait(&self, id: &str, secs: u64) -> Option<Value> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let running = self.lock().jobs.get(id)?.status == JobStatus::Running;
            if !running || tokio::time::Instant::now() >= deadline {
                return self.get(id);
            }
            tokio::select! {
                _ = notified => {}
                _ = tokio::time::sleep_until(deadline) => {}
            }
        }
    }

    /// Cancel a running job (aborting its task drops the web call); a finished one is returned
    /// as it is.
    pub fn cancel(&self, id: &str) -> Option<Value> {
        let (handle, latch) = {
            let mut st = self.lock();
            let job = st.jobs.get_mut(id)?;
            (job.handle.take(), job.latch.clone())
        };
        if let Some(h) = handle {
            h.abort();
        }
        self.finish(id, JobStatus::Cancelled, None, Some(WebFailure::stopped("cancelled", "취소했습니다", &latch)));
        self.get(id)
    }

    /// stdin closed: refuse new tasks, cancel every running one and wait for their tasks to end.
    pub async fn shutdown(&self) {
        let running: Vec<(String, Option<JoinHandle<()>>, SendLatch)> = {
            let mut st = self.lock();
            st.closed = true;
            st.jobs
                .iter_mut()
                .filter(|(_, j)| j.status == JobStatus::Running)
                .map(|(id, j)| (id.clone(), j.handle.take(), j.latch.clone()))
                .collect()
        };
        for (_, h, _) in &running {
            if let Some(h) = h {
                h.abort();
            }
        }
        for (id, h, latch) in running {
            if let Some(h) = h {
                let _ = h.await;
            }
            let stopped = WebFailure::stopped("cancelled", "MCP 연결이 끝나 취소했습니다", &latch);
            self.finish(&id, JobStatus::Cancelled, None, Some(stopped));
        }
    }
}

async fn run_job(
    jobs: Jobs,
    backend: Arc<dyn WebBackend>,
    check: SendCheck,
    latch: SendLatch,
    id: String,
    job: StartJob,
) {
    let timeout = jobs.limits.task_timeout;
    let asked = tokio::time::timeout(
        timeout,
        backend.ask(
            check,
            latch.clone(),
            AskRequest {
                account: job.account,
                model: job.model,
                prompt: job.prompt,
                effort: job.effort,
                conversation_key: job.conversation_key,
                images: job.images,
            },
        ),
    )
    .await;
    match asked {
        Ok(Ok(reply)) => jobs.finish(&id, JobStatus::Completed, Some(reply), None),
        Ok(Err(f)) if f.kind == "action_required" => jobs.finish(&id, JobStatus::NeedsApproval, None, Some(f)),
        Ok(Err(f)) => jobs.finish(&id, JobStatus::Failed, None, Some(f)),
        Err(_) => jobs.finish(
            &id,
            JobStatus::Failed,
            None,
            Some(WebFailure::stopped(
                "timed_out",
                &format!("{}초 안에 끝나지 않아 멈췄습니다", timeout.as_secs()),
                &latch,
            )),
        ),
    }
}
