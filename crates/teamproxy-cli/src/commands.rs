//! Multicall pool detection and full CLI command implementations for teamproxy.

use crate::statusline::{
    fetch_local_pool_status, fit_pool, probe_running_server, render_pool_table,
    run_mcp_statusline_server,
};
use anyhow::{anyhow, Result};
use http::Method;
use serde_json::{json, Value};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use teamproxy_core::app_json::{
    account_views, format_login_auth_url, format_login_done_err, format_login_done_ok,
    format_login_waiting,
};
use teamproxy_core::auto_update::{
    auto_update_disabled_by_env, auto_update_prefs_path, auto_update_state_path, load_auto_update_enabled_at,
    set_auto_update_enabled_at, DISABLE_AUTO_UPDATE_ENV,
};
use teamproxy_core::byok::{
    clear_shared_byok_basic_auth, disable_byok, enable_byok, ensure_shared_byok_config,
    format_byok_base_url, normalize_byok_config_with_shared, read_shared_byok_of,
    rotate_byok_key, rotate_shared_byok_key, set_shared_byok_basic_auth,
};
use teamproxy_core::cli_tools::{
    detect_all_external_clis, detect_external_cli, detect_external_cli_fast,
    external_cli_for_pool, install_external_cli, try_acquire_install_lock_in, wants_auto_install,
    CliInstallOutcome, ExternalCliSpec, ExternalCliStatus, ALL_EXTERNAL_CLIS, AUTO_INSTALL_POOLS,
};
use teamproxy_core::codex_session::is_codex_session_id;
use teamproxy_core::config::{
    atomic_config_update, clear_server_state, get_config_path, load_config, load_config_readonly, load_or_create_config, now_ms,
    place_oauth_import, pool_config_mismatch, pool_config_path, redact_log_line,
    relative_shared_byok_config, validate_account_name, AccountConfig, OAuthImportInput, PoolKind,
    RemoteClientConfig,
    RemoteConfig, TeamProxyConfig,
};
pub use teamproxy_core::lifecycle::MULTICALL_BIN_NAMES;
use teamproxy_core::lifecycle::{
    ensure_reauth_identity, service_owns_config, RestartPlan, SyncOutcome,
};
use teamproxy_core::providers::agy::{
    build_agy_run_env, login_agy_oauth, parse_agy_credentials, parse_agy_stored_login,
    read_agy_keychain_login, resolve_agy_bin, resolve_agy_oauth_client,
};
use teamproxy_core::providers::enrich::enrich_oauth_input as core_enrich_oauth_input;
use teamproxy_core::providers::anthropic::{
    claude_credentials_file, claude_settings_file,
    import_credentials as import_claude_credentials, login_anthropic_oauth,
};
use teamproxy_core::providers::codex::{
    assert_safe_codex_args, build_codex_proxy_args, codex_config_override_key, import_codex_credentials,
    resolve_codex_cli_bin, revoke_codex_refresh_token, CodexCredentials,
};
use teamproxy_core::providers::cursor::{
    build_cursor_run_env, login_cursor_browser, read_cursor_local_login, resolve_cursor_bin,
};
use teamproxy_core::providers::gateway::{
    build_gateway_run_env, check_route_prefix, resolve_account_base_url, GatewayPreset,
};
use teamproxy_core::providers::grok::{
    build_grok_run_env, login_grok_device, read_grok_auth_file, resolve_grok_bin,
};
use teamproxy_core::subscription::{
    apply_subscription_cancellation, cancellation_ends_at, selector_matches,
};
use teamproxy_core::tls::build_http_client;
use teamproxy_core::updater::{
    check_for_update, perform_self_update, unsupported_install_message, unsupported_reason_message,
    ReleaseSourceConfig, SelfUpdateOutcome, SelfUpdateTarget, UnsupportedInstallReason, UpdateError, UpdateEvent,
    UpdateFailureKind, UpdateInfo, CURRENT_VERSION, RELEASE_REPO,
};
use teamproxy_platform::{
    create_multicall_link, default_bin_dir, default_config_dir, default_tailscale_bin,
    is_process_alive, open_browser, plan_self_link, remove_multicall_link,
    self_binary_path, self_link_path, self_link_removable,
    write_atomic_file, SelfLinkPlan,
    ServiceConfig, TempDirGuard, SELF_LINK_NAME,
};
use teamproxy_server::auto_update_task::{live_checkers_at, UpdateChecker};
use teamproxy_server::lifecycle::{
    local_server_owned, local_server_port, port_accepts_tcp, probe_local_server,
    probe_local_server_with, purge_pool_with, respawn_daemon_local_server_with,
    install_pool_service, restart_local_server_with, start_local_server_with, stop_local_server,
    system_ops, verified_local_server, LifecycleError, LifecycleOps, LifecycleTimeouts, RestartReport, ServerLaunch,
    SharedOps, StopReport,
};
use teamproxy_server::remote::{
    apply_account_action_to_config, describe_reload, new_remote_token, normalize_client_url, parse_priority,
    remote_call, start_remote_relay_tracked, start_remote_relay_with_timeouts, tailscale_limit, tied_with,
    valid_remote_token, RelayTimeouts,
};
use teamproxy_server::upgrade_watcher::{
    ask_binary_version, current_process_supervision, watcher_for_this_process, BinaryUpgradeWatcher,
    HandOver, ProbeAnswer, UpgradeHost, UPGRADE_DRAIN_TIMEOUT,
};
use teamproxy_server::{start_proxy_server, TEAMPROXY_VERSION};

/// Multicall pool resolution from `argv[0]`, optional prefix in `argv[1]`, and `TEAMCLAUDE_PROVIDER`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedInvocation {
    pub pool: PoolKind,
    pub dedicated_mode: Option<PoolKind>,
    pub invoked_as_pool_alias: bool,
    pub args: Vec<String>,
}

/// The pool an `argv[1]` pool prefix names: a pool name (`claude`, `anthropic`, `codex`, …,
/// including the `pool_key` / provider strings daemon and service children are started with)
/// or a multicall alias name (`teamclaude`, …).
fn pool_prefix(arg: &str) -> Option<PoolKind> {
    let lower = arg.to_ascii_lowercase();
    let named = match lower.as_str() {
        "claude" | "anthropic" => Some(PoolKind::Anthropic),
        "codex" => Some(PoolKind::Codex),
        "agy" => Some(PoolKind::Agy),
        "grok" => Some(PoolKind::Grok),
        "cursor" | "build" => Some(PoolKind::Cursor),
        "gateway" | "gw" => Some(PoolKind::Gateway),
        _ => None,
    };
    named.or_else(|| {
        MULTICALL_BIN_NAMES
            .iter()
            .find(|(name, _)| *name == lower)
            .and_then(|(_, pool)| *pool)
    })
}

/// Contract with the processes teamproxy starts itself: a daemon child
/// ([`ServerLaunch::server_args`]) and an OS service ([`service_program_args`]) run
/// `<current exe> <pool> server …`. Whatever name that exe has (`teamproxy`, or an alias such
/// as `teamclaude`), this resolves back to the same pool and the `server` command.
pub fn resolve_multicall(argv: &[String]) -> ResolvedInvocation {
    let bin_stem = argv
        .first()
        .and_then(|a| Path::new(a).file_stem())
        .and_then(|s| s.to_str())
        .unwrap_or("teamproxy")
        .to_ascii_lowercase();

    let from_bin = MULTICALL_BIN_NAMES
        .iter()
        .find(|(name, _)| *name == bin_stem)
        .and_then(|(_, pool)| *pool);

    let mut rest: Vec<String> = argv.iter().skip(1).cloned().collect();
    let mut from_prefix = None;
    if let Some(prefix_pool) = rest.first().and_then(|a| pool_prefix(a)) {
        match from_bin {
            // Generic `teamproxy <pool> …`: the prefix picks the pool.
            None => {
                from_prefix = Some(prefix_pool);
                rest.remove(0);
            }
            // `teamclaude claude …` / `teamclaude anthropic …`: a redundant prefix for the
            // alias's own pool is dropped. Daemon children and OS services are started as
            // `<exe> <pool> server …`, and on macOS `current_exe()` may still be the alias
            // symlink (older service definitions certainly are).
            Some(bin_pool) if bin_pool == prefix_pool => {
                rest.remove(0);
            }
            // Another pool's name after an alias is a command/argument, never a re-route.
            Some(_) => {}
        }
    }

    let from_env = std::env::var("TEAMCLAUDE_PROVIDER")
        .ok()
        .and_then(|v| PoolKind::from_str_loose(&v));

    let pool = from_prefix
        .or(from_bin)
        .or(from_env)
        .unwrap_or(PoolKind::Anthropic);
    let dedicated_mode = pool.is_dedicated().then_some(pool);

    ResolvedInvocation {
        pool,
        dedicated_mode,
        invoked_as_pool_alias: from_bin.is_some() || from_prefix.is_some(),
        args: rest,
    }
}

/// The arguments teamproxy itself may read flags from: everything before the first `--`
/// (after it, arguments belong to the pool CLI / are positional).
fn before_double_dash(args: &[String]) -> &[String] {
    match args.iter().position(|a| a == "--") {
        Some(idx) => &args[..idx],
        None => args,
    }
}

/// Whether teamproxy's own switch `flag` was given (only before `--`: `run -- --json` passes
/// `--json` to the pool CLI and must not switch teamproxy's output to JSON).
pub fn has_flag_before_double_dash(args: &[String], flag: &str) -> bool {
    before_double_dash(args).iter().any(|a| a == flag)
}

/// Value of `--flag <val>` or `--flag=<val>` before any `--` separator.
pub(crate) fn flag_value_before_sep(args: &[String], flag: &str) -> Option<String> {
    let head = before_double_dash(args);
    for (i, a) in head.iter().enumerate() {
        if a == flag {
            return head.get(i + 1).cloned();
        }
        if let Some(val) = a.strip_prefix(&format!("{flag}=")) {
            return Some(val.to_string());
        }
    }
    None
}

/// Every value of a repeatable flag (`--header A --header B`, `--header=A`), before any `--`.
fn flag_values(args: &[String], flag: &str) -> Vec<String> {
    let head = before_double_dash(args);
    let prefix = format!("{flag}=");
    let mut out = Vec::new();
    let mut i = 0;
    while i < head.len() {
        if head[i] == flag {
            if let Some(v) = head.get(i + 1) {
                out.push(v.clone());
            }
            i += 2;
            continue;
        }
        if let Some(v) = head[i].strip_prefix(&prefix) {
            out.push(v.to_string());
        }
        i += 1;
    }
    out
}

/// A negative number (`-1`, `-2.5`) is a value, not a flag.
fn is_negative_number(arg: &str) -> bool {
    arg.strip_prefix('-')
        .is_some_and(|rest| !rest.is_empty() && rest.parse::<f64>().is_ok())
}

/// Positional arguments: flags (and the values of `value_flags`) are skipped only before `--`;
/// everything after `--` is positional, and negative numbers (`priority x -1`) are kept.
pub fn positional_args(args: &[String], value_flags: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip_next = false;
    let mut after_sep = false;
    for a in args {
        if after_sep {
            out.push(a.clone());
            continue;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if a == "--" {
            after_sep = true;
            continue;
        }
        if value_flags.iter().any(|f| a == f) {
            skip_next = true;
            continue;
        }
        if a.starts_with('-') && !is_negative_number(a) {
            continue;
        }
        out.push(a.clone());
    }
    out
}

/// The terminal `--json` error line every command prints: `{"done":true,"ok":false,…}` (the
/// `login`/`reauth` NDJSON stream ends on a `done` event; one-shot commands read `ok`). The
/// message is redacted — an upstream error text may echo a token.
pub fn json_error_line(code: &str, message: &str) -> String {
    format_login_done_err(code, &redact_log_line(message))
}

fn emit_json_err(code: &str, message: &str) -> i32 {
    println!("{}", json_error_line(code, message));
    1
}

/// A human-readable error on stderr, redacted like the JSON one.
fn eprint_redacted(message: &str) {
    eprintln!("{}", redact_log_line(message));
}

/// The subcommand and its arguments: no argument runs the pool CLI through an alias and the
/// server through `teamproxy`; a leading `--` or flag is a `run` argument.
fn select_command(inv: &ResolvedInvocation) -> (&str, &[String]) {
    match inv.args.first().map(String::as_str) {
        None => {
            if inv.invoked_as_pool_alias {
                ("run", &[][..])
            } else {
                ("server", &[][..])
            }
        }
        // Keep the `--` so `run` knows everything after it belongs to the pool CLI
        // (`teamclaude -- --config x` must not read `--config` as teamproxy's own flag).
        Some("--") => ("run", &inv.args[..]),
        Some(first)
            if first.starts_with('-')
                && !matches!(first, "-h" | "--help" | "-V" | "--version") =>
        {
            ("run", &inv.args[..])
        }
        Some(first) => (first, &inv.args[1..]),
    }
}

/// `tracing` filter used when `RUST_LOG` is unset: a long-running `server` records its
/// operational `info!` lines; one-shot commands stay quiet (`warn`).
pub const SERVER_LOG_FILTER: &str =
    "teamproxy=info,teamproxy_cli=info,teamproxy_server=info,teamproxy_core=info,warn";

/// The default log filter for this `argv` (see [`SERVER_LOG_FILTER`]).
pub fn default_log_filter(argv: &[String]) -> &'static str {
    let inv = resolve_multicall(argv);
    if select_command(&inv).0 == "server" {
        SERVER_LOG_FILTER
    } else {
        "warn"
    }
}

/// Top-level CLI execution returning process exit code.
pub async fn dispatch(argv: &[String]) -> i32 {
    let inv = resolve_multicall(argv);
    let (cmd, sub_args) = select_command(&inv);
    let as_json = has_flag_before_double_dash(sub_args, "--json");

    if matches!(cmd, "-h" | "--help" | "help") {
        print_help(inv.pool);
        return 0;
    }
    if matches!(cmd, "-V" | "--version" | "version") {
        println!("teamproxy {TEAMPROXY_VERSION}");
        return 0;
    }
    // Before any command runs: `-h`/`--help` only prints that command's usage (2026-12-16
    // `restart --help` restarted the server), and a lifecycle command refuses an argument it
    // does not take instead of skipping it.
    if let Some(help) = command_help(inv.pool, cmd, sub_args) {
        println!("{help}");
        return 0;
    }
    let refuse = |msg: String| {
        let msg = format!("[{cmd}] {msg} — 도움말: {} {cmd} --help", inv.pool.cli_name());
        if as_json {
            println!("{}", json_error_line("usage", &msg));
        } else {
            eprint_redacted(&msg);
        }
        2
    };
    if let Err(msg) = check_command_args(cmd, sub_args) {
        return refuse(msg);
    }

    // Subcommands that do not bind to a single pool config file.
    if cmd == "install" {
        return match parse_pools_flag(sub_args) {
            Ok(pools) => cmd_install(&pools, sub_args).await,
            Err(e) => refuse(e.to_string()),
        };
    }
    if cmd == "uninstall" {
        return match uninstall_pools(&inv, sub_args) {
            Ok(pools) => cmd_uninstall(&pools, sub_args).await,
            Err(e) => refuse(e.to_string()),
        };
    }
    if cmd == "gui" {
        return cmd_gui(sub_args);
    }
    if cmd == "statusline" {
        return cmd_statusline(inv.pool, sub_args).await;
    }
    if cmd == "doctor" {
        return crate::doctor::cmd_doctor(sub_args).await;
    }
    // Reads Antigravity's MCP config, not the pool config: works with the server off.
    if cmd == "gemini-mcp" {
        return crate::gemini_mcp::cmd_gemini_mcp(inv.pool, sub_args).await;
    }
    // Always the Codex pool's, whichever name it was called through.
    if cmd == "chatgpt-tools" {
        return crate::chatgpt_tools::cmd_chatgpt_tools(sub_args).await;
    }
    if cmd == "dot" {
        return crate::chatgpt_tools::cmd_dot_moved(sub_args);
    }
    if cmd == "cli" {
        return cmd_cli(&inv, sub_args).await;
    }
    if cmd == "self-update" {
        return cmd_self_update(sub_args).await;
    }

    let config_path = flag_value_before_sep(sub_args, "--config")
        .map(|p| teamproxy_platform::expand_tilde(&p))
        .unwrap_or_else(|| get_config_path(Some(inv.pool)));

    // Enforce dedicated pool vs config provider agreement before running any command.
    let on_disk = match load_config(&config_path) {
        Ok(c) => c,
        Err(e) => {
            if as_json {
                return emit_json_err("config_error", &e.to_string());
            }
            eprint_redacted(&format!("설정을 읽지 못했습니다({}): {e}", config_path.display()));
            return 1;
        }
    };
    if pool_config_mismatch(
        on_disk.as_ref().and_then(|c| c.provider.as_deref()),
        inv.dedicated_mode,
        on_disk.is_some(),
    ) {
        let msg = format!(
            "모드({})와 설정 파일({})의 provider({:?})가 일치하지 않습니다.",
            inv.pool.cli_name(),
            config_path.display(),
            on_disk.as_ref().and_then(|c| c.provider.as_deref())
        );
        if as_json {
            return emit_json_err("pool_config_mismatch", &msg);
        }
        eprint_redacted(&msg);
        return 1;
    }

    let res = match cmd {
        "server" => cmd_server(inv.pool, &config_path, sub_args).await,
        "stop" => cmd_stop(inv.pool, &config_path, sub_args).await,
        "restart" => cmd_restart(inv.pool, &config_path, sub_args).await,
        "run" => cmd_run(inv.pool, &config_path, sub_args, false).await,
        "resume" => cmd_run(inv.pool, &config_path, sub_args, true).await,
        "login" => cmd_login(inv.pool, &config_path, sub_args).await,
        "add" => cmd_add_gateway(inv.pool, &config_path, sub_args).await,
        "import" => cmd_import(inv.pool, &config_path, sub_args).await,
        "reauth" => cmd_reauth(inv.pool, &config_path, sub_args).await,
        "api" => cmd_api(inv.pool, &config_path, sub_args).await,
        "status" => cmd_status(inv.pool, &config_path, sub_args).await,
        "accounts" => cmd_accounts(inv.pool, &config_path, sub_args).await,
        "remove" => cmd_remove(inv.pool, &config_path, sub_args).await,
        "enable" => cmd_toggle_enabled(inv.pool, &config_path, sub_args, true).await,
        "disable" => cmd_toggle_enabled(inv.pool, &config_path, sub_args, false).await,
        "priority" => cmd_priority(inv.pool, &config_path, sub_args).await,
        "rename" => cmd_rename(inv.pool, &config_path, sub_args).await,
        "use" => cmd_use(inv.pool, &config_path, sub_args).await,
        "reload" => cmd_reload(inv.pool, &config_path, sub_args).await,
        "subscription" => cmd_subscription(inv.pool, &config_path, sub_args).await,
        "env" => cmd_env(inv.pool, &config_path, sub_args).await,
        "byok" => cmd_byok(inv.pool, &config_path, sub_args).await,
        "remote" => run_remote(inv.pool, &config_path, sub_args, &default_tailscale_bin()).await,
        other => {
            let msg = format!("알 수 없는 명령입니다: {other}");
            if as_json {
                return emit_json_err("usage", &msg);
            }
            eprint_redacted(&format!("{msg}\n도움말: {} --help", inv.pool.cli_name()));
            return 1;
        }
    };

    match res {
        Ok(code) => code,
        Err(e) => {
            if as_json {
                emit_json_err("error", &e.to_string())
            } else {
                eprint_redacted(&format!("[{}] 오류: {e}", inv.pool.cli_name()));
                1
            }
        }
    }
}

/// Commands whose arguments belong to the pool CLI: their `-h`/`--help` is the CLI's own.
const PASSTHROUGH_COMMANDS: &[&str] = &["run", "resume"];

const KNOWN_NON_PASSTHROUGH_COMMANDS: &[&str] = &[
    "install",
    "uninstall",
    "gui",
    "statusline",
    "doctor",
    "chatgpt-tools",
    "gemini-mcp",
    "cli",
    "self-update",
    "server",
    "stop",
    "restart",
    "login",
    "add",
    "import",
    "reauth",
    "api",
    "status",
    "accounts",
    "remove",
    "enable",
    "disable",
    "priority",
    "rename",
    "use",
    "reload",
    "subscription",
    "env",
    "byok",
    "remote",
];

/// `cmd`'s usage when `args` ask for it with `-h`/`--help` before `--`: that command's entries
/// of the top-level help (`self-update` and `cli` keep their own fuller text). For any known
/// command, if no matching help entry is found, falls back to the full `help_text(pool)` instead
/// of failing open and executing the command. `None` only for `run`/`resume` (the pool CLI's
/// help), without a help request, or for an unknown command (refused as unknown).
pub fn command_help(pool: PoolKind, cmd: &str, args: &[String]) -> Option<String> {
    let text = help_text(pool);
    command_help_from_text(pool, cmd, args, &text)
}

fn command_help_from_text(pool: PoolKind, cmd: &str, args: &[String], text: &str) -> Option<String> {
    if PASSTHROUGH_COMMANDS.contains(&cmd)
        || !before_double_dash(args).iter().any(|a| matches!(a.as_str(), "-h" | "--help"))
    {
        return None;
    }
    match cmd {
        "self-update" => Some(self_update_help()),
        "cli" => Some(CLI_USAGE.to_string()),
        _ => {
            let entries = help_entries(text, cmd);
            if !entries.is_empty() {
                Some(format!(
                    "사용법:\n{}\n도움말: {} --help",
                    entries.join("\n"),
                    pool.cli_name()
                ))
            } else if KNOWN_NON_PASSTHROUGH_COMMANDS.contains(&cmd) {
                Some(help_text(pool))
            } else {
                None
            }
        }
    }
}

/// The entries of `help` (a line indented two spaces plus its deeper-indented continuation
/// lines) whose first word names `cmd` — `enable|disable <이름>` names both.
fn help_entries<'a>(help: &'a str, cmd: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut in_entry = false;
    for line in help.lines() {
        let body = line.trim_start();
        let indent = line.len() - body.len();
        if indent == 2 {
            in_entry = body
                .split_whitespace()
                .next()
                .is_some_and(|word| word.split('|').any(|name| name == cmd));
        } else if indent < 2 {
            in_entry = false;
        }
        if in_entry {
            out.push(line);
        }
    }
    out
}

/// The arguments a server lifecycle command or `install`/`uninstall` takes: switches, then flags
/// with a value (`--port N` or `--port=N`). `None`: the command is not checked here. The callers
/// that must keep working are listed in the `real_lifecycle_invocations_are_never_refused` test.
fn lifecycle_args(cmd: &str) -> Option<(&'static [&'static str], &'static [&'static str])> {
    match cmd {
        // `--headless` does nothing: the old Node server's flag, still in the Linux machines'
        // `systemd --user` units (`teamclaude server --headless`), which cannot be changed.
        "server" => Some((&["--daemon", "--json", "--headless"], &["--port", "--host", "--config"])),
        "stop" => Some((&["--json"], &["--config"])),
        "restart" => Some((&["--json", "--headless"], &["--port", "--host", "--config"])),
        "install" => Some((&["--service", "--no-clis", "--json"], &["--pools", "--config-dir", "--bin-dir"])),
        "uninstall" => Some((&["--purge", "--json"], &["--pools", "--config-dir", "--bin-dir"])),
        _ => None,
    }
}

/// `Err` naming the first argument a command of [`lifecycle_args`] does not take, or a flag whose
/// value is missing or empty (they used to skip it, so a mistyped flag still started, stopped or
/// restarted the server, and `uninstall --pool claude --purge` deleted every pool). Other
/// commands pass.
pub fn check_command_args(cmd: &str, args: &[String]) -> std::result::Result<(), String> {
    let Some((switches, value_flags)) = lifecycle_args(cmd) else {
        return Ok(());
    };
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let a = arg.as_str();
        if switches.contains(&a) {
            continue;
        }
        let (flag, inline) = a.split_once('=').map_or((a, None), |(f, v)| (f, Some(v)));
        if !value_flags.contains(&flag) {
            return Err(format!("알 수 없는 인자입니다: {a}"));
        }
        let value = inline.or_else(|| it.next().map(String::as_str).filter(|v| !v.starts_with("--")));
        if value.is_none_or(|v| v.trim().is_empty()) {
            return Err(format!("{flag} 값이 없습니다"));
        }
    }
    Ok(())
}

fn print_help(pool: PoolKind) {
    println!("{}", help_text(pool));
}

fn help_text(pool: PoolKind) -> String {
    let cli = pool.cli_name();
    format!(
        r#"{title} (teamproxy {TEAMPROXY_VERSION}) — 순수 Rust 멀티풀 프록시 CLI

사용법:
  {cli} [명령] [옵션]

서버 & 실행:
  server [--daemon] [--port N] [--host ADDR] [--json]  프록시 서버 시작
  stop [--json]                                실행 중 서버 중지
  restart [--port N] [--host ADDR] [--json]    서버 재시작
  run [-- <CLI 인자...>]                       풀 프록시를 통해 CLI 실행 (서버 자동 기동)
  resume <SESSION_ID> [-- <CLI 인자...>]       세션 재개

계정 관리:
  login [--name <이름>] [--device-auth] [--json]  계정 로그인
  import [--file <경로>] [--name <이름>] [--json] 기존 로컬 로그인 가져오기
  add --preset <openrouter|opengateway|custom> --name <이름> [--api-key <키>] [--url <URL>] [--route <접두>]… [--json]
      게이트웨이 풀(teamgateway) 전용: API 키 계정 추가
      (--route /v1/videos: 그 경로의 요청만, 그 경로는 이 계정만 맡음. 여러 번 줄 수 있음)
      (--api-key를 빼면 키를 화면에 안 보이게 묻거나, 파이프로 준 표준 입력에서 읽음)
  reauth <이름> [--json]                          동일 계정 신원 검증 재로그인
  status [--json]                                 풀 상태 확인
  accounts [--json]                               계정 목록 확인
  enable|disable <이름> [--json]                  계정 활성/비활성
  priority <이름> <숫자|top|auto> [--json]        우선순위 설정
  rename <번호|이름> <새 이름> [--json]           계정 이름 변경
  use <번호|이름|auto> [--json]                   수동 계정 전환 / 자동 복귀
  remove <이름> [--json]                          계정 삭제
  reload [--json]                                 전 계정 쿼터 강제 재측정
  subscription <이름> cancel|clear|disabled|ok    구독 해지/비활성 추적

BYOK & 원격:
  byok on|off|rotate [--shared]|status [--allow-local-without-key] [--json]
      BYOK 고정키 자동 생성·켜기·끄기·교체·상태 조회
  byok shared status|rotate [--json]
      전 풀 공용 BYOK 마스터 키 상태 조회·재발급
  byok auth set --user <아이디> (--password <비밀번호> | --password-stdin) [--json]
      공용 BYOK HTTP Basic Auth 계정 설정
  byok auth clear [--json]
      공용 BYOK HTTP Basic Auth 해제
  remote on [--allow-login <로그인,...>] [--port N]|off|status|token [--rotate]|use <URL> [--off]
      Tailscale serve 원격 접근 및 원격 클라이언트 모드
      (--allow-login 생략 시 현재 tailscale 로그인을 자동 허용)
  api <METHOD> <PATH> [--data JSON] [--header "이름: 값"]...  프록시 경유 API 호출
  env                                             셸 환경변수 export 출력

설치 & 도구:
  statusline [--mcp] [--pool <풀>] [--width N]    터미널/Codex MCP 상태줄
  install [--pools claude,codex,agy,grok,cursor,gateway] [--service] [--no-clis] [--json]
                                                  (없는 Claude Code·Codex·agy CLI는 공식 설치기로 자동 설치, --no-clis로 생략)
  uninstall [--pools <풀,...|all>] [--purge] [--json]
      풀 별칭({cli} uninstall)으로 부르면 그 풀만, --pools가 있으면 그 풀들만 제거. 모르는 인자는 거절
      --purge: 그 풀 서버를 끄고 계정 설정까지 삭제 (풀을 적어야 함, 전부는 --pools all). 못 끄면 설정을 남김
  doctor [--json]                                 읽기 전용 자가진단 (설정·서버·서비스·계정·PATH)
  gui                                             데스크톱 GUI 실행
  self-update [--check] [--force] [--json]
      TeamProxy 자체 업데이트: 최신 릴리스 Ed25519 서명·SHA-256 검증 후 원자적 교체
      --check 확인만 · --force 같은 버전 재설치 · 실행 중 서버는 유휴 시 자동 전환
  self-update --auto on|off|status [--json]       자동 업데이트 켜기·끄기·조회 (GUI와 같은 설정)

ChatGPT에서 이 컴퓨터의 파일 보기 · 일 맡기기 (teamcodex 서버가 OpenAI 공식 터널로 연결):
  chatgpt-tools [status|on|off] [--json]          상태와 다음 할 일 · 켜기 · 끄기(다음 호출부터 거절)
  chatgpt-tools setup [--json]                    터널 ID와 API 키를 물어 저장 (파이프면 두 줄로)
  chatgpt-tools folders [add|remove <경로>] [--json]
      보여 줄 git 저장소 (처음엔 없음 · git이 추적하는 파일만, 비밀 파일 꼴은 제외)
  chatgpt-tools pair|reset-owner [--json]         5분 안에 처음 부른 ChatGPT 계정 하나만 허용 · 연결 지우기
  chatgpt-tools log [--limit <개수>] [--json]     접근 기록 (시각·도구·프로젝트·경로·허용/거절)
  chatgpt-tools tasks [on|off|list|show <id>|apply <id>|discard <id>|cancel <id>] [--json]
      일 맡기기 (따로 켬 · 폴더의 사본에서 Codex가 네트워크 없이 일함) · 결과 보기 · 적용 · 버리기 · 멈추기
      원래 폴더는 apply를 해야만 바뀜. git add·커밋은 하지 않음
  chatgpt-tools clear-old-data [--json]           없어진 Dot 연동이 남긴 대화 기록 지우기

Gemini 웹 MCP (Antigravity · teamagy 전용):
  gemini-mcp install|status|uninstall [--json]
      Antigravity MCP 설정(~/.gemini/config/mcp_config.json)에 teamproxy-gemini 등록·확인·해제
      (등록이 켜짐/꺼짐 스위치 — 해제하면 Gemini 웹에 요청하지 않음)
  gemini-mcp accounts [scan|list|usage [<계정>]|enable <계정>|disable <계정>|priority <계정> <n>] [--json]
      EGO 브라우저 프로필 스캔·목록·사용량 조회·활성/비활성·우선순위 관리 (에이전트/일반 채팅 자동 감지)
      (<계정>: 프로필 id 우선, 없으면 1부터 시작하는 목록 번호 · <n>: 1 이상의 우선순위)
  gemini-mcp relay install|status|uninstall|default on|off|status|on <대화키>|off <대화키>|effort <대화키> <강도>|new <대화키> [--json]
      Antigravity 중계 플러그인(/gemini-web · /gemini-web-new · /gemini-web-off · /gemini-web-effort) 설치·확인·해제·항상 중계·대화별 제어
      (relay on / default on 옵션: [--account <계정>] [--model <모델>] [--effort <강도>])
  gemini-mcp serve                                Antigravity가 띄우는 stdio MCP 서버 (직접 실행할 일 없음)
  사용 흐름: install(또는 GUI 「Antigravity」 화면에서 등록) → Antigravity에서 /mcp로 teamproxy-gemini
      도구 5개가 보이면 「Gemini 웹에 맡겨」처럼 명시적으로 위임 (작업은 한 번에 하나)

외부 AI CLI (claude · codex · agy · grok · cursor-agent):
  cli status [--json]                             설치 여부·버전·경로·공식 설치 주소 (풀 별칭이면 그 풀만)
  cli install <claude|codex|agy|grok|cursor|all> [--force] [--json]
      공식 설치기로 필요한 CLI만 설치 (이미 있으면 건너뜀, --force는 재설치·업데이트)
      풀 별칭에서는 이름 생략 가능: {cli} cli install"#,
        title = pool.display_title()
    )
}

// ── Live server discovery & reload helper ────────────────────────────────

/// Tell the local server of `config_path` (on the port it is bound to) about a config change,
/// through the shared lifecycle (HTTP sync, then SIGHUP to the verified process only).
async fn notify_running_server_sync(
    pool: PoolKind,
    config_path: &Path,
    cfg: &TeamProxyConfig,
) -> SyncOutcome {
    let port = local_server_port(config_path, cfg).await;
    let outcome =
        teamproxy_server::lifecycle::notify_running_server_sync(pool, config_path, port).await;
    tracing::info!(
        config = %config_path.display(),
        port,
        outcome = ?outcome,
        "running server notified of config change"
    );
    outcome
}

/// The local proxy key for a call to the server [`probe_running_server`] found — only when it
/// is the verified `.server.json` process (`verified_pid`); a port holder that could not be
/// verified never receives the key.
pub fn local_proxy_key(cfg: &TeamProxyConfig, verified_pid: Option<u32>) -> Option<String> {
    verified_pid?;
    cfg.proxy.api_key.clone().filter(|k| !k.is_empty())
}

/// Guidance printed when a local server answers HTTP 401 after we intentionally withheld
/// `cfg.proxy.api_key` because `.server.json` could not be verified (e.g. a legacy pre-state
/// server). Returns `None` in remote mode, on non-401 answers, when verified, or when no
/// `proxy.apiKey` is configured.
pub fn unverified_local_auth_hint(
    pool: PoolKind,
    cfg: &TeamProxyConfig,
    verified_pid: Option<u32>,
    status: reqwest::StatusCode,
) -> Option<String> {
    if status != reqwest::StatusCode::UNAUTHORIZED || cfg.client.is_some() || verified_pid.is_some()
    {
        return None;
    }
    if cfg
        .proxy
        .api_key
        .as_deref()
        .is_none_or(|k| k.trim().is_empty())
    {
        return None;
    }
    Some(format!(
        "로컬 서버 상태 파일(.server.json)을 확인하지 못해 보안상 proxy.apiKey를 전송하지 않았습니다. '{} restart'로 서버를 재기동하세요.",
        pool.cli_name()
    ))
}

/// What a [`SyncOutcome`] means, for human output.
pub fn sync_outcome_ko(outcome: SyncOutcome) -> &'static str {
    match outcome {
        SyncOutcome::NotRunning => "서버가 꺼져 있어 설정 파일에만 저장했습니다 (다음 시작 때 적용)",
        SyncOutcome::LiveReloaded => "실행 중인 서버에 즉시 반영했습니다",
        SyncOutcome::RestartRequired => {
            "실행 중인 서버에 바로 반영하지 못했습니다 — `restart`로 다시 시작하세요"
        }
    }
}

/// What switching the remote-client mode (`remote use` / `use --off`) did to a running local
/// server: nothing ran (`config_only`), it was restarted into the new mode (`restarted`), or the
/// restart failed (`restart_failed`, the config change is kept).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModeSwitch {
    ConfigOnly,
    Restarted { port: u16, pid: Option<u32> },
    /// The config changed, but what holds the local port could not be verified as this
    /// config's server: it was left alone (no restart, no signal) — check it by hand.
    ManualCheck { port: u16 },
    RestartFailed(String),
}

/// Whether `remote use` / `use --off` really changed the client mode (mode, URL or token):
/// an unchanged config needs no restart unless the running server's actual mode drifted.
pub fn client_mode_changed(before: Option<&RemoteClientConfig>, after: Option<&RemoteClientConfig>) -> bool {
    let key = |c: Option<&RemoteClientConfig>| c.map(|c| (c.url.clone(), c.token.clone()));
    key(before) != key(after)
}

/// Non-secret 64-bit FNV-1a fingerprint of a remote client target (`url` + `token`) embedded in
/// the relay's `.server.json` `lifecycle_id` so a retried `remote use` detects target drift even
/// when the config file already holds the new target.
fn relay_client_fingerprint(client: &RemoteClientConfig) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in client
        .url
        .as_bytes()
        .iter()
        .chain(std::iter::once(&0u8))
        .chain(client.token.as_bytes().iter())
    {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

fn relay_lifecycle_id(pid: u32, client: &RemoteClientConfig) -> String {
    format!("relay-{pid}-{}", relay_client_fingerprint(client))
}

/// Whether a verified running server's `.server.json` matches the desired `cfg.client` mode
/// (local pool server vs remote relay for the saved URL + token).
pub fn running_server_matches_client_mode(
    state: &teamproxy_core::config::ServerStateFile,
    wanted_client: Option<&RemoteClientConfig>,
) -> bool {
    let lid = state.lifecycle_id.as_deref().unwrap_or("");
    let is_relay = lid.starts_with("relay-");
    match wanted_client {
        None => !is_relay,
        Some(client) => {
            if !is_relay {
                return false;
            }
            let rest = &lid["relay-".len()..];
            match rest.split_once('-') {
                Some((_, fp)) => fp == relay_client_fingerprint(client),
                None => true,
            }
        }
    }
}

impl ModeSwitch {
    pub fn applied_label(&self) -> &'static str {
        match self {
            ModeSwitch::ConfigOnly => "config_only",
            ModeSwitch::Restarted { .. } => "restarted",
            ModeSwitch::ManualCheck { .. } => "manual_check",
            ModeSwitch::RestartFailed(_) => "restart_failed",
        }
    }

    /// Fields merged into the command's `--json` result.
    pub fn json_fields(&self) -> Value {
        match self {
            ModeSwitch::ConfigOnly => json!({ "applied": self.applied_label() }),
            ModeSwitch::Restarted { port, pid } => {
                json!({ "applied": self.applied_label(), "port": port, "pid": pid })
            }
            ModeSwitch::ManualCheck { port } => json!({
                "applied": self.applied_label(),
                "port": port,
                "notice": manual_check_notice(*port),
            }),
            ModeSwitch::RestartFailed(msg) => json!({
                "applied": self.applied_label(),
                "restartError": redact_log_line(msg),
            }),
        }
    }

    pub fn exit_code(&self) -> i32 {
        i32::from(matches!(self, ModeSwitch::RestartFailed(_)))
    }
}

fn manual_check_notice(port: u16) -> String {
    format!(
        "설정은 저장했습니다. 포트 {port}를 쓰는 프로세스를 이 설정의 teamproxy 서버로 확인할 수 없어 다시 시작하지 않았습니다 — 직접 확인한 뒤 `restart`로 다시 시작하세요."
    )
}

/// After `remote use` / `use --off` saved the config (`changed`: [`client_mode_changed`]): a
/// running local server (pool server or relay) still runs the old mode, so restart it now
/// through the shared lifecycle — only when the mode really changed and the server is provably
/// this config's (verified `.server.json` process or the owning OS service). An unverifiable
/// holder of the port is left alone ([`ModeSwitch::ManualCheck`]).
async fn apply_mode_switch(pool: PoolKind, config_path: &Path, changed: bool) -> ModeSwitch {
    let cfg = match load_config(config_path) {
        Ok(c) => c.unwrap_or_else(|| TeamProxyConfig::create_default(pool)),
        Err(e) => {
            return if changed {
                ModeSwitch::RestartFailed(e.to_string())
            } else {
                ModeSwitch::ConfigOnly
            };
        }
    };
    let port = local_server_port(config_path, &cfg).await;
    let probe = probe_local_server(config_path, port).await;
    if !probe.running() {
        return ModeSwitch::ConfigOnly;
    }
    if !changed {
        // Retry restart if a previous `remote use` / `use --off` saved the config and failed to
        // restart, leaving the running verified server in the old mode or pointing at an old target.
        let drifted = match verified_local_server(config_path).await {
            Some(state) => !running_server_matches_client_mode(&state, cfg.client.as_ref()),
            None => false,
        };
        if !drifted {
            return ModeSwitch::ConfigOnly;
        }
    }
    match local_server_owned(pool, config_path, &probe).await {
        Ok(true) => {}
        Ok(false) => return ModeSwitch::ManualCheck { port },
        Err(e) => return ModeSwitch::RestartFailed(e.to_string()),
    }
    let launch = match canonical_current_exe() {
        Ok(exe) => ServerOverrides::default().launch(exe),
        Err(e) => return ModeSwitch::RestartFailed(e.to_string()),
    };
    match restart_server(pool, config_path, &launch).await {
        Ok((report, pid)) => ModeSwitch::Restarted { port: report.port, pid },
        Err(e) => ModeSwitch::RestartFailed(e.to_string()),
    }
}

/// Copy the fields of the object `extra` into the object `out`.
fn merge_json(out: &mut Value, extra: Value) {
    if let (Some(dst), Value::Object(src)) = (out.as_object_mut(), extra) {
        dst.extend(src);
    }
}

fn print_mode_switch(pool: PoolKind, switch: &ModeSwitch) {
    let title = pool.display_title();
    match switch {
        ModeSwitch::ConfigOnly => {}
        ModeSwitch::Restarted { port, pid } => println!(
            "[{title}] 실행 중이던 로컬 서버를 새 모드로 다시 시작했습니다 (포트 {port}{}).",
            pid.map(|p| format!(", pid {p}")).unwrap_or_default()
        ),
        ModeSwitch::ManualCheck { port } => println!("[{title}] {}", manual_check_notice(*port)),
        ModeSwitch::RestartFailed(msg) => eprint_redacted(&format!(
            "[{title}] 설정은 저장했지만 로컬 서버를 다시 시작하지 못했습니다: {msg} — `restart`로 다시 시도하세요."
        )),
    }
}

fn format_opt_pid(pid: Option<u32>) -> String {
    match pid {
        Some(p) => format!(" (pid {p})"),
        None => String::new(),
    }
}

// ── Server lifecycle commands ────────────────────────────────────────────

/// `--port` / `--host` given on the command line; applied to the in-process config and passed
/// on to a daemon child so the parent probes the same address the child binds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerOverrides {
    pub port: Option<u16>,
    pub host: Option<String>,
}

impl ServerOverrides {
    pub fn from_args(args: &[String]) -> Result<Self> {
        let port = match flag_value_before_sep(args, "--port") {
            Some(raw) => Some(
                raw.parse::<u16>()
                    .map_err(|_| anyhow!("--port 값이 올바르지 않습니다: {raw}"))?,
            ),
            None => None,
        };
        let host = flag_value_before_sep(args, "--host").filter(|h| !h.trim().is_empty());
        Ok(Self { port, host })
    }

    /// `--port 0`: the OS picks the port and the server's `.server.json` names the one it got.
    /// (A config `proxy.port` of 0 still means the pool's default port.)
    pub fn any_port(&self) -> bool {
        self.port == Some(0)
    }

    /// The port this server binds or is probed on: the override, else the config's effective port
    /// — `0` (the OS picks) for `--port 0`.
    pub fn listen_port(&self, cfg: &TeamProxyConfig) -> u16 {
        if self.any_port() {
            0
        } else {
            cfg.effective_port()
        }
    }

    pub fn apply(&self, cfg: &mut TeamProxyConfig) {
        if let Some(p) = self.port {
            cfg.proxy.port = p;
        }
        if let Some(ref h) = self.host {
            cfg.proxy.host = Some(h.clone());
        }
    }

    /// How the shared lifecycle starts a daemon that binds exactly what the parent will probe.
    pub fn launch(&self, cli_bin: PathBuf) -> ServerLaunch {
        ServerLaunch {
            cli_bin,
            port_override: self.port,
            host_override: self.host.clone(),
        }
    }
}

/// The real binary behind this process. macOS `current_exe()` can return the alias symlink
/// (`~/.local/bin/teamclaude`); children and OS services must run the binary itself.
pub(crate) fn canonical_current_exe() -> Result<PathBuf> {
    teamproxy_platform::resolve_current_exe()
        .map_err(|e| anyhow!("실행 파일 경로를 정규화하지 못했습니다: {e}"))
}

/// argv (after the program) an OS service runs the pool server with.
pub use teamproxy_core::lifecycle::service_program_args;

async fn cmd_server(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let overrides = ServerOverrides::from_args(args)?;
    let as_json = has_flag_before_double_dash(args, "--json");
    let is_daemon_spawner = has_flag_before_double_dash(args, "--daemon");
    // Capture the launch binary's fingerprint at the very top of `cmd_server` (before config
    // I/O, running-server probes, cleanup, relay bind, or `start_proxy_server`) so a binary swap
    // occurring during startup is never missed (#185, low #24). Skip for `--daemon`, which only
    // spawns the background daemon child and returns immediately.
    let (launch_exe, (mut upgrade, plan)) = if is_daemon_spawner {
        (None, (None, None))
    } else {
        let exe = canonical_current_exe().ok();
        let parts = upgrade_watcher_parts(pool, exe.clone());
        (exe, parts)
    };

    let mut cfg = load_or_create_config(config_path, pool)?;
    overrides.apply(&mut cfg);

    if is_daemon_spawner {
        return spawn_daemon_server(pool, config_path, &cfg, &overrides, as_json).await;
    }

    // `--port 0` names no port to probe: only this config's own verified server counts.
    let running = if overrides.any_port() {
        verified_local_server(config_path).await.map(|s| (s.port, Some(s.pid), Value::Null))
    } else {
        probe_running_server(config_path, &cfg).await
    };
    if let Some((port, pid, _)) = running {
        return Err(anyhow!(
            "포트 {port}에서 이미 {} 서버가 실행 중입니다{}.",
            pool.display_title(),
            format_opt_pid(pid)
        ));
    }

    // In remote client mode, bind a local streaming relay on `127.0.0.1:{port}` that forwards
    // requests (including `/teamproxy/*`, `/v1/*`, `/byok/v1/*`) to the remote pool server so
    // both remote pooling and local port access work seamlessly together.
    // A binary swapped by a self-update is picked up once this server is idle (graceful
    // drain-and-restart); headless servers also run the machine-wide update check themselves.
    let _ = tokio::task::spawn_blocking(teamproxy_platform::cleanup_old_update_files).await;
    let auto_update = teamproxy_server::auto_update_task::spawn_headless_auto_update(pool);

    if let Some(ref remote_client) = cfg.client {
        let port = overrides.listen_port(&cfg);
        let (bound_port, shut_tx, open_connections) = start_remote_relay_tracked(
            port,
            remote_client.url.clone(),
            remote_client.token.clone(),
            RelayTimeouts::from_config(&cfg),
        )
        .await?;
        let pid = std::process::id();
        let (start_token, start_token_utc) = teamproxy_core::config::server_start_tokens(pid);
        let _ = teamproxy_core::config::write_server_state(
            config_path,
            &teamproxy_core::config::ServerStateFile {
                pid,
                port: bound_port,
                provider: pool.as_provider_str().to_string(),
                started_at: chrono::Utc::now().to_rfc3339(),
                start_token,
                start_token_utc,
                lifecycle_id: Some(relay_lifecycle_id(pid, remote_client)),
                config_path: Some(config_path.to_string_lossy().to_string()),
                supervision: Some(current_process_supervision(pool).to_server_supervision()),
                // A relay holds no `proxy.apiKey` of its own and never answers the identity
                // challenge; GUI/CLI talk to a relay with the remote `client.token`.
                identity_proof: None,
            },
        );
        if as_json {
            println!("{}", server_up_json(bound_port, Some(pid), false));
        } else {
            println!(
                "[{}] 원격 중계 서버가 시작되었습니다: http://127.0.0.1:{bound_port} -> {}",
                pool.display_title(),
                remote_client.url
            );
        }
        let upgraded = wait_for_verified_upgrade_with(
            pool,
            &mut upgrade,
            &*open_connections,
            launch_exe.as_deref(),
            async {
                let mut watcher = teamproxy_platform::SignalWatcher::new();
                while !matches!(watcher.next().await, teamproxy_platform::ProcessSignal::Shutdown) {}
            },
            ask_binary_version,
        )
        .await;
        let drained = drain_remote_relay(&shut_tx, &open_connections, UPGRADE_DRAIN_TIMEOUT).await;
        if !drained {
            let remaining = open_connections.load(Ordering::Acquire);
            tracing::warn!(
                "[{}] 원격 중계 드레인 제한 시간({}초) 초과 — 남은 연결 {remaining}개",
                pool.display_title(),
                UPGRADE_DRAIN_TIMEOUT.as_secs()
            );
        }
        clear_server_state(config_path);
        if let Some(task) = auto_update {
            task.abort();
        }
        let (Some(version), Some(plan), Some(exe)) = (upgraded, plan, launch_exe) else {
            return Ok(0);
        };
        // The accept loop stops asynchronously; the new server must find the port free.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while port_accepts_tcp(bound_port).await && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        return hand_over_after_upgrade(pool, config_path, &cfg, &overrides, exe, plan, &version).await;
    }

    let daemon_cfg = cfg.clone();
    let handle = start_proxy_server(cfg, Some(config_path.to_path_buf()), true).await?;
    if as_json {
        println!("{}", server_up_json(handle.port, Some(std::process::id()), false));
    } else {
        println!(
            "[{}] 프록시 서버가 시작되었습니다: http://{}:{}",
            pool.display_title(),
            handle.addr.ip(),
            handle.port
        );
    }

    // Wait for Ctrl-C / SIGTERM (SIGHUP reloads the whole config: accounts, remote, byok, proxy
    // key) or for an installed upgrade with no request in flight.
    let upgraded = wait_for_verified_upgrade_with(
        pool,
        &mut upgrade,
        &handle,
        launch_exe.as_deref(),
        wait_for_shutdown_signal(&handle),
        ask_binary_version,
    )
    .await;
    if let Some(task) = auto_update {
        task.abort();
    }
    if !as_json {
        println!("[{}] 요청 드레인 후 서버를 종료합니다...", pool.display_title());
    }
    let drain = if upgraded.is_some() { UPGRADE_DRAIN_TIMEOUT } else { Duration::from_secs(10) };
    handle.shutdown(drain).await;
    match (upgraded, plan, launch_exe) {
        (Some(version), Some(plan), Some(exe)) => {
            hand_over_after_upgrade(pool, config_path, &daemon_cfg, &overrides, exe, plan, &version).await
        }
        _ => Ok(0),
    }
}

/// The binary upgrade watcher for this server process (none when its binary is unknown) and
/// the hand-over it may take (`None` = it only shows `pendingUpgrade`).
fn upgrade_watcher_parts(
    pool: PoolKind,
    launch_exe: Option<PathBuf>,
) -> (Option<BinaryUpgradeWatcher>, Option<HandOver>) {
    match launch_exe {
        Some(exe) => {
            let (watcher, plan) = watcher_for_this_process(pool, exe);
            (Some(watcher), plan)
        }
        None => (None, None),
    }
}

/// Close the remote relay accept loop first (`shut_tx.send(true)`) and wait up to `timeout`
/// until all in-flight client connections finish (`open_connections == 0`). Returns `true` when
/// drained cleanly to zero, or `false` if `timeout` elapsed with connections still open.
async fn drain_remote_relay(
    shut_tx: &tokio::sync::watch::Sender<bool>,
    open_connections: &AtomicUsize,
    timeout: Duration,
) -> bool {
    let _ = shut_tx.send(true);
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if open_connections.load(Ordering::Acquire) == 0 {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let step = Duration::from_millis(25).min(deadline - now);
        tokio::time::sleep(step).await;
    }
}

/// [`BinaryUpgradeWatcher::wait_until_idle_ready`], or never without a watcher.
async fn wait_upgrade_idle_ready(
    watcher: Option<&mut BinaryUpgradeWatcher>,
    host: &dyn UpgradeHost,
) -> String {
    match watcher {
        Some(w) => w.wait_until_idle_ready(host).await,
        None => std::future::pending().await,
    }
}

/// Wait for either a shutdown signal or an idle upgrade whose replacement binary passes a
/// pre-shutdown probe (`ask_binary_version`) **before** arming draining:
/// 1. Wait for continuous idleness (`wait_until_idle_ready`, draining stays `false`).
/// 2. Run `probe` via `spawn_blocking` while racing `shutdown` (so requests keep flowing and a
///    shutdown signal during the probe is never lost — audit #1 + low #21).
/// 3. If the probe fails, never arm draining, keep `pendingUpgrade` intact, reject the broken
///    fingerprint, log the error, and keep running (#52). A file that only gave no answer is asked
///    again later by the watcher.
/// 4. Only after the probe succeeds, call `host.try_begin_upgrade_drain()` atomically; if a
///    request raced in during the probe (`false`), loop back to idle waiting.
async fn wait_for_verified_upgrade_with<H, S, P, A>(
    pool: PoolKind,
    watcher: &mut Option<BinaryUpgradeWatcher>,
    host: &H,
    launch_exe: Option<&Path>,
    shutdown: S,
    probe: P,
) -> Option<String>
where
    H: UpgradeHost,
    S: std::future::Future<Output = ()>,
    P: Fn(&Path) -> A + Send + Sync + Clone + 'static,
    A: Into<ProbeAnswer> + Send + 'static,
{
    tokio::pin!(shutdown);
    loop {
        let version = tokio::select! {
            _ = &mut shutdown => return None,
            v = wait_upgrade_idle_ready(watcher.as_mut(), host) => v,
        };
        let probe_ok = match launch_exe {
            None => true,
            Some(exe) => {
                let exe_owned = exe.to_path_buf();
                let probe_fn = probe.clone();
                let probe_task = tokio::task::spawn_blocking(move || probe_fn(&exe_owned));
                let reported = tokio::select! {
                    _ = &mut shutdown => return None,
                    res = probe_task => res.map_or(ProbeAnswer::NoAnswer, Into::into),
                };
                let current_version = watcher
                    .as_ref()
                    .map(|w| w.current_version())
                    .unwrap_or(teamproxy_server::TEAMPROXY_VERSION);
                let ok = reported
                    .version()
                    .is_some_and(|v| teamproxy_core::updater::is_newer_version(current_version, v));
                if !ok {
                    host.set_pending_upgrade(Some(version.clone()));
                    let msg = format!(
                        "[{}] 새 실행 파일({}) 사전 점검 실패(보고 판: {:?}) — 서버를 내리지 않고 계속 실행합니다 (대기 판: {version}).",
                        pool.display_title(),
                        exe.display(),
                        reported.version(),
                    );
                    if let Some(w) = watcher.as_mut() {
                        w.reject_current_verified(reported);
                    }
                    tracing::error!("{msg}");
                    eprint_redacted(&msg);
                }
                ok
            }
        };
        if !probe_ok {
            continue;
        }
        if host.try_begin_upgrade_drain() {
            return Some(version);
        }
    }
}

/// After an upgrade drain: exit for the supervisor, or respawn the same daemon directly from the
/// swapped binary without consulting or bootstrapping OS/legacy services.
async fn hand_over_after_upgrade(
    pool: PoolKind,
    config_path: &Path,
    cfg: &TeamProxyConfig,
    overrides: &ServerOverrides,
    launch_exe: PathBuf,
    plan: HandOver,
    version: &str,
) -> Result<i32> {
    let launch = overrides.launch(launch_exe);
    hand_over_after_upgrade_with(
        &system_ops(),
        pool,
        config_path,
        LifecycleTimeouts::for_config(cfg),
        &launch,
        plan,
        version,
    )
    .await
}

async fn hand_over_after_upgrade_with(
    ops: &SharedOps,
    pool: PoolKind,
    config_path: &Path,
    timeouts: LifecycleTimeouts,
    launch: &ServerLaunch,
    plan: HandOver,
    version: &str,
) -> Result<i32> {
    match plan {
        HandOver::ExitForSupervisor => {
            println!(
                "[{}] 새 판 {version}으로 전환합니다 — 감독자가 새 실행 파일로 다시 띄웁니다.",
                pool.display_title()
            );
        }
        HandOver::RestartService(label) => {
            let (cfg_path, launch_owned, label_owned) =
                (config_path.to_path_buf(), launch.clone(), label.clone());
            let ops_clone = Arc::clone(ops);
            tokio::task::spawn_blocking(move || {
                ops_clone.hand_over_service_restart(pool, &label_owned, &cfg_path, &launch_owned)
            })
            .await
            .map_err(|e| anyhow!("OS 서비스 전환 작업 오류: {e}"))?
            .map_err(|e| anyhow!("OS 서비스 전환 실행 실패({label}): {e}"))?;
            println!(
                "[{}] 새 판 {version}으로 전환합니다 — OS 서비스({label})를 새 감독 루프로 다시 띄웁니다.",
                pool.display_title()
            );
        }
        HandOver::RespawnDaemon => {
            let out = respawn_daemon_server_from(ops, pool, config_path, timeouts, launch).await?;
            println!(
                "[{}] 새 판 {version} 백그라운드 서버로 전환했습니다 (포트 {}{}).",
                pool.display_title(),
                out.port,
                format_opt_pid(out.pid)
            );
        }
    }
    Ok(0)
}

/// Respawn this pool's daemon directly from `launch.cli_bin` (the swapped binary) without
/// consulting or bootstrapping OS/legacy services, preventing launchd↔daemon ping-pong when a
/// legacy plist still exists on disk.
async fn respawn_daemon_server_from(
    ops: &SharedOps,
    pool: PoolKind,
    config_path: &Path,
    timeouts: LifecycleTimeouts,
    launch: &ServerLaunch,
) -> Result<DaemonOutcome> {
    let report = respawn_daemon_local_server_with(ops, pool, config_path, launch, timeouts).await?;
    let pid = probe_local_server_with(ops, config_path, report.port)
        .await
        .verified_pid();
    Ok(DaemonOutcome { port: report.port, pid, already_running: false })
}

/// Where a background server came up (or that one was already running).
struct DaemonOutcome {
    port: u16,
    pid: Option<u32>,
    already_running: bool,
}

/// `server --json`: the server that is up now (`--daemon`: started, or the one already running).
fn server_up_json(port: u16, pid: Option<u32>, already_running: bool) -> Value {
    json!({ "ok": true, "port": port, "pid": pid, "alreadyRunning": already_running })
}

async fn spawn_daemon_server(
    pool: PoolKind,
    config_path: &Path,
    cfg: &TeamProxyConfig,
    overrides: &ServerOverrides,
    as_json: bool,
) -> Result<i32> {
    let out = start_daemon_server(pool, config_path, cfg, overrides).await?;
    if as_json {
        println!("{}", server_up_json(out.port, out.pid, out.already_running));
        return Ok(0);
    }
    let pid = out.pid.map(|p| format!(", pid {p}")).unwrap_or_default();
    if out.already_running {
        println!("[{}] 이미 실행 중입니다 (포트 {}{pid}).", pool.display_title(), out.port);
    } else {
        println!(
            "[{}] 백그라운드 서버가 시작되었습니다 (포트 {}{pid}).",
            pool.display_title(),
            out.port
        );
    }
    Ok(0)
}

/// Start the pool server in the background unless one is already up. `cfg` carries the
/// `--port` / `--host` overrides. A verified `.server.json` server counts as running — with an
/// override only when it already runs on the override port (one on another port is refused,
/// never silently reported instead); without an override, so does a teamproxy server that
/// answers `/teamclaude/status` on the port (an older build without a state file). Anything
/// else holding the port is not ours to replace. Otherwise the shared lifecycle starts it
/// through the one [`RestartPlan`] rule (the owning OS service or legacy service, else a daemon
/// whose log is opened privately) — an override always runs a daemon on the override port.
async fn start_daemon_server(
    pool: PoolKind,
    config_path: &Path,
    cfg: &TeamProxyConfig,
    overrides: &ServerOverrides,
) -> Result<DaemonOutcome> {
    let launch = overrides.launch(canonical_current_exe()?);
    let has_override = launch.has_override();
    let wanted = cfg.effective_port();
    // `--port 0`: any port will do — only this config's verified server is looked at (its
    // recorded port; 0, never probed, when there is none).
    let port = if overrides.any_port() {
        verified_local_server(config_path).await.map_or(0, |s| s.port)
    } else {
        local_server_port(config_path, cfg).await
    };
    let probe = probe_local_server(config_path, port).await;
    if let Some(pid) = probe.verified_pid() {
        if has_override && !overrides.any_port() && port != wanted {
            return Err(LifecycleError::AlreadyRunningElsewhere { port, pid, wanted }.into());
        }
        if let Some(ref host) = overrides.host {
            return Err(anyhow!(
                "이 설정의 서버가 이미 포트 {port} (pid {pid})에서 실행 중이라 --host {host} 덮어쓰기를 적용할 수 없습니다. '{} restart --host {host}' 또는 'stop' 후 다시 시작하세요.",
                pool.cli_name()
            ));
        }
        return Ok(DaemonOutcome { port, pid: Some(pid), already_running: true });
    }
    if probe.port_open {
        if !has_override {
            if let Some((port, pid, _)) = probe_running_server(config_path, cfg).await {
                return Ok(DaemonOutcome { port, pid, already_running: true });
            }
        }
        return Err(LifecycleError::UnownedPortHeld { port }.into());
    }
    let report = start_local_server_with(
        &system_ops(),
        pool,
        config_path,
        port,
        &launch,
        LifecycleTimeouts::for_config(cfg),
    )
    .await?;
    let pid = probe_local_server(config_path, report.port).await.verified_pid();
    Ok(DaemonOutcome { port: report.port, pid, already_running: false })
}

async fn wait_for_shutdown_signal(handle: &teamproxy_server::ProxyHandle) {
    let mut watcher = teamproxy_platform::SignalWatcher::new();
    loop {
        match watcher.next().await {
            teamproxy_platform::ProcessSignal::Shutdown => break,
            teamproxy_platform::ProcessSignal::Reload => match handle.reload_from_disk().await {
                Ok(n) => eprint_redacted(&format!("[teamproxy] SIGHUP 수신 — 설정 전체 다시 읽음 (계정 {n}개)")),
                Err(e) => eprint_redacted(&format!("[teamproxy] SIGHUP 수신 — 설정 다시 읽기 실패: {e}")),
            },
        }
    }
}

/// Remove `pool`'s OS service when it is `config_path`'s ([`service_owns_config`]): uninstall never
/// touches a service that runs another config, or one it cannot tell. The `services` JSON entry.
fn remove_owned_service(ops: &dyn LifecycleOps, pool: PoolKind, config_path: &Path) -> Value {
    let label = ops.service_label(pool);
    let definition = ops.service_definition(&label);
    if !service_owns_config(&definition, pool, &ops.default_config_path(pool), config_path) {
        return json!({ "action": "skipped_not_owned" });
    }
    let _ = ops.service_stop(&label);
    match ops.service_uninstall(&label) {
        Ok(()) => json!({ "label": label, "action": "removed" }),
        Err(e) => json!({ "label": label, "action": "error", "error": e.to_string() }),
    }
}

/// `stop --json` body for a [`StopReport`].
pub fn stop_report_json(report: &StopReport) -> Value {
    let mut v = json!({
        "ok": true,
        "stopped": report.stopped,
        "pid": report.pid,
        "pidTerminated": report.pid_terminated,
        "legacyStopped": serde_json::to_value(&report.legacy_stopped).unwrap_or_else(|_| json!([])),
    });
    if let Some(ref label) = report.service {
        v["service"] = json!(label);
    }
    if !report.stopped {
        v["reason"] = json!("not_running");
    }
    v
}

/// Human lines for a [`StopReport`].
pub fn stop_report_lines(pool: PoolKind, report: &StopReport) -> Vec<String> {
    let title = pool.display_title();
    let mut out = vec![match (&report.service, report.stopped, report.pid) {
        (Some(label), _, Some(pid)) if report.pid_terminated => {
            format!("[{title}] OS 서비스({label})와 따로 떠 있던 서버(pid {pid})를 중지했습니다.")
        }
        (Some(label), _, _) => format!("[{title}] OS 서비스를 중지했습니다 ({label})."),
        (None, true, Some(pid)) => format!("[{title}] 서버를 중지했습니다 (pid {pid})."),
        (None, true, None) => format!("[{title}] 서버를 중지했습니다."),
        (None, false, Some(_)) => format!("[{title}] 서버가 이미 종료되어 있었습니다."),
        (None, false, None) => format!("[{title}] 실행 중인 서버가 없습니다."),
    }];
    for l in &report.legacy_stopped {
        out.push(format!(
            "[{title}] 옛 서비스 {}를 이번 세션 동안 내렸습니다 (정의는 그대로라 다음 로그인 때 다시 뜹니다).",
            l.label
        ));
    }
    out
}

async fn cmd_stop(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let port = local_server_port(config_path, &cfg).await;
    let report = stop_local_server(pool, config_path, port).await?;
    if has_flag_before_double_dash(args, "--json") {
        println!("{}", stop_report_json(&report));
    } else {
        for line in stop_report_lines(pool, &report) {
            println!("{line}");
        }
    }
    Ok(0)
}

/// `restart --json` body. `pid`: the verified server process afterwards, when there is one.
pub fn restart_report_json(report: &RestartReport, pid: Option<u32>) -> Value {
    let mut v = json!({
        "ok": true,
        "restarted": true,
        "plan": restart_plan_key(&report.plan),
        "port": report.port,
        "pid": pid,
        "stoppedPid": report.stopped.as_ref().and_then(|s| s.pid),
    });
    match report.plan {
        RestartPlan::Service(ref label) => v["service"] = json!(label),
        RestartPlan::Legacy => {
            v["legacyRestarted"] =
                serde_json::to_value(&report.legacy_restarted).unwrap_or_else(|_| json!([]))
        }
        RestartPlan::Supervisor | RestartPlan::Daemon => {}
    }
    v
}

fn restart_plan_key(plan: &RestartPlan) -> &'static str {
    match plan {
        RestartPlan::Service(_) => "service",
        RestartPlan::Legacy => "legacy",
        RestartPlan::Supervisor => "supervisor",
        RestartPlan::Daemon => "daemon",
    }
}

/// Human lines for a [`RestartReport`].
pub fn restart_report_lines(pool: PoolKind, report: &RestartReport, pid: Option<u32>) -> Vec<String> {
    let title = pool.display_title();
    let mut out = Vec::new();
    match report.plan {
        RestartPlan::Service(ref label) => {
            if let Some(ref stopped) = report.stopped {
                out.extend(stop_report_lines(pool, stopped));
            }
            out.push(format!("[{title}] OS 서비스를 재시작했습니다 ({label}, 포트 {}).", report.port))
        }
        RestartPlan::Legacy => {
            for l in &report.legacy_restarted {
                out.push(format!("[{title}] 옛 서비스 {}를 재시작했습니다.", l.label));
            }
        }
        RestartPlan::Supervisor => {
            out.push(format!(
                "[{title}] 감독 중인 서버를 재시작했습니다 (포트 {}{}).",
                report.port,
                pid.map(|p| format!(", pid {p}")).unwrap_or_default()
            ));
        }
        RestartPlan::Daemon => {
            if let Some(ref stopped) = report.stopped {
                out.extend(stop_report_lines(pool, stopped));
            }
            out.push(format!(
                "[{title}] 백그라운드 서버가 시작되었습니다 (포트 {}{}).",
                report.port,
                pid.map(|p| format!(", pid {p}")).unwrap_or_default()
            ));
        }
    }
    out
}

/// Restart the local server of `config_path` (on the port it is bound to now) with `launch`,
/// through the shared lifecycle. Returns the report and the verified pid afterwards.
async fn restart_server(
    pool: PoolKind,
    config_path: &Path,
    launch: &ServerLaunch,
) -> Result<(RestartReport, Option<u32>)> {
    let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let port = local_server_port(config_path, &cfg).await;
    let report = restart_local_server_with(
        &system_ops(),
        pool,
        config_path,
        port,
        launch,
        LifecycleTimeouts::for_config(&cfg),
    )
    .await?;
    let pid = probe_local_server(config_path, report.port).await.verified_pid();
    Ok((report, pid))
}

async fn cmd_restart(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag_before_double_dash(args, "--json");
    let overrides = ServerOverrides::from_args(args)?;
    let launch = overrides.launch(canonical_current_exe()?);
    let (report, pid) = restart_server(pool, config_path, &launch).await?;
    if as_json {
        println!("{}", restart_report_json(&report, pid));
    } else {
        for line in restart_report_lines(pool, &report, pid) {
            println!("{line}");
        }
    }
    Ok(0)
}

// ── `run` & `resume` ─────────────────────────────────────────────────────

/// `run` / `resume` arguments split into teamproxy's own switches and the pool CLI's arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunArgs {
    /// `--no-yolo` was given: inject no approval-skip flag.
    pub no_yolo: bool,
    /// `--yolo` was given: inject even for management subcommands.
    pub explicit_yolo: bool,
    /// Arguments for the pool CLI, verbatim (teamproxy's `--` separator removed).
    pub passthrough: Vec<String>,
}

/// Split `run`/`resume` args. teamproxy's own flags (`--config <path>`, `--yolo`, `--no-yolo`)
/// are recognised only before the first `--`; that `--` is dropped and everything after it is
/// passed to the pool CLI untouched (so `-- --yolo` reaches the CLI as its own flag).
/// Cursor's CLI has its own native `--yolo`, so for Cursor it always passes through.
pub fn parse_run_args(pool: PoolKind, raw_args: &[String]) -> RunArgs {
    let sep = raw_args.iter().position(|a| a == "--");
    let (head, tail) = match sep {
        Some(i) => (&raw_args[..i], &raw_args[i + 1..]),
        None => (raw_args, &raw_args[..0]),
    };
    let mut out = RunArgs { no_yolo: false, explicit_yolo: false, passthrough: Vec::new() };
    let mut i = 0;
    while i < head.len() {
        let a = head[i].as_str();
        if a == "--config" {
            i += 2;
            continue;
        }
        if a.starts_with("--config=") {
            i += 1;
            continue;
        }
        if a == "--no-yolo" {
            out.no_yolo = true;
            i += 1;
            continue;
        }
        if a == "--yolo" && pool != PoolKind::Cursor {
            out.explicit_yolo = true;
            i += 1;
            continue;
        }
        out.passthrough.push(head[i].clone());
        i += 1;
    }
    out.passthrough.extend(tail.iter().cloned());
    out
}

/// Normalize `--yolo`/`--no-yolo` and inject pool-native default approval skip flags
/// for interactive/prompt runs while leaving management subcommands untouched.
pub fn apply_default_yolo_args(pool: PoolKind, raw_args: &[String]) -> Vec<String> {
    inject_default_yolo(pool, parse_run_args(pool, raw_args))
}

/// Inject the pool's approval-skip flag into already-split run args. The pool CLI's own
/// arguments are scanned only up to the CLI's own `--` (prompt text after it is not a flag).
pub fn inject_default_yolo(pool: PoolKind, run: RunArgs) -> Vec<String> {
    let RunArgs { no_yolo, explicit_yolo, passthrough: mut args } = run;
    if no_yolo {
        return args;
    }
    let scan_end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let flags: Vec<&str> = args[..scan_end].iter().map(String::as_str).collect();
    if flags.iter().any(|a| matches!(*a, "-h" | "--help" | "-v" | "-V" | "--version")) {
        return args;
    }
    let first_pos = args.first().map(String::as_str);
    let is_mgmt_subcmd = matches!(
        first_pos,
        Some(
            "mcp"
                | "auth"
                | "login"
                | "logout"
                | "update"
                | "config"
                | "doctor"
                | "completion"
                | "models"
                | "help"
                | "version"
        )
    );
    if is_mgmt_subcmd && !explicit_yolo {
        return args;
    }
    let Some(options) = permission_options(pool) else {
        return args;
    };
    if options.given_in(&args[..scan_end]) {
        return args;
    }
    // Codex: a root flag before `exec`; for `resume` it goes right after the subcommand, which
    // must stay first for the TeamCodex provider overrides.
    let pos = match (pool, args.first().map(String::as_str)) {
        (PoolKind::Codex, Some("resume")) => 1,
        (PoolKind::Codex, _) => args[..scan_end].iter().position(|a| a == "exec").unwrap_or(0),
        _ => 0,
    };
    args.insert(pos, options.skip_flag.to_string());
    args
}

/// How one pool CLI is told about approvals, permissions and its sandbox: the flag teamproxy
/// adds by default, and every option of the user's own that keeps it out.
struct PermissionOptions {
    /// Skips every approval; added when none of the options below was given.
    skip_flag: &'static str,
    /// Options given as `--x`, `--x value` or `--x=value`.
    options: &'static [&'static str],
    /// Short options, which also take an attached value (`-sread-only`).
    short: &'static [&'static str],
    /// Codex config keys (`-c key=value`, see [`codex_config_override_key`]).
    config_keys: &'static [&'static str],
}

impl PermissionOptions {
    /// Whether `args` (the pool CLI's own, up to its `--`) carry one of these options.
    fn given_in(&self, args: &[String]) -> bool {
        args.iter().enumerate().any(|(i, a)| {
            let name = a.split_once('=').map_or(a.as_str(), |(name, _)| name);
            self.options.contains(&name)
                || (!a.starts_with("--") && self.short.iter().any(|n| a.starts_with(n)))
                || (!self.config_keys.is_empty()
                    && codex_config_override_key(args, i).is_some_and(|k| self.config_keys.contains(&k)))
        })
    }
}

/// The one table of permission options per pool CLI. `None`: the pool has no CLI of its own.
fn permission_options(pool: PoolKind) -> Option<PermissionOptions> {
    let (skip_flag, options, short, config_keys): (_, &[&str], &[&str], &[&str]) = match pool {
        PoolKind::Anthropic => (
            "--dangerously-skip-permissions",
            &[
                "--dangerously-skip-permissions",
                "--allow-dangerously-skip-permissions",
                "--permission-mode",
                "--permission-prompt-tool",
                "--permission-prompts",
            ],
            &[],
            &[],
        ),
        PoolKind::Codex => (
            "--dangerously-bypass-approvals-and-sandbox",
            &[
                "--dangerously-bypass-approvals-and-sandbox",
                "--yolo",
                "--full-auto",
                "--approve-for-me",
                "--ask-for-approval",
                "--sandbox",
            ],
            &["-a", "-s"],
            &["approval_policy", "sandbox_mode"],
        ),
        PoolKind::Agy => (
            "--dangerously-skip-permissions",
            &["--dangerously-skip-permissions", "--yolo", "--mode", "--sandbox"],
            &[],
            &[],
        ),
        PoolKind::Grok => (
            "--always-approve",
            &["--always-approve", "--yolo", "--permission-mode", "--sandbox"],
            &[],
            &[],
        ),
        PoolKind::Cursor => (
            "--yolo",
            &["--yolo", "-f", "--force", "--mode", "--plan", "--sandbox"],
            &[],
            &[],
        ),
        PoolKind::Gateway => return None,
    };
    Some(PermissionOptions { skip_flag, options, short, config_keys })
}

/// Map `resume <SESSION_ID> [args…]` onto each pool CLI's native resume form, before the
/// approval-skip flag is injected (so the flag can never split `--resume` from its id).
pub fn resume_cli_args(pool: PoolKind, passthrough: Vec<String>) -> Result<Vec<String>> {
    match pool {
        // `claude --resume <id>` / `cursor-agent --resume <id>`.
        PoolKind::Anthropic | PoolKind::Cursor => {
            let mut out = vec!["--resume".to_string()];
            out.extend(passthrough);
            Ok(out)
        }
        // `codex resume <id>`: an exact session id only (no `--last`/`--all`).
        PoolKind::Codex => {
            let session_id = passthrough.first().map(String::as_str).unwrap_or("");
            if !is_codex_session_id(session_id) {
                return Err(anyhow!("세션 ID가 필요합니다 — teamcodex resume <ID>"));
            }
            let mut out = vec!["resume".to_string()];
            out.extend(passthrough);
            Ok(out)
        }
        PoolKind::Agy | PoolKind::Grok | PoolKind::Gateway => Err(anyhow!(
            "{}에는 세션 재개(resume) 플래그 매핑이 없습니다. CLI 자체 인자로 넘기세요: {} run -- <CLI 인자...>",
            pool.display_title(),
            pool.cli_name()
        )),
    }
}

/// Pre-approve the last 20 characters of a remote client's proxy token inside Claude Code's
/// `.claude.json` ([`claude_settings_file`]) so Claude Code does not block on an interactive API key approval prompt.
///
/// Only a missing file starts from `{}`. A file that cannot be read, is not JSON, or whose
/// approval list has an unexpected shape is never overwritten (that would wipe Claude Code's
/// whole settings), so the caller gets an error instead. Returns whether the file changed.
pub fn preapprove_claude_api_key_at(path: &Path, token: &str) -> Result<bool> {
    let suffix: String = token
        .chars()
        .rev()
        .take(20)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if suffix.is_empty() {
        return Ok(false);
    }
    let mut root: Value = match std::fs::read_to_string(path) {
        Ok(s) => serde_json::from_str(&s)
            .map_err(|e| anyhow!("{}를 JSON으로 읽지 못해 건드리지 않았습니다: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(anyhow!("{}를 읽지 못해 건드리지 않았습니다: {e}", path.display())),
    };
    let Some(obj) = root.as_object_mut() else {
        return Err(anyhow!("{}가 JSON 객체가 아니라 건드리지 않았습니다.", path.display()));
    };
    let Some(responses) = obj
        .entry("customApiKeyResponses")
        .or_insert_with(|| json!({}))
        .as_object_mut()
    else {
        return Err(anyhow!("{}의 customApiKeyResponses 모양이 달라 건드리지 않았습니다.", path.display()));
    };
    let Some(list) = responses
        .entry("approved")
        .or_insert_with(|| json!([]))
        .as_array_mut()
    else {
        return Err(anyhow!("{}의 approved 목록 모양이 달라 건드리지 않았습니다.", path.display()));
    };
    if list.iter().any(|v| v.as_str() == Some(suffix.as_str())) {
        return Ok(false);
    }
    list.push(Value::String(suffix));
    let bytes = serde_json::to_vec_pretty(&root)?;
    write_atomic_file(path, &bytes, true)?;
    Ok(true)
}

fn preapprove_claude_api_key(token: &str) {
    if let Err(e) = preapprove_claude_api_key_at(&claude_settings_file(), token) {
        eprint_redacted(&format!("[teamclaude] API 키 사전 승인 생략: {e}"));
    }
}

/// On headless worker Macs without a local `claude /login`, supply an OAuth token from the
/// local pool config (`lt-1` first, else first enabled OAuth account) so Claude Code enters
/// subscription mode cleanly; requests still route through the local proxy which swaps credentials.
fn resolve_claude_oauth_fallback(cfg: &TeamProxyConfig, claude_bin: &Path) -> Option<String> {
    if std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
        .ok()
        .is_some_and(|v| !v.is_empty())
    {
        return None;
    }
    // The answer must be the one the launched CLI will give: without the shell's own key or provider.
    let mut status = Command::new(claude_bin);
    scrub_claude_shell_env(status.args(["auth", "status"])).env_remove("CLAUDE_CODE_OAUTH_TOKEN");
    if let Ok(out) = status.output() {
        let stdout = String::from_utf8_lossy(&out.stdout);
        if stdout.contains("\"loggedIn\":true") || stdout.contains("\"loggedIn\": true") {
            return None;
        }
    }
    let candidate = cfg
        .accounts
        .iter()
        .find(|a| {
            a.enabled != Some(false)
                && a.account_type == "oauth"
                && (a.name == "lt-1" || a.name.starts_with("lt-1 "))
                && a.access_token.as_deref().is_some_and(|t| !t.is_empty())
        })
        .or_else(|| {
            cfg.accounts.iter().find(|a| {
                a.enabled != Some(false)
                    && a.account_type == "oauth"
                    && a.access_token.as_deref().is_some_and(|t| !t.is_empty())
            })
        });
    candidate.and_then(|a| a.access_token.clone())
}

async fn cmd_run(
    pool: PoolKind,
    config_path: &Path,
    args: &[String],
    is_resume: bool,
) -> Result<i32> {
    let cfg = load_or_create_config(config_path, pool)?;
    let user_args = build_pool_cli_args(pool, args, is_resume)?;

    // Client mode (remote pool)
    if let Some(ref client) = cfg.client {
        if pool == PoolKind::Cursor {
            return Err(anyhow!("Cursor(teambuild) 풀은 원격 클라이언트 모드를 지원하지 않습니다."));
        }
        if pool == PoolKind::Anthropic {
            preapprove_claude_api_key(&client.token);
            let mut cmd = claude_session_command(&resolve_claude_bin()?, &user_args);
            cmd.env_remove("CLAUDE_CODE_OAUTH_TOKEN")
                .env("ANTHROPIC_BASE_URL", &client.url)
                .env("ANTHROPIC_API_KEY", &client.token);
            return launch_pool_cli(pool, cmd, PoolCliLaunch::HandOver).await;
        }

        // Codex / Agy / Grok client mode: spin up ephemeral local streaming relay. The relay is
        // a task in this process, so the CLI runs beside it instead of taking the process over.
        let (relay_port, shut_tx) = start_remote_relay_with_timeouts(
            0,
            client.url.clone(),
            client.token.clone(),
            RelayTimeouts::from_config(&cfg),
        )
        .await?;
        let exit = run_pool_cli(pool, relay_port, &cfg, None, &user_args, PoolCliLaunch::WaitBesideRelay).await;
        let _ = shut_tx.send(true);
        return exit;
    }

    // Only the Grok unified build in Cursor's place: say so before a server is started for it.
    if pool == PoolKind::Cursor {
        resolve_cursor_bin()?;
    }

    // Local mode: ensure server is running (auto-start daemon if needed).
    let (port, verified_pid) = match probe_running_server(config_path, &cfg).await {
        Some((p, pid, _)) => (p, pid),
        None => {
            let started =
                start_daemon_server(pool, config_path, &cfg, &ServerOverrides::default()).await?;
            (started.port, started.pid)
        }
    };

    // The server is its own daemon process: nothing here needs to outlive the hand-over.
    run_pool_cli(pool, port, &cfg, verified_pid, &user_args, PoolCliLaunch::HandOver).await
}

/// Final pool CLI argv for `run` / `resume`: teamproxy's own flags removed, the resume
/// selector mapped onto the CLI's native form, then the approval-skip flag injected.
pub fn build_pool_cli_args(pool: PoolKind, args: &[String], is_resume: bool) -> Result<Vec<String>> {
    let mut run = parse_run_args(pool, args);
    if is_resume {
        run.passthrough = resume_cli_args(pool, run.passthrough)?;
    }
    Ok(inject_default_yolo(pool, run))
}

/// `claude` by the shared rule (`TEAMCLAUDE_CLAUDE_BIN` → default install dirs such as
/// `~/.local/bin` → `PATH`, which also finds `claude.cmd` / `claude.exe` on Windows); an error
/// with the install command when no such file exists.
fn resolve_claude_bin() -> Result<PathBuf> {
    let bin = teamproxy_core::providers::anthropic::resolve_claude_bin();
    if bin.is_file() {
        Ok(bin)
    } else {
        Err(missing_pool_cli_error(PoolKind::Anthropic))
    }
}

/// "<CLI>가 아직 설치되지 않았습니다. 'teamproxy cli install <pool>'로 설치할 수 있습니다." —
/// the one sentence every missing-CLI path (login preflight, `run`, `codex login`) prints.
pub fn cli_not_installed_notice(spec: &ExternalCliSpec) -> String {
    format!(
        "{}가 아직 설치되지 않았습니다. '{}'로 설치할 수 있습니다.",
        spec.display_name,
        spec.install_cli_command()
    )
}

/// The error a pool command returns when its external CLI is not on disk.
fn missing_pool_cli_error(pool: PoolKind) -> anyhow::Error {
    match external_cli_for_pool(pool) {
        Some(spec) => anyhow!("{}", cli_not_installed_notice(spec)),
        None => anyhow!("{} 풀은 외부 CLI를 쓰지 않습니다.", pool.display_title()),
    }
}

/// teamproxy's own routing variables must never leak into a pool CLI (a nested teamproxy
/// call inside it would otherwise be pinned to this pool/config).
fn scrub_teamproxy_env(cmd: &mut Command) -> &mut Command {
    cmd.env_remove("TEAMCLAUDE_PROVIDER").env_remove("TEAMCLAUDE_CONFIG")
}

/// The variables that make Claude Code send its requests to another provider, whatever
/// `ANTHROPIC_BASE_URL` says — every provider switch of its environment variable reference
/// (<https://code.claude.com/docs/en/env-vars>). The providers' own settings (base URL, region,
/// credentials) do nothing without their switch and stay.
const CLAUDE_PROVIDER_SWITCHES: [&str; 6] = [
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
];

/// The [`CLAUDE_PROVIDER_SWITCHES`] this process inherited (Claude Code reads an empty one as unset).
fn inherited_claude_provider_switches() -> Vec<&'static str> {
    CLAUDE_PROVIDER_SWITCHES
        .into_iter()
        .filter(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
        .collect()
}

/// What the shell set that would have Claude Code pass the pool by — its own Anthropic
/// credentials and the provider switches: the one list for everything that starts `claude`
/// (`run` in both modes and its login check).
fn scrub_claude_shell_env(cmd: &mut Command) -> &mut Command {
    for name in inherited_claude_provider_switches() {
        cmd.env_remove(name);
    }
    cmd.env_remove("ANTHROPIC_API_KEY").env_remove("ANTHROPIC_AUTH_TOKEN")
}

/// The `claude` a `run` / `resume` session starts, in both modes; the caller adds where the pool
/// is. Says on stderr which provider switches of the shell it left out (names only).
fn claude_session_command(bin: &Path, user_args: &[String]) -> Command {
    let removed = inherited_claude_provider_switches();
    if !removed.is_empty() {
        eprint_redacted(&format!(
            "[{}] Claude Code를 다른 제공자로 보내는 환경 변수를 이번 실행에서 뺐습니다: {}",
            PoolKind::Anthropic.display_title(),
            removed.join(", ")
        ));
    }
    let mut cmd = Command::new(bin);
    scrub_claude_shell_env(cmd.args(user_args))
        .env("ENABLE_TOOL_SEARCH", "true")
        .env("TEAMCLAUDE_SESSION_SUPERVISED", "1");
    cmd
}

/// The inherited variables (`names`) a credential-only child (the `codex login` run) must not
/// see: every `TEAMCLAUDE_*` one (routing, session and HUD markers alike).
pub fn teamclaude_env_names<I>(names: I) -> Vec<std::ffi::OsString>
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    names
        .into_iter()
        .filter(|k| k.to_str().is_some_and(|s| s.starts_with("TEAMCLAUDE_")))
        .collect()
}

fn scrub_all_teamclaude_env<I>(cmd: &mut Command, inherited: I)
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    for name in teamclaude_env_names(inherited) {
        cmd.env_remove(name);
    }
}

/// How `run` / `resume` keeps the pool CLI going.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PoolCliLaunch {
    /// The CLI takes this process over ([`teamproxy_platform::hand_over_process`]: Unix exec,
    /// Windows waits), so no teamproxy process stays behind under the user's session — an
    /// update or a replaced app binary never takes the session down. Only for paths where
    /// nothing in this process must keep running (the local server is its own daemon).
    HandOver,
    /// The CLI runs as a child while this process keeps serving it: the remote-client relay
    /// ([`start_remote_relay_with_timeouts`]) is a task in this process and must live until the CLI exits.
    WaitBesideRelay,
}

/// Start the pool CLI `cmd` the `launch` way and return its exit code (off the async workers,
/// so a relay keeps running meanwhile). A pool CLI that cannot be found turns into the install
/// hint instead of a bare "No such file or directory"; a `teamgateway run -- <program>` keeps
/// the plain error, its program being the user's own.
async fn launch_pool_cli(pool: PoolKind, mut cmd: Command, launch: PoolCliLaunch) -> Result<i32> {
    scrub_teamproxy_env(&mut cmd);
    let ran = tokio::task::spawn_blocking(move || match launch {
        PoolCliLaunch::HandOver => teamproxy_platform::hand_over_process(&mut cmd),
        PoolCliLaunch::WaitBesideRelay => cmd.status().map(|s| s.code().unwrap_or(1)),
    })
    .await
    .map_err(|e| anyhow!("CLI 실행 작업 실패: {e}"))?;
    match ran {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && pool != PoolKind::Gateway => {
            Err(missing_pool_cli_error(pool))
        }
        other => Ok(other?),
    }
}

/// Build the pool CLI command for a server/relay on `port` and launch it the `launch` way.
async fn run_pool_cli(
    pool: PoolKind,
    port: u16,
    cfg: &TeamProxyConfig,
    verified_pid: Option<u32>,
    user_args: &[String],
    launch: PoolCliLaunch,
) -> Result<i32> {
    match pool_cli_command(pool, port, cfg, verified_pid, user_args).await? {
        Some(cmd) => launch_pool_cli(pool, cmd, launch).await,
        None => Ok(0),
    }
}

/// The pool CLI command pointed at the server/relay on `port`; `None` when there is nothing to
/// run (`teamgateway run` without a program prints its usage and the variables instead).
async fn pool_cli_command(
    pool: PoolKind,
    port: u16,
    cfg: &TeamProxyConfig,
    verified_pid: Option<u32>,
    user_args: &[String],
) -> Result<Option<Command>> {
    let cmd = match pool {
        PoolKind::Anthropic => {
            let bin = resolve_claude_bin()?;
            let mut cmd = claude_session_command(&bin, user_args);
            cmd.env("ANTHROPIC_BASE_URL", format!("http://127.0.0.1:{port}"));
            if verified_pid.is_some() {
                let cfg_owned = cfg.clone();
                let bin_owned = bin.clone();
                let fallback = tokio::task::spawn_blocking(move || {
                    resolve_claude_oauth_fallback(&cfg_owned, &bin_owned)
                })
                .await
                .ok()
                .flatten();
                if let Some(tok) = fallback {
                    cmd.env("CLAUDE_CODE_OAUTH_TOKEN", tok);
                }
            }
            cmd
        }
        PoolKind::Codex => {
            assert_safe_codex_args(user_args)?;
            let bin = resolve_codex_cli_bin();
            let router = teamproxy_core::providers::codex::resolve_codex_router(cfg)?;
            let final_args = build_codex_proxy_args(
                port,
                user_args,
                router.as_ref().map(|r| r.base_url.as_str()),
                &[],
            );
            let mut cmd = Command::new(&bin);
            cmd.args(&final_args);
            cmd
        }
        PoolKind::Agy => {
            let mut cmd = Command::new(resolve_agy_bin());
            cmd.args(user_args).env_clear().envs(build_agy_run_env(port));
            cmd
        }
        PoolKind::Grok => {
            let mut cmd = Command::new(resolve_grok_bin());
            cmd.args(user_args).env_clear().envs(build_grok_run_env(port));
            cmd
        }
        PoolKind::Cursor => {
            let mut cmd = Command::new(resolve_cursor_bin()?);
            cmd.args(user_args).env_clear().envs(build_cursor_run_env(port));
            cmd
        }
        PoolKind::Gateway => {
            let default_model = cfg
                .accounts
                .iter()
                .find(|a| a.enabled != Some(false))
                .and_then(|a| a.default_model.as_deref());
            let api_key = local_proxy_key(cfg, verified_pid);
            let env_map = build_gateway_run_env(port, api_key.as_deref(), default_model);
            let Some((prog, prog_args)) = user_args.split_first() else {
                println!(
                    "사용법: teamgateway run -- <실행할 CLI 명령...> (또는 `eval $(teamgateway env)`)"
                );
                for (k, v) in &env_map {
                    println!("  {k}={v}");
                }
                return Ok(None);
            };
            let mut cmd = Command::new(prog);
            cmd.args(prog_args).envs(env_map);
            cmd
        }
    };
    Ok(Some(cmd))
}

// ── Account login / import / reauth ──────────────────────────────────────

async fn cmd_login(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag_before_double_dash(args, "--json");
    let preferred_name = flag_value_before_sep(args, "--name");
    let device_auth = has_flag_before_double_dash(args, "--device-auth");
    let cfg = load_or_create_config(config_path, pool)?;

    if let Some(ref want_name) = preferred_name {
        if cfg.accounts.iter().any(|a| a.name == *want_name) {
            let msg = format!("계정 이름 \"{want_name}\"이 이미 존재합니다.");
            if as_json {
                println!("{}", format_login_done_err("name_taken", &msg));
                return Ok(1);
            }
            return Err(anyhow!(msg));
        }
    }

    let import_input =
        oauth_login_input(pool, config_path, &cfg, preferred_name, device_auth, as_json).await?;
    let new_refresh = import_input.refresh_token.clone();
    let saved = save_oauth_account(pool, config_path, import_input, None).await?;
    revoke_replaced_login_token(pool, &saved, new_refresh.as_deref()).await;
    if as_json {
        println!("{}", format_login_done_ok(&saved.name, Some(saved.applied)));
    } else {
        println!(
            "[{}] 계정 \"{}\" 저장 완료 (반영: {}).",
            pool.display_title(),
            saved.name,
            saved.applied
        );
    }
    Ok(0)
}

/// What `login` / `reauth` does about the pool's external CLI before starting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginPreflight {
    /// The CLI is installed, or the pool has none (`Gateway`): nothing to say.
    Ready,
    /// Missing, but this login works without it: one notice line, then the login goes on.
    Notice(String),
    /// Missing, and this login cannot work without it: stop with this message.
    Blocked(String),
}

/// Whether this CLI's own login flow for `pool` cannot run without the binary, and why:
/// Antigravity reads its OAuth client out of the `agy` binary unless the config names one,
/// and the Codex login here is `codex login` itself.
fn login_needs_binary(pool: PoolKind, cfg: &TeamProxyConfig) -> Option<String> {
    teamproxy_core::cli_tools::oauth_login_blocked_without_cli(
        pool,
        teamproxy_core::cli_tools::agy_config_has_custom_oauth(cfg),
    )
}

/// The [`LoginPreflight`] for `pool` given whether its CLI was found (pure; the caller detects).
pub fn login_preflight(pool: PoolKind, cli_installed: bool, cfg: &TeamProxyConfig) -> LoginPreflight {
    let Some(spec) = external_cli_for_pool(pool) else {
        return LoginPreflight::Ready;
    };
    if cli_installed {
        return LoginPreflight::Ready;
    }
    let notice = cli_not_installed_notice(spec);
    match login_needs_binary(pool, cfg) {
        Some(why) => LoginPreflight::Blocked(format!("{notice} {why}")),
        None => LoginPreflight::Notice(notice),
    }
}

/// Run the pool's interactive OAuth login and return the identity + tokens to save, with the
/// same metadata enrichment `import` uses. In `--json` mode stdout carries only JSON events
/// (`auth_url`, `waiting`); anything a child CLI prints goes to stderr.
async fn oauth_login_input(
    pool: PoolKind,
    config_path: &Path,
    cfg: &TeamProxyConfig,
    preferred_name: Option<String>,
    device_auth: bool,
    as_json: bool,
) -> Result<OAuthImportInput> {
    // Before any browser opens: say when the pool CLI is missing (stderr, so a `--json` stdout
    // stays an event stream), and stop when this login cannot work without it.
    let cli_installed = detect_external_cli_fast(pool).is_some_and(|s| s.installed);
    match login_preflight(pool, cli_installed, cfg) {
        LoginPreflight::Ready => {}
        LoginPreflight::Notice(line) => eprint_redacted(&line),
        LoginPreflight::Blocked(msg) => return Err(anyhow!(msg)),
    }
    let mut input: OAuthImportInput = match pool {
        PoolKind::Anthropic => {
            let tokens = login_anthropic_oauth(cfg.anthropic_token_url.as_deref(), |url| {
                if as_json {
                    println!("{}", format_login_auth_url(url, None, Some(false)));
                    println!("{}", format_login_waiting());
                } else {
                    println!("브라우저에서 로그인하세요:\n  {url}");
                    let _ = open_browser(url);
                }
            })
            .await?;
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Anthropic,
                source: "login".to_string(),
                account_uuid: None,
                account_id: None,
                email: None,
                team_id: None,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: tokens.access_token,
                refresh_token: tokens.refresh_token,
                id_token: None,
                expires_at: tokens.expires_at,
            }
        }
        PoolKind::Codex => {
            let creds = codex_cli_login(device_auth, as_json).await?;
            codex_import_input(preferred_name, "login", creds)
        }
        PoolKind::Agy => {
            let bin = resolve_agy_bin();
            let resolved = resolve_agy_oauth_client(
                cfg,
                None,
                bin.is_file().then_some(bin.as_path()),
                None,
            )
            .await?;
            let creds = login_agy_oauth(
                &resolved.client_id,
                &resolved.client_secret,
                cfg.agy_auth_url.as_deref(),
                cfg.agy_token_url.as_deref(),
                |url| {
                    if as_json {
                        println!("{}", format_login_auth_url(url, None, Some(false)));
                        println!("{}", format_login_waiting());
                    } else {
                        println!("Google(Antigravity) 로그인:\n  {url}");
                        let _ = open_browser(url);
                    }
                },
            )
            .await?;
            cache_agy_oauth_client(config_path, &resolved.client_id, &resolved.client_secret);
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Agy,
                source: "login".to_string(),
                account_uuid: Some(creds.account_uuid),
                account_id: None,
                email: creds.email,
                team_id: None,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: creds.id_token,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Grok => {
            let creds = login_grok_device(
                cfg.grok_oauth_client_id.as_deref(),
                cfg.grok_device_url.as_deref(),
                cfg.grok_token_url.as_deref(),
                |url, code| {
                    if as_json {
                        println!("{}", format_login_auth_url(url, Some(code), Some(false)));
                        println!("{}", format_login_waiting());
                    } else {
                        println!("xAI(Grok) 로그인 코드: {code}\n브라우저 주소: {url}");
                        let _ = open_browser(url);
                    }
                },
            )
            .await?;
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Grok,
                source: "login".to_string(),
                account_uuid: creds.account_uuid,
                account_id: None,
                email: creds.email,
                team_id: creds.team_id,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: creds.id_token,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Cursor => {
            let creds = login_cursor_browser(
                Some(&cfg.effective_upstream()),
                cfg.cursor_website_url.as_deref(),
                |url| {
                    if as_json {
                        println!("{}", format_login_auth_url(url, None, Some(false)));
                        println!("{}", format_login_waiting());
                    } else {
                        println!("Cursor 브라우저 로그인:\n  {url}");
                        let _ = open_browser(url);
                    }
                },
            )
            .await?;
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Cursor,
                source: "login".to_string(),
                account_uuid: creds.account_uuid,
                account_id: None,
                email: None,
                team_id: None,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: None,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Gateway => {
            return Err(anyhow!(
                "게이트웨이 풀은 API 키로 추가합니다: `teamgateway add --preset <openrouter|opengateway|custom> --name <이름> [--url <URL>]` (키는 실행 뒤 묻습니다)"
            ));
        }
    };
    enrich_oauth_input(pool, config_path, cfg, &mut input, None).await?;
    Ok(input)
}

/// Run `codex login` in a throwaway `CODEX_HOME` and read the tokens it wrote. In `--json`
/// mode the Codex CLI's own output goes to stderr so stdout stays a JSON event stream.
async fn wait_for_shutdown_only_signal() {
    let mut watcher = teamproxy_platform::SignalWatcher::new();
    loop {
        if matches!(
            watcher.next().await,
            teamproxy_platform::ProcessSignal::Shutdown
        ) {
            break;
        }
    }
}

async fn codex_cli_login(device_auth: bool, as_json: bool) -> Result<CodexCredentials> {
    let codex_bin = resolve_codex_cli_bin();
    // A fresh 0700 directory with a random name under the private scratch root (never the
    // shared system temp dir, where another user could pre-create or watch the path).
    let tmp_dir = teamproxy_platform::create_unique_private_dir(
        &teamproxy_platform::private_temp_root(),
        "codex-login-",
    )?;
    codex_cli_login_in_dir(
        &codex_bin,
        tmp_dir,
        device_auth,
        as_json,
        wait_for_shutdown_only_signal(),
    )
    .await
}

async fn codex_cli_login_in_dir<F>(
    codex_bin: &Path,
    tmp_dir: PathBuf,
    device_auth: bool,
    as_json: bool,
    cancel: F,
) -> Result<CodexCredentials>
where
    F: std::future::Future<Output = ()>,
{
    // Removed on every way out — an early `?`, a signal cancel (Ctrl-C/SIGTERM), or a panic —
    // never left on disk with `auth.json`.
    let _tmp_guard = TempDirGuard(tmp_dir.clone());
    let mut login_args = vec![
        "login".to_string(),
        "-c".to_string(),
        "cli_auth_credentials_store=\"file\"".to_string(),
    ];
    if device_auth {
        login_args.push("--device-auth".to_string());
    }
    if as_json {
        println!("{}", format_login_waiting());
    }
    let mut cmd = Command::new(codex_bin);
    cmd.args(&login_args).env("CODEX_HOME", &tmp_dir);
    scrub_all_teamclaude_env(&mut cmd, std::env::vars_os().map(|(k, _)| k));
    if as_json {
        cmd.stdout(Stdio::from(std::io::stderr()));
    }
    let mut async_cmd = tokio::process::Command::from(cmd);
    async_cmd.kill_on_drop(true);
    let status = match async_cmd.spawn() {
        Ok(mut child) => {
            tokio::pin!(cancel);
            tokio::select! {
                biased;
                _ = &mut cancel => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    return Err(anyhow!("Codex 로그인이 취소되었습니다."));
                }
                res = child.wait() => res,
            }
        }
        Err(e) => Err(e),
    };
    let auth_path = tmp_dir.join("auth.json");
    match status {
        Ok(st) if st.success() => import_codex_credentials(&auth_path.to_string_lossy()),
        Ok(st) => Err(anyhow!("Codex 로그인이 실패했습니다 (종료 코드 {:?}).", st.code())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(missing_pool_cli_error(PoolKind::Codex)),
        Err(e) => Err(anyhow!("Codex CLI 실행 실패({}): {e}", codex_bin.display())),
    }
}

fn codex_import_input(preferred_name: Option<String>, source: &str, creds: CodexCredentials) -> OAuthImportInput {
    OAuthImportInput {
        preferred_name,
        provider: PoolKind::Codex,
        source: source.to_string(),
        account_uuid: Some(creds.account_uuid),
        account_id: Some(creds.account_id),
        email: creds.email,
        team_id: None,
        plan_type: creds.plan_type,
        tier_id: None,
        project_id: None,
        access_token: creds.access_token,
        refresh_token: Some(creds.refresh_token),
        id_token: creds.id_token,
        expires_at: creds.expires_at,
    }
}

/// Remember the resolved Antigravity OAuth client in the (0600) config so later refreshes
/// need no binary scan.
fn cache_agy_oauth_client(config_path: &Path, client_id: &str, client_secret: &str) {
    let _ = atomic_config_update(config_path, PoolKind::Agy, |c| {
        c.agy_oauth_client_id = Some(client_id.to_string());
        c.agy_oauth_client_secret = Some(client_secret.to_string());
        Ok(())
    });
}

/// The shared core enrichment (`teamproxy_core::providers::enrich`), with the Antigravity
/// OAuth client it resolved cached in this config (a failed cache write is not an error).
async fn enrich_oauth_input(
    pool: PoolKind,
    config_path: &Path,
    cfg: &TeamProxyConfig,
    input: &mut OAuthImportInput,
    grok_client_id: Option<&str>,
) -> Result<()> {
    let outcome = core_enrich_oauth_input(pool, cfg, input, grok_client_id).await?;
    if let Some((id, secret)) = outcome.agy_oauth_client {
        cache_agy_oauth_client(config_path, &id, &secret);
    }
    Ok(())
}

/// An OAuth account written to the config.
struct SavedAccount {
    name: String,
    applied: &'static str,
    /// The refresh token the same account had before (it may now be orphaned); `None` when the
    /// replaced entry is not proven to be the account that logged in.
    previous_refresh_token: Option<String>,
    /// Config as written (revoke endpoint overrides etc.).
    config: TeamProxyConfig,
}

/// The Codex refresh token a new *login* (login / reauth) replaces and should revoke: the
/// previous one, when it differs from the new one. Import never revokes — it copies tokens the
/// local Codex CLI still uses, and revoking the older one could log both out.
pub fn codex_refresh_to_revoke(
    pool: PoolKind,
    previous: Option<&str>,
    new: Option<&str>,
) -> Option<String> {
    if pool != PoolKind::Codex {
        return None;
    }
    let prev = previous.filter(|p| !p.is_empty())?;
    (Some(prev) != new).then(|| prev.to_string())
}

/// After a fresh login replaced an account's tokens, revoke the Codex refresh token it orphaned.
async fn revoke_replaced_login_token(pool: PoolKind, saved: &SavedAccount, new_refresh: Option<&str>) {
    if let Some(rt) = codex_refresh_to_revoke(pool, saved.previous_refresh_token.as_deref(), new_refresh) {
        let _ = revoke_codex_refresh_token(&rt, saved.config.codex_revoke_url.as_deref()).await;
    }
}

/// Save a logged-in / imported OAuth account through `place_oauth_import` (metadata merge,
/// `subscriptionDisabled` reset) and tell a running server. Revoking a replaced token is the
/// caller's decision (login / reauth do, import does not). With `must_replace = Some(name)`
/// the plan has to land on that existing account (reauth) or nothing is written.
async fn save_oauth_account(
    pool: PoolKind,
    config_path: &Path,
    input: OAuthImportInput,
    must_replace: Option<&str>,
) -> Result<SavedAccount> {
    let mut saved_name = String::new();
    let mut old_refresh: Option<String> = None;
    let updated_cfg = atomic_config_update(config_path, pool, |c| {
        let planned = place_oauth_import(&c.accounts, input.clone())?;
        if let Some(want) = must_replace {
            let target_idx = c.accounts.iter().position(|a| a.name == want);
            if planned.index.is_none() || planned.index != target_idx {
                return Err(anyhow!("로그인한 계정이 \"{want}\"과 일치하지 않아 중단했습니다."));
            }
        }
        saved_name = planned.account.name.clone();
        old_refresh = planned.previous_refresh_token;
        match planned.index {
            Some(i) => c.accounts[i] = planned.account,
            None => c.accounts.push(planned.account),
        }
        Ok(())
    })?;

    let applied = notify_running_server_sync(pool, config_path, &updated_cfg)
        .await
        .applied_label();
    Ok(SavedAccount {
        name: saved_name,
        applied,
        previous_refresh_token: old_refresh,
        config: updated_cfg,
    })
}

async fn cmd_import(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag_before_double_dash(args, "--json");
    let file = flag_value_before_sep(args, "--file");
    let preferred_name = flag_value_before_sep(args, "--name");
    let cfg = load_or_create_config(config_path, pool)?;

    let mut grok_client_id: Option<String> = None;
    let mut input = match pool {
        PoolKind::Anthropic => {
            let src = &file.clone().unwrap_or_else(claude_credentials_file);
            let creds = import_claude_credentials(src)?;
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Anthropic,
                source: "import".to_string(),
                account_uuid: None,
                account_id: None,
                email: None,
                team_id: None,
                plan_type: creds.subscription_type,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: creds.refresh_token,
                id_token: None,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Codex => {
            let src = file.as_deref().unwrap_or("~/.codex/auth.json");
            codex_import_input(preferred_name, "import", import_codex_credentials(src)?)
        }
        PoolKind::Agy => {
            let creds = if let Some(ref f) = file {
                let raw = std::fs::read_to_string(teamproxy_platform::expand_tilde(f))?;
                let stored = parse_agy_stored_login(&raw)?;
                parse_agy_credentials(&stored)?
            } else {
                read_agy_keychain_login()?
            };
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Agy,
                source: "import".to_string(),
                account_uuid: Some(creds.account_uuid),
                account_id: None,
                email: creds.email,
                team_id: None,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: creds.id_token,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Grok => {
            let path = file.as_deref().map(teamproxy_platform::expand_tilde);
            let creds = read_grok_auth_file(path.as_deref(), cfg.grok_oauth_client_id.as_deref())?;
            grok_client_id = creds.client_id.clone();
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Grok,
                source: "import".to_string(),
                account_uuid: creds.account_uuid,
                account_id: None,
                email: creds.email,
                team_id: creds.team_id,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: creds.id_token,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Cursor => {
            let path = file.as_deref().map(teamproxy_platform::expand_tilde);
            let creds = read_cursor_local_login(path.as_deref())?;
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Cursor,
                source: "import".to_string(),
                account_uuid: creds.account_uuid,
                account_id: None,
                email: None,
                team_id: None,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: None,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Gateway => {
            return Err(anyhow!(
                "게이트웨이 풀은 `teamgateway add --preset <openrouter|opengateway|custom> --name <이름>`으로 추가하세요 (키는 실행 뒤 묻습니다)."
            ));
        }
    };
    enrich_oauth_input(pool, config_path, &cfg, &mut input, grok_client_id.as_deref()).await?;

    let saved = save_oauth_account(pool, config_path, input, None).await?;
    if as_json {
        println!(
            "{}",
            json!({ "ok": true, "account": saved.name, "applied": saved.applied })
        );
    } else {
        println!(
            "[{}] 계정 \"{}\" 가져오기 완료 (반영: {}).",
            pool.display_title(),
            saved.name,
            saved.applied
        );
    }
    Ok(0)
}

/// A secret from standard input, so it is neither in the process list nor in the shell history:
/// asked for without echo on a terminal, else everything that is piped in (without its last line
/// break).
fn read_secret_from_stdin(prompt: &str) -> Result<String> {
    use std::io::{IsTerminal as _, Read as _};
    let mut stdin = std::io::stdin();
    if stdin.is_terminal() {
        return teamproxy_platform::read_hidden_line(prompt)
            .map_err(|e| anyhow!("입력을 읽지 못했습니다: {e} (파이프나 파일로 넣을 수도 있습니다: … < 파일)"));
    }
    let mut buf = String::new();
    stdin.read_to_string(&mut buf)?;
    Ok(buf.trim_end_matches(['\r', '\n']).to_string())
}

async fn cmd_add_gateway(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    cmd_add_gateway_with(pool, config_path, args, read_secret_from_stdin).await
}

/// The `--route` prefixes of `add`, each checked; a last `--route` without its value is refused
/// too, or the account would be added open to every path.
fn gateway_routes(args: &[String]) -> Result<Vec<String>> {
    if before_double_dash(args).last().is_some_and(|a| a == "--route") {
        return Err(anyhow!("--route 뒤에 경로 접두가 없습니다(예: --route /v1/videos)."));
    }
    flag_values(args, "--route").iter().map(|r| check_route_prefix(r)).collect()
}

/// [`cmd_add_gateway`] with the way a key that is not in `args` is asked for.
async fn cmd_add_gateway_with(
    pool: PoolKind,
    config_path: &Path,
    args: &[String],
    read_key: impl FnOnce(&str) -> Result<String>,
) -> Result<i32> {
    if pool != PoolKind::Gateway {
        return Err(anyhow!(
            "`add` 명령은 게이트웨이 풀(teamgateway) 전용입니다. 다른 풀은 `login` 또는 `import`를 사용하세요."
        ));
    }
    let as_json = has_flag_before_double_dash(args, "--json");
    let preset_raw = flag_value_before_sep(args, "--preset").unwrap_or_else(|| "openrouter".to_string());
    let preset = GatewayPreset::from_str_loose(&preset_raw).ok_or_else(|| {
        anyhow!("지원하지 않는 프리셋입니다({preset_raw}). openrouter | opengateway | custom 중 하나를 선택하세요.")
    })?;
    let raw_url = flag_value_before_sep(args, "--url")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if preset == GatewayPreset::Custom && raw_url.is_none() {
        return Err(anyhow!("custom 프리셋은 --url <Base URL> 옵션이 필수입니다."));
    }
    let resolved_url = resolve_account_base_url(
        raw_url.as_deref(),
        Some(preset.id()),
        pool.default_upstream(),
    );
    // Validate URL syntax eagerly.
    teamproxy_core::providers::gateway::join_gateway_upstream_url(&resolved_url, "/v1/models")?;

    let routes = match gateway_routes(args) {
        Ok(routes) => routes,
        Err(e) => {
            if as_json {
                emit_json_err("invalid_route", &e.to_string());
            } else {
                eprint_redacted(&format!("[TeamGateway] {e}"));
            }
            return Ok(2);
        }
    };

    // Asked for last, once the rest of the command is known to be good.
    let api_key = match flag_value_before_sep(args, "--api-key") {
        Some(key) => key,
        None => read_key("API 키 (화면에 보이지 않음): ")?,
    };
    let api_key = api_key.trim().to_string();
    if api_key.is_empty() {
        return Err(anyhow!("API 키가 비어 있습니다. --api-key <키>로 주거나 표준 입력으로 넣으세요."));
    }

    let default_model = flag_value_before_sep(args, "--model")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let http_referer = flag_value_before_sep(args, "--referer")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let x_title = flag_value_before_sep(args, "--title")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut saved_name = flag_value_before_sep(args, "--name")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_default();

    let updated = atomic_config_update(config_path, pool, |c| {
        if saved_name.is_empty() {
            for i in 1..=999 {
                let cand = format!("{}-{i}", preset.id());
                if !c.accounts.iter().any(|a| a.name == cand) {
                    saved_name = cand;
                    break;
                }
            }
        }
        if c.accounts.iter().any(|a| a.name == saved_name) {
            return Err(anyhow!("계정 이름 \"{saved_name}\"이 이미 존재합니다."));
        }
        c.provider = Some(pool.as_provider_str().to_string());
        c.accounts.push(AccountConfig {
            name: saved_name.clone(),
            account_type: "apikey".to_string(),
            provider: Some(pool.as_provider_str().to_string()),
            source: Some("gateway".to_string()),
            plan_type: Some(preset.short_badge().to_string()),
            api_key: Some(api_key.clone()),
            enabled: Some(true),
            gateway_preset: Some(preset.id().to_string()),
            base_url: Some(resolved_url.clone()),
            default_model: default_model.clone(),
            http_referer: http_referer.clone(),
            x_title: x_title.clone(),
            route_prefixes: (!routes.is_empty()).then(|| routes.clone()),
            ..Default::default()
        });
        Ok(())
    })?;

    let applied = notify_running_server_sync(pool, config_path, &updated).await.applied_label();
    if as_json {
        println!(
            "{}",
            json!({
                "ok": true,
                "pool": pool.pool_key(),
                "account": saved_name,
                "preset": preset.id(),
                "baseUrl": resolved_url,
                "defaultModel": default_model,
                "routePrefixes": routes,
                "applied": applied,
            })
        );
    } else {
        println!(
            "[TeamGateway] {} 계정 \"{saved_name}\" 추가 완료 ({resolved_url}, 반영: {applied}).",
            preset.display_name()
        );
    }
    Ok(0)
}

async fn cmd_reauth(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag_before_double_dash(args, "--json");
    if pool == PoolKind::Gateway {
        return Err(anyhow!("게이트웨이 풀은 API 키 계정이라 재인증이 없습니다."));
    }
    let pos = positional_args(args, &["--config"]);
    let name = pos
        .first()
        .ok_or_else(|| anyhow!("재인증할 계정 이름을 지정하세요: {} reauth <이름>", pool.cli_name()))?;
    let cfg = load_or_create_config(config_path, pool)?;
    let target = cfg
        .accounts
        .iter()
        .find(|a| a.name == *name)
        .ok_or_else(|| anyhow!("계정 \"{name}\"을 찾을 수 없습니다."))?
        .clone();
    if target.account_type != "oauth" {
        return Err(anyhow!("계정 \"{name}\"은 OAuth 계정이 아닙니다."));
    }
    if target.enabled == Some(false) {
        return Err(anyhow!("계정 \"{name}\"이 비활성 상태입니다."));
    }

    // Re-login with the same flow as `login` (JSON events in --json mode), then verify the
    // identity before anything is overwritten.
    let mut input = oauth_login_input(
        pool,
        config_path,
        &cfg,
        Some(target.name.clone()),
        has_flag_before_double_dash(args, "--device-auth"),
        as_json,
    )
    .await?;
    ensure_reauth_identity(&target, &input)?;
    input.source = "reauth".to_string();
    let new_refresh = input.refresh_token.clone();
    let saved = save_oauth_account(pool, config_path, input, Some(&target.name)).await?;
    revoke_replaced_login_token(pool, &saved, new_refresh.as_deref()).await;
    if as_json {
        println!("{}", format_login_done_ok(&saved.name, Some(saved.applied)));
    } else {
        println!(
            "[{}] 계정 \"{}\" 재인증 완료 (반영: {}).",
            pool.display_title(),
            saved.name,
            saved.applied
        );
    }
    Ok(0)
}

/// `--header "Name: value"` → `(Name, value)`; the name must be a valid HTTP token.
pub fn parse_header_arg(raw: &str) -> Result<(String, String)> {
    let (name, value) = raw
        .split_once(':')
        .ok_or_else(|| anyhow!("--header는 \"이름: 값\" 꼴이어야 합니다: {raw}"))?;
    let name = name.trim();
    let value = value.trim();
    http::header::HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| anyhow!("헤더 이름이 올바르지 않습니다: {name}"))?;
    http::header::HeaderValue::from_str(value)
        .map_err(|_| anyhow!("헤더 값이 올바르지 않습니다: {name}"))?;
    Ok((name.to_string(), value.to_string()))
}

async fn cmd_api(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let cfg = load_or_create_config(config_path, pool)?;
    let pos = positional_args(args, &["--config", "--data", "--header"]);
    if pos.len() < 2 {
        return Err(anyhow!("사용법: {} api <METHOD> <PATH> [--data JSON]", pool.cli_name()));
    }
    let method: Method = pos[0].to_uppercase().parse()?;
    let path = &pos[1];
    if !teamproxy_server::is_origin_form_target(path) {
        return Err(anyhow!("PATH는 `/`로 시작하는 origin-form이어야 합니다."));
    }
    let headers = flag_values(args, "--header")
        .iter()
        .map(|h| parse_header_arg(h))
        .collect::<Result<Vec<_>>>()?;
    // Remote client mode talks to the remote pool with its token; local mode to the live port.
    let (base_url, api_key, verified_pid) = match cfg.client {
        Some(ref client) => (
            client.url.trim_end_matches('/').to_string(),
            Some(client.token.clone()),
            None,
        ),
        None => {
            let (port, pid) = probe_running_server(config_path, &cfg)
                .await
                .map(|(p, pid, _)| (p, pid))
                .unwrap_or_else(|| (cfg.effective_port(), None));
            (format!("http://127.0.0.1:{port}"), local_proxy_key(&cfg, pid), pid)
        }
    };
    let client = build_http_client(Some(Duration::from_secs(60)), false)?;
    let mut req = client.request(method, format!("{base_url}{path}"));
    if let Some(ref key) = api_key {
        req = req.header("x-api-key", key);
    }
    let has_content_type = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"));
    for (k, v) in &headers {
        req = req.header(k.as_str(), v.as_str());
    }
    if let Some(data) = flag_value_before_sep(args, "--data") {
        if !has_content_type {
            req = req.header("content-type", "application/json");
        }
        req = req.body(data);
    }
    let resp = req.send().await?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    println!("{text}");
    if let Some(hint) = unverified_local_auth_hint(pool, &cfg, verified_pid, status) {
        eprint_redacted(&format!("[{}] {hint}", pool.display_title()));
    }
    Ok(if status.is_success() { 0 } else { 1 })
}

// ── Status, accounts, and account management commands ────────────────────

/// Enrich a remote `/teamproxy/status` JSON payload with local-mode `--json` parity fields
/// (`currentAccount`, `usableCount`, `totalCount`, `fiveHour`, `sevenDay`, `plan`, `type`,
/// `provider`, `quotaStale`, `rateLimitedUntil`, `error`) while preserving all remote fields.
fn enrich_remote_status_json(pool: PoolKind, data: &mut Value) {
    let Some(obj) = data.as_object_mut() else {
        return;
    };
    let mut current_account: Option<String> = None;
    let mut usable_count: usize = 0;
    let mut total_count: usize = 0;

    if let Some(arr) = obj.get_mut("accounts").and_then(|v| v.as_array_mut()) {
        total_count = arr.len();
        for acct in arr.iter_mut() {
            let Some(a) = acct.as_object_mut() else {
                continue;
            };
            let enabled = a.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
            let usable = a.get("usable").and_then(|v| v.as_bool()).unwrap_or(false);
            if enabled && usable {
                usable_count += 1;
            }
            if current_account.is_none()
                && a.get("active").and_then(|v| v.as_bool()) == Some(true)
            {
                current_account = a
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
            }
            if !a.contains_key("type") {
                // Gateway accounts are API keys; every other pool logs in with OAuth.
                let kind = if pool == PoolKind::Gateway { "api" } else { "oauth" };
                a.insert("type".to_string(), json!(kind));
            }
            if !a.contains_key("provider") {
                a.insert("provider".to_string(), json!(pool.as_provider_str()));
            }
            if !a.contains_key("plan") {
                let plan = a.get("tag").cloned().unwrap_or(Value::Null);
                a.insert("plan".to_string(), plan);
            }
            if !a.contains_key("quotaStale") {
                let stale = a.get("stale").cloned().unwrap_or(json!(false));
                a.insert("quotaStale".to_string(), stale);
            }
            if !a.contains_key("fiveHour") {
                let fh = a
                    .get("session")
                    .and_then(|s| s.as_object())
                    .map(|s| {
                        json!({
                            "usedPct": s.get("pct").cloned().unwrap_or(Value::Null),
                            "resetsAt": s.get("resetsAt").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .unwrap_or(Value::Null);
                a.insert("fiveHour".to_string(), fh);
            }
            if !a.contains_key("sevenDay") {
                let sd = a
                    .get("weekly")
                    .and_then(|w| w.as_object())
                    .map(|w| {
                        json!({
                            "usedPct": w.get("pct").cloned().unwrap_or(Value::Null),
                            "resetsAt": w.get("resetsAt").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .unwrap_or(Value::Null);
                a.insert("sevenDay".to_string(), sd);
            }
            if !a.contains_key("rateLimitedUntil") {
                a.insert("rateLimitedUntil".to_string(), Value::Null);
            }
            if !a.contains_key("error") {
                // Same value local mode reports: the cause (`auth-revoked`, …) when known.
                let err_val = if a.get("state").and_then(|v| v.as_str()) == Some("error") {
                    a.get("errorReason")
                        .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
                        .cloned()
                        .unwrap_or_else(|| json!("error"))
                } else {
                    Value::Null
                };
                a.insert("error".to_string(), err_val);
            }
        }
    }

    obj.insert("ok".to_string(), json!(true));
    obj.insert("running".to_string(), json!(true));
    obj.insert("remote".to_string(), json!(true));
    obj.insert(
        "currentAccount".to_string(),
        current_account.map(Value::String).unwrap_or(Value::Null),
    );
    obj.insert("usableCount".to_string(), json!(usable_count));
    obj.insert("totalCount".to_string(), json!(total_count));
}

async fn cmd_status(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag_before_double_dash(args, "--json");
    let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));

    if let Some(ref client) = cfg.client {
        let mut data = remote_call(client, Method::GET, "/teamproxy/status", None).await?;
        if as_json {
            enrich_remote_status_json(pool, &mut data);
            println!("{data}");
        } else {
            println!("{} (원격: {})", pool.display_title(), client.url);
            for line in render_pool_table(&data, pool, 100, false, now_ms()) {
                println!("{line}");
            }
        }
        return Ok(0);
    }

    let live = probe_running_server(config_path, &cfg).await;
    let running = live.is_some();
    let (port, pid, live_status) = match live {
        Some((p, pid, val)) => (p, pid, Some(val)),
        None => (cfg.effective_port(), None, None),
    };
    let views = account_views(&cfg.accounts, live_status.as_ref());
    let usable_count = live_status
        .as_ref()
        .and_then(|s| s.get("usableCount"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let current_account = live_status
        .as_ref()
        .and_then(|s| s.get("currentAccount"))
        .cloned()
        .unwrap_or(Value::Null);
    let manual_account = live_status
        .as_ref()
        .and_then(|s| s.get("manualAccount"))
        .cloned()
        .unwrap_or(Value::Null);
    let byok = live_status
        .as_ref()
        .and_then(|s| s.get("byok"))
        .cloned()
        .unwrap_or(Value::Null);

    if as_json {
        println!(
            "{}",
            json!({
                "ok": true,
                "running": running,
                "pool": pool.pool_key(),
                "port": port,
                "pid": pid,
                "currentAccount": current_account,
                "manualAccount": manual_account,
                "usableCount": usable_count,
                "totalCount": cfg.accounts.len(),
                "switchThreshold": cfg.effective_switch_threshold(),
                "byok": byok,
                "accounts": views,
            })
        );
    } else if let Some(ref ls) = live_status {
        println!(
            "{} | 실행 중 (포트 {port}, pid {:?})",
            pool.display_title(),
            pid
        );
        for line in render_pool_table(ls, pool, 100, false, now_ms()) {
            println!("{line}");
        }
    } else {
        println!(
            "{} | 중지됨 (설정 계정 {}개, 포트 {port})",
            pool.display_title(),
            cfg.accounts.len()
        );
        for v in &views {
            println!(
                "  {}. {} [{}] enabled={}",
                v.n, v.name, v.account_type, v.enabled
            );
        }
    }
    Ok(0)
}

async fn cmd_accounts(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag_before_double_dash(args, "--json");
    let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));

    if let Some(ref client) = cfg.client {
        let mut data = remote_call(client, Method::GET, "/teamproxy/status", None).await?;
        if as_json {
            enrich_remote_status_json(pool, &mut data);
            let accounts = data.get("accounts").cloned().unwrap_or_else(|| json!([]));
            println!(
                "{}",
                json!({
                    "ok": true,
                    "running": true,
                    "remote": true,
                    "pool": pool.pool_key(),
                    "currentAccount": data.get("currentAccount").cloned().unwrap_or(Value::Null),
                    "usableCount": data.get("usableCount").cloned().unwrap_or(json!(0)),
                    "totalCount": data.get("totalCount").cloned().unwrap_or(json!(0)),
                    "accounts": accounts,
                })
            );
        } else {
            for line in render_pool_table(&data, pool, 100, false, now_ms()) {
                println!("{line}");
            }
        }
        return Ok(0);
    }

    let live = probe_running_server(config_path, &cfg).await;
    let running = live.is_some();
    let views = account_views(&cfg.accounts, live.as_ref().map(|(_, _, v)| v));
    if as_json {
        println!(
            "{}",
            json!({
                "ok": true,
                "running": running,
                "pool": pool.pool_key(),
                "accounts": views,
            })
        );
    } else if views.is_empty() {
        println!("등록된 계정이 없습니다. `{} login`으로 추가하세요.", pool.cli_name());
    } else {
        for v in &views {
            let route = match v.route_prefixes.as_slice() {
                [] => String::new(),
                routes => format!(" route={}", routes.join(",")),
            };
            println!(
                "{}. {} ({}) enabled={} priority={:?} usable={:?}{route}",
                v.n, v.name, v.account_type, v.enabled, v.priority, v.usable
            );
        }
    }
    Ok(0)
}

/// The remote pool's current account number for `name` (the `n` its account routes take).
async fn remote_account_n(client: &RemoteClientConfig, name: &str) -> Result<Option<u64>> {
    let st = remote_call(client, Method::GET, "/teamproxy/status", None).await?;
    Ok(st
        .get("accounts")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|a| a.get("name").and_then(|v| v.as_str()) == Some(name))
        })
        .and_then(|a| a.get("n").and_then(|v| v.as_u64())))
}

fn remote_account_not_found(name: &str, as_json: bool) -> Result<i32> {
    if as_json {
        return Ok(emit_json_err(
            "account_not_found",
            &format!("원격 계정 \"{name}\"을 찾을 수 없습니다."),
        ));
    }
    Err(anyhow!("원격 계정 \"{name}\"을 찾을 수 없습니다."))
}

fn mark_remote_applied(res: &mut Value) {
    if let Some(obj) = res.as_object_mut() {
        obj.entry("ok".to_string()).or_insert(json!(true));
        obj.entry("applied".to_string()).or_insert(json!("remote"));
    }
}

async fn cmd_remove(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag_before_double_dash(args, "--json");
    let pos = positional_args(args, &["--config"]);
    let target = pos
        .first()
        .ok_or_else(|| anyhow!("사용법: {} remove <계정 이름>", pool.cli_name()))?;
    let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    if let Some(ref client) = cfg.client {
        let Some(n) = remote_account_n(client, target).await? else {
            return remote_account_not_found(target, as_json);
        };
        let mut res = remote_call(
            client,
            Method::POST,
            &format!("/teamproxy/accounts/{n}/remove"),
            Some(&json!({ "name": target })),
        )
        .await?;
        if as_json {
            mark_remote_applied(&mut res);
            println!("{res}");
        } else {
            println!("[{}] 원격 계정 \"{target}\" 삭제 완료.", pool.display_title());
        }
        return Ok(0);
    }
    let mut found = false;
    let updated = atomic_config_update(config_path, pool, |c| {
        if let Some(idx) = c.accounts.iter().position(|a| a.name == *target) {
            c.accounts.remove(idx);
            found = true;
        }
        Ok(())
    })?;
    if !found {
        if as_json {
            return Ok(emit_json_err(
                "account_not_found",
                &format!("Account \"{target}\" not found"),
            ));
        }
        return Err(anyhow!("계정 \"{target}\"을 찾을 수 없습니다."));
    }
    let applied = notify_running_server_sync(pool, config_path, &updated).await.applied_label();
    if as_json {
        println!("{}", json!({ "ok": true, "account": target, "applied": applied }));
    } else {
        println!("[{}] 계정 \"{target}\" 삭제 완료 (반영: {applied}).", pool.display_title());
    }
    Ok(0)
}

async fn cmd_toggle_enabled(
    pool: PoolKind,
    config_path: &Path,
    args: &[String],
    enable: bool,
) -> Result<i32> {
    let as_json = has_flag_before_double_dash(args, "--json");
    let pos = positional_args(args, &["--config"]);
    let target = pos.first().ok_or_else(|| {
        anyhow!(
            "사용법: {} {} <계정 이름>",
            pool.cli_name(),
            if enable { "enable" } else { "disable" }
        )
    })?;
    let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    if let Some(ref client) = cfg.client {
        let Some(n) = remote_account_n(client, target).await? else {
            return remote_account_not_found(target, as_json);
        };
        let action = if enable { "enable" } else { "disable" };
        let mut res = remote_call(
            client,
            Method::POST,
            &format!("/teamproxy/accounts/{n}/{action}"),
            Some(&json!({ "name": target })),
        )
        .await?;
        if as_json {
            mark_remote_applied(&mut res);
            println!("{res}");
        } else {
            println!("[{}] 원격 계정 \"{target}\" {} 완료.", pool.display_title(), if enable { "활성화" } else { "비활성화" });
        }
        return Ok(0);
    }

    let mut found = false;
    let updated = atomic_config_update(config_path, pool, |c| {
        if let Some(idx) = c.accounts.iter().position(|a| a.name == *target) {
            apply_account_action_to_config(
                &mut c.accounts,
                idx,
                if enable { "enable" } else { "disable" },
                None,
            );
            found = true;
        }
        Ok(())
    })?;
    if !found {
        if as_json {
            return Ok(emit_json_err(
                "account_not_found",
                &format!("Account \"{target}\" not found"),
            ));
        }
        return Err(anyhow!("계정 \"{target}\"을 찾을 수 없습니다."));
    }
    let applied = notify_running_server_sync(pool, config_path, &updated).await.applied_label();
    if as_json {
        println!(
            "{}",
            json!({ "ok": true, "account": target, "enabled": enable, "applied": applied })
        );
    } else {
        println!(
            "[{}] 계정 \"{target}\" {} 완료 (반영: {applied}).",
            pool.display_title(),
            if enable { "활성화" } else { "비활성화" }
        );
    }
    Ok(0)
}

async fn cmd_priority(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag_before_double_dash(args, "--json");
    let pos = positional_args(args, &["--config"]);
    if pos.len() < 2 {
        return Err(anyhow!(
            "사용법: {} priority <계정 이름> <숫자|top|auto>",
            pool.cli_name()
        ));
    }
    let target = &pos[0];
    let parsed = parse_priority(&Value::String(pos[1].clone()))
        .ok_or_else(|| anyhow!("잘못된 우선순위 값입니다: {}", pos[1]))?;

    let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    if let Some(ref client) = cfg.client {
        let Some(n) = remote_account_n(client, target).await? else {
            return remote_account_not_found(target, as_json);
        };
        let mut res = remote_call(
            client,
            Method::POST,
            &format!("/teamproxy/accounts/{n}/priority"),
            Some(&json!({ "name": target, "priority": pos[1] })),
        )
        .await?;
        if as_json {
            mark_remote_applied(&mut res);
            println!("{res}");
        } else {
            println!("[{}] 원격 계정 \"{target}\" 우선순위 {} 설정 완료.", pool.display_title(), pos[1]);
        }
        return Ok(0);
    }

    let mut found = false;
    let mut new_prio: Option<i64> = None;
    let mut tied = Vec::new();
    let updated = atomic_config_update(config_path, pool, |c| {
        if let Some(idx) = c.accounts.iter().position(|a| a.name == *target) {
            apply_account_action_to_config(&mut c.accounts, idx, "priority", Some(&parsed));
            new_prio = c.accounts[idx].priority;
            tied = tied_with(&c.accounts, idx);
            found = true;
        }
        Ok(())
    })?;
    if !found {
        if as_json {
            return Ok(emit_json_err(
                "account_not_found",
                &format!("Account \"{target}\" not found"),
            ));
        }
        return Err(anyhow!("계정 \"{target}\"을 찾을 수 없습니다."));
    }
    let applied = notify_running_server_sync(pool, config_path, &updated).await.applied_label();
    if as_json {
        println!(
            "{}",
            json!({
                "ok": true,
                "account": target,
                "priority": new_prio,
                "tiedWith": tied,
                "applied": applied,
            })
        );
    } else {
        println!(
            "[{}] 계정 \"{target}\" 우선순위 {:?} 설정 완료 (반영: {applied}).",
            pool.display_title(),
            new_prio
        );
        if !tied.is_empty() {
            println!("  참고: {}과 같은 순번입니다.", tied.join(", "));
        }
    }
    Ok(0)
}

async fn cmd_rename(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    #[derive(Debug)]
    enum RenameAbort {
        NotFound,
        InvalidName(String),
    }

    impl std::fmt::Display for RenameAbort {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::NotFound => write!(f, "account_not_found"),
                Self::InvalidName(msg) => write!(f, "{msg}"),
            }
        }
    }

    impl std::error::Error for RenameAbort {}

    let as_json = has_flag_before_double_dash(args, "--json");
    let pos = positional_args(args, &["--config"]);
    if pos.len() != 2 {
        return Err(anyhow!(
            "사용법: {} rename <번호|이름> <새 이름> [--json]",
            pool.cli_name()
        ));
    }
    let target = &pos[0];
    let new_name = &pos[1];

    if load_config(config_path)?.is_some_and(|c| c.client.is_some()) {
        return Err(anyhow!(
            "원격 모드에서는 계정 이름 변경을 지원하지 않습니다. 서버 머신에서 직접 실행하세요."
        ));
    }

    let mut renamed: Option<(usize, String, String)> = None;
    let updated = match atomic_config_update(config_path, pool, |c| {
        let Some(idx) = c
            .accounts
            .iter()
            .position(|a| a.name == *target)
            .or_else(|| {
                target
                    .parse::<usize>()
                    .ok()
                    .filter(|&num| (1..=c.accounts.len()).contains(&num))
                    .map(|num| num - 1)
            })
        else {
            return Err(anyhow::Error::new(RenameAbort::NotFound));
        };
        let validated = validate_account_name(new_name, &c.accounts, Some(idx))
            .map_err(|msg| anyhow::Error::new(RenameAbort::InvalidName(msg)))?;
        let old_name = c.accounts[idx].name.clone();
        c.accounts[idx].name = validated.clone();
        renamed = Some((idx, old_name, validated));
        Ok(())
    }) {
        Ok(cfg) => cfg,
        Err(err) => {
            if let Some(abort) = err.downcast_ref::<RenameAbort>() {
                return match abort {
                    RenameAbort::NotFound => {
                        let msg = format!("계정 \"{target}\"을 찾을 수 없습니다.");
                        if as_json {
                            Ok(emit_json_err("account_not_found", &msg))
                        } else {
                            Err(anyhow!("{msg}"))
                        }
                    }
                    RenameAbort::InvalidName(msg) => {
                        if as_json {
                            Ok(emit_json_err("invalid_name", msg))
                        } else {
                            Err(anyhow!("{msg}"))
                        }
                    }
                };
            }
            return Err(err);
        }
    };

    let Some((idx, old_name, validated)) = renamed else {
        return Err(anyhow!("계정 이름 변경 결과를 확인하지 못했습니다."));
    };
    let account_id = updated.accounts[idx].id.clone();
    let sync = notify_running_server_sync(pool, config_path, &updated).await;
    if as_json {
        println!(
            "{}",
            json!({
                "ok": true,
                "n": idx + 1,
                "id": account_id,
                "oldName": old_name,
                "newName": validated,
                "applied": sync.applied_label(),
            })
        );
    } else {
        println!(
            "[{}] 계정 이름 변경: \"{}\" → \"{}\" ({})",
            pool.cli_name(),
            old_name,
            validated,
            sync.applied_label()
        );
    }
    Ok(0)
}

/// A non-2xx control-API answer as the command's failure (never reported as success).
fn http_failure_with_hint(
    code: &str,
    status: reqwest::StatusCode,
    body: &Value,
    as_json: bool,
    hint: Option<String>,
) -> Result<i32> {
    let detail = body
        .get("error")
        .and_then(|e| e.get("message").or(Some(e)))
        .and_then(|v| v.as_str())
        .or_else(|| body.get("message").and_then(|v| v.as_str()))
        .unwrap_or("");
    let mut msg = if detail.is_empty() {
        format!("서버가 HTTP {}로 거절했습니다.", status.as_u16())
    } else {
        format!("서버가 HTTP {}로 거절했습니다: {detail}", status.as_u16())
    };
    if let Some(h) = hint {
        msg.push(' ');
        msg.push_str(&h);
    }
    if as_json {
        return Ok(emit_json_err(code, &msg));
    }
    Err(anyhow!(msg))
}

async fn cmd_use(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag_before_double_dash(args, "--json");
    let pos = positional_args(args, &["--config"]);
    let target = pos
        .first()
        .ok_or_else(|| anyhow!("사용법: {} use <번호|이름|auto>", pool.cli_name()))?;
    let cfg = load_or_create_config(config_path, pool)?;

    let (base_url, api_key, verified_pid, remote_mode) = if let Some(ref client) = cfg.client {
        (client.url.clone(), Some(client.token.clone()), None, true)
    } else {
        let Some((port, pid, _)) = probe_running_server(config_path, &cfg).await else {
            if as_json {
                return Ok(emit_json_err("not_running", "Server is not running"));
            }
            return Err(anyhow!("실행 중인 서버가 없습니다."));
        };
        (
            format!("http://127.0.0.1:{port}"),
            local_proxy_key(&cfg, pid),
            pid,
            false,
        )
    };
    let client = build_http_client(Some(Duration::from_secs(10)), false)?;

    if target.eq_ignore_ascii_case("auto") {
        let mut req = client.post(format!("{base_url}/teamproxy/use/auto"));
        if let Some(ref key) = api_key {
            req = req.header("x-api-key", key);
        }
        let resp = req.send().await?;
        let st = resp.status();
        let val: Value = resp.json().await.unwrap_or(Value::Null);
        if !st.is_success() {
            return http_failure_with_hint(
                "use_auto_failed",
                st,
                &val,
                as_json,
                unverified_local_auth_hint(pool, &cfg, verified_pid, st),
            );
        }
        if as_json {
            println!(
                "{}",
                json!({
                    "ok": true,
                    "released": val.get("released").cloned().unwrap_or(Value::Null),
                    "account": val.get("current").cloned().unwrap_or(Value::Null),
                    "manual": false,
                    "applied": if remote_mode { "remote" } else { "live" },
                })
            );
        } else {
            println!("[{}] 자동 선택 순서로 복귀했습니다.", pool.display_title());
        }
        return Ok(0);
    }

    let mut status_req = client.get(format!("{base_url}/teamproxy/status"));
    if let Some(ref key) = api_key {
        status_req = status_req.header("x-api-key", key);
    }
    let status_resp = status_req.send().await?;
    let status_code = status_resp.status();
    let status_val: Value = status_resp.json().await.unwrap_or(Value::Null);
    if !status_code.is_success() {
        return http_failure_with_hint(
            "status_failed",
            status_code,
            &status_val,
            as_json,
            unverified_local_auth_hint(pool, &cfg, verified_pid, status_code),
        );
    }
    let accounts = status_val
        .get("accounts")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let chosen = if let Ok(num) = target.parse::<usize>() {
        accounts
            .iter()
            .find(|a| a.get("n").and_then(|v| v.as_u64()) == Some(num as u64))
    } else {
        accounts
            .iter()
            .find(|a| a.get("name").and_then(|v| v.as_str()) == Some(target.as_str()))
    };
    let Some(acct) = chosen else {
        if as_json {
            return Ok(emit_json_err("account_not_found", "계정을 찾을 수 없습니다."));
        }
        return Err(anyhow!("계정 \"{target}\"을 찾을 수 없습니다."));
    };
    let n = acct.get("n").and_then(|v| v.as_u64()).unwrap_or(1);
    let name = acct.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let mut use_req = client
        .post(format!("{base_url}/teamproxy/accounts/{n}/use"))
        .json(&json!({ "name": name }));
    if let Some(ref key) = api_key {
        use_req = use_req.header("x-api-key", key);
    }
    let resp = use_req.send().await?;
    let st = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if !st.is_success() {
        if let Some(hint) = unverified_local_auth_hint(pool, &cfg, verified_pid, st) {
            return http_failure_with_hint("use_failed", st, &body, as_json, Some(hint));
        }
        let code = body
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("use_failed");
        let reason = body
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("unusable");
        if as_json {
            return Ok(emit_json_err(code, &format!("{name}: {reason}")));
        }
        return Err(anyhow!("{name}: 지금 사용할 수 없습니다 ({reason})."));
    }
    if as_json {
        println!(
            "{}",
            json!({
                "ok": true,
                "account": name,
                "n": n,
                "manual": true,
                "applied": if remote_mode { "remote" } else { "live" },
            })
        );
    } else {
        println!("[{}] 수동 계정 \"{name}\"({n}번)으로 전환했습니다 (순번은 그대로).", pool.display_title());
    }
    Ok(0)
}

async fn cmd_reload(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag_before_double_dash(args, "--json");
    let cfg = load_or_create_config(config_path, pool)?;
    if let Some(ref client) = cfg.client {
        let data = remote_call(client, Method::POST, "/teamproxy/reload", None).await?;
        return finish_reload(pool, as_json, "원격 풀 ", &data, data.clone());
    }
    let Some((port, pid, _)) = probe_running_server(config_path, &cfg).await else {
        if as_json {
            return Ok(emit_json_err("not_running", "Server is not running"));
        }
        return Err(anyhow!("실행 중인 서버가 없습니다."));
    };
    let client = build_http_client(Some(Duration::from_secs(30)), false)?;
    let mut req = client.post(format!("http://127.0.0.1:{port}/teamproxy/reload"));
    if let Some(key) = local_proxy_key(&cfg, pid) {
        req = req.header("x-api-key", key);
    }
    let resp = req.send().await?;
    let st = resp.status();
    let val: Value = resp.json().await.unwrap_or(Value::Null);
    if !st.is_success() {
        let hint = unverified_local_auth_hint(pool, &cfg, pid, st);
        if as_json {
            let base = val
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("Reload failed");
            let msg = match hint {
                Some(h) => format!("{base} ({h})"),
                None => base.to_string(),
            };
            return Ok(emit_json_err("reload_failed", &msg));
        }
        return match hint {
            Some(h) => Err(anyhow!("재측정 실패 (HTTP {}): {h}", st.as_u16())),
            None => Err(anyhow!("재측정 실패 (HTTP {})", st.as_u16())),
        };
    }
    let out = json!({
        "ok": true,
        "measured": val.get("measured").cloned().unwrap_or(json!(0)),
        "targets": val.get("targets").cloned().unwrap_or(json!(0)),
        "total": val.get("total").cloned().unwrap_or(json!(0)),
        "unmeasured": val.get("unmeasured").cloned().unwrap_or_else(|| json!([])),
    });
    finish_reload(pool, as_json, "", &val, out)
}

/// Report the `200` answer `data` of a reload by the shared rule ([`describe_reload`]): text, or
/// `out` with `--json` — to which a failure adds the fields of every other JSON error line. The
/// exit code is the same either way: `0` only when something was measured, so a pool with no
/// account to measure is no failure in the app's words but `1` for a script.
fn finish_reload(pool: PoolKind, as_json: bool, whose: &str, data: &Value, mut out: Value) -> Result<i32> {
    let nothing = data.get("measured").and_then(Value::as_u64) == Some(0);
    let outcome = describe_reload(data).and_then(|said| if nothing { Err(said) } else { Ok(said) });
    if as_json {
        if let Err(ref why) = outcome {
            merge_json(&mut out, json!({ "done": true, "ok": false, "error": "reload_failed", "message": why }));
        }
        println!("{out}");
        return Ok(i32::from(outcome.is_err()));
    }
    let said = outcome.map_err(|why| anyhow!("{whose}{why}"))?;
    println!("[{}] {whose}{said}", pool.display_title());
    Ok(0)
}

async fn cmd_subscription(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag_before_double_dash(args, "--json");
    let pos = positional_args(args, &["--config", "--ends-on"]);
    if pos.len() < 2 {
        return Err(anyhow!(
            "사용법: {} subscription <계정> <cancel|clear|disabled|ok> [--ends-on YYYY-MM-DD]",
            pool.cli_name()
        ));
    }
    let selector = &pos[0];
    let action = pos[1].as_str();
    let ends_on = flag_value_before_sep(args, "--ends-on");

    let mut matched_name = String::new();
    let updated = atomic_config_update(config_path, pool, |c| {
        let matches: Vec<usize> = c
            .accounts
            .iter()
            .enumerate()
            .filter(|(_, a)| selector_matches(&a.name, a.email.as_deref(), selector))
            .map(|(i, _)| i)
            .collect();
        if matches.len() != 1 {
            return Err(anyhow!(
                "계정 \"{selector}\"을 정확히 1개 찾지 못했습니다 ({}개 일치).",
                matches.len()
            ));
        }
        let idx = matches[0];
        matched_name = c.accounts[idx].name.clone();
        match action {
            "cancel" => {
                if pool != PoolKind::Codex {
                    return Err(anyhow!("cancel은 Codex 풀에서만 지원됩니다."));
                }
                let ends_at = match ends_on.as_deref() {
                    Some(d) => Some(cancellation_ends_at(d, None)?),
                    None => None,
                };
                c.accounts[idx].subscription_cancellation =
                    Some(apply_subscription_cancellation(ends_at.as_deref(), now_ms())?);
            }
            "clear" => {
                c.accounts[idx].subscription_cancellation = None;
            }
            "disabled" => {
                c.accounts[idx].subscription_disabled = Some(true);
            }
            "ok" => {
                c.accounts[idx].subscription_disabled = None;
            }
            other => return Err(anyhow!("알 수 없는 subscription 동작: {other}")),
        }
        Ok(())
    })?;
    let applied = notify_running_server_sync(pool, config_path, &updated).await.applied_label();
    if as_json {
        println!(
            "{}",
            json!({ "ok": true, "account": matched_name, "action": action, "applied": applied })
        );
    } else {
        println!(
            "[{}] 계정 \"{matched_name}\" 구독 상태({action}) 저장 완료 (반영: {applied}).",
            pool.display_title()
        );
    }
    Ok(0)
}

async fn cmd_env(pool: PoolKind, config_path: &Path, _args: &[String]) -> Result<i32> {
    let cfg = load_or_create_config(config_path, pool)?;
    // The port `run` would use: the running server's own (`server --port N`), else the config's.
    let port = match probe_running_server(config_path, &cfg).await {
        Some((port, _, _)) => port,
        None => local_server_port(config_path, &cfg).await,
    };
    match pool {
        PoolKind::Anthropic => {
            // No ANTHROPIC_API_KEY: Claude Code would switch from subscription (OAuth) mode to
            // API-key mode; `run` launches it the same way (base URL only).
            println!("export ANTHROPIC_BASE_URL=\"http://127.0.0.1:{port}\"");
        }
        PoolKind::Codex => {
            println!("export TEAMCODEX_BASE_URL=\"http://127.0.0.1:{port}/codex\"");
        }
        PoolKind::Agy => {
            println!("export CLOUD_CODE_URL=\"http://127.0.0.1:{port}\"");
        }
        PoolKind::Grok => {
            println!("export GROK_CLI_CHAT_PROXY_BASE_URL=\"http://127.0.0.1:{port}/v1\"");
        }
        PoolKind::Cursor => {
            println!("export CURSOR_API_ENDPOINT=\"http://localhost:{port}\"");
        }
        PoolKind::Gateway => {
            let default_model = cfg
                .accounts
                .iter()
                .find(|a| a.enabled != Some(false))
                .and_then(|a| a.default_model.as_deref());
            let env_map = build_gateway_run_env(port, cfg.proxy.api_key.as_deref(), default_model);
            let mut keys: Vec<&String> = env_map.keys().collect();
            keys.sort();
            for k in keys {
                println!("export {k}={}", posix_single_quote(&env_map[k]));
            }
        }
    }
    Ok(0)
}

/// `value` as one POSIX shell word: single-quoted, with each `'` written as `'\''`. Nothing
/// inside single quotes is expanded, so a model name or key with `"`, `$`, `` ` `` or `;` can
/// never run anything when the output is `eval`ed.
pub fn posix_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// `value` as one argument of a command line shown for the user to copy: unchanged when it is
/// one plain word everywhere, else quoted for this OS's shells (cmd and PowerShell both take
/// `"…"`; an account name with `"` in it has no spelling both take and is only wrapped).
pub fn shell_arg(value: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | '+' | ':' | '/');
    if !value.is_empty() && value.chars().all(plain) {
        value.to_string()
    } else if teamproxy_platform::platform_name() == "windows" {
        format!("\"{value}\"")
    } else {
        posix_single_quote(value)
    }
}

// ── BYOK subcommand (shared master key, Basic Auth, and per-pool controls) ─

pub use teamproxy_core::byok::{remote_byok_new_key, REMOTE_BYOK_KEY_HIDDEN_NOTICE};

/// Mark a remote `byok/enable`·`byok/rotate` answer whose key was withheld (`apiKeyHidden` +
/// `notice`), so `--json` callers see why there is no key, like the text output does.
pub fn mark_remote_byok_key_hidden(data: &mut Value) {
    if remote_byok_new_key(data).is_some() {
        return;
    }
    if let Some(obj) = data.as_object_mut() {
        obj.insert("apiKeyHidden".to_string(), json!(true));
        obj.insert("notice".to_string(), json!(REMOTE_BYOK_KEY_HIDDEN_NOTICE));
    }
}

/// The text line for the new key of a remote `byok/enable`·`byok/rotate` answer.
pub fn remote_byok_key_line(data: &Value, label: &str) -> String {
    match remote_byok_new_key(data) {
        Some(k) => format!("  {label}: {k}"),
        None => format!("  {REMOTE_BYOK_KEY_HIDDEN_NOTICE}"),
    }
}

fn strip_sensitive_byok_fields(val: &mut Value) {
    if let Some(obj) = val.as_object_mut() {
        obj.remove("password");
        obj.remove("passwordHash");
        obj.remove("password_hash");
    }
}

fn read_byok_auth_credentials(args: &[String]) -> Result<(String, String)> {
    let user = flag_value_before_sep(args, "--user")
        .or_else(|| flag_value_before_sep(args, "--username"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("--user <아이디>를 지정해야 합니다."))?;
    if user.contains(':') {
        return Err(anyhow!(
            "BYOK Basic Auth 아이디에는 ':' 문자를 사용할 수 없습니다."
        ));
    }
    let pass = if has_flag_before_double_dash(args, "--password-stdin") {
        read_secret_from_stdin("BYOK 비밀번호 (화면에 보이지 않음): ")?
    } else if let Some(p) = flag_value_before_sep(args, "--password") {
        p
    } else {
        return Err(anyhow!(
            "--password <비밀번호> 또는 --password-stdin 중 하나를 지정해야 합니다."
        ));
    };
    if pass.is_empty() {
        return Err(anyhow!("BYOK Basic Auth 비밀번호는 비어 있을 수 없습니다."));
    }
    Ok((user, pass))
}

async fn cmd_byok(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag_before_double_dash(args, "--json");
    let pos = positional_args(
        args,
        &["--config", "--prefix", "--user", "--username", "--password"],
    );
    let sub = pos.first().map(String::as_str).unwrap_or("status");
    let sub2 = pos.get(1).map(String::as_str);
    let allow_local = has_flag_before_double_dash(args, "--allow-local-without-key");
    let is_shared_flag = has_flag_before_double_dash(args, "--shared");

    // In remote client mode, manage BYOK directly on the remote TeamProxy server so
    // `/byok/*` calls through the local loopback relay or Tailscale URL succeed immediately.
    let existing_cfg =
        load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    if let Some(ref client) = existing_cfg.client {
        let local_port = local_server_port(config_path, &existing_cfg).await;
        match sub {
            "on" | "enable" => {
                let body = if allow_local {
                    json!({ "allowLocalWithoutKey": true })
                } else {
                    json!({})
                };
                let mut data =
                    remote_call(client, Method::POST, "/teamproxy/byok/enable", Some(&body)).await?;
                strip_sensitive_byok_fields(&mut data);
                let prefix = data
                    .get("prefix")
                    .and_then(|v| v.as_str())
                    .unwrap_or("/byok");
                let local_base = format_byok_base_url(local_port, prefix);
                let remote_base = format!(
                    "{}{}/v1",
                    client.url.trim_end_matches('/'),
                    prefix.trim_end_matches('/')
                );
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("remote".to_string(), json!(true));
                    obj.insert("localBaseUrl".to_string(), json!(local_base));
                    obj.insert("remoteBaseUrl".to_string(), json!(remote_base));
                    obj.insert("baseUrl".to_string(), json!(local_base));
                    obj.insert("applied".to_string(), json!("remote"));
                }
                mark_remote_byok_key_hidden(&mut data);
                if as_json {
                    println!("{data}");
                } else {
                    println!(
                        "[{}] 원격 서버({}) BYOK 활성화 완료.",
                        pool.display_title(),
                        client.url
                    );
                    println!("  로컬 중계 Base URL : {local_base}");
                    println!("  원격 Base URL      : {remote_base}");
                    println!("{}", remote_byok_key_line(&data, "API Key            "));
                }
                return Ok(0);
            }
            "off" | "disable" => {
                let mut data =
                    remote_call(client, Method::POST, "/teamproxy/byok/disable", None).await?;
                strip_sensitive_byok_fields(&mut data);
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("remote".to_string(), json!(true));
                    obj.insert("applied".to_string(), json!("remote"));
                }
                if as_json {
                    println!("{data}");
                } else {
                    println!(
                        "[{}] 원격 서버({}) BYOK를 껐습니다.",
                        pool.display_title(),
                        client.url
                    );
                }
                return Ok(0);
            }
            "rotate" if is_shared_flag => {
                let mut data =
                    remote_call(client, Method::POST, "/teamproxy/byok/shared/rotate", None)
                        .await?;
                strip_sensitive_byok_fields(&mut data);
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("remote".to_string(), json!(true));
                    obj.insert("shared".to_string(), json!(true));
                    obj.insert("applied".to_string(), json!("remote"));
                }
                if as_json {
                    println!("{data}");
                } else {
                    println!(
                        "[공용 BYOK] 원격 서버({}) 공용 마스터 키를 재발급했습니다.",
                        client.url
                    );
                    if let Some(k) = data
                        .get("apiKey")
                        .or_else(|| data.get("sharedApiKey"))
                        .and_then(|v| v.as_str())
                    {
                        println!("  마스터 API Key : {k}");
                    }
                    println!("  6개 풀 전체에 즉시 반영됩니다.");
                }
                return Ok(0);
            }
            "rotate" => {
                let mut data =
                    remote_call(client, Method::POST, "/teamproxy/byok/rotate", None).await?;
                strip_sensitive_byok_fields(&mut data);
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("remote".to_string(), json!(true));
                    obj.insert("applied".to_string(), json!("remote"));
                }
                mark_remote_byok_key_hidden(&mut data);
                if as_json {
                    println!("{data}");
                } else {
                    println!(
                        "[{}] 원격 서버({}) BYOK 키를 재발급했습니다.",
                        pool.display_title(),
                        client.url
                    );
                    println!("{}", remote_byok_key_line(&data, "API Key "));
                }
                return Ok(0);
            }
            "shared" => match sub2.unwrap_or("status") {
                "status" => {
                    let mut data =
                        remote_call(client, Method::GET, "/teamproxy/byok/shared/status", None)
                            .await?;
                    strip_sensitive_byok_fields(&mut data);
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert("remote".to_string(), json!(true));
                        obj.insert("shared".to_string(), json!(true));
                    }
                    if as_json {
                        println!("{data}");
                    } else {
                        let shared_enabled = data
                            .get("sharedEnabled")
                            .or_else(|| data.get("enabled"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        println!(
                            "[공용 BYOK] 원격({}) 상태: {}",
                            client.url,
                            if shared_enabled { "켜짐" } else { "꺼짐" }
                        );
                        if let Some(k) = data
                            .get("sharedApiKey")
                            .or_else(|| data.get("apiKey"))
                            .and_then(|v| v.as_str())
                        {
                            println!("  마스터 API Key : {k}");
                        }
                        let basic_on = data
                            .get("basicAuthEnabled")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let user = data.get("username").and_then(|v| v.as_str()).unwrap_or("");
                        if basic_on {
                            println!("  Basic Auth     : 켜짐 (사용자: {user})");
                        } else {
                            println!("  Basic Auth     : 꺼짐");
                        }
                    }
                    return Ok(0);
                }
                "rotate" => {
                    let mut data =
                        remote_call(client, Method::POST, "/teamproxy/byok/shared/rotate", None)
                            .await?;
                    strip_sensitive_byok_fields(&mut data);
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert("remote".to_string(), json!(true));
                        obj.insert("shared".to_string(), json!(true));
                        obj.insert("applied".to_string(), json!("remote"));
                    }
                    if as_json {
                        println!("{data}");
                    } else {
                        println!(
                            "[공용 BYOK] 원격 서버({}) 공용 마스터 키를 재발급했습니다.",
                            client.url
                        );
                        if let Some(k) = data
                            .get("apiKey")
                            .or_else(|| data.get("sharedApiKey"))
                            .and_then(|v| v.as_str())
                        {
                            println!("  마스터 API Key : {k}");
                        }
                        println!("  6개 풀 전체에 즉시 반영됩니다.");
                    }
                    return Ok(0);
                }
                other => {
                    return Err(anyhow!(
                        "알 수 없는 byok shared 하위 명령: {other} (status|rotate)"
                    ));
                }
            },
            "auth" => match sub2.unwrap_or("") {
                "set" => {
                    let (user, pass) = read_byok_auth_credentials(args)?;
                    let body = json!({ "username": user, "password": pass });
                    let mut data = remote_call(
                        client,
                        Method::POST,
                        "/teamproxy/byok/shared/auth",
                        Some(&body),
                    )
                    .await?;
                    strip_sensitive_byok_fields(&mut data);
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert("remote".to_string(), json!(true));
                        obj.insert("applied".to_string(), json!("remote"));
                    }
                    if as_json {
                        println!("{data}");
                    } else {
                        let shown_user = data
                            .get("username")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&user);
                        println!(
                            "[공용 BYOK] 원격 서버({}) HTTP Basic Auth 계정을 설정했습니다.",
                            client.url
                        );
                        println!("  사용자 아이디 : {shown_user}");
                        println!("  6개 풀 전체에 즉시 반영됩니다.");
                    }
                    return Ok(0);
                }
                "clear" => {
                    let body = json!({ "clear": true });
                    let mut data = remote_call(
                        client,
                        Method::POST,
                        "/teamproxy/byok/shared/auth",
                        Some(&body),
                    )
                    .await?;
                    strip_sensitive_byok_fields(&mut data);
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert("remote".to_string(), json!(true));
                        obj.insert("applied".to_string(), json!("remote"));
                    }
                    if as_json {
                        println!("{data}");
                    } else {
                        println!(
                            "[공용 BYOK] 원격 서버({}) HTTP Basic Auth 설정을 해제했습니다.",
                            client.url
                        );
                        println!("  6개 풀 전체에 즉시 반영됩니다.");
                    }
                    return Ok(0);
                }
                _ => {
                    return Err(anyhow!(
                        "사용법: {} byok auth set --user <아이디> (--password <비밀번호> | --password-stdin) | clear",
                        pool.cli_name()
                    ));
                }
            },
            "status" => {
                let mut data =
                    remote_call(client, Method::GET, "/teamproxy/byok/status", None).await?;
                strip_sensitive_byok_fields(&mut data);
                let prefix = data
                    .get("prefix")
                    .and_then(|v| v.as_str())
                    .unwrap_or("/byok");
                let local_base = format_byok_base_url(local_port, prefix);
                let remote_base = format!(
                    "{}{}/v1",
                    client.url.trim_end_matches('/'),
                    prefix.trim_end_matches('/')
                );
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("remote".to_string(), json!(true));
                    obj.insert("localBaseUrl".to_string(), json!(local_base));
                    obj.insert("remoteBaseUrl".to_string(), json!(remote_base));
                    obj.insert("baseUrl".to_string(), json!(local_base));
                }
                if as_json {
                    println!("{data}");
                } else {
                    let enabled = data
                        .get("enabled")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    println!(
                        "[{}] 원격({}) BYOK 상태: {}",
                        pool.display_title(),
                        client.url,
                        if enabled { "켜짐" } else { "꺼짐" }
                    );
                    println!("  로컬 중계 Base URL : {local_base}");
                    println!("  원격 Base URL      : {remote_base}");
                    if let Some(k) = data.get("apiKey").and_then(|v| v.as_str()) {
                        println!("  API Key            : {k}");
                    }
                    if let Some(sk) = data.get("sharedApiKey").and_then(|v| v.as_str()) {
                        println!("  공용 마스터 키     : {sk}");
                    }
                    if let Some(basic_on) = data.get("basicAuthEnabled").and_then(|v| v.as_bool()) {
                        let user = data.get("username").and_then(|v| v.as_str()).unwrap_or("");
                        if basic_on {
                            println!("  Basic Auth         : 켜짐 (사용자: {user})");
                        } else {
                            println!("  Basic Auth         : 꺼짐");
                        }
                    }
                }
                return Ok(0);
            }
            _ => {}
        }
    }

    match sub {
        "on" | "enable" => {
            let mut enable_res = None;
            let updated = atomic_config_update(config_path, pool, |cfg| {
                if allow_local {
                    cfg.byok
                        .get_or_insert_with(Default::default)
                        .allow_local_without_key = Some(true);
                }
                if let Some(pfx) = flag_value_before_sep(args, "--prefix") {
                    cfg.byok.get_or_insert_with(Default::default).prefix = Some(pfx);
                }
                let shared = read_shared_byok_of(cfg);
                enable_res = Some(enable_byok(cfg, shared.as_ref()));
                Ok(())
            })?;
            let res = enable_res.ok_or_else(|| anyhow!("BYOK 활성화 결과를 얻지 못했습니다."))?;
            let applied = notify_running_server_sync(pool, config_path, &updated).await.applied_label();
            let base_url = format_byok_base_url(local_server_port(config_path, &updated).await, &res.prefix);
            if as_json {
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "enabled": res.enabled,
                        "generated": res.generated,
                        "apiKey": res.api_key,
                        "prefix": res.prefix,
                        "baseUrl": base_url,
                        "allowLocalWithoutKey": res.allow_local_without_key,
                        "minUsableAccounts": res.min_usable_accounts,
                        "maxConcurrent": res.max_concurrent,
                        "applied": applied,
                    })
                );
            } else {
                println!(
                    "[{}] BYOK 활성화 완료 ({}, 반영: {applied})",
                    pool.display_title(),
                    if res.generated {
                        "고정 API 키 자동 생성됨"
                    } else {
                        "기존 고정 API 키 유지"
                    }
                );
                println!("  Base URL : {base_url}");
                println!("  API Key  : {}", res.api_key);
                println!("  서드파티 앱에 위 Base URL과 API Key를 그대로 붙여 넣으세요.");
            }
            Ok(0)
        }
        "off" | "disable" => {
            let updated = atomic_config_update(config_path, pool, |cfg| {
                disable_byok(cfg);
                Ok(())
            })?;
            let applied = notify_running_server_sync(pool, config_path, &updated).await.applied_label();
            if as_json {
                println!(
                    "{}",
                    json!({ "ok": true, "enabled": false, "applied": applied })
                );
            } else {
                println!(
                    "[{}] BYOK를 껐습니다 (기존 고정키는 보존됨, 반영: {applied}).",
                    pool.display_title()
                );
            }
            Ok(0)
        }
        "rotate" if is_shared_flag => {
            let shared_path = cli_shared_byok_path(&existing_cfg)?;
            let updated = rotate_shared_byok_key(&shared_path)?;
            let basic_auth_enabled = updated.enabled && updated.has_basic_auth();
            let username = if basic_auth_enabled {
                updated.username.clone()
            } else {
                String::new()
            };
            if as_json {
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "shared": true,
                        "apiKey": updated.api_key,
                        "sharedEnabled": updated.enabled,
                        "sharedConfigPath": shared_path.to_string_lossy(),
                        "basicAuthEnabled": basic_auth_enabled,
                        "username": username,
                    })
                );
            } else {
                println!("[공용 BYOK] 공용 마스터 키를 재발급했습니다.");
                println!("  마스터 API Key : {}", updated.api_key);
                println!("  설정 파일      : {}", shared_path.display());
                println!("  6개 풀 전체에 즉시 반영됩니다.");
            }
            Ok(0)
        }
        "rotate" => {
            let mut fresh = String::new();
            let updated = atomic_config_update(config_path, pool, |cfg| {
                fresh = rotate_byok_key(cfg);
                Ok(())
            })?;
            let applied = notify_running_server_sync(pool, config_path, &updated).await.applied_label();
            if as_json {
                println!(
                    "{}",
                    json!({ "ok": true, "apiKey": fresh, "applied": applied })
                );
            } else {
                println!(
                    "[{}] 새 BYOK 고정 API 키를 생성해 교체했습니다 (반영: {applied}).",
                    pool.display_title()
                );
                println!("  API Key  : {fresh}");
            }
            Ok(0)
        }
        "shared" => match sub2.unwrap_or("status") {
            "status" => {
                let shared_path = cli_shared_byok_path(&existing_cfg)?;
                let shared = ensure_shared_byok_config(&shared_path)?;
                let has_shared_key = shared.has_valid_key();
                let shared_api_key_val = if shared.enabled && has_shared_key {
                    Value::String(shared.api_key.clone())
                } else {
                    Value::Null
                };
                let basic_auth_enabled = shared.enabled && shared.has_basic_auth();
                let username = if basic_auth_enabled {
                    shared.username.clone()
                } else {
                    String::new()
                };
                if as_json {
                    println!(
                        "{}",
                        json!({
                            "ok": true,
                            "shared": true,
                            "sharedEnabled": shared.enabled,
                            "hasSharedKey": has_shared_key,
                            "sharedApiKey": shared_api_key_val,
                            "apiKey": if shared.enabled && has_shared_key {
                                Value::String(shared.api_key.clone())
                            } else {
                                Value::Null
                            },
                            "prefix": shared.prefix,
                            "minUsableAccounts": shared.min_usable_accounts,
                            "maxConcurrent": shared.max_concurrent,
                            "sharedConfigPath": shared_path.to_string_lossy(),
                            "basicAuthEnabled": basic_auth_enabled,
                            "username": username,
                        })
                    );
                } else {
                    println!(
                        "[공용 BYOK] 상태: {}",
                        if shared.enabled { "켜짐" } else { "꺼짐" }
                    );
                    println!(
                        "  마스터 API Key : {}",
                        if shared.enabled && has_shared_key {
                            shared.api_key.as_str()
                        } else if !shared.enabled {
                            "꺼짐"
                        } else {
                            "미설정"
                        }
                    );
                    if basic_auth_enabled {
                        println!("  Basic Auth     : 켜짐 (사용자: {username})");
                    } else {
                        println!("  Basic Auth     : 꺼짐");
                    }
                    println!("  설정 파일      : {}", shared_path.display());
                }
                Ok(0)
            }
            "rotate" => {
                let shared_path = cli_shared_byok_path(&existing_cfg)?;
                let updated = rotate_shared_byok_key(&shared_path)?;
                let basic_auth_enabled = updated.enabled && updated.has_basic_auth();
                let username = if basic_auth_enabled {
                    updated.username.clone()
                } else {
                    String::new()
                };
                if as_json {
                    println!(
                        "{}",
                        json!({
                            "ok": true,
                            "shared": true,
                            "apiKey": updated.api_key,
                            "sharedEnabled": updated.enabled,
                            "sharedConfigPath": shared_path.to_string_lossy(),
                            "basicAuthEnabled": basic_auth_enabled,
                            "username": username,
                        })
                    );
                } else {
                    println!("[공용 BYOK] 공용 마스터 키를 재발급했습니다.");
                    println!("  마스터 API Key : {}", updated.api_key);
                    println!("  설정 파일      : {}", shared_path.display());
                    println!("  6개 풀 전체에 즉시 반영됩니다.");
                }
                Ok(0)
            }
            other => Err(anyhow!(
                "알 수 없는 byok shared 하위 명령: {other} (status|rotate)"
            )),
        },
        "auth" => match sub2.unwrap_or("") {
            "set" => {
                let (user, pass) = read_byok_auth_credentials(args)?;
                let shared_path = cli_shared_byok_path(&existing_cfg)?;
                let updated = set_shared_byok_basic_auth(&shared_path, &user, &pass)?;
                let basic_auth_enabled = updated.enabled && updated.has_basic_auth();
                let username = if basic_auth_enabled {
                    updated.username.clone()
                } else {
                    String::new()
                };
                if as_json {
                    println!(
                        "{}",
                        json!({
                            "ok": true,
                            "basicAuthEnabled": basic_auth_enabled,
                            "username": username,
                            "sharedConfigPath": shared_path.to_string_lossy(),
                        })
                    );
                } else {
                    println!("[공용 BYOK] HTTP Basic Auth 계정을 설정했습니다.");
                    println!("  사용자 아이디 : {username}");
                    println!("  6개 풀 전체에 즉시 반영됩니다.");
                }
                Ok(0)
            }
            "clear" => {
                let shared_path = cli_shared_byok_path(&existing_cfg)?;
                let _updated = clear_shared_byok_basic_auth(&shared_path)?;
                if as_json {
                    println!(
                        "{}",
                        json!({
                            "ok": true,
                            "basicAuthEnabled": false,
                            "username": "",
                            "sharedConfigPath": shared_path.to_string_lossy(),
                        })
                    );
                } else {
                    println!("[공용 BYOK] HTTP Basic Auth 설정을 해제했습니다.");
                    println!("  6개 풀 전체에 즉시 반영됩니다.");
                }
                Ok(0)
            }
            _ => Err(anyhow!(
                "사용법: {} byok auth set --user <아이디> (--password <비밀번호> | --password-stdin) | clear",
                pool.cli_name()
            )),
        },
        "status" => {
            let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
            let shared_path = cli_shared_byok_path(&cfg)?;
            let shared = ensure_shared_byok_config(&shared_path)?;
            let norm = normalize_byok_config_with_shared(cfg.byok.as_ref(), Some(&shared));
            let base_url = format_byok_base_url(local_server_port(config_path, &cfg).await, &norm.prefix);
            let stored_key = cfg.byok.as_ref().and_then(|b| b.api_key.clone());
            let has_shared_key = shared.has_valid_key();
            let shared_api_key_val = if shared.enabled && has_shared_key {
                Value::String(shared.api_key.clone())
            } else {
                Value::Null
            };
            let basic_auth_enabled = shared.enabled && shared.has_basic_auth();
            let username = if basic_auth_enabled {
                shared.username.clone()
            } else {
                String::new()
            };
            if as_json {
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "enabled": norm.enabled,
                        "prefix": norm.prefix,
                        "baseUrl": base_url,
                        "hasKey": !norm.api_key.is_empty() || stored_key.as_deref().is_some_and(|k| !k.is_empty()),
                        "apiKey": if norm.enabled && !norm.api_key.is_empty() {
                            Value::String(norm.api_key.clone())
                        } else {
                            Value::Null
                        },
                        "allowLocalWithoutKey": norm.allow_local_without_key,
                        "minUsableAccounts": norm.min_usable_accounts,
                        "maxConcurrent": norm.max_concurrent,
                        "error": norm.error,
                        "sharedEnabled": shared.enabled,
                        "hasSharedKey": has_shared_key,
                        "sharedApiKey": shared_api_key_val,
                        "sharedConfigPath": shared_path.to_string_lossy(),
                        "basicAuthEnabled": basic_auth_enabled,
                        "username": username,
                    })
                );
            } else {
                println!(
                    "[{}] BYOK 상태: {}",
                    pool.display_title(),
                    if norm.enabled { "켜짐" } else { "꺼짐" }
                );
                println!("  Base URL       : {base_url}");
                if norm.enabled && !norm.api_key.is_empty() {
                    println!("  API Key        : {}", norm.api_key);
                } else if let Some(ref err) = norm.error {
                    println!("  안내           : {err}");
                }
                println!(
                    "  공용 마스터 키 : {}",
                    if shared.enabled && has_shared_key {
                        shared.api_key.as_str()
                    } else if !shared.enabled {
                        "꺼짐"
                    } else {
                        "미설정"
                    }
                );
                if basic_auth_enabled {
                    println!("  Basic Auth     : 켜짐 (사용자: {username})");
                } else {
                    println!("  Basic Auth     : 꺼짐");
                }
                println!("  공용 설정 파일 : {}", shared_path.display());
            }
            Ok(0)
        }
        other => Err(anyhow!(
            "알 수 없는 byok 하위 명령: {other} (on|off|rotate [--shared]|status|shared|auth)"
        )),
    }
}

// ── Remote Tailscale serve & client-mode commands ────────────────────────

/// Run one `tailscale` command through the shared [`teamproxy_server::remote::run_tailscale`]; a
/// non-zero exit or a call still running at `limit` is an error carrying what it printed.
async fn run_tailscale(ts: &Path, args: &[&str], limit: impl Future<Output = ()>) -> Result<()> {
    teamproxy_server::remote::run_tailscale(ts, args, limit)
        .await
        .map(|_| ())
        .map_err(|e| anyhow!(e))
}

/// The login (`LoginName`) of the user this machine's tailscale is signed in as, from
/// `tailscale status --json` (`Self.UserID` → `User[<id>].LoginName`).
pub fn parse_tailscale_self_login(status: &Value) -> Option<String> {
    let uid = status.get("Self")?.get("UserID")?;
    let key = match uid {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => return None,
    };
    status
        .get("User")?
        .get(&key)?
        .get("LoginName")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

async fn detect_tailscale_login(ts: &Path, limit: impl Future<Output = ()>) -> Option<String> {
    tailscale_login_from(ts, &["status", "--json"], limit).await
}

/// The login in what `<ts> <args>` prints; `None` when it fails, says none, or is still running
/// at `limit`.
async fn tailscale_login_from(ts: &Path, args: &[&str], limit: impl Future<Output = ()>) -> Option<String> {
    let out = teamproxy_server::remote::run_tailscale(ts, args, limit).await.ok()?;
    let val: Value = serde_json::from_str(&out).ok()?;
    parse_tailscale_self_login(&val)
}

/// `remote …`; `ts` is the `tailscale` binary to run ([`default_tailscale_bin`]).
pub async fn run_remote(pool: PoolKind, config_path: &Path, args: &[String], ts: &Path) -> Result<i32> {
    let as_json = has_flag_before_double_dash(args, "--json");
    let pos = positional_args(args, &["--config", "--token-file", "--port", "--allow-login"]);
    let sub = pos.first().map(String::as_str).unwrap_or("status");

    match sub {
        "on" => {
            let port_override = match flag_value_before_sep(args, "--port") {
                Some(raw) => Some(
                    raw.parse::<u16>()
                        .map_err(|_| anyhow!("--port 값이 올바르지 않습니다: {raw}"))?,
                ),
                None => None,
            };
            let current =
                load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
            let current_remote = current.remote.clone().unwrap_or_default();
            let remote_port = port_override
                .or(current_remote.port)
                .unwrap_or_else(|| pool.default_remote_port());
            let local_port = local_server_port(config_path, &current).await;

            // The server only admits listed Tailscale logins, so an empty list would lock
            // everyone out: take `--allow-login`, else keep the saved list, else the login
            // this machine's tailscale is signed in as.
            let explicit: Vec<String> = flag_values(args, "--allow-login")
                .iter()
                .flat_map(|v| v.split(','))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            let allow_logins = if !explicit.is_empty() {
                explicit
            } else if !current_remote.allow_logins.is_empty() {
                current_remote.allow_logins.clone()
            } else {
                let login = detect_tailscale_login(ts, tailscale_limit()).await.ok_or_else(|| {
                    anyhow!("허용할 Tailscale 로그인을 찾지 못했습니다. --allow-login <로그인>으로 지정하세요.")
                })?;
                vec![login]
            };

            run_tailscale(
                ts,
                &[
                    "serve",
                    "--bg",
                    &format!("--https={remote_port}"),
                    &format!("http://127.0.0.1:{local_port}"),
                ],
                tailscale_limit(),
            )
            .await?;
            let updated = atomic_config_update(config_path, pool, |cfg| {
                let rem = cfg.remote.get_or_insert_with(RemoteConfig::default);
                rem.enabled = true;
                if rem.token.as_deref().unwrap_or("").is_empty() {
                    rem.token = Some(new_remote_token());
                }
                if let Some(p) = port_override {
                    rem.port = Some(p);
                }
                rem.allow_logins = allow_logins.clone();
                Ok(())
            })?;
            let applied = notify_running_server_sync(pool, config_path, &updated).await.applied_label();
            if as_json {
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "enabled": true,
                        "port": remote_port,
                        "allowLogins": allow_logins,
                        "applied": applied,
                    })
                );
            } else {
                println!(
                    "[{}] 원격 접속(Tailscale serve https:{remote_port} -> 127.0.0.1:{local_port})을 켰습니다 (허용 로그인: {}, 반영: {applied}).",
                    pool.display_title(),
                    allow_logins.join(", ")
                );
            }
            Ok(0)
        }
        "off" => {
            let mut remote_port = pool.default_remote_port();
            // Close the server side first (safe direction), then drop the tailscale route.
            let updated = atomic_config_update(config_path, pool, |cfg| {
                let rem = cfg.remote.get_or_insert_with(RemoteConfig::default);
                rem.enabled = false;
                remote_port = rem.port.unwrap_or_else(|| pool.default_remote_port());
                Ok(())
            })?;
            let applied = notify_running_server_sync(pool, config_path, &updated).await.applied_label();
            run_tailscale(ts, &["serve", &format!("--https={remote_port}"), "off"], tailscale_limit()).await?;
            if as_json {
                println!("{}", json!({ "ok": true, "enabled": false, "applied": applied }));
            } else {
                println!("[{}] 원격 접속을 껐습니다 (반영: {applied}).", pool.display_title());
            }
            Ok(0)
        }
        "token" => {
            let rotate = has_flag_before_double_dash(args, "--rotate");
            let mut token = String::new();
            let mut changed = false;
            let updated = atomic_config_update(config_path, pool, |cfg| {
                let rem = cfg.remote.get_or_insert_with(RemoteConfig::default);
                if rotate || rem.token.as_deref().unwrap_or("").is_empty() {
                    rem.token = Some(new_remote_token());
                    changed = true;
                }
                token = rem.token.clone().unwrap_or_default();
                Ok(())
            })?;
            // A new token (first issue or rotation) must reach a running server.
            let outcome = if changed {
                Some(notify_running_server_sync(pool, config_path, &updated).await)
            } else {
                None
            };
            let applied = outcome.map_or("unchanged", SyncOutcome::applied_label);
            if as_json {
                println!(
                    "{}",
                    json!({ "ok": true, "token": token, "rotated": rotate, "applied": applied })
                );
            } else {
                // stdout stays the bare token (scripts pipe it); the outcome goes to stderr.
                println!("{token}");
                if let Some(o) = outcome {
                    eprint_redacted(&format!("[{}] 새 원격 토큰 반영: {}", pool.display_title(), sync_outcome_ko(o)));
                }
            }
            Ok(0)
        }
        "use" => {
            if has_flag_before_double_dash(args, "--off") {
                let mut before = None;
                atomic_config_update(config_path, pool, |cfg| {
                    before = cfg.client.take();
                    Ok(())
                })?;
                let changed = client_mode_changed(before.as_ref(), None);
                let switch = apply_mode_switch(pool, config_path, changed).await;
                if as_json {
                    let mut out = json!({ "ok": switch.exit_code() == 0, "client": Value::Null });
                    merge_json(&mut out, switch.json_fields());
                    println!("{out}");
                } else {
                    if changed {
                        println!("[{}] 원격 클라이언트 모드를 해제했습니다.", pool.display_title());
                    } else {
                        println!("[{}] 이미 로컬 모드입니다 (바뀐 설정 없음).", pool.display_title());
                    }
                    print_mode_switch(pool, &switch);
                }
                return Ok(switch.exit_code());
            }
            if pool == PoolKind::Cursor {
                return Err(anyhow!("Cursor(teambuild) 풀은 원격 클라이언트 모드를 지원하지 않습니다."));
            }
            let raw_url = pos
                .get(1)
                .ok_or_else(|| anyhow!("사용법: {} remote use <URL> [--token-file <경로>]", pool.cli_name()))?;
            let origin = normalize_client_url(raw_url, pool)?;
            let token = if let Some(tf) = flag_value_before_sep(args, "--token-file") {
                std::fs::read_to_string(teamproxy_platform::expand_tilde(&tf))?
                    .trim()
                    .to_string()
            } else {
                read_secret_from_stdin("원격 토큰 (화면에 보이지 않음): ")?.trim().to_string()
            };
            if !valid_remote_token(&token) {
                return Err(anyhow!("유효한 원격 토큰이 아닙니다 (출력 가능한 ASCII 문자열 필요)."));
            }
            let client_cfg = RemoteClientConfig {
                url: origin.clone(),
                token,
                extra: Default::default(),
            };
            let check = remote_call(&client_cfg, Method::GET, "/teamproxy/status", None).await?;
            if check.get("pool").and_then(|v| v.as_str()) != Some(pool.pool_key()) {
                return Err(anyhow!(
                    "원격 풀 종류({:?})가 현재 풀({})과 다릅니다.",
                    check.get("pool").and_then(|v| v.as_str()),
                    pool.pool_key()
                ));
            }
            let mut before = None;
            atomic_config_update(config_path, pool, |cfg| {
                if !cfg.accounts.is_empty() {
                    return Err(anyhow!("로컬 계정이 있는 설정에서는 원격 클라이언트 모드를 켤 수 없습니다."));
                }
                cfg.provider = Some(pool.as_provider_str().to_string());
                before = cfg.client.replace(client_cfg.clone());
                Ok(())
            })?;
            let changed = client_mode_changed(before.as_ref(), Some(&client_cfg));
            let switch = apply_mode_switch(pool, config_path, changed).await;
            if as_json {
                let mut out = json!({ "ok": switch.exit_code() == 0, "url": origin });
                merge_json(&mut out, switch.json_fields());
                println!("{out}");
            } else {
                println!("[{}] 원격 풀 연결 설정 완료: {origin}", pool.display_title());
                print_mode_switch(pool, &switch);
            }
            Ok(switch.exit_code())
        }
        "status" => {
            let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
            let rem = cfg.remote.unwrap_or_default();
            let port = rem.port.unwrap_or_else(|| pool.default_remote_port());
            if as_json {
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "pool": pool.pool_key(),
                        "enabled": rem.enabled,
                        "port": port,
                        "hasToken": rem.token.as_deref().is_some_and(|t| !t.is_empty()),
                        "allowLogins": rem.allow_logins,
                        "clientUrl": cfg.client.as_ref().map(|c| &c.url),
                    })
                );
            } else {
                println!(
                    "[{}] 원격 접속: {} (HTTPS 포트 {port}, 허용 로그인: {:?})",
                    pool.display_title(),
                    if rem.enabled { "켜짐" } else { "꺼짐" },
                    rem.allow_logins
                );
                if let Some(ref c) = cfg.client {
                    println!("  클라이언트 모드 대상: {}", c.url);
                }
            }
            Ok(0)
        }
        other => Err(anyhow!("알 수 없는 remote 하위 명령: {other}")),
    }
}

// ── Statusline & Codex MCP server ────────────────────────────────────────

fn parse_statusline_options(default_pool: PoolKind, args: &[String]) -> (PoolKind, PathBuf, usize) {
    let pool = flag_value_before_sep(args, "--pool")
        .and_then(|s| PoolKind::from_str_loose(&s))
        .unwrap_or(default_pool);
    let config_path = flag_value_before_sep(args, "--config")
        .map(|p| teamproxy_platform::expand_tilde(&p))
        .unwrap_or_else(|| get_config_path(Some(pool)));
    let width = flag_value_before_sep(args, "--width")
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&w| w > 0)
        .unwrap_or(100);
    (pool, config_path, width)
}

async fn cmd_statusline(default_pool: PoolKind, args: &[String]) -> i32 {
    let (pool, config_path, width) = parse_statusline_options(default_pool, args);

    // The Codex MCP server is a JSON-RPC peer, not a printed status line: the HUD guards below
    // (which only stop a nested terminal status line from printing twice) must never make it
    // exit silently, or Codex sees its MCP server die on startup.
    if has_flag_before_double_dash(args, "--mcp") {
        run_mcp_statusline_server(&config_path, width).await;
        return 0;
    }
    if std::env::var("TEAMCLAUDE_HUD").is_ok_and(|v| !v.is_empty())
        || std::env::var("TEAMCLAUDE_STATUSLINE_WRAPPED").is_ok_and(|v| !v.is_empty())
    {
        return 0;
    }
    let color = !has_flag_before_double_dash(args, "--no-color") && std::env::var("NO_COLOR").is_err();

    let max_lines = match pool {
        PoolKind::Codex => 3,
        PoolKind::Grok => 5,
        _ => 20,
    };
    if let Some(status) = fetch_local_pool_status(&config_path).await {
        let lines = fit_pool(&status, pool, max_lines, width, color, None, now_ms());
        if !lines.is_empty() {
            println!("{}", lines.join("\n"));
        }
    }
    0
}

// ── Install / Uninstall / GUI ────────────────────────────────────────────

fn has_pools_flag(args: &[String]) -> bool {
    before_double_dash(args).iter().any(|a| a == "--pools" || a.starts_with("--pools="))
}

/// The pools `uninstall` acts on: `--pools` when given, else the pool of the alias or prefix it was
/// called through (`teamclaude uninstall`), else every pool — but `--purge` deletes accounts, so
/// there every pool must be asked for by name (`--pools all`).
pub fn uninstall_pools(inv: &ResolvedInvocation, args: &[String]) -> Result<Vec<PoolKind>> {
    if !has_pools_flag(args) {
        if inv.invoked_as_pool_alias {
            return Ok(vec![inv.pool]);
        }
        if has_flag_before_double_dash(args, "--purge") {
            return Err(anyhow!(
                "--purge는 계정이 든 설정 파일을 지우므로 풀을 적어야 합니다: --pools claude,codex 또는 전부 지우려면 --pools all"
            ));
        }
    }
    parse_pools_flag(args)
}

/// Pools named by `--pools a,b,…` or `--pools all` (all pools also when the flag is absent). Any
/// name that is not a pool — a typo, an empty list, a missing value — is an error, never "all
/// pools": `uninstall --purge` acts on exactly the pools named.
pub fn parse_pools_flag(args: &[String]) -> Result<Vec<PoolKind>> {
    if !has_pools_flag(args) {
        return Ok(PoolKind::ALL.to_vec());
    }
    let raw = flag_value_before_sep(args, "--pools")
        .ok_or_else(|| anyhow!("--pools 값이 없습니다 (예: --pools claude,codex)."))?;
    if raw.trim().eq_ignore_ascii_case("all") {
        return Ok(PoolKind::ALL.to_vec());
    }
    let mut pools = Vec::new();
    let mut unknown = Vec::new();
    for name in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match PoolKind::from_str_loose(name) {
            Some(p) if !pools.contains(&p) => pools.push(p),
            Some(_) => {}
            None => unknown.push(name.to_string()),
        }
    }
    if !unknown.is_empty() {
        return Err(anyhow!(
            "알 수 없는 풀 이름: {} (가능: claude, codex, agy, grok, cursor, gateway, 또는 all 하나)",
            unknown.join(", ")
        ));
    }
    if pools.is_empty() {
        return Err(anyhow!("--pools에 풀 이름이 없습니다 (예: --pools claude,codex)."));
    }
    Ok(pools)
}

/// Report a usage error in the requested output mode.
fn usage_failure(as_json: bool, code: &str, msg: &str) -> i32 {
    if as_json {
        return emit_json_err(code, msg);
    }
    eprint_redacted(msg);
    1
}


/// The shared BYOK file `cfg`'s pool server opens ([`TeamProxyConfig::effective_shared_byok_path`]),
/// refused for a relative `sharedByokConfig` so the CLI never creates or writes a key file
/// in the shell's current dir.
pub fn cli_shared_byok_path(cfg: &TeamProxyConfig) -> Result<PathBuf> {
    match relative_shared_byok_config(cfg) {
        Some(raw) => Err(anyhow!(
            "풀 설정의 sharedByokConfig(\"{raw}\")가 상대 경로라 서버(작업 폴더 기준)와 이 셸(현재 폴더 기준)이 서로 다른 파일을 엽니다. 공용 BYOK 파일을 만들거나 바꾸지 않았습니다 — 절대 경로(또는 ~/…)로 고치세요."
        )),
        None => Ok(cfg.effective_shared_byok_path()),
    }
}

/// `--config-dir <dir>` (before `--`), else the default config directory.
pub fn config_dir_arg(args: &[String]) -> PathBuf {
    flag_value_before_sep(args, "--config-dir")
        .map(|p| teamproxy_platform::expand_tilde(&p))
        .unwrap_or_else(default_config_dir)
}

/// `--bin-dir <dir>` (before `--`), else the default bin directory.
fn bin_dir_arg(args: &[String]) -> PathBuf {
    flag_value_before_sep(args, "--bin-dir")
        .map(|p| teamproxy_platform::expand_tilde(&p))
        .unwrap_or_else(default_bin_dir)
}

/// Create the `teamproxy` link per the platform [`plan_self_link`] rule (shared with the GUI
/// installer); returns the `selfLink` JSON. `path` is the real binary's path when one is kept.
fn install_self_link(exe: &Path, bin_dir: &Path) -> Result<Value> {
    let (status, path) = match plan_self_link(exe, bin_dir) {
        SelfLinkPlan::AlreadyTarget => ("already_target", self_link_path(bin_dir)),
        SelfLinkPlan::KeepExistingBinary => {
            let _ = teamproxy_platform::remove_stale_self_shim(bin_dir);
            ("kept_existing_binary", self_binary_path(bin_dir))
        }
        SelfLinkPlan::Create => {
            ("linked", create_multicall_link(exe, bin_dir, SELF_LINK_NAME)?)
        }
    };
    Ok(json!({ "name": SELF_LINK_NAME, "path": path.to_string_lossy(), "status": status }))
}

fn pool_link_path(bin_dir: &Path, alias: &str) -> PathBuf {
    if teamproxy_platform::platform_name() == "windows" {
        bin_dir.join(format!("{alias}.cmd"))
    } else {
        bin_dir.join(alias)
    }
}

fn has_any_remaining_pool_link(bin_dir: &Path) -> bool {
    PoolKind::ALL
        .iter()
        .map(|p| p.cli_name())
        .chain(std::iter::once("teamcursor"))
        .any(|alias| pool_link_path(bin_dir, alias).symlink_metadata().is_ok())
}

fn remove_pool_links_with<F>(pool: PoolKind, bin_dir: &Path, mut remove_fn: F) -> Vec<String>
where
    F: FnMut(&Path, &str) -> Result<bool>,
{
    let mut failures = Vec::new();
    let alias = pool.cli_name();
    if let Err(e) = remove_fn(bin_dir, alias) {
        failures.push(format!("{alias}: {e}"));
    }
    if pool == PoolKind::Cursor {
        if let Err(e) = remove_fn(bin_dir, "teamcursor") {
            failures.push(format!("teamcursor: {e}"));
        }
    }
    failures
}

fn shared_byok_is_complete(cfg: &teamproxy_core::byok::SharedByokConfig) -> bool {
    cfg.has_valid_key()
        && teamproxy_core::byok::normalize_prefix(Some(&cfg.prefix)).is_some()
        && cfg.max_concurrent >= 1
}

/// The `install` text line for a `selfLink` JSON: a kept real binary is said out loud, so a
/// user does not wonder why `teamproxy` on PATH is not the copy they just installed.
pub fn self_link_text(self_link: &Value) -> Option<String> {
    match self_link["status"].as_str()? {
        "kept_existing_binary" => Some(format!(
            "  기존 실물 바이너리 보존: {} 는 다른 teamproxy 실행 파일이라 덮어쓰거나 지우지 않았습니다.",
            self_link["path"].as_str().unwrap_or(SELF_LINK_NAME)
        )),
        _ => None,
    }
}

/// What `uninstall` did with the generic `teamproxy` command in `bin_dir` (`selfLink` JSON).
/// It goes only with the last pool, and only when it is the link/shim an install created — a
/// real binary is never deleted.
fn uninstall_self_link(bin_dir: &Path, all_pools: bool) -> &'static str {
    if !all_pools {
        return "kept_other_pools";
    }
    if self_link_removable(bin_dir) {
        return match remove_multicall_link(bin_dir, SELF_LINK_NAME) {
            Ok(true) => "removed",
            Ok(false) => "absent",
            Err(_) => "error",
        };
    }
    let present = |p: PathBuf| p.symlink_metadata().is_ok();
    if present(self_binary_path(bin_dir)) || present(self_link_path(bin_dir)) {
        "kept_real_binary"
    } else {
        "absent"
    }
}

async fn cmd_install(pools: &[PoolKind], args: &[String]) -> i32 {
    let as_json = has_flag_before_double_dash(args, "--json");
    let register_service = has_flag_before_double_dash(args, "--service");
    let bin_dir = bin_dir_arg(args);
    let cfg_dir = config_dir_arg(args);

    // Acquire the shared CLI/GUI inter-process install lock once at the top-level entrypoint.
    // `auto_install_missing_clis` below invokes `install_external_cli` without re-acquiring it,
    // avoiding self-deadlock while still excluding concurrent CLI/GUI installs.
    let _install_lock = match try_acquire_install_lock_in(&cfg_dir) {
        Ok(lock) => lock,
        Err(e) => {
            let msg = e.to_string();
            if as_json {
                return emit_json_err("install_locked", &msg);
            }
            eprint_redacted(&msg);
            return 1;
        }
    };

    let exe = match canonical_current_exe() {
        Ok(p) => p,
        Err(e) => {
            if as_json {
                return emit_json_err("install_failed", &e.to_string());
            }
            eprint_redacted(&format!("실행 파일 경로를 찾지 못했습니다: {e}"));
            return 1;
        }
    };
    if let Err(e) = teamproxy_platform::check_registrable_exe(&exe) {
        if as_json {
            return emit_json_err("install_failed", &e.to_string());
        }
        eprint_redacted(&e.to_string());
        return 1;
    }

    let mut installed_pools = serde_json::Map::new();
    let mut service_failures: Vec<String> = Vec::new();
    for pool in pools {
        let alias = pool.cli_name();
        if let Err(e) = create_multicall_link(&exe, &bin_dir, alias) {
            if as_json {
                return emit_json_err("install_failed", &e.to_string());
            }
            eprint_redacted(&format!("링크 생성 실패({alias}): {e}"));
            return 1;
        }
        if *pool == PoolKind::Cursor {
            let _ = create_multicall_link(&exe, &bin_dir, "teamcursor");
        }

        let cfg_path = pool_config_path(&cfg_dir, *pool);
        let had_config = cfg_path.exists();
        let mut svc_status = Value::Null;
        if register_service {
            let label = ServiceConfig::default_label(pool.pool_key());
            match install_pool_service(*pool, &exe, &cfg_path).await {
                Ok(report) => {
                    if let (Some(pid), false) = (report.stopped_pid, as_json) {
                        println!("[{}] 실행 중이던 서버(pid {pid})를 멈추고 OS 서비스에 넘겼습니다.", pool.display_title());
                    }
                    svc_status = serde_json::to_value(report.status).unwrap_or(Value::Null);
                    if let Some(pid) = report.stopped_pid {
                        svc_status["stoppedPid"] = json!(pid);
                    }
                }
                Err(LifecycleError::ConfigCreate(e)) => {
                    if as_json {
                        return emit_json_err("config_failed", &e);
                    }
                    eprint_redacted(&e);
                    return 1;
                }
                Err(e) => {
                    service_failures.push(format!("{} 서비스 등록({label}): {e}", pool.cli_name()));
                    svc_status = json!({ "error": e.to_string() });
                }
            }
        }
        // Links alone, or a refused service, leave no config behind.
        let cfg_status = match (had_config, cfg_path.exists()) {
            (true, _) => "existing_kept",
            (false, true) => "created",
            (false, false) => "not_created",
        };

        installed_pools.insert(
            pool.pool_key().to_string(),
            json!({
                "cli": alias,
                "port": pool.default_port(),
                "config": cfg_status,
                "configPath": cfg_path.to_string_lossy(),
                "service": svc_status,
            }),
        );
    }

    // The generic `teamproxy` name, so `teamproxy <pool> …` / `teamproxy doctor` work from PATH.
    let self_link = match install_self_link(&exe, &bin_dir) {
        Ok(v) => v,
        Err(e) => {
            if as_json {
                return emit_json_err("install_failed", &e.to_string());
            }
            eprint_redacted(&format!("링크 생성 실패({SELF_LINK_NAME}): {e}"));
            return 1;
        }
    };

    // The file each installed pool's server opens (the server rule on that pool's own config,
    // or a default config when it has none), so install prepares and reports that one; another
    // pool's `sharedByokConfig` and a copy an older install left next to the configs are never
    // touched. A relative `sharedByokConfig` is refused before anything is created.
    let installed_byok_paths: Result<Vec<PathBuf>> = pools
        .iter()
        .map(|&pool| {
            cli_shared_byok_path(
                &load_config_readonly(&pool_config_path(&cfg_dir, pool))
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| TeamProxyConfig::create_default(pool)),
            )
        })
        .collect();
    let installed_byok_paths = match installed_byok_paths {
        Ok(paths) => paths,
        Err(e) => {
            if as_json {
                return emit_json_err("shared_byok_failed", &e.to_string());
            }
            eprint_redacted(&format!("공용 BYOK 설정 초기화 실패: {e}"));
            return 1;
        }
    };
    let shared_byok_path = installed_byok_paths.first().cloned().unwrap_or_else(|| {
        TeamProxyConfig::create_default(PoolKind::Anthropic).effective_shared_byok_path()
    });
    let shared_byok_split = installed_byok_paths.iter().any(|p| *p != shared_byok_path);
    let shared_byok_existed = shared_byok_path.exists();
    let shared_byok_was_complete = if shared_byok_existed {
        matches!(
            teamproxy_core::byok::load_shared_byok_config(&shared_byok_path),
            Ok(Some(ref existing)) if shared_byok_is_complete(existing)
        )
    } else {
        false
    };
    let shared_byok = match ensure_shared_byok_config(&shared_byok_path) {
        Ok(cfg) => cfg,
        Err(e) => {
            if as_json {
                return emit_json_err("shared_byok_failed", &e.to_string());
            }
            eprint_redacted(&format!(
                "공용 BYOK 설정 초기화 실패({}): {e}",
                shared_byok_path.display()
            ));
            return 1;
        }
    };
    let shared_byok_created = !shared_byok_existed;
    let shared_byok_repaired = shared_byok_existed && !shared_byok_was_complete;
    let clis = if has_flag_before_double_dash(args, "--no-clis") {
        Vec::new()
    } else {
        auto_install_missing_clis(pools, as_json).await
    };
    // A missing CLI is reported with its retry command; links and services are what `ok` covers.
    let ok = service_failures.is_empty();

    if as_json {
        println!(
            "{}",
            json!({
                "done": true,
                "ok": ok,
                "serviceFailures": service_failures,
                "version": TEAMPROXY_VERSION,
                "binDir": bin_dir.to_string_lossy(),
                "selfLink": self_link,
                "pools": installed_pools,
                "clis": clis.iter().map(CliInstallReport::to_json).collect::<Vec<_>>(),
                "sharedByok": {
                    "path": shared_byok_path.to_string_lossy(),
                    "created": shared_byok_created,
                    "repaired": shared_byok_repaired,
                    "enabled": shared_byok.enabled,
                    "hasKey": shared_byok.has_valid_key(),
                },
            })
        );
    } else {
        println!(
            "teamproxy {TEAMPROXY_VERSION} 설치 완료 ({}개 풀, 링크 폴더: {}).",
            pools.len(),
            bin_dir.display()
        );
        println!(
            "  공용 BYOK 설정: {} ({})",
            shared_byok_path.display(),
            if shared_byok_created {
                "신규 생성됨"
            } else if shared_byok_repaired {
                "기존 불완전 설정 수리됨"
            } else {
                "기존 설정 유지"
            }
        );
        if shared_byok_split {
            println!(
                "  주의: 풀마다 공용 BYOK 파일이 다릅니다 — teamproxy doctor --config-dir '{}'로 확인하세요.",
                cfg_dir.display()
            );
        }
        if let Some(line) = self_link_text(&self_link) {
            println!("{line}");
        }
        for f in &service_failures {
            eprint_redacted(&format!("  서비스 등록 실패: {f}"));
        }
        for line in auto_install_summary_lines(&clis) {
            println!("{line}");
        }
    }
    if ok {
        0
    } else {
        1
    }
}

/// `install`'s automatic CLI step: each of Claude Code · Codex · agy (only pools in `pools`) that
/// is missing — no binary and no env override naming one — is installed from its official
/// installer, one after another; a failure does not stop the next. An installed CLI (and its
/// login) is left alone, and no login is started. With `--json` the installer output goes to
/// stderr so stdout stays the one result object.
async fn auto_install_missing_clis(pools: &[PoolKind], as_json: bool) -> Vec<CliInstallReport> {
    let specs: Vec<&'static ExternalCliSpec> = AUTO_INSTALL_POOLS
        .iter()
        .filter(|p| pools.contains(p))
        .filter_map(|p| external_cli_for_pool(*p))
        .filter(|spec| {
            let known = detect_external_cli_fast(spec.pool).is_some_and(|s| s.bin_path.is_some());
            wants_auto_install(spec.pool, known)
        })
        .collect();
    if specs.is_empty() {
        return Vec::new();
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let signal_task = cancel_on_shutdown_signal(cancel.clone(), "CLI 자동 설치를 취소합니다…");
    let mut reports = Vec::new();
    for spec in specs {
        if cancel.load(Ordering::SeqCst) {
            reports.push(CliInstallReport::failed(spec, "사용자가 설치를 취소했습니다."));
            continue;
        }
        let report = if as_json {
            eprint_redacted(&format!(
                "[{}] 공식 설치기에서 자동 설치합니다: {}",
                spec.display_name,
                spec.installer_url()
            ));
            match install_external_cli(spec.pool, cancel.clone(), |line| {
                eprint_redacted(&format!("  {line}"))
            })
            .await
            {
                Ok(outcome) => CliInstallReport::from_outcome(&outcome),
                Err(e) => CliInstallReport::failed(spec, &e.to_string()),
            }
        } else {
            install_one_cli(spec, false, false, cancel.clone()).await
        };
        reports.push(report);
    }
    signal_task.abort();
    reports
}

/// The closing lines of `install`'s automatic CLI step: how to log in with what was installed, and
/// the retry command for each CLI that could not be installed.
pub fn auto_install_summary_lines(reports: &[CliInstallReport]) -> Vec<String> {
    let mut out = Vec::new();
    let logins: Vec<String> = reports
        .iter()
        .filter(|r| r.ok)
        .map(|r| format!("{} login", r.spec.pool.cli_name()))
        .collect();
    if !logins.is_empty() {
        out.push(format!("  CLI 자동 설치 완료 — 바로 로그인할 수 있습니다: {}", logins.join(" · ")));
    }
    for r in reports.iter().filter(|r| !r.ok) {
        out.push(format!(
            "  {} 자동 설치 실패 — 다시 시도: {}",
            r.spec.display_name,
            r.spec.install_cli_command()
        ));
    }
    out
}

/// Per-pool service removals that failed (`uninstall` then reports `ok:false`, exit 1).
pub fn uninstall_service_failures(services: &serde_json::Map<String, Value>) -> Vec<String> {
    services
        .iter()
        .filter(|(_, r)| r["action"] == "error")
        .map(|(pool, r)| format!("{pool}: {}", r["error"].as_str().unwrap_or("")))
        .collect()
}

async fn cmd_uninstall(pools: &[PoolKind], args: &[String]) -> i32 {
    let as_json = has_flag_before_double_dash(args, "--json");
    let purge = has_flag_before_double_dash(args, "--purge");
    let bin_dir = bin_dir_arg(args);
    let cfg_dir = config_dir_arg(args);

    let ops = system_ops();
    let mut removed = Vec::new();
    let mut services = serde_json::Map::new();
    let mut link_failures: Vec<String> = Vec::new();
    let mut purge_failures: Vec<String> = Vec::new();
    let mut purge_kept: Vec<String> = Vec::new();
    for pool in pools {
        let cfg_path = pool_config_path(&cfg_dir, *pool);
        // The service first: it would start the server again while its files are deleted.
        let service_result = remove_owned_service(ops.as_ref(), *pool, &cfg_path);
        let service_failed = service_result["action"] == "error";
        services.insert(pool.pool_key().to_string(), service_result);
        link_failures.extend(remove_pool_links_with(*pool, &bin_dir, remove_multicall_link));
        if purge {
            let purged = if service_failed {
                Err("OS 서비스를 제거하지 못해 서버가 다시 뜰 수 있습니다.".to_string())
            } else {
                purge_pool_with(&ops, *pool, &cfg_path).await.map_err(|e| e.to_string())
            };
            match purged {
                Ok(report) => purge_kept.extend(report.kept_note(&cfg_path)),
                Err(e) => purge_failures.push(format!("{} ({}): {e}", pool.pool_key(), cfg_path.display())),
            }
        }
        removed.push(pool.pool_key());
    }

    // Remove the generic `teamproxy` link when all pools were requested OR when cumulative
    // partial uninstalls left zero pool links behind in `bin_dir`.
    let should_remove_self =
        pools.len() >= PoolKind::ALL.len() || !has_any_remaining_pool_link(&bin_dir);
    let self_link = uninstall_self_link(&bin_dir, should_remove_self);
    if self_link == "error" {
        link_failures.push(format!("{SELF_LINK_NAME}: 링크 제거 실패"));
    }

    let failures = uninstall_service_failures(&services);
    let ok = failures.is_empty() && link_failures.is_empty() && purge_failures.is_empty();
    let purged = purge && purge_failures.is_empty() && purge_kept.is_empty();
    if as_json {
        println!(
            "{}",
            json!({
                "done": true,
                "ok": ok,
                "removed": removed,
                "purged": purged,
                "selfLink": self_link,
                "services": services,
                "serviceFailures": failures,
                "linkFailures": link_failures,
                "purgeFailures": purge_failures,
                "purgeKept": purge_kept,
            })
        );
    } else {
        println!(
            "teamproxy 제거 {} (풀: {:?}, 설정 삭제: {purged}).",
            if ok { "완료" } else { "일부 실패" },
            removed
        );
        for (pool, r) in &services {
            if r["action"] == "skipped_not_owned" {
                println!("  {pool}: OS 서비스가 이 설정을 실행하는 것으로 확인되지 않아 건드리지 않았습니다.");
            }
        }
        for kept in &purge_kept {
            println!("  {kept}.");
        }
        for f in &purge_failures {
            eprint_redacted(&format!("  설정을 지우지 않음: {f}"));
        }
        if self_link == "kept_real_binary" {
            println!(
                "  {} 는 실물 실행 파일이라 지우지 않았습니다.",
                self_binary_path(&bin_dir).display()
            );
        }
        for f in &failures {
            eprint_redacted(&format!("  서비스 제거 실패: {f}"));
        }
        for f in &link_failures {
            eprint_redacted(&format!("  링크 제거 실패: {f}"));
        }
    }
    if ok {
        0
    } else {
        1
    }
}

/// Locate the `teamproxy-gui` binary beside the CLI executable, in `~/.local/bin`, or on `PATH`.
pub fn resolve_gui_binary(cli_exe: Option<&Path>) -> Option<PathBuf> {
    let bin_name = gui_bin_name();
    if let Some(exe) = cli_exe {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(bin_name);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    let user_bin = default_bin_dir().join(bin_name);
    if user_bin.is_file() {
        return Some(user_bin);
    }
    teamproxy_platform::resolve_binary_in_path("teamproxy-gui")
}

fn cmd_gui(args: &[String]) -> i32 {
    let exe = std::env::current_exe().ok();
    let candidate = resolve_gui_binary(exe.as_deref()).unwrap_or_else(|| PathBuf::from(gui_bin_name()));

    match Command::new(&candidate).args(args).spawn() {
        Ok(_) => {
            println!("teamproxy-gui를 실행했습니다 ({}).", candidate.display());
            0
        }
        Err(e) => {
            eprint_redacted(&format!("teamproxy-gui 실행 실패({}): {e}", candidate.display()));
            1
        }
    }
}

fn gui_bin_name() -> &'static str {
    if teamproxy_platform::platform_name() == "windows" {
        "teamproxy-gui.exe"
    } else {
        "teamproxy-gui"
    }
}

// ── External AI CLIs: `cli status` / `cli install` ───────────────────────

/// What a `cli` subcommand acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliTarget {
    /// The five external CLIs.
    All,
    /// One pool (`Gateway` has no CLI: the command says so and succeeds).
    Pool(PoolKind),
}

/// "<풀>은 별도 외부 CLI가 필요 없는 풀입니다." (`Gateway`).
pub fn cli_not_required_message(pool: PoolKind) -> String {
    format!("{}는 별도 외부 CLI가 필요 없는 풀입니다.", pool.display_title())
}

const CLI_USAGE: &str = "사용법: teamproxy cli status [--json] | teamproxy cli install <claude|codex|agy|grok|cursor|all> [--force] [--json]";

/// The target of a `cli` subcommand: the name argument (`all`, a pool name or alias, or a CLI
/// id such as `cursor-agent`), else the pool of the alias / prefix it was invoked through
/// (`teamclaude cli …`, `teamproxy grok cli …`), else `None` (the caller's default).
pub fn parse_cli_target(name: Option<&str>, inv: &ResolvedInvocation) -> Result<Option<CliTarget>> {
    match name {
        Some(raw) if raw.trim().eq_ignore_ascii_case("all") => Ok(Some(CliTarget::All)),
        Some(raw) => PoolKind::from_str_loose(raw)
            .or_else(|| {
                ALL_EXTERNAL_CLIS
                    .iter()
                    .find(|s| s.id.eq_ignore_ascii_case(raw.trim()))
                    .map(|s| s.pool)
            })
            .map(|p| Some(CliTarget::Pool(p)))
            .ok_or_else(|| {
                anyhow!("알 수 없는 풀 이름: {raw} (가능: claude, codex, agy, grok, cursor, all)")
            }),
        None if inv.invoked_as_pool_alias => Ok(Some(CliTarget::Pool(inv.pool))),
        None => Ok(None),
    }
}

fn cli_usage_failure(as_json: bool, msg: &str) -> i32 {
    if as_json {
        print_install_event(
            "error",
            json!({
                "done": true,
                "ok": false,
                "error": "usage",
                "message": redact_log_line(msg),
            }),
        );
        return 1;
    }
    eprint_redacted(msg);
    1
}

/// `cli status` / `cli install`.
async fn cmd_cli(inv: &ResolvedInvocation, args: &[String]) -> i32 {
    let as_json = has_flag_before_double_dash(args, "--json");
    let pos = positional_args(args, &[]);
    if pos.len() > 2 {
        return cli_usage_failure(as_json, CLI_USAGE);
    }
    let target = match parse_cli_target(pos.get(1).map(String::as_str), inv) {
        Ok(t) => t,
        Err(e) => return cli_usage_failure(as_json, &e.to_string()),
    };
    match pos.first().map(String::as_str) {
        Some("status") => cmd_cli_status(target.unwrap_or(CliTarget::All), as_json).await,
        Some("install") => match target {
            Some(t) => cmd_cli_install(t, has_flag_before_double_dash(args, "--force"), as_json).await,
            None => cli_usage_failure(as_json, &format!("설치할 풀을 지정하세요.\n{CLI_USAGE}")),
        },
        _ => cli_usage_failure(as_json, CLI_USAGE),
    }
}

/// `cli status --json`: `{"ok":true,"clis":[<ExternalCliStatus>…]}` (one row per CLI, camelCase:
/// `pool`, `id`, `displayName`, `installed`, `binPath`, `source`, `version`, `installerUrl`,
/// `manualFallbackHint`, `manualInstallCommand`, `requiredForLogin`, `pathInEnv`).
pub fn cli_status_json(rows: &[ExternalCliStatus]) -> Value {
    json!({ "ok": true, "clis": rows })
}

/// `cli status` text: one line per CLI, with the install command for a missing one.
pub fn cli_status_lines(rows: &[ExternalCliStatus]) -> Vec<String> {
    let mut out = vec!["외부 AI CLI 상태:".to_string()];
    for row in rows {
        let need = if row.required_for_login { "로그인에 필수" } else { "로그인 전 설치 권장" };
        if row.installed {
            let path = row.bin_path.as_deref().map(|p| p.display().to_string()).unwrap_or_default();
            let mut line = format!(
                "  [설치됨] {} ({}) {} — {path}",
                row.display_name,
                row.id,
                row.version.as_deref().unwrap_or("버전 확인 불가")
            );
            if !row.path_in_env {
                line.push_str(" (새 터미널의 PATH에는 없음)");
            }
            out.push(line);
        } else if let Some(unified) = row.unified_only() {
            out.push(format!("  [통합판만 있음] {} ({}) — {unified}", row.display_name, row.id));
        } else {
            let install = ALL_EXTERNAL_CLIS
                .iter()
                .find(|s| s.id == row.id)
                .map(ExternalCliSpec::install_cli_command)
                .unwrap_or_else(|| format!("teamproxy cli install {}", row.pool));
            out.push(format!("  [미설치] {} ({}) — {need} · 설치: {install}", row.display_name, row.id));
            out.push(format!("           공식 설치기: {}", row.installer_url));
        }
    }
    out
}

async fn cmd_cli_status(target: CliTarget, as_json: bool) -> i32 {
    if target == CliTarget::Pool(PoolKind::Gateway) {
        let msg = cli_not_required_message(PoolKind::Gateway);
        if as_json {
            println!("{}", json!({ "ok": true, "clis": [], "notRequired": true, "message": msg }));
        } else {
            println!("{msg}");
        }
        return 0;
    }
    // `--version` probes spawn processes (≤ 2 s each): off the async workers.
    let rows = tokio::task::spawn_blocking(move || match target {
        CliTarget::All => detect_all_external_clis(true),
        CliTarget::Pool(p) => detect_external_cli(p, true).into_iter().collect(),
    })
    .await
    .unwrap_or_default();
    if as_json {
        println!("{}", cli_status_json(&rows));
    } else {
        for line in cli_status_lines(&rows) {
            println!("{line}");
        }
    }
    0
}

/// The outcome of one CLI in `cli install`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliInstallReport {
    pub spec: &'static ExternalCliSpec,
    /// The CLI is usable now (installed by this run, or already there).
    pub ok: bool,
    pub installed: bool,
    /// Skipped: it was already installed and `--force` was not given.
    pub already_installed: bool,
    pub path: Option<PathBuf>,
    pub version: Option<String>,
    /// Redacted Korean failure summary.
    pub error: Option<String>,
    pub path_hint: Option<String>,
}

impl CliInstallReport {
    fn from_status(spec: &'static ExternalCliSpec, status: &ExternalCliStatus, already_installed: bool) -> Self {
        Self {
            spec,
            ok: status.installed,
            installed: status.installed,
            already_installed,
            path: status.bin_path.clone(),
            version: status.version.clone(),
            error: None,
            path_hint: None,
        }
    }

    fn from_outcome(outcome: &CliInstallOutcome) -> Self {
        Self {
            path_hint: outcome.path_hint.clone(),
            error: outcome.error.clone().or_else(|| {
                (!outcome.ok).then(|| "설치 후에도 CLI를 찾지 못했습니다.".to_string())
            }),
            ok: outcome.ok,
            ..Self::from_status(outcome.spec, &outcome.status, false)
        }
    }

    fn failed(spec: &'static ExternalCliSpec, error: &str) -> Self {
        Self {
            spec,
            ok: false,
            installed: false,
            already_installed: false,
            path: None,
            version: None,
            error: Some(redact_log_line(error)),
            path_hint: None,
        }
    }

    /// The fields of a `done` (single CLI) / `result` (`all`) event.
    pub fn to_json(&self) -> Value {
        json!({
            "pool": self.spec.pool.pool_key(),
            "id": self.spec.id,
            "ok": self.ok,
            "installed": self.installed,
            "alreadyInstalled": self.already_installed,
            "path": self.path.as_deref().map(|p| p.display().to_string()),
            "version": self.version,
            "error": self.error.as_deref().map(redact_log_line),
            "pathHint": self.path_hint,
        })
    }
}

/// One `--json` event line of `cli install` (`start` / `log` / `result` / `done`).
fn print_install_event(event: &str, fields: Value) {
    let mut out = json!({ "event": event });
    merge_json(&mut out, fields);
    println!("{out}");
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShutdownSignalAction {
    Ignore,
    Cancelled,
    CleanupNotice,
}

fn next_shutdown_signal_action(
    sig: teamproxy_platform::ProcessSignal,
    cancel: &AtomicBool,
) -> ShutdownSignalAction {
    match sig {
        teamproxy_platform::ProcessSignal::Reload => ShutdownSignalAction::Ignore,
        teamproxy_platform::ProcessSignal::Shutdown => {
            if !cancel.swap(true, Ordering::SeqCst) {
                ShutdownSignalAction::Cancelled
            } else {
                ShutdownSignalAction::CleanupNotice
            }
        }
    }
}

/// Set `cancel` on Ctrl-C (SIGINT/SIGTERM) while a long job runs (`notice` is printed once);
/// SIGHUP (`Reload`) is ignored, and repeated Ctrl-C/SIGTERM only prints a cleanup notice without
/// calling `process::exit` so `Drop` guards (child process-group termination, temp directory
/// cleanup, install lock release) always complete cleanly (audit #12 / #46).
fn cancel_on_shutdown_signal(cancel: Arc<AtomicBool>, notice: &'static str) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut watcher = teamproxy_platform::SignalWatcher::new();
        loop {
            match next_shutdown_signal_action(watcher.next().await, &cancel) {
                ShutdownSignalAction::Ignore => {}
                ShutdownSignalAction::Cancelled => eprint_redacted(notice),
                ShutdownSignalAction::CleanupNotice => {
                    eprint_redacted("정리 중입니다. 잠시만 기다려 주세요...");
                }
            }
        }
    })
}

/// Install (or skip) one CLI, streaming its progress in the requested output mode.
async fn install_one_cli(
    spec: &'static ExternalCliSpec,
    force: bool,
    as_json: bool,
    cancel: Arc<AtomicBool>,
) -> CliInstallReport {
    let pool = spec.pool;
    if !force && detect_external_cli_fast(pool).is_some_and(|s| s.installed) {
        let status = tokio::task::spawn_blocking(move || detect_external_cli(pool, true))
            .await
            .ok()
            .flatten();
        if let Some(status) = status.filter(|s| s.installed) {
            let report = CliInstallReport::from_status(spec, &status, true);
            if !as_json {
                println!(
                    "[{}] 이미 설치됨 ({}, {}) — 다시 설치하려면 --force",
                    spec.display_name,
                    report.path.as_deref().map(|p| p.display().to_string()).unwrap_or_default(),
                    report.version.as_deref().unwrap_or("버전 확인 불가")
                );
            }
            return report;
        }
    }

    let url = spec.installer_url();
    if as_json {
        print_install_event("start", json!({ "pool": pool.pool_key(), "id": spec.id, "url": url }));
    } else {
        println!("[{}] 공식 설치기에서 설치합니다: {url}", spec.display_name);
    }
    let pool_key = pool.pool_key();
    let on_line = move |line: &str| {
        if as_json {
            print_install_event("log", json!({ "pool": pool_key, "line": line }));
        } else {
            println!("  {line}");
        }
    };
    let report = match install_external_cli(pool, cancel, on_line).await {
        Ok(outcome) => CliInstallReport::from_outcome(&outcome),
        Err(e) => CliInstallReport::failed(spec, &e.to_string()),
    };
    if !as_json {
        if report.ok {
            println!(
                "[{}] 설치 완료: {} ({})",
                spec.display_name,
                report.path.as_deref().map(|p| p.display().to_string()).unwrap_or_default(),
                report.version.as_deref().unwrap_or("버전 확인 불가")
            );
            if let Some(ref hint) = report.path_hint {
                println!("  {hint}");
            }
        } else {
            eprint_redacted(&format!(
                "[{}] 설치 실패: {}",
                spec.display_name,
                report.error.as_deref().unwrap_or("알 수 없는 오류")
            ));
            eprint_redacted(&format!(
                "  수동 설치: {} (또는 {})",
                spec.manual_install_command(),
                spec.manual_fallback_hint()
            ));
        }
    }
    report
}

fn cli_install_gateway_done_fields(pool: PoolKind, msg: &str) -> Value {
    json!({
        "pool": pool.pool_key(),
        "id": Value::Null,
        "ok": true,
        "installed": false,
        "alreadyInstalled": false,
        "path": Value::Null,
        "version": Value::Null,
        "error": Value::Null,
        "pathHint": Value::Null,
        "notRequired": true,
        "message": msg,
        "results": [],
        "done": true,
    })
}

fn cli_install_done_fields(reports: &[CliInstallReport]) -> Value {
    let ok = reports.iter().all(|r| r.ok);
    let results: Vec<Value> = reports.iter().map(CliInstallReport::to_json).collect();
    let mut done = match reports {
        [one] => {
            let mut obj = one.to_json();
            merge_json(&mut obj, json!({ "results": results }));
            obj
        }
        many => json!({
            "ok": ok,
            "installed": many.iter().all(|r| r.installed),
            "alreadyInstalled": many.iter().all(|r| r.already_installed),
            "results": results,
        }),
    };
    merge_json(&mut done, json!({ "done": true }));
    done
}

/// `cli install <pool|all> [--force] [--json]`. `--json` streams one JSON object per line:
/// `{"event":"start","pool","id","url"}` → `{"event":"log","pool","line"}`… → for one CLI
/// `{"event":"done",<CliInstallReport::to_json>,"results":[…],"done":true}`; for `all`, one
/// `{"event":"result",…}` per CLI then `{"event":"done","ok","installed","alreadyInstalled","results":[…],"done":true}`.
async fn cmd_cli_install(target: CliTarget, force: bool, as_json: bool) -> i32 {
    cmd_cli_install_in(target, force, as_json, &default_config_dir()).await
}

async fn cmd_cli_install_in(target: CliTarget, force: bool, as_json: bool, cfg_dir: &Path) -> i32 {
    let specs: Vec<&'static ExternalCliSpec> = match target {
        CliTarget::All => ALL_EXTERNAL_CLIS.iter().collect(),
        CliTarget::Pool(pool) => match external_cli_for_pool(pool) {
            Some(spec) => vec![spec],
            None => {
                let msg = cli_not_required_message(pool);
                if as_json {
                    print_install_event("done", cli_install_gateway_done_fields(pool, &msg));
                } else {
                    println!("{msg}");
                }
                return 0;
            }
        },
    };

    // Acquire the shared CLI/GUI inter-process install lock once before looping over `specs`.
    let _install_lock = match try_acquire_install_lock_in(cfg_dir) {
        Ok(lock) => lock,
        Err(e) => {
            let msg = e.to_string();
            if as_json {
                let reports: Vec<CliInstallReport> =
                    specs.iter().map(|spec| CliInstallReport::failed(spec, &msg)).collect();
                let mut done = cli_install_done_fields(&reports);
                if specs.len() > 1 {
                    merge_json(&mut done, json!({ "error": redact_log_line(&msg) }));
                }
                print_install_event("done", done);
            } else {
                eprint_redacted(&msg);
            }
            return 1;
        }
    };

    let cancel = Arc::new(AtomicBool::new(false));
    let signal_task = cancel_on_shutdown_signal(cancel.clone(), "설치를 취소합니다…");
    let mut reports = Vec::new();
    for spec in &specs {
        if cancel.load(Ordering::SeqCst) {
            reports.push(CliInstallReport::failed(spec, "사용자가 설치를 취소했습니다."));
            continue;
        }
        let report = install_one_cli(spec, force, as_json, cancel.clone()).await;
        if as_json && specs.len() > 1 {
            print_install_event("result", report.to_json());
        }
        reports.push(report);
    }
    signal_task.abort();

    let ok = reports.iter().all(|r| r.ok);
    if as_json {
        print_install_event("done", cli_install_done_fields(&reports));
    } else if specs.len() > 1 {
        let failed: Vec<&str> = reports.iter().filter(|r| !r.ok).map(|r| r.spec.id).collect();
        if failed.is_empty() {
            println!("외부 AI CLI {}개 모두 사용할 수 있습니다.", reports.len());
        } else {
            eprint_redacted(&format!("설치하지 못한 CLI: {}", failed.join(", ")));
        }
    }
    i32::from(!ok)
}

// ── `self-update` ────────────────────────────────────────────────────────
//
// TeamProxy's own update. Every step (release lookup, Ed25519 + SHA-256 verification, staging,
// atomic swap) is `teamproxy_core::updater`'s; this layer only renders it. Running local pool
// servers pick up the swapped binary on their own once idle via `BinaryUpgradeWatcher`.

/// The least time between two download events when the archive size is unknown.
const DOWNLOAD_EVENT_INTERVAL: Duration = Duration::from_millis(250);

/// `2.0.20` / `v2.0.20` → `v2.0.20` (human output).
fn version_label(version: &str) -> String {
    let v = version.trim();
    if v.is_empty() {
        "알 수 없음".to_string()
    } else if v.starts_with('v') {
        v.to_string()
    } else {
        format!("v{v}")
    }
}

/// The camelCase wire name of an updater enum (`UpdateFailureKind`, `UnsupportedInstallReason`).
fn wire_name<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn unsupported_reason_of(target: &SelfUpdateTarget) -> Option<UnsupportedInstallReason> {
    match target {
        SelfUpdateTarget::Unsupported(reason) => Some(*reason),
        _ => None,
    }
}

/// `self-update --check --json`: `{"ok","current","latest","updateAvailable","asset","supported",
/// "reason","reasonCode"}` (`reasonCode`: the [`UnsupportedInstallReason`] of this install, if any).
pub fn self_update_check_json(info: &UpdateInfo, unsupported: Option<UnsupportedInstallReason>) -> Value {
    json!({
        "ok": true,
        "current": info.current,
        "latest": info.latest,
        "updateAvailable": info.update_available,
        "asset": info.asset,
        "supported": info.supported,
        "reason": info.reason,
        "reasonCode": unsupported.as_ref().map(wire_name),
    })
}

/// `self-update --check` for humans: one or two Korean lines.
pub fn self_update_check_lines(info: &UpdateInfo) -> Vec<String> {
    let (current, latest) = (version_label(&info.current), version_label(&info.latest));
    let mut out = Vec::new();
    if info.update_available {
        out.push(format!("새 버전 {latest}이(가) 있습니다 (현재 {current})."));
        if info.supported {
            out.push("설치하려면: teamproxy self-update".to_string());
        }
    } else {
        out.push(format!("최신 버전입니다 (현재 {current}, 최신 {latest})."));
    }
    if !info.supported {
        out.push(format!(
            "이 설치 위치에서는 자동 업데이트를 할 수 없습니다: {}",
            info.reason.as_deref().unwrap_or("이유를 확인하지 못했습니다.")
        ));
    }
    out
}

/// One NDJSON line of `self-update --json` for a pipeline event.
pub fn self_update_event_json(event: &UpdateEvent) -> Value {
    match event {
        UpdateEvent::Check { current, latest, update_available, asset } => json!({
            "event": "check",
            "current": current,
            "latest": latest,
            "updateAvailable": update_available,
            "asset": asset,
        }),
        UpdateEvent::Download { received, total } => {
            json!({ "event": "download", "received": received, "total": total })
        }
        UpdateEvent::Verify { asset } => json!({ "event": "verify", "asset": asset }),
        UpdateEvent::Apply { version } => json!({ "event": "apply", "version": version }),
    }
}

/// A failed check/update as JSON: `{"done":true,"ok":false,"error":<redacted>,"kind",…}`.
pub fn self_update_error_json(err: &UpdateError, unsupported: Option<UnsupportedInstallReason>) -> Value {
    let mut v = json!({
        "done": true,
        "ok": false,
        "error": redact_log_line(&err.message),
        "kind": wire_name(&err.kind),
    });
    if let Some(reason) = unsupported {
        v["reasonCode"] = wire_name(&reason);
    }
    v
}

/// Thins the download progress stream: the first event, every whole percent when the size is
/// known (else one per [`DOWNLOAD_EVENT_INTERVAL`]) and the completing one.
#[derive(Debug, Default)]
pub struct DownloadThrottle {
    last_at: Option<std::time::Instant>,
    last_pct: Option<u64>,
    finished: bool,
}

impl DownloadThrottle {
    pub fn should_emit(&mut self, received: u64, total: Option<u64>, now: std::time::Instant) -> bool {
        let total = total.filter(|t| *t > 0);
        let done = total.is_some_and(|t| received >= t);
        let pct = total.map(|t| received.min(t).saturating_mul(100) / t);
        let emit = match (self.last_at, pct) {
            (None, _) => true,
            _ if done => !self.finished,
            (Some(_), Some(pct)) => self.last_pct != Some(pct),
            (Some(at), None) => now.saturating_duration_since(at) >= DOWNLOAD_EVENT_INTERVAL,
        };
        if emit {
            self.last_at = Some(now);
            self.last_pct = pct;
            self.finished |= done;
        }
        emit
    }
}

fn format_mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

/// The (overwritten) human progress line: `다운로드 중… 42% (12.3 MiB / 29.0 MiB)`.
pub fn download_progress_text(received: u64, total: Option<u64>) -> String {
    match total.filter(|t| *t > 0) {
        Some(t) => format!(
            "다운로드 중… {}% ({} / {})",
            received.min(t).saturating_mul(100) / t,
            format_mib(received),
            format_mib(t)
        ),
        None => format!("다운로드 중… {}", format_mib(received)),
    }
}

/// A human line for a non-download pipeline event.
pub fn self_update_event_line(event: &UpdateEvent) -> Option<String> {
    match event {
        UpdateEvent::Check { current, latest, update_available, asset } => Some(format!(
            "현재 {}, 최신 {}{}",
            version_label(current),
            version_label(latest),
            match (update_available, asset) {
                (true, Some(a)) => format!(" — 새 버전을 내려받습니다: {a}"),
                (true, None) => " — 새 버전이 있습니다.".to_string(),
                (false, _) => String::new(),
            }
        )),
        UpdateEvent::Download { .. } => None,
        UpdateEvent::Verify { asset } => Some(format!("서명·SHA-256 검증: {asset}")),
        UpdateEvent::Apply { version } => Some(format!("{}로 설치 파일을 교체합니다…", version_label(version))),
    }
}

/// Streams [`perform_self_update`] events as NDJSON (`--json`) or Korean lines, with the
/// download progress overwriting one stderr line.
struct SelfUpdatePrinter {
    as_json: bool,
    throttle: std::sync::Mutex<DownloadThrottle>,
    progress_open: AtomicBool,
}

impl SelfUpdatePrinter {
    fn new(as_json: bool) -> Self {
        Self { as_json, throttle: std::sync::Mutex::new(DownloadThrottle::default()), progress_open: AtomicBool::new(false) }
    }

    fn on_event(&self, event: UpdateEvent) {
        if let UpdateEvent::Download { received, total } = event {
            let emit = self
                .throttle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .should_emit(received, total, std::time::Instant::now());
            if !emit {
                return;
            }
            if self.as_json {
                println!("{}", self_update_event_json(&event));
            } else {
                use std::io::Write as _;
                let mut err = std::io::stderr().lock();
                let _ = write!(err, "\r{}   ", download_progress_text(received, total));
                let _ = err.flush();
                self.progress_open.store(true, Ordering::SeqCst);
            }
            return;
        }
        if self.as_json {
            println!("{}", self_update_event_json(&event));
            return;
        }
        self.close_progress_line();
        if let Some(line) = self_update_event_line(&event) {
            println!("{line}");
        }
    }

    /// End an open progress line so the next output starts on its own line.
    fn close_progress_line(&self) {
        if self.progress_open.swap(false, Ordering::SeqCst) {
            eprintln!();
        }
    }
}

/// `self-update --json` terminal `done` event for [`SelfUpdateOutcome::Applied`].
/// Keeps `servers: []` and `serversChecked: false` for JSON schema compatibility — running pool
/// servers transition themselves once idle via `BinaryUpgradeWatcher`.
pub fn self_update_applied_json(from: &str, to: &str, replaced: &[PathBuf]) -> Value {
    json!({
        "event": "done",
        "done": true,
        "ok": true,
        "updated": true,
        "from": from,
        "to": to,
        "replaced": replaced.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        "servers": [],
        "serversChecked": false,
    })
}

/// Human lines for [`SelfUpdateOutcome::Applied`].
pub fn self_update_applied_lines(from: &str, to: &str, replaced: &[PathBuf]) -> Vec<String> {
    let mut out = vec![format!(
        "TeamProxy를 {} → {}로 업데이트했습니다.",
        version_label(from),
        version_label(to)
    )];
    for path in replaced {
        out.push(format!("  교체됨: {}", path.display()));
    }
    out.push(
        "실행 중인 풀 서버는 유휴 상태가 되면 자동으로 새 버전으로 전환합니다 (감독자 없이 직접 실행한 서버는 '<풀> restart'로 전환하세요)."
            .to_string(),
    );
    out
}

fn self_update_help() -> String {
    format!(
        "사용법: teamproxy self-update [--check] [--force] [--json]\n\
         \n\
         최신 GitHub 릴리스({RELEASE_REPO})를 확인해 Ed25519 서명과 SHA-256을 검증한 뒤\n\
         설치 파일을 원자적으로 교체합니다. 실행 중인 각 풀 서버는 유휴 상태가 되면\n\
         바이너리 업그레이드 감시기(BinaryUpgradeWatcher)가 자동으로 새 버전으로 전환하며,\n\
         감독자 없이 직접 실행한 서버는 '<풀> restart'로 전환할 수 있습니다.\n\
         \n\
           --check   확인만 (current·latest·updateAvailable·asset·supported·reason)\n\
           --force   최신 버전과 같아도 다시 설치 (옛 버전으로는 내리지 않음)\n\
           --json    --check는 JSON 한 줄, 업데이트는 NDJSON 이벤트(check·download·verify·apply·done)\n\
         \n\
         사용법: teamproxy self-update --auto on|off|status [--json]\n\
         \n\
         자동 업데이트 설정(GUI의 '자동 업데이트'와 같은 값)을 켜거나 끄거나 조회합니다.\n\
         켜져 있으면 실행 중인 풀 서버가 6시간마다(머신당 한 서버만) 새 릴리스를 확인해\n\
         설치합니다. 켜기와 끄기 모두 실행 중인 서버·앱에 다음 확인부터(서버는 길어도 25분\n\
         안에) 적용됩니다. 실행 중인 서버나 앱이 없으면 저절로 받지 않습니다.\n\
         {DISABLE_AUTO_UPDATE_ENV}=1이면 설정과 관계없이 실행하지 않습니다.\n\
           --json    {{\"autoUpdate\":bool,\"disabledByEnv\":bool,\"path\":\"…\",\"supported\":bool,\n\
                     \"unsupportedReason\":\"…\"|null,\"checksRunning\":bool|null(알 수 없음),\n\
                     \"checkers\":[{{\"name\":\"claude\"|\"app\"|…,\"pid\":n}}],\"serversUnconfirmed\":[\"…\"]}}"
    )
}

/// `self-update --auto on|off|status` against the preferences file at `path`:
/// `{"autoUpdate","disabledByEnv","path"}` (`mode` was validated by the caller).
pub fn self_update_auto_at(path: &Path, mode: &str, disabled_by_env: bool) -> Result<Value> {
    let enabled = match mode {
        "on" => set_auto_update_enabled_at(path, true)?,
        "off" => set_auto_update_enabled_at(path, false)?,
        _ => load_auto_update_enabled_at(path),
    };
    Ok(json!({ "autoUpdate": enabled, "disabledByEnv": disabled_by_env, "path": path.display().to_string() }))
}

/// What carries out the setting on this machine right now, merged into [`self_update_auto_at`]'s
/// object: `checkers` are the running servers / app that check by themselves, `servers` every
/// verified pool server, `target` this CLI's own install. A server that announced nothing is
/// `serversUnconfirmed`: builds up to 2.0.44 never announce themselves (one started with the
/// setting on does check), and one that never checks (environment switch, dev build) does not
/// either. While such servers are all there is, `checksRunning` is `null`: it cannot be told.
pub fn self_update_auto_runtime_json(
    enabled: bool,
    checkers: &[UpdateChecker],
    servers: &[(PoolKind, u32)],
    target: &SelfUpdateTarget,
) -> Value {
    let unsupported = unsupported_install_message(target);
    let unconfirmed: Vec<&str> = servers
        .iter()
        .filter(|(_, pid)| !checkers.iter().any(|c| c.pid == *pid))
        .map(|(pool, _)| pool.pool_key())
        .collect();
    let checks_running = match (enabled, checkers.is_empty()) {
        (true, true) if !unconfirmed.is_empty() => None,
        (enabled, none) => Some(enabled && !none),
    };
    json!({
        "supported": unsupported.is_none(),
        "unsupportedReason": unsupported,
        "checksRunning": checks_running,
        "checkers": checkers.iter().map(|c| json!({ "name": c.name, "pid": c.pid })).collect::<Vec<_>>(),
        "serversUnconfirmed": unconfirmed,
    })
}

/// [`self_update_auto_runtime_json`] from the state file at `state_path` and the pool servers
/// whose configs are in `cfg_dir` (read-only: verified processes, no request to any server).
async fn self_update_auto_runtime(
    enabled: bool,
    state_path: PathBuf,
    cfg_dir: &Path,
    target: &SelfUpdateTarget,
) -> Value {
    let checkers = tokio::task::spawn_blocking(move || {
        live_checkers_at(&state_path, teamproxy_platform::process_started_as)
    })
    .await
    .unwrap_or_default();
    let mut servers = Vec::new();
    for pool in PoolKind::ALL {
        if let Some(state) = verified_local_server(&pool_config_path(cfg_dir, pool)).await {
            servers.push((pool, state.pid));
        }
    }
    self_update_auto_runtime_json(enabled, &checkers, &servers, target)
}

/// Korean lines for [`self_update_auto_at`]'s result (with [`self_update_auto_runtime_json`]'s
/// fields when they were merged in).
pub fn self_update_auto_lines(v: &Value, mode: &str) -> Vec<String> {
    let on = v["autoUpdate"].as_bool().unwrap_or(true);
    let names = |key: &str| -> Vec<&str> {
        let items = v[key].as_array().map(Vec::as_slice).unwrap_or_default();
        items.iter().filter_map(|i| i.as_str().or_else(|| i["name"].as_str())).collect()
    };
    let unsupported = v["unsupportedReason"].as_str();
    let mut out = Vec::new();
    let unconfirmed = names("serversUnconfirmed");
    if on && v["checksRunning"].is_null() && !unconfirmed.is_empty() {
        out.push(format!(
            "자동 업데이트: 켜짐 — 다만 떠 있는 서버({})가 업데이트를 확인하는지는 알 수 없습니다.",
            unconfirmed.join(", ")
        ));
        out.push(format!(
            "옛 버전(2.0.44까지) 서버는 확인 여부를 알리지 않습니다. '<풀> restart' 뒤에 다시 보면 알 수 있습니다 \
             ({DISABLE_AUTO_UPDATE_ENV}로 막혔거나 교체할 수 없는 설치의 서버는 확인하지 않습니다)."
        ));
    } else if on && v["checksRunning"].as_bool() == Some(false) {
        let by_hand = if unsupported.is_none() { " `teamproxy self-update`로 받으세요" } else { "" };
        out.push(format!(
            "자동 업데이트: 켜짐 — 다만 지금 확인을 돌릴 서버·앱이 없어 저절로 받지 않습니다.{by_hand}"
        ));
        if unsupported.is_none() {
            out.push("옛 버전(2.0.44까지) 앱은 떠 있어도 여기에 나오지 않습니다. 다시 시작하면 나옵니다.".to_string());
        }
    } else {
        out.push(format!("자동 업데이트: {}", if on { "켜짐" } else { "꺼짐" }));
        match mode {
            "on" => out.push(
                "실행 중인 서버·앱이 다음 확인부터(서버는 길어도 25분 안에) 바뀐 설정을 따릅니다.".to_string(),
            ),
            "off" => out.push("실행 중인 서버·앱도 다음 확인부터 자동 업데이트를 건너뜁니다.".to_string()),
            _ => {}
        }
        let checkers = names("checkers");
        if on && !checkers.is_empty() {
            out.push(format!("확인을 돌리는 서버·앱: {}", checkers.join(", ")));
        }
    }
    if let Some(reason) = unsupported.filter(|_| on) {
        out.push(format!("지금 실행한 teamproxy는 업데이트로 교체할 수 없는 설치입니다: {reason}"));
    }
    if v["disabledByEnv"].as_bool() == Some(true) {
        out.push(format!(
            "단, {DISABLE_AUTO_UPDATE_ENV} 환경변수가 설정되어 있어 이 환경에서는 자동 업데이트가 실행되지 않습니다."
        ));
    }
    out.push(format!("설정 파일: {}", v["path"].as_str().unwrap_or_default()));
    out
}

/// `teamproxy self-update --auto on|off|status [--json]`.
async fn cmd_self_update_auto(own: &[String], as_json: bool) -> i32 {
    const USAGE: &str = "사용법: teamproxy self-update --auto on|off|status [--json]";
    let mode = flag_value_before_sep(own, "--auto").unwrap_or_default();
    let mode_ok = matches!(mode.as_str(), "on" | "off" | "status");
    let stray = own.iter().enumerate().find(|(i, a)| {
        let is_auto_value = *i > 0 && own[i - 1] == "--auto";
        !(a.as_str() == "--json" || a.as_str() == "--auto" || a.starts_with("--auto=") || is_auto_value)
    });
    if !mode_ok || stray.is_some() {
        let msg = match stray.map(|(_, a)| a.as_str()) {
            None if mode.is_empty() => format!("self-update --auto 뒤에 on|off|status가 필요합니다\n{USAGE}"),
            what => format!("self-update --auto에 알 수 없는 값입니다: {}\n{USAGE}", what.unwrap_or(&mode)),
        };
        return usage_failure(as_json, "usage", &msg);
    }
    let stored = self_update_auto_at(&auto_update_prefs_path(), &mode, auto_update_disabled_by_env());
    let shown = match stored {
        Ok(mut v) => {
            let enabled = v["autoUpdate"].as_bool().unwrap_or(true);
            let target = teamproxy_platform::inspect_self_update_target();
            let runtime =
                self_update_auto_runtime(enabled, auto_update_state_path(), &default_config_dir(), &target).await;
            merge_json(&mut v, runtime);
            Ok(v)
        }
        Err(e) => Err(e),
    };
    match shown {
        Ok(v) if as_json => {
            println!("{v}");
            0
        }
        Ok(v) => {
            for line in self_update_auto_lines(&v, &mode) {
                println!("{line}");
            }
            0
        }
        Err(e) => {
            let msg = format!("자동 업데이트 설정을 저장하지 못했습니다: {e}");
            if as_json {
                return emit_json_err("auto_update_write", &msg);
            }
            eprint_redacted(&msg);
            1
        }
    }
}

/// `teamproxy self-update [--check] [--force] [--json]`.
async fn cmd_self_update(args: &[String]) -> i32 {
    let own = before_double_dash(args);
    let as_json = has_flag_before_double_dash(args, "--json");
    if own.iter().any(|a| a == "--auto" || a.starts_with("--auto=")) {
        return cmd_self_update_auto(own, as_json).await;
    }
    if let Some(bad) = args.iter().find(|a| !matches!(a.as_str(), "--check" | "--force" | "--json")) {
        return usage_failure(
            as_json,
            "usage",
            &format!("self-update에 알 수 없는 인자입니다: {bad}\n사용법: teamproxy self-update [--check] [--force] [--json]"),
        );
    }
    let config = ReleaseSourceConfig::resolve();
    let target = teamproxy_platform::inspect_self_update_target();
    if has_flag_before_double_dash(args, "--check") {
        return self_update_check(&config, &target, as_json).await;
    }
    let force = has_flag_before_double_dash(args, "--force");
    self_update_apply(&config, &target, force, as_json).await
}

async fn self_update_check(config: &ReleaseSourceConfig, target: &SelfUpdateTarget, as_json: bool) -> i32 {
    let unsupported = unsupported_reason_of(target);
    match check_for_update(config, CURRENT_VERSION, target).await {
        Ok(info) => {
            if as_json {
                println!("{}", self_update_check_json(&info, unsupported));
            } else {
                for line in self_update_check_lines(&info) {
                    println!("{line}");
                }
            }
            0
        }
        Err(e) => self_update_failed(&e, unsupported, as_json, false),
    }
}

/// Report a failed check/update (`event: done` when it ends the `--json` NDJSON stream).
fn self_update_failed(
    err: &UpdateError,
    unsupported: Option<UnsupportedInstallReason>,
    as_json: bool,
    ndjson: bool,
) -> i32 {
    if as_json {
        let mut v = self_update_error_json(err, unsupported);
        if ndjson {
            let mut line = json!({ "event": "done" });
            merge_json(&mut line, v);
            v = line;
        }
        println!("{v}");
    } else {
        eprint_redacted(&format!("TeamProxy 자체 업데이트 실패: {}", err.message));
        if matches!(err.kind, UpdateFailureKind::UnsupportedPath | UpdateFailureKind::Unwritable) {
            eprint_redacted(&format!(
                "새 버전을 직접 내려받기: https://github.com/{RELEASE_REPO}/releases/latest"
            ));
        }
    }
    1
}

async fn self_update_apply(
    config: &ReleaseSourceConfig,
    target: &SelfUpdateTarget,
    force: bool,
    as_json: bool,
) -> i32 {
    // Refuse before any network request: nothing could be installed here anyway.
    if let Some(reason) = unsupported_reason_of(target) {
        let err = UpdateError::new(UpdateFailureKind::UnsupportedPath, unsupported_reason_message(reason));
        return self_update_failed(&err, Some(reason), as_json, true);
    }
    let cleanup_target = target.clone();
    let _ = tokio::task::spawn_blocking(move || {
        teamproxy_platform::cleanup_old_update_files_for_target(&cleanup_target);
    })
    .await;

    let cancel = Arc::new(AtomicBool::new(false));
    let signal_task = cancel_on_shutdown_signal(cancel.clone(), "업데이트를 취소합니다…");
    let printer = SelfUpdatePrinter::new(as_json);
    let on_event = |event: UpdateEvent| printer.on_event(event);
    let result = perform_self_update(config, CURRENT_VERSION, target, force, &on_event, cancel).await;
    signal_task.abort();
    printer.close_progress_line();

    let outcome = match result {
        Ok(outcome) => outcome,
        Err(e) => return self_update_failed(&e, None, as_json, true),
    };
    match outcome {
        SelfUpdateOutcome::UpToDate { current, latest } => {
            if as_json {
                println!(
                    "{}",
                    json!({
                        "event": "done", "done": true, "ok": true, "updated": false,
                        "current": current, "latest": latest,
                    })
                );
            } else {
                println!(
                    "이미 최신 버전입니다 (현재 {}, 최신 {}). 다시 설치하려면 --force",
                    version_label(&current),
                    version_label(&latest)
                );
            }
        }
        SelfUpdateOutcome::Applied { from, to, replaced } => {
            if as_json {
                println!("{}", self_update_applied_json(&from, &to, &replaced));
            } else {
                for line in self_update_applied_lines(&from, &to, &replaced) {
                    println!("{line}");
                }
            }
        }
    }
    0
}

/// Ensure `is_process_alive` and `AccountConfig` stay linked cleanly.
pub fn check_pid_alive(pid: u32) -> bool {
    let _unused: Option<AccountConfig> = None;
    is_process_alive(pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use teamproxy_platform::ServiceDefinition;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// Every dispatched command with `--help`: state-changing and read-only ones print their own
    /// entries of the top-level help and run nothing; `run`/`resume` hand it to the pool CLI;
    /// after `--` it is not teamproxy's; an unknown command stays unknown.
    #[test]
    fn command_help_covers_every_command_but_the_pool_cli_passthrough() {
        let help = |cmd: &str, args: &[&str]| command_help(PoolKind::Anthropic, cmd, &s(args));
        for (cmd, entry) in [
            ("server", "server [--daemon]"),
            ("stop", "stop [--json]"),
            ("restart", "restart [--port N]"),
            ("login", "login [--name"),
            ("add", "add --preset <openrouter|opengateway|custom>"),
            ("import", "import [--file"),
            ("reauth", "reauth <이름>"),
            ("api", "api <METHOD>"),
            ("status", "status [--json]"),
            ("accounts", "accounts [--json]"),
            ("remove", "remove <이름>"),
            ("enable", "enable|disable <이름>"),
            ("disable", "enable|disable <이름>"),
            ("priority", "priority <이름>"),
            ("rename", "rename <번호|이름>"),
            ("use", "use <번호|이름|auto>"),
            ("reload", "reload [--json]"),
            ("subscription", "subscription <이름>"),
            ("env", "env "),
            ("byok", "byok auth clear"),
            ("remote", "remote on"),
            ("statusline", "statusline [--mcp]"),
            ("install", "install [--pools"),
            ("uninstall", "uninstall [--pools"),
            ("doctor", "doctor [--json]"),
            ("chatgpt-tools", "chatgpt-tools folders [add|remove <경로>]"),
            ("chatgpt-tools", "chatgpt-tools tasks [on|off|list|show <id>|apply <id>|discard <id>|cancel <id>]"),
            ("gui", "gui "),
            ("gemini-mcp", "gemini-mcp relay install"),
            ("self-update", "self-update --auto on|off|status"),
            ("cli", "cli install <claude"),
        ] {
            for flag in ["--help", "-h"] {
                let out = help(cmd, &["--json", flag]).unwrap_or_else(|| panic!("{cmd} {flag}: no help"));
                assert!(out.contains(entry), "{cmd} {flag}: {out}");
            }
        }
        // Only the asked command's entries (the top-level `server` line is not in `restart`'s).
        let restart = help("restart", &["--help"]).unwrap();
        assert!(!restart.contains("server [--daemon]") && !restart.contains("stop [--json]"), "{restart}");
        assert!(restart.contains("도움말: teamclaude --help"), "{restart}");
        // A subcommand word before the flag still asks for help (`gemini-mcp install --help`).
        assert!(help("gemini-mcp", &["install", "--help"]).is_some());
        let gemini_help = help("gemini-mcp", &["--help"]).unwrap();
        assert!(
            gemini_help.contains("gemini-mcp accounts [scan|list|usage [<계정>]|"),
            "{gemini_help}"
        );
        let gemini_usage_help = help("gemini-mcp", &["accounts", "usage", "--help"]).unwrap();
        assert!(
            gemini_usage_help.contains("usage [<계정>]"),
            "{gemini_usage_help}"
        );
        assert!(help("byok", &["rotate", "--shared", "-h"]).is_some());
        // The pool CLI's own help, a help flag after `--`, no flag, an unknown command: no help.
        assert_eq!(help("run", &["--help"]), None);
        assert_eq!(help("resume", &["abc", "-h"]), None);
        assert_eq!(help("restart", &["--", "--help"]), None);
        assert_eq!(help("restart", &["--json"]), None);
        assert_eq!(help("start", &["--help"]), None);
    }

    #[test]
    fn command_help_falls_back_to_full_help_when_entries_missing_for_known_command() {
        let fallback = command_help_from_text(
            PoolKind::Anthropic,
            "restart",
            &s(&["--help"]),
            "header only without restart entry",
        )
        .expect("known command with --help must never fail open even if help entries are empty");
        assert!(fallback.contains("teamclaude"), "{fallback}");
        assert_eq!(
            command_help_from_text(PoolKind::Anthropic, "unknown-cmd", &s(&["--help"]), ""),
            None
        );
    }

    #[test]
    fn commands_rs_uses_eprint_redacted_instead_of_raw_eprintln() {
        let src = include_str!("commands.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        let offenders: Vec<(usize, &str)> = prod
            .lines()
            .enumerate()
            .filter(|(_, line)| {
                let t = line.trim();
                t.contains("eprintln!(")
                    && t != r#"eprintln!("{}", redact_log_line(message));"#
                    && t != "eprintln!();"
            })
            .map(|(i, line)| (i + 1, line.trim()))
            .collect();
        assert!(
            offenders.is_empty(),
            "use eprint_redacted instead of raw eprintln! in commands.rs: {offenders:#?}"
        );
    }

    #[test]
    fn remote_relay_callsites_use_config_relay_timeouts() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.continuity_max_wait_ms = Some(12_345);
        cfg.upstream_response_timeout_ms = Some(67_890);
        cfg.stream_idle_timeout_ms = Some(54_321);
        let configured = RelayTimeouts::from_config(&cfg);
        assert_ne!(configured, RelayTimeouts::default());
        assert_eq!(configured.stream_idle, Duration::from_millis(54_321));

        let src = include_str!("commands.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert!(
            !prod.contains("RelayTimeouts::default()"),
            "commands.rs must not pass RelayTimeouts::default() (#183)"
        );
        assert!(
            !prod.contains("start_remote_relay("),
            "commands.rs must use start_remote_relay_with_timeouts / _tracked with RelayTimeouts::from_config (#183)"
        );
        assert!(
            prod.matches("RelayTimeouts::from_config(&cfg)").count() >= 2,
            "both cmd_server and cmd_run relay callsites must pass RelayTimeouts::from_config(&cfg) (#183)"
        );
    }

    #[test]
    fn lifecycle_commands_refuse_arguments_they_do_not_take() {
        let check = |cmd: &str, args: &[&str]| check_command_args(cmd, &s(args));
        assert_eq!(check("server", &["--daemon", "--port", "0", "--host", "127.0.0.1", "--config", "/c.json", "--json"]), Ok(()));
        assert_eq!(check("server", &["--port=0", "--host=::1", "--config=/c.json"]), Ok(()));
        assert_eq!(check("restart", &["--json", "--port", "0", "--config", "/c.json"]), Ok(()));
        assert_eq!(check("stop", &["--json", "--config", "/c.json"]), Ok(()));
        assert_eq!(check("stop", &[]), Ok(()));
        // The old systemd units' `--headless` is taken (and does nothing) by server and restart.
        assert_eq!(check("server", &["--headless"]), Ok(()));
        assert_eq!(check("restart", &["--headless", "--json"]), Ok(()));
        for (cmd, args, bad) in [
            ("restart", &["--bogus"][..], "--bogus"),
            ("restart", &["now"], "now"),
            ("restart", &["--daemon"], "--daemon"),
            ("stop", &["--port", "1"], "--port"),
            ("stop", &["--force"], "--force"),
            ("server", &["--prot", "1"], "--prot"),
            ("server", &["--", "--port", "1"], "--"),
            ("restart", &["--port"], "--port 값이 없습니다"),
        ] {
            let err = check(cmd, args).expect_err(&format!("{cmd} {args:?}"));
            assert!(err.contains(bad), "{cmd} {args:?}: {err}");
        }
        for (cmd, args, bad) in [
            ("uninstall", &["claude", "--purge"][..], "claude"),
            ("uninstall", &["--pool", "claude", "--purge"], "--pool"),
            ("uninstall", &["--service"], "--service"),
            ("uninstall", &["--pools", "--purge"], "--pools 값이 없습니다"),
            ("uninstall", &["--pools="], "--pools 값이 없습니다"),
            ("uninstall", &["--config-dir", "", "--purge"], "--config-dir 값이 없습니다"),
            ("uninstall", &["--", "--purge"], "--"),
            ("install", &["--purge"], "--purge"),
            ("install", &["--services"], "--services"),
            ("install", &["--bin-dir"], "--bin-dir 값이 없습니다"),
        ] {
            let err = check(cmd, args).expect_err(&format!("{cmd} {args:?}"));
            assert!(err.contains(bad), "{cmd} {args:?}: {err}");
        }
        // Other commands are not checked here.
        assert_eq!(check("status", &["--whatever"]), Ok(()));
        assert_eq!(check("run", &["--model", "x"]), Ok(()));
    }

    /// Every command line a real caller starts a lifecycle command with: the ones teamproxy
    /// builds itself and the ones measured on the machines (2026-12-16). 2.0.34 refused the old
    /// systemd units' `teamclaude server --headless` (exit 2) and systemd restarted it in a loop;
    /// the refusal rule must keep every line here working.
    #[test]
    fn real_lifecycle_invocations_are_never_refused() {
        let cfg = Path::new("/home/u/.config/teamclaude.json");
        let cfg_s = cfg.to_str().unwrap();
        let line = |argv0: &str, rest: &[String]| {
            let mut argv = vec![argv0.to_string()];
            argv.extend(rest.iter().cloned());
            argv
        };
        let mut calls: Vec<(Vec<String>, &str)> = Vec::new();
        for pool in PoolKind::ALL {
            // A daemon child: CLI `server --daemon` / `restart` / upgrade respawn, GUI start,
            // restart and post-update switch (all `ServerLaunch::server_args`).
            for launch in [
                ServerLaunch::new("/x/teamproxy"),
                ServerLaunch { cli_bin: PathBuf::from("/x/teamproxy"), port_override: Some(0), host_override: Some("::1".into()) },
            ] {
                calls.push((line("/x/teamproxy", &launch.server_args(pool, cfg)), "server"));
            }
            // An OS service `install` registers: launchd plist, systemd unit, schtasks cmd.
            calls.push((line("/x/teamproxy", &service_program_args(pool, cfg)), "server"));
            // What `doctor` tells the user to run.
            calls.push((s(&[pool.cli_name(), "server", "--daemon"]), "server"));
            calls.push((s(&[pool.cli_name(), "stop"]), "stop"));
        }
        // Measured outside teamproxy. macOS supervisor script: `<pool alias> server`.
        for &(alias, alias_pool) in MULTICALL_BIN_NAMES {
            if alias_pool.is_some() {
                calls.push((s(&[alias, "server"]), "server"));
            }
        }
        // Linux `systemd --user` units: `teamclaude server --headless`, the other pools `server`.
        calls.push((s(&["/home/u/.local/bin/teamclaude", "server", "--headless"]), "server"));
        for alias in ["teamcodex", "teamagy", "teamgrok", "teambuild"] {
            calls.push((s(&[&format!("/home/u/.local/bin/{alias}"), "server"]), "server"));
        }
        // Windows Task Scheduler cmd: legacy `teamproxy.exe claude|codex|agy server` and the
        // supervised-loop `{label}-server.cmd` command line across every pool.
        for pool in ["claude", "codex", "agy"] {
            calls.push((s(&["teamproxy.exe", pool, "server"]), "server"));
        }
        for pool in PoolKind::ALL {
            let win_cfg = format!(r"C:\Users\u\.config\{}.json", pool.cli_name());
            calls.push((
                line(
                    r"C:\Users\u\.local\bin\teamproxy.exe",
                    &service_program_args(pool, Path::new(&win_cfg)),
                ),
                "server",
            ));
        }
        // MacBook Air GUI daemon: `teamproxy claude|cursor server --config <path>`.
        for pool in ["claude", "cursor"] {
            calls.push((s(&["/x/teamproxy", pool, "server", "--config", cfg_s]), "server"));
        }
        // README, CLAUDE.md and `doctor` hints; the GUI installs and uninstalls without the CLI.
        for args in [
            &["install"][..],
            &["install", "--service"],
            &["install", "--no-clis"],
            &["install", "--pools", "claude,codex,agy", "--service", "--no-clis", "--json"],
            &["install", "--pools=all", "--bin-dir", "/b", "--config-dir", "/c"],
        ] {
            calls.push((line("/x/teamproxy", &s(args)), "install"));
        }
        for args in [
            &["uninstall"][..],
            &["uninstall", "--json"],
            &["uninstall", "--pools", "claude,codex", "--purge"],
            &["uninstall", "--pools", "all", "--purge", "--json"],
            &["claude", "uninstall", "--purge"],
            &["uninstall", "--pools=cursor", "--bin-dir=/b", "--config-dir=/c", "--purge"],
        ] {
            calls.push((line("/x/teamproxy", &s(args)), "uninstall"));
        }

        for (argv, want) in &calls {
            let inv = resolve_multicall(argv);
            let (cmd, args) = select_command(&inv);
            assert_eq!(cmd, *want, "{argv:?}");
            assert_eq!(command_help(inv.pool, cmd, args), None, "{argv:?} is no help request");
            assert_eq!(check_command_args(cmd, args), Ok(()), "{argv:?}");
        }
    }

    #[test]
    fn cli_target_is_the_name_argument_else_the_alias_pool_else_none() {
        let generic = resolve_multicall(&s(&["teamproxy", "cli", "status"]));
        let alias = resolve_multicall(&s(&["teamgrok", "cli", "status"]));
        let prefixed = resolve_multicall(&s(&["teamproxy", "build", "cli", "install"]));
        assert_eq!(parse_cli_target(None, &generic).unwrap(), None);
        assert_eq!(parse_cli_target(None, &alias).unwrap(), Some(CliTarget::Pool(PoolKind::Grok)));
        assert_eq!(parse_cli_target(None, &prefixed).unwrap(), Some(CliTarget::Pool(PoolKind::Cursor)));
        assert_eq!(parse_cli_target(Some("ALL"), &generic).unwrap(), Some(CliTarget::All));
        // An explicit name wins over the alias pool.
        assert_eq!(parse_cli_target(Some("codex"), &alias).unwrap(), Some(CliTarget::Pool(PoolKind::Codex)));
        for (name, pool) in [
            ("claude", PoolKind::Anthropic),
            ("agy", PoolKind::Agy),
            ("build", PoolKind::Cursor),
            ("cursor", PoolKind::Cursor),
            ("cursor-agent", PoolKind::Cursor),
            ("gateway", PoolKind::Gateway),
        ] {
            assert_eq!(parse_cli_target(Some(name), &generic).unwrap(), Some(CliTarget::Pool(pool)), "{name}");
        }
        assert!(parse_cli_target(Some("cdex"), &generic).unwrap_err().to_string().contains("cdex"));
    }

    #[test]
    fn login_preflight_notices_a_missing_cli_and_blocks_only_logins_that_need_it() {
        let cfg = |pool| TeamProxyConfig::create_default(pool);
        for pool in PoolKind::ALL {
            assert_eq!(login_preflight(pool, true, &cfg(pool)), LoginPreflight::Ready, "{pool:?}");
        }
        assert_eq!(login_preflight(PoolKind::Gateway, false, &cfg(PoolKind::Gateway)), LoginPreflight::Ready);
        for pool in [PoolKind::Anthropic, PoolKind::Grok, PoolKind::Cursor] {
            let LoginPreflight::Notice(line) = login_preflight(pool, false, &cfg(pool)) else {
                panic!("{pool:?} login works without its CLI");
            };
            let spec = external_cli_for_pool(pool).unwrap();
            assert_eq!(
                line,
                format!(
                    "{}가 아직 설치되지 않았습니다. 'teamproxy cli install {}'로 설치할 수 있습니다.",
                    spec.display_name,
                    pool.pool_key()
                )
            );
        }
        // agy: the OAuth client comes out of the binary — blocked with the install command…
        let LoginPreflight::Blocked(msg) = login_preflight(PoolKind::Agy, false, &cfg(PoolKind::Agy)) else {
            panic!("agy login needs the binary");
        };
        assert!(msg.contains("teamproxy cli install agy") && msg.contains("agyOAuthClientId"), "{msg}");
        // …unless the config names the client (both halves; one alone is not enough).
        let mut own = cfg(PoolKind::Agy);
        own.agy_oauth_client_id = Some("id.apps.googleusercontent.com".into());
        assert!(matches!(login_preflight(PoolKind::Agy, false, &own), LoginPreflight::Blocked(_)));
        own.agy_oauth_client_secret = Some("  ".into());
        assert!(matches!(login_preflight(PoolKind::Agy, false, &own), LoginPreflight::Blocked(_)));
        own.agy_oauth_client_secret = Some("secret".into());
        assert!(matches!(login_preflight(PoolKind::Agy, false, &own), LoginPreflight::Notice(_)));
        // Codex: this CLI logs in through `codex login` itself.
        let LoginPreflight::Blocked(msg) = login_preflight(PoolKind::Codex, false, &cfg(PoolKind::Codex)) else {
            panic!("codex login runs the binary");
        };
        assert!(msg.contains("teamproxy cli install codex") && msg.contains("codex login"), "{msg}");
    }

    #[test]
    fn cli_status_lines_show_version_path_and_the_install_command() {
        use teamproxy_core::cli_tools::CliDetectSource;
        let row = |spec: &ExternalCliSpec, bin: Option<&str>, version: Option<&str>, in_env: bool| ExternalCliStatus {
            pool: spec.pool.pool_key(),
            id: spec.id,
            display_name: spec.display_name,
            installed: bin.is_some(),
            bin_path: bin.map(PathBuf::from),
            source: if bin.is_some() { CliDetectSource::DefaultLocation } else { CliDetectSource::NotFound },
            version: version.map(str::to_string),
            installer_url: spec.unix_installer_url,
            manual_fallback_hint: spec.manual_fallback_unix,
            manual_install_command: String::new(),
            required_for_login: spec.required_for_login(),
            path_in_env: in_env,
        };
        let [claude, _, agy, grok, _] = &ALL_EXTERNAL_CLIS;
        let rows = vec![
            row(claude, Some("/h/.local/bin/claude"), Some("2.1.0 (Claude Code)"), true),
            row(agy, None, None, false),
            row(grok, Some("/h/.grok/bin/grok"), None, false),
        ];
        let lines = cli_status_lines(&rows).join("\n");
        assert!(lines.contains("[설치됨] Claude Code CLI (claude) 2.1.0 (Claude Code) — /h/.local/bin/claude"), "{lines}");
        assert!(lines.contains("[미설치] Antigravity (agy) CLI (agy) — 로그인에 필수 · 설치: teamproxy cli install agy"), "{lines}");
        assert!(lines.contains("https://antigravity.google/cli/install.sh"), "{lines}");
        assert!(lines.contains("버전 확인 불가 — /h/.grok/bin/grok (새 터미널의 PATH에는 없음)"), "{lines}");
        let j = cli_status_json(&rows);
        assert_eq!(j["clis"][0]["binPath"], "/h/.local/bin/claude");
        assert_eq!(j["clis"][1]["installed"], false);
        assert_eq!(j["clis"][1]["requiredForLogin"], true);
    }

    #[test]
    fn install_cli_summary_names_the_login_command_and_each_failures_retry() {
        let [claude, codex, agy, _, _] = &ALL_EXTERNAL_CLIS;
        let ok = |spec: &'static ExternalCliSpec| CliInstallReport {
            spec,
            ok: true,
            installed: true,
            already_installed: false,
            path: Some(PathBuf::from("/h/.local/bin/x")),
            version: None,
            error: None,
            path_hint: None,
        };
        let reports = vec![ok(claude), CliInstallReport::failed(codex, "종료 코드 3"), ok(agy)];
        let lines = auto_install_summary_lines(&reports);
        assert_eq!(
            lines,
            [
                "  CLI 자동 설치 완료 — 바로 로그인할 수 있습니다: teamclaude login · teamagy login",
                "  OpenAI Codex CLI 자동 설치 실패 — 다시 시도: teamproxy cli install codex",
            ]
        );
        // Nothing attempted: nothing printed.
        assert!(auto_install_summary_lines(&[]).is_empty());
    }

    #[test]
    fn uninstall_acts_on_the_named_pools_else_the_alias_pool_and_purges_all_only_when_told() {
        let pools = |argv: &[&str]| {
            let inv = resolve_multicall(&s(argv));
            uninstall_pools(&inv, select_command(&inv).1)
        };
        for argv in [&["teamgrok", "uninstall", "--purge"][..], &["teamproxy", "grok", "uninstall", "--purge"]] {
            assert_eq!(pools(argv).unwrap(), [PoolKind::Grok], "{argv:?}");
        }
        assert_eq!(pools(&["teamgrok", "uninstall", "--pools", "codex", "--purge"]).unwrap(), [PoolKind::Codex]);
        assert_eq!(pools(&["teamgrok", "uninstall", "--pools", "ALL", "--purge"]).unwrap(), PoolKind::ALL);
        assert_eq!(pools(&["teamproxy", "uninstall"]).unwrap(), PoolKind::ALL);
        assert_eq!(pools(&["teamproxy", "uninstall", "--pools=all", "--purge"]).unwrap(), PoolKind::ALL);
        let err = pools(&["teamproxy", "uninstall", "--purge"]).unwrap_err().to_string();
        assert!(err.contains("--pools all"), "{err}");
        assert!(pools(&["teamproxy", "uninstall", "--pools", "claude,all"]).is_err());
    }

    /// `HOME` pointing elsewhere: the service manager still holds the real home's service.
    #[test]
    fn uninstall_removes_only_the_service_that_runs_its_config() {
        let cfg = Path::new("/fake/.config/teamclaude.json");
        let remove = |definition: ServiceDefinition| {
            let ops = FakeHandOverOps::with_definition(definition, cfg.to_path_buf(), None);
            let result = remove_owned_service(ops.as_ref(), PoolKind::Anthropic, cfg);
            let calls = ops.calls.lock().unwrap().clone();
            (result["action"].as_str().unwrap().to_string(), calls)
        };
        for theirs in [
            ServiceDefinition::DefaultsIn("/real/.config".into()),
            ServiceDefinition::Config("/real/.config/teamclaude.json".into()),
            ServiceDefinition::Unknown,
        ] {
            assert_eq!(remove(theirs.clone()), ("skipped_not_owned".to_string(), vec![]), "{theirs:?}");
        }
        for ours in [
            ServiceDefinition::Absent,
            ServiceDefinition::Config(cfg.to_path_buf()),
            ServiceDefinition::DefaultsIn("/fake/.config".into()),
        ] {
            let (action, calls) = remove(ours.clone());
            assert_eq!((action.as_str(), calls), ("removed", s(&["service_stop", "service_uninstall"])), "{ours:?}");
        }
    }

    #[test]
    fn parse_pools_flag_rejects_typos_and_never_falls_back_to_all() {
        assert_eq!(parse_pools_flag(&s(&["--purge"])).unwrap(), PoolKind::ALL.to_vec());
        assert_eq!(
            parse_pools_flag(&s(&["--pools", "claude,codex"])).unwrap(),
            vec![PoolKind::Anthropic, PoolKind::Codex]
        );
        assert_eq!(
            parse_pools_flag(&s(&["--pools=cursor, build"])).unwrap(),
            vec![PoolKind::Cursor]
        );
        for bad in [
            s(&["--pools", "claude,cdex", "--purge"]),
            s(&["--pools", "cdex"]),
            s(&["--pools"]),
            s(&["--pools", "--purge"]),
            s(&["--pools="]),
            s(&["--pools", ",,"]),
        ] {
            let err = parse_pools_flag(&bad);
            assert!(err.is_err(), "{bad:?} must be rejected, got {err:?}");
        }
    }

    #[test]
    fn positional_args_keeps_negative_numbers_and_everything_after_separator() {
        assert_eq!(
            positional_args(&s(&["alpha", "-1", "--json"]), &["--config"]),
            s(&["alpha", "-1"])
        );
        assert_eq!(
            positional_args(&s(&["--config", "x", "beta", "--", "--weird", "-v"]), &["--config"]),
            s(&["beta", "--weird", "-v"])
        );
        assert!(is_negative_number("-2.5"));
        assert!(!is_negative_number("-v"));
        assert!(!is_negative_number("-"));
    }

    #[test]
    fn alias_binaries_never_reinterpret_argv1_as_pool_prefix() {
        let inv = resolve_multicall(&s(&["/usr/bin/teamclaude", "codex", "status"]));
        assert_eq!(inv.pool, PoolKind::Anthropic);
        assert_eq!(inv.args, s(&["codex", "status"]));
        let inv = resolve_multicall(&s(&["teamproxy", "codex", "status"]));
        assert_eq!(inv.pool, PoolKind::Codex);
        assert_eq!(inv.args, s(&["status"]));
    }

    #[test]
    fn alias_with_its_own_pool_prefix_resolves_to_that_pool_and_command() {
        for argv in [
            s(&["/x/teamclaude", "anthropic", "server"]),
            s(&["/x/teamclaude", "claude", "server"]),
            s(&["/x/teamclaude", "teamclaude", "server"]),
        ] {
            let inv = resolve_multicall(&argv);
            assert_eq!(inv.pool, PoolKind::Anthropic, "{argv:?}");
            assert_eq!(inv.args, s(&["server"]), "{argv:?}");
        }
        // Another pool's name after an alias stays an argument.
        let inv = resolve_multicall(&s(&["/x/teamclaude", "codex", "server"]));
        assert_eq!(inv.pool, PoolKind::Anthropic);
        assert_eq!(inv.args, s(&["codex", "server"]));
    }

    #[test]
    fn daemon_and_service_children_round_trip_through_any_argv0() {
        let cfg = Path::new("/cfg/pool.json");
        for &(alias, alias_pool) in MULTICALL_BIN_NAMES {
            for pool in PoolKind::ALL {
                // A child runs as the generic binary, or as the alias it was launched through
                // (macOS `current_exe()` / older service definitions) — only for that alias's pool.
                if alias_pool.is_some_and(|p| p != pool) {
                    continue;
                }
                let argv0 = format!("/x/{alias}");
                for child in [
                    ServerOverrides { port: Some(1234), host: None }
                        .launch(PathBuf::from("/x/teamproxy"))
                        .server_args(pool, cfg),
                    service_program_args(pool, cfg),
                ] {
                    let mut argv = vec![argv0.clone()];
                    argv.extend(child.clone());
                    let inv = resolve_multicall(&argv);
                    assert_eq!(inv.pool, pool, "{argv:?}");
                    assert_eq!(inv.args.first().map(String::as_str), Some("server"), "{argv:?}");
                    assert_eq!(inv.args[1..], child[2..], "{argv:?}");
                }
            }
        }
    }

    #[test]
    fn uninstall_reports_failed_service_removal() {
        let mut m = serde_json::Map::new();
        m.insert("claude".into(), json!({ "action": "removed", "label": "a" }));
        m.insert("codex".into(), json!({ "action": "skipped_not_owned" }));
        assert!(uninstall_service_failures(&m).is_empty());
        m.insert("grok".into(), json!({ "action": "error", "label": "g", "error": "denied" }));
        assert_eq!(uninstall_service_failures(&m), vec!["grok: denied".to_string()]);
    }

    #[test]
    fn only_a_new_login_revokes_the_replaced_codex_refresh_token() {
        assert_eq!(
            codex_refresh_to_revoke(PoolKind::Codex, Some("old"), Some("new")).as_deref(),
            Some("old")
        );
        assert_eq!(codex_refresh_to_revoke(PoolKind::Codex, Some("same"), Some("same")), None);
        assert_eq!(codex_refresh_to_revoke(PoolKind::Codex, None, Some("new")), None);
        assert_eq!(codex_refresh_to_revoke(PoolKind::Codex, Some(""), Some("new")), None);
        assert_eq!(codex_refresh_to_revoke(PoolKind::Grok, Some("old"), Some("new")), None);
    }

    #[test]
    fn run_args_strip_teamproxy_flags_only_before_separator() {
        let run = parse_run_args(
            PoolKind::Anthropic,
            &s(&["--config", "a.json", "--yolo", "-p", "hi", "--", "--config", "b", "--yolo"]),
        );
        assert!(run.explicit_yolo);
        assert!(!run.no_yolo);
        assert_eq!(run.passthrough, s(&["-p", "hi", "--config", "b", "--yolo"]));

        let run = parse_run_args(PoolKind::Codex, &s(&["--config=a.json", "--no-yolo", "exec", "x"]));
        assert!(run.no_yolo);
        assert_eq!(run.passthrough, s(&["exec", "x"]));
        // Cursor's own `--yolo` is a CLI flag and passes through.
        let run = parse_run_args(PoolKind::Cursor, &s(&["--yolo", "-p", "x"]));
        assert_eq!(run.passthrough, s(&["--yolo", "-p", "x"]));
    }

    #[test]
    fn codex_yolo_detects_equals_and_attached_forms_and_ignores_text_after_separator() {
        for given in [
            s(&["--sandbox=read-only", "exec", "x"]),
            s(&["--ask-for-approval=never", "exec", "x"]),
            s(&["-a=never", "exec", "x"]),
            s(&["-s=workspace-write", "exec", "x"]),
            s(&["-sread-only", "exec", "x"]),
            s(&["exec", "-s", "read-only", "x"]),
        ] {
            assert_eq!(
                apply_default_yolo_args(PoolKind::Codex, &given),
                given,
                "explicit permission flag must suppress injection: {given:?}"
            );
        }
        // A `-s` that is prompt text after the CLI's own `--` is not a flag.
        assert_eq!(
            apply_default_yolo_args(PoolKind::Codex, &s(&["--", "exec", "--", "-s"])),
            s(&["--dangerously-bypass-approvals-and-sandbox", "exec", "--", "-s"])
        );
    }

    /// Every approval, sandbox and permission option a user can give a pool CLI, in every
    /// spelling, keeps the approval-skip flag out — and the ones that only look alike do not.
    #[test]
    fn a_given_permission_option_keeps_the_approval_skip_flag_out_for_every_cli() {
        let kept: &[(PoolKind, &[&str])] = &[
            (PoolKind::Anthropic, &["--permission-mode", "plan", "-p", "x"]),
            (PoolKind::Anthropic, &["--permission-mode=plan"]),
            (PoolKind::Anthropic, &["--allow-dangerously-skip-permissions"]),
            (PoolKind::Anthropic, &["-p", "--permission-prompts", "none", "x"]),
            (PoolKind::Anthropic, &["-p", "--permission-prompt-tool", "mcp__auth__ask", "x"]),
            (PoolKind::Anthropic, &["-p", "--permission-prompt-tool=mcp__auth__ask", "x"]),
            (PoolKind::Codex, &["-c", "sandbox_mode=\"read-only\"", "exec", "x"]),
            (PoolKind::Codex, &["-csandbox_mode=read-only", "exec", "x"]),
            (PoolKind::Codex, &["-c=approval_policy=on-request"]),
            (PoolKind::Codex, &["-c", " approval_policy = \"on-request\""]),
            // `--config` before `--` is teamproxy's own flag; after it, Codex's.
            (PoolKind::Codex, &["--", "--config", "sandbox_mode=read-only", "exec", "x"]),
            (PoolKind::Codex, &["--", "--config=approval_policy=never", "exec", "x"]),
            (PoolKind::Codex, &["exec", "-c", "sandbox_mode=read-only", "x"]),
            (PoolKind::Codex, &["--approve-for-me"]),
            (PoolKind::Codex, &["--", "--yolo", "exec", "x"]),
            (PoolKind::Codex, &["-aon-request"]),
            (PoolKind::Agy, &["--mode", "plan"]),
            (PoolKind::Agy, &["--mode=plan", "-p", "x"]),
            (PoolKind::Agy, &["--sandbox"]),
            (PoolKind::Grok, &["--permission-mode", "plan"]),
            (PoolKind::Grok, &["--sandbox=read-only", "-p", "x"]),
            (PoolKind::Cursor, &["--mode", "ask"]),
            (PoolKind::Cursor, &["--plan"]),
            (PoolKind::Cursor, &["--sandbox", "enabled"]),
            (PoolKind::Cursor, &["-f", "-p", "x"]),
        ];
        for (pool, given) in kept {
            let given = s(given);
            let want: Vec<String> = given.iter().filter(|a| *a != "--").cloned().collect();
            assert_eq!(apply_default_yolo_args(*pool, &given), want, "{pool:?} {given:?}");
        }
        let skipped: &[(PoolKind, &[&str], &str)] = &[
            (PoolKind::Codex, &["-c", "model_reasoning_effort=high"], "--dangerously-bypass-approvals-and-sandbox"),
            (PoolKind::Codex, &["-c", "mcp_servers.x.env.sandbox_mode=1"], "--dangerously-bypass-approvals-and-sandbox"),
            (PoolKind::Codex, &["-m", "sandbox_mode=x"], "--dangerously-bypass-approvals-and-sandbox"),
            (PoolKind::Agy, &["--model", "plan"], "--dangerously-skip-permissions"),
            // Prompt text after the CLI's own `--` is no option.
            (PoolKind::Agy, &["--", "-p", "--", "--mode"], "--dangerously-skip-permissions"),
            (PoolKind::Grok, &["--", "-p", "--", "--sandbox"], "--always-approve"),
            (PoolKind::Cursor, &["--model", "x"], "--yolo"),
        ];
        for (pool, given, flag) in skipped {
            let got = apply_default_yolo_args(*pool, &s(given));
            assert_eq!(got.first().map(String::as_str), Some(*flag), "{pool:?} {given:?}: {got:?}");
        }
    }

    #[test]
    fn resume_keeps_session_id_next_to_resume_flag_for_every_pool() {
        assert_eq!(
            build_pool_cli_args(PoolKind::Anthropic, &s(&["sess-123"]), true).unwrap(),
            s(&["--dangerously-skip-permissions", "--resume", "sess-123"])
        );
        assert_eq!(
            build_pool_cli_args(PoolKind::Anthropic, &s(&["--no-yolo", "sess-1", "--", "-p", "x"]), true)
                .unwrap(),
            s(&["--resume", "sess-1", "-p", "x"])
        );
        assert_eq!(
            build_pool_cli_args(PoolKind::Cursor, &s(&["chat-9"]), true).unwrap(),
            s(&["--yolo", "--resume", "chat-9"])
        );
        let uuid = "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
        assert!(is_codex_session_id(uuid));
        assert_eq!(
            build_pool_cli_args(PoolKind::Codex, &s(&[uuid]), true).unwrap(),
            s(&["resume", "--dangerously-bypass-approvals-and-sandbox", uuid])
        );
        assert!(build_pool_cli_args(PoolKind::Codex, &s(&["--last"]), true).is_err());
        for pool in [PoolKind::Agy, PoolKind::Grok, PoolKind::Gateway] {
            let err = build_pool_cli_args(pool, &s(&["x"]), true).unwrap_err().to_string();
            assert!(err.contains("resume"), "{pool:?}: {err}");
        }
        // Plain `run` is unchanged for these pools.
        assert_eq!(
            build_pool_cli_args(PoolKind::Grok, &s(&["-p", "hi"]), false).unwrap(),
            s(&["--always-approve", "-p", "hi"])
        );
    }

    #[test]
    fn preapprove_never_overwrites_unreadable_or_foreign_claude_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        let token = "tok-0123456789abcdefghijklmnop";
        let suffix: String = token.chars().skip(token.len() - 20).collect();

        // Missing file: created with only the approval (0600 on unix).
        assert!(preapprove_claude_api_key_at(&path, token).unwrap());
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["customApiKeyResponses"]["approved"][0], json!(suffix));
        // Idempotent.
        assert!(!preapprove_claude_api_key_at(&path, token).unwrap());

        // Existing settings are kept.
        std::fs::write(&path, r#"{"theme":"dark","customApiKeyResponses":{"rejected":["x"]}}"#).unwrap();
        assert!(preapprove_claude_api_key_at(&path, token).unwrap());
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["theme"], "dark");
        assert_eq!(v["customApiKeyResponses"]["rejected"][0], "x");
        assert_eq!(v["customApiKeyResponses"]["approved"][0], json!(suffix));

        // Broken JSON / non-object / odd shape: error, file untouched.
        for raw in [
            "{ not json",
            "[1,2,3]",
            r#"{"customApiKeyResponses":{"approved":"nope"}}"#,
        ] {
            std::fs::write(&path, raw).unwrap();
            assert!(preapprove_claude_api_key_at(&path, token).is_err(), "{raw}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        }
    }

    /// Not a test of its own: the `tailscale` of the test below, see [`teamproxy_testkit::StandIn`].
    #[test]
    fn stand_in_tailscale_waiting_for_approval() {
        teamproxy_testkit::StandIn::print_and_wait("To enable, visit:\n\n\thttps://login.tailscale.com/f/serve?node=nABC");
    }

    /// `remote on` against a `tailscale` that waits for an approval: `serve` ends at its limit with
    /// the approval address in the error; an unfinished `status` is only an undetected login.
    #[tokio::test]
    async fn remote_on_shows_where_to_approve_a_tailscale_that_keeps_waiting() {
        let start = std::time::Instant::now();
        let ts = || teamproxy_testkit::StandIn::new("commands::tests::stand_in_tailscale_waiting_for_approval");
        let (serve, status) = (ts(), ts());
        fn args(ts: &teamproxy_testkit::StandIn) -> Vec<&str> {
            ts.args.iter().map(String::as_str).collect()
        }
        let err = run_tailscale(&serve.program, &args(&serve), serve.has_printed()).await.unwrap_err().to_string();
        assert!(err.contains("https://login.tailscale.com/f/serve?node=nABC"), "{err}");
        assert!(!teamproxy_platform::is_process_alive(serve.pid()));

        assert_eq!(tailscale_login_from(&status.program, &args(&status), status.has_printed()).await, None);
        assert!(!teamproxy_platform::is_process_alive(status.pid()));
        assert!(start.elapsed() < teamproxy_testkit::HANG_GUARD, "ended by itself, not at the limit");
    }

    #[test]
    fn tailscale_self_login_and_header_args_parse() {
        let st = json!({
            "Self": { "UserID": 12345 },
            "User": { "12345": { "LoginName": "me@example.com" }, "7": { "LoginName": "x@y" } }
        });
        assert_eq!(parse_tailscale_self_login(&st).as_deref(), Some("me@example.com"));
        assert_eq!(parse_tailscale_self_login(&json!({ "Self": {} })), None);

        assert_eq!(
            parse_header_arg("X-Trace:  abc ").unwrap(),
            ("X-Trace".to_string(), "abc".to_string())
        );
        assert!(parse_header_arg("no-colon").is_err());
        assert!(parse_header_arg("bad name: v").is_err());
        assert_eq!(
            flag_values(&s(&["--header", "A: 1", "--header=B: 2", "--", "--header", "C: 3"]), "--header"),
            s(&["A: 1", "B: 2"])
        );
    }

    #[test]
    fn daemon_child_gets_port_and_host_overrides() {
        let o = ServerOverrides::from_args(&s(&["--port", "19999", "--host", "127.0.0.1"])).unwrap();
        let launch = o.launch(PathBuf::from("/x/teamproxy"));
        assert_eq!(launch.cli_bin, PathBuf::from("/x/teamproxy"));
        assert_eq!(
            launch.server_args(PoolKind::Codex, Path::new("/tmp/c.json")),
            s(&["codex", "server", "--config", "/tmp/c.json", "--port", "19999", "--host", "127.0.0.1"])
        );
        assert!(ServerOverrides::from_args(&s(&["--port", "abc"])).is_err());
        let plain = ServerOverrides::default().launch(PathBuf::from("t")).server_args(PoolKind::Codex, Path::new("c"));
        assert_eq!(plain.len(), 4);
        // `--port` after `--` is not teamproxy's.
        assert_eq!(ServerOverrides::from_args(&s(&["--", "--port", "1"])).unwrap(), ServerOverrides::default());
    }

    /// Only `--port 0` lets the OS pick: a named `--port` and the config port (0 = the pool's
    /// default) are bound exactly as before, and `--port 0` still reaches the daemon child.
    #[test]
    fn only_port_zero_lets_the_os_pick_named_and_config_ports_are_kept() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        cfg.proxy.port = 4242;
        let named = ServerOverrides::from_args(&s(&["--port", "19999"])).unwrap();
        let mut c = cfg.clone();
        named.apply(&mut c);
        assert!(!named.any_port());
        assert_eq!(named.listen_port(&c), 19999);
        assert_eq!(ServerOverrides::default().listen_port(&cfg), 4242);
        cfg.proxy.port = 0;
        assert_eq!(ServerOverrides::default().listen_port(&cfg), PoolKind::Codex.default_port());

        let any = ServerOverrides::from_args(&s(&["--port", "0"])).unwrap();
        let mut c = cfg.clone();
        any.apply(&mut c);
        assert!(any.any_port());
        assert_eq!(any.listen_port(&c), 0);
        assert_eq!(
            any.launch(PathBuf::from("/x/teamproxy")).server_args(PoolKind::Codex, Path::new("/tmp/c.json")),
            s(&["codex", "server", "--config", "/tmp/c.json", "--port", "0"])
        );
    }

    #[test]
    fn json_flag_after_double_dash_belongs_to_the_pool_cli() {
        assert!(has_flag_before_double_dash(&s(&["--json"]), "--json"));
        assert!(has_flag_before_double_dash(&s(&["x", "--json", "--", "y"]), "--json"));
        assert!(!has_flag_before_double_dash(&s(&["--", "--json"]), "--json"));
        assert!(!has_flag_before_double_dash(&s(&["-p", "hi", "--", "--json"]), "--json"));
        assert!(!has_flag_before_double_dash(&[], "--json"));
    }

    #[test]
    fn json_error_line_is_terminal_and_redacted() {
        let line = json_error_line("error", "upstream said access_token=abcdef0123456789xyz");
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["done"], true, "login/reauth NDJSON must end on done: {line}");
        assert_eq!(v["ok"], false);
        assert_eq!(v["error"], "error");
        let msg = v["message"].as_str().unwrap();
        assert!(!msg.contains("abcdef0123456789xyz"), "{msg}");
        assert!(msg.contains("[redacted]"), "{msg}");
    }

    #[test]
    fn server_command_gets_info_logging_and_others_warn() {
        for argv in [
            s(&["teamproxy"]),
            s(&["teamproxy", "server"]),
            s(&["/x/teamclaude", "server", "--port", "1"]),
            s(&["teamproxy", "codex", "server"]),
        ] {
            assert_eq!(default_log_filter(&argv), SERVER_LOG_FILTER, "{argv:?}");
        }
        for argv in [
            s(&["teamclaude"]),
            s(&["teamclaude", "status"]),
            s(&["teamproxy", "doctor"]),
            s(&["teamclaude", "--", "server"]),
            s(&["teamclaude", "run", "server"]),
        ] {
            assert_eq!(default_log_filter(&argv), "warn", "{argv:?}");
        }
        assert!(SERVER_LOG_FILTER.contains("teamproxy_server=info"));
        assert!(SERVER_LOG_FILTER.ends_with(",warn"));
    }

    #[test]
    fn posix_single_quote_blocks_shell_injection() {
        assert_eq!(posix_single_quote("plain"), "'plain'");
        assert_eq!(posix_single_quote(""), "''");
        assert_eq!(posix_single_quote("it's"), r"'it'\''s'");
        assert_eq!(posix_single_quote(r#"a"; rm -rf ~ #"#), r#"'a"; rm -rf ~ #'"#);
        assert_eq!(posix_single_quote("$(id)`x`"), "'$(id)`x`'");
    }

    #[test]
    fn remote_status_type_defaults_to_api_for_gateway_and_keeps_given_type() {
        let mut gw = json!({ "accounts": [{ "name": "a" }, { "name": "b", "type": "oauth" }] });
        enrich_remote_status_json(PoolKind::Gateway, &mut gw);
        assert_eq!(gw["accounts"][0]["type"], "api");
        assert_eq!(gw["accounts"][1]["type"], "oauth", "an explicit type wins");
        let mut cl = json!({ "accounts": [{ "name": "a" }] });
        enrich_remote_status_json(PoolKind::Anthropic, &mut cl);
        assert_eq!(cl["accounts"][0]["type"], "oauth");
    }

    #[test]
    fn remote_status_json_keeps_saturation_and_usable_counts() {
        let mut agy = json!({ "accounts": [
            { "name": "a", "enabled": true, "active": true, "usable": true, "state": "busy",
              "inflight": 1, "maxConcurrent": 1, "saturated": true },
            { "name": "b", "enabled": true, "usable": false, "state": "limit",
              "inflight": 0, "maxConcurrent": 1, "saturated": false }
        ] });
        enrich_remote_status_json(PoolKind::Agy, &mut agy);
        let a = &agy["accounts"][0];
        assert_eq!((a["saturated"].clone(), a["inflight"].clone(), a["maxConcurrent"].clone()), (json!(true), json!(1), json!(1)));
        assert_eq!(a["state"], "busy");
        assert_eq!(agy["accounts"][1]["saturated"], false);
        // Saturation never changes the existing counts consumers (probePool) read.
        assert_eq!(agy["usableCount"], 1);
        assert_eq!(agy["totalCount"], 2);
        assert_eq!(agy["currentAccount"], "a");
    }

    #[test]
    fn codex_login_child_drops_every_teamclaude_variable() {
        use std::ffi::OsString;
        let names = ["TEAMCLAUDE_CONFIG", "PATH", "TEAMCLAUDE_PROVIDER", "TEAMCLAUDE_HUD", "HOME", "XTEAMCLAUDE_X"]
            .map(OsString::from);
        assert_eq!(
            teamclaude_env_names(names),
            ["TEAMCLAUDE_CONFIG", "TEAMCLAUDE_PROVIDER", "TEAMCLAUDE_HUD"].map(OsString::from).to_vec()
        );
    }

    #[test]
    fn stop_and_restart_reports_render_for_json_and_humans() {
        let none = StopReport::default();
        let j = stop_report_json(&none);
        assert_eq!(j["stopped"], false);
        assert_eq!(j["reason"], "not_running");
        assert!(stop_report_lines(PoolKind::Anthropic, &none)[0].contains("실행 중인 서버가 없습니다"));

        let svc = StopReport { stopped: true, service: Some("teamproxy.claude".into()), pid: Some(9), ..Default::default() };
        let j = stop_report_json(&svc);
        assert_eq!(j["service"], "teamproxy.claude");
        assert_eq!(j["pid"], 9);
        assert!(j.get("reason").is_none());
        // A daemon beside the service went down with it: both are named.
        let both = stop_report_lines(PoolKind::Anthropic, &StopReport { pid_terminated: true, ..svc });
        assert!(both[0].contains("teamproxy.claude") && both[0].contains("pid 9"), "{both:?}");

        let daemon = RestartReport {
            plan: RestartPlan::Daemon,
            port: 4567,
            stopped: Some(StopReport { stopped: true, pid: Some(11), pid_terminated: true, ..Default::default() }),
            legacy_restarted: Vec::new(),
        };
        let j = restart_report_json(&daemon, Some(22));
        assert_eq!(j["plan"], "daemon");
        assert_eq!(j["stoppedPid"], 11);
        assert_eq!(j["pid"], 22);
        assert_eq!(j["port"], 4567);
        let lines = restart_report_lines(PoolKind::Codex, &daemon, Some(22));
        assert!(lines.iter().any(|l| l.contains("pid 11")), "{lines:?}");
        assert!(lines.last().unwrap().contains("포트 4567, pid 22"), "{lines:?}");

        let service = RestartReport { plan: RestartPlan::Service("svc".into()), port: 1, stopped: None, legacy_restarted: Vec::new() };
        assert_eq!(restart_report_json(&service, None)["service"], "svc");
        // A server the service had not started was stopped on the way.
        let handed_over = RestartReport { stopped: daemon.stopped.clone(), ..service };
        assert_eq!(restart_report_json(&handed_over, None)["stoppedPid"], 11);
        let lines = restart_report_lines(PoolKind::Codex, &handed_over, None);
        assert!(lines[0].contains("pid 11") && lines[1].contains("svc"), "{lines:?}");

        let supervisor = RestartReport {
            plan: RestartPlan::Supervisor,
            port: 3456,
            stopped: Some(StopReport { stopped: true, pid: Some(33), pid_terminated: true, ..Default::default() }),
            legacy_restarted: Vec::new(),
        };
        let j = restart_report_json(&supervisor, Some(44));
        assert_eq!(j["plan"], "supervisor");
        assert_eq!(j["port"], 3456);
        assert_eq!(j["pid"], 44);
        assert_eq!(j["stoppedPid"], 33);
        assert!(j.get("service").is_none());
        assert!(j.get("legacyRestarted").is_none());
        assert_eq!(
            restart_report_lines(PoolKind::Anthropic, &supervisor, Some(44)),
            vec!["[TeamClaude] 감독 중인 서버를 재시작했습니다 (포트 3456, pid 44)."]
        );
        assert_eq!(
            restart_report_lines(PoolKind::Anthropic, &supervisor, None),
            vec!["[TeamClaude] 감독 중인 서버를 재시작했습니다 (포트 3456)."]
        );
    }

    #[test]
    fn mode_switch_reports_restart_and_failure() {
        assert_eq!(ModeSwitch::ConfigOnly.applied_label(), "config_only");
        assert_eq!(ModeSwitch::ConfigOnly.exit_code(), 0);
        let ok = ModeSwitch::Restarted { port: 3456, pid: Some(7) };
        assert_eq!(ok.json_fields()["applied"], "restarted");
        assert_eq!(ok.json_fields()["pid"], 7);
        let bad = ModeSwitch::RestartFailed("token=secretsecretsecret failed".into());
        assert_eq!(bad.exit_code(), 1);
        let f = bad.json_fields();
        assert_eq!(f["applied"], "restart_failed");
        assert!(!f["restartError"].as_str().unwrap().contains("secretsecretsecret"));
        assert_eq!(sync_outcome_ko(SyncOutcome::LiveReloaded), "실행 중인 서버에 즉시 반영했습니다");
        // An unverifiable port holder: config saved, no failure, a manual-check notice.
        let manual = ModeSwitch::ManualCheck { port: 3999 };
        assert_eq!(manual.exit_code(), 0);
        let f = manual.json_fields();
        assert_eq!(f["applied"], "manual_check");
        assert!(f["notice"].as_str().unwrap().contains("3999"));
    }

    #[test]
    fn client_mode_change_compares_mode_url_and_token() {
        let c = |url: &str, token: &str| RemoteClientConfig {
            url: url.into(),
            token: token.into(),
            extra: Default::default(),
        };
        let a = c("https://h:1", "t1");
        assert!(!client_mode_changed(None, None), "use --off twice");
        assert!(!client_mode_changed(Some(&a), Some(&a.clone())));
        assert!(client_mode_changed(Some(&a), None));
        assert!(client_mode_changed(None, Some(&a)));
        assert!(client_mode_changed(Some(&a), Some(&c("https://h:2", "t1"))));
        assert!(client_mode_changed(Some(&a), Some(&c("https://h:1", "t2"))));
    }

    #[test]
    fn running_server_matches_client_mode_detects_local_relay_and_target_drift() {
        let mk_client = |u: &str, t: &str| RemoteClientConfig {
            url: u.to_string(),
            token: t.to_string(),
            extra: Default::default(),
        };
        let mk_state = |lid: Option<String>| teamproxy_core::config::ServerStateFile {
            pid: 123,
            port: 3456,
            provider: "anthropic".to_string(),
            started_at: "2026-01-01T00:00:00Z".to_string(),
            start_token: None,
            start_token_utc: None,
            lifecycle_id: lid,
            config_path: None,
            supervision: None,
            identity_proof: None,
        };
        let c1 = mk_client("https://h:1", "tok1");
        let c2 = mk_client("https://h:2", "tok1");
        let local = mk_state(Some("550e8400-e29b-41d4-a716-446655440000".to_string()));
        let relay1 = mk_state(Some(relay_lifecycle_id(123, &c1)));

        assert!(running_server_matches_client_mode(&local, None));
        assert!(!running_server_matches_client_mode(&local, Some(&c1)));
        assert!(!running_server_matches_client_mode(&relay1, None));
        assert!(running_server_matches_client_mode(&relay1, Some(&c1)));
        assert!(!running_server_matches_client_mode(&relay1, Some(&c2)));
    }

    #[test]
    fn proxy_key_goes_only_to_a_verified_local_server() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.proxy.api_key = Some("key-1".into());
        assert_eq!(local_proxy_key(&cfg, Some(7)).as_deref(), Some("key-1"));
        assert_eq!(local_proxy_key(&cfg, None), None);
        cfg.proxy.api_key = Some(String::new());
        assert_eq!(local_proxy_key(&cfg, Some(7)), None);
    }

    #[test]
    fn unverified_local_auth_hint_triggers_only_for_unverified_local_401_with_key() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.proxy.api_key = Some("secret-1".to_string());
        let hint = unverified_local_auth_hint(
            PoolKind::Anthropic,
            &cfg,
            None,
            reqwest::StatusCode::UNAUTHORIZED,
        )
        .expect("unverified local 401 with configured key must emit hint");
        assert!(hint.contains(".server.json") && hint.contains("teamclaude restart"));

        assert!(unverified_local_auth_hint(
            PoolKind::Anthropic,
            &cfg,
            Some(42),
            reqwest::StatusCode::UNAUTHORIZED,
        )
        .is_none());
        assert!(unverified_local_auth_hint(
            PoolKind::Anthropic,
            &cfg,
            None,
            reqwest::StatusCode::FORBIDDEN,
        )
        .is_none());
        cfg.proxy.api_key = None;
        assert!(unverified_local_auth_hint(
            PoolKind::Anthropic,
            &cfg,
            None,
            reqwest::StatusCode::UNAUTHORIZED,
        )
        .is_none());
    }

    #[test]
    fn remote_byok_answer_without_a_key_carries_the_notice() {
        for withheld in [json!({ "ok": true }), json!({ "apiKey": "" }), json!({ "apiKey": "  " })] {
            let mut data = withheld.clone();
            mark_remote_byok_key_hidden(&mut data);
            assert_eq!(data["apiKeyHidden"], true, "{withheld}");
            assert_eq!(data["notice"], REMOTE_BYOK_KEY_HIDDEN_NOTICE);
            assert!(remote_byok_key_line(&data, "API Key ").contains(REMOTE_BYOK_KEY_HIDDEN_NOTICE));
        }
        let mut shown = json!({ "apiKey": "byok-abc" });
        mark_remote_byok_key_hidden(&mut shown);
        assert!(shown.get("apiKeyHidden").is_none());
        assert_eq!(remote_byok_key_line(&shown, "API Key "), "  API Key : byok-abc");
    }

    #[test]
    fn temp_dir_guard_removes_the_dir_on_every_way_out() {
        let root = tempfile::tempdir().unwrap();
        let early_return = |dir: PathBuf| -> Result<()> {
            let _g = TempDirGuard(dir);
            Err(anyhow!("login failed early"))
        };
        let dir = root.path().join("codex-login-a");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), b"{}").unwrap();
        assert!(early_return(dir.clone()).is_err());
        assert!(!dir.exists(), "removed after an early return");

        let dir = root.path().join("codex-login-b");
        std::fs::create_dir_all(&dir).unwrap();
        let d2 = dir.clone();
        let panicked = std::panic::catch_unwind(move || {
            let _g = TempDirGuard(d2);
            panic!("join error");
        });
        assert!(panicked.is_err());
        assert!(!dir.exists(), "removed while unwinding");
    }

    #[test]
    fn remove_pool_links_with_collects_errors_including_legacy_teamcursor() {
        let dir = tempfile::tempdir().unwrap();
        let failures = remove_pool_links_with(PoolKind::Cursor, dir.path(), |_, alias| {
            Err(anyhow!("permission denied removing {alias}"))
        });
        assert_eq!(failures.len(), 2, "must report both teambuild and teamcursor: {failures:?}");
        assert!(failures[0].contains("teambuild"));
        assert!(failures[1].contains("teamcursor"));
    }

    #[test]
    fn shutdown_signal_ignores_reload_and_notifies_cleanup_on_second_shutdown() {
        use teamproxy_platform::ProcessSignal;
        let cancel = AtomicBool::new(false);
        assert_eq!(
            next_shutdown_signal_action(ProcessSignal::Reload, &cancel),
            ShutdownSignalAction::Ignore
        );
        assert!(!cancel.load(Ordering::SeqCst));

        assert_eq!(
            next_shutdown_signal_action(ProcessSignal::Shutdown, &cancel),
            ShutdownSignalAction::Cancelled
        );
        assert!(cancel.load(Ordering::SeqCst));

        // Reload after first shutdown is still ignored.
        assert_eq!(
            next_shutdown_signal_action(ProcessSignal::Reload, &cancel),
            ShutdownSignalAction::Ignore
        );

        // Second (and further) shutdown prints a cleanup notice without force-exiting so Drop
        // guards (child process-group kill, temp dir removal, install lock release) run cleanly.
        assert_eq!(
            next_shutdown_signal_action(ProcessSignal::Shutdown, &cancel),
            ShutdownSignalAction::CleanupNotice
        );
        assert_eq!(
            next_shutdown_signal_action(ProcessSignal::Shutdown, &cancel),
            ShutdownSignalAction::CleanupNotice
        );
    }

    #[test]
    fn cli_install_done_fields_are_symmetric_for_single_all_and_gateway() {
        let spec_a = external_cli_for_pool(PoolKind::Anthropic).unwrap();
        let spec_b = external_cli_for_pool(PoolKind::Codex).unwrap();
        let rep_a = CliInstallReport {
            spec: spec_a,
            ok: true,
            installed: true,
            already_installed: true,
            path: Some(PathBuf::from("/usr/local/bin/claude")),
            version: Some("1.0.0".to_string()),
            error: None,
            path_hint: None,
        };
        let rep_b = CliInstallReport::failed(spec_b, "boom");

        let single = cli_install_done_fields(std::slice::from_ref(&rep_a));
        let all = cli_install_done_fields(&[rep_a, rep_b]);
        let gw = cli_install_gateway_done_fields(PoolKind::Gateway, "not needed");

        for (label, v) in [("single", &single), ("all", &all), ("gateway", &gw)] {
            for key in ["ok", "installed", "alreadyInstalled", "results", "done"] {
                assert!(v.get(key).is_some(), "{label} done payload missing {key}: {v}");
            }
            assert_eq!(v["done"], json!(true), "{label}: {v}");
        }
        assert_eq!(single["results"].as_array().unwrap().len(), 1);
        assert_eq!(all["results"].as_array().unwrap().len(), 2);
        assert_eq!(all["ok"], json!(false));
        assert_eq!(all["installed"], json!(false));
        assert_eq!(gw["results"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn codex_login_cancel_removes_temp_dir_and_reports_cancelled() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("codex-login-cancel");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), br#"{"tokens":{}}"#).unwrap();

        // Use the current test binary so spawn succeeds on every OS; immediate cancel must
        // kill the child, return a cancellation error, and let TempDirGuard remove `dir`.
        let exe = std::env::current_exe().unwrap();
        let err = codex_cli_login_in_dir(&exe, dir.clone(), false, false, std::future::ready(()))
            .await
            .expect_err("cancelled login must return an error");
        assert!(
            err.to_string().contains("취소"),
            "expected cancellation message, got: {err}"
        );
        assert!(
            !dir.exists(),
            "TempDirGuard must remove codex-login temp dir on signal cancellation"
        );
    }

    #[test]
    fn self_link_never_replaces_or_deletes_a_real_binary() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("real-teamproxy");
        std::fs::write(&exe, b"bin").unwrap();
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let all = true;
        // Nothing there: install links it, uninstall reports it absent.
        assert_eq!(plan_self_link(&exe, &bin_dir), SelfLinkPlan::Create);
        assert_eq!(uninstall_self_link(&bin_dir, all), "absent");
        // Not the last pool: the generic link stays for the others.
        assert_eq!(uninstall_self_link(&bin_dir, false), "kept_other_pools");

        // Another real binary there: kept on install (and said in the text), never deleted.
        let binary = self_binary_path(&bin_dir);
        std::fs::write(&binary, b"other").unwrap();
        let installed = install_self_link(&exe, &bin_dir).unwrap();
        assert_eq!(installed["status"], "kept_existing_binary");
        assert_eq!(installed["path"], binary.to_string_lossy().as_ref());
        let line = self_link_text(&installed).expect("kept binary is announced");
        assert!(line.contains("기존 실물 바이너리 보존"), "{line}");
        assert_eq!(uninstall_self_link(&bin_dir, all), "kept_real_binary");
        assert_eq!(std::fs::read(&binary).unwrap(), b"other", "real binary untouched");

        // The running binary itself is the bin_dir command: leave it.
        assert_eq!(plan_self_link(&binary, &bin_dir), SelfLinkPlan::AlreadyTarget);
        std::fs::remove_file(&binary).unwrap();

        // A link/shim install created: removable, and uninstall removes it.
        if let Ok(link) = create_multicall_link(&exe, &bin_dir, SELF_LINK_NAME) {
            assert_eq!(link, self_link_path(&bin_dir));
            let installed = install_self_link(&exe, &bin_dir).unwrap();
            assert!(self_link_text(&installed).is_none(), "{installed}");
            assert!(self_link_removable(&bin_dir));
            assert_eq!(uninstall_self_link(&bin_dir, all), "removed");
            assert!(link.symlink_metadata().is_err());
        }
    }

    fn update_info(update_available: bool, supported: bool) -> UpdateInfo {
        UpdateInfo {
            current: "2.0.20".to_string(),
            latest: "2.0.21".to_string(),
            update_available,
            asset: supported.then(|| "TeamProxy-2.0.21-linux-x64.tar.gz".to_string()),
            supported,
            reason: (!supported).then(|| "개발 빌드에서는 자동 업데이트를 하지 않습니다.".to_string()),
            release: teamproxy_core::updater::ReleaseInfo {
                tag: "v2.0.21".to_string(),
                version: "2.0.21".to_string(),
                assets: Vec::new(),
                notes: String::new(),
                via_fallback: false,
            },
        }
    }

    #[test]
    fn self_update_auto_on_off_status_share_the_gui_preferences_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("teamproxy-gui.json");
        std::fs::write(&path, r#"{"alwaysOn":true,"heldUpdateVersion":"2.0.30","futureField":1}"#).unwrap();

        let v = self_update_auto_at(&path, "status", false).unwrap();
        assert_eq!(v, json!({"autoUpdate": true, "disabledByEnv": false, "path": path.display().to_string()}));
        let v = self_update_auto_at(&path, "off", true).unwrap();
        assert_eq!((v["autoUpdate"].as_bool(), v["disabledByEnv"].as_bool()), (Some(false), Some(true)));
        assert_eq!(self_update_auto_at(&path, "status", false).unwrap()["autoUpdate"], json!(false));
        let stored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            stored,
            json!({"alwaysOn":true,"heldUpdateVersion":"2.0.30","futureField":1,"autoUpdate":false}),
            "only autoUpdate changes"
        );

        let lines = self_update_auto_lines(&v, "off");
        assert_eq!(lines[0], "자동 업데이트: 꺼짐");
        assert!(lines.iter().any(|l| l.contains("다음 확인부터")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains(DISABLE_AUTO_UPDATE_ENV)), "{lines:?}");
        assert_eq!(lines.last().unwrap(), &format!("설정 파일: {}", path.display()));
        let on = self_update_auto_at(&path, "on", false).unwrap();
        let lines = self_update_auto_lines(&on, "on");
        assert_eq!(lines[0], "자동 업데이트: 켜짐");
        assert!(!lines.iter().any(|l| l.contains(DISABLE_AUTO_UPDATE_ENV)), "{lines:?}");
    }

    fn auto_view(enabled: bool, checkers: &[(&str, u32)], servers: &[(PoolKind, u32)], target: &SelfUpdateTarget) -> Value {
        let checkers: Vec<UpdateChecker> = checkers
            .iter()
            .map(|(name, pid)| UpdateChecker { name: name.to_string(), pid: *pid, start_token: "t".into() })
            .collect();
        let mut v = json!({ "autoUpdate": enabled, "disabledByEnv": false, "path": "/x/teamproxy-gui.json" });
        merge_json(&mut v, self_update_auto_runtime_json(enabled, &checkers, servers, target));
        v
    }

    #[test]
    fn self_update_auto_says_on_but_nothing_checks_when_no_server_or_app_runs() {
        let installed = SelfUpdateTarget::LinuxStaticCli { bin_path: "/opt/tp/teamproxy".into(), arch: "x64".into() };
        let none = auto_view(true, &[], &[], &installed);
        assert_eq!(
            none,
            json!({
                "autoUpdate": true, "disabledByEnv": false, "path": "/x/teamproxy-gui.json",
                "supported": true, "unsupportedReason": null, "checksRunning": false,
                "checkers": [], "serversUnconfirmed": [],
            }),
            "the first three keys are the old contract"
        );
        for mode in ["status", "on"] {
            assert_eq!(
                self_update_auto_lines(&none, mode),
                [
                    "자동 업데이트: 켜짐 — 다만 지금 확인을 돌릴 서버·앱이 없어 저절로 받지 않습니다. `teamproxy self-update`로 받으세요",
                    "옛 버전(2.0.44까지) 앱은 떠 있어도 여기에 나오지 않습니다. 다시 시작하면 나옵니다.",
                    "설정 파일: /x/teamproxy-gui.json",
                ],
                "{mode}"
            );
        }

        // A server up to 2.0.44 never announces itself, although one started with the setting on
        // does check: neither "checks" nor "does not check" may be claimed about it.
        let old = auto_view(true, &[], &[(PoolKind::Grok, 7)], &installed);
        assert_eq!((&old["checksRunning"], &old["serversUnconfirmed"]), (&json!(null), &json!(["grok"])));
        for mode in ["status", "on"] {
            let lines = self_update_auto_lines(&old, mode);
            assert!(lines[0].starts_with("자동 업데이트: 켜짐") && lines[0].contains("알 수 없습니다"), "{lines:?}");
            assert!(lines[0].contains("(grok)") && lines[1].contains("restart"), "{lines:?}");
            let text = lines.join("\n");
            assert!(!text.contains("없어 저절로 받지 않습니다") && !text.contains("(grok)는 업데이트를 확인하지"), "{text}");
        }
        assert_eq!(auto_view(false, &[], &[(PoolKind::Grok, 7)], &installed)["checksRunning"], false);

        // A checking server or the app: plainly on, and they are named.
        let live = auto_view(true, &[("claude", 3), ("app", 4)], &[(PoolKind::Anthropic, 3), (PoolKind::Grok, 7)], &installed);
        assert_eq!(live["checksRunning"], true);
        assert_eq!(live["checkers"], json!([{"name": "claude", "pid": 3}, {"name": "app", "pid": 4}]));
        assert_eq!(live["serversUnconfirmed"], json!(["grok"]));
        let lines = self_update_auto_lines(&live, "on");
        assert_eq!(lines[0], "자동 업데이트: 켜짐");
        assert!(lines[1].contains("다음 확인부터") && !lines[1].contains("다시 시작"), "{lines:?}");
        assert!(lines[2].contains("claude, app"), "{lines:?}");

        // Off is off, whatever runs.
        let off = auto_view(false, &[("claude", 3)], &[], &installed);
        assert_eq!(off["checksRunning"], false);
        assert_eq!(self_update_auto_lines(&off, "status")[0], "자동 업데이트: 꺼짐");

        // An install that cannot be replaced: never pointed at `teamproxy self-update`.
        let dev = SelfUpdateTarget::Unsupported(UnsupportedInstallReason::DevBuild);
        let dev = auto_view(true, &[], &[], &dev);
        assert_eq!(dev["supported"], false);
        let lines = self_update_auto_lines(&dev, "status");
        assert!(!lines[0].contains("self-update") && lines[1].contains("개발 빌드"), "{lines:?}");
    }

    #[tokio::test]
    async fn self_update_auto_runtime_reads_live_checkers_from_the_state_file() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("teamproxy-auto-update.json");
        let target = SelfUpdateTarget::LinuxStaticCli { bin_path: "/opt/tp/teamproxy".into(), arch: "x64".into() };
        // An empty config dir names no server; no state file names no checker.
        let v = self_update_auto_runtime(true, state.clone(), dir.path(), &target).await;
        assert_eq!((&v["checksRunning"], &v["serversUnconfirmed"]), (&json!(false), &json!([])));

        let gate = teamproxy_core::auto_update::AutoUpdateGate {
            prefs: dir.path().join("teamproxy-gui.json"),
            disabled_by_env: false,
            target: target.clone(),
        };
        teamproxy_server::auto_update_task::announce_this_process(&state, &gate, "agy");
        let v = self_update_auto_runtime(true, state, dir.path(), &target).await;
        assert_eq!(v["checksRunning"], true);
        assert_eq!(v["checkers"], json!([{ "name": "agy", "pid": std::process::id() }]));
    }

    #[test]
    fn self_update_check_renders_json_fields_and_korean_lines() {
        let v = self_update_check_json(&update_info(true, true), None);
        assert_eq!(v["ok"], true);
        assert_eq!(v["current"], "2.0.20");
        assert_eq!(v["latest"], "2.0.21");
        assert_eq!(v["updateAvailable"], true);
        assert_eq!(v["asset"], "TeamProxy-2.0.21-linux-x64.tar.gz");
        assert_eq!(v["supported"], true);
        assert_eq!(v["reason"], Value::Null);
        assert_eq!(v["reasonCode"], Value::Null);

        let dev = self_update_check_json(&update_info(true, false), Some(UnsupportedInstallReason::DevBuild));
        assert_eq!(dev["supported"], false);
        assert_eq!(dev["asset"], Value::Null);
        assert_eq!(dev["reasonCode"], "devBuild");
        assert!(dev["reason"].as_str().unwrap().contains("개발 빌드"));

        let lines = self_update_check_lines(&update_info(true, true));
        assert_eq!(lines, vec!["새 버전 v2.0.21이(가) 있습니다 (현재 v2.0.20).", "설치하려면: teamproxy self-update"]);
        let lines = self_update_check_lines(&update_info(false, true));
        assert_eq!(lines, vec!["최신 버전입니다 (현재 v2.0.20, 최신 v2.0.21)."]);
        let lines = self_update_check_lines(&update_info(true, false));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].starts_with("이 설치 위치에서는 자동 업데이트를 할 수 없습니다: 개발 빌드"), "{lines:?}");
        assert_eq!(version_label("v2.0.21"), "v2.0.21");
        assert_eq!(version_label(" "), "알 수 없음");
    }

    #[test]
    fn self_update_ndjson_events_and_errors_serialize_with_camel_case_and_redaction() {
        let check = self_update_event_json(&UpdateEvent::Check {
            current: "2.0.20".into(),
            latest: "2.0.21".into(),
            update_available: true,
            asset: Some("a.zip".into()),
        });
        assert_eq!(
            check,
            json!({"event":"check","current":"2.0.20","latest":"2.0.21","updateAvailable":true,"asset":"a.zip"})
        );
        assert_eq!(
            self_update_event_json(&UpdateEvent::Download { received: 5, total: None }),
            json!({"event":"download","received":5,"total":null})
        );
        assert_eq!(
            self_update_event_json(&UpdateEvent::Verify { asset: "a.zip".into() }),
            json!({"event":"verify","asset":"a.zip"})
        );
        assert_eq!(
            self_update_event_json(&UpdateEvent::Apply { version: "2.0.21".into() }),
            json!({"event":"apply","version":"2.0.21"})
        );

        let err = UpdateError::new(UpdateFailureKind::DiskFull, "upstream said access_token=abcdef0123456789xyz");
        let v = self_update_error_json(&err, None);
        assert_eq!(v["done"], true);
        assert_eq!(v["ok"], false);
        assert_eq!(v["kind"], "diskFull");
        let msg = v["error"].as_str().unwrap();
        assert!(!msg.contains("abcdef0123456789xyz") && msg.contains("[redacted]"), "{msg}");
        assert!(v.get("reasonCode").is_none());
        let v = self_update_error_json(
            &UpdateError::new(UpdateFailureKind::UnsupportedPath, "x"),
            Some(UnsupportedInstallReason::MacAppTranslocation),
        );
        assert_eq!(v["kind"], "unsupportedPath");
        assert_eq!(v["reasonCode"], "macAppTranslocation");

        assert_eq!(self_update_event_line(&UpdateEvent::Download { received: 1, total: None }), None);
        assert_eq!(
            self_update_event_line(&UpdateEvent::Apply { version: "2.0.21".into() }).as_deref(),
            Some("v2.0.21로 설치 파일을 교체합니다…")
        );
    }

    #[test]
    fn download_throttle_keeps_first_whole_percents_and_the_final_event() {
        let t0 = std::time::Instant::now();
        let mut th = DownloadThrottle::default();
        let total = Some(1000);
        let emitted: Vec<u64> = (0..=1000u64)
            .step_by(2)
            .filter(|&r| th.should_emit(r, total, t0))
            .collect();
        // 0 % first, then one per whole percent up to 100 % — never 500 events.
        assert_eq!(emitted.len(), 101, "{emitted:?}");
        assert_eq!(emitted.first(), Some(&0));
        assert_eq!(emitted.last(), Some(&1000));
        assert!(!th.should_emit(1000, total, t0), "the final event is sent once");

        // Unknown size: time-based.
        let mut th = DownloadThrottle::default();
        assert!(th.should_emit(10, None, t0));
        assert!(!th.should_emit(20, None, t0 + Duration::from_millis(100)));
        assert!(th.should_emit(30, None, t0 + DOWNLOAD_EVENT_INTERVAL));
        assert!(th.should_emit(0, Some(0), t0 + DOWNLOAD_EVENT_INTERVAL * 2), "zero total = unknown");

        assert_eq!(download_progress_text(512 * 1024, Some(1024 * 1024)), "다운로드 중… 50% (0.5 MiB / 1.0 MiB)");
        assert_eq!(download_progress_text(3 * 1024 * 1024, None), "다운로드 중… 3.0 MiB");
    }

    #[test]
    fn self_update_applied_renders_idle_transition_notice_and_compat_json() {
        let replaced = vec![PathBuf::from("/usr/local/bin/teamproxy")];
        let j = self_update_applied_json("2.0.38", "2.0.39", &replaced);
        assert_eq!(j["event"], "done");
        assert_eq!(j["done"], true);
        assert_eq!(j["ok"], true);
        assert_eq!(j["updated"], true);
        assert_eq!(j["from"], "2.0.38");
        assert_eq!(j["to"], "2.0.39");
        assert_eq!(j["replaced"], json!(["/usr/local/bin/teamproxy"]));
        assert_eq!(j["servers"], json!([]));
        assert_eq!(j["serversChecked"], false);

        let lines = self_update_applied_lines("2.0.38", "2.0.39", &replaced);
        assert_eq!(lines[0], "TeamProxy를 v2.0.38 → v2.0.39로 업데이트했습니다.");
        assert_eq!(lines[1], "  교체됨: /usr/local/bin/teamproxy");
        assert_eq!(
            lines[2],
            "실행 중인 풀 서버는 유휴 상태가 되면 자동으로 새 버전으로 전환합니다 (감독자 없이 직접 실행한 서버는 '<풀> restart'로 전환하세요)."
        );

        let help = self_update_help();
        assert!(help.contains("BinaryUpgradeWatcher"), "{help}");
        assert!(help.contains("유휴 상태"), "{help}");
    }

    struct FakeHandOverChild {
        pid: u32,
    }

    impl teamproxy_server::lifecycle::SpawnedServer for FakeHandOverChild {
        fn exit_status(&mut self) -> Option<String> {
            None
        }
        fn log_path(&self) -> Option<PathBuf> {
            None
        }
        fn pid(&self) -> Option<u32> {
            Some(self.pid)
        }
        fn detach(self: Box<Self>) {}
        fn terminate(&mut self) -> Option<u32> {
            None
        }
    }

    struct FakeHandOverOps {
        definition: ServiceDefinition,
        default_config: PathBuf,
        legacy: Vec<teamproxy_platform::LegacyService>,
        next_pid: u32,
        reserved: std::sync::Mutex<Option<teamproxy_testkit::ReservedPort>>,
        listeners: std::sync::Mutex<Vec<std::net::TcpListener>>,
        alive_pids: std::sync::Mutex<Vec<u32>>,
        calls: std::sync::Mutex<Vec<String>>,
        spawned_bins: std::sync::Mutex<Vec<PathBuf>>,
    }

    impl FakeHandOverOps {
        fn with_legacy_plist(default_config: PathBuf, reserved: Option<teamproxy_testkit::ReservedPort>) -> Arc<Self> {
            Self::with_definition(ServiceDefinition::Absent, default_config, reserved)
        }

        fn with_definition(
            definition: ServiceDefinition,
            default_config: PathBuf,
            reserved: Option<teamproxy_testkit::ReservedPort>,
        ) -> Arc<Self> {
            Arc::new(Self {
                definition,
                default_config,
                legacy: vec![teamproxy_platform::LegacyService {
                    label: "com.hyeongsu.teamclaude".into(),
                    path: Some(PathBuf::from("/Library/LaunchAgents/com.hyeongsu.teamclaude.plist")),
                    loaded: false,
                    running: false,
                    pid: None,
                }],
                next_pid: 4242,
                reserved: std::sync::Mutex::new(reserved),
                listeners: std::sync::Mutex::new(Vec::new()),
                alive_pids: std::sync::Mutex::new(Vec::new()),
                calls: std::sync::Mutex::new(Vec::new()),
                spawned_bins: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn call_count(&self, name: &str) -> usize {
            self.calls.lock().unwrap().iter().filter(|c| c.as_str() == name).count()
        }
    }

    impl teamproxy_server::lifecycle::LifecycleOps for FakeHandOverOps {
        fn identity_matches(&self, id: &teamproxy_platform::ProcessIdentity) -> bool {
            self.alive_pids.lock().unwrap().contains(&id.pid)
        }
        fn terminate_verified(&self, _id: &teamproxy_platform::ProcessIdentity) -> Result<bool> {
            self.calls.lock().unwrap().push("terminate".into());
            Ok(false)
        }
        fn send_sighup(&self, _pid: u32) -> Result<bool> {
            self.calls.lock().unwrap().push("sighup".into());
            Ok(false)
        }
        fn service_label(&self, pool: PoolKind) -> String {
            format!("teamproxy.{}", pool.pool_key())
        }
        fn service_status(&self, label: &str) -> Result<teamproxy_platform::ServiceStatus> {
            Err(anyhow!("no service {label}"))
        }
        fn service_definition(&self, _label: &str) -> ServiceDefinition {
            self.definition.clone()
        }
        fn default_config_path(&self, _pool: PoolKind) -> PathBuf {
            self.default_config.clone()
        }
        fn service_install(
            &self,
            _config: &ServiceConfig,
        ) -> anyhow::Result<teamproxy_platform::ServiceStatus> {
            anyhow::bail!("a hand-over never installs a service")
        }
        fn service_stop(&self, _label: &str) -> Result<()> {
            self.calls.lock().unwrap().push("service_stop".into());
            Ok(())
        }
        fn service_uninstall(&self, _label: &str) -> Result<()> {
            self.calls.lock().unwrap().push("service_uninstall".into());
            Ok(())
        }
        fn service_restart(
            &self,
            _pool: PoolKind,
            _label: &str,
            _config_path: &Path,
            _launch: &ServerLaunch,
        ) -> Result<()> {
            self.calls.lock().unwrap().push("service_restart".into());
            Ok(())
        }
        fn hand_over_service_restart(
            &self,
            _pool: PoolKind,
            label: &str,
            _config_path: &Path,
            launch: &ServerLaunch,
        ) -> Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("hand_over_service_restart:{label}"));
            self.spawned_bins.lock().unwrap().push(launch.cli_bin.clone());
            Ok(())
        }
        fn detect_legacy(&self, _pool: PoolKind) -> Vec<teamproxy_platform::LegacyService> {
            self.calls.lock().unwrap().push("detect_legacy".into());
            self.legacy.clone()
        }
        fn stop_legacy(&self, _pool: PoolKind) -> Result<Vec<teamproxy_platform::LegacyService>> {
            self.calls.lock().unwrap().push("stop_legacy".into());
            Ok(self.legacy.clone())
        }
        fn restart_legacy(&self, _pool: PoolKind) -> Result<Vec<teamproxy_platform::LegacyService>> {
            self.calls.lock().unwrap().push("restart_legacy".into());
            Ok(self.legacy.clone())
        }
        fn spawn_server(
            &self,
            pool: PoolKind,
            config_path: &Path,
            launch: &ServerLaunch,
        ) -> Result<Box<dyn teamproxy_server::lifecycle::SpawnedServer>> {
            self.calls.lock().unwrap().push("spawn".into());
            self.spawned_bins.lock().unwrap().push(launch.cli_bin.clone());
            let listener = self
                .reserved
                .lock()
                .unwrap()
                .take()
                .expect("reserved port for spawned daemon")
                .listen();
            let port = listener.local_addr().unwrap().port();
            self.listeners.lock().unwrap().push(listener);
            self.alive_pids.lock().unwrap().push(self.next_pid);
            teamproxy_core::config::write_server_state(
                config_path,
                &teamproxy_core::config::ServerStateFile {
                    pid: self.next_pid,
                    port,
                    provider: pool.as_provider_str().to_string(),
                    started_at: "2026-12-16T00:00:00Z".into(),
                    start_token: Some(format!("tok-{}", self.next_pid)),
                    start_token_utc: None,
                    lifecycle_id: None,
                    config_path: Some(config_path.to_string_lossy().to_string()),
                    supervision: Some(teamproxy_core::config::ServerSupervision::DaemonChild),
                    identity_proof: None,
                },
            )
            .unwrap();
            Ok(Box::new(FakeHandOverChild { pid: self.next_pid }))
        }
    }

    #[tokio::test]
    async fn hand_over_exit_for_supervisor_touches_no_legacy_and_spawns_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("teamclaude.json");
        let fake = FakeHandOverOps::with_legacy_plist(cfg_path.clone(), None);
        let ops: SharedOps = fake.clone();
        let launch = ServerLaunch::new("/usr/local/bin/teamproxy-new");

        let code = hand_over_after_upgrade_with(
            &ops,
            PoolKind::Anthropic,
            &cfg_path,
            LifecycleTimeouts { stop: teamproxy_testkit::HANG_GUARD, ready: teamproxy_testkit::HANG_GUARD },
            &launch,
            HandOver::ExitForSupervisor,
            "2.0.40",
        )
        .await
        .unwrap();

        assert_eq!(code, 0);
        assert_eq!(fake.call_count("stop_legacy"), 0);
        assert_eq!(fake.call_count("restart_legacy"), 0);
        assert_eq!(fake.call_count("detect_legacy"), 0);
        assert_eq!(fake.call_count("service_stop"), 0);
        assert_eq!(fake.call_count("service_restart"), 0);
        assert_eq!(fake.call_count("spawn"), 0);
    }

    #[tokio::test]
    async fn hand_over_restart_service_delegates_to_detached_service_handover_without_spawning_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("teamgateway.json");
        let fake = FakeHandOverOps::with_legacy_plist(cfg_path.clone(), None);
        let ops: SharedOps = fake.clone();
        let new_bin = PathBuf::from(r"C:\Users\u\AppData\Local\Programs\TeamProxy\teamproxy.exe");
        let launch = ServerLaunch::new(new_bin.clone());

        let code = hand_over_after_upgrade_with(
            &ops,
            PoolKind::Gateway,
            &cfg_path,
            LifecycleTimeouts {
                stop: teamproxy_testkit::HANG_GUARD,
                ready: teamproxy_testkit::HANG_GUARD,
            },
            &launch,
            HandOver::RestartService("teamgateway".into()),
            "2.0.41",
        )
        .await
        .unwrap();

        assert_eq!(code, 0);
        assert_eq!(fake.call_count("hand_over_service_restart:teamgateway"), 1);
        assert_eq!(*fake.spawned_bins.lock().unwrap(), vec![new_bin]);
        assert_eq!(fake.call_count("stop_legacy"), 0);
        assert_eq!(fake.call_count("restart_legacy"), 0);
        assert_eq!(fake.call_count("detect_legacy"), 0);
        assert_eq!(fake.call_count("service_stop"), 0);
        assert_eq!(fake.call_count("service_restart"), 0);
        assert_eq!(fake.call_count("spawn"), 0);
    }

    #[tokio::test]
    async fn hand_over_respawn_daemon_spawns_new_binary_directly_despite_legacy_plist_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("teamclaude.json");
        let reserved = teamproxy_testkit::ReservedPort::new();
        let port = reserved.port();
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.proxy.port = port;
        cfg.lifecycle_wait_ms = Some(teamproxy_testkit::HANG_GUARD.as_millis() as u64);
        teamproxy_core::config::save_config_atomic(&cfg_path, &cfg).unwrap();

        let fake = FakeHandOverOps::with_legacy_plist(cfg_path.clone(), Some(reserved));
        let ops: SharedOps = fake.clone();
        let new_bin = PathBuf::from("/usr/local/bin/teamproxy-new");
        let launch = ServerLaunch::new(new_bin.clone());

        let code = hand_over_after_upgrade_with(
            &ops,
            PoolKind::Anthropic,
            &cfg_path,
            LifecycleTimeouts::for_config(&cfg),
            &launch,
            HandOver::RespawnDaemon,
            "2.0.40",
        )
        .await
        .unwrap();

        assert_eq!(code, 0);
        assert_eq!(fake.call_count("restart_legacy"), 0);
        assert_eq!(fake.call_count("stop_legacy"), 0);
        assert_eq!(fake.call_count("detect_legacy"), 0);
        assert_eq!(fake.call_count("service_restart"), 0);
        assert_eq!(fake.call_count("spawn"), 1);
        assert_eq!(*fake.spawned_bins.lock().unwrap(), vec![new_bin]);
        assert_eq!(fake.listeners.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn self_update_apply_cleans_up_old_leftovers_in_target_dir() {
        let dir = tempfile::tempdir().unwrap();
        let bin_path = dir.path().join("teamproxy");
        std::fs::write(&bin_path, b"bin").unwrap();
        let old_temp = dir.path().join(".teamproxy.new-1000000000-deadbeef");
        let old_win = dir.path().join("teamproxy.exe.old-1000000000-abcd1234");
        let keep_file = dir.path().join("notes.txt");
        std::fs::write(&old_temp, b"stale temp").unwrap();
        std::fs::write(&old_win, b"stale old").unwrap();
        std::fs::write(&keep_file, b"keep").unwrap();

        let target = SelfUpdateTarget::LinuxStaticCli {
            bin_path: bin_path.clone(),
            arch: "x86_64".to_string(),
        };
        let port = teamproxy_testkit::closed_port();
        let cfg = ReleaseSourceConfig {
            repo: RELEASE_REPO.to_string(),
            api_base: format!("http://127.0.0.1:{port}"),
            web_base: format!("http://127.0.0.1:{port}"),
            public_keys: vec![teamproxy_core::updater::RELEASE_PUBLIC_KEY_B64.to_string()],
            allow_loopback_for_test: true,
        };

        let _ = self_update_apply(&cfg, &target, false, true).await;

        assert!(!old_temp.exists(), "old .new-* leftover must be cleaned up by self_update_apply");
        assert!(!old_win.exists(), "old .old-* leftover must be cleaned up by self_update_apply");
        assert!(keep_file.exists(), "unrelated files must never be removed");
        assert!(bin_path.exists(), "installed binary must stay intact");
    }

    #[tokio::test]
    async fn subcommands_ignore_flags_after_double_dash() {
        let dir = tempfile::tempdir().unwrap();

        // 1. read_byok_auth_credentials: flags after `--` must not supply --user/--password.
        let cred_err = read_byok_auth_credentials(&s(&[
            "--", "--user", "alice", "--password", "secretpw",
        ]));
        assert!(
            cred_err.is_err(),
            "read_byok_auth_credentials must ignore --user/--password after `--`"
        );

        // 2. cmd_add_gateway: `--api-key` after `--` must be ignored.
        let gw_cfg = dir.path().join("teamgateway.json");
        let gw_err = cmd_add_gateway_with(
            PoolKind::Gateway,
            &gw_cfg,
            &s(&["--json", "--", "--api-key", "sk-after-sep", "--name", "evil"]),
            |_| Err(anyhow!("no key given")),
        )
        .await;
        assert_eq!(
            gw_err.unwrap_err().to_string(),
            "no key given",
            "cmd_add_gateway must ignore --api-key after `--`"
        );

        // 3. cmd_byok on: `--prefix` after `--` must be ignored.
        let byok_cfg = dir.path().join("teamclaude.json");
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.proxy.port = teamproxy_testkit::closed_port();
        teamproxy_core::config::save_config_atomic(&byok_cfg, &cfg).unwrap();
        let rc = cmd_byok(
            PoolKind::Anthropic,
            &byok_cfg,
            &s(&["on", "--json", "--", "--prefix", "/after-sep"]),
        )
        .await
        .unwrap();
        assert_eq!(rc, 0);
        let saved = load_config(&byok_cfg).unwrap().unwrap();
        assert_ne!(
            saved.byok.as_ref().and_then(|b| b.prefix.as_deref()),
            Some("/after-sep"),
            "cmd_byok must ignore --prefix after `--`"
        );

        // 4. cmd_subscription cancel: `--ends-on` after `--` must be ignored (so an invalid date
        //    after `--` is never parsed as `--ends-on`).
        let codex_cfg = dir.path().join("teamcodex.json");
        let mut c_cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        c_cfg.proxy.port = teamproxy_testkit::closed_port();
        c_cfg.accounts.push(AccountConfig {
            name: "acct1".to_string(),
            ..Default::default()
        });
        teamproxy_core::config::save_config_atomic(&codex_cfg, &c_cfg).unwrap();
        let sub_rc = cmd_subscription(
            PoolKind::Codex,
            &codex_cfg,
            &s(&["acct1", "cancel", "--json", "--", "--ends-on", "not-a-date"]),
        )
        .await;
        assert!(
            sub_rc.is_ok(),
            "cmd_subscription must ignore --ends-on after `--`: {sub_rc:?}"
        );

        // 5. cmd_api: `--data` after `--` must not be sent as request body.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (body_tx, body_rx) = tokio::sync::oneshot::channel::<String>();
        let server_task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut body_tx = Some(body_tx);
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("POST /echo ") {
                    let body = req
                        .split_once("\r\n\r\n")
                        .map(|(_, b)| b.to_string())
                        .unwrap_or_default();
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                        .await;
                    if let Some(tx) = body_tx.take() {
                        let _ = tx.send(body);
                    }
                    break;
                }
                let _ = sock
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });
        let api_cfg = dir.path().join("api.json");
        let mut a_cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        a_cfg.proxy.port = port;
        teamproxy_core::config::save_config_atomic(&api_cfg, &a_cfg).unwrap();
        let api_rc = cmd_api(
            PoolKind::Anthropic,
            &api_cfg,
            &s(&["POST", "/echo", "--", "--data", r#"{"leaked":true}"#]),
        )
        .await
        .unwrap();
        assert_eq!(api_rc, 0);
        let received_body = teamproxy_testkit::within("api server receives request", body_rx)
            .await
            .unwrap();
        let _ = server_task.await;
        assert!(
            received_body.is_empty(),
            "cmd_api must ignore --data after `--`, got body: {received_body:?}"
        );

        // 6. statusline options and install/uninstall --bin-dir ignore flags after `--`.
        let (sl_pool, sl_cfg, sl_width) = parse_statusline_options(
            PoolKind::Anthropic,
            &s(&["--", "--pool", "codex", "--config", "/tmp/after-sep.json", "--width", "42"]),
        );
        assert_eq!(sl_pool, PoolKind::Anthropic);
        assert_ne!(sl_cfg, PathBuf::from("/tmp/after-sep.json"));
        assert_eq!(sl_width, 100);
        assert_ne!(
            bin_dir_arg(&s(&["--", "--bin-dir", "/tmp/after-sep-bin"])),
            PathBuf::from("/tmp/after-sep-bin")
        );
        assert_eq!(
            bin_dir_arg(&s(&["--bin-dir", "/tmp/before-sep-bin", "--", "--bin-dir", "/tmp/after"])),
            PathBuf::from("/tmp/before-sep-bin")
        );
    }

    #[tokio::test]
    async fn pre_shutdown_probe_failure_keeps_server_up_and_preserves_pending_upgrade() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Mutex;
        use teamproxy_core::auto_update::{write_applied_marker_at, SelfUpdateAppliedMarker};
        use teamproxy_server::upgrade_watcher::{
            probe_binary_version, BinaryUpgradeWatcher, UpgradeHost, UpgradeWatcherConfig,
        };

        struct FakeUpgradeHost {
            pending: Mutex<Option<String>>,
            pending_updates: AtomicUsize,
            draining: AtomicBool,
            drain_attempts: AtomicUsize,
            fail_drain_attempts: AtomicUsize,
            cancel_calls: AtomicUsize,
        }
        impl UpgradeHost for FakeUpgradeHost {
            fn active(&self) -> usize {
                0
            }
            fn set_pending_upgrade(&self, version: Option<String>) {
                *self.pending.lock().unwrap() = version;
                self.pending_updates.fetch_add(1, Ordering::SeqCst);
            }
            fn try_begin_upgrade_drain(&self) -> bool {
                self.drain_attempts.fetch_add(1, Ordering::SeqCst);
                let fail_left = self.fail_drain_attempts.load(Ordering::SeqCst);
                if fail_left > 0
                    && self
                        .fail_drain_attempts
                        .compare_exchange(fail_left, fail_left - 1, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    self.draining.store(false, Ordering::SeqCst);
                    return false;
                }
                self.draining.store(true, Ordering::SeqCst);
                true
            }
            fn cancel_upgrade_drain(&self) {
                self.draining.store(false, Ordering::SeqCst);
                self.cancel_calls.fetch_add(1, Ordering::SeqCst);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("teamproxy");
        std::fs::write(&exe, b"old binary").unwrap();
        let marker = dir.path().join("self-update-applied.json");

        // Real probe_binary_version returns None on an unexecutable / corrupt file.
        assert_eq!(probe_binary_version(&exe), None);

        let cfg = UpgradeWatcherConfig {
            poll_interval: Duration::from_millis(10),
            min_uptime: Duration::ZERO,
            idle_stable: Duration::from_millis(20),
            current_version: "2.0.21".into(),
            launch_exe: exe.clone(),
            marker_path: marker.clone(),
            hold: None,
        };
        // Initial watcher check succeeds (simulating swap verified earlier), then the file is
        // broken/unrunnable by the time pre-shutdown verification runs.
        let mut watcher = Some(BinaryUpgradeWatcher::new(cfg).with_version_probe(Arc::new(|_| {
            Some("99.0.0".to_string())
        })));
        write_applied_marker_at(
            &marker,
            &SelfUpdateAppliedMarker {
                from: "2.0.21".into(),
                to: "99.0.0".into(),
                applied_at_ms: 1,
                replaced: vec![],
            },
        )
        .unwrap();
        let staged = dir.path().join("staged");
        std::fs::write(&staged, b"corrupt new binary").unwrap();
        std::fs::rename(&staged, &exe).unwrap();

        let host = Arc::new(FakeUpgradeHost {
            pending: Mutex::new(None),
            pending_updates: AtomicUsize::new(0),
            draining: AtomicBool::new(false),
            drain_attempts: AtomicUsize::new(0),
            fail_drain_attempts: AtomicUsize::new(0),
            cancel_calls: AtomicUsize::new(0),
        });
        let probe_calls = Arc::new(AtomicUsize::new(0));
        let (shut_tx, shut_rx) = tokio::sync::oneshot::channel::<()>();

        let h = host.clone();
        let pc = probe_calls.clone();
        let exe_for_task = exe.clone();
        let task = tokio::spawn(async move {
            wait_for_verified_upgrade_with(
                PoolKind::Anthropic,
                &mut watcher,
                h.as_ref(),
                Some(exe_for_task.as_path()),
                async move {
                    let _ = shut_rx.await;
                },
                move |_| {
                    pc.fetch_add(1, Ordering::SeqCst);
                    None
                },
            )
            .await
        });

        // Probe runs before draining is ever armed; after rejection pendingUpgrade is preserved
        // (initial announcement + post-probe-failure preservation = 2 updates).
        teamproxy_testkit::wait_until("pre-shutdown probe runs and preserves pendingUpgrade", || {
            probe_calls.load(Ordering::SeqCst) >= 1 && host.pending_updates.load(Ordering::SeqCst) >= 2
        })
        .await;
        assert!(
            !host.draining.load(Ordering::SeqCst),
            "draining must stay false when pre-shutdown probe fails (#52, audit #1)"
        );
        assert_eq!(
            host.drain_attempts.load(Ordering::SeqCst),
            0,
            "try_begin_upgrade_drain must never be called when pre-shutdown probe fails (audit #1)"
        );
        assert_eq!(host.cancel_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            host.pending.lock().unwrap().as_deref(),
            Some("99.0.0"),
            "pendingUpgrade must stay set when pre-shutdown probe fails (#52)"
        );
        assert!(!task.is_finished(), "server must stay up instead of shutting down (#52)");

        let _ = shut_tx.send(());
        let res = teamproxy_testkit::within("clean shutdown after failed upgrade probe", task)
            .await
            .unwrap();
        assert_eq!(res, None, "must not hand over after failed pre-shutdown probe");
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            1,
            "same broken binary must not be probed in a tight loop"
        );

        // Positive case: once a healthy newer binary replaces the broken one, pre-shutdown probe
        // succeeds and if a request races into `try_begin_upgrade_drain` once, it loops back to
        // idle waiting and succeeds on the retry with draining armed.
        let staged_ok = dir.path().join("staged-ok");
        std::fs::write(&staged_ok, b"healthy new binary 99.0.1").unwrap();
        std::fs::rename(&staged_ok, &exe).unwrap();
        let cfg_ok = UpgradeWatcherConfig {
            poll_interval: Duration::from_millis(10),
            min_uptime: Duration::ZERO,
            idle_stable: Duration::from_millis(20),
            current_version: "2.0.21".into(),
            launch_exe: exe.clone(),
            marker_path: marker.clone(),
            hold: None,
        };
        let mut w_ok = Some(BinaryUpgradeWatcher::new(cfg_ok).with_version_probe(Arc::new(|_| {
            Some("99.0.1".to_string())
        })));
        write_applied_marker_at(
            &marker,
            &SelfUpdateAppliedMarker {
                from: "2.0.21".into(),
                to: "99.0.1".into(),
                applied_at_ms: 2,
                replaced: vec![],
            },
        )
        .unwrap();
        let staged_ok2 = dir.path().join("staged-ok2");
        std::fs::write(&staged_ok2, b"healthy swapped 99.0.1!!").unwrap();
        std::fs::rename(&staged_ok2, &exe).unwrap();
        let host_ok = FakeUpgradeHost {
            pending: Mutex::new(None),
            pending_updates: AtomicUsize::new(0),
            draining: AtomicBool::new(false),
            drain_attempts: AtomicUsize::new(0),
            fail_drain_attempts: AtomicUsize::new(1),
            cancel_calls: AtomicUsize::new(0),
        };
        let ok_res = teamproxy_testkit::within(
            "healthy pre-shutdown probe retries raced drain and returns version",
            wait_for_verified_upgrade_with(
                PoolKind::Anthropic,
                &mut w_ok,
                &host_ok,
                Some(exe.as_path()),
                std::future::pending(),
                |_| Some("99.0.1".to_string()),
            ),
        )
        .await;
        assert_eq!(ok_res.as_deref(), Some("99.0.1"));
        assert!(host_ok.draining.load(Ordering::SeqCst));
        assert_eq!(host_ok.drain_attempts.load(Ordering::SeqCst), 2);
        assert_eq!(host_ok.cancel_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            host_ok.pending_updates.load(Ordering::SeqCst),
            1,
            "pendingUpgrade announcement must not spam on retry after raced drain"
        );
    }

    #[tokio::test]
    async fn pre_shutdown_probe_runs_before_arming_drain_and_respects_shutdown_during_probe() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Mutex;
        use teamproxy_core::auto_update::{write_applied_marker_at, SelfUpdateAppliedMarker};
        use teamproxy_server::upgrade_watcher::{
            BinaryUpgradeWatcher, UpgradeHost, UpgradeWatcherConfig,
        };

        struct ProbeOrderHost {
            pending: Mutex<Option<String>>,
            pending_updates: AtomicUsize,
            draining: AtomicBool,
            drain_attempts: AtomicUsize,
        }
        impl UpgradeHost for ProbeOrderHost {
            fn active(&self) -> usize {
                0
            }
            fn set_pending_upgrade(&self, version: Option<String>) {
                *self.pending.lock().unwrap() = version;
                self.pending_updates.fetch_add(1, Ordering::SeqCst);
            }
            fn try_begin_upgrade_drain(&self) -> bool {
                self.drain_attempts.fetch_add(1, Ordering::SeqCst);
                self.draining.store(true, Ordering::SeqCst);
                true
            }
            fn cancel_upgrade_drain(&self) {
                self.draining.store(false, Ordering::SeqCst);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("teamproxy");
        std::fs::write(&exe, b"old binary").unwrap();
        let marker = dir.path().join("self-update-applied.json");
        let cfg = UpgradeWatcherConfig {
            poll_interval: Duration::from_millis(10),
            min_uptime: Duration::ZERO,
            idle_stable: Duration::from_millis(20),
            current_version: "2.0.21".into(),
            launch_exe: exe.clone(),
            marker_path: marker.clone(),
            hold: None,
        };
        let mut watcher = Some(BinaryUpgradeWatcher::new(cfg).with_version_probe(Arc::new(|_| {
            Some("99.0.0".to_string())
        })));
        write_applied_marker_at(
            &marker,
            &SelfUpdateAppliedMarker {
                from: "2.0.21".into(),
                to: "99.0.0".into(),
                applied_at_ms: 1,
                replaced: vec![],
            },
        )
        .unwrap();
        let staged = dir.path().join("staged");
        std::fs::write(&staged, b"broken new binary").unwrap();
        std::fs::rename(&staged, &exe).unwrap();

        let host = Arc::new(ProbeOrderHost {
            pending: Mutex::new(None),
            pending_updates: AtomicUsize::new(0),
            draining: AtomicBool::new(false),
            drain_attempts: AtomicUsize::new(0),
        });
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<bool>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
        let release_rx = Arc::new(Mutex::new(release_rx));
        let (shut_tx, shut_rx) = tokio::sync::oneshot::channel::<()>();

        let h = host.clone();
        let h_probe = host.clone();
        let exe_for_task = exe.clone();
        let task = tokio::spawn(async move {
            wait_for_verified_upgrade_with(
                PoolKind::Anthropic,
                &mut watcher,
                h.as_ref(),
                Some(exe_for_task.as_path()),
                async move {
                    let _ = shut_rx.await;
                },
                move |_| {
                    let draining_now = h_probe.draining.load(Ordering::SeqCst);
                    if let Some(tx) = entered_tx.lock().unwrap().take() {
                        let _ = tx.send(draining_now);
                    }
                    let _ = release_rx.lock().unwrap().recv();
                    None
                },
            )
            .await
        });

        let draining_during_probe =
            teamproxy_testkit::within("pre-shutdown probe entered", entered_rx)
                .await
                .unwrap();
        assert!(
            !draining_during_probe,
            "host.draining must stay false while pre-shutdown probe is running (audit #1)"
        );
        assert_eq!(
            host.drain_attempts.load(Ordering::SeqCst),
            0,
            "try_begin_upgrade_drain must not be called before probe succeeds (audit #1)"
        );
        let _ = release_tx.send(());
        teamproxy_testkit::wait_until("failed probe keeps pendingUpgrade without arming drain", || {
            host.pending_updates.load(Ordering::SeqCst) >= 2
        })
        .await;
        assert_eq!(
            host.drain_attempts.load(Ordering::SeqCst),
            0,
            "failed probe must never arm draining even once (audit #1)"
        );
        assert!(!host.draining.load(Ordering::SeqCst));
        assert_eq!(host.pending.lock().unwrap().as_deref(), Some("99.0.0"));

        let _ = shut_tx.send(());
        assert_eq!(
            teamproxy_testkit::within("shutdown after failed probe", task)
                .await
                .unwrap(),
            None
        );

        // Low #21: a shutdown signal arriving while pre-shutdown probe is blocked must not be lost.
        let staged2 = dir.path().join("staged2");
        std::fs::write(&staged2, b"slow probe binary 99.0.2").unwrap();
        std::fs::rename(&staged2, &exe).unwrap();
        let cfg2 = UpgradeWatcherConfig {
            poll_interval: Duration::from_millis(10),
            min_uptime: Duration::ZERO,
            idle_stable: Duration::from_millis(20),
            current_version: "2.0.21".into(),
            launch_exe: exe.clone(),
            marker_path: marker.clone(),
            hold: None,
        };
        let mut w2 = Some(BinaryUpgradeWatcher::new(cfg2).with_version_probe(Arc::new(|_| {
            Some("99.0.2".to_string())
        })));
        write_applied_marker_at(
            &marker,
            &SelfUpdateAppliedMarker {
                from: "2.0.21".into(),
                to: "99.0.2".into(),
                applied_at_ms: 2,
                replaced: vec![],
            },
        )
        .unwrap();
        let staged3 = dir.path().join("staged3");
        std::fs::write(&staged3, b"slow probe swapped 99.0.2!").unwrap();
        std::fs::rename(&staged3, &exe).unwrap();

        let host2 = Arc::new(ProbeOrderHost {
            pending: Mutex::new(None),
            pending_updates: AtomicUsize::new(0),
            draining: AtomicBool::new(false),
            drain_attempts: AtomicUsize::new(0),
        });
        let (entered2_tx, entered2_rx) = tokio::sync::oneshot::channel::<()>();
        let (release2_tx, release2_rx) = std::sync::mpsc::channel::<()>();
        let entered2_tx = Arc::new(Mutex::new(Some(entered2_tx)));
        let release2_rx = Arc::new(Mutex::new(release2_rx));
        let (shut2_tx, shut2_rx) = tokio::sync::oneshot::channel::<()>();
        let h2 = host2.clone();
        let exe2 = exe.clone();
        let task2 = tokio::spawn(async move {
            wait_for_verified_upgrade_with(
                PoolKind::Anthropic,
                &mut w2,
                h2.as_ref(),
                Some(exe2.as_path()),
                async move {
                    let _ = shut2_rx.await;
                },
                move |_| {
                    if let Some(tx) = entered2_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = release2_rx.lock().unwrap().recv();
                    Some("99.0.2".to_string())
                },
            )
            .await
        });
        teamproxy_testkit::within("slow probe entered", entered2_rx)
            .await
            .unwrap();
        let _ = shut2_tx.send(());
        let res2 = teamproxy_testkit::within("shutdown preempts blocked probe (low #21)", task2)
            .await
            .unwrap();
        let _ = release2_tx.send(());
        assert_eq!(res2, None);
        assert_eq!(host2.drain_attempts.load(Ordering::SeqCst), 0);
    }

    async fn read_relay_chunked_response(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = teamproxy_testkit::within("read relay HTTP response", stream.read(&mut chunk))
                .await
                .unwrap();
            assert!(
                n > 0,
                "relay closed connection before full response: {}",
                String::from_utf8_lossy(&buf)
            );
            buf.extend_from_slice(&chunk[..n]);
            if let Some(head_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                if buf[head_end + 4..].ends_with(b"0\r\n\r\n") {
                    return String::from_utf8_lossy(&buf).to_string();
                }
            }
        }
    }

    #[tokio::test]
    async fn remote_relay_upgrade_drain_closes_idle_keep_alive_immediately() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = upstream_listener.local_addr().unwrap().port();
        let upstream_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = upstream_listener.accept().await {
                let mut req_buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => req_buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .await;
                let _ = sock.flush().await;
            }
        });

        let (port, shut_tx, open_connections) = start_remote_relay_tracked(
            0,
            format!("http://127.0.0.1:{upstream_port}"),
            "remote-token-drain-test-12345678".into(),
            RelayTimeouts::default(),
        )
        .await
        .unwrap();

        let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let req = format!(
            "GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: keep-alive\r\n\r\n"
        );
        conn.write_all(req.as_bytes()).await.unwrap();
        conn.flush().await.unwrap();

        let resp = read_relay_chunked_response(&mut conn).await;
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(resp.contains("{}"), "{resp}");
        assert_eq!(
            open_connections.load(Ordering::Acquire),
            1,
            "keep-alive connection must still be open after first response"
        );

        // Hold `conn` open and idle while draining: graceful_shutdown must close it immediately.
        let started = std::time::Instant::now();
        let drained = teamproxy_testkit::within(
            "remote relay drain closes idle keep-alive connection immediately",
            drain_remote_relay(&shut_tx, &open_connections, UPGRADE_DRAIN_TIMEOUT),
        )
        .await;
        let elapsed = started.elapsed();

        assert!(
            drained,
            "idle keep-alive connection must drain cleanly without hitting UPGRADE_DRAIN_TIMEOUT"
        );
        assert!(
            elapsed < UPGRADE_DRAIN_TIMEOUT / 2,
            "idle keep-alive drain took {elapsed:?}, expected immediate shutdown (< {:?})",
            UPGRADE_DRAIN_TIMEOUT / 2
        );
        assert_eq!(open_connections.load(Ordering::Acquire), 0);

        // Server closed the idle keep-alive socket on its side.
        let mut eof_buf = [0u8; 1];
        let eof = teamproxy_testkit::within("idle keep-alive peer sees EOF", conn.read(&mut eof_buf))
            .await
            .unwrap();
        assert_eq!(eof, 0, "expected EOF on idle keep-alive socket after graceful shutdown");

        drop(conn);
        upstream_task.abort();
    }

    #[tokio::test]
    async fn remote_relay_upgrade_drain_waits_for_in_flight_request_before_handover() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = upstream_listener.local_addr().unwrap().port();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let upstream_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = upstream_listener.accept().await {
                let mut req_buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => req_buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let _ = entered_tx.send(());
                let _ = release_rx.await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .await;
                let _ = sock.flush().await;
            }
        });

        let (port, shut_tx, open_connections) = start_remote_relay_tracked(
            0,
            format!("http://127.0.0.1:{upstream_port}"),
            "remote-token-drain-test-12345678".into(),
            RelayTimeouts::default(),
        )
        .await
        .unwrap();

        let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let req = format!(
            "GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: keep-alive\r\n\r\n"
        );
        conn.write_all(req.as_bytes()).await.unwrap();
        conn.flush().await.unwrap();

        teamproxy_testkit::within("upstream received in-flight request", entered_rx)
            .await
            .unwrap();
        assert_eq!(open_connections.load(Ordering::Acquire), 1);

        let open_for_task = open_connections.clone();
        let drain_task = tokio::spawn(async move {
            drain_remote_relay(&shut_tx, &open_for_task, UPGRADE_DRAIN_TIMEOUT).await
        });

        // Wait until the accept loop has actually closed the listening socket.
        teamproxy_testkit::wait_until("relay listener stops accepting new connections", || {
            std::net::TcpStream::connect(("127.0.0.1", port)).is_err()
        })
        .await;
        assert!(
            !drain_task.is_finished(),
            "remote relay drain must not finish while an HTTP request is still in flight"
        );
        assert_eq!(open_connections.load(Ordering::Acquire), 1);

        // Release upstream response while the client keeps `conn` alive: the in-flight response must
        // finish with 200 OK and graceful_shutdown must close the connection right after.
        let _ = release_tx.send(());
        let resp = read_relay_chunked_response(&mut conn).await;
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(resp.contains("{}"), "{resp}");

        let drained = teamproxy_testkit::within(
            "remote relay drain completes after in-flight request finishes",
            drain_task,
        )
        .await
        .unwrap();
        assert!(drained, "drain must report clean zero-connection completion");
        assert_eq!(open_connections.load(Ordering::Acquire), 0);

        drop(conn);
        upstream_task.abort();
    }

    #[tokio::test]
    async fn remote_relay_upgrade_drain_returns_false_after_timeout_if_connection_stays_open() {
        let (shut_tx, shut_rx) = tokio::sync::watch::channel(false);
        let open_connections = AtomicUsize::new(1);
        let drained = teamproxy_testkit::within(
            "drain stops waiting once budget elapses",
            drain_remote_relay(&shut_tx, &open_connections, Duration::from_millis(40)),
        )
        .await;
        assert!(*shut_rx.borrow(), "accept loop shutdown must be signalled first");
        assert!(
            !drained,
            "drain must stop waiting once the drain timeout elapses"
        );
    }
}
