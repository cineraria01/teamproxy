//! Offline end-to-end tests for `teamagy gemini-mcp relay install|status|uninstall|default` (`harness = false`).
//!
//! This test binary doubles as the fake `agy` CLI when `TEAMPROXY_FAKE_AGY_STATE` is set, so the
//! real `teamproxy` binary executes `plugin validate --strict --json`, `plugin install`,
//! `plugin enable`, `plugin uninstall`, and `plugin list --json` purely offline in Rust without
//! touching the real `agy` CLI, `~/.gemini`, or any network.

use serde_json::{json, Value};
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};
use teamproxy_core::gemini_mcp::accounts;
use teamproxy_core::gemini_mcp::registration::{self, SERVER_NAME};
use teamproxy_core::gemini_mcp::relay::{
    self, AgyPluginRunner, SystemAgyRunner, PLUGIN_NAME, RELAY_AGENT_NAME, RELAY_HOOK_NAME,
};
use teamproxy_testkit::{wait_child, wait_until_blocking, NEVER_HAPPENS};

const STATE_ENV: &str = "TEAMPROXY_FAKE_AGY_STATE";
const LOG_ENV: &str = "TEAMPROXY_FAKE_AGY_LOG";
const REJECT_FLASH_LITE_ENV: &str = "TEAMPROXY_FAKE_AGY_REJECT_FLASH_LITE";
const HANG_PID_ENV: &str = "TEAMPROXY_FAKE_AGY_HANG_PID";

// ── Fake `agy` binary mode ───────────────────────────────────────────────

fn read_state(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({ "plugins": [] }))
}

fn write_state(path: &Path, state: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, state.to_string()).map_err(|e| e.to_string())
}

fn append_log(args: &[String]) {
    if let Some(log_path) = std::env::var_os(LOG_ENV) {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
        {
            let _ = writeln!(f, "{}", args.join(" "));
        }
    }
}

fn run_fake_agy(state_path: &Path) -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    append_log(&args);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    match refs.as_slice() {
        ["plugin", "validate", "--strict", "--json", dir] => fake_validate(Path::new(dir)),
        ["plugin", "install", dir] => fake_install(state_path, Path::new(dir)),
        ["plugin", "enable", name] => fake_enable(state_path, name),
        ["plugin", "uninstall", name] => fake_uninstall(state_path, name),
        ["plugin", "list", "--json"] => {
            println!("{}", read_state(state_path));
            0
        }
        _ => {
            eprintln!("unsupported fake agy invocation: {}", args.join(" "));
            2
        }
    }
}

fn fake_validate(dir: &Path) -> i32 {
    let expected = [
        dir.join("plugin.json"),
        dir.join("hooks.json"),
        dir.join("README.md"),
        dir.join("agents").join(format!("{RELAY_AGENT_NAME}.md")),
        dir.join("skills").join("gemini-web").join("SKILL.md"),
        dir.join("skills").join("gemini-web-off").join("SKILL.md"),
    ];
    for file in &expected {
        if !file.is_file() {
            eprintln!("missing plugin file: {}", file.display());
            return 1;
        }
    }
    if dir.join("mcp_config.json").exists() {
        eprintln!("plugin must not ship mcp_config.json");
        return 1;
    }
    for json_file in [&expected[0], &expected[1]] {
        let Ok(text) = std::fs::read_to_string(json_file) else {
            eprintln!("cannot read {}", json_file.display());
            return 1;
        };
        if serde_json::from_str::<Value>(&text).is_err() {
            eprintln!("invalid JSON in {}", json_file.display());
            return 1;
        }
    }
    if std::env::var(REJECT_FLASH_LITE_ENV).is_ok_and(|v| v == "1") {
        let agent_md = std::fs::read_to_string(&expected[3]).unwrap_or_default();
        if agent_md.contains("model: flash_lite") {
            eprintln!(
                "{}",
                json!({
                    "findings": [{
                        "severity": "error",
                        "message": "unsupported model: flash_lite"
                    }]
                })
            );
            return 1;
        }
    }
    println!("{}", json!({ "findings": [] }));
    0
}

fn fake_install(state_path: &Path, dir: &Path) -> i32 {
    let manifest_text = match std::fs::read_to_string(dir.join("plugin.json")) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("cannot read plugin.json: {e}");
            return 1;
        }
    };
    let manifest: Value = match serde_json::from_str(&manifest_text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("invalid plugin.json: {e}");
            return 1;
        }
    };
    let Some(name) = manifest.get("name").and_then(Value::as_str) else {
        eprintln!("plugin.json missing name");
        return 1;
    };
    let mut state = read_state(state_path);
    let plugins = state
        .as_object_mut()
        .and_then(|o| o.get_mut("plugins"))
        .and_then(Value::as_array_mut);
    if let Some(list) = plugins {
        if let Some(existing) = list
            .iter_mut()
            .find(|p| p.get("name").and_then(Value::as_str) == Some(name))
        {
            existing["enabled"] = json!(false);
        } else {
            list.push(json!({ "name": name, "enabled": false }));
        }
    }
    if let Err(e) = write_state(state_path, &state) {
        eprintln!("failed to save fake agy state: {e}");
        return 1;
    }
    println!("installed {name}");
    0
}

fn fake_enable(state_path: &Path, name: &str) -> i32 {
    let mut state = read_state(state_path);
    let found = state
        .as_object_mut()
        .and_then(|o| o.get_mut("plugins"))
        .and_then(Value::as_array_mut)
        .and_then(|list| {
            list.iter_mut()
                .find(|p| p.get("name").and_then(Value::as_str) == Some(name))
        });
    let Some(entry) = found else {
        eprintln!("plugin not found: {name}");
        return 1;
    };
    entry["enabled"] = json!(true);
    if let Err(e) = write_state(state_path, &state) {
        eprintln!("failed to save fake agy state: {e}");
        return 1;
    }
    println!("enabled {name}");
    0
}

fn fake_uninstall(state_path: &Path, name: &str) -> i32 {
    let mut state = read_state(state_path);
    let removed = state
        .as_object_mut()
        .and_then(|o| o.get_mut("plugins"))
        .and_then(Value::as_array_mut)
        .is_some_and(|list| {
            let before = list.len();
            list.retain(|p| p.get("name").and_then(Value::as_str) != Some(name));
            list.len() != before
        });
    if !removed {
        eprintln!("plugin not installed: {name}");
        return 1;
    }
    if let Err(e) = write_state(state_path, &state) {
        eprintln!("failed to save fake agy state: {e}");
        return 1;
    }
    println!("uninstalled {name}");
    0
}

// ── Offline CLI integration tests ────────────────────────────────────────

fn teamproxy_bin() -> &'static str {
    env!("CARGO_BIN_EXE_teamproxy")
}

fn run_teamproxy(
    home: &Path,
    mcp_config: &Path,
    state_path: &Path,
    log_path: &Path,
    reject_flash_lite: bool,
    args: &[&str],
) -> std::process::Output {
    let fake_agy = std::env::current_exe().unwrap();
    let mut cmd = Command::new(teamproxy_bin());
    cmd.args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join("xdg-config"))
        .env("APPDATA", home.join("appdata"))
        .env("LOCALAPPDATA", home.join("localappdata"))
        .env("PATH", home.join("empty-path"))
        .env(registration::CONFIG_ENV, mcp_config)
        .env(accounts::ACCOUNTS_ENV, home.join("no-accounts.json"))
        .env(teamproxy_platform::EGO_BROWSER_ENV, home.join("no-ego-browser"))
        .env("TEAMAGY_AGY_BIN", fake_agy)
        .env(STATE_ENV, state_path)
        .env(LOG_ENV, log_path)
        .env_remove("TEAMCLAUDE_PROVIDER")
        .env_remove("TEAMCLAUDE_CONFIG")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if reject_flash_lite {
        cmd.env(REJECT_FLASH_LITE_ENV, "1");
    } else {
        cmd.env_remove(REJECT_FLASH_LITE_ENV);
    }
    wait_child(cmd.spawn().unwrap())
}

fn run_teamproxy_json(
    home: &Path,
    mcp_config: &Path,
    state_path: &Path,
    log_path: &Path,
    reject_flash_lite: bool,
    args: &[&str],
) -> (i32, Value) {
    let out = run_teamproxy(home, mcp_config, state_path, log_path, reject_flash_lite, args);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let v = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!(
            "{args:?}: {e}\nstdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.code().unwrap_or(-1), v)
}

fn cli_relay_install_status_uninstall_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let xdg = home.join("xdg-config");
    let mcp_config = home.join("gem").join("mcp_config.json");
    let state_path = home.join("fake-agy-state.json");
    let log_path = home.join("fake-agy.log");

    // Pre-seed an unrelated plugin to confirm uninstall touches only ours.
    std::fs::write(
        &state_path,
        json!({ "plugins": [{ "name": "other-plugin", "enabled": true }] }).to_string(),
    )
    .unwrap();

    // 1. Read-only status before install.
    let (code, st) = run_teamproxy_json(
        home,
        &mcp_config,
        &state_path,
        &log_path,
        false,
        &["agy", "gemini-mcp", "relay", "status", "--json"],
    );
    assert_eq!(code, 0, "{st}");
    assert_eq!(st["ok"], true);
    assert_eq!(st["relay"]["plugin_name"], PLUGIN_NAME);
    assert_eq!(st["relay"]["agy_available"], true);
    assert_eq!(st["relay"]["staged"], false);
    assert_eq!(st["relay"]["installed"], false);
    assert_eq!(st["relay"]["enabled"], false);
    assert_eq!(st["needs_mcp_install"], true);
    assert_eq!(st["mcp_registration"]["state"], "missing");

    // 2. Install relay plugin while global MCP is not yet registered.
    let (code, inst) = run_teamproxy_json(
        home,
        &mcp_config,
        &state_path,
        &log_path,
        false,
        &["agy", "gemini-mcp", "relay", "install", "--json"],
    );
    assert_eq!(code, 0, "{inst}");
    assert_eq!(inst["ok"], true);
    assert_eq!(inst["relay"]["staged"], true);
    assert_eq!(inst["relay"]["installed"], true);
    assert_eq!(inst["relay"]["enabled"], true);
    assert_eq!(inst["needs_mcp_install"], true);
    assert!(
        inst["notice"]
            .as_str()
            .is_some_and(|n| n.contains("teamagy gemini-mcp install")),
        "missing MCP guidance: {inst}"
    );

    // 3. Verify all 6 materialized plugin files, zero mcp_config.json, and exact hooks.json command.
    let plugin_dir = relay::plugin_dir(&xdg);
    let agent_rel = format!("agents/{RELAY_AGENT_NAME}.md");
    for rel in [
        "plugin.json",
        "hooks.json",
        "README.md",
        agent_rel.as_str(),
        "skills/gemini-web/SKILL.md",
        "skills/gemini-web-off/SKILL.md",
    ] {
        assert!(plugin_dir.join(rel).is_file(), "missing {rel}");
    }
    assert!(
        !plugin_dir.join("mcp_config.json").exists(),
        "relay plugin must never ship mcp_config.json"
    );
    let hooks: Value =
        serde_json::from_str(&std::fs::read_to_string(plugin_dir.join("hooks.json")).unwrap()).unwrap();
    let real_bin = std::fs::canonicalize(teamproxy_bin()).unwrap();
    let expected_hook_cmd = relay::hook_command_for(&real_bin).unwrap();
    assert_eq!(
        hooks[RELAY_HOOK_NAME]["PreInvocation"][0]["command"],
        expected_hook_cmd
    );
    let agent_md = std::fs::read_to_string(
        plugin_dir
            .join("agents")
            .join(format!("{RELAY_AGENT_NAME}.md")),
    )
    .unwrap();
    assert!(agent_md.contains("model: flash_lite"), "{agent_md}");
    assert!(agent_md.contains("inheritMcp: true"), "{agent_md}");

    let log = std::fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("plugin validate --strict --json "), "{log}");
    assert!(log.contains("plugin install "), "{log}");
    assert!(log.contains(&format!("plugin enable {PLUGIN_NAME}")), "{log}");

    // 4. Register global MCP and re-check relay status -> needs_mcp_install becomes false.
    let (code, mcp_inst) = run_teamproxy_json(
        home,
        &mcp_config,
        &state_path,
        &log_path,
        false,
        &["agy", "gemini-mcp", "install", "--json"],
    );
    assert_eq!(code, 0, "{mcp_inst}");
    let (code, st2) = run_teamproxy_json(
        home,
        &mcp_config,
        &state_path,
        &log_path,
        false,
        &["agy", "gemini-mcp", "relay", "status", "--json"],
    );
    assert_eq!(code, 0, "{st2}");
    assert_eq!(st2["relay"]["installed"], true);
    assert_eq!(st2["relay"]["enabled"], true);
    assert_eq!(st2["mcp_registration"]["state"], "registered");
    assert_eq!(st2["needs_mcp_install"], false);

    // 5. Uninstall relay plugin: removes only ours and clears staging dir; other plugin & MCP stay.
    let (code, un) = run_teamproxy_json(
        home,
        &mcp_config,
        &state_path,
        &log_path,
        false,
        &["agy", "gemini-mcp", "relay", "uninstall", "--json"],
    );
    assert_eq!(code, 0, "{un}");
    assert_eq!(un["ok"], true);
    assert_eq!(un["relay"]["staged"], false);
    assert_eq!(un["relay"]["installed"], false);
    assert_eq!(un["relay"]["enabled"], false);
    assert!(!plugin_dir.exists(), "staging folder should be removed");
    let final_state = read_state(&state_path);
    let names: Vec<&str> = final_state["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert_eq!(names, ["other-plugin"], "other plugin must survive uninstall");
    let mcp_after: Value =
        serde_json::from_str(&std::fs::read_to_string(&mcp_config).unwrap()).unwrap();
    assert!(
        mcp_after["mcpServers"][SERVER_NAME].is_object(),
        "relay uninstall must not touch global mcp_config.json"
    );

    // 6. Repeat uninstall is idempotent.
    let (code, un2) = run_teamproxy_json(
        home,
        &mcp_config,
        &state_path,
        &log_path,
        false,
        &["agy", "gemini-mcp", "relay", "uninstall", "--json"],
    );
    assert_eq!(code, 0, "{un2}");
    assert_eq!(un2["relay"]["installed"], false);
}

fn cli_relay_install_falls_back_from_flash_lite_to_flash() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let xdg = home.join("xdg-config");
    let mcp_config = home.join("gem").join("mcp_config.json");
    let state_path = home.join("fake-agy-state.json");
    let log_path = home.join("fake-agy.log");

    let (code, inst) = run_teamproxy_json(
        home,
        &mcp_config,
        &state_path,
        &log_path,
        true,
        &["agy", "gemini-mcp", "relay", "install", "--json"],
    );
    assert_eq!(code, 0, "{inst}");
    assert_eq!(inst["relay"]["installed"], true);
    assert_eq!(inst["relay"]["enabled"], true);

    let agent_md = std::fs::read_to_string(
        relay::plugin_dir(&xdg)
            .join("agents")
            .join(format!("{RELAY_AGENT_NAME}.md")),
    )
    .unwrap();
    assert!(agent_md.contains("model: flash\n"), "{agent_md}");
    assert!(!agent_md.contains("model: flash_lite"), "{agent_md}");

    let log = std::fs::read_to_string(&log_path).unwrap();
    let validate_count = log
        .lines()
        .filter(|l| l.starts_with("plugin validate --strict --json "))
        .count();
    assert_eq!(validate_count, 2, "expected flash_lite -> flash retry:\n{log}");
}

fn cli_relay_default_with_installed_plugin_and_reinstall_refresh() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let xdg = home.join("xdg-config");
    let mcp_config = home.join("gem").join("mcp_config.json");
    let state_path = home.join("fake-agy-state.json");
    let log_path = home.join("fake-agy.log");

    // 1. Install and activate the relay plugin.
    let (code, inst) = run_teamproxy_json(
        home,
        &mcp_config,
        &state_path,
        &log_path,
        false,
        &["agy", "gemini-mcp", "relay", "install", "--json"],
    );
    assert_eq!(code, 0, "{inst}");
    assert_eq!(inst["ok"], true);
    assert_eq!(inst["relay"]["installed"], true);
    assert_eq!(inst["relay"]["enabled"], true);

    // 2. Turn global always-relay default ON while plugin is installed & enabled -> no install notice.
    let (code, def_on) = run_teamproxy_json(
        home,
        &mcp_config,
        &state_path,
        &log_path,
        false,
        &[
            "agy",
            "gemini-mcp",
            "relay",
            "default",
            "on",
            "--account",
            "Profile A",
            "--model",
            "m-pro",
            "--effort",
            "high",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{def_on}");
    assert_eq!(def_on["ok"], true);
    assert_eq!(def_on["scope"], "default");
    assert_eq!(def_on["state"]["enabled"], true);
    assert_eq!(def_on["state"]["account"], "Profile A");
    assert_eq!(def_on["state"]["model"], "m-pro");
    assert_eq!(def_on["state"]["effort"], "high");
    assert_eq!(def_on["relay"]["installed"], true);
    assert_eq!(def_on["relay"]["enabled"], true);
    assert_eq!(def_on["needs_relay_install"], false);
    assert!(
        def_on.get("notice").is_none(),
        "must not emit install notice when plugin is installed and enabled: {def_on}"
    );

    // 3. `relay status --json` includes `default.enabled == true` alongside plugin status.
    let (code, st) = run_teamproxy_json(
        home,
        &mcp_config,
        &state_path,
        &log_path,
        false,
        &["agy", "gemini-mcp", "relay", "status", "--json"],
    );
    assert_eq!(code, 0, "{st}");
    assert_eq!(st["ok"], true);
    assert_eq!(st["relay"]["installed"], true);
    assert_eq!(st["relay"]["enabled"], true);
    assert_eq!(st["default"]["enabled"], true);
    assert_eq!(st["default"]["account"], "Profile A");
    assert_eq!(st["default"]["model"], "m-pro");
    assert_eq!(st["default"]["effort"], "high");
    assert_eq!(st["needs_plugin_refresh"], false);

    //    A plugin list that cannot be read is not reported as "not installed".
    let good_state = std::fs::read(&state_path).unwrap();
    std::fs::write(&state_path, "\"unreadable list\"").unwrap();
    let (code, unknown) = run_teamproxy_json(
        home,
        &mcp_config,
        &state_path,
        &log_path,
        false,
        &["agy", "gemini-mcp", "relay", "default", "on", "--json"],
    );
    std::fs::write(&state_path, good_state).unwrap();
    assert_eq!(code, 0, "{unknown}");
    assert!(unknown["relay"]["status_error"].is_string(), "{unknown}");
    let notice = unknown["notice"].as_str().unwrap();
    assert!(notice.contains("설치 상태를 확인하지 못했습니다"), "{unknown}");
    assert!(!notice.contains("설치되지 않아"), "{unknown}");

    // 4. Stale staged plugin (missing `/gemini-web-new`) triggers `needs_plugin_refresh: true`
    //    and a text refresh hint in `relay status`, then re-running `relay install --json`
    //    refreshes staged skills cleanly and clears `needs_plugin_refresh`.
    let plugin_dir = relay::plugin_dir(&xdg);
    let skill_on_path = plugin_dir.join("skills").join("gemini-web").join("SKILL.md");
    let skill_off_path = plugin_dir.join("skills").join("gemini-web-off").join("SKILL.md");
    let skill_new_path = plugin_dir.join("skills").join("gemini-web-new").join("SKILL.md");
    std::fs::write(&skill_on_path, "stale skill on").unwrap();
    std::fs::write(&skill_off_path, "stale skill off").unwrap();
    std::fs::remove_file(&skill_new_path).unwrap();

    let (code, stale_st) = run_teamproxy_json(
        home,
        &mcp_config,
        &state_path,
        &log_path,
        false,
        &["agy", "gemini-mcp", "relay", "status", "--json"],
    );
    assert_eq!(code, 0, "{stale_st}");
    assert_eq!(stale_st["needs_plugin_refresh"], true);
    let stale_txt = run_teamproxy(
        home,
        &mcp_config,
        &state_path,
        &log_path,
        false,
        &["agy", "gemini-mcp", "relay", "status"],
    );
    assert!(stale_txt.status.success());
    let stale_stdout = String::from_utf8_lossy(&stale_txt.stdout);
    assert!(stale_stdout.contains("이전 판입니다"), "{stale_stdout}");
    assert!(stale_stdout.contains("/gemini-web-new"), "{stale_stdout}");

    let (code, reinst) = run_teamproxy_json(
        home,
        &mcp_config,
        &state_path,
        &log_path,
        false,
        &["agy", "gemini-mcp", "relay", "install", "--json"],
    );
    assert_eq!(code, 0, "{reinst}");
    assert_eq!(reinst["ok"], true);
    assert_eq!(reinst["relay"]["installed"], true);
    assert_eq!(reinst["relay"]["enabled"], true);
    assert!(skill_new_path.is_file(), "reinstall restores /gemini-web-new");
    let (code, fresh_st) = run_teamproxy_json(
        home,
        &mcp_config,
        &state_path,
        &log_path,
        false,
        &["agy", "gemini-mcp", "relay", "status", "--json"],
    );
    assert_eq!(code, 0, "{fresh_st}");
    assert_eq!(fresh_st["needs_plugin_refresh"], false);

    let skill_on = std::fs::read_to_string(&skill_on_path).unwrap();
    assert!(
        skill_on.contains("항상 중계가 켜져 있으면 이미 중계 중"),
        "refreshed gemini-web skill missing always-relay wording:\n{skill_on}"
    );
    let skill_off = std::fs::read_to_string(&skill_off_path).unwrap();
    assert!(
        skill_off.contains("이 대화만 끈다(항상 중계가 켜져 있어도 이 대화는 Antigravity가 직접 답함)"),
        "refreshed gemini-web-off skill missing always-relay wording:\n{skill_off}"
    );
}

// ── Minimal harness=false runner ─────────────────────────────────────────

fn filter_args(args: &[String]) -> Vec<&str> {
    let mut filters = Vec::new();
    let mut skip_next = false;
    for arg in args.iter().skip(1) {
        if skip_next {
            skip_next = false;
            continue;
        }
        if matches!(arg.as_str(), "--format" | "--color" | "--test-threads" | "--skip") {
            skip_next = true;
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        filters.push(arg.as_str());
    }
    filters
}

fn hung_agy_times_out_and_kills_exact_child_pid() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("hang.pid");
    let exe = std::env::current_exe().unwrap();

    // Retry with longer bounds if process start is unusually slow so we always verify the kill
    // against a child that genuinely started and wrote its pid.
    let mut verified_kill = false;
    for bound in [NEVER_HAPPENS, NEVER_HAPPENS * 4, NEVER_HAPPENS * 16] {
        let _ = std::fs::remove_file(&pid_file);
        std::env::set_var(HANG_PID_ENV, &pid_file);
        let runner = SystemAgyRunner::with_timeout(exe.clone(), bound);
        let res = runner.run(&["plugin", "list", "--json"]);
        std::env::remove_var(HANG_PID_ENV);

        let err = res.expect_err("hung agy must fail with timeout").to_string();
        assert!(err.contains("시간이 초과"), "unexpected error: {err}");
        assert!(
            !err.contains(&exe.display().to_string()),
            "timeout error must not leak binary path: {err}"
        );
        if let Some(pid) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
        {
            wait_until_blocking("hung fake agy child killed", || {
                !teamproxy_platform::is_process_alive(pid)
            });
            verified_kill = true;
            break;
        }
    }
    assert!(verified_kill, "hung fake agy never started within the longest bound");
}

fn main() {
    if let Ok(pid_path) = std::env::var(HANG_PID_ENV) {
        if !pid_path.trim().is_empty() {
            let _ = std::fs::write(&pid_path, std::process::id().to_string());
            loop {
                std::thread::park();
            }
        }
    }
    if let Ok(state_path) = std::env::var(STATE_ENV) {
        if !state_path.trim().is_empty() {
            std::process::exit(run_fake_agy(Path::new(&state_path)));
        }
    }

    let args: Vec<String> = std::env::args().collect();
    let list_only = args.iter().any(|a| a == "--list");
    let filters = filter_args(&args);
    let tests: &[(&str, fn())] = &[
        (
            "cli_relay_install_status_uninstall_round_trip",
            cli_relay_install_status_uninstall_round_trip,
        ),
        (
            "cli_relay_install_falls_back_from_flash_lite_to_flash",
            cli_relay_install_falls_back_from_flash_lite_to_flash,
        ),
        (
            "cli_relay_default_with_installed_plugin_and_reinstall_refresh",
            cli_relay_default_with_installed_plugin_and_reinstall_refresh,
        ),
        (
            "hung_agy_times_out_and_kills_exact_child_pid",
            hung_agy_times_out_and_kills_exact_child_pid,
        ),
    ];

    let mut failed = Vec::new();
    let mut ran = 0usize;
    for &(name, func) in tests {
        if !filters.is_empty() && !filters.iter().any(|f| name.contains(f)) {
            continue;
        }
        if list_only {
            println!("{name}: test");
            continue;
        }
        ran += 1;
        match std::panic::catch_unwind(func) {
            Ok(()) => println!("test {name} ... ok"),
            Err(_) => {
                println!("test {name} ... FAILED");
                failed.push(name);
            }
        }
    }
    if list_only {
        return;
    }
    println!(
        "\ntest result: {}. {} passed; {} failed",
        if failed.is_empty() { "ok" } else { "FAILED" },
        ran - failed.len(),
        failed.len()
    );
    if !failed.is_empty() {
        std::process::exit(1);
    }
}
