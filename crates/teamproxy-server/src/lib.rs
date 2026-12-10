//! Pure-Rust async proxy server for all 5 teamproxy pools (HTTP/1.1 + Cursor h2c +
//! control plane + BYOK surface + Tailscale remote access & relay).

pub mod auto_update_task;
pub mod cursor_h2;
pub mod cursor_lane;
pub mod lifecycle;
pub mod proxy;
pub mod remote;
pub mod upgrade_watcher;
pub mod warmup;

pub use proxy::{is_origin_form_target, start_proxy_server, ProxyHandle, TEAMPROXY_VERSION};
