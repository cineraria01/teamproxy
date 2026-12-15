//! Gemini web MCP: lets the Antigravity agent hand an explicit job to the Gemini web agent of
//! the user's own signed-in EGO browser, over a local stdio MCP server
//! (`teamagy gemini-mcp serve`).
//!
//! - [`registration`]: the one ON/OFF switch — the `teamproxy-gemini` entry in Antigravity's
//!   `mcp_config.json`.
//! - [`web`]: the Gemini web flow (page context, live model list, one agent turn), carried by
//!   [`ego`] — same-origin `page.fetch` inside the user's EGO browser. TeamProxy never sees,
//!   reads or stores a cookie or a session; it does not need the TeamProxy server.
//!
//! Nothing here runs on its own: every web request follows an explicit MCP tool call or the
//! user pressing 「EGO 연결 확인」.

pub mod ego;
mod ego_script;
pub mod error;
pub mod protocol;
pub mod registration;
pub mod stream;
pub mod web;

pub use ego::RunGate;
pub use error::GeminiError;
pub use protocol::{Effort, WebModel};
pub use web::{connect_check, GeminiWeb, TurnAnswer, TASK_TIMEOUT};

/// Where the EGO browser is installed from (shown when `ego-browser` is not found).
pub const EGO_INSTALL_URL: &str = "https://lite.ego.app/";
