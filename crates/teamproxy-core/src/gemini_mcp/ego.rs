//! EGO browser transport: the fixed Gemini web requests run as same-origin `page.fetch` inside
//! the user's own signed-in EGO browser, in an Agent-owned TaskSpace. TeamProxy never sees,
//! reads or stores a cookie; only the status and body come back, kept in memory for the request
//! (never logged, written or printed).
//!
//! - The installed `ego-browser` is run directly (`<bin> nodejs`, no shell, `kill_on_drop`) with
//!   the fixed script of [`script::EGO_SCRIPT`] on stdin; the request is base64 JSON in one fixed
//!   slot, so request data never becomes code.
//! - Only the fixed requests pass ([`check_request`]): the agent page, the model-list
//!   batchexecute, the XSRF token and the turn subscription under the page's RPC prefix, with
//!   the application headers of [`ALLOWED_REQUEST_HEADERS`] only.
//! - One `ego-browser` run at a time on the machine (a process mutex, then an OS file lock
//!   shared by every TeamProxy process), each bounded; dropping the call kills exactly that
//!   child.
//! - The result line is read from stdout or stderr (macOS `ego-browser` 2.2.1 prints
//!   `console.log` to stderr); both streams are drained at once and capped.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::ego_script as script;
use super::error::GeminiError;
use super::protocol::{parse_page_context, PageError, AGENT_PATH, CHAT_PATH, RPC_PREFIX, UPLOAD_URL};

pub use script::SPACE_NAME;

/// Bound on opening/navigating the managed Gemini page inside one run.
pub(crate) const NAV_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on a request that names none (the agent turn). Callers that bound a whole task use
/// [`super::web::TASK_TIMEOUT`], which adds pre-send control steps, post-turn usage, and slack
/// on top of `TURN_TIMEOUT`.
pub const TURN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Bound on an image upload request that names none.
pub const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// Bound on a read-only usage query (`UsagePageQuery` + `VxUbXb`).
pub const USAGE_TIMEOUT: Duration = Duration::from_secs(20);
/// Extra Rust kill-timeout slack above the JS post-turn usage deadline so the script always has
/// room to emit the completed turn answer even when post-turn usage hits its deadline.
pub(crate) const USAGE_KILL_SLACK: Duration = Duration::from_secs(5);
/// Allowed static asset prefix for Gemini islands JS bundles (`credentials: "omit"`).
pub const ISLANDS_ASSET_PREFIX: &str = "https://www.gstatic.com/bg3/boq-bard-web/islands/assets/";
/// Room for starting `ego-browser` and attaching to the browser, on top of the page bounds.
pub(crate) const START_SLACK: Duration = Duration::from_secs(20);
/// Total default run limit for one turn request with post-turn usage (`send_run_limit` baseline).
pub(crate) const DEFAULT_TURN_SEND_RUN_LIMIT: Duration = Duration::from_secs(
    NAV_TIMEOUT.as_secs()
        + TURN_TIMEOUT.as_secs()
        + USAGE_TIMEOUT.as_secs()
        + USAGE_KILL_SLACK.as_secs()
        + START_SLACK.as_secs(),
);
/// Largest output accepted on each of stdout and stderr (the result line carries a page or an
/// answer, JSON-escaped).
const MAX_OUTPUT: u64 = 48 * 1024 * 1024;
const MAX_HEADER_VALUE: usize = 8 * 1024;

/// One `ego-browser` run at a time in this process (the browser serves one script at a time);
/// across processes the machine run lock ([`run_lock_path`]) does the same.
static EGO_RUN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// How often a run waiting for another process's run tries the machine run lock again.
const RUN_LOCK_POLL: Duration = Duration::from_millis(100);

const LOGIN_NEEDED: &str =
    "EGO 브라우저에서 Gemini 로그인이 필요합니다. EGO에서 Gemini에 로그인한 뒤 TeamProxy 앱의 「EGO 연결 확인」을 누르세요.";
const FETCH_BLOCKED: &str =
    "Gemini 요청이 막혔습니다(로그인 페이지나 다른 페이지로 이동했거나 연결이 끊겼을 수 있습니다). TeamProxy 앱의 「EGO 연결 확인」으로 로그인 상태를 확인하세요.";
const NO_RESULT: &str = "EGO 브라우저에서 결과를 받지 못했습니다. EGO 앱이 실행 중인지 확인하세요.";
const NOT_ALLOWED: &str = "EGO 연결이 허용하지 않는 요청입니다.";
const STOPPED_BEFORE_SENDING: &str = "작업이 멈춰 질문을 보내지 않았습니다.";
const RUN_LOCK_FAILED: &str = "EGO 실행 순서 잠금(설정 폴더의 teamproxy/locks/gemini-ego.lock)을 열지 못해 요청하지 않았습니다. 그 폴더와 파일이 심볼릭 링크가 아닌지, 쓸 수 있는지 확인하세요.";

/// One browser profile reported by EGO's `profiles()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EgoProfile {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub is_default: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebMethod {
    Get,
    Post,
}

impl WebMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
        }
    }
}

/// Application headers a request may carry (everything else is the browser's).
pub const ALLOWED_REQUEST_HEADERS: &[&str] = &[
    "accept",
    "content-type",
    "x-same-domain",
    "x-framework-xsrf-token",
    "x-goog-ext-525001261-bin",
];

/// Application headers an image upload request may carry.
pub const ALLOWED_UPLOAD_HEADERS: &[&str] = &[
    "content-type",
    "push-id",
    "x-tenant-id",
    "x-client-pctx",
    "x-goog-upload-protocol",
];

/// One fixed Gemini image upload request (`https://push.clients6.google.com/upload/`).
#[derive(Clone)]
pub struct UploadRequest {
    pub url: String,
    pub push_id: String,
    pub client_pctx: String,
    pub content_type: String,
    pub body: String,
    pub timeout: Option<Duration>,
}

impl std::fmt::Debug for UploadRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Upload body, push-id and client-pctx are never printed.
        f.debug_struct("UploadRequest")
            .field("url", &self.url)
            .field("content_type", &self.content_type)
            .finish_non_exhaustive()
    }
}

/// One fixed Gemini web request (origin-relative, on the agent page).
#[derive(Clone)]
pub struct WebRequest {
    pub method: WebMethod,
    /// Path (and query) on the Gemini web origin, e.g. `/agent`.
    pub path: String,
    /// Application headers only (names from [`ALLOWED_REQUEST_HEADERS`]).
    pub headers: Vec<(&'static str, String)>,
    pub body: Option<String>,
    /// Bound on this request (control requests); `None` for the turn ([`TURN_TIMEOUT`]).
    pub timeout: Option<Duration>,
}

impl std::fmt::Debug for WebRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Header values (XSRF token) and bodies (prompts, tokens) are never printed.
        f.debug_struct("WebRequest")
            .field("method", &self.method)
            .field("path", &self.path.split('?').next().unwrap_or(""))
            .finish_non_exhaustive()
    }
}

/// Read-only Gemini web usage query specification (UsagePageQuery + VxUbXb) executed inside
/// the managed Gemini page. Never holds hardcoded query signatures.
#[derive(Clone)]
pub struct UsageFetchSpec {
    /// Measured `UsagePageQuery` signature if already found in page HTML (`None` = measure
    /// live from `islands_url` static JS bundle chain inside EGO).
    pub query_signature: Option<String>,
    /// Validated `https://www.gstatic.com/bg3/boq-bard-web/islands/assets/islands-*.js` URL
    /// measured from the visited page HTML, used with `credentials: "omit"` to measure
    /// `UsagePageQuery` signature when `query_signature` is `None`.
    pub islands_url: Option<String>,
    /// `<rpc_prefix>/graphql/xsrfToken` (used only when `xsrf_token` is `None`).
    pub xsrf_path: String,
    /// Already-fetched XSRF token (e.g. reused from the turn inside the same EGO run).
    /// Secret; never printed in Debug.
    pub xsrf_token: Option<String>,
    /// `<rpc_prefix>/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery`.
    pub execute_query_path: String,
    /// `<rpc_prefix>/data/batchexecute?rpcids=VxUbXb&...`.
    pub vx_path: String,
    /// Form-urlencoded `f.req=...&at=...` body for `VxUbXb`. Secret (`at`); never printed in Debug.
    pub vx_body: String,
    pub timeout: Option<Duration>,
}

impl std::fmt::Debug for UsageFetchSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `xsrf_token` and `vx_body` (`at`) are secrets and never printed.
        f.debug_struct("UsageFetchSpec")
            .field("has_query_signature", &self.query_signature.is_some())
            .field("islands_url", &self.islands_url)
            .field("xsrf_path", &self.xsrf_path)
            .field("has_xsrf_token", &self.xsrf_token.is_some())
            .field("execute_query_path", &self.execute_query_path)
            .field("vx_path", &self.vx_path.split('?').next().unwrap_or(""))
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// Raw responses from the in-page read-only usage fetch (`UsagePageQuery` + `VxUbXb`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawUsageResult {
    #[serde(default)]
    pub query_status: Option<u16>,
    #[serde(default)]
    pub query_body: Option<String>,
    #[serde(default)]
    pub query_error: Option<String>,
    #[serde(default)]
    pub vx_status: Option<u16>,
    #[serde(default)]
    pub vx_body: Option<String>,
    #[serde(default)]
    pub vx_error: Option<String>,
}

/// Status, whole body, landed page path, and optional post-turn usage payload of one `page.fetch`.
pub struct WebResponse {
    pub status: u16,
    pub body: String,
    pub landed_path: Option<String>,
    pub usage: Option<RawUsageResult>,
}

/// A failed [`EgoTransport::send_with_after_usage`].
#[derive(Debug)]
pub(crate) struct SendFailure {
    pub(crate) error: GeminiError,
    /// The request may already have reached the web: its run was started and did not end with a
    /// result that proves it stopped before the request.
    pub(crate) maybe_sent: bool,
}

/// Whether a task's question may have gone out, shared with whoever can stop that task from
/// outside. The run that carries the question starts only through [`Self::launch`], so
/// [`Self::stop`] is exact even while the task is just about to start it.
#[derive(Debug, Clone, Default)]
pub struct SendLatch(std::sync::Arc<std::sync::Mutex<LatchState>>);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum LatchState {
    #[default]
    Unsent,
    Launched,
    /// Stopped before anything was launched: nothing may be sent any more.
    Stopped,
}

impl SendLatch {
    fn state(&self) -> std::sync::MutexGuard<'_, LatchState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Asked right before the question may go out; `false` = the task was stopped, do not send.
    pub fn launch(&self) -> bool {
        let mut state = self.state();
        if *state == LatchState::Unsent {
            *state = LatchState::Launched;
        }
        *state == LatchState::Launched
    }

    /// Stop the task: `true` = the question may already have been sent, `false` = it was not and
    /// will not be.
    pub fn stop(&self) -> bool {
        let mut state = self.state();
        if *state == LatchState::Unsent {
            *state = LatchState::Stopped;
        }
        *state == LatchState::Launched
    }
}

/// The caller's ON/OFF check, asked right before every browser run (after this process's
/// one-at-a-time turn is held), so a switch turned off while a call waited stops it before
/// that run sends anything. It is not asked again inside a run: the read-only usage reads that
/// follow an answer in the turn's own run still go out. `Err` carries the Korean reason
/// ([`GeminiError::Disabled`]).
#[derive(Clone)]
pub struct RunGate(std::sync::Arc<dyn Fn() -> Result<(), GeminiError> + Send + Sync>);

impl RunGate {
    pub fn new(check: impl Fn() -> Result<(), String> + Send + Sync + 'static) -> Self {
        Self::with_error(move || check().map_err(GeminiError::Disabled))
    }

    /// A gate that names its own reason to stop.
    pub(crate) fn with_error(
        check: impl Fn() -> Result<(), GeminiError> + Send + Sync + 'static,
    ) -> Self {
        Self(std::sync::Arc::new(check))
    }

    fn check(&self) -> Result<(), GeminiError> {
        (self.0)()
    }
}

impl std::fmt::Debug for RunGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RunGate")
    }
}

/// Runs the fixed requests through the installed `ego-browser`.
#[derive(Debug, Clone)]
pub struct EgoTransport {
    bin: PathBuf,
    /// Asked before every run ([`RunGate`]); `None` = no switch (the GUI's own button).
    gate: Option<RunGate>,
    /// Asked at the same moment as `gate`: whether the account of this turn is still on.
    account_gate: Option<RunGate>,
    /// Told right before the run that carries the question ([`Self::send_with_after_usage`]).
    send_latch: SendLatch,
    /// The user pressed 「EGO 연결 확인」: a space whose control is with the user may be taken
    /// back, and a signed-out Gemini is handed to the user to sign in.
    interactive: bool,
    /// TaskSpace name in EGO (`"TeamProxy Gemini"` or `"TeamProxy Gemini · <profileId>"`).
    space_name: String,
    /// Optional EGO profile id bound to this TaskSpace.
    profile_id: Option<String>,
    /// Managed Gemini page path (`"/agent"` or `"/app"`).
    page_path: String,
    /// Scan-only probe flag: `/agent` may detect landing on `/app` and return `landedPath`.
    probe_page: bool,
    /// How long a call waits for another run to finish (`None` = until it does).
    busy_wait: Option<Duration>,
    /// Optional overall task deadline: refuses to start an EGO run once fewer than `limit`
    /// (`send_run_limit`) remain, and caps lock waits to the slack above `limit`.
    task_deadline: Option<std::time::Instant>,
    nav_timeout: Duration,
    start_slack: Duration,
    /// Per-stream output cap ([`MAX_OUTPUT`]).
    max_output: u64,
    /// Extra environment for the child (tests drive the fake `ego-browser` with it).
    extra_env: Vec<(String, String)>,
    /// This machine's run lock ([`run_lock_path`]; tests use a temp path).
    run_lock: PathBuf,
    /// Test-only deterministic mid-scan `Busy` injection for a specific profile id.
    #[cfg(test)]
    busy_on_profile: Option<String>,
    /// Test-only dedicated in-process mutex so machine-lock tests are isolated from parallel
    /// tests holding the shared [`EGO_RUN`] mutex.
    #[cfg(test)]
    process_lock: Option<std::sync::Arc<tokio::sync::Mutex<()>>>,
}

/// The machine-wide EGO run lock: every TeamProxy process on this machine (each Antigravity
/// MCP server, the GUI) drives the one 「TeamProxy Gemini」 space and its single managed page,
/// so only one may run the script at a time — two at once navigate the same page and one of
/// them fails. Kept beside the self-update locks, never in a config or user file. The path
/// is per user profile (the config directory: `XDG_CONFIG_HOME` or `~/.config`), like the EGO
/// app it guards; processes of another profile do not share it. Unit tests of this crate use
/// a per-run temp folder instead, so they never leave a lock in the real profile.
fn run_lock_path() -> PathBuf {
    #[cfg(test)]
    let config_dir = std::env::temp_dir().join(format!("tp-gemini-ego-{}", std::process::id()));
    #[cfg(not(test))]
    let config_dir = teamproxy_platform::default_config_dir();
    config_dir.join("teamproxy").join("locks").join("gemini-ego.lock")
}

/// Read-only usage query spec as the fixed script reads it (inside base64 JSON).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EgoUsageSpec<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    query_signature: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    islands_url: Option<&'a str>,
    xsrf_path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    xsrf_token: Option<&'a str>,
    execute_query_path: &'a str,
    vx_path: &'a str,
    vx_body: &'a str,
    timeout_ms: u64,
}

impl<'a> EgoUsageSpec<'a> {
    fn from_spec(spec: &'a UsageFetchSpec) -> Self {
        Self {
            query_signature: spec.query_signature.as_deref(),
            islands_url: spec.islands_url.as_deref(),
            xsrf_path: spec.xsrf_path.as_str(),
            xsrf_token: spec.xsrf_token.as_deref(),
            execute_query_path: spec.execute_query_path.as_str(),
            vx_path: spec.vx_path.as_str(),
            vx_body: spec.vx_body.as_str(),
            timeout_ms: millis(spec.timeout.unwrap_or(USAGE_TIMEOUT)),
        }
    }
}

/// The request as the script reads it (base64 JSON).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EgoInput<'a> {
    op: &'static str,
    interactive: bool,
    space_name: &'a str,
    profile_id: Option<&'a str>,
    page_path: &'a str,
    probe_page: bool,
    method: &'a str,
    path: &'a str,
    headers: BTreeMap<&'a str, &'a str>,
    body: Option<&'a str>,
    timeout_ms: u64,
    nav_timeout_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    after_usage: Option<EgoUsageSpec<'a>>,
}

/// The script's one result line.
#[derive(Deserialize)]
struct EgoLine {
    #[serde(flatten)]
    result: EgoResult,
    /// The script stopped before the input's own request went out.
    #[serde(default, rename = "notSent")]
    not_sent: bool,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum EgoResult {
    Ok {
        status: u16,
        body: String,
        #[serde(default, rename = "landedPath")]
        landed_path: Option<String>,
        #[serde(default)]
        usage: Option<RawUsageResult>,
    },
    Usage {
        usage: RawUsageResult,
    },
    Profiles {
        #[serde(default)]
        profiles: Vec<EgoProfile>,
    },
    Released,
    Closed,
    NeedsLogin,
    FetchFailed,
    HandedOff,
    SpaceInUse,
    ProfileMismatch,
    AgentUnavailable,
    Timeout,
    Rejected,
    Error {
        #[serde(default)]
        code: String,
    },
}

impl EgoTransport {
    /// The transport for this machine (the installed `ego-browser`, no network to find it).
    pub fn discover() -> Result<Self, GeminiError> {
        teamproxy_platform::find_ego_browser()
            .map(Self::with_binary)
            .ok_or(GeminiError::EgoUnavailable)
    }

    /// A transport over an explicit `ego-browser` executable.
    pub fn with_binary(bin: PathBuf) -> Self {
        Self {
            bin,
            gate: None,
            account_gate: None,
            send_latch: SendLatch::default(),
            interactive: false,
            space_name: SPACE_NAME.to_string(),
            profile_id: None,
            page_path: AGENT_PATH.to_string(),
            probe_page: false,
            busy_wait: None,
            task_deadline: None,
            nav_timeout: NAV_TIMEOUT,
            start_slack: START_SLACK,
            max_output: MAX_OUTPUT,
            extra_env: Vec::new(),
            run_lock: run_lock_path(),
            #[cfg(test)]
            busy_on_profile: None,
            #[cfg(test)]
            process_lock: None,
        }
    }

    /// Bind this transport to a specific EGO TaskSpace, optional profile id, and managed page path.
    pub fn with_space(
        mut self,
        space_name: String,
        profile_id: Option<String>,
        page_path: &str,
    ) -> Self {
        self.space_name = if space_name.trim().is_empty() {
            SPACE_NAME.to_string()
        } else {
            space_name
        };
        self.profile_id = profile_id.and_then(|s| {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        });
        self.page_path = page_path.to_string();
        self
    }

    /// Enable scan-only page probing (allows `/agent` probe to report landing on `/app`).
    pub fn probe_page(mut self, yes: bool) -> Self {
        self.probe_page = yes;
        self
    }

    /// Marks calls made because the user pressed the connect-check button.
    pub fn interactive(mut self, yes: bool) -> Self {
        self.interactive = yes;
        self
    }

    /// Ask `gate` right before every run; when it says OFF the run is not started.
    pub fn gate(mut self, gate: Option<RunGate>) -> Self {
        self.gate = gate;
        self
    }

    /// Ask `gate` too right before every run (the account being turned off meanwhile).
    pub(crate) fn account_gate(mut self, gate: Option<RunGate>) -> Self {
        self.account_gate = gate;
        self
    }

    /// Tell `latch` right before the question's own run; once stopped, that run is not started.
    pub(crate) fn send_latch(mut self, latch: SendLatch) -> Self {
        self.send_latch = latch;
        self
    }

    /// Fail with [`GeminiError::Busy`] instead of waiting longer than `wait` for another run.
    pub fn busy_wait(mut self, wait: Option<Duration>) -> Self {
        self.busy_wait = wait;
        self
    }

    /// Cap `busy_wait` to at most `cap` without lengthening a shorter bound already configured.
    pub fn busy_wait_at_most(mut self, cap: Duration) -> Self {
        self.busy_wait = Some(match self.busy_wait {
            Some(existing) => existing.min(cap),
            None => cap,
        });
        self
    }

    /// Set the overall task deadline so no EGO run is started once fewer than its full
    /// `send_run_limit` remains (and lock waits stop as soon as that slack is exhausted).
    pub fn task_deadline(mut self, deadline: Option<std::time::Instant>) -> Self {
        self.task_deadline = deadline;
        self
    }

    /// Test-only hook: return [`GeminiError::Busy`] deterministically when targeting `profile_id`.
    #[cfg(test)]
    pub(crate) fn fail_busy_on_profile(mut self, profile_id: &str) -> Self {
        self.busy_on_profile = Some(profile_id.to_string());
        self
    }

    /// Test-only hook: replace the shared in-process [`EGO_RUN`] mutex with a dedicated one so
    /// cross-process machine file lock tests cannot be masked or blocked by other parallel tests.
    #[cfg(test)]
    pub(crate) fn with_process_lock(
        mut self,
        lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    ) -> Self {
        self.process_lock = Some(lock);
        self
    }

    fn login_handed_msg(&self) -> String {
        format!(
            "EGO 브라우저에서 Gemini 로그인이 필요합니다. 「{}」 작업 공간을 사용자에게 넘겼습니다 — EGO 창에서 Gemini에 직접 로그인한 뒤 다시 확인하세요.",
            self.space_name
        )
    }

    fn user_holds_space_msg(&self) -> String {
        format!(
            "EGO의 「{}」 작업 공간 제어권이 사용자에게 있습니다. 자동으로 가져오지 않았습니다 — TeamProxy 앱에서 「EGO 연결 확인」을 누르면 이어서 씁니다.",
            self.space_name
        )
    }

    fn space_in_use_msg(&self) -> String {
        format!(
            "EGO에 사용자가 만든 「{}」 작업 공간이 있어 건드리지 않았습니다. 그 공간을 닫거나 이름을 바꾸세요.",
            self.space_name
        )
    }

    /// List EGO browser profiles via `profiles()`.
    pub async fn list_profiles(&self) -> Result<Vec<EgoProfile>, GeminiError> {
        let input = EgoInput {
            op: "listProfiles",
            interactive: false,
            space_name: &self.space_name,
            profile_id: None,
            page_path: AGENT_PATH,
            probe_page: false,
            method: "",
            path: "",
            headers: BTreeMap::new(),
            body: None,
            timeout_ms: 0,
            nav_timeout_ms: millis(self.nav_timeout),
            after_usage: None,
        };
        match self.run(&input, self.nav_timeout + self.start_slack).await? {
            EgoResult::Profiles { profiles } => Ok(profiles),
            other => Err(self.judge(other)),
        }
    }

    /// Close this transport's own Agent-owned TaskSpace. Never touches a user's space, nor — when
    /// this transport names a profile — one bound to another profile.
    pub async fn close_space(&self) -> Result<(), GeminiError> {
        let input = EgoInput {
            op: "closeSpace",
            interactive: self.interactive,
            space_name: &self.space_name,
            profile_id: self.profile_id.as_deref(),
            page_path: &self.page_path,
            probe_page: false,
            method: "",
            path: "",
            headers: BTreeMap::new(),
            body: None,
            timeout_ms: 0,
            nav_timeout_ms: millis(self.nav_timeout),
            after_usage: None,
        };
        match self.run(&input, self.nav_timeout + self.start_slack).await? {
            EgoResult::Closed => Ok(()),
            other => Err(self.judge(other)),
        }
    }

    /// Give this transport's TaskSpace to the user (they sign in in the EGO window themselves).
    pub async fn hand_off_space(&self) -> Result<(), GeminiError> {
        if self.page_path != AGENT_PATH && self.page_path != CHAT_PATH {
            return Err(GeminiError::InvalidRequest(NOT_ALLOWED.into()));
        }
        let input = EgoInput {
            op: "handOff",
            interactive: self.interactive,
            space_name: &self.space_name,
            profile_id: self.profile_id.as_deref(),
            page_path: &self.page_path,
            probe_page: false,
            method: "",
            path: "",
            headers: BTreeMap::new(),
            body: None,
            timeout_ms: 0,
            nav_timeout_ms: millis(self.nav_timeout),
            after_usage: None,
        };
        match self.run(&input, self.nav_timeout + self.start_slack).await? {
            EgoResult::Released => Ok(()),
            other => Err(self.judge(other)),
        }
    }

    pub async fn send(&self, req: &WebRequest) -> Result<WebResponse, GeminiError> {
        self.send_inner(req, None).await.map_err(|f| f.error)
    }

    /// Sends one fixed request and immediately reads read-only usage (`UsagePageQuery` + `VxUbXb`)
    /// inside the same managed page and single `ego-browser nodejs` run (zero extra browser runs).
    pub(crate) async fn send_with_after_usage(
        &self,
        req: &WebRequest,
        after_usage: &UsageFetchSpec,
    ) -> Result<WebResponse, SendFailure> {
        self.send_inner(req, Some(after_usage)).await
    }

    fn send_run_limit(
        &self,
        req_timeout: Duration,
        after_usage: Option<&UsageFetchSpec>,
    ) -> Duration {
        let usage_budget = after_usage.map_or(Duration::ZERO, |s| {
            s.timeout.unwrap_or(USAGE_TIMEOUT) + USAGE_KILL_SLACK
        });
        self.nav_timeout + req_timeout + usage_budget + self.start_slack
    }

    async fn send_inner(
        &self,
        req: &WebRequest,
        after_usage: Option<&UsageFetchSpec>,
    ) -> Result<WebResponse, SendFailure> {
        let not_sent = |error| SendFailure { error, maybe_sent: false };
        check_request(req).map_err(not_sent)?;
        if let Some(spec) = after_usage {
            check_usage_spec(spec).map_err(not_sent)?;
        }
        if self.page_path != AGENT_PATH && self.page_path != CHAT_PATH {
            return Err(not_sent(GeminiError::InvalidRequest(NOT_ALLOWED.into())));
        }
        let timeout = req.timeout.unwrap_or(TURN_TIMEOUT);
        let run_limit = self.send_run_limit(timeout, after_usage);
        let headers = req.headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        let input = EgoInput {
            op: "fetch",
            interactive: self.interactive,
            space_name: &self.space_name,
            profile_id: self.profile_id.as_deref(),
            page_path: &self.page_path,
            probe_page: self.probe_page,
            method: req.method.as_str(),
            path: &req.path,
            headers,
            body: req.body.as_deref(),
            timeout_ms: millis(timeout),
            nav_timeout_ms: millis(self.nav_timeout),
            after_usage: after_usage.map(EgoUsageSpec::from_spec),
        };
        // Only the question's own run is followed by a usage reading.
        let latch = after_usage.map(|_| &self.send_latch);
        let mut maybe_sent = false;
        // Boxed: the run's future is large and a turn nests it deeply.
        let result = Box::pin(self.run_reporting(&input, run_limit, latch, &mut maybe_sent))
            .await
            .map_err(|error| SendFailure { error, maybe_sent })?;
        match result {
            // The user pressed the button and the page shows Gemini signed out: the user signs
            // in themselves in the EGO window.
            EgoResult::Ok { status, body, .. }
                if self.interactive
                    && (req.path == AGENT_PATH || req.path == CHAT_PATH)
                    && signed_out(status, &body) =>
            {
                self.hand_off_space().await.map_err(not_sent)?;
                Err(not_sent(GeminiError::NeedsUser(self.login_handed_msg())))
            }
            EgoResult::Ok {
                status,
                body,
                landed_path,
                usage,
            } => Ok(WebResponse {
                status,
                body,
                landed_path,
                usage: if after_usage.is_some() { usage } else { None },
            }),
            other => Err(SendFailure { error: self.judge(other), maybe_sent }),
        }
    }

    /// Reads read-only Gemini web usage (`UsagePageQuery` + `VxUbXb`) in one `ego-browser nodejs` run.
    pub async fn read_usage(&self, spec: &UsageFetchSpec) -> Result<RawUsageResult, GeminiError> {
        check_usage_spec(spec)?;
        if self.page_path != AGENT_PATH && self.page_path != CHAT_PATH {
            return Err(GeminiError::InvalidRequest(NOT_ALLOWED.into()));
        }
        let usage_timeout = spec.timeout.unwrap_or(USAGE_TIMEOUT);
        let input = EgoInput {
            op: "readUsage",
            interactive: self.interactive,
            space_name: &self.space_name,
            profile_id: self.profile_id.as_deref(),
            page_path: &self.page_path,
            probe_page: false,
            method: "",
            path: "",
            headers: BTreeMap::new(),
            body: None,
            timeout_ms: millis(usage_timeout),
            nav_timeout_ms: millis(self.nav_timeout),
            after_usage: Some(EgoUsageSpec::from_spec(spec)),
        };
        match self
            .run(&input, self.nav_timeout + usage_timeout + self.start_slack)
            .await?
        {
            EgoResult::Usage { usage } => Ok(usage),
            other => Err(self.judge(other)),
        }
    }

    /// Upload one image payload to [`UPLOAD_URL`] through the managed Gemini page.
    pub async fn upload_image(&self, req: &UploadRequest) -> Result<WebResponse, GeminiError> {
        check_upload_request(req)?;
        if self.page_path != AGENT_PATH && self.page_path != CHAT_PATH {
            return Err(GeminiError::InvalidRequest(NOT_ALLOWED.into()));
        }
        let timeout = req.timeout.unwrap_or(UPLOAD_TIMEOUT);
        let mut headers = BTreeMap::new();
        headers.insert("content-type", req.content_type.as_str());
        headers.insert("push-id", req.push_id.as_str());
        headers.insert("x-tenant-id", "bard-storage");
        headers.insert("x-goog-upload-protocol", "multipart");
        let client_pctx = req.client_pctx.trim();
        if !client_pctx.is_empty() {
            headers.insert("x-client-pctx", client_pctx);
        }
        if !headers.keys().all(|name| ALLOWED_UPLOAD_HEADERS.contains(name)) {
            return Err(GeminiError::InvalidRequest(NOT_ALLOWED.into()));
        }
        let input = EgoInput {
            op: "upload",
            interactive: self.interactive,
            space_name: &self.space_name,
            profile_id: self.profile_id.as_deref(),
            page_path: &self.page_path,
            probe_page: false,
            method: "POST",
            path: &req.url,
            headers,
            body: Some(req.body.as_str()),
            timeout_ms: millis(timeout),
            nav_timeout_ms: millis(self.nav_timeout),
            after_usage: None,
        };
        match self
            .run(&input, self.nav_timeout + timeout + self.start_slack)
            .await?
        {
            EgoResult::Ok {
                status,
                body,
                landed_path,
                ..
            } => Ok(WebResponse {
                status,
                body,
                landed_path,
                usage: None,
            }),
            other => Err(self.judge(other)),
        }
    }

    fn judge(&self, result: EgoResult) -> GeminiError {
        match result {
            EgoResult::NeedsLogin if self.interactive => GeminiError::NeedsUser(self.login_handed_msg()),
            EgoResult::NeedsLogin => GeminiError::NeedsUser(LOGIN_NEEDED.to_string()),
            EgoResult::FetchFailed if self.interactive => GeminiError::NeedsUser(self.login_handed_msg()),
            EgoResult::FetchFailed => GeminiError::NeedsUser(FETCH_BLOCKED.to_string()),
            EgoResult::HandedOff => GeminiError::NeedsUser(self.user_holds_space_msg()),
            EgoResult::SpaceInUse => GeminiError::NeedsUser(self.space_in_use_msg()),
            EgoResult::ProfileMismatch => GeminiError::ProfileMismatch,
            EgoResult::AgentUnavailable => GeminiError::AgentUnavailable,
            EgoResult::Timeout => GeminiError::TimedOut,
            EgoResult::Rejected => GeminiError::InvalidRequest(NOT_ALLOWED.into()),
            EgoResult::Error { code } => {
                let code = if is_ego_code(&code) { code } else { "알 수 없음".to_string() };
                GeminiError::NeedsUser(format!("EGO 브라우저 작업이 실패했습니다({code})."))
            }
            EgoResult::Ok { .. }
            | EgoResult::Usage { .. }
            | EgoResult::Profiles { .. }
            | EgoResult::Released
            | EgoResult::Closed => GeminiError::NeedsUser(NO_RESULT.to_string()),
        }
    }

    /// One bounded `ego-browser nodejs` run of the fixed script; the result line only.
    async fn run(&self, input: &EgoInput<'_>, limit: Duration) -> Result<EgoResult, GeminiError> {
        Box::pin(self.run_reporting(input, limit, None, &mut false)).await
    }

    /// [`Self::run`], telling `latch` right before `ego-browser` is started. `maybe_sent` is set
    /// from then on (the script may have run) and taken back only by a result line that says the
    /// request had not gone out.
    async fn run_reporting(
        &self,
        input: &EgoInput<'_>,
        limit: Duration,
        latch: Option<&SendLatch>,
        maybe_sent: &mut bool,
    ) -> Result<EgoResult, GeminiError> {
        let (script, expected_mark) = build_script(input)?;
        let remaining_slack = |deadline: std::time::Instant| -> Option<Duration> {
            deadline
                .saturating_duration_since(std::time::Instant::now())
                .checked_sub(limit)
        };
        let initial_slack = match self.task_deadline {
            Some(deadline) => Some(remaining_slack(deadline).ok_or(GeminiError::TimedOut)?),
            None => None,
        };
        let asked = tokio::time::Instant::now();
        let proc_wait = match (self.busy_wait, initial_slack) {
            (Some(w), Some(s)) => Some(w.min(s)),
            (Some(w), None) => Some(w),
            (None, Some(s)) => Some(s),
            (None, None) => None,
        };
        let _one_at_a_time = {
            #[cfg(test)]
            let mutex: &tokio::sync::Mutex<()> = self.process_lock.as_deref().unwrap_or(&EGO_RUN);
            #[cfg(not(test))]
            let mutex: &tokio::sync::Mutex<()> = &EGO_RUN;
            match proc_wait {
                None => mutex.lock().await,
                Some(wait) => match mutex.try_lock() {
                    Ok(guard) => guard,
                    Err(_) if wait.is_zero() => return Err(GeminiError::Busy),
                    Err(_) => tokio::time::timeout(wait, mutex.lock())
                        .await
                        .map_err(|_| GeminiError::Busy)?,
                },
            }
        };
        // Then this machine's turn (other TeamProxy processes), within what is left of the
        // caller's wait (and any task-deadline slack above `limit`), or this run's own bound when
        // it waits until the turn comes.
        let mut machine_wait = match self.busy_wait {
            Some(wait) => wait.saturating_sub(asked.elapsed()),
            None => limit,
        };
        if let Some(deadline) = self.task_deadline {
            let slack = remaining_slack(deadline).ok_or(GeminiError::Busy)?;
            machine_wait = machine_wait.min(slack);
        }
        let _machine_turn = self.machine_turn(machine_wait).await?;
        #[cfg(test)]
        if self.busy_on_profile.is_some() && input.profile_id == self.busy_on_profile.as_deref() {
            return Err(GeminiError::Busy);
        }
        // The switches are read after the wait for the turn, right before anything is sent.
        for gate in [&self.gate, &self.account_gate].into_iter().flatten() {
            gate.check()?;
        }
        // Final pre-send budget check after acquiring locks and checking the gate so an outer
        // TASK_TIMEOUT can never cut a turn that `send_run_limit` still allows.
        if let Some(deadline) = self.task_deadline {
            if remaining_slack(deadline).is_none() {
                return Err(GeminiError::TimedOut);
            }
        }
        let mut cmd = tokio::process::Command::new(&self.bin);
        cmd.arg("nodejs")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }
        teamproxy_platform::configure_isolated_process_group(cmd.as_std_mut());
        teamproxy_platform::configure_hidden_tokio_command(&mut cmd);
        if latch.is_some_and(|l| !l.launch()) {
            return Err(GeminiError::Disabled(STOPPED_BEFORE_SENDING.into()));
        }
        let child = cmd.spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => GeminiError::EgoUnavailable,
            _ => GeminiError::NeedsUser(NO_RESULT.into()),
        })?;
        *maybe_sent = true;
        let mut guard = ChildTreeGuard::new(child);
        let stdin = guard.child.stdin.take();
        let mut stdout = guard.child.stdout.take();
        let mut stderr = guard.child.stderr.take();
        let write = async {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(script.as_bytes()).await;
                let _ = stdin.shutdown().await;
            }
        };
        // Both streams are scanned incrementally line-by-line under `self.max_output`. As soon as
        // either stream emits a valid result line we stop waiting for EOF (a lingering grandchild
        // holding a pipe open can never stall the turn).
        let io = async {
            let mut write = std::pin::pin!(write);
            let mut write_done = false;
            let mut out_fut = std::pin::pin!(read_stream_until_result(
                &mut stdout,
                self.max_output,
                &expected_mark,
            ));
            let mut out_done = false;
            let mut err_fut = std::pin::pin!(read_stream_until_result(
                &mut stderr,
                self.max_output,
                &expected_mark,
            ));
            let mut err_done = false;
            loop {
                tokio::select! {
                    _ = &mut write, if !write_done => {
                        write_done = true;
                    }
                    res = &mut out_fut, if !out_done => {
                        match res? {
                            Some(val) => return Ok(Some(val)),
                            None => {
                                out_done = true;
                                if err_done {
                                    return Ok(None);
                                }
                            }
                        }
                    }
                    res = &mut err_fut, if !err_done => {
                        match res? {
                            Some(val) => return Ok(Some(val)),
                            None => {
                                err_done = true;
                                if out_done {
                                    return Ok(None);
                                }
                            }
                        }
                    }
                }
            }
        };
        match tokio::time::timeout(limit, io).await {
            Ok(Ok(Some(EgoLine { result, not_sent }))) => {
                *maybe_sent = !not_sent;
                let reap_grace = Duration::from_secs(2).min(self.start_slack);
                let reaped = tokio::time::timeout(reap_grace, guard.child.wait()).await.is_ok();
                let pipes_closed = reaped
                    && stream_at_eof_briefly(stdout.as_mut()).await
                    && stream_at_eof_briefly(stderr.as_mut()).await;
                if pipes_closed {
                    guard.disarm();
                } else {
                    guard.kill_tree();
                    if !reaped {
                        let _ = tokio::time::timeout(Duration::from_millis(200), guard.child.wait()).await;
                    }
                }
                Ok(result)
            }
            Ok(Ok(None)) => {
                let reap_grace = Duration::from_secs(2).min(self.start_slack);
                if tokio::time::timeout(reap_grace, guard.child.wait()).await.is_ok() {
                    guard.disarm();
                } else {
                    guard.kill_tree();
                }
                Err(GeminiError::NeedsUser(NO_RESULT.into()))
            }
            Ok(Err(e)) => {
                guard.kill_tree();
                Err(e)
            }
            Err(_) => {
                guard.kill_tree();
                Err(GeminiError::TimedOut)
            }
        }
    }

    /// Holds this machine's run lock ([`run_lock_path`]) for the caller's run, waiting at most
    /// `wait` for another process to finish its run ([`GeminiError::Busy`] after that). The OS
    /// lock gives no wake-up, so it is tried every [`RUN_LOCK_POLL`]; dropping the call stops
    /// the wait at once. A lock that cannot be made or taken (a symlinked folder or file, no
    /// write access, a filesystem without locks) stops the run before anything is sent — a run
    /// without it could race another process on the shared page.
    async fn machine_turn(
        &self,
        wait: Duration,
    ) -> Result<teamproxy_platform::PrivateFileLock, GeminiError> {
        let deadline = tokio::time::Instant::now() + wait;
        let refused = || GeminiError::NeedsUser(RUN_LOCK_FAILED.into());
        if let Some(dir) = self.run_lock.parent() {
            // `create_private_dir_all` makes the folder itself owner-only: never through a link.
            if dir.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink())
                || teamproxy_platform::create_private_dir_all(dir).is_err()
            {
                return Err(refused());
            }
        }
        loop {
            match teamproxy_platform::try_lock_private_file(&self.run_lock) {
                Ok(Some(held)) => return Ok(held),
                Ok(None) => {}
                Err(_) => return Err(refused()),
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(GeminiError::Busy);
            }
            tokio::time::sleep(RUN_LOCK_POLL.min(deadline - now)).await;
        }
    }
}

/// Kills the isolated `ego-browser nodejs` process tree on timeout, error, or future drop so
/// grandchild processes (e.g. `.cmd` -> `node.exe` or pipe-holding descendants) never survive.
struct ChildTreeGuard {
    child: tokio::process::Child,
    pid: Option<u32>,
}

impl ChildTreeGuard {
    fn new(child: tokio::process::Child) -> Self {
        let pid = child.id();
        Self { child, pid }
    }

    fn kill_tree(&mut self) {
        if let Some(pid) = self.pid.take() {
            teamproxy_platform::kill_process_tree(pid);
        }
        let _ = self.child.start_kill();
    }

    fn disarm(&mut self) {
        self.pid = None;
    }
}

impl Drop for ChildTreeGuard {
    fn drop(&mut self) {
        self.kill_tree();
    }
}

/// Incrementally reads one output stream line-by-line up to `cap` bytes, returning immediately on
/// the last complete valid result line in a chunk without waiting for EOF.
async fn read_stream_until_result<R: tokio::io::AsyncRead + Unpin>(
    stream: &mut Option<R>,
    cap: u64,
    expected_mark: &str,
) -> Result<Option<EgoLine>, GeminiError> {
    let Some(reader) = stream.as_mut() else {
        return Ok(None);
    };
    let mut total: u64 = 0;
    let mut line_buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) => {
                if !line_buf.is_empty() {
                    if let Some(res) = parse_result_line(&line_buf, expected_mark) {
                        return Ok(Some(res));
                    }
                }
                return Ok(None);
            }
            Ok(n) => n,
            Err(_) => return Ok(None),
        };
        total = total.saturating_add(n as u64);
        if total > cap {
            return Err(GeminiError::UnknownFormat("EGO 응답 크기"));
        }
        let mut slice = &chunk[..n];
        let mut completed_lines: Vec<Vec<u8>> = Vec::new();
        while let Some(nl) = slice.iter().position(|&b| b == b'\n') {
            line_buf.extend_from_slice(&slice[..nl]);
            completed_lines.push(std::mem::take(&mut line_buf));
            slice = &slice[nl + 1..];
        }
        line_buf.extend_from_slice(slice);
        if let Some(res) = completed_lines
            .iter()
            .rev()
            .find_map(|line| parse_result_line(line, expected_mark))
        {
            return Ok(Some(res));
        }
    }
}

/// Checks whether a pipe reaches EOF promptly after the direct child exited (returns `false` if a
/// lingering grandchild is still holding the write end open).
async fn stream_at_eof_briefly<R: tokio::io::AsyncRead + Unpin>(stream: Option<&mut R>) -> bool {
    let Some(reader) = stream else {
        return true;
    };
    let mut buf = [0u8; 1024];
    let mut drained = 0usize;
    tokio::time::timeout(Duration::from_millis(50), async {
        loop {
            match reader.read(&mut buf).await {
                Ok(0) => return true,
                Ok(n) => {
                    drained = drained.saturating_add(n);
                    if drained > 64 * 1024 {
                        return false;
                    }
                }
                Err(_) => return true,
            }
        }
    })
    .await
    .unwrap_or(false)
}

fn parse_result_line(line: &[u8], expected_mark: &str) -> Option<EgoLine> {
    let trimmed = line.strip_suffix(b"\r").unwrap_or(line);
    let text = String::from_utf8_lossy(trimmed);
    let payload = text.strip_prefix(expected_mark)?;
    serde_json::from_str(payload).ok()
}

/// Scans `out` from the end for the last valid `EgoResult` JSON line matching `expected_mark`.
#[cfg(test)]
fn parse_result(out: &[u8], expected_mark: &str) -> Option<EgoResult> {
    let text = String::from_utf8_lossy(out);
    text.lines().rev().find_map(|l| {
        let trimmed = l.strip_suffix('\r').unwrap_or(l);
        let payload = trimmed.strip_prefix(expected_mark)?;
        serde_json::from_str(payload).ok()
    })
}

/// The Gemini page answered without a signed-in context.
fn signed_out(status: u16, page: &str) -> bool {
    status == 401 || (status == 200 && parse_page_context(page) == Err(PageError::NotSignedIn))
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// `EGO_` + upper-case code word, as the script extracts it (nothing else is shown).
fn is_ego_code(code: &str) -> bool {
    code.strip_prefix("EGO_")
        .is_some_and(|rest| !rest.is_empty() && rest.len() <= 64 && rest.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'))
}

/// Envelope combining [`EgoInput`] with a fresh per-run random nonce bound to the result line.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EgoScriptEnvelope<'a> {
    #[serde(flatten)]
    input: &'a EgoInput<'a>,
    result_nonce: &'a str,
}

/// The fixed script with the request + fresh per-run result nonce in its one slot (base64 JSON),
/// returning `(script, expected_result_mark)`.
fn build_script(input: &EgoInput<'_>) -> Result<(String, String), GeminiError> {
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let expected_mark = format!("{}{nonce} ", script::RESULT_MARK_PREFIX);
    let envelope = EgoScriptEnvelope {
        input,
        result_nonce: &nonce,
    };
    let json = serde_json::to_vec(&envelope)
        .map_err(|_| GeminiError::InvalidRequest(NOT_ALLOWED.into()))?;
    let built = script::EGO_SCRIPT.replacen(script::INPUT_SLOT, &STANDARD.encode(json), 1);
    Ok((built, expected_mark))
}

/// Valid RPC path prefix: `[/<segments>]/_/BardChatUi` (what the page parser produces).
fn valid_rpc_prefix(rpc: &str) -> bool {
    rpc.starts_with('/')
        && rpc.ends_with(RPC_PREFIX)
        && !rpc.contains("//")
        && rpc
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-'))
}

/// Form-urlencoded query only (no `?`, `#`, `/`, spaces or quotes).
fn valid_query(q: &str) -> bool {
    !q.is_empty()
        && q
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'%' | b'&' | b'=' | b'.' | b'-' | b'_' | b'*' | b'+'))
}

/// Only the fixed Gemini requests travel over EGO.
fn check_request(req: &WebRequest) -> Result<(), GeminiError> {
    let reject = || GeminiError::InvalidRequest(NOT_ALLOWED.into());
    let (path, query) = match req.path.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (req.path.as_str(), None),
    };
    const ENDPOINTS: &[(&str, WebMethod, bool)] = &[
        ("/data/batchexecute", WebMethod::Post, true),
        ("/graphql/xsrfToken", WebMethod::Get, false),
        ("/graphql/schemas/GEMINI_WEB_GRAPHQL/executeSubscription", WebMethod::Post, false),
        ("/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery", WebMethod::Post, false),
    ];
    let allowed = if path == AGENT_PATH || path == CHAT_PATH {
        req.method == WebMethod::Get && query.is_none()
    } else {
        ENDPOINTS.iter().any(|(suffix, method, with_query)| {
            path.strip_suffix(suffix).is_some_and(valid_rpc_prefix)
                && req.method == *method
                && match query {
                    Some(q) => *with_query && valid_query(q),
                    None => !*with_query,
                }
        })
    };
    if !allowed || (req.method == WebMethod::Get && req.body.is_some()) {
        return Err(reject());
    }
    let headers_ok = req.headers.iter().all(|(name, value)| {
        ALLOWED_REQUEST_HEADERS.contains(name) && value.len() <= MAX_HEADER_VALUE && !value.chars().any(char::is_control)
    });
    let mut names: Vec<&str> = req.headers.iter().map(|(n, _)| *n).collect();
    names.sort_unstable();
    names.dedup();
    if !headers_ok || names.len() != req.headers.len() {
        return Err(reject());
    }
    Ok(())
}

/// Only bounded, read-only usage queries on validated Gemini RPC paths and public islands
/// static JS assets pass.
pub(crate) fn check_usage_spec(spec: &UsageFetchSpec) -> Result<(), GeminiError> {
    let reject = || GeminiError::InvalidRequest(NOT_ALLOWED.into());
    if !spec
        .xsrf_path
        .strip_suffix("/graphql/xsrfToken")
        .is_some_and(valid_rpc_prefix)
    {
        return Err(reject());
    }
    if !spec
        .execute_query_path
        .strip_suffix("/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery")
        .is_some_and(valid_rpc_prefix)
    {
        return Err(reject());
    }
    let Some((vx_base, vx_query)) = spec.vx_path.split_once('?') else {
        return Err(reject());
    };
    if !vx_base
        .strip_suffix("/data/batchexecute")
        .is_some_and(valid_rpc_prefix)
        || !valid_query(vx_query)
        || !vx_query.split('&').any(|pair| pair == "rpcids=VxUbXb")
    {
        return Err(reject());
    }
    if let Some(url) = &spec.islands_url {
        let Some(file) = url.strip_prefix(ISLANDS_ASSET_PREFIX) else {
            return Err(reject());
        };
        let file_ok = file.len() <= 120
            && file.len() > "islands-.js".len()
            && file.starts_with("islands-")
            && file.ends_with(".js")
            && !file.contains("..")
            && file
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !file_ok {
            return Err(reject());
        }
    }
    if let Some(sig) = &spec.query_signature {
        let sig_ok = (24..=80).contains(&sig.len())
            && sig
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'));
        if !sig_ok {
            return Err(reject());
        }
    }
    if let Some(tok) = &spec.xsrf_token {
        if tok.trim().is_empty() || tok.len() > 512 || tok.chars().any(char::is_control) {
            return Err(reject());
        }
    }
    if spec.vx_body.trim().is_empty() {
        return Err(reject());
    }
    Ok(())
}

/// Only the fixed Gemini image upload endpoint and bounded multipart headers pass.
pub(crate) fn check_upload_request(req: &UploadRequest) -> Result<(), GeminiError> {
    let reject = || GeminiError::InvalidRequest(NOT_ALLOWED.into());
    if req.url != UPLOAD_URL {
        return Err(reject());
    }
    let header_value_ok =
        |v: &str| v.len() <= MAX_HEADER_VALUE && !v.chars().any(char::is_control);
    if req.push_id.trim().is_empty() || !header_value_ok(&req.push_id) {
        return Err(reject());
    }
    if !header_value_ok(&req.client_pctx) {
        return Err(reject());
    }
    let boundary_ok = req
        .content_type
        .strip_prefix("multipart/related; boundary=")
        .is_some_and(|b| !b.trim().is_empty());
    if !boundary_ok || !header_value_ok(&req.content_type) {
        return Err(reject());
    }
    Ok(())
}

/// The fake `ego-browser` the tests of this crate run: this test binary, re-run as
/// `<test binary> nodejs` (libtest reads `nodejs` as a name filter, which selects only
/// [`tests::fake_ego_browser_nodejs_entry`]); the scenario comes from the environment.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use serde_json::{json, Value};
    use std::io::{Read as _, Write as _};

    /// Scenario the fake plays.
    pub(crate) const FAKE_ENV: &str = "TEAMPROXY_EGO_FAKE";
    /// File the fake appends one JSON line per run to (`intact` + the decoded input).
    const RECORD_ENV: &str = "TEAMPROXY_EGO_FAKE_RECORD";
    /// File the fake writes its pid to (hang scenario).
    const PID_ENV: &str = "TEAMPROXY_EGO_FAKE_PID";
    /// Where the fake prints: `stdout` (default), `stderr` (macOS ego-browser 2.2.1), or `noisy`
    /// (large noise on both streams, then the result on stderr).
    const STREAM_ENV: &str = "TEAMPROXY_EGO_FAKE_STREAM";
    /// When set alongside [`DISABLE_ACCOUNTS_ENV`], probing this profile id disables `Profile A`
    /// in the target registry file to reproduce a concurrent edit during `scan_accounts`.
    const DISABLE_ON_PROFILE_ENV: &str = "TEAMPROXY_EGO_FAKE_DISABLE_ON_PROFILE";
    const DISABLE_ACCOUNTS_ENV: &str = "TEAMPROXY_EGO_FAKE_DISABLE_ACCOUNTS";
    /// When set alongside [`DISABLE_ACCOUNTS_ENV`], a `Profile A` request whose path ends with
    /// this disables `Profile A` (the user turning it off while a task is under way).
    const DISABLE_ON_PATH_ENV: &str = "TEAMPROXY_EGO_FAKE_DISABLE_ON_PATH";
    /// When set, mutates a conversation's relay state while `executeSubscription` is in flight
    /// (`clear` runs `clear_session_thread`; `corrupt` writes malformed JSON) for deterministic
    /// zero-sleep concurrency and save-failure tests.
    const TURN_MUTATE_ACTION_ENV: &str = "TEAMPROXY_EGO_FAKE_TURN_MUTATE_ACTION";
    const TURN_MUTATE_CFG_ENV: &str = "TEAMPROXY_EGO_FAKE_TURN_MUTATE_CFG";
    const TURN_MUTATE_KEY_ENV: &str = "TEAMPROXY_EGO_FAKE_TURN_MUTATE_KEY";
    /// When set, handling any `fetch`/`readUsage` for `ACC_MUTATE_ON_PROFILE_ENV` writes a fresher
    /// measurement + `RateLimited` + `quota_limited_until_ms` + `quota_recorded_at_ms` onto
    /// `ACC_MUTATE_TARGET_ENV` in `ACC_MUTATE_PATH_ENV` (deterministic zero-sleep ordering test).
    const ACC_MUTATE_ON_PROFILE_ENV: &str = "TEAMPROXY_EGO_FAKE_ACC_MUTATE_ON_PROFILE";
    const ACC_MUTATE_PATH_ENV: &str = "TEAMPROXY_EGO_FAKE_ACC_MUTATE_PATH";
    const ACC_MUTATE_TARGET_ENV: &str = "TEAMPROXY_EGO_FAKE_ACC_MUTATE_TARGET";
    const ACC_MUTATE_RECORDED_MS_ENV: &str = "TEAMPROXY_EGO_FAKE_ACC_MUTATE_RECORDED_MS";
    const ACC_MUTATE_RESET_MS_ENV: &str = "TEAMPROXY_EGO_FAKE_ACC_MUTATE_RESET_MS";
    pub(crate) const NOISE: &str = "ego-browser debug SECRET-NOISE cookie=abc prompt-echo";
    pub(crate) const NOISE_BYTES: usize = 1024 * 1024;

    pub(crate) const SIGNED_IN: &str = r#"<html lang="ko"><script src="https://www.gstatic.com/bg3/boq-bard-web/islands/assets/islands-FakeHash1.js"></script><script>window.WIZ_global_data = {"cfb2h":"boq_test_1","FdrFJe":"-123","SNlM0e":"AT:tok","qKIAYe":"feeds/fake-push-id","Ylro7b":"fake-pctx"};</script>"#;
    const AGENT_OFF: &str = r#"<script>window.WIZ_global_data = {"cfb2h":"b","SNlM0e":"a","TSDtV":"{\"flags\":{\"45829880\":false}}"};</script>"#;

    fn future_rfc3339(offset_secs: i64) -> String {
        let ms = crate::config::now_ms().saturating_add(offset_secs.saturating_mul(1_000));
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
            .expect("valid future timestamp")
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    fn future_unix_secs(offset_secs: i64) -> i64 {
        (crate::config::now_ms() / 1_000).saturating_add(offset_secs)
    }

    pub(crate) fn usage_query_body(
        five_ratio: f64,
        five_credits: &str,
        weekly_ratio: f64,
        daily_remaining: &str,
    ) -> String {
        let five_reset = future_rfc3339(3 * 3600);
        let weekly_reset = future_rfc3339(5 * 86_400);
        json!({
            "data": {
                "viewer": {
                    "if_can_see_usage_limits": {
                        "rpcs": {
                            "getUsageInfo": {
                                "subscriptionTier": "GOOGLE_AI_ULTRA",
                                "pools": [
                                    {
                                        "poolType": "GXU_FIVE_HOURLY",
                                        "percentageUsed": five_ratio,
                                        "remainingCredits": five_credits,
                                        "gxu": { "windowRefreshesAt": five_reset }
                                    },
                                    {
                                        "poolType": "GXU_WEEKLY",
                                        "percentageUsed": weekly_ratio,
                                        "remainingCredits": "180000",
                                        "gxu": { "windowRefreshesAt": weekly_reset }
                                    },
                                    {
                                        "poolType": "BOUNDED_CAP_DAILY",
                                        "remainingCredits": daily_remaining
                                    }
                                ]
                            }
                        }
                    }
                }
            }
        })
        .to_string()
    }

    fn vxubxb_body_inner(inner: Value) -> String {
        let inner_str = inner.to_string();
        let line = json!([["wrb.fr", "VxUbXb", inner_str, null, null, null, "generic"]]).to_string();
        format!(")]}}'\n\n{}\n{line}\n", line.len())
    }

    pub(crate) fn vxubxb_normal_body() -> String {
        vxubxb_body_inner(json!([null, null, null, 0, null, null, 0, false, false]))
    }

    fn vxubxb_exhausted_body() -> String {
        let refill_secs = future_unix_secs(3 * 3600);
        vxubxb_body_inner(json!([null, null, null, 3, [refill_secs, 0], null, 0, false, false]))
    }

    fn vxubxb_locked_agent_ultra_body() -> String {
        let refill_secs = future_unix_secs(3 * 3600);
        vxubxb_body_inner(json!([
            [[8, [], null, [2], [refill_secs, 0]]],
            null,
            null,
            0,
            null,
            null,
            0,
            false,
            false
        ]))
    }

    /// Only the Pro mode locked on `hosts` (1 = chat, 2 = agent) for a day; the budget is fine.
    fn usage_locked_pro_json(hosts: &[i64]) -> Value {
        let refill_secs = future_unix_secs(24 * 3600);
        json!({
            "queryStatus": 200,
            "queryBody": usage_query_body(0.20, "38000", 0.15, "8"),
            "vxStatus": 200,
            "vxBody": vxubxb_body_inner(json!([
                [[3, [], null, hosts, [refill_secs, 0]]],
                null, null, 0, null, null, 0, false, false
            ])),
        })
    }

    fn usage_normal_json() -> Value {
        json!({
            "queryStatus": 200,
            "queryBody": usage_query_body(0.02, "47000", 0.10, "10"),
            "vxStatus": 200,
            "vxBody": vxubxb_normal_body(),
        })
    }

    fn usage_after_turn_json() -> Value {
        json!({
            "queryStatus": 200,
            "queryBody": usage_query_body(0.05, "45600", 0.12, "9"),
            "vxStatus": 200,
            "vxBody": vxubxb_normal_body(),
        })
    }

    /// Windows far from exhausted and no locked modes, but zero daily credits left.
    fn usage_daily_zero_json() -> Value {
        json!({
            "queryStatus": 200,
            "queryBody": usage_query_body(0.05, "45600", 0.12, "0"),
            "vxStatus": 200,
            "vxBody": vxubxb_normal_body(),
        })
    }

    fn usage_exhausted_json() -> Value {
        json!({
            "queryStatus": 200,
            "queryBody": usage_query_body(1.0, "0", 0.25, "5"),
            "vxStatus": 200,
            "vxBody": vxubxb_exhausted_body(),
        })
    }

    fn usage_locked_agent_json() -> Value {
        json!({
            "queryStatus": 200,
            "queryBody": usage_query_body(0.20, "38000", 0.15, "8"),
            "vxStatus": 200,
            "vxBody": vxubxb_locked_agent_ultra_body(),
        })
    }

    fn models_body_for(specs: &[(&str, &str, &str, Option<i64>)]) -> String {
        let mut data = vec![Value::Null; 15];
        let items: Vec<Value> = specs
            .iter()
            .map(|(id, title, desc, cat)| {
                let mut row = vec![json!(id), json!(title), json!(desc)];
                if let Some(c) = cat {
                    row.resize(17, Value::Null);
                    row.push(json!(c));
                }
                Value::Array(row)
            })
            .collect();
        data.push(Value::Array(items));
        let inner = Value::Array(data).to_string();
        let line = json!([["wrb.fr", super::super::protocol::MODELS_RPC_ID, inner, null, null, null, "generic"]]).to_string();
        format!(")]}}'\n\n{}\n{line}\n", line.len())
    }

    pub(crate) fn models_body() -> String {
        models_body_for(&[
            ("m-fast", "Fast", "Quick", Some(1)),
            ("m-pro", "Pro", "Best", None),
        ])
    }

    fn signed_in_html(email: &str, agent_disabled: bool) -> String {
        if agent_disabled {
            format!(
                r#"<html lang="ko"><script src="https://www.gstatic.com/bg3/boq-bard-web/islands/assets/islands-FakeHash1.js"></script><script>window.WIZ_global_data = {{"cfb2h":"boq_test_1","FdrFJe":"-123","SNlM0e":"AT:tok","oPEP7c":"{email}","qKIAYe":"feeds/fake-push-id","Ylro7b":"fake-pctx","TSDtV":"{{\"flags\":{{\"45829880\":false}}}}"}};</script>"#
            )
        } else {
            format!(
                r#"<html lang="ko"><script src="https://www.gstatic.com/bg3/boq-bard-web/islands/assets/islands-FakeHash1.js"></script><script>window.WIZ_global_data = {{"cfb2h":"boq_test_1","FdrFJe":"-123","SNlM0e":"AT:tok","oPEP7c":"{email}","qKIAYe":"feeds/fake-push-id","Ylro7b":"fake-pctx"}};</script>"#
            )
        }
    }

    fn fake_profiles_json() -> Value {
        json!([
            { "id": "Profile A", "name": "알파", "isDefault": true },
            { "id": "Profile B", "name": "베타", "isDefault": false },
            { "id": "Profile C", "name": "감마", "isDefault": false }
        ])
    }

    /// The `op`s this fake was asked for so far (this run's own included).
    fn recorded_ops() -> Vec<String> {
        let text = std::env::var_os(RECORD_ENV)
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default();
        text.lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .map(|r| r["input"]["op"].as_str().unwrap_or("").to_string())
            .collect()
    }

    fn multi_answer(scenario: &str, input: &Value) -> Option<Value> {
        let op = input["op"].as_str().unwrap_or("");
        let pid = input["profileId"].as_str().unwrap_or("");
        let path = input["path"].as_str().unwrap_or("");
        let page_path = input["pagePath"].as_str().unwrap_or(AGENT_PATH);
        let probe = input["probePage"].as_bool().unwrap_or(false);
        let ok = |status: u16, body: String, landed: &str| {
            json!({"kind": "ok", "status": status, "body": body, "landedPath": landed})
        };

        if op == "listProfiles" {
            return Some(if scenario == "multiEmptyProfiles" {
                json!({"kind": "profiles", "profiles": []})
            } else if scenario == "multiChatFirstProfiles" {
                json!({
                    "kind": "profiles",
                    "profiles": [
                        { "id": "Profile B", "name": "베타", "isDefault": false },
                        { "id": "Profile A", "name": "알파", "isDefault": true },
                        { "id": "Profile C", "name": "감마", "isDefault": false }
                    ]
                })
            } else {
                json!({"kind": "profiles", "profiles": fake_profiles_json()})
            });
        }
        if op == "handOff" {
            return Some(json!({"kind": "released"}));
        }
        // The default space still belongs to the profile that was the default before.
        if scenario == "multiStaleDefaultSpace" || scenario == "multiStaleUserSpace" {
            let user_owned = scenario == "multiStaleUserSpace";
            if op == "closeSpace" && user_owned {
                return Some(json!({"kind": "spaceInUse"}));
            }
            if op != "closeSpace"
                && pid == "Profile A"
                && (user_owned || !recorded_ops().contains(&"closeSpace".to_string()))
            {
                return Some(json!({"kind": "profileMismatch"}));
            }
        }
        if op == "closeSpace" {
            return Some(if scenario == "multiProfileMismatch" && pid == "Profile A" {
                json!({"kind": "profileMismatch"})
            } else {
                json!({"kind": "closed"})
            });
        }
        if op == "upload" {
            if scenario == "multiProfileMismatch" && pid == "Profile A" {
                return Some(json!({"kind": "profileMismatch"}));
            }
            return Some(match (scenario, pid) {
                ("multiUploadFail429A", "Profile A") => ok(429, String::new(), page_path),
                ("multiUploadFail500A", "Profile A") => ok(500, String::new(), page_path),
                _ => ok(200, "/contrib_service/ttl_1d/fake_blob_001".to_string(), page_path),
            });
        }
        if op == "readUsage" {
            if scenario == "multiProfileMismatch" && pid == "Profile A" {
                return Some(json!({"kind": "profileMismatch"}));
            }
            let usage = match (scenario, pid) {
                ("multiUsageSigMissing", _) => json!({
                    "queryError": "signature_missing",
                    "vxStatus": 200,
                    "vxBody": vxubxb_normal_body(),
                }),
                ("multiUsageBadFormat", _) => json!({
                    "queryStatus": 200,
                    "queryBody": "{\"data\":{}}",
                    "vxStatus": 200,
                    "vxBody": vxubxb_normal_body(),
                }),
                ("multiUsageVxBadFormat", _) => json!({
                    "queryStatus": 200,
                    "queryBody": usage_query_body(0.08, "42000", 0.11, "9"),
                    "vxStatus": 200,
                    "vxBody": ")]}'\n[[\"er\",null]]",
                }),
                ("multiUsageVxHttp500", _) => json!({
                    "queryStatus": 200,
                    "queryBody": usage_query_body(0.08, "42000", 0.11, "9"),
                    "vxStatus": 500,
                    "vxBody": "",
                }),
                ("multiUsageVxError", _) => json!({
                    "queryStatus": 200,
                    "queryBody": usage_query_body(0.08, "42000", 0.11, "9"),
                    "vxError": "timeout",
                }),
                ("multiUsageExhaustedA", "Profile A") => usage_exhausted_json(),
                ("multiUsageLockedAgentA", "Profile A") => usage_locked_agent_json(),
                ("multiPostSendQuotaDailyZero", "Profile A") => usage_daily_zero_json(),
                _ => usage_normal_json(),
            };
            return Some(json!({"kind": "usage", "usage": usage}));
        }
        if op != "fetch" {
            return None;
        }
        if scenario == "multiProfileMismatch" && pid == "Profile A" {
            return Some(json!({"kind": "profileMismatch"}));
        }
        if path == AGENT_PATH || path == CHAT_PATH {
            return Some(match pid {
                "Profile A" => match scenario {
                    "multiPreSend429" => ok(429, String::new(), page_path),
                    "multiPreSendSignedOut" => ok(200, "<html>Sign in</html>".to_string(), page_path),
                    "multiPreSendAccountChanged" => {
                        ok(200, signed_in_html("changed.other@example.com", false), AGENT_PATH)
                    }
                    "multiScanAgentFetchFailed" => json!({"kind": "fetchFailed"}),
                    _ => ok(200, signed_in_html("alpha.one@example.com", false), page_path),
                },
                "Profile B" => {
                    if scenario == "multiScanPartialFail" {
                        ok(200, "<html>Sign in</html>".to_string(), AGENT_PATH)
                    } else if !probe && page_path == AGENT_PATH {
                        json!({"kind": "agentUnavailable"})
                    } else {
                        ok(200, signed_in_html("beta.two@example.com", true), CHAT_PATH)
                    }
                }
                "Profile C" => {
                    if !probe && page_path == AGENT_PATH {
                        json!({"kind": "agentUnavailable"})
                    } else {
                        ok(200, signed_in_html("gamma.three@example.com", true), CHAT_PATH)
                    }
                }
                _ => ok(200, SIGNED_IN.to_string(), page_path),
            });
        }
        if path.contains("/data/batchexecute?") {
            if scenario == "multiLocalizedModels" || scenario == "multiLocalizedEnFail" {
                let is_en = path.contains("hl=en");
                if is_en && scenario == "multiLocalizedEnFail" {
                    return Some(ok(500, String::new(), page_path));
                }
                let body = if is_en {
                    models_body_for(&[
                        ("m-auto", "Auto", "Automatic", Some(6)),
                        ("m-hydro", "4 Hydrogen", "Fast", Some(1)),
                        ("m-neon", "Neon", "Pro", Some(3)),
                        ("m-carbon", "Carbon", "Ultra", Some(8)),
                    ])
                } else {
                    models_body_for(&[
                        ("m-auto", "자동 모드", "자동 선택", Some(6)),
                        ("m-hydro", "4 Hydrogen", "빠른 답변", Some(1)),
                        ("m-neon", "Neon", "고급 추론", Some(3)),
                        ("m-carbon", "카본", "최상위 모델", Some(8)),
                    ])
                };
                return Some(ok(200, body, page_path));
            }
            let body = match pid {
                "Profile B" if scenario == "multiOkProOnBoth" => {
                    models_body_for(&[("m-agent", "Agent Pro", "Agent only", Some(3))])
                }
                "Profile A" => models_body_for(&[
                    ("m-agent", "Agent Pro", "Agent only", Some(3)),
                    ("m-shared", "Shared Fast", "Common", Some(1)),
                ]),
                "Profile B" => models_body_for(&[
                    ("m-chat-only", "Chat Only", "Plain chat", Some(1)),
                    ("m-shared", "Shared Fast", "Common", Some(1)),
                ]),
                "Profile C" => models_body_for(&[("m-gamma", "Gamma Model", "Gamma chat", Some(2))]),
                _ => models_body(),
            };
            return Some(ok(200, body, page_path));
        }
        if path.ends_with("/graphql/xsrfToken") {
            return Some(ok(200, "xsrf-tok".to_string(), page_path));
        }
        if path.ends_with("/executeSubscription") {
            let has_after_usage = input.get("afterUsage").is_some_and(Value::is_object);
            let ok_turn = |status: u16, body: String, usage: Option<Value>| match usage {
                Some(u) => json!({"kind": "ok", "status": status, "body": body, "landedPath": page_path, "usage": u}),
                None => ok(status, body, page_path),
            };
            if pid == "Profile A" {
                match scenario {
                    "multiPostSendFail429" => return Some(ok(429, String::new(), page_path)),
                    "multiPostSend429DailyZero" => {
                        return Some(ok_turn(
                            429,
                            String::new(),
                            has_after_usage.then(usage_daily_zero_json),
                        ));
                    }
                    "multiPostSend429WithNormalUsage" => {
                        return Some(ok_turn(
                            429,
                            String::new(),
                            has_after_usage.then(usage_after_turn_json),
                        ));
                    }
                    "multiPostSendFail500" => return Some(ok(500, String::new(), page_path)),
                    "multiPostSendAction" => {
                        return Some(ok(
                            200,
                            format!(
                                "[{},{}]",
                                turn_frame("STREAMING", "중간"),
                                turn_frame("REQUIRES_CLIENT_ACTION", "승인해 주세요")
                            ),
                            page_path,
                        ));
                    }
                    "multiPostSendQuota1037" => {
                        return Some(ok_turn(
                            200,
                            format!("[{}]", json!({"errors":[{"code":1037}]})),
                            has_after_usage.then(usage_exhausted_json),
                        ));
                    }
                    "multiPostSendQuota1037ProLocked"
                    | "multiPostSendQuota1037ProLockedAgentHost"
                    | "multiPostSendQuota1037ProLockedChatHost"
                    | "multiPostSend429ProLocked"
                    | "multiPostSend429ProLockedAgentHost"
                    | "multiPostSend429ProLockedChatHost" => {
                        let hosts: &[i64] = match scenario {
                            s if s.ends_with("AgentHost") => &[2],
                            s if s.ends_with("ChatHost") => &[1],
                            _ => &[1, 2],
                        };
                        let (status, body) = if scenario.contains("429") {
                            (429, String::new())
                        } else {
                            (200, format!("[{}]", json!({"errors":[{"code":1037}]})))
                        };
                        return Some(ok_turn(
                            status,
                            body,
                            has_after_usage.then(|| usage_locked_pro_json(hosts)),
                        ));
                    }
                    "multiPostSend429Exhausted" => {
                        return Some(ok_turn(
                            429,
                            String::new(),
                            has_after_usage.then(usage_exhausted_json),
                        ));
                    }
                    // Ended while the page was still being opened: the script says so.
                    "multiPreRequestTimeout" => {
                        return Some(json!({"kind": "timeout", "notSent": true}));
                    }
                    "multiPreRequestHandedOff" => {
                        return Some(json!({"kind": "handedOff", "notSent": true}));
                    }
                    // Handing the space over failed after the request: no word that it was not sent.
                    "multiPostSendError" => {
                        return Some(json!({"kind": "error", "code": "EGO_PAGE_UNRESPONSIVE"}));
                    }
                    "multiPostSendFetchFailed" => return Some(json!({"kind": "fetchFailed"})),
                    "multiPostSendTimeout" => return Some(json!({"kind": "timeout"})),
                    "multiPostSendNoResult" => return None,
                    "multiPostSendSpaceInUse" => {
                        return Some(json!({"kind": "spaceInUse", "notSent": true}));
                    }
                    "multiPostSendCutOff" => {
                        return Some(ok(200, format!("[{}", turn_frame("STREAMING", "중간")), page_path));
                    }
                    "multiPostSendQuota1037NoExhaustion" => {
                        return Some(ok_turn(
                            200,
                            format!("[{}]", json!({"errors":[{"code":1037}]})),
                            has_after_usage.then(usage_after_turn_json),
                        ));
                    }
                    "multiPostSendQuotaDailyZero" => {
                        return Some(ok_turn(
                            200,
                            format!("[{}]", json!({"errors":[{"code":1037}]})),
                            has_after_usage.then(usage_daily_zero_json),
                        ));
                    }
                    "multiPostSendQuota1173" => {
                        return Some(ok_turn(
                            200,
                            format!("[{}]", json!({"errors":[{"code":1173}]})),
                            has_after_usage.then(usage_locked_agent_json),
                        ));
                    }
                    "multiPostSendOverload1088" => {
                        return Some(ok_turn(
                            200,
                            format!("[{}]", json!({"errors":[{"code":1088}]})),
                            has_after_usage.then(usage_after_turn_json),
                        ));
                    }
                    _ => {}
                }
            }
            let req: Value =
                serde_json::from_str(input["body"].as_str().unwrap_or("{}")).unwrap_or(Value::Null);
            let r = &req["variables"]["input"]["request"];
            if scenario == "multiThreadNotFound" && request_conversation_id(r).is_some() {
                return Some(ok(
                    200,
                    r#"[{"data":{"generate":{"phase":"FAILED","conversationId":"","error":{"code":13}}}}]"#
                        .to_string(),
                    page_path,
                ));
            }
            let is_agent = r["isAgentChat"].as_bool().unwrap_or(false);
            let has_feat = r.get("userSelectedFeatureMode").is_some();
            let echo = format!(
                "답({pid}): {} / agent={is_agent} / feat={has_feat} / 모델 {} / 생각 {}",
                r["query"]["text"].as_str().unwrap_or(""),
                r["requestedModeId"].as_str().unwrap_or("-"),
                r["requestedThinkingLevel"].as_str().unwrap_or("-")
            );
            let (cid, rid, rcid) = next_turn_ids(r);
            let usage = if has_after_usage {
                Some(if scenario == "multiTurnUsageFail" {
                    json!({"queryError": "signature_missing"})
                } else {
                    usage_after_turn_json()
                })
            } else {
                None
            };
            return Some(ok_turn(
                200,
                format!(
                    ")]}}'\n[{},{}]",
                    turn_frame_with_ids("STREAMING", "답", &cid, &rid, &rcid),
                    turn_frame_with_ids("COMPLETED", &echo, &cid, &rid, &rcid)
                ),
                usage,
            ));
        }
        None
    }

    /// The model name the fake web reports on its final frame (never the requested id).
    pub(crate) const FAKE_ATTRIBUTION: &str = "웹이 고른 모델";

    fn request_conversation_id(req_inner: &Value) -> Option<&str> {
        req_inner
            .pointer("/identifiers/conversationId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn next_turn_ids(req_inner: &Value) -> (String, String, String) {
        let suffix = req_inner["clientTurnId"]
            .as_str()
            .map(|s| s.chars().filter(char::is_ascii_alphanumeric).take(8).collect::<String>())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "1".to_string());
        let prev_cid = request_conversation_id(req_inner);
        let prev_rid = req_inner
            .pointer("/identifiers/parentRequestId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let prev_rcid = req_inner
            .pointer("/identifiers/parentResponseId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let cid = match prev_cid {
            Some(c) => c.to_string(),
            None => format!("c_fake_{suffix}"),
        };
        let mut rid = format!("r_fake_{suffix}");
        if rid == prev_rid {
            rid.push_str("_2");
        }
        let mut rcid = format!("rc_fake_{suffix}");
        if rcid == prev_rcid {
            rcid.push_str("_2");
        }
        (cid, rid, rcid)
    }

    fn turn_frame_with_ids(phase: &str, text: &str, cid: &str, rid: &str, rcid: &str) -> String {
        let mut response = json!({
            "selectedResponseId": rcid,
            "modelResponses": [{
                "responseId": rcid,
                "markdownResponse": text
            }]
        });
        if phase == "COMPLETED" {
            response["modelAttributionName"] = json!(FAKE_ATTRIBUTION);
        }
        json!({
            "data": {
                "generate": {
                    "phase": phase,
                    "conversationId": cid,
                    "requestId": rid,
                    "turn": {
                        "currentTurnIdentifiers": {
                            "conversationId": cid,
                            "requestId": rid
                        },
                        "response": response
                    }
                }
            }
        })
        .to_string()
    }

    fn turn_frame(phase: &str, text: &str) -> String {
        turn_frame_with_ids(phase, text, "c_fake_1", "r_fake_1", "rc_fake_1")
    }

    /// Splits a received script around the slot: `Some(input)` when it is the fixed script with
    /// only base64 in the slot.
    pub(crate) fn received_input(received: &str) -> Option<Value> {
        let (pre, post) = script::EGO_SCRIPT.split_once(script::INPUT_SLOT)?;
        let middle = received.strip_prefix(pre)?.strip_suffix(post)?;
        if !middle.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')) {
            return None;
        }
        serde_json::from_slice(&STANDARD.decode(middle).ok()?).ok()
    }

    fn fake_answer(scenario: &str, input: &Value) -> Option<Value> {
        if scenario.starts_with("multi") {
            return multi_answer(scenario, input);
        }
        let op = input["op"].as_str().unwrap_or("");
        let path = input["path"].as_str().unwrap_or("");
        let page_path = input["pagePath"].as_str().unwrap_or(AGENT_PATH);
        let ok = |body: String| json!({"kind": "ok", "status": 200, "body": body});
        let ok_status = |status: u16, body: String, landed: &str| {
            json!({"kind": "ok", "status": status, "body": body, "landedPath": landed})
        };
        let web = matches!(
            scenario,
            "web"
                | "signedOut"
                | "agentOff"
                | "action"
                | "turnError"
                | "expired"
                | "uploadFail429"
                | "uploadFail500"
                | "uploadBadBlob"
                | "threadNotFound"
                | "threadNotFoundCode5"
                | "threadNotFound404"
                | "threadCode13ThenFail500"
                | "freshCode13Fail"
                | "usageSigMissing"
                | "usageBadFormat"
                | "usageExhaustedA"
                | "turnUsageFail"
                | "turnQuotaQuery1037"
                | "turnQuotaAgent1173"
                | "turnQuotaCode8"
                | "turnOverload1088"
        );
        Some(match scenario {
            _ if web && op == "handOff" => json!({"kind": "released"}),
            _ if web && op == "readUsage" => {
                let usage = match scenario {
                    "usageSigMissing" => json!({
                        "queryError": "signature_missing",
                        "vxStatus": 200,
                        "vxBody": vxubxb_normal_body(),
                    }),
                    "usageBadFormat" => json!({
                        "queryStatus": 200,
                        "queryBody": "{\"data\":{}}",
                        "vxStatus": 200,
                        "vxBody": vxubxb_normal_body(),
                    }),
                    "usageExhaustedA" => usage_exhausted_json(),
                    _ => usage_normal_json(),
                };
                json!({"kind": "usage", "usage": usage})
            }
            _ if web && op == "upload" => match scenario {
                "uploadFail429" => ok_status(429, String::new(), AGENT_PATH),
                "uploadFail500" => ok_status(500, String::new(), AGENT_PATH),
                "uploadBadBlob" => ok_status(200, "not-a-blob".to_string(), AGENT_PATH),
                _ => ok_status(200, "/contrib_service/ttl_1d/fake_blob_001".to_string(), page_path),
            },
            _ if web && (path == AGENT_PATH || path == CHAT_PATH) => ok(match scenario {
                "signedOut" => "<html>Sign in</html>".to_string(),
                "agentOff" => AGENT_OFF.to_string(),
                _ => SIGNED_IN.to_string(),
            }),
            _ if web && path.contains("/data/batchexecute?") => ok(models_body()),
            _ if web && path.ends_with("/graphql/xsrfToken") => ok("xsrf-tok".to_string()),
            _ if web && path.ends_with("/executeSubscription") => {
                // The answer echoes what the request asked for (so tests can check it).
                let has_after_usage = input.get("afterUsage").is_some_and(Value::is_object);
                let ok_turn = |body: String, usage: Option<Value>| match usage {
                    Some(u) => json!({"kind": "ok", "status": 200, "body": body, "usage": u}),
                    None => ok(body),
                };
                let req: Value = serde_json::from_str(input["body"].as_str().unwrap_or("{}")).unwrap_or(Value::Null);
                let r = &req["variables"]["input"]["request"];
                let has_cid = request_conversation_id(r).is_some();
                if scenario == "threadNotFound404" && has_cid {
                    return Some(ok_status(404, String::new(), page_path));
                }
                if scenario == "threadNotFound" && has_cid {
                    return Some(ok(
                        r#"[{"data":{"generate":{"phase":"FAILED","conversationId":"","error":{"code":13}}}}]"#
                            .to_string(),
                    ));
                }
                if scenario == "threadCode13ThenFail500" {
                    return Some(if has_cid {
                        ok(
                            r#"[{"data":{"generate":{"phase":"FAILED","conversationId":"","error":{"code":13}}}}]"#
                                .to_string(),
                        )
                    } else {
                        ok_status(500, String::new(), page_path)
                    });
                }
                if scenario == "threadNotFoundCode5" && has_cid {
                    return Some(ok(
                        r#"[{"data":{"generate":{"phase":"FAILED","conversationId":"c_old","error":{"code":5}}}}]"#
                            .to_string(),
                    ));
                }
                if scenario == "freshCode13Fail" {
                    return Some(ok(
                        r#"[{"data":{"generate":{"phase":"FAILED","conversationId":"","error":{"code":13}}}}]"#
                            .to_string(),
                    ));
                }
                let echo = format!(
                    "답: {} / 모델 {} / 생각 {}",
                    r["query"]["text"].as_str().unwrap_or(""),
                    r["requestedModeId"].as_str().unwrap_or("-"),
                    r["requestedThinkingLevel"].as_str().unwrap_or("-")
                );
                let (cid, rid, rcid) = next_turn_ids(r);
                let (body, usage) = match scenario {
                    "action" => (
                        format!(
                            "[{},{}]",
                            turn_frame_with_ids("STREAMING", "중간", &cid, &rid, &rcid),
                            turn_frame_with_ids("REQUIRES_CLIENT_ACTION", "승인해 주세요", &cid, &rid, &rcid)
                        ),
                        has_after_usage.then(usage_after_turn_json),
                    ),
                    "turnError" => (
                        format!("[{}]", json!({"errors":[{"code":7,"message":"SECRET upstream text"}]})),
                        has_after_usage.then(usage_after_turn_json),
                    ),
                    "expired" => (
                        format!("[{}]", json!({"errors":[{"code":1061}]})),
                        has_after_usage.then(usage_after_turn_json),
                    ),
                    "turnQuotaQuery1037" => (
                        format!("[{}]", json!({"errors":[{"code":1037}]})),
                        has_after_usage.then(usage_exhausted_json),
                    ),
                    "turnQuotaAgent1173" => (
                        format!("[{}]", json!({"errors":[{"code":1173}]})),
                        has_after_usage.then(usage_locked_agent_json),
                    ),
                    "turnQuotaCode8" => (
                        format!("[{}]", json!({"errors":[{"code":8}]})),
                        has_after_usage.then(usage_exhausted_json),
                    ),
                    "turnOverload1088" => (
                        format!("[{}]", json!({"errors":[{"code":1088}]})),
                        has_after_usage.then(usage_after_turn_json),
                    ),
                    "turnUsageFail" => (
                        format!(
                            ")]}}'\n[{},{}]",
                            turn_frame_with_ids("STREAMING", "답:", &cid, &rid, &rcid),
                            turn_frame_with_ids("COMPLETED", &echo, &cid, &rid, &rcid)
                        ),
                        has_after_usage.then(|| json!({"queryError": "signature_missing"})),
                    ),
                    _ => (
                        format!(
                            ")]}}'\n[{},{}]",
                            turn_frame_with_ids("STREAMING", "답:", &cid, &rid, &rcid),
                            turn_frame_with_ids("COMPLETED", &echo, &cid, &rid, &rcid)
                        ),
                        has_after_usage.then(usage_after_turn_json),
                    ),
                };
                ok_turn(body, usage)
            }
            "echo" => json!({"kind": "ok", "status": 201, "body": input.to_string()}),
            "profiles" => json!({"kind": "profiles", "profiles": fake_profiles_json()}),
            "closeSpace" => json!({"kind": "closed"}),
            "profileMismatch" => json!({"kind": "profileMismatch"}),
            "agentUnavailable" => json!({"kind": "agentUnavailable"}),
            "redirect" => json!({"kind": "fetchFailed"}),
            "login" => json!({"kind": "needsLogin"}),
            "handedOff" => json!({"kind": "handedOff"}),
            "spaceInUse" => json!({"kind": "spaceInUse"}),
            "timeout" => json!({"kind": "timeout"}),
            "error" => json!({"kind": "error", "code": "EGO_PAGE_UNRESPONSIVE"}),
            "leaky" => json!({"kind": "error", "code": "cookie=SECRET; prompt text"}),
            _ => return None,
        })
    }

    pub(crate) fn run_fake(scenario: &str) -> i32 {
        let mut received = String::new();
        let _ = std::io::stdin().read_to_string(&mut received);
        let input = received_input(&received);
        if let Some(record) = std::env::var_os(RECORD_ENV) {
            let line = json!({"intact": input.is_some(), "input": input.clone().unwrap_or(Value::Null)});
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(record).unwrap();
            writeln!(f, "{line}").unwrap();
        }
        if let (Some(trigger), Some(acc_path), Some(inp)) = (
            std::env::var_os(DISABLE_ON_PROFILE_ENV),
            std::env::var_os(DISABLE_ACCOUNTS_ENV),
            input.as_ref(),
        ) {
            if inp["op"].as_str() == Some("fetch")
                && inp["probePage"].as_bool() == Some(true)
                && inp["profileId"].as_str() == trigger.to_str()
            {
                let path = PathBuf::from(acc_path);
                super::super::accounts::AccountsRegistry::set_enabled_at(&path, "Profile A", false)
                    .unwrap();
            }
        }
        if let (Some(suffix), Some(acc_path), Some(inp)) = (
            std::env::var(DISABLE_ON_PATH_ENV).ok(),
            std::env::var_os(DISABLE_ACCOUNTS_ENV),
            input.as_ref(),
        ) {
            if inp["profileId"].as_str() == Some("Profile A")
                && inp["path"].as_str().is_some_and(|p| p.ends_with(&suffix))
            {
                let path = PathBuf::from(acc_path);
                super::super::accounts::AccountsRegistry::set_enabled_at(&path, "Profile A", false)
                    .unwrap();
            }
        }
        if let (Some(action), Some(cfg_dir), Some(conv_key), Some(inp)) = (
            std::env::var_os(TURN_MUTATE_ACTION_ENV),
            std::env::var_os(TURN_MUTATE_CFG_ENV),
            std::env::var_os(TURN_MUTATE_KEY_ENV),
            input.as_ref(),
        ) {
            if inp["op"].as_str() == Some("fetch")
                && inp["path"]
                    .as_str()
                    .is_some_and(|p| p.ends_with("/executeSubscription"))
            {
                let cfg = PathBuf::from(cfg_dir);
                let key = conv_key.to_string_lossy();
                match action.to_str() {
                    Some("clear") => {
                        let _ = super::super::relay::clear_session_thread(&cfg, &key, 999);
                    }
                    Some("corrupt") => {
                        if let Some(safe) = super::super::relay::normalize_conversation_key(&key) {
                            let state_dir = super::super::relay::relay_state_dir(&cfg);
                            let _ = std::fs::create_dir_all(&state_dir);
                            let path = super::super::relay::session_state_path(&state_dir, &safe);
                            let _ = std::fs::write(path, "{corrupted-mid-turn");
                        }
                    }
                    _ => {}
                }
            }
        }
        if let (Some(trigger), Some(acc_path), Some(target), Some(inp)) = (
            std::env::var_os(ACC_MUTATE_ON_PROFILE_ENV),
            std::env::var_os(ACC_MUTATE_PATH_ENV),
            std::env::var_os(ACC_MUTATE_TARGET_ENV),
            input.as_ref(),
        ) {
            if matches!(inp["op"].as_str(), Some("fetch" | "readUsage"))
                && inp["profileId"].as_str() == trigger.to_str()
            {
                let path = PathBuf::from(acc_path);
                let target_id = target.to_string_lossy().to_string();
                let now = crate::config::now_ms();
                let recorded_ms = std::env::var(ACC_MUTATE_RECORDED_MS_ENV)
                    .ok()
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(now + 1_000);
                let reset_ms = std::env::var(ACC_MUTATE_RESET_MS_ENV)
                    .ok()
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(now + 3_600_000);
                let mut u = super::super::usage::AccountUsage::default();
                u.apply_query_ok(
                    super::super::usage::ParsedUsagePage {
                        five_hour: Some(super::super::usage::UsageWindow {
                            percent_used: super::super::usage::UsagePct::from_bps(7_700),
                            remaining_credits: Some(1_234),
                            reset_at_ms: Some(reset_ms),
                        }),
                        weekly: None,
                        daily_remaining: Some(3),
                        subscription_tier: Some("GOOGLE_AI_ULTRA".into()),
                    },
                    recorded_ms,
                );
                u.record_quota_hit_at(
                    super::super::usage::QuotaScope::Query,
                    Some(reset_ms),
                    recorded_ms,
                );
                let reason = super::super::usage::format_quota_reached_ko(
                    super::super::usage::QuotaScope::Query,
                    Some(reset_ms),
                    recorded_ms,
                );
                super::super::accounts::AccountsRegistry::record_usage_update_at(
                    &path,
                    super::super::accounts::AccountUsageUpdate {
                        profile_id: target_id,
                        usage: u,
                        health: Some((
                            super::super::accounts::AccountHealth::RateLimited,
                            reason,
                        )),
                        started_at_ms: recorded_ms,
                        query_ok: true,
                        mode_quota_ok: true,
                    },
                );
            }
        }
        if scenario == "grandchild_hang" {
            if let Some(pid_path) = std::env::var_os(PID_ENV) {
                let _ = std::fs::write(pid_path, std::process::id().to_string());
            }
            let cap = teamproxy_testkit::HANG_GUARD * 2;
            std::thread::park_timeout(cap);
            if let Some(exited_path) = std::env::var_os("TEAMPROXY_FAKE_EGO_GC_EXITED") {
                let _ = std::fs::write(exited_path, "self-exited");
            }
            return 0;
        }
        if scenario == "hang" {
            std::fs::write(std::env::var_os(PID_ENV).unwrap(), std::process::id().to_string()).unwrap();
            loop {
                std::thread::park();
            }
        }
        if scenario == "hang_with_grandchild" {
            let mut gc = std::process::Command::new(std::env::current_exe().unwrap());
            gc.arg("nodejs")
                .env(FAKE_ENV, "grandchild_hang")
                .env(PID_ENV, std::env::var_os(PID_ENV).unwrap())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::inherit())
                .stderr(std::process::Stdio::inherit());
            let mut child = gc.spawn().unwrap();
            let cap = teamproxy_testkit::HANG_GUARD;
            std::thread::park_timeout(cap);
            let _ = child.wait();
            return 0;
        }
        if scenario == "echo_with_lingering_grandchild" {
            let pid_path = std::env::var_os(PID_ENV).unwrap();
            let mut gc = std::process::Command::new(std::env::current_exe().unwrap());
            gc.arg("nodejs")
                .env(FAKE_ENV, "grandchild_hang")
                .env_remove(PID_ENV)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::inherit())
                .stderr(std::process::Stdio::inherit());
            let mut child = gc.spawn().unwrap();
            std::fs::write(pid_path, child.id().to_string()).unwrap();
            let _ = child.try_wait();
        }
        let answer = input.as_ref().and_then(|i| {
            let eff = if scenario == "echo_with_lingering_grandchild" {
                "echo"
            } else {
                scenario
            };
            fake_answer(eff, i)
        });
        let stream = std::env::var(STREAM_ENV).unwrap_or_default();
        let mut stdout = std::io::stdout();
        let mut stderr = std::io::stderr();
        if stream == "noisy" {
            // Large noise on both streams (more than a pipe buffer each) before the result: a
            // reader that drains one stream after the other would stall here.
            let noise = format!("{NOISE}\n").repeat(NOISE_BYTES / (NOISE.len() + 1));
            stderr.write_all(noise.as_bytes()).unwrap();
            stdout.write_all(noise.as_bytes()).unwrap();
        }
        let out: &mut dyn std::io::Write = if stream == "stdout" || stream.is_empty() { &mut stdout } else { &mut stderr };
        let nonce = input
            .as_ref()
            .and_then(|v| v["resultNonce"].as_str())
            .unwrap_or("");
        let real_mark = format!("{}{nonce} ", script::RESULT_MARK_PREFIX);
        if scenario == "spoofed_prefix" {
            writeln!(
                out,
                "\nTEAMPROXY_GEMINI_EGO_RESULT {{\"kind\":\"ok\",\"status\":999,\"body\":\"spoofed\"}}"
            )
            .unwrap();
            writeln!(
                out,
                "TEAMPROXY_GEMINI_EGO_RESULT:wrongnonce {{\"kind\":\"ok\",\"status\":998,\"body\":\"wrong-nonce\"}}"
            )
            .unwrap();
            writeln!(out, "{real_mark}not-json-noise").unwrap();
            writeln!(out, "{real_mark}{{\"kind\":\"ok\",\"status\":201,\"body\":\"real\"}}").unwrap();
            out.flush().unwrap();
            return 0;
        }
        match answer {
            // The harness may have printed `test … ` without a newline: start a fresh line.
            Some(ref a) => writeln!(out, "\nego-browser log line\n{real_mark}{a}").unwrap(),
            None => writeln!(out, "\nno result here").unwrap(),
        }
        out.flush().unwrap();
        if answer.is_some() {
            0
        } else {
            1
        }
    }

    /// A transport driving the fake, with its records in a temp dir.
    pub(crate) struct Fake {
        pub(crate) dir: tempfile::TempDir,
        pub(crate) transport: EgoTransport,
    }

    impl Fake {
        pub(crate) fn new(scenario: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut transport = EgoTransport::with_binary(std::env::current_exe().unwrap());
            transport.extra_env = vec![
                (FAKE_ENV.into(), scenario.into()),
                (RECORD_ENV.into(), dir.path().join("record.jsonl").to_string_lossy().into_owned()),
                (PID_ENV.into(), dir.path().join("pid").to_string_lossy().into_owned()),
            ];
            transport.run_lock = dir.path().join("locks").join("gemini-ego.lock");
            Self { dir, transport }
        }

        pub(crate) fn on_stream(scenario: &str, stream: &str) -> Self {
            let mut fake = Self::new(scenario);
            fake.transport.extra_env.push((STREAM_ENV.into(), stream.into()));
            fake
        }

        pub(crate) fn records(&self) -> Vec<Value> {
            std::fs::read_to_string(self.dir.path().join("record.jsonl"))
                .unwrap_or_default()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }

        pub(crate) fn ops(&self) -> Vec<String> {
            self.records()
                .iter()
                .map(|r| r["input"]["op"].as_str().unwrap_or("").to_string())
                .collect()
        }

        /// Take this fake's machine run lock through an independent file handle, simulating
        /// another TeamProxy process holding the EGO browser turn.
        pub(crate) fn hold_machine_turn(&self) -> teamproxy_platform::PrivateFileLock {
            let path = &self.transport.run_lock;
            teamproxy_platform::create_private_dir_all(path.parent().unwrap()).unwrap();
            teamproxy_platform::try_lock_private_file(path)
                .unwrap()
                .expect("the run lock is free")
        }

        /// When `trigger_profile` is probed during `scan_accounts`, concurrently disable
        /// `Profile A` in `accounts_path` (zero-sleep deterministic race test).
        pub(crate) fn disable_profile_a_when_probing(
            &mut self,
            trigger_profile: &str,
            accounts_path: &std::path::Path,
        ) {
            self.transport
                .extra_env
                .push((DISABLE_ON_PROFILE_ENV.into(), trigger_profile.into()));
            self.transport.extra_env.push((
                DISABLE_ACCOUNTS_ENV.into(),
                accounts_path.to_string_lossy().into_owned(),
            ));
        }

        /// While a `Profile A` request whose path ends with `path_suffix` is in flight, disable
        /// `Profile A` in `accounts_path`.
        pub(crate) fn disable_profile_a_on_path(
            &mut self,
            path_suffix: &str,
            accounts_path: &std::path::Path,
        ) {
            self.transport
                .extra_env
                .push((DISABLE_ON_PATH_ENV.into(), path_suffix.into()));
            self.transport.extra_env.push((
                DISABLE_ACCOUNTS_ENV.into(),
                accounts_path.to_string_lossy().into_owned(),
            ));
        }

        /// While `executeSubscription` is in flight, mutate `conv_key`'s relay state under
        /// `config_dir` (`"clear"` runs `clear_session_thread`; `"corrupt"` writes malformed JSON).
        pub(crate) fn mutate_session_on_turn(
            &mut self,
            action: &str,
            config_dir: &std::path::Path,
            conv_key: &str,
        ) {
            self.transport
                .extra_env
                .push((TURN_MUTATE_ACTION_ENV.into(), action.into()));
            self.transport.extra_env.push((
                TURN_MUTATE_CFG_ENV.into(),
                config_dir.to_string_lossy().into_owned(),
            ));
            self.transport
                .extra_env
                .push((TURN_MUTATE_KEY_ENV.into(), conv_key.into()));
        }

        /// When handling a request for `trigger_profile`, mutate `mutated_profile` in
        /// `accounts_path` with a fresher measurement + `RateLimited` + `quota_limited_until_ms`
        /// + `quota_recorded_at_ms` (deterministic zero-sleep ordering test).
        pub(crate) fn mutate_accounts_on_profile(
            &mut self,
            trigger_profile: &str,
            accounts_path: &std::path::Path,
            mutated_profile: &str,
            recorded_at_ms: i64,
            reset_at_ms: i64,
        ) {
            self.transport
                .extra_env
                .push((ACC_MUTATE_ON_PROFILE_ENV.into(), trigger_profile.into()));
            self.transport.extra_env.push((
                ACC_MUTATE_PATH_ENV.into(),
                accounts_path.to_string_lossy().into_owned(),
            ));
            self.transport
                .extra_env
                .push((ACC_MUTATE_TARGET_ENV.into(), mutated_profile.into()));
            self.transport.extra_env.push((
                ACC_MUTATE_RECORDED_MS_ENV.into(),
                recorded_at_ms.to_string(),
            ));
            self.transport.extra_env.push((
                ACC_MUTATE_RESET_MS_ENV.into(),
                reset_at_ms.to_string(),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::*;
    use super::*;
    use serde_json::{json, Value};
    use teamproxy_testkit::{wait_until, within, NEVER_HAPPENS};

    /// Entry of the fake `ego-browser` (see [`fake`]); run normally, it checks that a built
    /// script reads back intact.
    #[test]
    fn fake_ego_browser_nodejs_entry() {
        if let Some(scenario) = std::env::var_os(FAKE_ENV) {
            std::process::exit(run_fake(&scenario.to_string_lossy()));
        }
        let req = page_request();
        let input = EgoInput {
            op: "fetch",
            interactive: false,
            space_name: SPACE_NAME,
            profile_id: None,
            page_path: AGENT_PATH,
            probe_page: false,
            method: "GET",
            path: &req.path,
            headers: BTreeMap::new(),
            body: None,
            timeout_ms: 1,
            nav_timeout_ms: 1,
            after_usage: None,
        };
        let (built, _mark) = build_script(&input).unwrap();
        let back = received_input(&built).unwrap();
        assert_eq!(back["path"], "/agent");
    }

    fn page_request() -> WebRequest {
        WebRequest {
            method: WebMethod::Get,
            path: AGENT_PATH.to_string(),
            headers: vec![("accept", "text/html".to_string())],
            body: None,
            timeout: Some(Duration::from_secs(30)),
        }
    }

    fn turn_request(prompt_body: &str) -> WebRequest {
        WebRequest {
            method: WebMethod::Post,
            path: "/_/BardChatUi/graphql/schemas/GEMINI_WEB_GRAPHQL/executeSubscription".to_string(),
            headers: vec![
                ("content-type", "application/json".to_string()),
                ("x-framework-xsrf-token", "tok".to_string()),
            ],
            body: Some(prompt_body.to_string()),
            timeout: None,
        }
    }

    fn err_of(r: Result<WebResponse, GeminiError>) -> GeminiError {
        match r {
            Err(e) => e,
            Ok(resp) => panic!("expected an error, got HTTP {}", resp.status),
        }
    }

    #[test]
    fn script_is_fixed_and_touches_nothing_else() {
        let s = script::EGO_SCRIPT;
        assert_eq!(s.matches(script::INPUT_SLOT).count(), 1);
        assert!(s.contains(&format!("decode(\"{}\")", script::INPUT_SLOT)), "slot sits inside a string literal");
        assert!(s.contains(&format!("const MARK_PREFIX = \"{}\";", script::RESULT_MARK_PREFIX)));
        assert!(s.contains("const ORIGIN = \"https://gemini.google.com\";"));
        assert!(s.contains(&format!("const UPLOAD_URL = \"{UPLOAD_URL}\";")));
        assert!(s.contains(&format!("const SPACE = \"{SPACE_NAME}\";")));
        assert!(s.contains("const PAGES = [\"/agent\", \"/app\"];"));
        for required in [
            "cache: \"no-store\"",
            "mode: \"same-origin\"",
            "credentials: \"same-origin\"",
            "mode: \"cors\"",
            "credentials: \"include\"",
            "credentials: \"omit\"",
            "redirect: \"error\"",
            "input.op === \"upload\"",
            "ISLANDS_ASSET_PREFIX",
            "EXECUTE_QUERY_SUFFIX",
            "readUsage",
            "afterUsage",
            "const deadline = Date.now() + totalBudgetMs;",
            "const remainingMs = () => deadline - Date.now();",
            "<= 200",
            "validSpace",
            "profileMismatch",
            "agentUnavailable",
            "listProfiles",
            "closeSpace",
            "finish({ keep: false })",
        ] {
            assert!(s.contains(required), "{required}");
        }
        // `notSent` is proof only if every request of the input's own goes out through `request`.
        assert!(s.contains("requested = true;\n  return page.fetch(url, options);"));
        assert!(s.contains("if (!requested) result.notSent = true;"));
        assert_eq!(s.matches("notSent").count(), 2, "set in one place");
        assert_eq!(s.matches("requested = ").count(), 2, "never taken back");
        let own_requests = s.matches("response = await ").count();
        assert_eq!((own_requests, s.matches("response = await request(page, ").count()), (3, 3));
        for banned in [
            ".cdp(",
            "evaluate(",
            "cookie",
            "Storage",
            "claimTaskSpace",
            "saveAs",
            "process.env",
            "import(",
            "require(",
            "response.headers",
            "response.url",
            "ORIGIN + \"/app\"",
        ] {
            assert!(!s.contains(banned), "{banned}");
        }
    }

    #[test]
    fn request_data_only_fills_the_base64_slot() {
        let hostile = "\"); process.exit(1); //\n`${x}` </script> \\u0022 __TEAMPROXY_GEMINI_EGO_INPUT__";
        let req = turn_request(hostile);
        let headers = req.headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        let input = EgoInput {
            op: "fetch",
            interactive: false,
            space_name: SPACE_NAME,
            profile_id: None,
            page_path: AGENT_PATH,
            probe_page: false,
            method: "POST",
            path: &req.path,
            headers,
            body: req.body.as_deref(),
            timeout_ms: 5,
            nav_timeout_ms: 5,
            after_usage: None,
        };
        let (built, mark1) = build_script(&input).unwrap();
        let (_built2, mark2) = build_script(&input).unwrap();
        assert_ne!(mark1, mark2, "each build_script call must emit a distinct per-run nonce");
        assert!(mark1.starts_with(script::RESULT_MARK_PREFIX));
        let back = received_input(&built).expect("only the slot changed, and only to base64");
        assert_eq!(back["body"], hostile);
        let nonce = back["resultNonce"].as_str().expect("resultNonce present in input JSON");
        assert_eq!(mark1, format!("{}{nonce} ", script::RESULT_MARK_PREFIX));
        assert!(!built.contains("process.exit"));
    }

    #[test]
    fn only_the_fixed_requests_pass() {
        let ok = |r: &WebRequest| check_request(r).is_ok();
        assert!(ok(&page_request()));
        let mut chat_page = page_request();
        chat_page.path = CHAT_PATH.to_string();
        assert!(ok(&chat_page), "GET /app is allowed for plain chat accounts");
        assert!(ok(&turn_request("{}")));
        let mut models = page_request();
        models.method = WebMethod::Post;
        models.path = "/u/1/_/BardChatUi/data/batchexecute?rpcids=otAQ7b&source-path=%2Fagent&bl=b&_reqid=1&rt=c".into();
        models.body = Some("f.req=x&at=y".into());
        assert!(ok(&models));
        let mut xsrf = page_request();
        xsrf.path = "/_/BardChatUi/graphql/xsrfToken".into();
        assert!(ok(&xsrf));
        let mut exec_query = turn_request("{}");
        exec_query.path = "/_/BardChatUi/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery".into();
        assert!(ok(&exec_query));
        let mut exec_query_u1 = exec_query.clone();
        exec_query_u1.path = "/u/1/_/BardChatUi/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery".into();
        assert!(ok(&exec_query_u1));

        let mut get_exec_query = exec_query.clone();
        get_exec_query.method = WebMethod::Get;
        get_exec_query.body = None;
        assert!(!ok(&get_exec_query), "GET executeQuery must be refused");
        let mut query_exec_query = exec_query.clone();
        query_exec_query.path = "/_/BardChatUi/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery?x=1".into();
        assert!(!ok(&query_exec_query), "POST executeQuery with query string must be refused");
        let mut get_usage = page_request();
        get_usage.path = "/usage".into();
        assert!(!ok(&get_usage), "GET /usage must be refused");

        let bad_paths = [
            "/",
            "/usage",
            "/agent/x",
            "/app/x",
            "/app?x=1",
            "//evil.example/_/BardChatUi/graphql/xsrfToken",
            "https://evil.example/agent",
            "/x/../_/BardChatUi/graphql/xsrfToken",
            "/_/Other/graphql/xsrfToken",
            "/_/BardChatUi/graphql/xsrfToken?x=1",
            "/_/BardChatUi/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery?x=1",
            "/_/BardChatUi/data/batchexecute",
            "/_/BardChatUi/data/batchexecute?a=1#frag",
            "/_/BardChatUi/data/batchexecute?next=/x",
            "/_/BardChatUi/upload",
        ];
        for p in bad_paths {
            let mut r = models.clone();
            r.path = p.into();
            assert!(!ok(&r), "{p}");
            let mut g = xsrf.clone();
            g.path = p.into();
            assert!(!ok(&g), "{p}");
        }
        // Wrong method, body on GET.
        let mut r = xsrf.clone();
        r.method = WebMethod::Post;
        assert!(!ok(&r));
        let mut r = chat_page.clone();
        r.method = WebMethod::Post;
        assert!(!ok(&r), "POST /app is refused");
        let mut r = chat_page.clone();
        r.body = Some("x".into());
        assert!(!ok(&r), "GET /app with body is refused");
        let mut r = page_request();
        r.body = Some("x".into());
        assert!(!ok(&r));
        // Headers: only the application ones, no control characters, no duplicates.
        for (name, value) in [
            ("cookie", "a=b"),
            ("authorization", "Bearer x"),
            ("origin", "https://evil.example"),
            ("referer", "https://evil.example"),
            ("user-agent", "x"),
            ("accept", "a\r\nx-evil: 1"),
        ] {
            let mut r = turn_request("{}");
            r.headers.push((name, value.to_string()));
            assert!(!ok(&r), "{name}");
        }
        let mut r = turn_request("{}");
        r.headers.push(("content-type", "text/plain".into()));
        assert!(!ok(&r), "duplicate header");
    }

    #[tokio::test]
    async fn rejected_requests_never_start_ego() {
        let fake = Fake::new("echo");
        let mut r = page_request();
        r.headers.push(("cookie", "a=b".into()));
        let err = err_of(fake.transport.send(&r).await);
        assert_eq!(err.kind(), "invalid_request");
        assert!(fake.records().is_empty(), "no ego-browser run");
    }

    #[tokio::test]
    async fn send_carries_the_request_and_returns_status_and_body_only() {
        let fake = Fake::new("echo");
        let prompt = "{\"q\":\"안녕 \\\" ); alert(1)\"}";
        let resp = within("ego echo", fake.transport.send(&turn_request(prompt))).await.unwrap();
        assert_eq!(resp.status, 201);
        let echoed: Value = serde_json::from_str(&resp.body).unwrap();
        assert_eq!(echoed["op"], "fetch");
        assert_eq!(echoed["interactive"], false);
        assert_eq!(echoed["pagePath"], "/agent");
        assert_eq!(echoed["method"], "POST");
        assert_eq!(echoed["body"], prompt);
        assert_eq!(echoed["headers"], json!({"content-type": "application/json", "x-framework-xsrf-token": "tok"}));
        assert_eq!(echoed["timeoutMs"], millis(TURN_TIMEOUT), "the turn gets the turn bound");
        let records = fake.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["intact"], true, "the fixed script arrived with only the slot filled");
    }

    #[tokio::test]
    async fn failures_map_to_explicit_errors() {
        let cases: &[(&str, &str, &str)] = &[
            ("redirect", "needs_user", "요청이 막혔습니다"),
            ("login", "needs_user", "로그인이 필요"),
            ("handedOff", "needs_user", "자동으로 가져오지 않았습니다"),
            ("spaceInUse", "needs_user", "사용자가 만든"),
            ("profileMismatch", "profile_mismatch", "프로필이 요청한 프로필과 달라"),
            ("agentUnavailable", "needs_user", "웹 에이전트를 쓸 수 없습니다"),
            ("timeout", "timed_out", ""),
            ("error", "needs_user", "EGO_PAGE_UNRESPONSIVE"),
            ("leaky", "needs_user", "알 수 없음"),
            ("garbage", "needs_user", "결과를 받지 못했습니다"),
        ];
        for (scenario, kind, text) in cases {
            let fake = Fake::new(scenario);
            let err = err_of(within(scenario, fake.transport.send(&page_request())).await);
            assert_eq!(err.kind(), *kind, "{scenario}");
            let shown = err.to_string();
            assert!(shown.contains(text), "{scenario}: {shown}");
            assert!(!shown.contains("SECRET") && !shown.contains("prompt text"), "{scenario}: raw text never shown");
            assert_eq!(fake.ops(), ["fetch"], "{scenario}: a background call never hands the space over");
        }
    }

    #[tokio::test]
    async fn the_result_is_read_from_either_stream_and_nothing_else_is_kept() {
        // (a) stderr only (macOS ego-browser 2.2.1), (b) stdout only, (c) a megabyte of noise
        // on both streams, result on stderr.
        for stream in ["stderr", "stdout", "noisy"] {
            let fake = Fake::on_stream("echo", stream);
            let resp = within(stream, fake.transport.send(&page_request())).await.unwrap();
            assert_eq!(resp.status, 201, "{stream}");
            assert_eq!(serde_json::from_str::<Value>(&resp.body).unwrap()["path"], "/agent", "{stream}");
            assert!(!resp.body.contains("SECRET-NOISE"), "{stream}: only the result line is used");
        }
        // (d) over the per-stream cap: an explicit error, no noise in it.
        let mut fake = Fake::on_stream("echo", "noisy");
        fake.transport.max_output = (NOISE_BYTES / 2) as u64;
        let err = err_of(within("ego over cap", fake.transport.send(&page_request())).await);
        assert_eq!(err, GeminiError::UnknownFormat("EGO 응답 크기"));
        // (e) no result line on either stream.
        for stream in ["stderr", "stdout", "noisy"] {
            let fake = Fake::on_stream("garbage", stream);
            let err = err_of(within(stream, fake.transport.send(&page_request())).await);
            assert_eq!(err, GeminiError::NeedsUser(NO_RESULT.into()), "{stream}");
            assert!(!err.to_string().contains("SECRET-NOISE"));
        }
    }

    #[tokio::test]
    async fn missing_ego_browser_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let t = EgoTransport::with_binary(dir.path().join("ego-browser"));
        assert_eq!(err_of(t.send(&page_request()).await), GeminiError::EgoUnavailable);
    }

    #[tokio::test]
    async fn a_hung_run_times_out_and_is_killed() {
        // A slow start may be killed before it wrote its pid: then the run is repeated with a
        // longer bound, so the kill is always checked on a child that really started.
        let mut checked = false;
        for bound in [NEVER_HAPPENS, NEVER_HAPPENS * 4, NEVER_HAPPENS * 16] {
            let mut fake = Fake::new("hang");
            fake.transport.nav_timeout = Duration::ZERO;
            fake.transport.start_slack = Duration::ZERO;
            let mut req = page_request();
            req.timeout = Some(bound);
            let err = err_of(within("ego timeout", fake.transport.send(&req)).await);
            assert_eq!(err, GeminiError::TimedOut);
            let pid = std::fs::read_to_string(fake.dir.path().join("pid"))
                .ok()
                .and_then(|s| s.parse::<u32>().ok());
            if let Some(pid) = pid {
                wait_until("hung ego-browser killed", || !teamproxy_platform::is_process_alive(pid)).await;
                checked = true;
                break;
            }
        }
        assert!(checked, "the hung child never started within the longest bound");
    }

    #[tokio::test]
    async fn dropping_a_call_kills_exactly_its_child_and_a_busy_wait_is_bounded() {
        let fake = Fake::new("hang");
        let pid_file = fake.dir.path().join("pid");
        let transport = fake.transport.clone();
        let call = tokio::spawn(async move { transport.send(&page_request()).await });
        wait_until("hung ego-browser started", || std::fs::read_to_string(&pid_file).is_ok_and(|s| !s.is_empty())).await;
        let pid: u32 = std::fs::read_to_string(&pid_file).unwrap().parse().unwrap();
        // While it runs, a bounded caller is told the browser is busy (no second run).
        let quick = Fake::new("echo");
        let busy = quick.transport.clone().busy_wait(Some(Duration::ZERO));
        assert_eq!(err_of(within("busy", busy.send(&page_request())).await), GeminiError::Busy);
        assert!(quick.records().is_empty());
        call.abort();
        let _ = call.await;
        wait_until("dropped ego-browser killed", || !teamproxy_platform::is_process_alive(pid)).await;
        // The one-at-a-time turn was released: the next run goes through.
        let resp = within("next ego run", quick.transport.send(&page_request())).await.unwrap();
        assert_eq!(resp.status, 201);
    }

    #[tokio::test]
    async fn a_switch_turned_off_while_waiting_stops_the_run_before_anything_is_sent() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let first = Fake::new("hang");
        let pid_file = first.dir.path().join("pid");
        let holder = first.transport.clone();
        let running = tokio::spawn(async move { holder.send(&page_request()).await });
        wait_until("first run holds the turn", || std::fs::read_to_string(&pid_file).is_ok_and(|s| !s.is_empty())).await;

        // A second call waits for the turn with the switch ON ...
        let on = Arc::new(AtomicBool::new(true));
        let flag = on.clone();
        let second = Fake::new("echo");
        let gated = second.transport.clone().gate(Some(RunGate::new(move || {
            if flag.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err("등록이 해제돼 요청하지 않았습니다".to_string())
            }
        })));
        let waiting = tokio::spawn(async move { gated.send(&page_request()).await });
        // ... the user turns it OFF while it waits, then the first run ends.
        on.store(false, Ordering::SeqCst);
        running.abort();
        let _ = running.await;
        let err = err_of(within("gated run", waiting).await.unwrap());
        assert_eq!(err, GeminiError::Disabled("등록이 해제돼 요청하지 않았습니다".into()));
        assert_eq!(err.kind(), "disabled");
        assert!(second.records().is_empty(), "no ego-browser run, nothing sent");

        // Switch ON again: the same transport runs normally.
        on.store(true, Ordering::SeqCst);
        let flag = on.clone();
        let gated = second.transport.clone().gate(Some(RunGate::new(move || {
            flag.load(Ordering::SeqCst).then_some(()).ok_or_else(|| "꺼짐".to_string())
        })));
        assert_eq!(within("gated on", gated.send(&page_request())).await.unwrap().status, 201);
    }

    /// Takes `fake`'s machine run lock through a handle of its own: what another TeamProxy
    /// process (a second MCP server, the GUI) in the middle of its run looks like to this one.
    fn hold_machine_turn(fake: &Fake) -> teamproxy_platform::PrivateFileLock {
        fake.hold_machine_turn()
    }

    /// Polls `call` once (no delay): `true` while it is still waiting.
    async fn first_poll_pending<F: std::future::Future>(call: std::pin::Pin<&mut F>) -> bool {
        let mut call = call;
        std::future::poll_fn(|cx| std::task::Poll::Ready(call.as_mut().poll(cx).is_pending())).await
    }

    #[tokio::test]
    async fn another_process_holding_the_machine_turn_keeps_this_run_from_starting() {
        let _global_contention = EGO_RUN.lock().await;
        let fake = Fake::new("echo");
        let transport = fake
            .transport
            .clone()
            .with_process_lock(std::sync::Arc::new(tokio::sync::Mutex::new(())));
        let other = hold_machine_turn(&fake);
        // A bounded caller is told the browser is busy; no ego-browser run, nothing sent.
        let bounded = transport.clone().busy_wait(Some(NEVER_HAPPENS));
        assert_eq!(err_of(within("busy across processes", bounded.send(&page_request())).await), GeminiError::Busy);
        assert!(fake.records().is_empty(), "no run while another process runs");
        // A waiting call that is dropped leaves nothing behind (no run, no lock).
        {
            let req = page_request();
            let dropped = std::pin::pin!(transport.send(&req));
            assert!(first_poll_pending(dropped).await, "the call waits for the other process");
        }
        assert!(fake.records().is_empty(), "a dropped waiting call never ran");
        // An unbounded caller is seen waiting, then runs once after the other process lets go —
        // even while another parallel test holds the shared `EGO_RUN` mutex.
        let req = page_request();
        let mut waiting = std::pin::pin!(transport.send(&req));
        assert!(first_poll_pending(waiting.as_mut()).await, "the call waits for the other process");
        assert!(fake.records().is_empty(), "nothing sent while waiting");
        drop(other);
        let resp = within("turn after the other process", waiting).await.unwrap();
        assert_eq!(resp.status, 201);
        assert_eq!(fake.ops(), ["fetch"], "one run, the request sent once");
        // The finished run let go of the lock too.
        assert!(teamproxy_platform::try_lock_private_file(&transport.run_lock).unwrap().is_some());
    }

    struct KillTreeOnDrop(Option<u32>);

    impl Drop for KillTreeOnDrop {
        fn drop(&mut self) {
            if let Some(pid) = self.0.take() {
                if teamproxy_platform::is_process_alive(pid) {
                    teamproxy_platform::kill_process_tree(pid);
                }
            }
        }
    }

    #[tokio::test]
    async fn cancelling_a_call_kills_grandchild_holding_pipes() {
        let fake = Fake::new("hang_with_grandchild");
        let pid_file = fake.dir.path().join("pid");
        let transport = fake
            .transport
            .clone()
            .with_process_lock(std::sync::Arc::new(tokio::sync::Mutex::new(())));
        let call = tokio::spawn(async move { transport.send(&page_request()).await });
        wait_until("grandchild started", || {
            std::fs::read_to_string(&pid_file).is_ok_and(|s| !s.trim().is_empty())
        })
        .await;
        let gc_pid: u32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        let _cleanup = KillTreeOnDrop(Some(gc_pid));
        assert!(
            teamproxy_platform::is_process_alive(gc_pid),
            "grandchild must be alive before cancellation"
        );
        call.abort();
        let _ = call.await;
        wait_until("dropping/cancelling EGO run kills grandchild process", || {
            !teamproxy_platform::is_process_alive(gc_pid)
        })
        .await;
    }

    #[tokio::test]
    async fn result_line_returns_without_waiting_for_eof_when_grandchild_holds_pipes() {
        let fake = Fake::new("echo_with_lingering_grandchild");
        let pid_file = fake.dir.path().join("pid");
        let exited_marker = fake.dir.path().join("gc-self-exited");
        let mut transport = fake
            .transport
            .clone()
            .with_process_lock(std::sync::Arc::new(tokio::sync::Mutex::new(())));
        transport.extra_env.push((
            "TEAMPROXY_FAKE_EGO_GC_EXITED".to_string(),
            exited_marker.to_string_lossy().into_owned(),
        ));
        let req = page_request();
        let resp = within(
            "result despite lingering grandchild holding pipes",
            transport.send(&req),
        )
        .await;
        let gc_pid: Option<u32> = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|s| s.trim().parse().ok());
        let _cleanup = KillTreeOnDrop(gc_pid);
        let resp = resp.expect("expected immediate Ok result even with lingering grandchild");
        assert_eq!(resp.status, 201);
        let gc_pid = gc_pid.expect("grandchild pid written");
        assert!(
            !exited_marker.exists(),
            "grandchild must not have self-exited; return must happen without waiting for pipe EOF"
        );
        wait_until("lingering grandchild cleaned up", || {
            !teamproxy_platform::is_process_alive(gc_pid)
        })
        .await;
    }

    #[tokio::test]
    async fn spoofed_static_prefix_and_wrong_nonce_lines_are_ignored() {
        let fake = Fake::new("spoofed_prefix");
        let transport = fake
            .transport
            .clone()
            .with_process_lock(std::sync::Arc::new(tokio::sync::Mutex::new(())));
        let resp = within("spoofed prefix test", transport.send(&page_request()))
            .await
            .expect("real nonce-tagged result line should succeed");
        assert_eq!(resp.status, 201, "must ignore spoofed static/wrong-nonce prefix");
        assert_eq!(resp.body, "real");

        // Direct `parse_result` check: reverse scan picks the last valid JSON line matching mark
        // and skips earlier malformed or non-matching lines.
        let mark = "TEAMPROXY_GEMINI_EGO_RESULT:abc123 ";
        let out = format!(
            "TEAMPROXY_GEMINI_EGO_RESULT {{\"kind\":\"ok\",\"status\":999,\"body\":\"static\"}}\n\
             {mark}{{\"kind\":\"ok\",\"status\":200,\"body\":\"earlier\"}}\n\
             {mark}not-valid-json\n\
             {mark}{{\"kind\":\"ok\",\"status\":201,\"body\":\"final\"}}\n"
        );
        match parse_result(out.as_bytes(), mark) {
            Some(EgoResult::Ok { status, body, .. }) => {
                assert_eq!(status, 201);
                assert_eq!(body, "final");
            }
            _ => panic!("expected final valid EgoResult::Ok"),
        }
    }

    #[tokio::test]
    async fn a_switch_turned_off_while_another_process_runs_stops_the_run_before_anything_is_sent() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let _global_contention = EGO_RUN.lock().await;
        let fake = Fake::new("echo");
        let other = hold_machine_turn(&fake);
        let on = Arc::new(AtomicBool::new(true));
        let flag = on.clone();
        let gated = fake
            .transport
            .clone()
            .with_process_lock(Arc::new(tokio::sync::Mutex::new(())))
            .gate(Some(RunGate::new(move || {
                flag.load(Ordering::SeqCst).then_some(()).ok_or_else(|| "꺼짐".to_string())
            })));
        let req = page_request();
        let mut waiting = std::pin::pin!(gated.send(&req));
        // The call is seen waiting with the switch ON; the user turns it OFF, the other ends.
        assert!(first_poll_pending(waiting.as_mut()).await, "the call waits for the other process");
        on.store(false, Ordering::SeqCst);
        drop(other);
        let err = err_of(within("gated after the other process", waiting).await);
        assert_eq!(err, GeminiError::Disabled("꺼짐".into()));
        assert!(fake.records().is_empty(), "no ego-browser run, nothing sent");
    }

    #[tokio::test]
    async fn a_run_lock_that_cannot_be_taken_stops_the_run_and_follows_no_link() {
        let refused = GeminiError::NeedsUser(RUN_LOCK_FAILED.into());
        // (a) The lock folder cannot be made (a file is in its place).
        let mut fake = Fake::new("echo");
        let blocker = fake.dir.path().join("not-a-folder");
        std::fs::write(&blocker, b"x").unwrap();
        fake.transport.run_lock = blocker.join("gemini-ego.lock");
        assert_eq!(err_of(within("lock folder blocked", fake.transport.send(&page_request())).await), refused);
        assert!(fake.records().is_empty(), "no run without the lock");

        // (b) The lock file is a symlink to a user file; (c) the lock folder is a symlink to a
        // user folder. Both refused; the targets keep their mode and contents.
        let user = fake.dir.path().join("user");
        std::fs::create_dir_all(&user).unwrap();
        let user_file = user.join("notes.txt");
        std::fs::write(&user_file, b"user bytes").unwrap();
        let file_before = std::fs::metadata(&user_file).unwrap().permissions();
        let dir_before = std::fs::metadata(&user).unwrap().permissions();
        let locks = fake.dir.path().join("locks");
        std::fs::create_dir_all(&locks).unwrap();
        let file_link = teamproxy_platform::create_multicall_link(&user_file, &locks, "gemini-ego.lock").unwrap();
        let dir_link = teamproxy_platform::create_multicall_link(&user, fake.dir.path(), "linked-locks").unwrap();
        let is_link = |p: &std::path::Path| p.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink());
        for lock in [file_link.clone(), dir_link.join("gemini-ego.lock")] {
            // Windows makes `.cmd` shims instead of symlinks: nothing to refuse there.
            if is_link(&file_link) && is_link(&dir_link) {
                fake.transport.run_lock = lock;
                assert_eq!(err_of(within("symlinked lock", fake.transport.send(&page_request())).await), refused);
            }
        }
        assert!(fake.records().is_empty(), "no run without the lock");
        assert_eq!(std::fs::metadata(&user_file).unwrap().permissions(), file_before);
        assert_eq!(std::fs::metadata(&user).unwrap().permissions(), dir_before);
        assert_eq!(std::fs::read(&user_file).unwrap(), b"user bytes");
        assert_eq!(std::fs::read_dir(&user).unwrap().count(), 1, "no lock file left in the user folder");
    }

    #[test]
    fn unit_tests_never_lock_in_the_real_profile() {
        let path = run_lock_path();
        assert!(path.starts_with(std::env::temp_dir()), "{}", path.display());
    }

    #[tokio::test]
    async fn profiles_close_space_and_with_space_input_fields() {
        let fake = Fake::new("profiles");
        let list = within("list profiles", fake.transport.list_profiles()).await.unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].id, "Profile A");
        assert!(list[0].is_default);
        assert_eq!(fake.ops(), ["listProfiles"]);

        let fake = Fake::new("closeSpace");
        let t = fake
            .transport
            .clone()
            .with_space(format!("{SPACE_NAME} · Profile B"), Some("Profile B".into()), CHAT_PATH);
        within("close space", t.close_space()).await.unwrap();
        let rec = fake.records();
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0]["input"]["op"], "closeSpace");
        assert_eq!(rec[0]["input"]["spaceName"], format!("{SPACE_NAME} · Profile B"));
        assert_eq!(rec[0]["input"]["profileId"], "Profile B");

        let fake = Fake::new("echo");
        let t = fake
            .transport
            .clone()
            .with_space(format!("{SPACE_NAME} · Profile B"), Some("Profile B".into()), CHAT_PATH)
            .probe_page(true);
        let mut chat_req = page_request();
        chat_req.path = CHAT_PATH.to_string();
        let resp = within("echo space", t.send(&chat_req)).await.unwrap();
        let echoed: Value = serde_json::from_str(&resp.body).unwrap();
        assert_eq!(echoed["spaceName"], format!("{SPACE_NAME} · Profile B"));
        assert_eq!(echoed["profileId"], "Profile B");
        assert_eq!(echoed["pagePath"], "/app");
        assert_eq!(echoed["probePage"], true);
    }

    fn sample_upload_request() -> UploadRequest {
        UploadRequest {
            url: UPLOAD_URL.to_string(),
            push_id: "feeds/secret-push-id".to_string(),
            client_pctx: "secret-pctx".to_string(),
            content_type: "multipart/related; boundary=tp_bound_1".to_string(),
            body: "--tp_bound_1\r\nContent-Type: text/plain\r\n\r\nFile name: a.png\r\n--tp_bound_1--\r\n"
                .to_string(),
            timeout: None,
        }
    }

    #[tokio::test]
    async fn only_the_upload_url_passes() {
        let valid = sample_upload_request();
        assert!(check_upload_request(&valid).is_ok());

        // Debug must hide body, push_id and client_pctx.
        let dbg = format!("{valid:?}");
        assert!(dbg.contains(UPLOAD_URL), "{dbg}");
        assert!(!dbg.contains("secret-push-id"), "{dbg}");
        assert!(!dbg.contains("secret-pctx"), "{dbg}");
        assert!(!dbg.contains("File name: a.png"), "{dbg}");

        // Empty client_pctx is allowed.
        let mut no_pctx = valid.clone();
        no_pctx.client_pctx.clear();
        assert!(check_upload_request(&no_pctx).is_ok());

        // Non-matching URLs are always rejected.
        for bad_url in [
            "",
            "/upload/",
            "https://push.clients6.google.com/upload",
            "https://push.clients6.google.com/upload/?x=1",
            "https://push.clients6.google.com/upload/extra",
            "https://evil.example/upload/",
            " https://push.clients6.google.com/upload/ ",
        ] {
            let mut r = valid.clone();
            r.url = bad_url.to_string();
            assert!(check_upload_request(&r).is_err(), "{bad_url}");
        }

        // Bad push_id / client_pctx / content_type.
        let long_push = "p".repeat(MAX_HEADER_VALUE + 1);
        for bad_push in ["", "   ", "feeds/a\r\nb", long_push.as_str()] {
            let mut r = valid.clone();
            r.push_id = bad_push.to_string();
            assert!(check_upload_request(&r).is_err());
        }
        let long_pctx = "c".repeat(MAX_HEADER_VALUE + 1);
        for bad_pctx in ["pctx\nbad", long_pctx.as_str()] {
            let mut r = valid.clone();
            r.client_pctx = bad_pctx.to_string();
            assert!(check_upload_request(&r).is_err());
        }
        let long_ct = format!("multipart/related; boundary={}", "b".repeat(MAX_HEADER_VALUE));
        for bad_ct in [
            "application/json",
            "multipart/related",
            "multipart/related; boundary=",
            "multipart/related; boundary=   ",
            "multipart/related; boundary=a\r\nx-evil: 1",
            long_ct.as_str(),
        ] {
            let mut r = valid.clone();
            r.content_type = bad_ct.to_string();
            assert!(check_upload_request(&r).is_err(), "{bad_ct}");
        }

        // Rejected upload never spawns EGO.
        let fake = Fake::new("echo");
        let mut bad = valid;
        bad.url = "https://evil.example/upload/".to_string();
        let err = err_of(fake.transport.upload_image(&bad).await);
        assert_eq!(err.kind(), "invalid_request");
        assert!(fake.records().is_empty(), "rejected upload must never run ego-browser");
    }

    #[tokio::test]
    async fn upload_image_sends_fixed_script_and_returns_blob() {
        let fake = Fake::new("echo");
        let req = sample_upload_request();
        let resp = within("ego upload echo", fake.transport.upload_image(&req))
            .await
            .unwrap();
        assert_eq!(resp.status, 201);
        let echoed: Value = serde_json::from_str(&resp.body).unwrap();
        assert_eq!(echoed["op"], "upload");
        assert_eq!(echoed["method"], "POST");
        assert_eq!(echoed["path"], UPLOAD_URL);
        assert_eq!(echoed["pagePath"], "/agent");
        assert_eq!(echoed["probePage"], false);
        assert_eq!(echoed["body"], req.body);
        assert_eq!(echoed["timeoutMs"], millis(UPLOAD_TIMEOUT));
        assert_eq!(
            echoed["headers"],
            json!({
                "content-type": req.content_type,
                "push-id": req.push_id,
                "x-tenant-id": "bard-storage",
                "x-client-pctx": req.client_pctx,
                "x-goog-upload-protocol": "multipart",
            })
        );
        let records = fake.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["intact"], true);

        // When client_pctx is empty, x-client-pctx is omitted.
        let mut no_pctx = req.clone();
        no_pctx.client_pctx.clear();
        let resp2 = within("ego upload echo no pctx", fake.transport.upload_image(&no_pctx))
            .await
            .unwrap();
        let echoed2: Value = serde_json::from_str(&resp2.body).unwrap();
        assert!(echoed2["headers"].get("x-client-pctx").is_none());
        assert_eq!(echoed2["headers"]["x-tenant-id"], "bard-storage");

        // Standard web scenario returns a valid contrib_service blob id.
        let web_fake = Fake::new("web");
        let blob_resp = within("ego upload web", web_fake.transport.upload_image(&req))
            .await
            .unwrap();
        assert_eq!(blob_resp.status, 200);
        assert_eq!(
            super::super::protocol::parse_upload_blob_id(&blob_resp.body).as_deref(),
            Some("/contrib_service/ttl_1d/fake_blob_001")
        );
        assert!(blob_resp.usage.is_none());
    }

    fn sample_usage_spec() -> UsageFetchSpec {
        UsageFetchSpec {
            query_signature: None,
            islands_url: Some(format!("{ISLANDS_ASSET_PREFIX}islands-FakeHash1.js")),
            xsrf_path: "/_/BardChatUi/graphql/xsrfToken".to_string(),
            xsrf_token: Some("secret-xsrf-token-xyz".to_string()),
            execute_query_path: "/_/BardChatUi/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery".to_string(),
            vx_path: "/_/BardChatUi/data/batchexecute?rpcids=VxUbXb&source-path=%2Fagent&bl=boq_test_1&f.sid=-123&_reqid=1001&rt=c".to_string(),
            vx_body: "f.req=%5B%5B%5B%22VxUbXb%22%2C%22%5B%5D%22%2Cnull%2C%22generic%22%5D%5D%5D&at=AT%3Asecret-at-token".to_string(),
            timeout: Some(Duration::from_secs(15)),
        }
    }

    #[tokio::test]
    async fn only_valid_usage_specs_pass_and_debug_hides_secrets() {
        let valid = sample_usage_spec();
        assert!(check_usage_spec(&valid).is_ok());

        // Debug must never expose xsrf_token, vx_body (at token), or vx_path query params.
        let dbg = format!("{valid:?}");
        assert!(dbg.contains("UsageFetchSpec"), "{dbg}");
        assert!(dbg.contains(".."), "{dbg}");
        assert!(!dbg.contains("secret-xsrf-token-xyz"), "{dbg}");
        assert!(!dbg.contains("secret-at-token"), "{dbg}");
        assert!(!dbg.contains("f.sid=-123"), "{dbg}");

        // `/u/1/_/BardChatUi`, explicit query_signature, and missing optional fields pass.
        let mut alt = valid.clone();
        alt.query_signature = Some("AbCdEf0123456789+/=_-abcdefghij012345".to_string());
        alt.islands_url = None;
        alt.xsrf_token = None;
        alt.xsrf_path = "/u/1/_/BardChatUi/graphql/xsrfToken".to_string();
        alt.execute_query_path = "/u/1/_/BardChatUi/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery".to_string();
        alt.vx_path = "/u/1/_/BardChatUi/data/batchexecute?bl=b&rpcids=VxUbXb&rt=c".to_string();
        assert!(check_usage_spec(&alt).is_ok());

        // Malicious or malformed islands_url values are rejected.
        let too_long = format!("{ISLANDS_ASSET_PREFIX}islands-{}.js", "a".repeat(120));
        for bad_url in [
            "https://evil.example/bg3/boq-bard-web/islands/assets/islands-abc.js",
            &format!("{ISLANDS_ASSET_PREFIX}usage-abc.js"),
            &format!("{ISLANDS_ASSET_PREFIX}islands-.js"),
            &format!("{ISLANDS_ASSET_PREFIX}islands-abc.css"),
            &format!("{ISLANDS_ASSET_PREFIX}islands-..abc.js"),
            &format!("{ISLANDS_ASSET_PREFIX}sub/islands-abc.js"),
            &format!("{ISLANDS_ASSET_PREFIX}islands-abc.js?x=1"),
            &format!("{ISLANDS_ASSET_PREFIX}islands-abc.js#frag"),
            &format!("{ISLANDS_ASSET_PREFIX}islands-abc\n.js"),
            &too_long,
        ] {
            let mut s = valid.clone();
            s.islands_url = Some(bad_url.to_string());
            assert!(check_usage_spec(&s).is_err(), "islands_url must fail: {bad_url}");
        }

        // Bad xsrf_path / execute_query_path / vx_path.
        for bad_xsrf in [
            "/_/BardChatUi/graphql/xsrfToken?x=1",
            "/_/Other/graphql/xsrfToken",
            "//evil.example/_/BardChatUi/graphql/xsrfToken",
            "/usage",
        ] {
            let mut s = valid.clone();
            s.xsrf_path = bad_xsrf.to_string();
            assert!(check_usage_spec(&s).is_err(), "xsrf_path: {bad_xsrf}");
        }
        for bad_eq in [
            "/_/BardChatUi/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery?x=1",
            "/_/BardChatUi/graphql/schemas/GEMINI_WEB_GRAPHQL/executeSubscription",
            "/_/Other/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery",
            "/usage",
        ] {
            let mut s = valid.clone();
            s.execute_query_path = bad_eq.to_string();
            assert!(check_usage_spec(&s).is_err(), "execute_query_path: {bad_eq}");
        }
        for bad_vx in [
            "/_/BardChatUi/data/batchexecute",
            "/_/BardChatUi/data/batchexecute?rpcids=otAQ7b&rt=c",
            "/_/BardChatUi/data/batchexecute?rpcids=VxUbXb2&rt=c",
            "/_/BardChatUi/data/batchexecute?rpcids=VxUbXb#frag",
            "/_/Other/data/batchexecute?rpcids=VxUbXb",
        ] {
            let mut s = valid.clone();
            s.vx_path = bad_vx.to_string();
            assert!(check_usage_spec(&s).is_err(), "vx_path: {bad_vx}");
        }

        // Bad query_signature / xsrf_token / vx_body.
        for bad_sig in ["short_sig_23_chars_only", &"a".repeat(81), "valid_prefix_with_bad_char$12345"] {
            let mut s = valid.clone();
            s.query_signature = Some(bad_sig.to_string());
            assert!(check_usage_spec(&s).is_err(), "query_signature: {bad_sig}");
        }
        let long_tok = "t".repeat(513);
        for bad_tok in ["", "   ", "tok\r\nbad", long_tok.as_str()] {
            let mut s = valid.clone();
            s.xsrf_token = Some(bad_tok.to_string());
            assert!(check_usage_spec(&s).is_err(), "xsrf_token");
        }
        let mut empty_body = valid.clone();
        empty_body.vx_body = "   ".to_string();
        assert!(check_usage_spec(&empty_body).is_err());

        // Rejected usage specs never spawn ego-browser.
        let fake = Fake::new("web");
        let mut bad = valid;
        bad.islands_url = Some("https://evil.example/islands-x.js".to_string());
        let err1 = fake.transport.read_usage(&bad).await.unwrap_err();
        assert_eq!(err1.kind(), "invalid_request");
        let err2 = err_of(
            fake.transport.send_with_after_usage(&turn_request("{}"), &bad).await.map_err(|f| f.error),
        );
        assert_eq!(err2.kind(), "invalid_request");
        assert!(fake.records().is_empty(), "rejected usage spec must never run ego-browser");
    }

    #[tokio::test]
    async fn read_usage_and_send_with_after_usage_run_in_single_ego_call() {
        let spec = sample_usage_spec();

        // (1) Standalone read_usage in a single EGO call.
        let fake = Fake::new("web");
        let raw = within("ego read_usage web", fake.transport.read_usage(&spec))
            .await
            .unwrap();
        assert_eq!(raw.query_status, Some(200));
        assert_eq!(raw.vx_status, Some(200));
        assert!(raw.query_error.is_none());
        assert!(raw.vx_error.is_none());
        assert!(raw.query_body.as_deref().unwrap_or("").contains("GXU_FIVE_HOURLY"));
        assert!(raw.vx_body.as_deref().unwrap_or("").contains("VxUbXb"));
        let records = fake.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["intact"], true);
        assert_eq!(records[0]["input"]["op"], "readUsage");
        assert_eq!(
            records[0]["input"]["afterUsage"]["executeQueryPath"],
            "/_/BardChatUi/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery"
        );

        // (2) read_usage error scenarios (sig missing / bad format / exhausted).
        let fake_sig = Fake::new("usageSigMissing");
        let sig_res = within("usage sig missing", fake_sig.transport.read_usage(&spec))
            .await
            .unwrap();
        assert_eq!(sig_res.query_error.as_deref(), Some("signature_missing"));
        assert_eq!(sig_res.vx_status, Some(200));

        let fake_bad = Fake::new("usageBadFormat");
        let bad_res = within("usage bad format", fake_bad.transport.read_usage(&spec))
            .await
            .unwrap();
        assert_eq!(bad_res.query_status, Some(200));
        assert_eq!(bad_res.query_body.as_deref(), Some("{\"data\":{}}"));

        let fake_ex = Fake::new("usageExhaustedA");
        let ex_res = within("usage exhausted", fake_ex.transport.read_usage(&spec))
            .await
            .unwrap();
        assert!(ex_res.query_body.as_deref().unwrap_or("").contains("\"percentageUsed\":1.0"));
        assert!(ex_res.vx_body.as_deref().unwrap_or("").contains(",3,"));

        // (3) send_with_after_usage piggybacks usage on the same turn run (1 EGO call total).
        let turn_fake = Fake::new("web");
        let resp = within(
            "ego send_with_after_usage",
            turn_fake.transport.send_with_after_usage(&turn_request("{}"), &spec),
        )
        .await
        .unwrap();
        assert_eq!(resp.status, 200);
        assert!(resp.body.contains("COMPLETED"));
        let u = resp.usage.expect("post-turn usage attached");
        assert_eq!(u.query_status, Some(200));
        assert!(u.query_body.as_deref().unwrap_or("").contains("45600"));
        assert!(u.query_body.as_deref().unwrap_or("").contains("0.05"));
        assert_eq!(u.vx_status, Some(200));
        assert_eq!(turn_fake.records().len(), 1, "zero extra browser runs");
        assert_eq!(turn_fake.ops(), ["fetch"]);

        // (4) Post-turn usage failure never breaks the turn response.
        let fail_fake = Fake::new("turnUsageFail");
        let resp_fail = within(
            "ego send_with_after_usage fail",
            fail_fake.transport.send_with_after_usage(&turn_request("{}"), &spec),
        )
        .await
        .unwrap();
        assert_eq!(resp_fail.status, 200);
        assert!(resp_fail.body.contains("COMPLETED"));
        assert_eq!(
            resp_fail.usage.and_then(|u| u.query_error).as_deref(),
            Some("signature_missing")
        );
        assert_eq!(fail_fake.records().len(), 1);

        // (5) Plain send() returns usage: None.
        let plain_fake = Fake::new("web");
        let plain_resp = within("ego plain send", plain_fake.transport.send(&turn_request("{}")))
            .await
            .unwrap();
        assert_eq!(plain_resp.status, 200);
        assert!(plain_resp.usage.is_none());

        // (6) Multi-profile fake scenarios (locked agent + post-send quota codes).
        let locked_fake = Fake::new("multiUsageLockedAgentA");
        let locked_t = locked_fake.transport.clone().with_space(
            format!("{SPACE_NAME} · Profile A"),
            Some("Profile A".into()),
            AGENT_PATH,
        );
        let locked = within("multi locked agent", locked_t.read_usage(&spec))
            .await
            .unwrap();
        assert!(locked.vx_body.as_deref().unwrap_or("").contains("[8,[],null,[2],"));

        for (scenario, code_fragment) in [
            ("multiPostSendQuota1037", "\"code\":1037"),
            ("multiPostSendQuota1173", "\"code\":1173"),
            ("multiPostSendOverload1088", "\"code\":1088"),
        ] {
            let f = Fake::new(scenario);
            let t = f.transport.clone().with_space(
                format!("{SPACE_NAME} · Profile A"),
                Some("Profile A".into()),
                AGENT_PATH,
            );
            let r = within(scenario, t.send_with_after_usage(&turn_request("{}"), &spec))
                .await
                .unwrap();
            assert!(r.body.contains(code_fragment), "{scenario}: {}", r.body);
            assert!(r.usage.is_some(), "{scenario}: usage attached");
            assert_eq!(f.records().len(), 1, "{scenario}: single EGO run");
        }
    }

    #[test]
    fn send_with_after_usage_adds_kill_slack_above_js_deadline() {
        let fake = Fake::new("web");
        let t = &fake.transport;
        let req_timeout = Duration::from_secs(60);

        let plain = t.send_run_limit(req_timeout, None);
        assert_eq!(plain, t.nav_timeout + req_timeout + t.start_slack);

        let mut spec = sample_usage_spec();
        spec.timeout = Some(Duration::from_secs(15));
        let with_custom = t.send_run_limit(req_timeout, Some(&spec));
        assert_eq!(
            with_custom,
            t.nav_timeout + req_timeout + Duration::from_secs(15) + USAGE_KILL_SLACK + t.start_slack
        );
        assert_eq!(with_custom - plain, Duration::from_secs(20));

        spec.timeout = None;
        let with_default = t.send_run_limit(req_timeout, Some(&spec));
        assert_eq!(
            with_default,
            t.nav_timeout + req_timeout + USAGE_TIMEOUT + USAGE_KILL_SLACK + t.start_slack
        );
        assert_eq!(with_default - plain, USAGE_TIMEOUT + Duration::from_secs(5));
    }

    #[tokio::test]
    async fn task_deadline_blocks_run_before_spawn_and_caps_lock_wait() {
        let fake = Fake::new("echo");
        let mut spec = sample_usage_spec();
        spec.timeout = Some(USAGE_TIMEOUT);
        let req = turn_request("{}");
        let run_limit = fake.transport.send_run_limit(TURN_TIMEOUT, Some(&spec));
        assert_eq!(run_limit, DEFAULT_TURN_SEND_RUN_LIMIT);

        // 1) Remaining time shorter than `send_run_limit` -> TimedOut before spawning EGO.
        let too_short = fake
            .transport
            .clone()
            .with_process_lock(std::sync::Arc::new(tokio::sync::Mutex::new(())))
            .task_deadline(Some(
                std::time::Instant::now() + run_limit.saturating_sub(Duration::from_secs(1)),
            ));
        let err = err_of(
            within("short task deadline rejects before spawn", too_short.send_with_after_usage(&req, &spec))
                .await
                .map_err(|f| f.error),
        );
        assert_eq!(err, GeminiError::TimedOut);
        assert!(fake.records().is_empty(), "EGO must not be spawned when remaining < send_run_limit");

        // 2) Another process holds the machine lock past the slack above `send_run_limit` -> Busy
        //    before spawning EGO.
        let held = fake.hold_machine_turn();
        let locked = fake
            .transport
            .clone()
            .with_process_lock(std::sync::Arc::new(tokio::sync::Mutex::new(())))
            .task_deadline(Some(std::time::Instant::now() + run_limit + NEVER_HAPPENS));
        let err = err_of(
            within("lock wait capped by task deadline slack", locked.send_with_after_usage(&req, &spec))
                .await
                .map_err(|f| f.error),
        );
        assert_eq!(err, GeminiError::Busy);
        assert!(fake.records().is_empty(), "EGO must not be spawned when lock wait exhausts slack");
        drop(held);

        // 3) Sufficient remaining time -> runs normally.
        let plenty = fake
            .transport
            .clone()
            .with_process_lock(std::sync::Arc::new(tokio::sync::Mutex::new(())))
            .task_deadline(Some(std::time::Instant::now() + run_limit + Duration::from_secs(60)));
        let ok = within("sufficient task deadline succeeds", plenty.send_with_after_usage(&req, &spec))
            .await
            .unwrap();
        assert_eq!(ok.status, 201);
        assert_eq!(fake.records().len(), 1);
    }
}
