//! Pure-Rust core domain library for teamproxy:
//! configuration, 5-pool account manager, SSE resilience, BYOK surface with auto-key gen,
//! Codex reset credits & subscriptions, host metrics, machine JSON views, and all 5 OAuth providers.

pub mod account_manager;
pub mod app_json;
pub mod auto_update;
pub mod byok;
pub mod chatgpt_tools;
pub mod cli_tools;
pub mod codex_reset_credits;
pub mod codex_session;
pub mod config;
pub mod forecast;
pub mod gemini_mcp;
pub mod lifecycle;
pub mod metrics;
pub mod providers;
pub mod server_identity;
pub mod sse;
pub mod subscription;
pub mod tls;
pub mod updater;
