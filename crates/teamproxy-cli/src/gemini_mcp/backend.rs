//! What the MCP tools talk to: a [`WebBackend`] (the Gemini web, or a fake in tests) and the
//! registration [`Gate`] — checked when a tool is called and again, through [`SendCheck`],
//! right before every browser run a backend starts.

use serde_json::Value;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use teamproxy_core::gemini_mcp::registration::{self, Registration};
use teamproxy_core::gemini_mcp::{
    AccountMode, AccountPublicView, AccountRef, SendLatch, ThreadKind, MAYBE_SENT_NOTE,
};

/// A boxed `Send` future (the backend trait stays object safe without extra crates).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A failed web call: a stable `kind` (`ego_unavailable`, `needs_user`, `action_required`,
/// `model_not_found`, `invalid_request`, `rate_limited`, `quota_exhausted`,
/// `agent_quota_exhausted`, `overloaded`, `timed_out`, `unknown_format`,
/// `upstream`, `unreachable`, `account_changed`, `profile_mismatch`, `account_not_found`,
/// `account_disabled`, `no_usable_account`) and a Korean `message` that carries no secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebFailure {
    pub kind: String,
    pub message: String,
    /// Operating mode of the targeted/sent account when known (e.g. post-send failures).
    pub mode: Option<AccountMode>,
    /// Public account reference of the targeted/sent account when known (boxed to keep `Result` small).
    pub account: Option<Box<AccountRef>>,
    /// The question may already have reached Gemini web: asking again could ask it twice.
    pub maybe_sent: bool,
}

impl WebFailure {
    pub fn new(kind: &str, message: impl Into<String>) -> Self {
        Self {
            kind: kind.to_string(),
            message: message.into(),
            mode: None,
            account: None,
            maybe_sent: false,
        }
    }

    /// A call stopped from outside: `latch` tells whether its question may already have gone out.
    pub fn stopped(kind: &str, message: &str, latch: &SendLatch) -> Self {
        let maybe_sent = latch.stop();
        let note = if maybe_sent { MAYBE_SENT_NOTE } else { "질문은 보내지 않았습니다." };
        Self::new(kind, format!("{message}. {note}")).maybe_sent(maybe_sent)
    }

    pub fn maybe_sent(mut self, maybe_sent: bool) -> Self {
        self.maybe_sent = maybe_sent;
        self
    }

    pub fn with_context(
        mut self,
        mode: Option<AccountMode>,
        account: Option<AccountRef>,
    ) -> Self {
        self.mode = mode;
        self.account = account.map(Box::new);
        self
    }
}

/// Live model list for one account (or legacy single space), carrying operating mode and optional
/// public account reference (never raw emails or hashes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelsReply {
    pub mode: AccountMode,
    pub account: Option<AccountRef>,
    pub models: Vec<Value>,
}

/// One ask request passed from the MCP job layer to [`WebBackend::ask`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskRequest {
    pub account: Option<String>,
    pub model: Option<String>,
    pub prompt: String,
    pub effort: Option<String>,
    pub conversation_key: Option<String>,
    pub images: Vec<String>,
}

/// One finished answer: the operating mode, optional public account reference, the model name the
/// web itself reported (`modelAttributionName`, may differ from the one asked for; `None` when it
/// gave none), thread continuation status + optional reset/failover reason, and the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebReply {
    pub mode: AccountMode,
    pub account: Option<AccountRef>,
    pub answered_by: Option<String>,
    pub thread: ThreadKind,
    pub thread_reason: Option<String>,
    pub text: String,
}

/// The ON/OFF check a backend calls right before every browser run it starts (after any wait for
/// the browser). `Err` = do not start it; the backend fails with kind `disabled` and this message.
/// A run already started finishes: the answer and the read-only usage reads right after it.
pub type SendCheck = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

/// The Gemini web agent as the tools see it. Dropping a returned future cancels the call.
pub trait WebBackend: Send + Sync + 'static {
    /// Whether the web can be reached at all (EGO installed); no network.
    fn availability(&self) -> Result<(), WebFailure>;
    /// Read-only snapshot of the registered Gemini web accounts (`None` = no registry yet, `Err` =
    /// one that cannot be read, with the Korean reason). Never launches EGO or emits raw emails,
    /// hashes, or registry paths.
    fn accounts_status(&self) -> Result<Option<Vec<AccountPublicView>>, String> {
        Ok(None)
    }
    /// The models the signed-in account offers right now (each a JSON object with an `id`).
    fn list_models(
        &self,
        check: SendCheck,
        account: Option<String>,
    ) -> BoxFuture<'_, Result<ModelsReply, WebFailure>>;
    /// Ask once. `effort`, `conversation_key`, and `images` were validated by the tool layer.
    /// The question goes out only after `latch.launch()` returned `true`: a task stopped from
    /// outside tells by it whether the question may have been sent.
    fn ask(
        &self,
        check: SendCheck,
        latch: SendLatch,
        req: AskRequest,
    ) -> BoxFuture<'_, Result<WebReply, WebFailure>>;
}

/// The message a blocked call returns.
pub const GATE_CLOSED: &str =
    "Antigravity MCP 등록이 해제(또는 꺼짐)돼 있어 Gemini 웹에 요청하지 않았습니다";

/// The ON/OFF switch: our Antigravity MCP entry, read fresh before every browser run, so a
/// removed or disabled entry stops even an MCP process that is already running.
#[derive(Debug, Clone)]
pub struct Gate {
    config: PathBuf,
    exe: PathBuf,
}

impl Gate {
    /// `config` = Antigravity's `mcp_config.json`; `exe` = this binary.
    pub fn new(config: PathBuf, exe: PathBuf) -> Self {
        Self { config, exe }
    }

    pub fn config_path(&self) -> &std::path::Path {
        &self.config
    }

    /// The registration as it stands now.
    pub fn registration(&self) -> anyhow::Result<Registration> {
        registration::status(&self.config, &self.exe)
    }

    /// `Ok` only when our entry is there and not disabled.
    pub fn check(&self) -> Result<(), String> {
        match self.registration() {
            Ok(r) if r.is_active() => Ok(()),
            Ok(r) => Err(format!("{GATE_CLOSED} (현재 상태: {})", r.label_ko())),
            Err(e) => Err(format!("{GATE_CLOSED} (등록 상태를 읽지 못함: {e})")),
        }
    }

    /// [`Gate::check`] as the backend's [`SendCheck`].
    pub fn send_check(&self) -> SendCheck {
        let gate = self.clone();
        Arc::new(move || gate.check())
    }
}
