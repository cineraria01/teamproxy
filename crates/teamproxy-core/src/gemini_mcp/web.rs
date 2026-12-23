//! The Gemini web flow over the user's EGO browser: page context, live model list, and one
//! text turn (agent on `/agent` or plain chat on `/app`) across one or more EGO browser profiles.
//!
//! Never retries a turn once sent, never answers a confirmation on the user's behalf, never
//! silently switches an agent account to plain chat and never goes around a Google check: each
//! ends in an explicit [`GeminiError`].

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use super::accounts::{
    self, space_name_for_profile, AccountHealth, AccountMode, AccountModelSummary, AccountRef,
    AccountsRegistry, GeminiWebAccount,
};
use super::ego::{
    EgoTransport, RawUsageResult, RunGate, SendFailure, SendLatch, UploadRequest, UsageFetchSpec, WebMethod, WebRequest,
    WebResponse, SPACE_NAME, UPLOAD_TIMEOUT, USAGE_TIMEOUT,
};
use super::error::GeminiError;
use super::images::{validate_and_read_images, ValidatedImage};
use super::protocol::{
    build_multipart_upload, models_request, parse_models_response, parse_page_context,
    parse_upload_blob_id, turn_body, turn_ext_header, vxubxb_request, Effort, PageContext,
    PageError, ThreadContinuation, TurnSpec, UploadedAttachment, WebModel, AGENT_PATH, CHAT_PATH,
    QUERY_SIGNATURE,
};
use super::relay::{self, RelayThreadState};
use super::stream::{
    classify_error_codes, frame_snapshot, DeltaTracker, FrameParser, StreamErrorClass,
};
use super::usage::{
    format_quota_reached_ko, parse_usage_query_response, parse_vxubxb_response, AccountUsage,
    LimitReach, QuotaScope, UnresolvedLimitSignal, EXECUTE_QUERY_SUFFIX,
};

/// Bound on each control request (page, model list, XSRF token).
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a model-list, scan, or connect check waits for a running job before saying "busy".
const QUICK_BUSY_WAIT: Duration = Duration::from_secs(20);
/// Maximum number of pre-send control requests (page visit, model list, XSRF token) before the
/// turn itself, each bounded by `NAV_TIMEOUT + CONTROL_TIMEOUT + START_SLACK`.
const PRE_SEND_CONTROL_STEPS: u64 = 3;
const TASK_TIMEOUT_SLACK: Duration = Duration::from_secs(60);
/// Bound on one whole task ([`GeminiWeb::ask`]): derived from the pre-send control steps plus
/// the full turn+post-turn-usage run limit (`DEFAULT_TURN_SEND_RUN_LIMIT`) and slack. Callers
/// enforcing `TASK_TIMEOUT` pass the task deadline via [`GeminiWeb::with_task_deadline`] so lock
/// waits or pre-send steps can never leave less than `send_run_limit` when sending a turn.
pub const TASK_TIMEOUT: Duration = Duration::from_secs(
    PRE_SEND_CONTROL_STEPS
        * (super::ego::NAV_TIMEOUT.as_secs()
            + CONTROL_TIMEOUT.as_secs()
            + super::ego::START_SLACK.as_secs())
        + super::ego::DEFAULT_TURN_SEND_RUN_LIMIT.as_secs()
        + TASK_TIMEOUT_SLACK.as_secs(),
);
/// Largest prompt accepted (characters).
pub const MAX_PROMPT_CHARS: usize = 100_000;
/// Added to a failure that came once the question may already have been sent.
pub const MAYBE_SENT_NOTE: &str = "질문은 이미 Gemini 웹에 전송됐을 수 있습니다 — 다시 보내기 전에 Gemini 웹에서 그 대화를 확인하세요.";
const DEFAULT_LOCALE: &str = "en";
const DEFAULT_TIMEZONE: &str = "UTC";

/// Whether a Gemini web turn started a new thread or continued an existing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadKind {
    New,
    Continued,
}

impl ThreadKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Continued => "continued",
        }
    }
}

/// Parameters for one Gemini web turn, including optional conversation continuation and local
/// image attachments.
#[derive(Debug, Clone)]
pub struct TurnRequest<'a> {
    pub account: Option<&'a str>,
    pub model: Option<&'a str>,
    pub prompt: &'a str,
    pub effort: Effort,
    pub conversation_key: Option<&'a str>,
    pub images: &'a [PathBuf],
}

/// A whole answer from Gemini web (agent or plain chat).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnAnswer {
    pub mode: AccountMode,
    pub account: Option<AccountRef>,
    /// The model that was asked for (`None` = the web's default). Not a claim about who
    /// answered — see `answered_by`.
    pub model: Option<WebModel>,
    /// The model name the web itself reported for the answer (`modelAttributionName`), when it
    /// gave one. May differ from the requested model (the web can switch on its own); reported
    /// as is, never filled in from the request.
    pub answered_by: Option<String>,
    pub text: String,
    pub thread: ThreadKind,
    pub thread_reason: Option<String>,
}

/// Live model list returned for one account (or the legacy default space).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelsResult {
    pub mode: AccountMode,
    pub account: Option<AccountRef>,
    pub models: Vec<WebModel>,
}

/// Failure of a turn request, carrying the resolved operating mode and public account reference
/// when an account or legacy mode had already been chosen before the error occurred.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnError {
    pub error: GeminiError,
    pub mode: Option<AccountMode>,
    pub account: Option<AccountRef>,
    /// The question may already have reached Gemini web (it was on its way when this failed), so
    /// asking again could ask it twice. `false` = it was not sent, or the web refused it.
    pub maybe_sent: bool,
}

impl TurnError {
    fn plain(error: GeminiError) -> Box<Self> {
        Box::new(Self {
            error,
            mode: None,
            account: None,
            maybe_sent: false,
        })
    }

    fn with_context(
        error: GeminiError,
        mode: AccountMode,
        account: Option<AccountRef>,
    ) -> Box<Self> {
        Box::new(Self {
            error,
            mode: Some(mode),
            account,
            maybe_sent: false,
        })
    }

    fn maybe_sent(mut self: Box<Self>, maybe_sent: bool) -> Box<Self> {
        self.maybe_sent = maybe_sent;
        self
    }

    /// The error in Korean, saying so when the question may already have been sent.
    pub fn message(&self) -> String {
        // A web confirmation already says that the question is there and was not sent again.
        if self.maybe_sent && self.error != GeminiError::ActionRequired {
            format!("{} {MAYBE_SENT_NOTE}", self.error)
        } else {
            self.error.to_string()
        }
    }
}

/// Outcome of scanning EGO browser profiles into the multi-account registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanResult {
    pub registry: AccountsRegistry,
    pub total: usize,
    pub ready: usize,
    pub needs_login: usize,
    pub failed: usize,
}

/// Per-account outcome of refreshing Gemini web usage.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub struct AccountUsageOutcome {
    pub account: AccountRef,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<AccountUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Outcome of refreshing Gemini web usage across one or all registered accounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageRefreshResult {
    pub registry: AccountsRegistry,
    pub total: usize,
    pub updated: usize,
    pub failed: usize,
    pub results: Vec<AccountUsageOutcome>,
}

/// The Gemini web client over the user's EGO browser.
#[derive(Debug, Clone)]
pub struct GeminiWeb {
    transport: EgoTransport,
    accounts_path: Option<PathBuf>,
    relay_state_dir: Option<PathBuf>,
}

/// Thread-continuation context passed into [`GeminiWeb::send_turn_with_continuation`].
struct TurnThreadCtx<'a> {
    continuation: Option<ThreadContinuation>,
    expected_thread: Option<RelayThreadState>,
    initial_reason: Option<String>,
    safe_conversation_key: Option<&'a str>,
}

/// The page context and operating mode of one operation.
struct Visit {
    page: PageContext,
    mode: AccountMode,
}

/// What one turn asked for, as the per-mode quota check sees it.
#[derive(Clone, Copy)]
struct AskedMode<'a> {
    mode: AccountMode,
    /// The asked model's category as the registry knows it (not the live model list): the one the
    /// next pre-send check goes by.
    category: Option<&'a str>,
    effort: Effort,
}

/// Everything verified before `executeSubscription` is sent.
struct PreparedTurn {
    transport: EgoTransport,
    visit: Visit,
    chosen: Option<WebModel>,
    account: Option<AccountRef>,
    prev_usage: Option<AccountUsage>,
    /// See [`AskedMode::category`].
    registry_category: Option<String>,
    xsrf_token: String,
    attachments: Vec<UploadedAttachment>,
}

fn judge_status(status: u16) -> GeminiError {
    match status {
        401 => GeminiError::SessionExpired,
        403 => GeminiError::Blocked,
        429 => GeminiError::RateLimited,
        s => GeminiError::Upstream {
            status: Some(s),
            codes: Vec::new(),
        },
    }
}

fn ok_body(resp: WebResponse) -> Result<String, GeminiError> {
    if resp.status == 200 {
        Ok(resp.body)
    } else {
        Err(judge_status(resp.status))
    }
}

/// `model` on the live list: an exact id, else one unambiguous title (no substitution).
pub fn resolve_model<'a>(models: &'a [WebModel], requested: &str) -> Result<&'a WebModel, GeminiError> {
    let req = requested.trim();
    if let Some(m) = models.iter().find(|m| m.id == req) {
        return Ok(m);
    }
    let by_title: Vec<&WebModel> = models
        .iter()
        .filter(|m| !m.title.is_empty() && m.title.eq_ignore_ascii_case(req))
        .collect();
    if by_title.len() == 1 {
        return Ok(by_title[0]);
    }
    Err(GeminiError::ModelNotFound {
        requested: req.to_string(),
        available: models
            .iter()
            .map(|m| if m.title.is_empty() { m.id.clone() } else { format!("{} ({})", m.id, m.title) })
            .collect(),
    })
}

fn is_english_locale(locale: &str) -> bool {
    let lower = locale.trim().to_ascii_lowercase();
    lower == "en" || lower.starts_with("en-") || lower.starts_with("en_")
}

/// Pair a locale-specific model list with English titles fetched via the same model-list RPC
/// using `hl=en`.
pub fn merge_english_titles(
    models: &[WebModel],
    english_models: &[WebModel],
) -> Vec<AccountModelSummary> {
    let en_by_id: HashMap<&str, &str> = english_models
        .iter()
        .filter_map(|m| {
            let id = m.id.trim();
            let title = m.title.trim();
            (!id.is_empty() && !title.is_empty()).then_some((id, title))
        })
        .collect();
    models
        .iter()
        .map(|m| {
            let en = en_by_id.get(m.id.trim()).map(|s| (*s).to_string());
            AccountModelSummary::from_web_model(m, en)
        })
        .collect()
}
/// IANA time zone from `TZ` when it looks like one, else UTC (sent as the web client does).
fn timezone() -> String {
    std::env::var("TZ")
        .ok()
        .map(|t| t.trim().trim_start_matches(':').to_string())
        .filter(|t| !t.is_empty() && t.len() <= 64 && t.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+')))
        .unwrap_or_else(|| DEFAULT_TIMEZONE.to_string())
}

fn account_label(acc: &GeminiWebAccount) -> String {
    if acc.profile_name.trim().is_empty() {
        format!("#{} {}", acc.priority, acc.profile_id)
    } else {
        format!("#{} {}", acc.priority, acc.profile_name)
    }
}

fn account_not_found_err(selector: &str) -> GeminiError {
    let sel: String = selector.trim().chars().take(80).collect();
    GeminiError::AccountNotFound(format!("등록된 Gemini 웹 계정을 찾지 못했습니다: \"{sel}\"."))
}

fn no_registry_for_account_err() -> GeminiError {
    GeminiError::AccountNotFound(
        "등록된 Gemini 웹 계정이 없습니다. 먼저 「EGO에서 계정 찾기」로 계정을 등록하세요."
            .to_string(),
    )
}

fn account_disabled_err(acc: &GeminiWebAccount) -> GeminiError {
    GeminiError::AccountDisabled(format!(
        "꺼져 있는 Gemini 웹 계정입니다({}). 계정을 켠 뒤 다시 시도하세요.",
        account_label(acc)
    ))
}

/// Whether `profile_id` is still registered and on in the registry at `path`, read right now.
fn check_account_still_on(path: &std::path::Path, profile_id: &str) -> Result<(), GeminiError> {
    let registry =
        AccountsRegistry::read(path).map_err(|e| GeminiError::NeedsUser(e.to_string()))?;
    match registry
        .as_ref()
        .and_then(|r| r.accounts.iter().find(|a| a.profile_id == profile_id))
    {
        Some(acc) if acc.enabled => Ok(()),
        Some(acc) => Err(account_disabled_err(acc)),
        None => Err(account_not_found_err(profile_id)),
    }
}

/// The web answered by refusing the question (limit, overload, sign-in, extra check): unlike a
/// cut-off or a server error, it was not taken up.
fn is_refusal(err: &GeminiError) -> bool {
    matches!(
        err,
        GeminiError::RateLimited
            | GeminiError::QuotaExhausted { .. }
            | GeminiError::Overloaded { .. }
            | GeminiError::SessionExpired
            | GeminiError::Blocked
    )
}

fn no_enabled_account_err() -> GeminiError {
    GeminiError::NoUsableAccount(
        "켜져 있는 Gemini 웹 계정이 없습니다. 계정을 켠 뒤 다시 시도하세요.".to_string(),
    )
}

/// Errors that happen strictly before `executeSubscription` is sent and justify trying the next
/// enabled account in auto-selection mode. `Disabled`, `Busy`, and `EgoUnavailable` always stop
/// immediately.
fn is_pre_send_failover_error(err: &GeminiError, include_model_not_found: bool) -> bool {
    match err {
        GeminiError::RateLimited
        | GeminiError::QuotaExhausted { .. }
        | GeminiError::Overloaded { .. }
        | GeminiError::SessionExpired
        | GeminiError::AccountChanged
        | GeminiError::ProfileMismatch
        | GeminiError::NeedsUser(_)
        | GeminiError::AgentUnavailable
        | GeminiError::AccountDisabled(_)
        | GeminiError::AccountNotFound(_)
        | GeminiError::Blocked => true,
        GeminiError::ModelNotFound { .. } => include_model_not_found,
        _ => false,
    }
}

const UNVERIFIED_ACCOUNT_EMAIL: &str =
    "이 계정은 아직 로그인 이메일 확인이 끝나지 않아 전송하지 않았습니다. 「EGO에서 계정 찾기」로 다시 확인하세요.";

fn unverified_account_err() -> GeminiError {
    GeminiError::NeedsUser(UNVERIFIED_ACCOUNT_EMAIL.to_string())
}

fn is_login_needs_user(msg: &str) -> bool {
    msg.contains("로그인이 필요")
}

fn is_scan_abort_error(err: &GeminiError) -> bool {
    matches!(
        err,
        GeminiError::Disabled(_) | GeminiError::EgoUnavailable | GeminiError::Busy
    )
}

fn short_failure_reason(err: &GeminiError) -> String {
    match err {
        GeminiError::SessionExpired => "로그인 필요".to_string(),
        GeminiError::RateLimited => "요청 한도(429)".to_string(),
        GeminiError::QuotaExhausted {
            scope,
            reset_at_ms,
            ..
        } => format_quota_reached_ko(*scope, *reset_at_ms, crate::config::now_ms()),
        GeminiError::Overloaded { .. } => "일시 과부하".to_string(),
        GeminiError::AccountChanged => "로그인 계정 바뀜".to_string(),
        GeminiError::ProfileMismatch => "프로필 불일치".to_string(),
        GeminiError::AgentUnavailable => "웹 에이전트 사용 불가".to_string(),
        GeminiError::Blocked => "차단됨".to_string(),
        GeminiError::AccountDisabled(_) => "계정이 꺼짐".to_string(),
        GeminiError::AccountNotFound(_) => "계정이 등록 목록에 없음".to_string(),
        GeminiError::ModelNotFound { .. } => "요청 모델 없음".to_string(),
        GeminiError::NeedsUser(m) if m == UNVERIFIED_ACCOUNT_EMAIL => "이메일 미확인".to_string(),
        GeminiError::NeedsUser(m) if is_login_needs_user(m) => "로그인 필요".to_string(),
        GeminiError::NeedsUser(_) => "사용자 확인 필요".to_string(),
        GeminiError::TimedOut => "응답 시간 초과".to_string(),
        GeminiError::Unreachable => "네트워크 연결 실패".to_string(),
        _ => err.kind().to_string(),
    }
}

fn pre_send_health(err: &GeminiError) -> Option<(AccountHealth, String)> {
    match err {
        GeminiError::SessionExpired => Some((AccountHealth::NeedsLogin, "로그인 필요".to_string())),
        GeminiError::NeedsUser(m) if m == UNVERIFIED_ACCOUNT_EMAIL => None,
        GeminiError::NeedsUser(m) if is_login_needs_user(m) => {
            Some((AccountHealth::NeedsLogin, "로그인 필요".to_string()))
        }
        GeminiError::NeedsUser(_) => Some((AccountHealth::Error, "사용자 확인 필요".to_string())),
        GeminiError::Blocked => Some((AccountHealth::Blocked, "차단됨".to_string())),
        GeminiError::RateLimited => Some((AccountHealth::RateLimited, "요청 한도(429)".to_string())),
        GeminiError::QuotaExhausted {
            scope,
            reset_at_ms,
            ..
        } => Some((
            AccountHealth::RateLimited,
            format_quota_reached_ko(*scope, *reset_at_ms, crate::config::now_ms()),
        )),
        GeminiError::AccountChanged => {
            Some((AccountHealth::AccountChanged, "로그인 계정 바뀜".to_string()))
        }
        GeminiError::ProfileMismatch => Some((AccountHealth::Error, "프로필 불일치".to_string())),
        GeminiError::AgentUnavailable => {
            Some((AccountHealth::Error, "웹 에이전트 사용 불가".to_string()))
        }
        // Not having a requested model or transient overload is not a broken account.
        _ => None,
    }
}

fn classify_scan_error(err: &GeminiError) -> (AccountHealth, String) {
    match err {
        GeminiError::SessionExpired => (AccountHealth::NeedsLogin, "로그인 필요".to_string()),
        GeminiError::NeedsUser(msg) if is_login_needs_user(msg) => {
            (AccountHealth::NeedsLogin, "로그인 필요".to_string())
        }
        GeminiError::NeedsUser(_) => (AccountHealth::Error, "사용자 확인 필요".to_string()),
        GeminiError::Blocked => (AccountHealth::Blocked, "차단됨".to_string()),
        GeminiError::RateLimited => (AccountHealth::RateLimited, "요청 한도(429)".to_string()),
        GeminiError::QuotaExhausted {
            scope,
            reset_at_ms,
            ..
        } => (
            AccountHealth::RateLimited,
            format_quota_reached_ko(*scope, *reset_at_ms, crate::config::now_ms()),
        ),
        GeminiError::Overloaded { .. } => (AccountHealth::Error, "일시 과부하".to_string()),
        GeminiError::AccountChanged => {
            (AccountHealth::AccountChanged, "로그인 계정 바뀜".to_string())
        }
        GeminiError::ProfileMismatch => (AccountHealth::Error, "프로필 불일치".to_string()),
        GeminiError::AgentUnavailable => {
            (AccountHealth::Error, "웹 에이전트 사용 불가".to_string())
        }
        GeminiError::TimedOut => (AccountHealth::Error, "응답 시간 초과".to_string()),
        GeminiError::Busy => (AccountHealth::Error, "EGO 브라우저 사용 중".to_string()),
        GeminiError::Unreachable => (AccountHealth::Error, "네트워크 연결 실패".to_string()),
        GeminiError::UnknownFormat(what) => (AccountHealth::Error, format!("응답 형식 오류({what})")),
        GeminiError::Upstream { status: Some(s), .. } => {
            (AccountHealth::Error, format!("웹 오류(HTTP {s})"))
        }
        _ => (AccountHealth::Error, "확인 실패".to_string()),
    }
}

fn map_usage_script_reason(code: &str) -> &'static str {
    match code {
        "signature_missing" => "시그니처를 찾지 못함",
        "islands_url_missing" => "웹 번들 주소를 찾지 못함",
        "bundle_fetch_failed" => "웹 번들을 읽지 못함",
        "xsrf_failed" => "XSRF 토큰을 읽지 못함",
        "timeout" => "응답 시간 초과",
        "rejected" => "허용되지 않은 요청",
        _ => "웹 조회 실패",
    }
}

fn strip_usage_err_wrapper(msg: &str) -> &str {
    msg.strip_prefix("사용량을 읽지 못함(")
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(msg)
}

/// Result of interpreting raw in-page usage responses (`UsagePageQuery` + `VxUbXb`).
struct InterpretedUsage {
    usage: AccountUsage,
    query_ok: bool,
    mode_quota_ok: bool,
}

/// Convert raw in-page usage responses (`UsagePageQuery` + `VxUbXb`) into an [`InterpretedUsage`],
/// explicitly surfacing failures from either source without silently ignoring `VxUbXb` errors.
fn interpret_raw_usage(raw: &RawUsageResult, now_ms: i64) -> InterpretedUsage {
    let query_res = if let Some(err_code) = raw.query_error.as_deref().filter(|s| !s.is_empty()) {
        Err(map_usage_script_reason(err_code).to_string())
    } else if raw.query_status == Some(200) {
        if let Some(body) = raw.query_body.as_deref() {
            parse_usage_query_response(body)
                .map_err(|msg| strip_usage_err_wrapper(&msg).to_string())
        } else {
            Err("응답 본문 없음".to_string())
        }
    } else if let Some(status) = raw.query_status {
        Err(format!("HTTP {status}"))
    } else {
        Err("응답 없음".to_string())
    };

    let vx_res = if let Some(err_code) = raw.vx_error.as_deref().filter(|s| !s.is_empty()) {
        Err(format!("모드 한도 {}", map_usage_script_reason(err_code)))
    } else if raw.vx_status == Some(200) {
        if let Some(body) = raw.vx_body.as_deref() {
            parse_vxubxb_response(body)
        } else {
            Err("모드 한도 응답 본문 없음".to_string())
        }
    } else if let Some(status) = raw.vx_status {
        Err(format!("모드 한도 HTTP {status}"))
    } else {
        Err("모드 한도 응답 없음".to_string())
    };

    let mut usage = AccountUsage::default();
    let (query_ok, query_err) = match query_res {
        Ok(parsed) => {
            usage.apply_query_ok(parsed, now_ms);
            (true, None)
        }
        Err(reason) => (false, Some(reason)),
    };
    let (mode_quota_ok, vx_err) = match vx_res {
        Ok(parsed_vx) => {
            usage.apply_mode_quota(parsed_vx);
            (true, None)
        }
        Err(reason) => (false, Some(reason)),
    };
    if query_ok && mode_quota_ok {
        usage.clear_quota_hit_if_healthy(true);
    }
    usage.last_error = match (query_err, vx_err) {
        (None, None) => None,
        (Some(q), None) => Some(format!("사용량을 읽지 못함({q})")),
        (None, Some(v)) => Some(format!("사용량을 읽지 못함({v})")),
        (Some(q), Some(v)) => Some(format!("사용량을 읽지 못함({q}; {v})")),
    };
    InterpretedUsage {
        usage,
        query_ok,
        mode_quota_ok,
    }
}

fn account_requested_mode_category<'a>(
    acc: &'a GeminiWebAccount,
    requested_model: Option<&str>,
) -> Option<&'a str> {
    let req = requested_model?.trim();
    if req.is_empty() {
        return None;
    }
    if let Some(m) = acc.models.iter().find(|m| m.id == req) {
        return m.mode_category.as_deref();
    }
    let matches: Vec<&AccountModelSummary> = acc
        .models
        .iter()
        .filter(|m| {
            (!m.title.is_empty() && m.title.eq_ignore_ascii_case(req))
                || m.english_title
                    .as_deref()
                    .is_some_and(|e| e.eq_ignore_ascii_case(req))
        })
        .collect();
    if matches.len() == 1 {
        return matches[0].mode_category.as_deref();
    }
    None
}

/// After a limit error that records no block of the whole account: when the next pre-send check
/// holds this very request back by the measured usage alone, returns until when; otherwise marks
/// the account so that auto-selection tries it after the healthy ones. A cause that concerns the
/// whole account beyond the held mode is marked too.
fn hold_back_limited(
    usage: &mut AccountUsage,
    reach: Option<LimitReach>,
    asked: AskedMode<'_>,
    query_ok: bool,
    mode_quota_ok: bool,
    now_ms: i64,
) -> Option<i64> {
    let held = usage.active_pre_send_limit(asked.mode, asked.category, asked.effort, now_ms);
    let signal = match (&held, reach) {
        (Some(_), Some(LimitReach::Account(_))) => None,
        (Some(_), _) => UnresolvedLimitSignal::account_wide_from_same_run(usage, query_ok),
        (None, reach) => Some(
            match (
                UnresolvedLimitSignal::from_same_run(usage, query_ok, mode_quota_ok, asked.mode),
                reach,
            ) {
                // The limit is a lock on the other host.
                (UnresolvedLimitSignal::Unknown, Some(LimitReach::Mode(category))) => {
                    UnresolvedLimitSignal::Mode(category)
                }
                (signal, _) => signal,
            },
        ),
    };
    if let Some(signal) = signal {
        usage.mark_unresolved_limit(signal, now_ms);
    }
    held.and_then(|(_, until)| until)
}

fn check_account_pre_send_quota(
    acc: &GeminiWebAccount,
    requested_model: Option<&str>,
    effort: Effort,
    now_ms: i64,
) -> Result<(), GeminiError> {
    let Some(usage) = acc.usage.as_ref() else {
        return Ok(());
    };
    let mode_cat = account_requested_mode_category(acc, requested_model);
    if let Some((scope, reset_at_ms)) = usage.active_pre_send_limit(acc.mode, mode_cat, effort, now_ms) {
        return Err(GeminiError::QuotaExhausted {
            scope,
            reset_at_ms,
            codes: Vec::new(),
        });
    }
    Ok(())
}

fn summarize_pre_send_failures(mut failures: Vec<(String, GeminiError)>) -> GeminiError {
    if failures.is_empty() {
        return no_enabled_account_err();
    }
    if failures.len() == 1 {
        return failures.pop().unwrap().1;
    }
    if failures
        .iter()
        .all(|(_, e)| matches!(e, GeminiError::ModelNotFound { .. }))
    {
        let mut requested = String::new();
        let mut seen = HashSet::new();
        let mut available = Vec::new();
        for (_, err) in failures {
            if let GeminiError::ModelNotFound {
                requested: req,
                available: list,
            } = err
            {
                if requested.is_empty() {
                    requested = req;
                }
                for item in list {
                    if seen.insert(item.clone()) {
                        available.push(item);
                    }
                }
            }
        }
        return GeminiError::ModelNotFound {
            requested,
            available,
        };
    }
    if failures
        .iter()
        .all(|(_, e)| matches!(e, GeminiError::QuotaExhausted { .. }))
    {
        let mut all_agent = true;
        let mut earliest_reset: Option<i64> = None;
        let mut seen_codes = HashSet::new();
        let mut codes = Vec::new();
        for (_, err) in failures {
            if let GeminiError::QuotaExhausted {
                scope,
                reset_at_ms,
                codes: err_codes,
            } = err
            {
                if scope != QuotaScope::Agent {
                    all_agent = false;
                }
                if let Some(ts) = reset_at_ms {
                    earliest_reset = Some(match earliest_reset {
                        Some(cur) => cur.min(ts),
                        None => ts,
                    });
                }
                for code in err_codes {
                    if seen_codes.insert(code) {
                        codes.push(code);
                    }
                }
            }
        }
        return GeminiError::QuotaExhausted {
            scope: if all_agent {
                QuotaScope::Agent
            } else {
                QuotaScope::Query
            },
            reset_at_ms: earliest_reset,
            codes,
        };
    }
    let parts: Vec<String> = failures
        .iter()
        .map(|(label, err)| format!("{label}: {}", short_failure_reason(err)))
        .collect();
    GeminiError::NoUsableAccount(format!(
        "쓸 수 있는 Gemini 웹 계정이 없습니다 ({}).",
        parts.join("; ")
    ))
}

fn continuation_from_saved(saved: &RelayThreadState) -> Option<ThreadContinuation> {
    let cont = ThreadContinuation {
        conversation_id: saved.conversation_id.trim().to_string(),
        parent_request_id: saved.parent_request_id.trim().to_string(),
        parent_response_id: saved.parent_response_id.trim().to_string(),
    };
    cont.is_valid().then_some(cont)
}

/// Continue the saved thread on its pinned account unless that profile now signs in as a
/// different email (then a new thread with the reason).
fn pinned_thread_continuation(
    saved: &RelayThreadState,
    pinned: &GeminiWebAccount,
) -> (Option<ThreadContinuation>, Option<String>) {
    if emails_conflict(saved.account_email_sha256.as_deref(), &pinned.email_sha256) {
        (
            None,
            Some(
                "앞 대화를 이어 가지 못했습니다(로그인 계정이 바뀜) — 새 대화로 시작했습니다"
                    .to_string(),
            ),
        )
    } else {
        (continuation_from_saved(saved), None)
    }
}

/// Whether some other enabled account in `order` is healthy right now: no unresolved post-send
/// limit and no measured pre-send block.
fn has_healthy_alternative(
    order: &[&GeminiWebAccount],
    pinned: &GeminiWebAccount,
    requested_model: Option<&str>,
    effort: Effort,
    now_ms: i64,
) -> bool {
    order.iter().any(|a| {
        a.profile_id != pinned.profile_id
            && !a.has_unresolved_limit_at(now_ms)
            && check_account_pre_send_quota(a, requested_model, effort, now_ms).is_ok()
    })
}

fn emails_conflict(saved_sha: Option<&str>, current_sha: &str) -> bool {
    let saved = saved_sha.map(str::trim).filter(|s| !s.is_empty());
    let current = (!current_sha.trim().is_empty()).then_some(current_sha.trim());
    matches!((saved, current), (Some(a), Some(b)) if a != b)
}

fn thread_matches_explicit_account(saved: &RelayThreadState, acc: &GeminiWebAccount) -> bool {
    let profile_match = saved
        .account_profile_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        == Some(acc.profile_id.as_str());
    profile_match && !emails_conflict(saved.account_email_sha256.as_deref(), &acc.email_sha256)
}

fn find_pinned_account<'a>(
    registry: &'a AccountsRegistry,
    saved: &RelayThreadState,
) -> Option<&'a GeminiWebAccount> {
    if let Some(pid) = saved
        .account_profile_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return registry.accounts.iter().find(|a| a.profile_id == pid);
    }
    if let Some(sha) = saved
        .account_email_sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return registry
            .accounts
            .iter()
            .find(|a| !a.email_sha256.trim().is_empty() && a.email_sha256.trim() == sha);
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThreadResetKind {
    /// Confirmed missing/deleted (`HTTP 404`, gRPC `5` NOT_FOUND, Bard `10` OPEN_CONVERSATION_NOT_FOUND).
    DefiniteMissing,
    /// Measured Gemini Web response on `/agent` and `/app` when continuing a deleted/expired
    /// conversation (`code 13` with empty `conversationId` and zero text). Because `code 13` is
    /// also a generic internal error, we do not wipe the saved thread before the single fresh
    /// retry succeeds.
    InternalEmptyCid,
}

fn classify_thread_not_found_failure(failure: &DecodeFailure) -> Option<ThreadResetKind> {
    if !matches!(failure.error, GeminiError::Upstream { .. }) || failure.had_text {
        return None;
    }
    if failure.error_codes.contains(&5) || failure.error_codes.contains(&10) {
        return Some(ThreadResetKind::DefiniteMissing);
    }
    if failure.error_codes.contains(&13) && !failure.had_conversation_id {
        return Some(ThreadResetKind::InternalEmptyCid);
    }
    None
}

impl GeminiWeb {
    /// The Gemini web over the installed `ego-browser` (found without any network or browser
    /// action; [`GeminiError::EgoUnavailable`] when missing), bound to the process accounts
    /// registry path ([`accounts::accounts_path`]) and default relay state directory.
    pub fn discover() -> Result<Self, GeminiError> {
        EgoTransport::discover().map(|transport| Self {
            transport,
            accounts_path: Some(accounts::accounts_path()),
            relay_state_dir: Some(relay::default_relay_state_dir()),
        })
    }

    /// A client over an explicit transport, isolated from the user's real accounts registry and
    /// relay state (`accounts_path: None`, `relay_state_dir: None`).
    pub fn with_transport(transport: EgoTransport) -> Self {
        Self {
            transport,
            accounts_path: None,
            relay_state_dir: None,
        }
    }

    /// Use an explicit multi-account registry path.
    pub fn with_accounts_path(mut self, path: PathBuf) -> Self {
        self.accounts_path = Some(path);
        self
    }

    /// Use the per-conversation relay state folder derived from `config_dir`.
    pub fn with_relay_config_dir(mut self, config_dir: PathBuf) -> Self {
        self.relay_state_dir = Some(relay::relay_state_dir(&config_dir));
        self
    }

    /// Use an explicit per-conversation relay state folder.
    pub fn with_relay_state_dir(mut self, state_dir: PathBuf) -> Self {
        self.relay_state_dir = Some(state_dir);
        self
    }

    /// Ask `gate` (the ON/OFF switch) right before every browser run of every call — after any
    /// wait for another run — so turning the switch off stops even a call already under way
    /// before its next browser run ([`GeminiError::Disabled`]). A run already started finishes:
    /// the turn's answer and the read-only usage reads right after it in that same run.
    pub fn with_gate(mut self, gate: RunGate) -> Self {
        self.transport = self.transport.gate(Some(gate));
        self
    }

    /// Tell `latch` right before the browser run that carries a question; once it was stopped,
    /// that run is not started ([`SendLatch`]).
    pub fn with_send_latch(mut self, latch: SendLatch) -> Self {
        self.transport = self.transport.send_latch(latch);
        self
    }

    /// Bound the whole task by `deadline`: before launching any EGO run (and specifically right
    /// before sending a turn), refuse with [`GeminiError::TimedOut`]/[`GeminiError::Busy`] if
    /// fewer than the run's full `send_run_limit` remain, so an outer [`TASK_TIMEOUT`] never cuts
    /// an in-flight turn mid-stream.
    pub fn with_task_deadline(mut self, deadline: std::time::Instant) -> Self {
        self.transport = self.transport.task_deadline(Some(deadline));
        self
    }

    fn load_registry(&self) -> Result<Option<AccountsRegistry>, GeminiError> {
        let Some(path) = &self.accounts_path else {
            return Ok(None);
        };
        AccountsRegistry::read(path).map_err(|e| GeminiError::NeedsUser(e.to_string()))
    }

    fn maybe_record_pre_send_health(&self, acc: &GeminiWebAccount, err: &GeminiError) {
        let Some(path) = &self.accounts_path else {
            return;
        };
        if let Some((status, reason)) = pre_send_health(err) {
            AccountsRegistry::record_health_at(path, &acc.profile_id, status, reason);
        }
    }

    fn transport_for_account(&self, acc: &GeminiWebAccount, busy_wait: Option<Duration>) -> EgoTransport {
        let mut t = self
            .transport
            .clone()
            .with_space(acc.space_name(), Some(acc.profile_id.clone()), acc.mode.page_path())
            .probe_page(false);
        if let Some(wait) = busy_wait {
            t = t.busy_wait_at_most(wait);
        }
        t
    }

    async fn visit_mode(
        &self,
        t: &EgoTransport,
        mode: AccountMode,
        expected_email_sha256: Option<&str>,
    ) -> Result<Visit, GeminiError> {
        let expected = match expected_email_sha256 {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(unverified_account_err());
                }
                Some(trimmed)
            }
            None => None,
        };
        let resp = t
            .send(&WebRequest {
                method: WebMethod::Get,
                path: mode.page_path().to_string(),
                headers: vec![("accept", "text/html".to_string())],
                body: None,
                timeout: Some(CONTROL_TIMEOUT),
            })
            .await?;
        let html = ok_body(resp)?;
        let page = parse_page_context(&html).map_err(|e| match e {
            PageError::NotSignedIn => GeminiError::SessionExpired,
            PageError::UnknownFormat(what) => GeminiError::UnknownFormat(what),
        })?;
        if mode == AccountMode::Agent && page.agent_disabled {
            return Err(GeminiError::AgentUnavailable);
        }
        if let Some(expected) = expected {
            if page.email_sha256 != expected {
                return Err(GeminiError::AccountChanged);
            }
        }
        Ok(Visit { page, mode })
    }

    fn locale(page: &PageContext) -> &str {
        Some(page.locale.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_LOCALE)
    }

    async fn fetch_models_with_locale(
        &self,
        t: &EgoTransport,
        visit: &Visit,
        locale: &str,
        reqid_offset: u32,
    ) -> Result<Vec<WebModel>, GeminiError> {
        let base = (crate::config::now_ms().rem_euclid(800_000)) as u32;
        let reqid = 100_000 + base + reqid_offset;
        let (query, body) = models_request(&visit.page, visit.mode.page_path(), locale, reqid);
        let resp = t
            .send(&WebRequest {
                method: WebMethod::Post,
                path: format!("{}/data/batchexecute?{query}", visit.page.rpc_prefix),
                headers: vec![
                    ("x-same-domain", "1".to_string()),
                    ("content-type", "application/x-www-form-urlencoded;charset=UTF-8".to_string()),
                ],
                body: Some(body),
                timeout: Some(CONTROL_TIMEOUT),
            })
            .await?;
        let text = ok_body(resp)?;
        let models = parse_models_response(&text).ok_or(GeminiError::UnknownFormat("모델 목록"))?;
        if models.is_empty() {
            return Err(GeminiError::UnknownFormat("빈 모델 목록"));
        }
        Ok(models)
    }

    async fn fetch_models(&self, t: &EgoTransport, visit: &Visit) -> Result<Vec<WebModel>, GeminiError> {
        self.fetch_models_with_locale(t, visit, Self::locale(&visit.page), 0)
            .await
    }

    async fn fetch_models_for_scan(
        &self,
        t: &EgoTransport,
        visit: &Visit,
        known_english: &mut HashMap<String, String>,
    ) -> Result<Vec<AccountModelSummary>, GeminiError> {
        let page_locale = Self::locale(&visit.page);
        let models = self.fetch_models_with_locale(t, visit, page_locale, 0).await?;
        if is_english_locale(page_locale) {
            for m in &models {
                let title = m.title.trim();
                if !title.is_empty() {
                    known_english.insert(m.id.clone(), title.to_string());
                }
            }
            return Ok(models
                .iter()
                .map(|m| {
                    let en = (!m.title.trim().is_empty()).then(|| m.title.trim().to_string());
                    AccountModelSummary::from_web_model(m, en)
                })
                .collect());
        }

        if models.iter().any(|m| !known_english.contains_key(&m.id)) {
            match self
                .fetch_models_with_locale(t, visit, DEFAULT_LOCALE, 100_000)
                .await
            {
                Ok(en_models) => {
                    for m in en_models {
                        let title = m.title.trim();
                        if !m.id.trim().is_empty() && !title.is_empty() {
                            known_english.insert(m.id, title.to_string());
                        }
                    }
                }
                Err(e) if is_scan_abort_error(&e) => return Err(e),
                Err(_) => {}
            }
        }

        Ok(models
            .iter()
            .map(|m| AccountModelSummary::from_web_model(m, known_english.get(&m.id).cloned()))
            .collect())
    }

    async fn xsrf_token(&self, t: &EgoTransport, visit: &Visit) -> Result<String, GeminiError> {
        let resp = t
            .send(&WebRequest {
                method: WebMethod::Get,
                path: format!("{}/graphql/xsrfToken", visit.page.rpc_prefix),
                headers: vec![("accept", "text/plain".to_string())],
                body: None,
                timeout: Some(CONTROL_TIMEOUT),
            })
            .await?;
        let token = ok_body(resp)?.trim().to_string();
        if token.is_empty() || token.len() > 512 || token.starts_with('<') || token.chars().any(char::is_control) {
            return Err(GeminiError::UnknownFormat("XSRF 토큰"));
        }
        Ok(token)
    }

    /// The live model list for the first usable account (or legacy single agent space).
    /// Waits only briefly when a job holds the browser ([`GeminiError::Busy`]).
    pub async fn list_models(&self) -> Result<Vec<WebModel>, GeminiError> {
        self.list_models_for(None).await.map(|r| r.models)
    }

    /// Live model list for an explicit account selector (`Some(sel)`) or the first usable enabled
    /// account (`None`), returning the account reference and mode alongside the models.
    pub async fn list_models_for(&self, account: Option<&str>) -> Result<ModelsResult, GeminiError> {
        let selector = account.map(str::trim).filter(|s| !s.is_empty());
        let Some(registry) = self.load_registry()? else {
            if selector.is_some() {
                return Err(no_registry_for_account_err());
            }
            let t = self
                .transport
                .clone()
                .with_space(SPACE_NAME.to_string(), None, AGENT_PATH)
                .probe_page(false)
                .busy_wait_at_most(QUICK_BUSY_WAIT);
            let visit = self.visit_mode(&t, AccountMode::Agent, None).await?;
            let models = self.fetch_models(&t, &visit).await?;
            return Ok(ModelsResult {
                mode: AccountMode::Agent,
                account: None,
                models,
            });
        };

        if let Some(sel) = selector {
            let Some(acc) = registry.resolve(sel) else {
                return Err(account_not_found_err(sel));
            };
            if !acc.enabled {
                return Err(account_disabled_err(acc));
            }
            if acc.email_sha256.trim().is_empty() {
                return Err(unverified_account_err());
            }
            let t = self.transport_for_account(acc, Some(QUICK_BUSY_WAIT));
            let res = async {
                let visit = self.visit_mode(&t, acc.mode, Some(&acc.email_sha256)).await?;
                self.fetch_models(&t, &visit).await
            }
            .await;
            return match res {
                Ok(models) => Ok(ModelsResult {
                    mode: acc.mode,
                    account: Some(acc.account_ref()),
                    models,
                }),
                Err(err) => {
                    self.maybe_record_pre_send_health(acc, &err);
                    Err(err)
                }
            };
        }

        let enabled = registry.enabled_in_order();
        if enabled.is_empty() {
            return Err(no_enabled_account_err());
        }
        let mut failures: Vec<(String, GeminiError)> = Vec::new();
        for acc in enabled {
            if acc.email_sha256.trim().is_empty() {
                failures.push((account_label(acc), unverified_account_err()));
                continue;
            }
            let t = self.transport_for_account(acc, Some(QUICK_BUSY_WAIT));
            let res = async {
                let visit = self.visit_mode(&t, acc.mode, Some(&acc.email_sha256)).await?;
                self.fetch_models(&t, &visit).await
            }
            .await;
            match res {
                Ok(models) => {
                    return Ok(ModelsResult {
                        mode: acc.mode,
                        account: Some(acc.account_ref()),
                        models,
                    });
                }
                Err(err) if is_pre_send_failover_error(&err, false) => {
                    self.maybe_record_pre_send_health(acc, &err);
                    failures.push((account_label(acc), err));
                }
                Err(err) => return Err(err),
            }
        }
        Err(summarize_pre_send_failures(failures))
    }

    async fn upload_images(
        &self,
        t: &EgoTransport,
        visit: &Visit,
        images: &[ValidatedImage],
    ) -> Result<Vec<UploadedAttachment>, GeminiError> {
        if images.is_empty() {
            return Ok(Vec::new());
        }
        if visit.page.push_id.trim().is_empty() {
            return Err(GeminiError::UnknownFormat("업로드 Push-ID"));
        }
        let mut attachments = Vec::with_capacity(images.len());
        for img in images {
            let boundary = format!("tp-upload-{}", uuid::Uuid::new_v4().simple());
            let body = build_multipart_upload(&img.file_name, img.mime_type, &img.bytes, &boundary);
            let resp = t
                .upload_image(&UploadRequest {
                    url: visit.page.upload_url.clone(),
                    push_id: visit.page.push_id.clone(),
                    client_pctx: visit.page.client_pctx.clone(),
                    content_type: format!("multipart/related; boundary={boundary}"),
                    body,
                    timeout: Some(UPLOAD_TIMEOUT),
                })
                .await?;
            let text = ok_body(resp)?;
            let blob_id = parse_upload_blob_id(&text)
                .ok_or(GeminiError::UnknownFormat("업로드 파일 참조"))?;
            attachments.push(UploadedAttachment {
                file_name: img.file_name.clone(),
                mime_type: img.mime_type.to_string(),
                blob_id,
            });
        }
        Ok(attachments)
    }

    fn build_usage_spec(visit: &Visit, xsrf_token: Option<String>) -> UsageFetchSpec {
        let base = (crate::config::now_ms().rem_euclid(800_000)) as u32;
        let reqid = 300_000 + base;
        let (vx_query, vx_body) =
            vxubxb_request(&visit.page, visit.mode.page_path(), Self::locale(&visit.page), reqid);
        UsageFetchSpec {
            query_signature: visit.page.usage_query_signature.clone(),
            islands_url: visit.page.islands_bundle_url.clone(),
            xsrf_path: format!("{}/graphql/xsrfToken", visit.page.rpc_prefix),
            xsrf_token,
            execute_query_path: format!("{}{EXECUTE_QUERY_SUFFIX}", visit.page.rpc_prefix),
            vx_path: format!("{}/data/batchexecute?{vx_query}", visit.page.rpc_prefix),
            vx_body,
            timeout: Some(USAGE_TIMEOUT),
        }
    }

    async fn read_usage_for_visit(
        &self,
        t: &EgoTransport,
        visit: &Visit,
    ) -> Result<InterpretedUsage, GeminiError> {
        let spec = Self::build_usage_spec(visit, None);
        let raw = t.read_usage(&spec).await?;
        Ok(interpret_raw_usage(&raw, crate::config::now_ms()))
    }

    async fn prepare_turn_for_account(
        &self,
        acc: &GeminiWebAccount,
        requested_model: Option<&str>,
        images: &[ValidatedImage],
    ) -> Result<PreparedTurn, GeminiError> {
        if acc.email_sha256.trim().is_empty() {
            return Err(unverified_account_err());
        }
        // The registry was read before waiting for the browser (up to a whole other turn): an
        // account turned off since then is not asked.
        let account_gate = self.accounts_path.clone().map(|path| {
            let profile_id = acc.profile_id.clone();
            RunGate::with_error(move || check_account_still_on(&path, &profile_id))
        });
        let t = self.transport_for_account(acc, None).account_gate(account_gate);
        let visit = self.visit_mode(&t, acc.mode, Some(&acc.email_sha256)).await?;
        let chosen = match requested_model {
            Some(m) => {
                let models = self.fetch_models(&t, &visit).await?;
                Some(resolve_model(&models, m)?.clone())
            }
            None => None,
        };
        let attachments = self.upload_images(&t, &visit, images).await?;
        let xsrf_token = self.xsrf_token(&t, &visit).await?;
        Ok(PreparedTurn {
            transport: t,
            visit,
            chosen,
            account: Some(acc.account_ref()),
            prev_usage: acc.usage.clone(),
            registry_category: account_requested_mode_category(acc, requested_model).map(str::to_string),
            xsrf_token,
            attachments,
        })
    }

    fn clear_stale_thread_if_unchanged(
        &self,
        safe_conversation_key: Option<&str>,
        expected_thread: Option<&RelayThreadState>,
    ) -> bool {
        if let (Some(state_dir), Some(safe_key)) = (&self.relay_state_dir, safe_conversation_key) {
            return relay::save_session_thread_if_unchanged(
                state_dir,
                safe_key,
                expected_thread,
                None,
                crate::config::now_ms(),
            )
            .is_ok_and(|(_, applied)| applied);
        }
        false
    }

    async fn send_turn_once(
        &self,
        prepared: &PreparedTurn,
        prompt: &str,
        effort: Effort,
        continuation: Option<&ThreadContinuation>,
    ) -> Result<WebResponse, SendFailure> {
        let locale = Self::locale(&prepared.visit.page).to_string();
        let tz = timezone();
        let spec = TurnSpec {
            mode: prepared.visit.mode,
            model: prepared.chosen.as_ref(),
            effort,
            locale: &locale,
            timezone: &tz,
            continuation,
            attachments: &prepared.attachments,
        };
        let turn_id = uuid::Uuid::new_v4().to_string();
        let signature = prepared
            .visit
            .page
            .query_signature
            .as_deref()
            .unwrap_or(QUERY_SIGNATURE);
        let body = turn_body(signature, prompt, &spec, &turn_id).to_string();
        let ext = turn_ext_header(&prepared.visit.page, &spec, &uuid::Uuid::new_v4().to_string());
        let turn_req = WebRequest {
            method: WebMethod::Post,
            path: format!(
                "{}/graphql/schemas/GEMINI_WEB_GRAPHQL/executeSubscription",
                prepared.visit.page.rpc_prefix
            ),
            headers: vec![
                ("content-type", "application/json".to_string()),
                ("accept", "application/json".to_string()),
                ("x-framework-xsrf-token", prepared.xsrf_token.clone()),
                ("x-goog-ext-525001261-bin", ext),
            ],
            body: Some(body),
            timeout: None,
        };
        let after_usage =
            Self::build_usage_spec(&prepared.visit, Some(prepared.xsrf_token.clone()));
        prepared
            .transport
            .send_with_after_usage(&turn_req, &after_usage)
            .await
    }

    fn apply_post_turn_usage_on_success(
        &self,
        account: &mut Option<AccountRef>,
        prev_usage: Option<&AccountUsage>,
        raw_usage: Option<&RawUsageResult>,
    ) {
        let Some(raw) = raw_usage else {
            return;
        };
        let now = crate::config::now_ms();
        let interp = interpret_raw_usage(raw, now);
        let mut usage = interp.usage;
        if let Some(prev) = prev_usage {
            usage.merge_from_previous_parts(prev, interp.query_ok, interp.mode_quota_ok);
        }
        if let Some(acc) = account.as_mut() {
            let health = if let Some((scope, reset)) =
                usage.active_pre_send_limit(acc.mode, None, Effort::Auto, now)
            {
                Some((
                    AccountHealth::RateLimited,
                    format_quota_reached_ko(scope, reset, now),
                ))
            } else if interp.query_ok && interp.mode_quota_ok {
                Some((AccountHealth::Ready, String::new()))
            } else {
                None
            };
            if let Some(path) = &self.accounts_path {
                // `afterUsage` runs right after the turn completes (at `now`), not when the turn
                // started, so a mid-turn usage refresh must not discard a freshly observed VxUbXb
                // mode lock when `UsagePageQuery` failed.
                AccountsRegistry::record_usage_update_at(
                    path,
                    accounts::AccountUsageUpdate {
                        profile_id: acc.profile_id.clone(),
                        usage: usage.clone(),
                        health,
                        started_at_ms: now,
                        query_ok: interp.query_ok,
                        mode_quota_ok: interp.mode_quota_ok,
                    },
                );
            }
            acc.usage = Some(usage);
        }
    }

    /// A turn on this account just succeeded: the unresolved-limit mark it carried when the turn
    /// started is resolved (it was tried as the last resort or chosen explicitly).
    fn clear_unresolved_limit_after_success(
        &self,
        account: &mut Option<AccountRef>,
        prev_usage: Option<&AccountUsage>,
    ) {
        let Some(seen_at) = prev_usage.and_then(|u| u.unresolved_limit_at_ms) else {
            return;
        };
        let Some(acc) = account.as_mut() else {
            return;
        };
        if let Some(path) = &self.accounts_path {
            AccountsRegistry::clear_unresolved_limit_after_success_at(path, &acc.profile_id, seen_at);
        }
        if let Some(u) = acc.usage.as_mut() {
            if u.unresolved_limit_at_ms.is_some_and(|at| at <= seen_at) {
                u.clear_unresolved_limit();
            }
        }
    }

    fn finalize_post_send_error(
        &self,
        error: GeminiError,
        asked: AskedMode<'_>,
        mut account: Option<AccountRef>,
        prev_usage: Option<&AccountUsage>,
        raw_usage: Option<&RawUsageResult>,
    ) -> Box<TurnError> {
        let mode = asked.mode;
        let now = crate::config::now_ms();
        match error {
            GeminiError::QuotaExhausted {
                scope,
                reset_at_ms,
                codes,
            } => {
                let (mut usage, query_ok, mode_quota_ok) = match raw_usage {
                    Some(raw) => {
                        let interp = interpret_raw_usage(raw, now);
                        let mut fresh = interp.usage;
                        if let Some(prev) = prev_usage {
                            fresh.merge_from_previous_parts(
                                prev,
                                interp.query_ok,
                                interp.mode_quota_ok,
                            );
                        }
                        (fresh, interp.query_ok, interp.mode_quota_ok)
                    }
                    None => (prev_usage.cloned().unwrap_or_default(), false, false),
                };
                let reach = usage.limit_reach(scope, reset_at_ms, now);
                let mut resolved_reset = reset_at_ms
                    .filter(|&t| t > now)
                    .or_else(|| usage.resolve_reset_at_ms(scope, now));
                if let Some(LimitReach::Account(until)) = reach {
                    usage.record_quota_hit_at(scope, Some(until), now);
                } else {
                    // At most single modes are locked: never block the whole account for them.
                    usage.clear_quota_hit();
                    let held = hold_back_limited(&mut usage, reach, asked, query_ok, mode_quota_ok, now);
                    resolved_reset = resolved_reset.or(held);
                }
                let reason = format_quota_reached_ko(scope, resolved_reset, now);
                if let Some(acc) = account.as_mut() {
                    if let Some(path) = &self.accounts_path {
                        AccountsRegistry::record_usage_update_at(
                            path,
                            accounts::AccountUsageUpdate {
                                profile_id: acc.profile_id.clone(),
                                usage: usage.clone(),
                                health: Some((AccountHealth::RateLimited, reason)),
                                started_at_ms: now,
                                query_ok,
                                mode_quota_ok,
                            },
                        );
                    }
                    acc.usage = Some(usage);
                }
                TurnError::with_context(
                    GeminiError::QuotaExhausted {
                        scope,
                        reset_at_ms: resolved_reset,
                        codes,
                    },
                    mode,
                    account,
                )
            }
            GeminiError::RateLimited => {
                if let Some(acc) = account.as_mut() {
                    let (mut usage, query_ok, mode_quota_ok) = match raw_usage {
                        Some(raw) => {
                            let interp = interpret_raw_usage(raw, now);
                            let mut fresh = interp.usage;
                            if let Some(prev) = prev_usage {
                                fresh.merge_from_previous_parts(
                                    prev,
                                    interp.query_ok,
                                    interp.mode_quota_ok,
                                );
                            }
                            (fresh, interp.query_ok, interp.mode_quota_ok)
                        }
                        None => (prev_usage.cloned().unwrap_or_default(), false, false),
                    };
                    // HTTP 429 is a transient rate limit: never record a synthetic pre-send
                    // `quota_limited_until_ms` block; only real exhaustion signals in `usage`
                    // hold the next request back. Without one that does, the account is only
                    // moved behind the healthy ones (unresolved-limit mark).
                    let reach = usage.limit_reach(QuotaScope::Query, None, now);
                    let held = hold_back_limited(&mut usage, reach, asked, query_ok, mode_quota_ok, now);
                    let resolved_reset =
                        usage.resolve_reset_at_ms(QuotaScope::Query, now).or(held);
                    let reason = match resolved_reset {
                        Some(ts) => format_quota_reached_ko(QuotaScope::Query, Some(ts), now),
                        None => "요청 한도(429)".to_string(),
                    };
                    if let Some(path) = &self.accounts_path {
                        if raw_usage.is_some() || usage.unresolved_limit_at_ms == Some(now) {
                            AccountsRegistry::record_usage_update_at(
                                path,
                                accounts::AccountUsageUpdate {
                                    profile_id: acc.profile_id.clone(),
                                    usage: usage.clone(),
                                    health: Some((AccountHealth::RateLimited, reason)),
                                    started_at_ms: now,
                                    query_ok,
                                    mode_quota_ok,
                                },
                            );
                        } else {
                            AccountsRegistry::record_health_at(
                                path,
                                &acc.profile_id,
                                AccountHealth::RateLimited,
                                reason,
                            );
                        }
                    }
                    if raw_usage.is_some()
                        || usage.has_measurements()
                        || usage.quota_limited_until_ms.is_some()
                        || usage.unresolved_limit_at_ms.is_some()
                    {
                        acc.usage = Some(usage);
                    }
                }
                TurnError::with_context(GeminiError::RateLimited, mode, account)
            }
            other => {
                if let Some(raw) = raw_usage {
                    let interp = interpret_raw_usage(raw, now);
                    let mut usage = interp.usage;
                    if let Some(prev) = prev_usage {
                        usage.merge_from_previous_parts(prev, interp.query_ok, interp.mode_quota_ok);
                    }
                    if let Some(acc) = account.as_mut() {
                        if let Some(path) = &self.accounts_path {
                            AccountsRegistry::record_usage_update_at(
                                path,
                                accounts::AccountUsageUpdate {
                                    profile_id: acc.profile_id.clone(),
                                    usage: usage.clone(),
                                    health: None,
                                    started_at_ms: now,
                                    query_ok: interp.query_ok,
                                    mode_quota_ok: interp.mode_quota_ok,
                                },
                            );
                        }
                        acc.usage = Some(usage);
                    }
                }
                TurnError::with_context(other, mode, account)
            }
        }
    }

    /// Pair the conversation key with the thread `continuation` points at, unless the pair on disk
    /// changed since `expected_thread` was read. Returns a note when it was not saved.
    fn persist_thread(
        &self,
        prepared: &PreparedTurn,
        safe_conversation_key: Option<&str>,
        expected_thread: Option<&RelayThreadState>,
        continuation: Option<ThreadContinuation>,
    ) -> Option<String> {
        let state_dir = self.relay_state_dir.as_ref()?;
        let safe_key = safe_conversation_key?;
        let cont = continuation?;
        let now = crate::config::now_ms();
        let page_sha = prepared.visit.page.email_sha256.trim();
        let next_thread = RelayThreadState {
            account_profile_id: prepared.account.as_ref().map(|a| a.profile_id.clone()),
            account_email_sha256: (!page_sha.is_empty()).then(|| page_sha.to_string()),
            conversation_id: cont.conversation_id,
            parent_request_id: cont.parent_request_id,
            parent_response_id: cont.parent_response_id,
            updated_at_ms: now,
        };
        match relay::save_session_thread_if_unchanged(
            state_dir,
            safe_key,
            expected_thread,
            Some(next_thread),
            now,
        ) {
            Ok((_, true)) => None,
            Ok((_, false)) => Some(
                "응답 중 대화가 초기화되거나 변경되어 이전 대화 짝을 덮어쓰지 않았습니다".to_string(),
            ),
            Err(err) => Some(format!("다음 턴 이어 쓰기 저장 실패({err})")),
        }
    }

    /// Sends `executeSubscription`. Never retries or fails over a fresh turn, and never retries
    /// post-send errors except a single fresh-thread fallback on the same account/prepared turn
    /// when Gemini reports that a continued conversation no longer exists.
    async fn send_turn_with_continuation(
        &self,
        prepared: PreparedTurn,
        prompt: &str,
        effort: Effort,
        ctx: TurnThreadCtx<'_>,
    ) -> Result<TurnAnswer, Box<TurnError>> {
        let mode = prepared.visit.mode;
        let asked = AskedMode {
            mode,
            category: prepared.registry_category.as_deref(),
            effort,
        };
        let mut account = prepared.account.clone();
        let prev_usage = prepared.prev_usage.clone();
        let mut active_continuation = ctx.continuation;
        let mut expected_thread = ctx.expected_thread;
        let mut thread_reason = ctx.initial_reason;
        let safe_conversation_key = ctx.safe_conversation_key;
        let mut retried_fresh = false;
        // An earlier send of this question that ended in an ambiguous internal error.
        let mut sent_before = false;

        let (decoded, used_continuation, post_turn_usage) = loop {
            let was_continued = active_continuation.is_some();
            let mut resp = match self
                .send_turn_once(&prepared, prompt, effort, active_continuation.as_ref())
                .await
            {
                Ok(resp) => resp,
                Err(SendFailure { error, maybe_sent }) => {
                    return Err(TurnError::with_context(error, mode, account)
                        .maybe_sent(maybe_sent || sent_before));
                }
            };
            let raw_usage = resp.usage.take();

            if was_continued && !retried_fresh && resp.status == 404 {
                if self.clear_stale_thread_if_unchanged(
                    safe_conversation_key,
                    expected_thread.as_ref(),
                ) {
                    expected_thread = None;
                }
                active_continuation = None;
                retried_fresh = true;
                thread_reason = Some(
                    "앞 대화를 이어 가지 못했습니다(이전 Gemini 대화가 삭제됐거나 만료됨) — 새 대화로 시작했습니다"
                        .to_string(),
                );
                continue;
            }

            let raw_body = match ok_body(resp) {
                Ok(b) => b,
                Err(error) => {
                    let maybe_sent = sent_before || !is_refusal(&error);
                    return Err(self
                        .finalize_post_send_error(
                            error,
                            asked,
                            account,
                            prev_usage.as_ref(),
                            raw_usage.as_ref(),
                        )
                        .maybe_sent(maybe_sent));
                }
            };

            match decode_turn_with_meta(raw_body.as_bytes()) {
                Ok(decoded) => break (decoded, was_continued, raw_usage),
                Err(failure) => {
                    let thread_reset = (was_continued && !retried_fresh)
                        .then(|| classify_thread_not_found_failure(&failure))
                        .flatten();
                    match thread_reset {
                        Some(ThreadResetKind::DefiniteMissing) => {
                            if self.clear_stale_thread_if_unchanged(
                                safe_conversation_key,
                                expected_thread.as_ref(),
                            ) {
                                expected_thread = None;
                            }
                            active_continuation = None;
                            retried_fresh = true;
                            thread_reason = Some(
                                "앞 대화를 이어 가지 못했습니다(이전 Gemini 대화가 삭제됐거나 만료됨) — 새 대화로 시작했습니다"
                                    .to_string(),
                            );
                            continue;
                        }
                        Some(ThreadResetKind::InternalEmptyCid) => {
                            // Do NOT wipe the persisted thread before the single fresh retry
                            // succeeds, so a transient Gemini internal error leaves it intact.
                            active_continuation = None;
                            retried_fresh = true;
                            sent_before = true;
                            thread_reason = Some(
                                "앞 대화를 이어 가지 못했습니다(이전 Gemini 대화가 삭제됐거나 만료되었거나 서버 내부 오류가 발생함) — 새 대화로 시작했습니다"
                                    .to_string(),
                            );
                            continue;
                        }
                        None => {}
                    }
                    if failure.error == GeminiError::ActionRequired {
                        // The question is in that conversation: the next one goes on from there
                        // (a conversation reset meanwhile is left as the user set it).
                        self.persist_thread(
                            &prepared,
                            safe_conversation_key,
                            expected_thread.as_ref(),
                            failure.continuation.map(|c| *c),
                        );
                    }
                    let maybe_sent =
                        sent_before || failure.had_text || !is_refusal(&failure.error);
                    return Err(self
                        .finalize_post_send_error(
                            failure.error,
                            asked,
                            account,
                            prev_usage.as_ref(),
                            raw_usage.as_ref(),
                        )
                        .maybe_sent(maybe_sent));
                }
            }
        };

        // Best-effort post-turn usage update from the exact same EGO run (never affects answer).
        self.apply_post_turn_usage_on_success(
            &mut account,
            prev_usage.as_ref(),
            post_turn_usage.as_ref(),
        );
        self.clear_unresolved_limit_after_success(&mut account, prev_usage.as_ref());

        let persist_note = self.persist_thread(
            &prepared,
            safe_conversation_key,
            expected_thread.as_ref(),
            decoded.continuation,
        );

        let base_reason = if used_continuation { None } else { thread_reason };
        let final_reason = match (base_reason, persist_note) {
            (Some(base), Some(note)) => Some(format!("{base}; {note}")),
            (Some(base), None) => Some(base),
            (None, Some(note)) => Some(note),
            (None, None) => None,
        };

        Ok(TurnAnswer {
            mode,
            account,
            model: prepared.chosen,
            answered_by: decoded.attribution,
            text: decoded.text,
            thread: if used_continuation {
                ThreadKind::Continued
            } else {
                ThreadKind::New
            },
            thread_reason: final_reason,
        })
    }

    /// One turn with optional conversation continuation, account pinning, pre-send image upload,
    /// and detailed error context.
    pub async fn ask_turn_detailed(
        &self,
        req: &TurnRequest<'_>,
    ) -> Result<TurnAnswer, Box<TurnError>> {
        if req.prompt.trim().is_empty() {
            return Err(TurnError::plain(GeminiError::InvalidRequest(
                "작업 내용(prompt)이 비어 있습니다.".into(),
            )));
        }
        if req.prompt.chars().count() > MAX_PROMPT_CHARS {
            return Err(TurnError::plain(GeminiError::InvalidRequest(format!(
                "작업 내용이 너무 깁니다(최대 {MAX_PROMPT_CHARS}자)."
            ))));
        }
        let validated_images = validate_and_read_images(req.images).map_err(TurnError::plain)?;

        let safe_conversation_key = req
            .conversation_key
            .and_then(relay::normalize_conversation_key);
        let raw_saved_thread = match (&safe_conversation_key, &self.relay_state_dir) {
            (Some(safe_key), Some(state_dir)) => {
                let state = relay::read_session_state(state_dir, safe_key)
                    .map_err(|e| TurnError::plain(GeminiError::NeedsUser(e.to_string())))?;
                state.and_then(|s| s.thread)
            }
            _ => None,
        };
        let saved_thread = raw_saved_thread.clone().filter(RelayThreadState::is_valid);

        let selector = req.account.map(str::trim).filter(|s| !s.is_empty());
        let requested_model = req.model.map(str::trim).filter(|m| !m.is_empty());

        let Some(registry) = self.load_registry().map_err(TurnError::plain)? else {
            if selector.is_some() {
                return Err(TurnError::plain(no_registry_for_account_err()));
            }
            let legacy_err = |error| TurnError::with_context(error, AccountMode::Agent, None);
            let t = self
                .transport
                .clone()
                .with_space(SPACE_NAME.to_string(), None, AGENT_PATH)
                .probe_page(false);
            let visit = self
                .visit_mode(&t, AccountMode::Agent, None)
                .await
                .map_err(legacy_err)?;
            let chosen = match requested_model {
                Some(m) => {
                    let models = self.fetch_models(&t, &visit).await.map_err(legacy_err)?;
                    Some(resolve_model(&models, m).map_err(legacy_err)?.clone())
                }
                None => None,
            };
            let attachments = self
                .upload_images(&t, &visit, &validated_images)
                .await
                .map_err(legacy_err)?;
            let xsrf_token = self.xsrf_token(&t, &visit).await.map_err(legacy_err)?;
            let (continuation, fallback_reason) = match saved_thread.as_ref() {
                Some(saved) => {
                    if emails_conflict(
                        saved.account_email_sha256.as_deref(),
                        &visit.page.email_sha256,
                    ) {
                        (
                            None,
                            Some(
                                "앞 대화를 이어 가지 못했습니다(로그인 계정이 바뀜) — 새 대화로 시작했습니다"
                                    .to_string(),
                            ),
                        )
                    } else {
                        (continuation_from_saved(saved), None)
                    }
                }
                None => (None, None),
            };
            return self
                .send_turn_with_continuation(
                    PreparedTurn {
                        transport: t,
                        visit,
                        chosen,
                        account: None,
                        prev_usage: None,
                        registry_category: None,
                        xsrf_token,
                        attachments,
                    },
                    req.prompt,
                    req.effort,
                    TurnThreadCtx {
                        continuation,
                        expected_thread: raw_saved_thread,
                        initial_reason: fallback_reason,
                        safe_conversation_key: safe_conversation_key.as_deref(),
                    },
                )
                .await;
        };

        let now_ms = crate::config::now_ms();
        if let Some(sel) = selector {
            let Some(acc) = registry.resolve(sel) else {
                return Err(TurnError::plain(account_not_found_err(sel)));
            };
            if !acc.enabled {
                return Err(TurnError::plain(account_disabled_err(acc)));
            }
            if let Err(err) = check_account_pre_send_quota(acc, requested_model, req.effort, now_ms)
            {
                return Err(TurnError::with_context(
                    err,
                    acc.mode,
                    Some(acc.account_ref()),
                ));
            }
            let prepared = match self
                .prepare_turn_for_account(acc, requested_model, &validated_images)
                .await
            {
                Ok(p) => p,
                Err(err) => {
                    self.maybe_record_pre_send_health(acc, &err);
                    return Err(TurnError::with_context(
                        err,
                        acc.mode,
                        Some(acc.account_ref()),
                    ));
                }
            };
            let (continuation, fallback_reason) = match saved_thread.as_ref() {
                Some(saved) if thread_matches_explicit_account(saved, acc) => {
                    (continuation_from_saved(saved), None)
                }
                Some(_) => (
                    None,
                    Some(
                        "앞 대화를 이어 가지 못했습니다(지정한 계정이 이전 대화 계정과 다름) — 새 대화로 시작했습니다"
                            .to_string(),
                    ),
                ),
                None => (None, None),
            };
            return self
                .send_turn_with_continuation(
                    prepared,
                    req.prompt,
                    req.effort,
                    TurnThreadCtx {
                        continuation,
                        expected_thread: raw_saved_thread,
                        initial_reason: fallback_reason,
                        safe_conversation_key: safe_conversation_key.as_deref(),
                    },
                )
                .await;
        }

        let enabled = registry.auto_select_order_at(now_ms);
        if enabled.is_empty() {
            return Err(TurnError::plain(no_enabled_account_err()));
        }

        let mut failures: Vec<(String, GeminiError)> = Vec::new();
        let mut fallback_reason: Option<String> = None;
        let mut skip_profile_id: Option<&str> = None;
        // A pinned account with an unresolved post-send limit gives way to a healthy one (new
        // thread there); if the loop still ends up on it, it keeps its own thread.
        let mut deferred_pin: Option<&GeminiWebAccount> = None;

        if let Some(saved) = saved_thread.as_ref() {
            match find_pinned_account(&registry, saved) {
                Some(pinned)
                    if pinned.enabled
                        && pinned.has_unresolved_limit_at(now_ms)
                        && has_healthy_alternative(
                            &enabled,
                            pinned,
                            requested_model,
                            req.effort,
                            now_ms,
                        ) =>
                {
                    fallback_reason = Some(format!(
                        "앞 대화를 이어 가지 못했습니다(이전 계정 {}: 앞선 전송이 시각 없는 한도 오류로 끝나 아직 풀린 측정이 없음) — 다음 계정의 새 대화로 시작했습니다",
                        account_label(pinned)
                    ));
                    deferred_pin = Some(pinned);
                }
                Some(pinned) if pinned.enabled => {
                    let (pre_result, from_cached_quota) = match check_account_pre_send_quota(
                        pinned,
                        requested_model,
                        req.effort,
                        now_ms,
                    ) {
                        Ok(()) => (
                            self.prepare_turn_for_account(pinned, requested_model, &validated_images)
                                .await,
                            false,
                        ),
                        Err(err) => (Err(err), true),
                    };
                    match pre_result {
                        Ok(prepared) => {
                            let (continuation, reason) = pinned_thread_continuation(saved, pinned);
                            return self
                                .send_turn_with_continuation(
                                    prepared,
                                    req.prompt,
                                    req.effort,
                                    TurnThreadCtx {
                                        continuation,
                                        expected_thread: raw_saved_thread,
                                        initial_reason: reason,
                                        safe_conversation_key: safe_conversation_key.as_deref(),
                                    },
                                )
                                .await;
                        }
                        Err(err) if is_pre_send_failover_error(&err, true) => {
                            if !from_cached_quota {
                                self.maybe_record_pre_send_health(pinned, &err);
                            }
                            let pin_reason = format!(
                                "이전 계정 {}: {}",
                                account_label(pinned),
                                short_failure_reason(&err)
                            );
                            fallback_reason = Some(format!(
                                "앞 대화를 이어 가지 못했습니다({pin_reason}) — 다음 계정의 새 대화로 시작했습니다"
                            ));
                            failures.push((account_label(pinned), err));
                            skip_profile_id = Some(pinned.profile_id.as_str());
                        }
                        Err(err) => return Err(TurnError::plain(err)),
                    }
                }
                pinned_opt => {
                    let exists_disabled = pinned_opt.is_some_and(|a| !a.enabled);
                    let pin_reason = if exists_disabled {
                        "이전 대화 계정이 꺼져 있음"
                    } else {
                        "이전 대화 계정이 등록 목록에 없음"
                    };
                    fallback_reason = Some(format!(
                        "앞 대화를 이어 가지 못했습니다({pin_reason}) — 새 대화로 시작했습니다"
                    ));
                }
            }
        }

        let mut ready_turn: Option<PreparedTurn> = None;
        for acc in enabled {
            if skip_profile_id == Some(acc.profile_id.as_str()) {
                continue;
            }
            let (pre_result, from_cached_quota) =
                match check_account_pre_send_quota(acc, requested_model, req.effort, now_ms) {
                    Ok(()) => (
                        self.prepare_turn_for_account(acc, requested_model, &validated_images)
                            .await,
                        false,
                    ),
                    Err(err) => (Err(err), true),
                };
            match pre_result {
                Ok(prepared) => {
                    ready_turn = Some(prepared);
                    break;
                }
                Err(err) if is_pre_send_failover_error(&err, true) => {
                    if !from_cached_quota {
                        self.maybe_record_pre_send_health(acc, &err);
                    }
                    failures.push((account_label(acc), err));
                }
                Err(err) => return Err(TurnError::plain(err)),
            }
        }
        let Some(prepared) = ready_turn else {
            return Err(TurnError::plain(summarize_pre_send_failures(failures)));
        };
        let (continuation, initial_reason) = match (deferred_pin, saved_thread.as_ref()) {
            (Some(pinned), Some(saved))
                if prepared
                    .account
                    .as_ref()
                    .is_some_and(|a| a.profile_id == pinned.profile_id) =>
            {
                pinned_thread_continuation(saved, pinned)
            }
            _ => (None, fallback_reason),
        };
        // Once past preparation, the turn is sent exactly once with zero failover or retry.
        self.send_turn_with_continuation(
            prepared,
            req.prompt,
            req.effort,
            TurnThreadCtx {
                continuation,
                expected_thread: raw_saved_thread,
                initial_reason,
                safe_conversation_key: safe_conversation_key.as_deref(),
            },
        )
        .await
    }

    /// One turn with auto account selection (or legacy single agent space when no registry exists).
    pub async fn ask(&self, model: Option<&str>, prompt: &str, effort: Effort) -> Result<TurnAnswer, GeminiError> {
        self.ask_with_account(None, model, prompt, effort).await
    }

    /// One turn returning a [`TurnError`] that retains the resolved `mode` and public
    /// [`AccountRef`] whenever a failure occurs after an account (or legacy mode) has been chosen.
    pub async fn ask_with_account_detailed(
        &self,
        account: Option<&str>,
        model: Option<&str>,
        prompt: &str,
        effort: Effort,
    ) -> Result<TurnAnswer, Box<TurnError>> {
        self.ask_turn_detailed(&TurnRequest {
            account,
            model,
            prompt,
            effort,
            conversation_key: None,
            images: &[],
        })
        .await
    }

    /// One turn on either an explicit account (`account: Some(sel)`, never fails over) or the
    /// highest-priority usable enabled account (`account: None`, pre-send failover only; never
    /// retries or fails over after `executeSubscription` is sent).
    pub async fn ask_with_account(
        &self,
        account: Option<&str>,
        model: Option<&str>,
        prompt: &str,
        effort: Effort,
    ) -> Result<TurnAnswer, GeminiError> {
        self.ask_with_account_detailed(account, model, prompt, effort)
            .await
            .map_err(|e| e.error)
    }

    /// Close our own TaskSpace `space_name` whatever profile it is bound to: the default profile's
    /// space has a fixed name, so it stays on the former profile once the default changed. A space
    /// the user owns or holds is left alone (`Ok(false)`).
    async fn close_stale_space(&self, space_name: &str) -> Result<bool, GeminiError> {
        let closed = self
            .transport
            .clone()
            .with_space(space_name.to_string(), None, AGENT_PATH)
            .interactive(false)
            .busy_wait_at_most(QUICK_BUSY_WAIT)
            .close_space()
            .await;
        match closed {
            Ok(()) => Ok(true),
            Err(e) if is_scan_abort_error(&e) => Err(e),
            Err(_) => Ok(false),
        }
    }

    /// Discover all EGO browser profiles, probe `/agent` vs `/app`, read each account's live
    /// models and masked email/hash, merge into the registry under the config lock (preserving
    /// concurrent edits as well as prior identity/mode/models on failed profiles), and persist
    /// when `accounts_path` is configured.
    pub async fn scan_accounts(&self, interactive: bool) -> Result<ScanResult, GeminiError> {
        let profiles = self
            .transport
            .clone()
            .busy_wait_at_most(QUICK_BUSY_WAIT)
            .list_profiles()
            .await?;
        if profiles.is_empty() {
            return Err(GeminiError::NeedsUser(
                "EGO 브라우저에서 프로필을 찾지 못했습니다. EGO 앱이 실행 중인지 확인하세요."
                    .to_string(),
            ));
        }

        let mut scanned: Vec<accounts::ScannedAccount> = Vec::with_capacity(profiles.len());
        let mut known_english: HashMap<String, String> = HashMap::new();
        for (idx, p) in profiles.iter().enumerate() {
            let profile_started_ms = crate::config::now_ms();
            let space_name = space_name_for_profile(&p.id, p.is_default);

            let make_failed = |mode: AccountMode,
                               masked_email: String,
                               email_sha256: String,
                               status: AccountHealth,
                               reason: String| {
                accounts::ScannedAccount {
                    account: GeminiWebAccount {
                        profile_id: p.id.clone(),
                        profile_name: p.name.clone(),
                        is_default_profile: p.is_default,
                        masked_email,
                        email_sha256,
                        mode,
                        enabled: true,
                        priority: idx + 1,
                        status,
                        status_reason: reason,
                        last_checked_ms: profile_started_ms,
                        models: Vec::new(),
                        usage: None,
                    },
                    started_at_ms: Some(profile_started_ms),
                    query_ok: false,
                    mode_quota_ok: false,
                }
            };

            let probe_t = self
                .transport
                .clone()
                .with_space(space_name.clone(), Some(p.id.clone()), AGENT_PATH)
                .probe_page(true)
                .interactive(interactive)
                .busy_wait_at_most(QUICK_BUSY_WAIT);
            let probe_req = WebRequest {
                method: WebMethod::Get,
                path: AGENT_PATH.to_string(),
                headers: vec![("accept", "text/html".to_string())],
                body: None,
                timeout: Some(CONTROL_TIMEOUT),
            };
            let mut probe = probe_t.send(&probe_req).await;
            if matches!(probe, Err(GeminiError::ProfileMismatch))
                && self.close_stale_space(&space_name).await?
            {
                probe = probe_t.send(&probe_req).await;
            }
            let probe_resp = match probe {
                Ok(r) => r,
                Err(e) if is_scan_abort_error(&e) => return Err(e),
                Err(e) => {
                    let (status, reason) = classify_scan_error(&e);
                    scanned.push(make_failed(
                        AccountMode::Agent,
                        String::new(),
                        String::new(),
                        status,
                        reason,
                    ));
                    continue;
                }
            };

            let landed_path = probe_resp
                .landed_path
                .clone()
                .unwrap_or_else(|| AGENT_PATH.to_string());
            let html = match ok_body(probe_resp) {
                Ok(h) => h,
                Err(e) => {
                    let (status, reason) = classify_scan_error(&e);
                    scanned.push(make_failed(
                        AccountMode::Agent,
                        String::new(),
                        String::new(),
                        status,
                        reason,
                    ));
                    continue;
                }
            };
            let page = match parse_page_context(&html) {
                Ok(ctx) => ctx,
                Err(PageError::NotSignedIn) => {
                    scanned.push(make_failed(
                        AccountMode::Agent,
                        String::new(),
                        String::new(),
                        AccountHealth::NeedsLogin,
                        "로그인 필요".to_string(),
                    ));
                    continue;
                }
                Err(PageError::UnknownFormat(what)) => {
                    scanned.push(make_failed(
                        AccountMode::Agent,
                        String::new(),
                        String::new(),
                        AccountHealth::Error,
                        format!("응답 형식 오류({what})"),
                    ));
                    continue;
                }
            };

            let mode = if landed_path == CHAT_PATH || page.agent_disabled {
                AccountMode::Chat
            } else {
                AccountMode::Agent
            };
            let account_t = self
                .transport
                .clone()
                .with_space(space_name, Some(p.id.clone()), mode.page_path())
                .probe_page(false)
                .interactive(interactive)
                .busy_wait_at_most(QUICK_BUSY_WAIT);

            let visit = if mode == AccountMode::Chat && landed_path != CHAT_PATH {
                match self.visit_mode(&account_t, AccountMode::Chat, None).await {
                    Ok(v) => v,
                    Err(e) if is_scan_abort_error(&e) => return Err(e),
                    Err(e) => {
                        let (status, reason) = classify_scan_error(&e);
                        scanned.push(make_failed(
                            mode,
                            page.masked_email,
                            page.email_sha256,
                            status,
                            reason,
                        ));
                        continue;
                    }
                }
            } else {
                Visit { page, mode }
            };

            match self
                .fetch_models_for_scan(&account_t, &visit, &mut known_english)
                .await
            {
                Ok(models) => {
                    let (usage, query_ok, mode_quota_ok) =
                        match self.read_usage_for_visit(&account_t, &visit).await {
                            Ok(interp) => (Some(interp.usage), interp.query_ok, interp.mode_quota_ok),
                            Err(e) if is_scan_abort_error(&e) => return Err(e),
                            Err(e) => {
                                let mut u = AccountUsage::default();
                                u.apply_query_err(format!(
                                    "사용량을 읽지 못함({})",
                                    short_failure_reason(&e)
                                ));
                                (Some(u), false, false)
                            }
                        };
                    let now = crate::config::now_ms();
                    let (status, status_reason) = usage
                        .as_ref()
                        .and_then(|u| u.active_pre_send_limit(mode, None, Effort::Auto, now))
                        .map(|(scope, reset)| {
                            (
                                AccountHealth::RateLimited,
                                format_quota_reached_ko(scope, reset, now),
                            )
                        })
                        .unwrap_or((AccountHealth::Ready, String::new()));
                    scanned.push(accounts::ScannedAccount {
                        account: GeminiWebAccount {
                            profile_id: p.id.clone(),
                            profile_name: p.name.clone(),
                            is_default_profile: p.is_default,
                            masked_email: visit.page.masked_email,
                            email_sha256: visit.page.email_sha256,
                            mode,
                            enabled: true,
                            priority: idx + 1,
                            status,
                            status_reason,
                            last_checked_ms: now,
                            models,
                            usage,
                        },
                        started_at_ms: Some(profile_started_ms),
                        query_ok,
                        mode_quota_ok,
                    });
                }
                Err(e) if is_scan_abort_error(&e) => return Err(e),
                Err(e) => {
                    let (status, reason) = classify_scan_error(&e);
                    scanned.push(make_failed(
                        mode,
                        visit.page.masked_email,
                        visit.page.email_sha256,
                        status,
                        reason,
                    ));
                }
            }
        }

        let registry = match &self.accounts_path {
            Some(path) => AccountsRegistry::merge_scan_at_with_meta(path, scanned)?,
            None => {
                let mut reg = AccountsRegistry::default();
                reg.merge_scan_with_meta(scanned);
                reg
            }
        };
        let total = registry.accounts.len();
        let ready = registry
            .accounts
            .iter()
            .filter(|a| {
                a.status == AccountHealth::Ready
                    || (a.status == AccountHealth::RateLimited
                        && !a.email_sha256.trim().is_empty()
                        && !a.models.is_empty())
            })
            .count();
        let needs_login = registry
            .accounts
            .iter()
            .filter(|a| a.status == AccountHealth::NeedsLogin)
            .count();
        let failed = total.saturating_sub(ready + needs_login);
        Ok(ScanResult {
            registry,
            total,
            ready,
            needs_login,
            failed,
        })
    }

    /// Read live Gemini web usage (`UsagePageQuery` + `VxUbXb`) for one explicit account or all
    /// registered accounts, persisting the updated snapshots atomically into the registry.
    ///
    /// Intentionally includes disabled accounts (`enabled == false`) so users can check whether a
    /// previously exhausted or paused account's quota has reset before re-enabling it.
    pub async fn refresh_usage(
        &self,
        account: Option<&str>,
        interactive: bool,
    ) -> Result<UsageRefreshResult, GeminiError> {
        let selector = account.map(str::trim).filter(|s| !s.is_empty());
        let Some(mut registry) = self.load_registry()? else {
            return Err(no_registry_for_account_err());
        };
        if registry.accounts.is_empty() {
            return Err(no_registry_for_account_err());
        }
        let targets: Vec<GeminiWebAccount> = if let Some(sel) = selector {
            let Some(acc) = registry.resolve(sel) else {
                return Err(account_not_found_err(sel));
            };
            vec![acc.clone()]
        } else {
            registry.accounts.clone()
        };

        let mut updates: Vec<accounts::AccountUsageUpdate> =
            Vec::with_capacity(targets.len());
        let mut raw_results: Vec<(String, bool, Option<String>)> =
            Vec::with_capacity(targets.len());

        for acc in &targets {
            let started_at_ms = crate::config::now_ms();
            if acc.email_sha256.trim().is_empty() {
                if selector.is_none() {
                    continue;
                }
                let msg = "사용량을 읽지 못함(로그인 이메일 미확인)".to_string();
                let mut u = AccountUsage::default();
                u.apply_query_err(msg.clone());
                updates.push(accounts::AccountUsageUpdate {
                    profile_id: acc.profile_id.clone(),
                    usage: u,
                    health: None,
                    started_at_ms,
                    query_ok: false,
                    mode_quota_ok: false,
                });
                raw_results.push((acc.profile_id.clone(), false, Some(msg)));
                continue;
            }
            let t = self
                .transport_for_account(acc, Some(QUICK_BUSY_WAIT))
                .interactive(interactive);
            let visit = match self
                .visit_mode(&t, acc.mode, Some(&acc.email_sha256))
                .await
            {
                Ok(v) => v,
                Err(e) if is_scan_abort_error(&e) => return Err(e),
                Err(e) => {
                    let (health_status, health_reason) = classify_scan_error(&e);
                    let msg = format!("사용량을 읽지 못함({})", short_failure_reason(&e));
                    let mut u = AccountUsage::default();
                    u.apply_query_err(msg.clone());
                    updates.push(accounts::AccountUsageUpdate {
                        profile_id: acc.profile_id.clone(),
                        usage: u,
                        health: Some((health_status, health_reason)),
                        started_at_ms,
                        query_ok: false,
                        mode_quota_ok: false,
                    });
                    raw_results.push((acc.profile_id.clone(), false, Some(msg)));
                    continue;
                }
            };

            match self.read_usage_for_visit(&t, &visit).await {
                Ok(interp) => {
                    let now = crate::config::now_ms();
                    let all_ok = interp.query_ok && interp.mode_quota_ok;
                    let health = if let Some((scope, reset)) =
                        interp
                            .usage
                            .active_pre_send_limit(acc.mode, None, Effort::Auto, now)
                    {
                        Some((
                            AccountHealth::RateLimited,
                            format_quota_reached_ko(scope, reset, now),
                        ))
                    } else if all_ok {
                        Some((AccountHealth::Ready, String::new()))
                    } else {
                        None
                    };
                    let err_msg = if all_ok {
                        None
                    } else {
                        interp.usage.last_error.clone()
                    };
                    updates.push(accounts::AccountUsageUpdate {
                        profile_id: acc.profile_id.clone(),
                        usage: interp.usage,
                        health,
                        started_at_ms,
                        query_ok: interp.query_ok,
                        mode_quota_ok: interp.mode_quota_ok,
                    });
                    raw_results.push((acc.profile_id.clone(), all_ok, err_msg));
                }
                Err(e) if is_scan_abort_error(&e) => return Err(e),
                Err(e) => {
                    let msg = format!("사용량을 읽지 못함({})", short_failure_reason(&e));
                    let mut u = AccountUsage::default();
                    u.apply_query_err(msg.clone());
                    updates.push(accounts::AccountUsageUpdate {
                        profile_id: acc.profile_id.clone(),
                        usage: u,
                        health: None,
                        started_at_ms,
                        query_ok: false,
                        mode_quota_ok: false,
                    });
                    raw_results.push((acc.profile_id.clone(), false, Some(msg)));
                }
            }
        }

        let updated_registry = if updates.is_empty() {
            registry
        } else {
            match &self.accounts_path {
                Some(path) => AccountsRegistry::update_usages_at(path, &updates)?,
                None => {
                    let now = crate::config::now_ms();
                    for update in &updates {
                        registry.apply_usage_update(update.clone(), now);
                    }
                    registry
                }
            }
        };

        let mut results = Vec::with_capacity(raw_results.len());
        let mut updated = 0usize;
        let mut failed = 0usize;
        for (pid, ok, err) in raw_results {
            if let Some(acc) = updated_registry.resolve(&pid) {
                if ok {
                    updated += 1;
                } else {
                    failed += 1;
                }
                results.push(AccountUsageOutcome {
                    account: acc.account_ref(),
                    ok,
                    usage: acc.usage.clone(),
                    error: err,
                });
            }
        }
        Ok(UsageRefreshResult {
            registry: updated_registry,
            total: results.len(),
            updated,
            failed,
            results,
        })
    }
}

/// What a whole turn body said: the answer text, the model name the web itself reported
/// for it (`modelAttributionName`, last one given), and the continuation identifiers, if any.
#[derive(Debug, PartialEq, Eq)]
struct Decoded {
    text: String,
    attribution: Option<String>,
    continuation: Option<ThreadContinuation>,
}

/// Metadata accompanying a turn decode failure so callers can distinguish a deleted/expired
/// continued conversation (no text emitted yet) from mid-stream or general failures.
#[derive(Debug, PartialEq, Eq)]
struct DecodeFailure {
    error: GeminiError,
    had_text: bool,
    had_conversation_id: bool,
    error_codes: Vec<i64>,
    /// Where a turn that waits for the user stands ([`GeminiError::ActionRequired`] only).
    continuation: Option<Box<ThreadContinuation>>,
}

/// The three thread ids as a continuation, when all were given and are usable.
fn continuation_from_ids(
    conversation_id: Option<String>,
    request_id: Option<String>,
    response_id: Option<String>,
) -> Option<ThreadContinuation> {
    let cont = ThreadContinuation {
        conversation_id: conversation_id?,
        parent_request_id: request_id?,
        parent_response_id: response_id?,
    };
    cont.is_valid().then_some(cont)
}

/// The answer of a whole turn body, stopping at the first frame that needs the user
/// (checked before that frame's text is used) or carries an error.
fn decode_turn_with_meta(body: &[u8]) -> Result<Decoded, DecodeFailure> {
    let mut parser = FrameParser::default();
    let mut deltas = DeltaTracker::default();
    let mut attribution = None;
    let mut conversation_id: Option<String> = None;
    let mut request_id: Option<String> = None;
    let mut response_id: Option<String> = None;
    for frame in parser.push(body) {
        let snap = frame_snapshot(&frame);
        if !snap.conversation_id.is_empty() {
            conversation_id = Some(snap.conversation_id.clone());
        }
        if !snap.request_id.is_empty() {
            request_id = Some(snap.request_id.clone());
        }
        if !snap.response_id.is_empty() {
            response_id = Some(snap.response_id.clone());
        }
        if snap.needs_user_action() {
            return Err(DecodeFailure {
                error: GeminiError::ActionRequired,
                had_text: !deltas.sent().is_empty(),
                had_conversation_id: conversation_id.is_some(),
                error_codes: snap.error_codes,
                continuation: continuation_from_ids(conversation_id, request_id, response_id)
                    .map(Box::new),
            });
        }
        if snap.has_error || snap.phase == "FAILED" || snap.phase == "STOPPED" {
            let error = match classify_error_codes(&snap.error_codes) {
                StreamErrorClass::SessionExpired => GeminiError::SessionExpired,
                StreamErrorClass::QuotaExhausted(scope) => GeminiError::QuotaExhausted {
                    scope,
                    reset_at_ms: None,
                    codes: snap.error_codes.clone(),
                },
                StreamErrorClass::Overloaded => GeminiError::Overloaded {
                    codes: snap.error_codes.clone(),
                },
                StreamErrorClass::Upstream => GeminiError::Upstream {
                    status: None,
                    codes: snap.error_codes.clone(),
                },
            };
            return Err(DecodeFailure {
                error,
                had_text: !deltas.sent().is_empty(),
                had_conversation_id: conversation_id.is_some(),
                error_codes: snap.error_codes,
                continuation: None,
            });
        }
        deltas.next(&snap.text);
        if deltas.diverged() {
            return Err(DecodeFailure {
                error: GeminiError::UnknownFormat("누적 응답 본문"),
                had_text: !deltas.sent().is_empty(),
                had_conversation_id: conversation_id.is_some(),
                error_codes: Vec::new(),
                continuation: None,
            });
        }
        if !snap.model_attribution.is_empty() {
            attribution = Some(snap.model_attribution.chars().take(200).collect());
        }
        if snap.phase == "COMPLETED" {
            return Ok(Decoded {
                text: deltas.sent().to_string(),
                attribution,
                continuation: continuation_from_ids(conversation_id, request_id, response_id),
            });
        }
    }
    let error = if parser.failed() {
        GeminiError::UnknownFormat("응답 스트림")
    } else {
        GeminiError::UnknownFormat("완료 없이 끝난 응답")
    };
    Err(DecodeFailure {
        error,
        had_text: !deltas.sent().is_empty(),
        had_conversation_id: conversation_id.is_some(),
        error_codes: Vec::new(),
        continuation: None,
    })
}

#[cfg(test)]
fn decode_turn(body: &[u8]) -> Result<Decoded, GeminiError> {
    decode_turn_with_meta(body).map_err(|f| f.error)
}

/// 「EGO 연결 확인」 (the user's button only): open (or keep) the Gemini page in the
/// user's EGO browser and return the account's live model list. When Gemini is signed out the
/// space is handed to the user to sign in in the visible EGO window
/// ([`GeminiError::NeedsUser`]); a missing `ego-browser` is [`GeminiError::EgoUnavailable`].
/// Pressing the button is the user's approval to take back a space whose control they hold.
pub async fn connect_check() -> Result<Vec<WebModel>, GeminiError> {
    let mut web = GeminiWeb::discover()?;
    web.transport = web.transport.interactive(true);
    web.list_models().await
}

/// Scan all EGO browser profiles and update the Gemini web accounts registry.
pub async fn scan_ego_accounts(interactive: bool) -> Result<ScanResult, GeminiError> {
    GeminiWeb::discover()?.scan_accounts(interactive).await
}

/// Refresh live Gemini web usage across one explicit account or all registered accounts.
pub async fn refresh_ego_usage(
    account: Option<&str>,
    interactive: bool,
) -> Result<UsageRefreshResult, GeminiError> {
    GeminiWeb::discover()?
        .refresh_usage(account, interactive)
        .await
}

#[cfg(test)]
async fn connect_with(transport: EgoTransport) -> Result<Vec<WebModel>, GeminiError> {
    GeminiWeb::with_transport(transport.interactive(true))
        .list_models()
        .await
}

#[cfg(test)]
mod tests {
    use super::super::accounts::{default_accounts_path, hash_email, mask_email};
    use super::super::ego::fake::Fake;
    use super::*;
    use serde_json::json;
    use teamproxy_testkit::{within, NEVER_HAPPENS};

    fn frame(phase: &str, text: &str) -> String {
        json!({"data":{"generate":{"phase":phase,"turn":{"response":{"modelResponses":[{"markdownResponse":text}]}}}}})
            .to_string()
    }

    fn seed_multi_registry(dir: &std::path::Path) -> PathBuf {
        let path = default_accounts_path(dir);
        let reg = AccountsRegistry {
            version: 1,
            accounts: vec![
                GeminiWebAccount {
                    profile_id: "Profile A".to_string(),
                    profile_name: "알파".to_string(),
                    is_default_profile: true,
                    masked_email: mask_email("alpha.one@example.com"),
                    email_sha256: hash_email("alpha.one@example.com"),
                    mode: AccountMode::Agent,
                    enabled: true,
                    priority: 1,
                    status: AccountHealth::Ready,
                    status_reason: String::new(),
                    last_checked_ms: 1_700_000_000_000,
                    models: Vec::new(),
                    usage: None,
                },
                GeminiWebAccount {
                    profile_id: "Profile B".to_string(),
                    profile_name: "베타".to_string(),
                    is_default_profile: false,
                    masked_email: mask_email("beta.two@example.com"),
                    email_sha256: hash_email("beta.two@example.com"),
                    mode: AccountMode::Chat,
                    enabled: true,
                    priority: 2,
                    status: AccountHealth::Ready,
                    status_reason: String::new(),
                    last_checked_ms: 1_700_000_000_000,
                    models: Vec::new(),
                    usage: None,
                },
                GeminiWebAccount {
                    profile_id: "Profile C".to_string(),
                    profile_name: "감마".to_string(),
                    is_default_profile: false,
                    masked_email: mask_email("gamma.three@example.com"),
                    email_sha256: hash_email("gamma.three@example.com"),
                    mode: AccountMode::Chat,
                    enabled: true,
                    priority: 3,
                    status: AccountHealth::Ready,
                    status_reason: String::new(),
                    last_checked_ms: 1_700_000_000_000,
                    models: Vec::new(),
                    usage: None,
                },
            ],
        };
        AccountsRegistry::write(&path, &reg).unwrap();
        path
    }

    #[test]
    fn decode_completes_or_fails_explicitly() {
        let body = format!(
            "[{},{},{}]",
            frame("STREAMING", "He"),
            frame("STREAMING", "Hello"),
            frame("COMPLETED", "Hello!")
        );
        assert_eq!(
            decode_turn(body.as_bytes()).unwrap(),
            Decoded {
                text: "Hello!".into(),
                attribution: None,
                continuation: None,
            },
            "no reported model stays unknown"
        );
        // The model the web reported is kept as reported (last one given).
        let named = |phase: &str, text: &str, by: &str| {
            json!({"data":{"generate":{"phase":phase,"turn":{"response":{"modelAttributionName":by,"modelResponses":[{"markdownResponse":text}]}}}}})
                .to_string()
        };
        let body = format!(
            "[{},{}]",
            named("STREAMING", "a", "3 Flash"),
            named("COMPLETED", "ab", "3 Pro")
        );
        assert_eq!(decode_turn(body.as_bytes()).unwrap().attribution.as_deref(), Some("3 Pro"));
        let action = format!(
            "[{},{}]",
            frame("STREAMING", "ok"),
            frame("REQUIRES_CLIENT_ACTION", "please approve")
        );
        assert_eq!(decode_turn(action.as_bytes()).unwrap_err(), GeminiError::ActionRequired);
        let expired = format!("[{}]", json!({"errors":[{"code":1061,"message":"x"}]}));
        assert_eq!(decode_turn(expired.as_bytes()).unwrap_err(), GeminiError::SessionExpired);
        assert_eq!(
            decode_turn(format!("[{}]", frame("FAILED", "")).as_bytes())
                .unwrap_err()
                .kind(),
            "upstream"
        );
        assert_eq!(decode_turn(b"<html>").unwrap_err().kind(), "unknown_format");
        assert_eq!(
            decode_turn(format!("[{}", frame("STREAMING", "a")).as_bytes()).unwrap_err(),
            GeminiError::UnknownFormat("완료 없이 끝난 응답")
        );
        let rewrite = format!("[{},{}]", frame("STREAMING", "abc"), frame("COMPLETED", "xyz"));
        assert_eq!(
            decode_turn(rewrite.as_bytes()).unwrap_err(),
            GeminiError::UnknownFormat("누적 응답 본문")
        );
    }

    #[test]
    fn models_resolve_by_id_or_unique_title_only() {
        let m = |id: &str, title: &str| WebModel {
            id: id.into(),
            title: title.into(),
            description: String::new(),
            mode_category: None,
        };
        let list = [m("a1", "Fast"), m("b2", "Pro"), m("c3", "pro")];
        assert_eq!(resolve_model(&list, " a1 ").unwrap().id, "a1");
        assert_eq!(resolve_model(&list, "fast").unwrap().id, "a1");
        let err = resolve_model(&list, "Pro").unwrap_err();
        assert_eq!(err.kind(), "model_not_found", "ambiguous title is not guessed");
        assert!(err.to_string().contains("b2 (Pro)"));
    }

    #[tokio::test]
    async fn list_models_reads_the_live_list_without_handing_off() {
        let fake = Fake::new("web");
        let web = GeminiWeb::with_transport(fake.transport.clone());
        let models = within("models", web.list_models()).await.unwrap();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["m-fast", "m-pro"]);
        assert_eq!(models[0].mode_category, Some("MODE_CATEGORY_FAST"));
        let records = fake.records();
        assert_eq!(records.len(), 2, "page, then the model list");
        assert!(records.iter().all(|r| r["intact"] == true && r["input"]["interactive"] == false));
        assert_eq!(records[0]["input"]["path"], "/agent");
    }

    #[tokio::test]
    async fn ask_sends_one_agent_turn_with_the_chosen_model_and_effort() {
        let fake = Fake::new("web");
        let web = GeminiWeb::with_transport(fake.transport.clone());
        let answer = within("ask", web.ask(Some("Pro"), "보고서 써 줘", Effort::DeepThink))
            .await
            .unwrap();
        assert_eq!(answer.mode, AccountMode::Agent);
        assert_eq!(answer.account, None);
        assert_eq!(answer.model.as_ref().map(|m| m.id.as_str()), Some("m-pro"));
        assert_eq!(
            answer.answered_by.as_deref(),
            Some(super::super::ego::fake::FAKE_ATTRIBUTION),
            "who answered is what the web reported, not the requested model"
        );
        assert_eq!(answer.text, "답: 보고서 써 줘 / 모델 m-pro / 생각 THINKING_LEVEL_DEEP_THINK");
        let paths: Vec<String> = fake
            .records()
            .iter()
            .map(|r| r["input"]["path"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(paths.len(), 4, "page, models, xsrf, turn: {paths:?}");
        assert!(paths[3].ends_with("/executeSubscription"));
        let turn = &fake.records()[3]["input"];
        assert_eq!(turn["headers"]["x-framework-xsrf-token"], "xsrf-tok");
        let body: serde_json::Value = serde_json::from_str(turn["body"].as_str().unwrap()).unwrap();
        assert_eq!(body["variables"]["input"]["request"]["isAgentChat"], true);

        // No model: no model-list request, the web's default model.
        let fake = Fake::new("web");
        let web = GeminiWeb::with_transport(fake.transport.clone());
        let answer = within("ask default", web.ask(None, "hi", Effort::Auto)).await.unwrap();
        assert_eq!(answer.mode, AccountMode::Agent);
        assert_eq!(answer.account, None);
        assert_eq!(answer.model, None);
        assert_eq!(answer.text, "답: hi / 모델 - / 생각 -");
        assert_eq!(fake.records().len(), 3);
    }

    #[tokio::test]
    async fn missing_registry_keeps_legacy_mode_and_rejects_explicit_account() {
        let dir = tempfile::tempdir().unwrap();
        let missing_path = default_accounts_path(dir.path());
        let fake = Fake::new("web");
        let web = GeminiWeb::with_transport(fake.transport.clone()).with_accounts_path(missing_path.clone());

        let err = within(
            "explicit account without registry",
            web.ask_with_account(Some("Profile A"), None, "hello", Effort::Auto),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), "account_not_found");
        assert!(fake.records().is_empty(), "never opens browser when registry is missing");

        let res = within("legacy list models", web.list_models_for(None)).await.unwrap();
        assert_eq!(res.mode, AccountMode::Agent);
        assert_eq!(res.account, None);
        assert_eq!(res.models.len(), 2);
        assert!(!missing_path.exists(), "legacy calls never create a registry file");
    }

    #[tokio::test]
    async fn ask_stops_explicitly() {
        let web = |s: &str| (Fake::new(s), s.to_string());
        for (scenario, kind) in [
            ("action", "action_required"),
            ("turnError", "upstream"),
            ("expired", "needs_user"),
            ("agentOff", "needs_user"),
            ("signedOut", "needs_user"),
        ] {
            let (fake, _) = web(scenario);
            let g = GeminiWeb::with_transport(fake.transport.clone());
            let err = within(scenario, g.ask(None, "x", Effort::Auto)).await.unwrap_err();
            assert_eq!(err.kind(), kind, "{scenario}");
            assert!(!err.to_string().contains("SECRET"), "{scenario}");
            assert!(
                !fake.ops().contains(&"handOff".to_string()),
                "{scenario}: background calls never hand off"
            );
        }
        // An unknown model is refused before any turn is sent.
        let fake = Fake::new("web");
        let g = GeminiWeb::with_transport(fake.transport.clone());
        assert_eq!(
            within("unknown", g.ask(Some("nope"), "x", Effort::Auto))
                .await
                .unwrap_err()
                .kind(),
            "model_not_found"
        );
        assert_eq!(fake.records().len(), 2);
        // Empty prompt: no browser run at all.
        let fake = Fake::new("web");
        let g = GeminiWeb::with_transport(fake.transport.clone());
        assert_eq!(g.ask(None, "  ", Effort::Auto).await.unwrap_err().kind(), "invalid_request");
        assert!(fake.records().is_empty());
    }

    #[tokio::test]
    async fn connect_check_is_interactive_and_hands_a_signed_out_space_to_the_user() {
        let fake = Fake::new("web");
        let models = within("connect", connect_with(fake.transport.clone())).await.unwrap();
        assert_eq!(models.len(), 2);
        assert!(fake.records().iter().all(|r| r["input"]["interactive"] == true));

        let fake = Fake::new("signedOut");
        let err = within("connect signed out", connect_with(fake.transport.clone()))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), "needs_user");
        assert!(err.to_string().contains("직접 로그인"));
        assert_eq!(fake.ops(), ["fetch", "handOff"]);
    }

    #[tokio::test]
    async fn connect_without_ego_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let t = EgoTransport::with_binary(dir.path().join("ego-browser"));
        let err = connect_with(t).await.unwrap_err();
        assert_eq!(err, GeminiError::EgoUnavailable);
        assert!(err.to_string().contains(super::super::EGO_INSTALL_URL));
    }

    #[tokio::test]
    async fn scan_discovers_agent_and_chat_profiles_survives_partial_failure_and_preserves_order() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = default_accounts_path(dir.path());

        // Partial failure: Profile B is signed out, while Profile A (agent) and Profile C (chat) succeed.
        let fake_partial = Fake::new("multiScanPartialFail");
        let web_partial = GeminiWeb::with_transport(fake_partial.transport.clone())
            .with_accounts_path(reg_path.clone());
        let partial = within("scan partial", web_partial.scan_accounts(false))
            .await
            .unwrap();
        assert_eq!((partial.total, partial.ready, partial.needs_login, partial.failed), (3, 2, 1, 0));
        assert_eq!(partial.registry.resolve("Profile A").unwrap().mode, AccountMode::Agent);
        assert_eq!(partial.registry.resolve("Profile A").unwrap().status, AccountHealth::Ready);
        assert_eq!(partial.registry.resolve("Profile B").unwrap().status, AccountHealth::NeedsLogin);
        assert_eq!(partial.registry.resolve("Profile C").unwrap().mode, AccountMode::Chat);
        assert_eq!(partial.registry.resolve("Profile C").unwrap().status, AccountHealth::Ready);

        // User disables Profile A and moves Profile C to priority 1 before rescanning.
        AccountsRegistry::set_enabled_at(&reg_path, "Profile A", false).unwrap();
        AccountsRegistry::set_priority_at(&reg_path, "Profile C", 1).unwrap();

        // Rescan with all 3 signed in: zero duplicates, existing priority and enabled preserved.
        let fake_full = Fake::new("multiWeb");
        let web_full = GeminiWeb::with_transport(fake_full.transport.clone())
            .with_accounts_path(reg_path.clone());
        let full = within("scan full", web_full.scan_accounts(false)).await.unwrap();
        assert_eq!((full.total, full.ready, full.needs_login, full.failed), (3, 3, 0, 0));
        let summary: Vec<(&str, AccountMode, usize, bool, usize)> = full
            .registry
            .accounts
            .iter()
            .map(|a| (a.profile_id.as_str(), a.mode, a.priority, a.enabled, a.models.len()))
            .collect();
        assert_eq!(
            summary,
            [
                ("Profile C", AccountMode::Chat, 1, true, 1),
                ("Profile A", AccountMode::Agent, 2, false, 2),
                ("Profile B", AccountMode::Chat, 3, true, 2),
            ]
        );

        // Raw emails and tokens must never appear on disk or in public views.
        let disk = std::fs::read_to_string(&reg_path).unwrap();
        let views = serde_json::to_string(&full.registry.public_views()).unwrap();
        for secret in [
            "alpha.one@example.com",
            "beta.two@example.com",
            "gamma.three@example.com",
            "AT:tok",
            "xsrf-tok",
        ] {
            assert!(!disk.contains(secret), "secret leaked to registry file: {secret}");
            assert!(!views.contains(secret), "secret leaked to public views: {secret}");
        }
        assert!(!views.contains("email_sha256"));
    }

    #[tokio::test]
    async fn routes_agent_and_chat_turns_by_account_and_model() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());

        // Explicit Agent account by profileId ("Profile A"): isAgentChat=true + userSelectedFeatureMode.
        let fake = Fake::new("multiWeb");
        let web = GeminiWeb::with_transport(fake.transport.clone()).with_accounts_path(reg_path.clone());
        let ans_a = within(
            "ask Profile A",
            web.ask_with_account(Some("Profile A"), Some("m-agent"), "에이전트 작업", Effort::Extended),
        )
        .await
        .unwrap();
        assert_eq!(ans_a.mode, AccountMode::Agent);
        assert_eq!(ans_a.account.as_ref().unwrap().profile_id, "Profile A");
        assert_eq!(ans_a.account.as_ref().unwrap().n, 1);
        assert_eq!(ans_a.answered_by.as_deref(), Some(super::super::ego::fake::FAKE_ATTRIBUTION));
        assert!(ans_a.text.contains("답(Profile A): 에이전트 작업 / agent=true / feat=true / 모델 m-agent"), "{}", ans_a.text);

        // Explicit Chat account by 1-based number ("2" -> Profile B): isAgentChat=false, no featureMode.
        let fake_b = Fake::new("multiWeb");
        let web_b = GeminiWeb::with_transport(fake_b.transport.clone()).with_accounts_path(reg_path.clone());
        let ans_b = within(
            "ask #2",
            web_b.ask_with_account(Some("2"), Some("m-chat-only"), "일반 질문", Effort::Auto),
        )
        .await
        .unwrap();
        assert_eq!(ans_b.mode, AccountMode::Chat);
        assert_eq!(ans_b.account.as_ref().unwrap().profile_id, "Profile B");
        assert_eq!(ans_b.account.as_ref().unwrap().n, 2);
        assert!(ans_b.text.contains("답(Profile B): 일반 질문 / agent=false / feat=false / 모델 m-chat-only"), "{}", ans_b.text);
        let turn_b = fake_b.records().into_iter().last().unwrap();
        assert_eq!(turn_b["input"]["pagePath"], "/app");
        assert_eq!(turn_b["input"]["spaceName"], format!("{SPACE_NAME} · Profile B"));

        // Auto-select by requested model: "m-gamma" exists only on Profile C -> skips A & B pre-send, runs on C.
        let fake_auto = Fake::new("multiWeb");
        let web_auto = GeminiWeb::with_transport(fake_auto.transport.clone()).with_accounts_path(reg_path.clone());
        let ans_c = within(
            "auto model routing",
            web_auto.ask_with_account(None, Some("m-gamma"), "감마 요청", Effort::Auto),
        )
        .await
        .unwrap();
        assert_eq!(ans_c.mode, AccountMode::Chat);
        assert_eq!(ans_c.account.as_ref().unwrap().profile_id, "Profile C");
        let turn_count = fake_auto
            .records()
            .iter()
            .filter(|r| r["input"]["path"].as_str().is_some_and(|p| p.ends_with("/executeSubscription")))
            .count();
        assert_eq!(turn_count, 1, "turn sent only once on the matching account");

        // Model absent on every enabled account -> ModelNotFound with union of available models.
        let fake_miss = Fake::new("multiWeb");
        let web_miss = GeminiWeb::with_transport(fake_miss.transport.clone()).with_accounts_path(reg_path);
        let err = within(
            "missing model union",
            web_miss.ask_with_account(None, Some("m-nonexistent"), "hi", Effort::Auto),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), "model_not_found");
        let msg = err.to_string();
        assert!(msg.contains("m-agent") && msg.contains("m-chat-only") && msg.contains("m-gamma"), "{msg}");
    }

    #[tokio::test]
    async fn pre_send_failures_fail_over_to_next_enabled_account() {
        for (scenario, expected_health) in [
            ("multiPreSend429", AccountHealth::RateLimited),
            ("multiPreSendSignedOut", AccountHealth::NeedsLogin),
            ("multiPreSendAccountChanged", AccountHealth::AccountChanged),
            ("multiProfileMismatch", AccountHealth::Error),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let reg_path = seed_multi_registry(dir.path());
            let fake = Fake::new(scenario);
            let web = GeminiWeb::with_transport(fake.transport.clone()).with_accounts_path(reg_path.clone());

            let ans = within(scenario, web.ask_with_account(None, None, "페일오버", Effort::Auto))
                .await
                .unwrap();
            assert_eq!(ans.account.as_ref().unwrap().profile_id, "Profile B", "{scenario}");
            assert_eq!(ans.mode, AccountMode::Chat, "{scenario}");
            assert!(ans.text.contains("답(Profile B): 페일오버"), "{scenario}: {}", ans.text);

            // Best-effort health updated on Profile A without exposing raw email.
            let reloaded = AccountsRegistry::read(&reg_path).unwrap().unwrap();
            assert_eq!(reloaded.resolve("Profile A").unwrap().status, expected_health, "{scenario}");
            let disk = std::fs::read_to_string(&reg_path).unwrap();
            assert!(!disk.contains("changed.other@example.com"));
        }
    }

    #[tokio::test]
    async fn post_send_failures_never_retry_or_fail_over() {
        for (scenario, expected_kind) in [
            ("multiPostSendFail429", "rate_limited"),
            ("multiPostSendFail500", "upstream"),
            ("multiPostSendAction", "action_required"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let reg_path = seed_multi_registry(dir.path());
            let fake = Fake::new(scenario);
            let web = GeminiWeb::with_transport(fake.transport.clone()).with_accounts_path(reg_path);

            let err = within(scenario, web.ask_with_account(None, None, "한 번만", Effort::Auto))
                .await
                .unwrap_err();
            assert_eq!(err.kind(), expected_kind, "{scenario}");
            let records = fake.records();
            let subs: Vec<&str> = records
                .iter()
                .filter(|r| r["input"]["path"].as_str().is_some_and(|p| p.ends_with("/executeSubscription")))
                .map(|r| r["input"]["profileId"].as_str().unwrap_or(""))
                .collect();
            assert_eq!(subs, ["Profile A"], "{scenario}: must never retry or fall over after sending");
            assert!(
                !records.iter().any(|r| r["input"]["profileId"] == "Profile B"),
                "{scenario}: Profile B must never be touched after a sent turn failed"
            );
        }
    }

    #[tokio::test]
    async fn a_failure_says_whether_the_question_may_already_have_been_sent() {
        for (scenario, kind, maybe_sent) in [
            // Cut off once the question was on its way.
            ("multiPostSendFetchFailed", "needs_user", true),
            ("multiPostSendTimeout", "timed_out", true),
            ("multiPostSendNoResult", "needs_user", true),
            ("multiPostSendCutOff", "unknown_format", true),
            ("multiPostSendFail500", "upstream", true),
            ("multiPostSendAction", "action_required", true),
            // Refused by the web, or stopped before the request.
            ("multiPostSendFail429", "rate_limited", false),
            ("multiPostSendQuota1037", "quota_exhausted", false),
            ("multiPostSendOverload1088", "overloaded", false),
            ("multiPostSendSpaceInUse", "needs_user", false),
            ("multiPreRequestTimeout", "timed_out", false),
            ("multiPreRequestHandedOff", "needs_user", false),
            ("multiPreSend429", "rate_limited", false),
            // No proof either way.
            ("multiPostSendError", "needs_user", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let reg_path = seed_multi_registry(dir.path());
            let fake = Fake::new(scenario);
            let web = GeminiWeb::with_transport(fake.transport.clone()).with_accounts_path(reg_path);
            let err = within(
                scenario,
                web.ask_with_account_detailed(Some("Profile A"), None, "한 번만", Effort::Auto),
            )
            .await
            .unwrap_err();
            assert_eq!(err.error.kind(), kind, "{scenario}");
            assert_eq!(err.maybe_sent, maybe_sent, "{scenario}");
            let message = err.message();
            assert!(message.starts_with(&err.error.to_string()), "{scenario}: {message}");
            // A web confirmation already says to look there itself.
            assert_eq!(
                message.contains("이미 Gemini 웹에 전송됐을 수 있습니다"),
                maybe_sent && kind != "action_required",
                "{scenario}: {message}"
            );
        }

        // Turned off right before the question's own run: nothing went out.
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        let fake = Fake::new("multiOk");
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let web = GeminiWeb::with_transport(fake.transport.clone())
            .with_accounts_path(reg_path)
            .with_gate(RunGate::new(move || {
                match runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 | 1 => Ok(()),
                    _ => Err("꺼짐".to_string()),
                }
            }));
        let err = within(
            "gate closes before the turn",
            web.ask_with_account_detailed(Some("Profile A"), None, "질문", Effort::Auto),
        )
        .await
        .unwrap_err();
        assert_eq!((err.error.kind(), err.maybe_sent), ("disabled", false));
        assert_eq!(fake.records().len(), 2, "page and xsrf only");
    }

    /// Whoever stops a task from outside learns exactly whether its question may have gone out:
    /// stopped before the question's own run, that run never starts.
    #[tokio::test]
    async fn a_task_stopped_before_its_question_never_sends_it() {
        for stop_before_question in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let reg_path = seed_multi_registry(dir.path());
            let fake = Fake::new("multiOk");
            let latch = SendLatch::default();
            let stopper = latch.clone();
            let runs = std::sync::atomic::AtomicUsize::new(0);
            let web = GeminiWeb::with_transport(fake.transport.clone())
                .with_accounts_path(reg_path)
                .with_send_latch(latch.clone())
                .with_gate(RunGate::new(move || {
                    // Page, XSRF token, then the question.
                    let run = runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if stop_before_question && run == 2 {
                        assert!(!stopper.stop(), "nothing went out yet");
                    }
                    Ok(())
                }));
            let asked = within(
                "stopped task",
                web.ask_with_account_detailed(Some("Profile A"), None, "질문", Effort::Auto),
            )
            .await;
            let sent = subscription_requests(&fake.records()).len();
            if stop_before_question {
                let err = asked.unwrap_err();
                assert_eq!((err.error.kind(), err.maybe_sent, sent), ("disabled", false, 0));
                assert!(!latch.stop(), "still certain when asked again");
            } else {
                asked.unwrap();
                assert_eq!(sent, 1);
                assert!(latch.stop(), "it may have been sent");
            }
        }
    }

    #[tokio::test]
    async fn an_account_turned_off_while_the_task_was_under_way_is_not_asked() {
        // Turned off during the page visit: auto selection moves on, an explicit account stops.
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        let mut fake = Fake::new("multiOk");
        fake.disable_profile_a_on_path("/agent", &reg_path);
        let web = GeminiWeb::with_transport(fake.transport.clone()).with_accounts_path(reg_path);
        let answer = within("auto", web.ask(None, "질문", Effort::Auto)).await.unwrap();
        assert_eq!(answer.account.unwrap().profile_id, "Profile B");

        // Turned off right before the question itself.
        for selector in [Some("Profile A"), None] {
            let dir = tempfile::tempdir().unwrap();
            let reg_path = seed_multi_registry(dir.path());
            let mut fake = Fake::new("multiOk");
            fake.disable_profile_a_on_path("/graphql/xsrfToken", &reg_path);
            let web = GeminiWeb::with_transport(fake.transport.clone()).with_accounts_path(reg_path);
            let err = within(
                "turned off before the question",
                web.ask_with_account_detailed(selector, None, "질문", Effort::Auto),
            )
            .await
            .unwrap_err();
            assert_eq!(err.error.kind(), "account_disabled", "{selector:?}");
            assert!(!err.maybe_sent);
            assert!(subscription_requests(&fake.records()).is_empty(), "{selector:?}: never sent");
        }
    }

    #[tokio::test]
    async fn a_turn_waiting_for_approval_keeps_its_conversation_for_the_next_question() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        let ask = |scenario: &'static str| {
            let fake = Fake::new(scenario);
            let web = GeminiWeb::with_transport(fake.transport.clone())
                .with_accounts_path(reg_path.clone())
                .with_relay_config_dir(dir.path().to_path_buf());
            async move {
                let out = within(
                    scenario,
                    web.ask_turn_detailed(&TurnRequest {
                        account: None,
                        model: None,
                        prompt: "질문",
                        effort: Effort::Auto,
                        conversation_key: Some("conv-approval"),
                        images: &[],
                    }),
                )
                .await;
                (out, subscription_requests(&fake.records()))
            }
        };
        let (first, _) = ask("multiPostSendAction").await;
        assert_eq!(first.unwrap_err().error, GeminiError::ActionRequired);
        // The user confirms in Gemini web; the same key goes on from there.
        let (second, sent) = ask("multiOk").await;
        assert_eq!(second.unwrap().thread, ThreadKind::Continued);
        assert_eq!(
            sent[0]["identifiers"],
            json!({
                "conversationId": "c_fake_1",
                "parentRequestId": "r_fake_1",
                "parentResponseId": "rc_fake_1",
            })
        );
    }

    #[tokio::test]
    async fn scan_replaces_its_own_space_left_on_the_former_default_profile() {
        let fake = Fake::new("multiStaleDefaultSpace");
        let web = GeminiWeb::with_transport(fake.transport.clone());
        let res = within("scan", web.scan_accounts(false)).await.unwrap();
        assert_eq!(res.registry.resolve("Profile A").unwrap().status, AccountHealth::Ready);
        let records = fake.records();
        let closes: Vec<_> = records.iter().filter(|r| r["input"]["op"] == "closeSpace").collect();
        assert_eq!(closes.len(), 1);
        assert_eq!(closes[0]["input"]["spaceName"], SPACE_NAME);
        assert_eq!(
            closes[0]["input"]["interactive"], false,
            "a space the user holds is never taken back to close it"
        );

        // A space of the user's own is refused by the close and left alone: reported once.
        let fake = Fake::new("multiStaleUserSpace");
        let web = GeminiWeb::with_transport(fake.transport.clone());
        let res = within("scan", web.scan_accounts(true)).await.unwrap();
        let a = res.registry.resolve("Profile A").unwrap();
        assert_eq!((a.status, a.status_reason.as_str()), (AccountHealth::Error, "프로필 불일치"));
        let ops = fake.ops();
        assert_eq!(ops.iter().filter(|o| *o == "closeSpace").count(), 1);
        assert_eq!(res.ready, 2, "the other profiles go on");
    }

    #[tokio::test]
    async fn explicit_profile_mismatch_account_changed_disabled_and_missing_are_refused() {
        // Explicit Profile A with profileMismatch -> fails closed with ProfileMismatch.
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        let fake_mm = Fake::new("multiProfileMismatch");
        let web_mm = GeminiWeb::with_transport(fake_mm.transport.clone()).with_accounts_path(reg_path.clone());
        let err = within(
            "explicit mismatch",
            web_mm.ask_with_account(Some("Profile A"), None, "hi", Effort::Auto),
        )
        .await
        .unwrap_err();
        assert_eq!(err, GeminiError::ProfileMismatch);
        assert_eq!(err.kind(), "profile_mismatch");
        assert!(!fake_mm.records().iter().any(|r| r["input"]["profileId"] == "Profile B"));

        // Explicit Profile A with changed signed-in email -> fails closed with AccountChanged.
        let fake_ch = Fake::new("multiPreSendAccountChanged");
        let web_ch = GeminiWeb::with_transport(fake_ch.transport.clone()).with_accounts_path(reg_path.clone());
        let err = within(
            "explicit account changed",
            web_ch.ask_with_account(Some("Profile A"), None, "hi", Effort::Auto),
        )
        .await
        .unwrap_err();
        assert_eq!(err, GeminiError::AccountChanged);
        assert_eq!(err.kind(), "account_changed");
        assert!(!err.to_string().contains("changed.other@example.com"));
        assert!(!err.to_string().contains("alpha.one@example.com"));

        // Disabled account and missing account are rejected without launching EGO.
        AccountsRegistry::set_enabled_at(&reg_path, "Profile B", false).unwrap();
        let fake_none = Fake::new("multiWeb");
        let web_none = GeminiWeb::with_transport(fake_none.transport.clone()).with_accounts_path(reg_path.clone());
        let err_dis = web_none
            .ask_with_account(Some("Profile B"), None, "hi", Effort::Auto)
            .await
            .unwrap_err();
        assert_eq!(err_dis.kind(), "account_disabled");
        let err_miss = web_none
            .ask_with_account(Some("Profile Z"), None, "hi", Effort::Auto)
            .await
            .unwrap_err();
        assert_eq!(err_miss.kind(), "account_not_found");
        assert!(fake_none.records().is_empty());

        // Disabling all accounts -> NoUsableAccount without launching EGO.
        AccountsRegistry::set_enabled_at(&reg_path, "Profile A", false).unwrap();
        AccountsRegistry::set_enabled_at(&reg_path, "Profile C", false).unwrap();
        let err_all_off = web_none
            .ask_with_account(None, None, "hi", Effort::Auto)
            .await
            .unwrap_err();
        assert_eq!(err_all_off.kind(), "no_usable_account");
        assert!(fake_none.records().is_empty());
    }

    #[tokio::test]
    async fn scan_failure_preserves_sha_and_still_catches_account_change_and_blocks_empty_sha() {
        // Scene 1: a previously verified Agent account fails a rescan (signed out).
        // Its email_sha256, masked_email, mode, and models must be preserved so a subsequent
        // account switch in that profile is still caught as AccountChanged.
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        {
            let mut reg = AccountsRegistry::read(&reg_path).unwrap().unwrap();
            reg.accounts[0].models = vec![
                AccountModelSummary {
                    id: "m-agent".into(),
                    title: "Agent Pro".into(),
                    english_title: Some("Agent Pro".into()),
                    mode_category: Some("MODE_CATEGORY_PRO".into()),
                },
                AccountModelSummary {
                    id: "m-shared".into(),
                    title: "Shared Fast".into(),
                    english_title: Some("Shared Fast".into()),
                    mode_category: Some("MODE_CATEGORY_FAST".into()),
                },
            ];
            AccountsRegistry::write(&reg_path, &reg).unwrap();
        }

        let fake_fail = Fake::new("multiPreSendSignedOut");
        let web_fail = GeminiWeb::with_transport(fake_fail.transport.clone())
            .with_accounts_path(reg_path.clone());
        let res = within("scan failure preserves sha", web_fail.scan_accounts(false))
            .await
            .unwrap();
        let pa = res.registry.resolve("Profile A").unwrap();
        assert_eq!(pa.status, AccountHealth::NeedsLogin);
        assert_eq!(pa.mode, AccountMode::Agent);
        assert_eq!(pa.email_sha256, hash_email("alpha.one@example.com"));
        assert_eq!(pa.masked_email, mask_email("alpha.one@example.com"));
        assert_eq!(pa.models.len(), 2);

        // Sending explicitly to Profile A when a different Google account is signed in
        // still fails closed with AccountChanged.
        let fake_changed = Fake::new("multiPreSendAccountChanged");
        let web_changed = GeminiWeb::with_transport(fake_changed.transport.clone())
            .with_accounts_path(reg_path.clone());
        let err = within(
            "catches account change after failed scan",
            web_changed.ask_with_account(Some("Profile A"), None, "hi", Effort::Auto),
        )
        .await
        .unwrap_err();
        assert_eq!(err, GeminiError::AccountChanged);

        // Scene 2: a brand-new profile that has never had its email verified (empty sha)
        // is refused before EGO is ever opened, and auto-selection skips it cleanly.
        let fresh_dir = tempfile::tempdir().unwrap();
        let fresh_path = default_accounts_path(fresh_dir.path());
        let fake_partial = Fake::new("multiScanPartialFail");
        let web_partial = GeminiWeb::with_transport(fake_partial.transport.clone())
            .with_accounts_path(fresh_path.clone());
        let partial = within("initial partial scan", web_partial.scan_accounts(false))
            .await
            .unwrap();
        assert!(partial.registry.resolve("Profile B").unwrap().email_sha256.is_empty());

        let fake_block = Fake::new("multiWeb");
        let web_block = GeminiWeb::with_transport(fake_block.transport.clone())
            .with_accounts_path(fresh_path.clone());
        let ask_err = web_block
            .ask_with_account(Some("Profile B"), None, "hi", Effort::Auto)
            .await
            .unwrap_err();
        assert_eq!(ask_err.kind(), "needs_user");
        assert!(ask_err.to_string().contains("로그인 이메일 확인"), "{ask_err}");
        let models_err = web_block
            .list_models_for(Some("Profile B"))
            .await
            .unwrap_err();
        assert_eq!(models_err.kind(), "needs_user");
        assert!(models_err.to_string().contains("로그인 이메일 확인"), "{models_err}");
        assert!(
            fake_block.records().is_empty(),
            "unverified empty-sha account must be refused before launching EGO"
        );

        // Auto-selection skips empty-sha Profile B (#1) without opening EGO for it and uses Profile C.
        AccountsRegistry::set_enabled_at(&fresh_path, "Profile A", false).unwrap();
        AccountsRegistry::set_priority_at(&fresh_path, "Profile B", 1).unwrap();
        let fake_auto = Fake::new("multiWeb");
        let web_auto = GeminiWeb::with_transport(fake_auto.transport.clone())
            .with_accounts_path(fresh_path.clone());
        let ans = within(
            "auto skips empty sha",
            web_auto.ask_with_account(None, None, "자동 전송", Effort::Auto),
        )
        .await
        .unwrap();
        assert_eq!(ans.account.as_ref().unwrap().profile_id, "Profile C");
        assert!(
            !fake_auto
                .records()
                .iter()
                .any(|r| r["input"]["profileId"] == "Profile B"),
            "auto failover must skip empty-sha profile without contacting EGO"
        );
        let models_auto = within("auto models skips empty sha", web_auto.list_models_for(None))
            .await
            .unwrap();
        assert_eq!(models_auto.account.as_ref().unwrap().profile_id, "Profile C");
        assert_eq!(
            AccountsRegistry::read(&fresh_path)
                .unwrap()
                .unwrap()
                .resolve("Profile B")
                .unwrap()
                .status,
            AccountHealth::NeedsLogin,
            "skipping empty-sha profile must not clobber its existing NeedsLogin status"
        );
    }

    #[tokio::test]
    async fn scan_aborts_without_saving_when_ego_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        let before = std::fs::read_to_string(&reg_path).unwrap();

        // (a) Another process already holds the EGO machine turn before scan starts.
        let fake_locked = Fake::new("multiWeb");
        let held = fake_locked.hold_machine_turn();
        let web_locked = GeminiWeb::with_transport(
            fake_locked.transport.clone().busy_wait(Some(NEVER_HAPPENS)),
        )
        .with_accounts_path(reg_path.clone());
        let err = within("scan busy on lock", web_locked.scan_accounts(false))
            .await
            .unwrap_err();
        assert_eq!(err, GeminiError::Busy);
        assert!(fake_locked.records().is_empty());
        assert_eq!(std::fs::read_to_string(&reg_path).unwrap(), before);
        drop(held);

        // (b) EGO becomes Busy mid-scan (on Profile B after Profile A was scanned):
        // scan must abort immediately without probing Profile C or writing the registry.
        let fake_mid = Fake::new("multiWeb");
        let web_mid = GeminiWeb::with_transport(
            fake_mid.transport.clone().fail_busy_on_profile("Profile B"),
        )
        .with_accounts_path(reg_path.clone());
        let err = within("scan busy mid-flight", web_mid.scan_accounts(false))
            .await
            .unwrap_err();
        assert_eq!(err, GeminiError::Busy);
        let records = fake_mid.records();
        assert!(records.iter().any(|r| r["input"]["profileId"] == "Profile A"));
        assert!(!records.iter().any(|r| r["input"]["profileId"] == "Profile C"));
        assert_eq!(
            std::fs::read_to_string(&reg_path).unwrap(),
            before,
            "busy scan must never save partial results"
        );
    }

    #[tokio::test]
    async fn scan_preserves_edits_made_while_scan_is_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());

        let mut fake = Fake::new("multiWeb");
        fake.disable_profile_a_when_probing("Profile B", &reg_path);
        let web = GeminiWeb::with_transport(fake.transport.clone())
            .with_accounts_path(reg_path.clone());
        let res = within("scan concurrent edit", web.scan_accounts(false))
            .await
            .unwrap();
        assert!(!res.registry.resolve("Profile A").unwrap().enabled);
        assert!(res.registry.resolve("Profile B").unwrap().enabled);
        assert!(res.registry.resolve("Profile C").unwrap().enabled);

        let reloaded = AccountsRegistry::read(&reg_path).unwrap().unwrap();
        assert!(
            !reloaded.resolve("Profile A").unwrap().enabled,
            "Profile A disabled during scan must survive merge_scan_at"
        );
    }

    #[tokio::test]
    async fn scan_agent_fetch_failure_never_downgrades_agent_to_chat() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        {
            let mut reg = AccountsRegistry::read(&reg_path).unwrap().unwrap();
            reg.accounts[0].models = vec![
                AccountModelSummary {
                    id: "m-agent".into(),
                    title: "Agent Pro".into(),
                    english_title: Some("Agent Pro".into()),
                    mode_category: Some("MODE_CATEGORY_PRO".into()),
                },
                AccountModelSummary {
                    id: "m-shared".into(),
                    title: "Shared Fast".into(),
                    english_title: Some("Shared Fast".into()),
                    mode_category: Some("MODE_CATEGORY_FAST".into()),
                },
            ];
            AccountsRegistry::write(&reg_path, &reg).unwrap();
        }

        let fake = Fake::new("multiScanAgentFetchFailed");
        let web = GeminiWeb::with_transport(fake.transport.clone())
            .with_accounts_path(reg_path.clone());
        let res = within("scan agent fetchFailed", web.scan_accounts(false))
            .await
            .unwrap();
        assert_eq!((res.total, res.ready, res.needs_login, res.failed), (3, 2, 0, 1));
        let pa = res.registry.resolve("Profile A").unwrap();
        assert_eq!(pa.mode, AccountMode::Agent, "transient /agent fetch error must never downgrade to chat");
        assert_eq!(pa.status, AccountHealth::Error);
        assert_eq!(pa.email_sha256, hash_email("alpha.one@example.com"));
        assert_eq!(pa.masked_email, mask_email("alpha.one@example.com"));
        assert_eq!(pa.models.len(), 2);
    }

    #[tokio::test]
    async fn ask_with_account_detailed_carries_mode_and_account_on_post_send_failure() {
        for (scenario, expected_kind) in [
            ("multiPostSendFail429", "rate_limited"),
            ("multiPostSendAction", "action_required"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let reg_path = seed_multi_registry(dir.path());
            let fake = Fake::new(scenario);
            let web = GeminiWeb::with_transport(fake.transport.clone()).with_accounts_path(reg_path);

            let err = within(
                scenario,
                web.ask_with_account_detailed(None, None, "한 번만", Effort::Auto),
            )
            .await
            .unwrap_err();
            assert_eq!(err.error.kind(), expected_kind, "{scenario}");
            assert_eq!(err.mode, Some(AccountMode::Agent), "{scenario}");
            let acc = err.account.as_ref().expect("account ref attached on post-send failure");
            assert_eq!(acc.profile_id, "Profile A", "{scenario}");
            assert_eq!(acc.n, 1, "{scenario}");
        }

        // Explicit account pre-send failure also carries mode + account.
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        let fake_ch = Fake::new("multiPreSendAccountChanged");
        let web_ch = GeminiWeb::with_transport(fake_ch.transport.clone())
            .with_accounts_path(reg_path.clone());
        let ch_err = within(
            "explicit pre-send detailed",
            web_ch.ask_with_account_detailed(Some("Profile A"), None, "hi", Effort::Auto),
        )
        .await
        .unwrap_err();
        assert_eq!(ch_err.error, GeminiError::AccountChanged);
        assert_eq!(ch_err.mode, Some(AccountMode::Agent));
        assert_eq!(ch_err.account.as_ref().unwrap().profile_id, "Profile A");

        // Legacy mode failure carries Some(Agent) and None account.
        let fake_legacy = Fake::new("action");
        let web_legacy = GeminiWeb::with_transport(fake_legacy.transport.clone());
        let leg_err = within(
            "legacy detailed",
            web_legacy.ask_with_account_detailed(None, None, "hi", Effort::Auto),
        )
        .await
        .unwrap_err();
        assert_eq!(leg_err.error, GeminiError::ActionRequired);
        assert_eq!(leg_err.mode, Some(AccountMode::Agent));
        assert_eq!(leg_err.account, None);

        // Errors before account selection carry mode: None and account: None.
        let empty_err = web_ch
            .ask_with_account_detailed(None, None, "   ", Effort::Auto)
            .await
            .unwrap_err();
        assert_eq!((empty_err.error.kind(), empty_err.mode, empty_err.account), ("invalid_request", None, None));
        let miss_err = web_ch
            .ask_with_account_detailed(Some("Profile Z"), None, "hi", Effort::Auto)
            .await
            .unwrap_err();
        assert_eq!((miss_err.error.kind(), miss_err.mode, miss_err.account), ("account_not_found", None, None));
        AccountsRegistry::set_enabled_at(&reg_path, "Profile B", false).unwrap();
        let dis_err = web_ch
            .ask_with_account_detailed(Some("Profile B"), None, "hi", Effort::Auto)
            .await
            .unwrap_err();
        assert_eq!((dis_err.error.kind(), dis_err.mode, dis_err.account), ("account_disabled", None, None));
    }

    #[tokio::test]
    async fn scan_chat_first_profiles_ranks_agent_default_first_and_keeps_user_reorder() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = dir.path().join("teamproxy").join("gemini-web-accounts.json");

        // profiles() returns [Profile B (chat), Profile A (agent, default), Profile C (chat)].
        // First scan must rank agent(default) as #1 so auto selection preserves v2.0.29 agent behavior.
        let fake = Fake::new("multiChatFirstProfiles");
        let web = GeminiWeb::with_transport(fake.transport.clone()).with_accounts_path(reg_path.clone());
        let first = within("chat-first scan", web.scan_accounts(false)).await.unwrap();
        let ids: Vec<(&str, usize, AccountMode)> = first
            .registry
            .accounts
            .iter()
            .map(|a| (a.profile_id.as_str(), a.priority, a.mode))
            .collect();
        assert_eq!(
            ids,
            [
                ("Profile A", 1, AccountMode::Agent),
                ("Profile B", 2, AccountMode::Chat),
                ("Profile C", 3, AccountMode::Chat),
            ]
        );

        let auto_ans = within("auto picks agent #1", web.ask_with_account(None, None, "8x7", Effort::Auto))
            .await
            .unwrap();
        assert_eq!(auto_ans.mode, AccountMode::Agent);
        assert_eq!(auto_ans.account.as_ref().unwrap().profile_id, "Profile A");

        // User explicitly promotes Profile B (chat) to #1; re-scan must preserve user's priority.
        AccountsRegistry::set_priority_at(&reg_path, "Profile B", 1).unwrap();
        let second = within("rescan keeps user priority", web.scan_accounts(false)).await.unwrap();
        let after_ids: Vec<(&str, usize)> = second
            .registry
            .accounts
            .iter()
            .map(|a| (a.profile_id.as_str(), a.priority))
            .collect();
        assert_eq!(after_ids, [("Profile B", 1), ("Profile A", 2), ("Profile C", 3)]);
    }

    #[tokio::test]
    async fn scan_reads_english_model_titles_via_en_locale_and_falls_back_when_en_fails() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = default_accounts_path(dir.path());

        let fake = Fake::new("multiLocalizedModels");
        let web = GeminiWeb::with_transport(fake.transport.clone()).with_accounts_path(reg_path.clone());
        let res = within("localized scan", web.scan_accounts(false)).await.unwrap();
        let pa = res.registry.resolve("Profile A").unwrap();
        let summary: Vec<(&str, &str, Option<&str>)> = pa
            .models
            .iter()
            .map(|m| (m.id.as_str(), m.title.as_str(), m.english_title.as_deref()))
            .collect();
        assert_eq!(
            summary,
            [
                ("m-auto", "자동 모드", Some("Auto")),
                ("m-hydro", "4 Hydrogen", Some("4 Hydrogen")),
                ("m-neon", "Neon", Some("Neon")),
                ("m-carbon", "카본", Some("Carbon")),
            ]
        );
        let records = fake.records();
        let en_fetches: Vec<&serde_json::Value> = records
            .iter()
            .filter(|r| {
                r["input"]["path"]
                    .as_str()
                    .is_some_and(|p| p.contains("/data/batchexecute?") && p.contains("hl=en"))
            })
            .collect();
        assert_eq!(
            en_fetches.len(),
            1,
            "same model ids across profiles only need one hl=en RPC call"
        );
        assert!(records.iter().all(|r| r["intact"] == true));

        // If the extra hl=en call fails, scan still succeeds with localized titles and english_title=None.
        let dir2 = tempfile::tempdir().unwrap();
        let reg_path2 = default_accounts_path(dir2.path());
        let fake_fail = Fake::new("multiLocalizedEnFail");
        let web_fail = GeminiWeb::with_transport(fake_fail.transport.clone())
            .with_accounts_path(reg_path2);
        let res2 = within("localized en-fail scan", web_fail.scan_accounts(false))
            .await
            .unwrap();
        let pa2 = res2.registry.resolve("Profile A").unwrap();
        assert_eq!(pa2.status, AccountHealth::Ready);
        assert_eq!(pa2.models.len(), 4);
        assert!(pa2.models.iter().all(|m| m.english_title.is_none()));
        assert_eq!(pa2.models[3].title, "카본");
    }

    fn subscription_requests(records: &[serde_json::Value]) -> Vec<serde_json::Value> {
        records
            .iter()
            .filter(|r| {
                r["input"]["path"]
                    .as_str()
                    .is_some_and(|p| p.ends_with("/executeSubscription"))
            })
            .map(|r| {
                let body: serde_json::Value =
                    serde_json::from_str(r["input"]["body"].as_str().unwrap()).unwrap();
                body["variables"]["input"]["request"].clone()
            })
            .collect()
    }

    #[tokio::test]
    async fn conversation_key_continues_thread_across_turns_and_persists_safe_state() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        let state_dir = relay::relay_state_dir(dir.path());

        // Seed an old-schema session state file (no `thread` field) to verify lossless preservation.
        let safe_key = relay::normalize_conversation_key("Conv-Alpha-01").unwrap();
        let state_path = relay::session_state_path(&state_dir, &safe_key);
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(
            &state_path,
            r#"{"enabled":true,"account":"Profile A","model":"m-agent","effort":"high","updatedAtMs":100}"#,
        )
        .unwrap();

        let fake = Fake::new("multiWeb");
        let web = GeminiWeb::with_transport(fake.transport.clone())
            .with_accounts_path(reg_path.clone())
            .with_relay_config_dir(dir.path().to_path_buf());

        // Turn 1: starts a new thread and persists the continuation tuple while keeping relay fields.
        let ans1 = within(
            "turn 1",
            web.ask_turn_detailed(&TurnRequest {
                account: None,
                model: Some("m-agent"),
                prompt: "첫 질문",
                effort: Effort::Extended,
                conversation_key: Some("Conv-Alpha-01"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans1.thread, ThreadKind::New);
        assert_eq!(ans1.thread_reason, None);
        assert_eq!(ans1.account.as_ref().unwrap().profile_id, "Profile A");

        let persisted1 = relay::read_session_state(&state_dir, "Conv-Alpha-01")
            .unwrap()
            .expect("session state written");
        assert!(persisted1.enabled);
        assert_eq!(persisted1.account.as_deref(), Some("Profile A"));
        assert_eq!(persisted1.model.as_deref(), Some("m-agent"));
        assert_eq!(persisted1.effort.as_deref(), Some("high"));
        let thread1 = persisted1.thread.clone().expect("thread saved after turn 1");
        assert_eq!(thread1.account_profile_id.as_deref(), Some("Profile A"));
        assert_eq!(
            thread1.account_email_sha256.as_deref(),
            Some(hash_email("alpha.one@example.com").as_str())
        );

        let disk = std::fs::read_to_string(&state_path).unwrap();
        assert!(disk.contains("accountEmailSha256"), "{disk}");
        for forbidden in ["alpha.one@example.com", "첫 질문", "답(Profile A)"] {
            assert!(!disk.contains(forbidden), "leaked `{forbidden}` into state file: {disk}");
        }

        // Turn 2: continues the exact same thread using Turn 1's identifiers.
        let ans2 = within(
            "turn 2",
            web.ask_turn_detailed(&TurnRequest {
                account: None,
                model: Some("m-agent"),
                prompt: "이어서 질문",
                effort: Effort::Extended,
                conversation_key: Some("Conv-Alpha-01"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans2.thread, ThreadKind::Continued);
        assert_eq!(ans2.thread_reason, None);
        assert_eq!(ans2.account.as_ref().unwrap().profile_id, "Profile A");

        let subs = subscription_requests(&fake.records());
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0]["identifiers"], json!({}));
        assert_eq!(
            subs[1]["identifiers"],
            json!({
                "conversationId": thread1.conversation_id,
                "parentRequestId": thread1.parent_request_id,
                "parentResponseId": thread1.parent_response_id,
            })
        );

        let persisted2 = relay::read_session_state(&state_dir, "Conv-Alpha-01")
            .unwrap()
            .unwrap();
        let thread2 = persisted2.thread.expect("thread updated after turn 2");
        assert_eq!(thread2.conversation_id, thread1.conversation_id);
        assert_ne!(thread2.parent_request_id, thread1.parent_request_id);
        assert_ne!(thread2.parent_response_id, thread1.parent_response_id);

        // Corrupt state JSON must fail closed before launching EGO and never be overwritten.
        let bad_dir = tempfile::tempdir().unwrap();
        let bad_state_dir = relay::relay_state_dir(bad_dir.path());
        std::fs::create_dir_all(&bad_state_dir).unwrap();
        let bad_path = relay::session_state_path(&bad_state_dir, "broken-key");
        std::fs::write(&bad_path, "{broken json").unwrap();
        let fake_bad = Fake::new("multiWeb");
        let web_bad = GeminiWeb::with_transport(fake_bad.transport.clone())
            .with_accounts_path(reg_path)
            .with_relay_config_dir(bad_dir.path().to_path_buf());
        let err = web_bad
            .ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "질문",
                effort: Effort::Auto,
                conversation_key: Some("broken-key"),
                images: &[],
            })
            .await
            .unwrap_err();
        assert_eq!(err.error.kind(), "needs_user");
        assert!(fake_bad.records().is_empty(), "never starts EGO on broken state JSON");
        assert_eq!(std::fs::read_to_string(&bad_path).unwrap(), "{broken json");
    }

    #[tokio::test]
    async fn without_conversation_key_always_starts_new_thread() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        let state_dir = relay::relay_state_dir(dir.path());
        let fake = Fake::new("multiWeb");
        let web = GeminiWeb::with_transport(fake.transport.clone())
            .with_accounts_path(reg_path)
            .with_relay_config_dir(dir.path().to_path_buf());

        for (label, key) in [("none-1", None), ("none-2", None), ("blank", Some("   "))] {
            let ans = within(
                label,
                web.ask_turn_detailed(&TurnRequest {
                    account: None,
                    model: None,
                    prompt: "독립 질문",
                    effort: Effort::Auto,
                    conversation_key: key,
                    images: &[],
                }),
            )
            .await
            .unwrap();
            assert_eq!(ans.thread, ThreadKind::New, "{label}");
            assert_eq!(ans.thread_reason, None, "{label}");
        }

        let subs = subscription_requests(&fake.records());
        assert_eq!(subs.len(), 3);
        for req in subs {
            assert_eq!(req["identifiers"], json!({}));
        }
        assert!(
            !state_dir.exists(),
            "missing/blank conversation_key must never create any relay state files"
        );
    }

    #[tokio::test]
    async fn relay_new_resets_thread_while_keeping_relay_settings() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        let state_dir = relay::relay_state_dir(dir.path());
        let default_path = relay::relay_default_path(dir.path());

        relay::set_session_on_with(
            &state_dir,
            "conv-reset",
            Some("Profile A".to_string()),
            Some("m-agent".to_string()),
            Some("high".to_string()),
            100,
        )
        .unwrap();

        let fake = Fake::new("multiWeb");
        let web = GeminiWeb::with_transport(fake.transport.clone())
            .with_accounts_path(reg_path)
            .with_relay_config_dir(dir.path().to_path_buf());

        let ans1 = within(
            "before reset",
            web.ask_turn_detailed(&TurnRequest {
                account: None,
                model: Some("m-agent"),
                prompt: "첫 턴",
                effort: Effort::Extended,
                conversation_key: Some("conv-reset"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans1.thread, ThreadKind::New);
        let thread1 = relay::read_session_state(&state_dir, "conv-reset")
            .unwrap()
            .unwrap()
            .thread
            .expect("thread saved");

        let (_, cleared, after_clear) = relay::clear_session_thread_with(
            &state_dir,
            Some(&default_path),
            "conv-reset",
            200,
        )
        .unwrap();
        assert!(cleared);
        assert!(after_clear.enabled);
        assert_eq!(after_clear.account.as_deref(), Some("Profile A"));
        assert_eq!(after_clear.model.as_deref(), Some("m-agent"));
        assert_eq!(after_clear.effort.as_deref(), Some("high"));
        assert_eq!(after_clear.thread, None);

        let ans2 = within(
            "after reset",
            web.ask_turn_detailed(&TurnRequest {
                account: None,
                model: Some("m-agent"),
                prompt: "새 대화 턴",
                effort: Effort::Extended,
                conversation_key: Some("conv-reset"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans2.thread, ThreadKind::New);
        assert_eq!(ans2.thread_reason, None);

        let subs = subscription_requests(&fake.records());
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0]["identifiers"], json!({}));
        assert_eq!(subs[1]["identifiers"], json!({}));

        let after_turn2 = relay::read_session_state(&state_dir, "conv-reset")
            .unwrap()
            .unwrap();
        assert!(after_turn2.enabled);
        assert_eq!(after_turn2.account.as_deref(), Some("Profile A"));
        assert_eq!(after_turn2.model.as_deref(), Some("m-agent"));
        assert_eq!(after_turn2.effort.as_deref(), Some("high"));
        let thread2 = after_turn2.thread.expect("new thread saved");
        assert_ne!(thread2.conversation_id, thread1.conversation_id);
    }

    #[tokio::test]
    async fn changing_model_and_effort_continues_same_thread() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        let fake = Fake::new("multiWeb");
        let web = GeminiWeb::with_transport(fake.transport.clone())
            .with_accounts_path(reg_path)
            .with_relay_config_dir(dir.path().to_path_buf());

        let ans1 = within(
            "turn 1 model A auto",
            web.ask_turn_detailed(&TurnRequest {
                account: None,
                model: Some("m-agent"),
                prompt: "모델 A로 시작",
                effort: Effort::Auto,
                conversation_key: Some("conv-switch-model"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans1.thread, ThreadKind::New);
        assert_eq!(ans1.account.as_ref().unwrap().profile_id, "Profile A");
        let saved1 = relay::read_session_state(&relay::relay_state_dir(dir.path()), "conv-switch-model")
            .unwrap()
            .unwrap()
            .thread
            .unwrap();

        let ans2 = within(
            "turn 2 model B deep",
            web.ask_turn_detailed(&TurnRequest {
                account: None,
                model: Some("m-shared"),
                prompt: "모델 B + DeepThink로 이어서",
                effort: Effort::DeepThink,
                conversation_key: Some("conv-switch-model"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans2.thread, ThreadKind::Continued);
        assert_eq!(ans2.thread_reason, None);
        assert_eq!(ans2.account.as_ref().unwrap().profile_id, "Profile A");
        assert_eq!(ans2.model.as_ref().map(|m| m.id.as_str()), Some("m-shared"));

        let subs = subscription_requests(&fake.records());
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[1]["requestedModeId"], "m-shared");
        assert_eq!(subs[1]["requestedThinkingLevel"], "THINKING_LEVEL_DEEP_THINK");
        assert_eq!(
            subs[1]["identifiers"],
            json!({
                "conversationId": saved1.conversation_id,
                "parentRequestId": saved1.parent_request_id,
                "parentResponseId": saved1.parent_response_id,
            })
        );

        // Explicit request targeting a different account starts a new thread with a clear reason.
        let ans3 = within(
            "explicit different account",
            web.ask_turn_detailed(&TurnRequest {
                account: Some("Profile B"),
                model: Some("m-shared"),
                prompt: "다른 계정으로",
                effort: Effort::Auto,
                conversation_key: Some("conv-switch-model"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans3.thread, ThreadKind::New);
        assert_eq!(ans3.account.as_ref().unwrap().profile_id, "Profile B");
        let reason3 = ans3.thread_reason.as_deref().unwrap_or("");
        assert!(reason3.contains("앞 대화를 이어 가지 못"), "{reason3}");
        assert!(reason3.contains("지정한 계정이 이전 대화 계정과 다름"), "{reason3}");
        let subs_after = subscription_requests(&fake.records());
        assert_eq!(subs_after[2]["identifiers"], json!({}));
    }

    #[tokio::test]
    async fn pinned_account_pre_send_failure_fails_over_to_next_account_new_thread_with_reason() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        let state_dir = relay::relay_state_dir(dir.path());

        // Turn 1 pins the conversation to Profile A.
        let fake1 = Fake::new("multiWeb");
        let web1 = GeminiWeb::with_transport(fake1.transport.clone())
            .with_accounts_path(reg_path.clone())
            .with_relay_config_dir(dir.path().to_path_buf());
        let ans1 = within(
            "pin Profile A",
            web1.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "첫 질문",
                effort: Effort::Auto,
                conversation_key: Some("conv-pin-failover"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans1.account.as_ref().unwrap().profile_id, "Profile A");
        assert_eq!(ans1.thread, ThreadKind::New);

        // Turn 2: Profile A fails pre-send with 429 -> fails over to Profile B with a fresh thread.
        let fake2 = Fake::new("multiPreSend429");
        let web2 = GeminiWeb::with_transport(fake2.transport.clone())
            .with_accounts_path(reg_path.clone())
            .with_relay_config_dir(dir.path().to_path_buf());
        let ans2 = within(
            "pinned pre-send 429 failover",
            web2.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "둘째 질문",
                effort: Effort::Auto,
                conversation_key: Some("conv-pin-failover"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans2.account.as_ref().unwrap().profile_id, "Profile B");
        assert_eq!(ans2.thread, ThreadKind::New);
        let reason2 = ans2.thread_reason.as_deref().unwrap_or("");
        assert!(reason2.contains("앞 대화를 이어 가지 못"), "{reason2}");
        assert!(reason2.contains("요청 한도(429)"), "{reason2}");
        assert!(reason2.contains("다음 계정의 새 대화로 시작"), "{reason2}");

        let subs2 = subscription_requests(&fake2.records());
        assert_eq!(subs2.len(), 1);
        assert_eq!(subs2[0]["identifiers"], json!({}));

        let state2 = relay::read_session_state(&state_dir, "conv-pin-failover")
            .unwrap()
            .unwrap();
        let thread2 = state2.thread.expect("thread rebound to Profile B");
        assert_eq!(thread2.account_profile_id.as_deref(), Some("Profile B"));
        assert_eq!(
            thread2.account_email_sha256.as_deref(),
            Some(hash_email("beta.two@example.com").as_str())
        );

        // Turn 3: Pinned Profile B is disabled -> falls over to Profile A (or enabled next) as a new thread.
        AccountsRegistry::set_enabled_at(&reg_path, "Profile B", false).unwrap();
        let fake3 = Fake::new("multiWeb");
        let web3 = GeminiWeb::with_transport(fake3.transport.clone())
            .with_accounts_path(reg_path.clone())
            .with_relay_config_dir(dir.path().to_path_buf());
        let ans3 = within(
            "pinned account disabled",
            web3.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "셋째 질문",
                effort: Effort::Auto,
                conversation_key: Some("conv-pin-failover"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans3.account.as_ref().unwrap().profile_id, "Profile A");
        assert_eq!(ans3.thread, ThreadKind::New);
        let reason3 = ans3.thread_reason.as_deref().unwrap_or("");
        assert!(reason3.contains("앞 대화를 이어 가지 못"), "{reason3}");
        assert!(reason3.contains("이전 대화 계정이 꺼져 있음"), "{reason3}");
        assert!(
            !fake3
                .records()
                .iter()
                .any(|r| r["input"]["profileId"] == "Profile B"),
            "disabled pinned account must never be contacted"
        );
        let subs3 = subscription_requests(&fake3.records());
        assert_eq!(subs3.len(), 1);
        assert_eq!(subs3[0]["identifiers"], json!({}));

        // Turn 4: Pinned account removed from registry -> new thread with missing-account reason.
        relay::save_session_thread_with(
            &state_dir,
            "conv-pin-failover",
            Some(RelayThreadState {
                account_profile_id: Some("Profile Gone".to_string()),
                account_email_sha256: None,
                conversation_id: "c_gone".to_string(),
                parent_request_id: "r_gone".to_string(),
                parent_response_id: "rc_gone".to_string(),
                updated_at_ms: 500,
            }),
            500,
        )
        .unwrap();
        let fake4 = Fake::new("multiWeb");
        let web4 = GeminiWeb::with_transport(fake4.transport.clone())
            .with_accounts_path(reg_path)
            .with_relay_config_dir(dir.path().to_path_buf());
        let ans4 = within(
            "pinned account removed",
            web4.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "넷째 질문",
                effort: Effort::Auto,
                conversation_key: Some("conv-pin-failover"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans4.thread, ThreadKind::New);
        let reason4 = ans4.thread_reason.as_deref().unwrap_or("");
        assert!(reason4.contains("이전 대화 계정이 등록 목록에 없음"), "{reason4}");
    }

    #[tokio::test]
    async fn thread_not_found_starts_new_thread_once_and_fresh_turn_never_retries() {
        for scenario in ["threadNotFound", "threadNotFoundCode5", "threadNotFound404"] {
            let dir = tempfile::tempdir().unwrap();
            let state_dir = relay::relay_state_dir(dir.path());
            relay::save_session_thread_with(
                &state_dir,
                "conv-stale",
                Some(RelayThreadState {
                    account_profile_id: None,
                    account_email_sha256: None,
                    conversation_id: "c_old".to_string(),
                    parent_request_id: "r_old".to_string(),
                    parent_response_id: "rc_old".to_string(),
                    updated_at_ms: 100,
                }),
                100,
            )
            .unwrap();

            let fake = Fake::new(scenario);
            let web = GeminiWeb::with_transport(fake.transport.clone())
                .with_relay_config_dir(dir.path().to_path_buf());
            let ans = within(
                scenario,
                web.ask_turn_detailed(&TurnRequest {
                    account: None,
                    model: None,
                    prompt: "이어서 답해 줘",
                    effort: Effort::Auto,
                    conversation_key: Some("conv-stale"),
                    images: &[],
                }),
            )
            .await
            .unwrap();

            assert_eq!(ans.thread, ThreadKind::New, "{scenario}");
            let reason = ans.thread_reason.as_deref().unwrap_or("");
            assert!(reason.contains("앞 대화를 이어 가지 못"), "{scenario}: {reason}");
            assert!(reason.contains("삭제됐거나 만료"), "{scenario}: {reason}");

            let subs = subscription_requests(&fake.records());
            assert_eq!(subs.len(), 2, "{scenario}: continued attempt + single fresh fallback");
            assert_eq!(subs[0]["identifiers"]["conversationId"], "c_old", "{scenario}");
            assert_eq!(subs[1]["identifiers"], json!({}), "{scenario}");

            let saved = relay::read_session_state(&state_dir, "conv-stale")
                .unwrap()
                .unwrap()
                .thread
                .expect("fresh thread persisted");
            assert_ne!(saved.conversation_id, "c_old", "{scenario}");
        }

        // Multi-account thread-not-found stays on the same pinned account and retries fresh once.
        let multi_dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(multi_dir.path());
        let multi_state_dir = relay::relay_state_dir(multi_dir.path());
        relay::save_session_thread_with(
            &multi_state_dir,
            "conv-multi-stale",
            Some(RelayThreadState {
                account_profile_id: Some("Profile A".to_string()),
                account_email_sha256: Some(hash_email("alpha.one@example.com")),
                conversation_id: "c_deleted".to_string(),
                parent_request_id: "r_deleted".to_string(),
                parent_response_id: "rc_deleted".to_string(),
                updated_at_ms: 100,
            }),
            100,
        )
        .unwrap();
        let fake_multi = Fake::new("multiThreadNotFound");
        let web_multi = GeminiWeb::with_transport(fake_multi.transport.clone())
            .with_accounts_path(reg_path)
            .with_relay_config_dir(multi_dir.path().to_path_buf());
        let ans_multi = within(
            "multi thread not found",
            web_multi.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "계속",
                effort: Effort::Auto,
                conversation_key: Some("conv-multi-stale"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans_multi.thread, ThreadKind::New);
        assert_eq!(ans_multi.account.as_ref().unwrap().profile_id, "Profile A");
        assert!(ans_multi.thread_reason.as_deref().unwrap_or("").contains("삭제됐거나 만료"));
        assert_eq!(subscription_requests(&fake_multi.records()).len(), 2);

        // Code 13 + empty cid whose fresh retry ALSO fails (transient outage) must NOT wipe
        // the saved thread tuple on disk.
        let transient_dir = tempfile::tempdir().unwrap();
        let transient_state_dir = relay::relay_state_dir(transient_dir.path());
        relay::save_session_thread_with(
            &transient_state_dir,
            "conv-transient-13",
            Some(RelayThreadState {
                account_profile_id: None,
                account_email_sha256: None,
                conversation_id: "c_keep_on_outage".to_string(),
                parent_request_id: "r_keep_on_outage".to_string(),
                parent_response_id: "rc_keep_on_outage".to_string(),
                updated_at_ms: 100,
            }),
            100,
        )
        .unwrap();
        let fake_transient = Fake::new("threadCode13ThenFail500");
        let web_transient = GeminiWeb::with_transport(fake_transient.transport.clone())
            .with_relay_config_dir(transient_dir.path().to_path_buf());
        let err_transient = within(
            "code 13 then 500 preserves saved thread",
            web_transient.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "일시 장애",
                effort: Effort::Auto,
                conversation_key: Some("conv-transient-13"),
                images: &[],
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err_transient.error.kind(), "upstream");
        let still_saved = relay::read_session_state(&transient_state_dir, "conv-transient-13")
            .unwrap()
            .and_then(|s| s.thread)
            .expect("saved thread must stay intact when code 13 retry also fails");
        assert_eq!(still_saved.conversation_id, "c_keep_on_outage");

        // Fresh turn with code 13 + empty conversationId must NEVER retry (executeSubscription called once).
        let fresh_dir = tempfile::tempdir().unwrap();
        let fake_fresh = Fake::new("freshCode13Fail");
        let web_fresh = GeminiWeb::with_transport(fake_fresh.transport.clone())
            .with_relay_config_dir(fresh_dir.path().to_path_buf());
        let err = within(
            "fresh code 13 never retries",
            web_fresh.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "새 대화인데 13 오류",
                effort: Effort::Auto,
                conversation_key: Some("conv-fresh-13"),
                images: &[],
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.error.kind(), "upstream");
        assert_eq!(
            subscription_requests(&fake_fresh.records()).len(),
            1,
            "fresh turn must never retry"
        );

        // Partial text emitted before a code-5/13 error is never classified as thread-not-found.
        let partial_body = format!(
            "[{},{}]",
            frame("STREAMING", "이미 일부 출력됨"),
            json!({"data":{"generate":{"phase":"FAILED","conversationId":"","error":{"code":13}}}})
        );
        let partial_err = decode_turn_with_meta(partial_body.as_bytes()).unwrap_err();
        assert!(partial_err.had_text);
        assert!(classify_thread_not_found_failure(&partial_err).is_none());
    }

    #[tokio::test]
    async fn post_answer_save_failure_keeps_answer_and_concurrent_relay_new_is_not_revived() {
        // 1) Finding 2: if persisting the updated thread fails after Gemini already answered
        //    (e.g. state file became broken mid-turn), return the answer intact with a save note
        //    instead of discarding the text.
        let corrupt_dir = tempfile::tempdir().unwrap();
        let corrupt_state_dir = relay::relay_state_dir(corrupt_dir.path());
        let fake_corrupt = Fake::new("web");
        let web_seed = GeminiWeb::with_transport(fake_corrupt.transport.clone())
            .with_relay_config_dir(corrupt_dir.path().to_path_buf());
        let seed_ans = within(
            "seed turn before mid-turn corruption",
            web_seed.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "첫 턴",
                effort: Effort::Auto,
                conversation_key: Some("conv-save-err"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(seed_ans.thread, ThreadKind::New);
        assert!(relay::read_session_state(&corrupt_state_dir, "conv-save-err")
            .unwrap()
            .and_then(|s| s.thread)
            .is_some());

        let mut fake_mid_corrupt = Fake::new("web");
        fake_mid_corrupt.mutate_session_on_turn("corrupt", corrupt_dir.path(), "conv-save-err");
        let web_corrupt = GeminiWeb::with_transport(fake_mid_corrupt.transport.clone())
            .with_relay_config_dir(corrupt_dir.path().to_path_buf());
        let ans_corrupt = within(
            "turn with mid-turn state corruption keeps answer",
            web_corrupt.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "둘째 턴 답은 잃지 말 것",
                effort: Effort::Auto,
                conversation_key: Some("conv-save-err"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans_corrupt.thread, ThreadKind::Continued);
        assert!(ans_corrupt.text.contains("둘째 턴 답은 잃지 말 것"), "{}", ans_corrupt.text);
        let save_note = ans_corrupt
            .thread_reason
            .as_deref()
            .expect("must warn that saving next-turn thread failed");
        assert!(save_note.contains("다음 턴 이어 쓰기 저장 실패"), "{save_note}");

        // 2) Finding 5: if `relay new` clears the thread while Turn 2 is in flight, Turn 2 still
        //    returns its answer but must NOT revive the cleared thread; Turn 3 starts fresh.
        let race_dir = tempfile::tempdir().unwrap();
        let race_state_dir = relay::relay_state_dir(race_dir.path());
        let fake1 = Fake::new("web");
        let web1 = GeminiWeb::with_transport(fake1.transport.clone())
            .with_relay_config_dir(race_dir.path().to_path_buf());
        let race_t1 = within(
            "race turn 1",
            web1.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "앞 대화 시작",
                effort: Effort::Auto,
                conversation_key: Some("conv-race-new"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(race_t1.thread, ThreadKind::New);
        let thread1 = relay::read_session_state(&race_state_dir, "conv-race-new")
            .unwrap()
            .and_then(|s| s.thread)
            .expect("thread saved after turn 1");

        let mut fake2 = Fake::new("web");
        fake2.mutate_session_on_turn("clear", race_dir.path(), "conv-race-new");
        let web2 = GeminiWeb::with_transport(fake2.transport.clone())
            .with_relay_config_dir(race_dir.path().to_path_buf());
        let race_t2 = within(
            "race turn 2 with concurrent relay new",
            web2.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "진행 중 턴",
                effort: Effort::Auto,
                conversation_key: Some("conv-race-new"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(race_t2.thread, ThreadKind::Continued);
        assert!(race_t2.text.contains("진행 중 턴"), "{}", race_t2.text);
        let race_note = race_t2
            .thread_reason
            .as_deref()
            .expect("must note concurrent thread reset");
        assert!(race_note.contains("초기화"), "{race_note}");
        assert!(
            relay::read_session_state(&race_state_dir, "conv-race-new")
                .unwrap()
                .and_then(|s| s.thread)
                .is_none(),
            "cleared thread must NOT be revived by finishing in-flight turn"
        );

        let fake3 = Fake::new("web");
        let web3 = GeminiWeb::with_transport(fake3.transport.clone())
            .with_relay_config_dir(race_dir.path().to_path_buf());
        let race_t3 = within(
            "race turn 3 starts fresh",
            web3.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "새 대화 첫 턴",
                effort: Effort::Auto,
                conversation_key: Some("conv-race-new"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(race_t3.thread, ThreadKind::New);
        let subs3 = subscription_requests(&fake3.records());
        assert_eq!(subs3.len(), 1);
        assert_eq!(subs3[0]["identifiers"], json!({}));
        let thread3 = relay::read_session_state(&race_state_dir, "conv-race-new")
            .unwrap()
            .and_then(|s| s.thread)
            .expect("new thread saved after turn 3");
        assert_ne!(thread3.conversation_id, thread1.conversation_id);
    }

    #[tokio::test]
    async fn images_validation_upload_attachment_failover_and_continuation() {
        let dir = tempfile::tempdir().unwrap();
        let img1 = dir.path().join("first.png");
        let img2 = dir.path().join("second.png");
        let bad_ext = dir.path().join("note.txt");
        let missing = dir.path().join("missing.png");
        std::fs::write(&img1, b"\x89PNG\r\n\x1a\nfirst-bytes").unwrap();
        std::fs::write(&img2, b"\x89PNG\r\n\x1a\nsecond-bytes").unwrap();
        std::fs::write(&bad_ext, b"not an image").unwrap();

        // 1) Pre-EGO validation rejects bad extension, missing file, too many files, and symlinks with 0 EGO runs.
        let fake_invalid = Fake::new("web");
        let web_invalid = GeminiWeb::with_transport(fake_invalid.transport.clone());
        let too_many = vec![img1.clone(); super::super::images::MAX_IMAGES + 1];
        let mut invalid_cases: Vec<(&str, Vec<PathBuf>)> = vec![
            ("bad ext", vec![bad_ext]),
            ("missing", vec![missing]),
            ("too many", too_many),
        ];
        let link = teamproxy_platform::create_multicall_link(&img1, dir.path(), "linked.png").unwrap();
        if link.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
            invalid_cases.push(("symlink", vec![link]));
        }
        for (label, imgs) in invalid_cases {
            let err = web_invalid
                .ask_turn_detailed(&TurnRequest {
                    account: None,
                    model: None,
                    prompt: "이미지 확인",
                    effort: Effort::Auto,
                    conversation_key: None,
                    images: &imgs,
                })
                .await
                .unwrap_err();
            assert_eq!(err.error.kind(), "invalid_request", "{label}");
        }
        assert!(
            fake_invalid.records().is_empty(),
            "invalid images must never launch EGO"
        );

        // 2) Two valid PNGs -> 2 upload ops -> both attachments sent in executeSubscription,
        //    followed by a continued turn in the same conversation (with and without new images).
        let state_cfg = tempfile::tempdir().unwrap();
        let fake_ok = Fake::new("web");
        let web_ok = GeminiWeb::with_transport(fake_ok.transport.clone())
            .with_relay_config_dir(state_cfg.path().to_path_buf());
        let ans1 = within(
            "two images turn 1",
            web_ok.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "두 이미지 설명해 줘",
                effort: Effort::Auto,
                conversation_key: Some("conv-img"),
                images: &[img1.clone(), img2.clone()],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans1.thread, ThreadKind::New);

        let records1 = fake_ok.records();
        let uploads1: Vec<&serde_json::Value> = records1
            .iter()
            .filter(|r| r["input"]["op"] == "upload")
            .collect();
        assert_eq!(uploads1.len(), 2);
        assert!(uploads1[0]["input"]["body"]
            .as_str()
            .unwrap()
            .contains("File name: first.png"));
        assert!(uploads1[1]["input"]["body"]
            .as_str()
            .unwrap()
            .contains("File name: second.png"));
        let subs1 = subscription_requests(&records1);
        assert_eq!(subs1.len(), 1);
        assert_eq!(
            subs1[0]["query"]["attachments"],
            json!([
                {
                    "name": "first.png",
                    "blob": {
                        "fileType": "FILE_TYPE_IMAGE",
                        "mimeType": "image/png",
                        "blobId": "/contrib_service/ttl_1d/fake_blob_001"
                    }
                },
                {
                    "name": "second.png",
                    "blob": {
                        "fileType": "FILE_TYPE_IMAGE",
                        "mimeType": "image/png",
                        "blobId": "/contrib_service/ttl_1d/fake_blob_001"
                    }
                }
            ])
        );

        // Turn 2 on same conversation_key without images continues the thread.
        let ans2 = within(
            "image thread turn 2 text only",
            web_ok.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "방금 첫 이미지에서 뭐가 보였어?",
                effort: Effort::Auto,
                conversation_key: Some("conv-img"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans2.thread, ThreadKind::Continued);
        assert_eq!(ans2.thread_reason, None);

        // Turn 3 on same conversation_key with a new image continues the thread and attaches it.
        let ans3 = within(
            "image thread turn 3 new image",
            web_ok.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "이것도 같이 봐 줘",
                effort: Effort::Auto,
                conversation_key: Some("conv-img"),
                images: std::slice::from_ref(&img2),
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans3.thread, ThreadKind::Continued);
        let subs_all = subscription_requests(&fake_ok.records());
        assert_eq!(subs_all.len(), 3);
        assert!(subs_all[1]["query"].get("attachments").is_none());
        assert_eq!(subs_all[2]["query"]["attachments"].as_array().unwrap().len(), 1);
        assert_eq!(subs_all[2]["query"]["attachments"][0]["name"], "second.png");
        assert!(subs_all[2]["identifiers"]["conversationId"].as_str().is_some());

        // 3) Upload failures (500 / malformed blob) stop pre-send with 0 executeSubscription calls.
        for (scenario, expected_kind) in [
            ("uploadFail500", "upstream"),
            ("uploadBadBlob", "unknown_format"),
        ] {
            let fake_fail = Fake::new(scenario);
            let web_fail = GeminiWeb::with_transport(fake_fail.transport.clone());
            let err = within(
                scenario,
                web_fail.ask_turn_detailed(&TurnRequest {
                    account: None,
                    model: None,
                    prompt: "실패 테스트",
                    effort: Effort::Auto,
                    conversation_key: None,
                    images: std::slice::from_ref(&img1),
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(err.error.kind(), expected_kind, "{scenario}");
            assert!(
                subscription_requests(&fake_fail.records()).is_empty(),
                "{scenario}: upload failure must never send executeSubscription"
            );
        }

        // 4) Pre-send upload 429 on Profile A fails over cleanly to Profile B, re-uploads, and sends.
        let multi_dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(multi_dir.path());
        let fake_fo = Fake::new("multiUploadFail429A");
        let web_fo = GeminiWeb::with_transport(fake_fo.transport.clone())
            .with_accounts_path(reg_path.clone());
        let ans_fo = within(
            "upload 429 failover",
            web_fo.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "페일오버 이미지",
                effort: Effort::Auto,
                conversation_key: None,
                images: std::slice::from_ref(&img1),
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans_fo.account.as_ref().unwrap().profile_id, "Profile B");
        let fo_records = fake_fo.records();
        let upload_profiles: Vec<&str> = fo_records
            .iter()
            .filter(|r| r["input"]["op"] == "upload")
            .map(|r| r["input"]["profileId"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(upload_profiles, ["Profile A", "Profile B"]);
        let fo_subs = subscription_requests(&fo_records);
        assert_eq!(fo_subs.len(), 1);
        assert_eq!(fo_subs[0]["query"]["attachments"].as_array().unwrap().len(), 1);
        let reloaded = AccountsRegistry::read(&reg_path).unwrap().unwrap();
        assert_eq!(reloaded.resolve("Profile A").unwrap().status, AccountHealth::RateLimited);

        // 5) Thread-not-found fresh fallback reuses already-uploaded attachments without re-uploading.
        let reuse_dir = tempfile::tempdir().unwrap();
        relay::save_session_thread_with(
            &relay::relay_state_dir(reuse_dir.path()),
            "conv-img-stale",
            Some(RelayThreadState {
                account_profile_id: None,
                account_email_sha256: None,
                conversation_id: "c_old".to_string(),
                parent_request_id: "r_old".to_string(),
                parent_response_id: "rc_old".to_string(),
                updated_at_ms: 100,
            }),
            100,
        )
        .unwrap();
        let fake_reuse = Fake::new("threadNotFound");
        let web_reuse = GeminiWeb::with_transport(fake_reuse.transport.clone())
            .with_relay_config_dir(reuse_dir.path().to_path_buf());
        let ans_reuse = within(
            "thread not found reuses upload",
            web_reuse.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "첨부 재사용",
                effort: Effort::Auto,
                conversation_key: Some("conv-img-stale"),
                images: std::slice::from_ref(&img1),
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans_reuse.thread, ThreadKind::New);
        let reuse_records = fake_reuse.records();
        let upload_count = reuse_records
            .iter()
            .filter(|r| r["input"]["op"] == "upload")
            .count();
        assert_eq!(upload_count, 1, "fresh fallback must reuse uploaded attachments");
        let reuse_subs = subscription_requests(&reuse_records);
        assert_eq!(reuse_subs.len(), 2);
        assert_eq!(reuse_subs[1]["query"]["attachments"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn post_turn_reads_usage_in_same_ego_run_and_failure_never_breaks_turn() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        let fake = Fake::new("multiOk");
        let web = GeminiWeb::with_transport(fake.transport.clone())
            .with_accounts_path(reg_path.clone());

        let ans = within(
            "post-turn same-run usage",
            web.ask_with_account(Some("Profile A"), None, "2+2", Effort::Auto),
        )
        .await
        .unwrap();
        let records = fake.records();
        // Exactly 3 EGO runs: page, xsrf, turn+afterUsage (zero extra browser spawns).
        assert_eq!(records.len(), 3, "no extra browser run for post-turn usage: {records:?}");
        assert!(
            records[2]["input"]["afterUsage"].is_object(),
            "turn carries afterUsage inside the same EGO run"
        );
        let acc_usage = ans.account.as_ref().unwrap().usage.as_ref().unwrap();
        assert_eq!(acc_usage.five_hour.as_ref().unwrap().percent_used.bps(), 500);
        assert_eq!(acc_usage.five_hour.as_ref().unwrap().remaining_credits, Some(45_600));
        assert!(acc_usage.fetched_at_ms > 0);
        assert_eq!(acc_usage.last_error, None);

        let persisted = AccountsRegistry::read(&reg_path).unwrap().unwrap();
        let stored_a = persisted.resolve("Profile A").unwrap().usage.as_ref().unwrap();
        assert_eq!(stored_a.five_hour.as_ref().unwrap().percent_used.bps(), 500);

        // Next turn where post-turn usage fails: answer still succeeds and prior values stay intact.
        let fake_fail = Fake::new("multiTurnUsageFail");
        let web_fail = GeminiWeb::with_transport(fake_fail.transport.clone())
            .with_accounts_path(reg_path.clone());
        let ans2 = within(
            "post-turn usage fail keeps answer",
            web_fail.ask_with_account(Some("Profile A"), None, "3+3", Effort::Auto),
        )
        .await
        .unwrap();
        assert!(ans2.text.contains("3+3"), "{}", ans2.text);
        assert_eq!(fake_fail.records().len(), 3, "still zero extra browser runs");
        let reloaded = AccountsRegistry::read(&reg_path).unwrap().unwrap();
        let kept = reloaded.resolve("Profile A").unwrap().usage.as_ref().unwrap();
        assert_eq!(
            kept.five_hour.as_ref().unwrap().percent_used.bps(),
            500,
            "previous measurement must survive usage read failure"
        );
        assert!(
            kept.last_error
                .as_deref()
                .is_some_and(|e| e.contains("사용량을 읽지 못함")),
            "{:?}",
            kept.last_error
        );
    }

    #[tokio::test]
    async fn quota_and_overload_error_codes_classify_separately_and_never_retry_post_send() {
        // Direct stream classification checks.
        for code in [8, 429, 1008, 1030, 1037, 1087] {
            let body = format!("[{}]", json!({"errors": [{"code": code}]}));
            let err = decode_turn(body.as_bytes()).unwrap_err();
            assert_eq!(err.kind(), "quota_exhausted", "code {code}");
            assert!(err.to_string().contains("한도 도달"), "code {code}: {err}");
        }
        for code in [1173, 1023] {
            let body = format!("[{}]", json!({"errors": [{"code": code}]}));
            let err = decode_turn(body.as_bytes()).unwrap_err();
            assert_eq!(err.kind(), "agent_quota_exhausted", "code {code}");
            assert!(err.to_string().contains("에이전트(Remy) 한도 도달"), "code {code}: {err}");
        }
        let mixed = format!("[{}]", json!({"errors": [{"code": 8}, {"code": 1173}]}));
        assert_eq!(
            decode_turn(mixed.as_bytes()).unwrap_err().kind(),
            "agent_quota_exhausted",
            "specific Remy code wins over generic gRPC 8"
        );
        for code in [1088, 1095, 1155, 1159] {
            let body = format!("[{}]", json!({"errors": [{"code": code}]}));
            let err = decode_turn(body.as_bytes()).unwrap_err();
            assert_eq!(err.kind(), "overloaded", "code {code}");
            assert!(err.to_string().contains("일시 과부하"), "code {code}: {err}");
        }

        // End-to-end post-send quota (1037 / 1173) and overload (1088): zero retry, zero failover,
        // reset time comes from VxUbXb refillAt / usage window, and health is updated cleanly.
        for (scenario, want_kind, want_substr, expect_rate_limited) in [
            ("multiPostSendQuota1037", "quota_exhausted", "한도 도달 · ", true),
            (
                "multiPostSendQuota1173",
                "agent_quota_exhausted",
                "에이전트(Remy) 한도 도달 · ",
                true,
            ),
            ("multiPostSendOverload1088", "overloaded", "일시 과부하", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let reg_path = seed_multi_registry(dir.path());
            let fake = Fake::new(scenario);
            let web = GeminiWeb::with_transport(fake.transport.clone())
                .with_accounts_path(reg_path.clone());
            let te = within(
                scenario,
                web.ask_with_account_detailed(None, None, "산수", Effort::Auto),
            )
            .await
            .unwrap_err();
            assert_eq!(te.error.kind(), want_kind, "{scenario}");
            let msg = te.error.to_string();
            assert!(msg.contains(want_substr), "{scenario}: {msg}");
            let subs: Vec<_> = fake
                .records()
                .into_iter()
                .filter(|r| {
                    r["input"]["path"]
                        .as_str()
                        .is_some_and(|p| p.ends_with("/executeSubscription"))
                })
                .collect();
            assert_eq!(subs.len(), 1, "{scenario}: zero post-send retry or failover");
            assert_eq!(subs[0]["input"]["profileId"], "Profile A", "{scenario}");

            let reg = AccountsRegistry::read(&reg_path).unwrap().unwrap();
            let acc_a = reg.resolve("Profile A").unwrap();
            if expect_rate_limited {
                assert_eq!(acc_a.status, AccountHealth::RateLimited, "{scenario}");
                assert!(acc_a.status_reason.contains("한도 도달 · "), "{scenario}: {}", acc_a.status_reason);
                // 1037: the whole account is used up. 1173: only one agent mode is locked, which
                // never blocks the account (it moves behind the others instead).
                let usage = acc_a.usage.as_ref().unwrap();
                let account_wide = scenario == "multiPostSendQuota1037";
                assert_eq!(usage.quota_limited_until_ms.is_some(), account_wide, "{scenario}");
                assert_eq!(usage.unresolved_limit_at_ms.is_none(), account_wide, "{scenario}");
            } else {
                assert_eq!(acc_a.status, AccountHealth::Ready, "{scenario}: overload must not poison account health");
            }
        }
    }

    #[tokio::test]
    async fn quota_limited_account_fails_over_pre_send_without_ego_and_resets_pinned_thread() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        let future_ms = crate::config::now_ms() + 2 * 3_600_000;

        // Mark Profile A exhausted (5h = 100% with future reset).
        let mut reg = AccountsRegistry::read(&reg_path).unwrap().unwrap();
        let exhausted_a = AccountUsage {
            five_hour: Some(super::super::usage::UsageWindow {
                percent_used: super::super::usage::UsagePct::FULL,
                remaining_credits: Some(0),
                reset_at_ms: Some(future_ms),
            }),
            ..AccountUsage::default()
        };
        reg.update_usage("Profile A", exhausted_a, None, crate::config::now_ms());
        AccountsRegistry::write(&reg_path, &reg).unwrap();

        // 1) Auto-select fails over pre-send to Profile B without launching EGO for Profile A.
        let fake = Fake::new("multiOk");
        let web = GeminiWeb::with_transport(fake.transport.clone())
            .with_accounts_path(reg_path.clone());
        let ans = within("pre-send quota failover", web.ask(None, "안녕", Effort::Auto))
            .await
            .unwrap();
        assert_eq!(ans.account.as_ref().unwrap().profile_id, "Profile B");
        assert!(
            fake.records()
                .iter()
                .all(|r| r["input"]["profileId"].as_str() != Some("Profile A")),
            "Profile A must be skipped before launching EGO"
        );

        // 2) Pinned thread on Profile A fails over to Profile B as a new thread with clear reason.
        let relay_dir = tempfile::tempdir().unwrap();
        let mut reg2 = AccountsRegistry::read(&reg_path).unwrap().unwrap();
        let mut remy_hit = AccountUsage::default();
        remy_hit.record_quota_hit(QuotaScope::Agent, Some(future_ms));
        reg2.update_usage("Profile A", remy_hit, None, crate::config::now_ms());
        AccountsRegistry::write(&reg_path, &reg2).unwrap();

        let state_dir = relay::relay_state_dir(relay_dir.path());
        relay::save_session_thread_with(
            &state_dir,
            "conv-quota-pin",
            Some(RelayThreadState {
                account_profile_id: Some("Profile A".into()),
                account_email_sha256: Some(hash_email("alpha.one@example.com")),
                conversation_id: "c_pinned_a".into(),
                parent_request_id: "r_pinned_a".into(),
                parent_response_id: "rc_pinned_a".into(),
                updated_at_ms: crate::config::now_ms(),
            }),
            crate::config::now_ms(),
        )
        .unwrap();

        let fake_pin = Fake::new("multiOk");
        let web_pin = GeminiWeb::with_transport(fake_pin.transport.clone())
            .with_accounts_path(reg_path.clone())
            .with_relay_config_dir(relay_dir.path().to_path_buf());
        let ans_pin = within(
            "pinned quota failover",
            web_pin.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "이어서",
                effort: Effort::Auto,
                conversation_key: Some("conv-quota-pin"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans_pin.account.as_ref().unwrap().profile_id, "Profile B");
        assert_eq!(ans_pin.thread, ThreadKind::New);
        let reason = ans_pin.thread_reason.as_deref().unwrap_or("");
        assert!(
            reason.contains("에이전트(Remy) 한도 도달 · ") && reason.contains("새 대화로 시작"),
            "{reason}"
        );
        assert!(
            fake_pin
                .records()
                .iter()
                .all(|r| r["input"]["profileId"].as_str() != Some("Profile A")),
            "pinned exhausted account skipped before launching EGO"
        );

        // 3) Once reset time is in the past, Profile A is eligible again.
        let past_ms = crate::config::now_ms() - 60_000;
        let mut reg3 = AccountsRegistry::read(&reg_path).unwrap().unwrap();
        let expired_a = AccountUsage {
            five_hour: Some(super::super::usage::UsageWindow {
                percent_used: super::super::usage::UsagePct::FULL,
                remaining_credits: Some(0),
                reset_at_ms: Some(past_ms),
            }),
            ..AccountUsage::default()
        };
        reg3.update_usage("Profile A", expired_a, None, crate::config::now_ms());
        AccountsRegistry::write(&reg_path, &reg3).unwrap();

        let fake_recover = Fake::new("multiOk");
        let web_recover = GeminiWeb::with_transport(fake_recover.transport.clone())
            .with_accounts_path(reg_path);
        let ans_recover = within("recovered after reset", web_recover.ask(None, "복구", Effort::Auto))
            .await
            .unwrap();
        assert_eq!(ans_recover.account.as_ref().unwrap().profile_id, "Profile A");
    }

    #[tokio::test]
    async fn refresh_usage_and_scan_accounts_read_usage_and_report_explicit_failures() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = default_accounts_path(dir.path());

        // 1) scan_accounts also reads usage for ready profiles.
        let fake_scan = Fake::new("multiOk");
        let web_scan = GeminiWeb::with_transport(fake_scan.transport.clone())
            .with_accounts_path(reg_path.clone());
        let scan = within("scan with usage", web_scan.scan_accounts(false))
            .await
            .unwrap();
        assert_eq!(scan.ready, 3);
        for acc in &scan.registry.accounts {
            let u = acc.usage.as_ref().expect("ready profile must have usage");
            assert!(u.five_hour.is_some(), "{}", acc.profile_id);
            assert!(u.weekly.is_some(), "{}", acc.profile_id);
            assert_eq!(u.daily_remaining, Some(10), "{}", acc.profile_id);
            assert!(u.fetched_at_ms > 0);
            assert_eq!(u.last_error, None);
        }

        // 2) refresh_usage with signature missing fails explicitly and preserves prior measurements.
        let fake_sig = Fake::new("multiUsageSigMissing");
        let web_sig = GeminiWeb::with_transport(fake_sig.transport.clone())
            .with_accounts_path(reg_path.clone());
        let sig_res = within("refresh usage sig missing", web_sig.refresh_usage(None, false))
            .await
            .unwrap();
        assert_eq!(sig_res.total, 3);
        assert_eq!(sig_res.updated, 0);
        assert_eq!(sig_res.failed, 3);
        for r in &sig_res.results {
            assert!(!r.ok);
            assert!(
                r.error
                    .as_deref()
                    .is_some_and(|e| e.contains("사용량을 읽지 못함") && e.contains("시그니처")),
                "{:?}",
                r.error
            );
            let kept = r.usage.as_ref().unwrap();
            assert_eq!(kept.daily_remaining, Some(10), "prior measurement preserved");
        }

        // 3) refresh_usage with bad response format fails explicitly.
        let fake_bad = Fake::new("multiUsageBadFormat");
        let web_bad = GeminiWeb::with_transport(fake_bad.transport.clone())
            .with_accounts_path(reg_path.clone());
        let bad_res = within("refresh usage bad format", web_bad.refresh_usage(Some("Profile A"), false))
            .await
            .unwrap();
        assert_eq!(bad_res.total, 1);
        assert_eq!(bad_res.failed, 1);
        assert!(
            bad_res.results[0]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("사용량을 읽지 못함")),
            "{:?}",
            bad_res.results[0].error
        );

        // 4) refresh_usage observing exhausted Profile A marks RateLimited + Exhausted warning.
        let fake_ex = Fake::new("multiUsageExhaustedA");
        let web_ex = GeminiWeb::with_transport(fake_ex.transport.clone())
            .with_accounts_path(reg_path.clone());
        let ex_res = within("refresh usage exhausted", web_ex.refresh_usage(Some("Profile A"), false))
            .await
            .unwrap();
        assert_eq!(ex_res.updated, 1);
        let acc_a = ex_res.registry.resolve("Profile A").unwrap();
        assert_eq!(acc_a.status, AccountHealth::RateLimited);
        assert!(acc_a.status_reason.contains("한도 도달 · "), "{}", acc_a.status_reason);
        assert_eq!(
            acc_a.usage.as_ref().unwrap().budget_warning,
            super::super::usage::BudgetWarningLevel::Exhausted
        );
    }

    #[tokio::test]
    async fn post_send_429_and_1037_without_exhaustion_never_block_next_turn_with_non_exhausted_window()
    {
        use super::super::usage::{ParsedUsagePage, UsagePct, UsageWindow};

        for (scenario, want_kind, want_reason) in [
            ("multiPostSendFail429", "rate_limited", "요청 한도(429)"),
            ("multiPostSend429WithNormalUsage", "rate_limited", "요청 한도(429)"),
            ("multiPostSendQuota1037NoExhaustion", "quota_exhausted", "한도 도달"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let reg_path = seed_multi_registry(dir.path());
            let now = crate::config::now_ms();
            let five_reset = now + 4 * 3_600_000;
            let weekly_reset = now + 5 * 86_400_000;

            // Seed Profile A with non-exhausted 5h (5%) and weekly (10%) windows.
            let mut reg = AccountsRegistry::read(&reg_path).unwrap().unwrap();
            let mut seeded = AccountUsage::default();
            seeded.apply_query_ok(
                ParsedUsagePage {
                    five_hour: Some(UsageWindow {
                        percent_used: UsagePct::from_bps(500),
                        remaining_credits: Some(950),
                        reset_at_ms: Some(five_reset),
                    }),
                    weekly: Some(UsageWindow {
                        percent_used: UsagePct::from_bps(1_000),
                        remaining_credits: Some(9_000),
                        reset_at_ms: Some(weekly_reset),
                    }),
                    daily_remaining: Some(10),
                    subscription_tier: Some("GOOGLE_AI_ULTRA".into()),
                },
                now - 1_000,
            );
            reg.update_usage("Profile A", seeded, None, now - 1_000);
            AccountsRegistry::write(&reg_path, &reg).unwrap();

            let fake_err = Fake::new(scenario);
            let web_err = GeminiWeb::with_transport(fake_err.transport.clone())
                .with_accounts_path(reg_path.clone());
            let te = within(
                scenario,
                web_err.ask_with_account_detailed(None, None, "질문", Effort::Auto),
            )
            .await
            .unwrap_err();
            assert_eq!(te.error.kind(), want_kind, "{scenario}");
            let msg = te.error.to_string();
            assert!(
                !msg.contains(" · ") && !msg.contains("뒤)"),
                "{scenario}: non-exhausted window reset must not leak into error: {msg}"
            );
            if let GeminiError::QuotaExhausted { reset_at_ms, .. } = te.error {
                assert_eq!(reset_at_ms, None, "{scenario}: reset_at_ms must be None");
            }

            let reloaded = AccountsRegistry::read(&reg_path).unwrap().unwrap();
            let acc_a = reloaded.resolve("Profile A").unwrap();
            assert_eq!(acc_a.status, AccountHealth::RateLimited, "{scenario}");
            assert_eq!(acc_a.status_reason, want_reason, "{scenario}");
            let u_a = acc_a.usage.as_ref().unwrap();
            assert_eq!(u_a.quota_limited_until_ms, None, "{scenario}");
            assert_eq!(u_a.quota_recorded_at_ms, None, "{scenario}");

            // #98: the next auto turn goes to the healthy Profile B first (A moved behind) ...
            let fake_next = Fake::new("multiOk");
            let web_next = GeminiWeb::with_transport(fake_next.transport.clone())
                .with_accounts_path(reg_path.clone());
            let ans = within(
                "next turn uses Profile B",
                web_next.ask(None, "다음 질문", Effort::Auto),
            )
            .await
            .unwrap();
            assert_eq!(
                ans.account.as_ref().unwrap().profile_id,
                "Profile B",
                "{scenario}: Profile A goes behind the healthy accounts"
            );
            // ... but A is never blocked: with no other account left it still runs on A.
            AccountsRegistry::set_enabled_at(&reg_path, "Profile B", false).unwrap();
            AccountsRegistry::set_enabled_at(&reg_path, "Profile C", false).unwrap();
            let fake_last = Fake::new("multiOk");
            let web_last = GeminiWeb::with_transport(fake_last.transport.clone())
                .with_accounts_path(reg_path);
            let ans = within(
                "next turn uses Profile A",
                web_last.ask(None, "다음 질문", Effort::Auto),
            )
            .await
            .unwrap();
            assert_eq!(
                ans.account.as_ref().unwrap().profile_id,
                "Profile A",
                "{scenario}: Profile A must not be skipped on the next turn"
            );
        }
    }

    #[tokio::test]
    async fn vxubxb_failure_surfaces_explicit_error_and_query_failure_never_revives_cleared_locks()
    {
        use super::super::usage::{
            BudgetWarningLevel, DisabledModeInfo, ParsedModeQuota, ParsedUsagePage, UsagePct,
            UsageWindow,
        };

        // 1) VxUbXb-only failures (malformed body / HTTP 500 / vxError) must mark ok=false with
        //    an explicit "사용량을 읽지 못함(…)" error while persisting the fresh query measurements.
        for (scenario, want_detail) in [
            ("multiUsageVxBadFormat", "VxUbXb"),
            ("multiUsageVxHttp500", "HTTP 500"),
            ("multiUsageVxError", "응답 시간 초과"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let reg_path = seed_multi_registry(dir.path());
            let fake = Fake::new(scenario);
            let web = GeminiWeb::with_transport(fake.transport.clone())
                .with_accounts_path(reg_path.clone());
            let res = within(scenario, web.refresh_usage(Some("Profile A"), false))
                .await
                .unwrap();
            assert_eq!(res.total, 1, "{scenario}");
            assert_eq!(res.updated, 0, "{scenario}");
            assert_eq!(res.failed, 1, "{scenario}");
            assert!(!res.results[0].ok, "{scenario}");
            let err = res.results[0].error.as_deref().unwrap_or("");
            assert!(
                err.starts_with("사용량을 읽지 못함(") && err.contains(want_detail),
                "{scenario}: {err}"
            );
            let stored = res.registry.resolve("Profile A").unwrap().usage.as_ref().unwrap();
            assert_eq!(stored.five_hour.as_ref().unwrap().percent_used.bps(), 800, "{scenario}");
            assert_eq!(stored.daily_remaining, Some(9), "{scenario}");
            assert!(stored.fetched_at_ms > 0, "{scenario}");
            assert_eq!(stored.last_error.as_deref(), Some(err), "{scenario}");
        }

        // 2) Query failure + VxUbXb success (empty/normal) must NOT revive prior disabled_modes,
        //    refill_at_ms, or budget_warning=Exhausted, while preserving prior query windows.
        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        let now = crate::config::now_ms();
        let future = now + 3_600_000;
        let mut reg = AccountsRegistry::read(&reg_path).unwrap().unwrap();
        let mut locked = AccountUsage::default();
        locked.apply_query_ok(
            ParsedUsagePage {
                five_hour: Some(UsageWindow {
                    percent_used: UsagePct::from_bps(1_500),
                    remaining_credits: Some(850),
                    reset_at_ms: Some(future),
                }),
                weekly: None,
                daily_remaining: Some(11),
                subscription_tier: Some("GOOGLE_AI_ULTRA".into()),
            },
            now - 5_000,
        );
        locked.apply_mode_quota(ParsedModeQuota {
            disabled_modes: vec![DisabledModeInfo {
                mode_category: "MODE_CATEGORY_ULTRA".into(),
                disabled_thinking_levels: vec![],
                hosts: vec!["agent".into()],
                refill_at_ms: Some(future),
            }],
            refill_at_ms: Some(future),
            budget_warning: BudgetWarningLevel::Exhausted,
        });
        reg.update_usage("Profile A", locked, None, now - 5_000);
        AccountsRegistry::write(&reg_path, &reg).unwrap();

        let fake_sig = Fake::new("multiUsageSigMissing");
        let web_sig = GeminiWeb::with_transport(fake_sig.transport.clone())
            .with_accounts_path(reg_path);
        let res = within("query fail vx ok", web_sig.refresh_usage(Some("Profile A"), false))
            .await
            .unwrap();
        assert_eq!(res.failed, 1);
        let after = res.registry.resolve("Profile A").unwrap().usage.as_ref().unwrap();
        assert_eq!(after.five_hour.as_ref().unwrap().percent_used.bps(), 1_500);
        assert_eq!(after.daily_remaining, Some(11));
        assert!(after.disabled_modes.is_empty(), "cleared disabled_modes must not be revived");
        assert_eq!(after.refill_at_ms, None, "cleared refill_at_ms must not be revived");
        assert_eq!(
            after.budget_warning,
            BudgetWarningLevel::Unspecified,
            "cleared budget_warning must not be revived"
        );
    }

    #[tokio::test]
    async fn out_of_order_refresh_and_scan_never_overwrite_fresher_turn_quota_hit() {
        // 1) refresh_usage reads Profile A at T0, then while reading Profile B a fresher turn at
        //    T1 records a 1037 quota hit + 77% measurement on Profile A. When refresh_usage
        //    finishes, Profile A's T1 hit/status/measurement must survive and the next turn skips A.
        let dir1 = tempfile::tempdir().unwrap();
        let reg_path1 = seed_multi_registry(dir1.path());
        let t1 = crate::config::now_ms() + 10_000;
        let reset_ms = t1 + 3_600_000;

        let mut fake_ref = Fake::new("multiOk");
        fake_ref.mutate_accounts_on_profile("Profile B", &reg_path1, "Profile A", t1, reset_ms);
        let web_ref = GeminiWeb::with_transport(fake_ref.transport.clone())
            .with_accounts_path(reg_path1.clone());
        let ref_res = within("refresh with mid-flight turn hit", web_ref.refresh_usage(None, false))
            .await
            .unwrap();
        let acc_a = ref_res.registry.resolve("Profile A").unwrap();
        assert_eq!(acc_a.status, AccountHealth::RateLimited);
        let u_a = acc_a.usage.as_ref().unwrap();
        assert_eq!(u_a.fetched_at_ms, t1);
        assert_eq!(u_a.five_hour.as_ref().unwrap().percent_used.bps(), 7_700);
        assert_eq!(u_a.five_hour.as_ref().unwrap().remaining_credits, Some(1_234));
        assert_eq!(u_a.quota_limited_until_ms, Some(reset_ms));
        assert_eq!(u_a.quota_recorded_at_ms, Some(t1));

        // Next turn skips Profile A (zero EGO calls for A) and routes directly to Profile B.
        let fake_next = Fake::new("multiOk");
        let web_next = GeminiWeb::with_transport(fake_next.transport.clone())
            .with_accounts_path(reg_path1);
        let ans = within("next turn skips Profile A", web_next.ask(None, "안녕", Effort::Auto))
            .await
            .unwrap();
        assert_eq!(ans.account.as_ref().unwrap().profile_id, "Profile B");
        assert!(
            fake_next
                .records()
                .iter()
                .all(|r| r["input"]["profileId"].as_str() != Some("Profile A")),
            "Profile A must be skipped pre-send using the preserved T1 quota hit"
        );

        // 2) scan_accounts with the same mid-flight T1 turn mutation on Profile A while probing
        //    Profile B must also preserve Profile A's T1 hit, RateLimited health, and measurement.
        let dir2 = tempfile::tempdir().unwrap();
        let reg_path2 = seed_multi_registry(dir2.path());
        let t1_scan = crate::config::now_ms() + 10_000;
        let reset_scan = t1_scan + 3_600_000;

        let mut fake_scan = Fake::new("multiOk");
        fake_scan.mutate_accounts_on_profile(
            "Profile B",
            &reg_path2,
            "Profile A",
            t1_scan,
            reset_scan,
        );
        let web_scan = GeminiWeb::with_transport(fake_scan.transport.clone())
            .with_accounts_path(reg_path2);
        let scan_res = within("scan with mid-flight turn hit", web_scan.scan_accounts(false))
            .await
            .unwrap();
        let scan_a = scan_res.registry.resolve("Profile A").unwrap();
        assert_eq!(scan_a.status, AccountHealth::RateLimited);
        let u_scan_a = scan_a.usage.as_ref().unwrap();
        assert_eq!(u_scan_a.fetched_at_ms, t1_scan);
        assert_eq!(u_scan_a.five_hour.as_ref().unwrap().percent_used.bps(), 7_700);
        assert_eq!(u_scan_a.quota_limited_until_ms, Some(reset_scan));
        assert_eq!(u_scan_a.quota_recorded_at_ms, Some(t1_scan));
    }

    #[tokio::test]
    async fn all_accounts_quota_limited_and_explicit_account_quota_limited_return_quota_exhausted_without_ego()
    {
        use super::super::usage::{UsagePct, UsageWindow};

        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        let now = crate::config::now_ms();
        let reset_a = now + 2 * 3_600_000;
        let reset_b = now + 3_600_000; // earliest
        let reset_c = now + 3 * 3_600_000;

        // 1) All enabled accounts quota-limited -> zero EGO calls + QuotaExhausted with earliest reset.
        let mut reg = AccountsRegistry::read(&reg_path).unwrap().unwrap();
        for (pid, reset) in [
            ("Profile A", reset_a),
            ("Profile B", reset_b),
            ("Profile C", reset_c),
        ] {
            let exhausted = AccountUsage {
                five_hour: Some(UsageWindow {
                    percent_used: UsagePct::FULL,
                    remaining_credits: Some(0),
                    reset_at_ms: Some(reset),
                }),
                ..AccountUsage::default()
            };
            reg.update_usage(pid, exhausted, None, now);
        }
        AccountsRegistry::write(&reg_path, &reg).unwrap();

        let fake_all = Fake::new("multiOk");
        let web_all = GeminiWeb::with_transport(fake_all.transport.clone())
            .with_accounts_path(reg_path.clone());
        let err_all = within("all accounts exhausted", web_all.ask(None, "질문", Effort::Auto))
            .await
            .unwrap_err();
        assert!(fake_all.records().is_empty(), "zero EGO calls when all accounts are limited");
        assert_eq!(
            err_all,
            GeminiError::QuotaExhausted {
                scope: QuotaScope::Query,
                reset_at_ms: Some(reset_b),
                codes: Vec::new(),
            }
        );

        // summarize_pre_send_failures: all Agent -> Agent scope + deduplicated codes + earliest reset.
        let summarized_agent = summarize_pre_send_failures(vec![
            (
                "#1 A".into(),
                GeminiError::QuotaExhausted {
                    scope: QuotaScope::Agent,
                    reset_at_ms: Some(reset_a),
                    codes: vec![1173, 1023],
                },
            ),
            (
                "#2 B".into(),
                GeminiError::QuotaExhausted {
                    scope: QuotaScope::Agent,
                    reset_at_ms: Some(reset_b),
                    codes: vec![1023],
                },
            ),
        ]);
        assert_eq!(
            summarized_agent,
            GeminiError::QuotaExhausted {
                scope: QuotaScope::Agent,
                reset_at_ms: Some(reset_b),
                codes: vec![1173, 1023],
            }
        );

        // 2) Explicit account ("1" = Profile A) limited while Profile B is usable -> never fails
        //    over, zero EGO calls, returns QuotaExhausted for Profile A.
        let mut reg2 = AccountsRegistry::read(&reg_path).unwrap().unwrap();
        reg2.accounts[1].usage = None;
        reg2.accounts[2].usage = None;
        AccountsRegistry::write(&reg_path, &reg2).unwrap();

        let fake_exp = Fake::new("multiOk");
        let web_exp = GeminiWeb::with_transport(fake_exp.transport.clone())
            .with_accounts_path(reg_path);
        let err_exp = within(
            "explicit account limited",
            web_exp.ask_with_account_detailed(Some("1"), None, "질문", Effort::Auto),
        )
        .await
        .unwrap_err();
        assert!(fake_exp.records().is_empty(), "zero EGO calls for explicit limited account");
        assert_eq!(err_exp.account.as_ref().unwrap().profile_id, "Profile A");
        assert_eq!(
            err_exp.error,
            GeminiError::QuotaExhausted {
                scope: QuotaScope::Query,
                reset_at_ms: Some(reset_a),
                codes: Vec::new(),
            }
        );
    }

    #[tokio::test]
    async fn post_send_overload_persists_raw_usage_and_cached_pre_send_quota_preserves_last_checked_ms()
    {
        use super::super::usage::{UsagePct, UsageWindow};

        // 1) Post-send overload (1088) persists raw_usage from the same run while keeping Ready health.
        let dir1 = tempfile::tempdir().unwrap();
        let reg_path1 = seed_multi_registry(dir1.path());
        let fake_ov = Fake::new("multiPostSendOverload1088");
        let web_ov = GeminiWeb::with_transport(fake_ov.transport.clone())
            .with_accounts_path(reg_path1.clone());
        let te = within(
            "post-send overload saves usage",
            web_ov.ask_with_account_detailed(None, None, "과부하", Effort::Auto),
        )
        .await
        .unwrap_err();
        assert_eq!(te.error.kind(), "overloaded");
        let err_u = te
            .account
            .as_ref()
            .and_then(|a| a.usage.as_ref())
            .expect("raw_usage attached on TurnError account");
        assert_eq!(err_u.five_hour.as_ref().unwrap().percent_used.bps(), 500);
        let persisted_ov = AccountsRegistry::read(&reg_path1).unwrap().unwrap();
        let acc_ov = persisted_ov.resolve("Profile A").unwrap();
        assert_eq!(acc_ov.status, AccountHealth::Ready);
        let disk_u = acc_ov.usage.as_ref().expect("raw_usage persisted on overload");
        assert_eq!(disk_u.five_hour.as_ref().unwrap().percent_used.bps(), 500);
        assert_eq!(disk_u.five_hour.as_ref().unwrap().remaining_credits, Some(45_600));

        // 2) Cached pre-send quota filtering must NOT overwrite last_checked_ms across all three
        //    paths (explicit selector, pinned thread, auto-select).
        let dir2 = tempfile::tempdir().unwrap();
        let reg_path2 = seed_multi_registry(dir2.path());
        let original_checked_ms = 1_700_000_000_000i64;
        let future_reset = crate::config::now_ms() + 3_600_000;
        let mut reg = AccountsRegistry::read(&reg_path2).unwrap().unwrap();
        reg.accounts[0].usage = Some(AccountUsage {
            five_hour: Some(UsageWindow {
                percent_used: UsagePct::FULL,
                remaining_credits: Some(0),
                reset_at_ms: Some(future_reset),
            }),
            ..AccountUsage::default()
        });
        reg.accounts[0].last_checked_ms = original_checked_ms;
        AccountsRegistry::write(&reg_path2, &reg).unwrap();

        // (a) Explicit selector
        let fake_exp = Fake::new("multiOk");
        let web_exp = GeminiWeb::with_transport(fake_exp.transport.clone())
            .with_accounts_path(reg_path2.clone());
        let _ = within("explicit cached quota", web_exp.ask_with_account(Some("1"), None, "q", Effort::Auto))
            .await
            .unwrap_err();
        assert_eq!(
            AccountsRegistry::read(&reg_path2)
                .unwrap()
                .unwrap()
                .resolve("Profile A")
                .unwrap()
                .last_checked_ms,
            original_checked_ms
        );

        // (b) Auto-select failover
        let fake_auto = Fake::new("multiOk");
        let web_auto = GeminiWeb::with_transport(fake_auto.transport.clone())
            .with_accounts_path(reg_path2.clone());
        let ans_auto = within("auto cached quota", web_auto.ask(None, "q", Effort::Auto))
            .await
            .unwrap();
        assert_eq!(ans_auto.account.as_ref().unwrap().profile_id, "Profile B");
        assert_eq!(
            AccountsRegistry::read(&reg_path2)
                .unwrap()
                .unwrap()
                .resolve("Profile A")
                .unwrap()
                .last_checked_ms,
            original_checked_ms
        );

        // (c) Pinned thread failover
        let relay_dir = tempfile::tempdir().unwrap();
        let state_dir = relay::relay_state_dir(relay_dir.path());
        relay::save_session_thread_with(
            &state_dir,
            "conv-cache-check",
            Some(RelayThreadState {
                account_profile_id: Some("Profile A".into()),
                account_email_sha256: Some(hash_email("alpha.one@example.com")),
                conversation_id: "c_1".into(),
                parent_request_id: "r_1".into(),
                parent_response_id: "rc_1".into(),
                updated_at_ms: crate::config::now_ms(),
            }),
            crate::config::now_ms(),
        )
        .unwrap();
        let fake_pin = Fake::new("multiOk");
        let web_pin = GeminiWeb::with_transport(fake_pin.transport.clone())
            .with_accounts_path(reg_path2.clone())
            .with_relay_config_dir(relay_dir.path().to_path_buf());
        let ans_pin = within(
            "pinned cached quota",
            web_pin.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "q",
                effort: Effort::Auto,
                conversation_key: Some("conv-cache-check"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ans_pin.account.as_ref().unwrap().profile_id, "Profile B");
        assert_eq!(
            AccountsRegistry::read(&reg_path2)
                .unwrap()
                .unwrap()
                .resolve("Profile A")
                .unwrap()
                .last_checked_ms,
            original_checked_ms
        );

        // 3) refresh_usage includes disabled accounts and maintains total == updated + failed == results.len().
        AccountsRegistry::set_enabled_at(&reg_path2, "Profile C", false).unwrap();
        let fake_dis = Fake::new("multiOk");
        let web_dis = GeminiWeb::with_transport(fake_dis.transport.clone())
            .with_accounts_path(reg_path2);
        let dis_res = within("refresh includes disabled", web_dis.refresh_usage(None, false))
            .await
            .unwrap();
        assert_eq!(dis_res.total, 3);
        assert_eq!(dis_res.updated + dis_res.failed, dis_res.total);
        assert_eq!(dis_res.results.len(), dis_res.total);
        assert!(
            dis_res.registry.resolve("Profile C").unwrap().usage.is_some(),
            "disabled account usage must also be refreshed"
        );
    }

    #[tokio::test]
    async fn broken_conversation_state_guides_recovery_and_relay_new_unblocks_turn() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = relay::relay_state_dir(dir.path());
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(relay::session_state_path(&state_dir, "conv-stuck"), "{broken").unwrap();

        let fake = Fake::new("web");
        let web = GeminiWeb::with_transport(fake.transport.clone())
            .with_relay_config_dir(dir.path().to_path_buf());
        let err = within(
            "broken session state error",
            web.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "안녕",
                effort: Effort::Auto,
                conversation_key: Some("conv-stuck"),
                images: &[],
            }),
        )
        .await
        .unwrap_err()
        .error
        .to_string();
        assert!(
            err.contains("teamproxy/gemini-relay/conv-stuck.json")
                && err.contains("relay new conv-stuck")
                && err.contains("삭제"),
            "unexpected broken state error: {err}"
        );
        assert!(
            !err.contains(&dir.path().display().to_string()),
            "must not leak absolute temp path: {err}"
        );

        let (_, cleared, _) = relay::clear_session_thread(dir.path(), "conv-stuck", 1_000).unwrap();
        assert!(cleared);
        let ok = within(
            "turn after relay new recovery",
            web.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "복구됨",
                effort: Effort::Auto,
                conversation_key: Some("conv-stuck"),
                images: &[],
            }),
        )
        .await
        .unwrap();
        assert_eq!(ok.thread, ThreadKind::New);
    }

    #[tokio::test]
    async fn full_usage_refresh_skips_unconfirmed_email_while_explicit_selector_reports_failure() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = dir.path().join("gemini-web-accounts.json");
        let fake = Fake::new("multiOk");
        let web = GeminiWeb::with_transport(fake.transport.clone())
            .with_accounts_path(reg_path.clone());
        let scanned = within("seed accounts", web.scan_accounts(false)).await.unwrap();
        assert!(scanned.registry.accounts.len() >= 2);

        // Clear Profile B's email_sha256 to simulate an unconfirmed login email, and remove its
        // prior usage so we can confirm full refresh skips it cleanly without recording an error.
        let mut reg = AccountsRegistry::read(&reg_path).unwrap().unwrap();
        let unconfirmed_pid = reg.accounts[1].profile_id.clone();
        reg.accounts[1].email_sha256.clear();
        reg.accounts[1].usage = None;
        reg.accounts.truncate(2);
        AccountsRegistry::write(&reg_path, &reg).unwrap();

        // 1. Full refresh (`account: None`): skips unconfirmed-email account completely.
        let full = within("full usage refresh", web.refresh_usage(None, false))
            .await
            .unwrap();
        assert_eq!(full.total, 1, "unconfirmed email account must be excluded from full refresh");
        assert_eq!(full.updated, 1);
        assert_eq!(full.failed, 0);
        assert_eq!(full.results.len(), 1);
        assert_eq!(full.results[0].account.profile_id, reg.accounts[0].profile_id);
        assert!(
            full.registry.resolve(&unconfirmed_pid).unwrap().usage.is_none(),
            "skipped account must not get a failure usage entry"
        );

        // 2. Explicit selector (`account: Some(...)`): reports explicit failure.
        let explicit = within(
            "explicit unconfirmed usage refresh",
            web.refresh_usage(Some(&unconfirmed_pid), false),
        )
        .await
        .unwrap();
        assert_eq!(explicit.total, 1);
        assert_eq!(explicit.updated, 0);
        assert_eq!(explicit.failed, 1);
        assert!(!explicit.results[0].ok);
        assert_eq!(
            explicit.results[0].error.as_deref(),
            Some("사용량을 읽지 못함(로그인 이메일 미확인)")
        );
    }

    #[test]
    fn task_timeout_exceeds_turn_send_run_limit_and_pre_send_steps() {
        let pre_send = Duration::from_secs(
            PRE_SEND_CONTROL_STEPS
                * (super::super::ego::NAV_TIMEOUT.as_secs()
                    + CONTROL_TIMEOUT.as_secs()
                    + super::super::ego::START_SLACK.as_secs()),
        );
        let min_total = pre_send + super::super::ego::DEFAULT_TURN_SEND_RUN_LIMIT;
        assert!(
            TASK_TIMEOUT > super::super::ego::DEFAULT_TURN_SEND_RUN_LIMIT,
            "TASK_TIMEOUT ({TASK_TIMEOUT:?}) must exceed DEFAULT_TURN_SEND_RUN_LIMIT ({:?})",
            super::super::ego::DEFAULT_TURN_SEND_RUN_LIMIT
        );
        assert!(
            TASK_TIMEOUT > min_total,
            "TASK_TIMEOUT ({TASK_TIMEOUT:?}) must exceed pre-send steps + full turn send_run_limit ({min_total:?})"
        );
    }

    #[test]
    fn post_turn_after_usage_vxubxb_lock_survives_mid_turn_usage_refresh() {
        use super::super::usage::{ParsedUsagePage, UsagePct, UsageWindow};

        let dir = tempfile::tempdir().unwrap();
        let reg_path = seed_multi_registry(dir.path());
        let now = crate::config::now_ms();
        let t2 = now - 5_000;
        let t1_turn_started = t2 - 30_000;
        let future_reset = now + 3_600_000;
        let future_refill_sec = (now + 1_800_000) / 1000;

        // Simulate a separate usage refresh saved at T2 while the turn (started at T1) was running.
        let mut reg = AccountsRegistry::read(&reg_path).unwrap().unwrap();
        let mut mid_usage = AccountUsage::default();
        mid_usage.apply_query_ok(
            ParsedUsagePage {
                five_hour: Some(UsageWindow {
                    percent_used: UsagePct::from_bps(2_500),
                    remaining_credits: Some(750),
                    reset_at_ms: Some(future_reset),
                }),
                weekly: None,
                daily_remaining: Some(12),
                subscription_tier: Some("AI_ULTRA".into()),
            },
            t2,
        );
        reg.update_usage("Profile A", mid_usage, None, t2);
        AccountsRegistry::write(&reg_path, &reg).unwrap();

        // At T3 (now), the turn ends and `afterUsage` fails UsagePageQuery (`query_ok = false`)
        // but succeeds on VxUbXb (`mode_quota_ok = true`), observing a brand-new mode lock.
        let vx_inner = serde_json::json!([
            [[3, [], null, [1, 2], [future_refill_sec, 0]]],
            null,
            null,
            2,
            [future_refill_sec, 0]
        ])
        .to_string();
        let vx_outer = serde_json::json!([["wrb.fr", "VxUbXb", vx_inner, null, null, null, "generic"]]);
        let vx_body = format!(")]}}'\n\n{}\n{}\n", vx_outer.to_string().len(), vx_outer);
        let raw = RawUsageResult {
            query_status: None,
            query_body: None,
            query_error: Some("query_fetch_failed".into()),
            vx_status: Some(200),
            vx_body: Some(vx_body),
            vx_error: None,
        };

        let fake = Fake::new("multiOk");
        let web = GeminiWeb::with_transport(fake.transport.clone())
            .with_accounts_path(reg_path.clone());
        let mut acc_ref = Some(reg.resolve("Profile A").unwrap().account_ref());
        web.apply_post_turn_usage_on_success(&mut acc_ref, None, Some(&raw));
        let _ = t1_turn_started;

        let reloaded = AccountsRegistry::read(&reg_path).unwrap().unwrap();
        let persisted = reloaded
            .resolve("Profile A")
            .unwrap()
            .usage
            .as_ref()
            .expect("usage must be persisted");
        assert_eq!(
            persisted.five_hour.as_ref().unwrap().percent_used.bps(),
            2_500,
            "mid-turn T2 measurements must be preserved when post-turn UsagePageQuery failed"
        );
        assert!(
            !persisted.disabled_modes.is_empty(),
            "post-turn T3 VxUbXb mode lock must not be dropped due to turn_started_ms < prev_fetched"
        );
        assert_eq!(persisted.disabled_modes[0].mode_category, "MODE_CATEGORY_PRO");
    }

    #[tokio::test]
    async fn task_deadline_refuses_turn_send_when_remaining_below_send_run_limit() {
        // Remaining budget (600s) is enough for pre-send control steps (80s each) but shorter
        // than DEFAULT_TURN_SEND_RUN_LIMIT (1875s): the turn must fail with TimedOut BEFORE
        // sending executeSubscription so an outer TASK_TIMEOUT can never cut a sent turn.
        let fake = Fake::new("web");
        let short_deadline = std::time::Instant::now() + Duration::from_secs(600);
        let web = GeminiWeb::with_transport(fake.transport.clone())
            .with_task_deadline(short_deadline);
        let err = within(
            "turn refused before send when remaining < send_run_limit",
            web.ask_turn_detailed(&TurnRequest {
                account: None,
                model: None,
                prompt: "전송되면 안 됨",
                effort: Effort::Auto,
                conversation_key: None,
                images: &[],
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.error, GeminiError::TimedOut);
        assert!(
            fake.records().iter().all(|r| {
                !r["input"]["path"]
                    .as_str()
                    .unwrap_or("")
                    .contains("executeSubscription")
            }),
            "executeSubscription must never be sent when remaining < send_run_limit: {:?}",
            fake.records()
        );
    }
}
