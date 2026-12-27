//! ChatGPT looks at chosen folders of this computer (`projects`, `read_file`, `search`) and, with
//! a switch of its own, hands over work (`task_start`, `task_status`, `task_cancel`): an MCP server
//! that the `teamcodex` server connects to ChatGPT through OpenAI's Secure MCP Tunnel. Nothing it
//! can call changes a folder.
//!
//! - `access.rs` is the one place that says what may be read and why a call is refused.
//! - `config.rs` (switch, allowed folders, tunnel) and `owner.rs` (the one ChatGPT account) are
//!   read again for every call, so a change counts from the next call on.
//! - `git.rs` lists what git tracks, `tools.rs` runs the three tools, `redact.rs` hides
//!   token-shaped text, `audit.rs` keeps the access log.
//! - `tasks/` has Codex do handed-over work in a throwaway copy; only the person at this computer
//!   puts the result into the real folder.
//! - `mcp.rs` speaks JSON-RPC, `tunnel_poller.rs` carries it over the tunnel.

pub mod access;
pub mod audit;
pub mod config;
pub mod git;
pub mod mcp;
pub mod owner;
pub mod redact;
pub mod tasks;
pub mod tools;
pub mod tunnel_poller;
