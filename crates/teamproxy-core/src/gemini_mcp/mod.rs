//! Gemini web MCP: lets the Antigravity agent hand an explicit job to the Gemini web agent or
//! plain chat of the user's own signed-in EGO browser profiles, over a local stdio MCP server
//! (`teamagy gemini-mcp serve`), and optionally relay an Antigravity chat through it.
//!
//! - [`registration`]: the one ON/OFF switch — the `teamproxy-gemini` entry in Antigravity's
//!   `mcp_config.json`.
//! - [`accounts`]: the per-profile registry (`<config dir>/teamproxy/gemini-web-accounts.json`),
//!   storing only masked display info and email hashes (never raw emails, cookies or tokens).
//! - [`web`]: the Gemini web flow (page context, live model list, one agent or chat turn,
//!   multi-account scan and pre-send failover), carried by [`ego`] — same-origin `page.fetch`
//!   inside profile-isolated Agent TaskSpaces. TeamProxy never sees, reads or stores a cookie or
//!   a session; it does not need the TeamProxy server.
//! - [`relay`]: Antigravity relay plugin generation (`teamproxy-gemini-relay`), `PreInvocation`
//!   hook state (`<config dir>/teamproxy/gemini-relay/<key>.json`), and the global always-relay
//!   default (`<config dir>/teamproxy/gemini-relay-default.json`).
//!
//! Nothing here runs on its own: every web request follows an explicit MCP tool call or the
//! user pressing 「EGO 연결 확인」 / 「EGO에서 계정 찾기」.

pub mod accounts;
pub mod ego;
mod ego_script;
pub mod error;
pub mod images;
pub mod protocol;
pub mod registration;
pub mod relay;
pub mod stream;
pub mod usage;
pub mod web;

#[cfg(test)]
mod selection_tests;

pub use accounts::{
    AccountHealth, AccountMode, AccountModelSummary, AccountPublicView, AccountRef,
    AccountsRegistry, GeminiWebAccount,
};
pub use ego::{EgoProfile, RawUsageResult, RunGate, SendLatch, UsageFetchSpec};
pub use error::GeminiError;
pub use images::{ValidatedImage, MAX_IMAGES, MAX_IMAGE_BYTES};
pub use protocol::{Effort, ThreadContinuation, UploadedAttachment, WebModel};
pub use relay::{
    EffortCommandArgs, ModelShortcut, RelaySessionState, RelayStatus, RelayThreadState,
    ShortcutCommandArgs,
};
pub use stream::{classify_error_codes, StreamErrorClass};
pub use usage::{
    format_budget_exhausted_ko, format_disabled_modes_ko, format_quota_reached_ko,
    format_reset_remaining_ko, format_reset_time_ko, format_unresolved_limit_ko,
    format_usage_summary_ko, AccountUsage, BudgetWarningLevel, DisabledModeInfo, ParsedModeQuota,
    ParsedUsagePage, QuotaScope, UnresolvedLimitSignal, UsagePct, UsageWindow,
    GEMINI_USAGE_STALE_MS,
};
pub use web::{
    connect_check, refresh_ego_usage, scan_ego_accounts, AccountUsageOutcome, GeminiWeb,
    ModelsResult, ScanResult, ThreadKind, TurnAnswer, TurnError, TurnRequest, UsageRefreshResult,
    MAYBE_SENT_NOTE, TASK_TIMEOUT,
};

/// Where the EGO browser is installed from (shown when `ego-browser` is not found).
pub const EGO_INSTALL_URL: &str = "https://lite.ego.app/";
