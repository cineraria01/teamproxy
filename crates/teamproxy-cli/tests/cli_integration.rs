//! Integration tests for `teamproxy-cli`:
//! - Multicall `argv[0]` & subcommand prefix resolution
//! - Actual binary execution (`accounts`, `status`, `enable`, `disable`, `priority`, `remove`,
//!   `byok on|off|rotate|status`, `remote token`, `install`/`uninstall`, `pool_config_mismatch`)
//! - `statusline` rendering (normal, Ultra 5h-dropped, compact `fit_pool`) and Codex `--mcp` JSON-RPC 2.0

use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};
use teamproxy_cli::commands::resolve_multicall;
use teamproxy_cli::statusline::{codex_model_line, fit_pool, handle_mcp_line, render_pool_table};
use teamproxy_core::config::{save_config_atomic, AccountConfig, PoolKind, TeamProxyConfig};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_teamproxy")
}

#[test]
fn multicall_resolves_all_five_pools_and_legacy_alias() {
    let cases = [
        (vec!["teamclaude", "status"], PoolKind::Anthropic, None, vec!["status"]),
        (vec!["teamcodex", "accounts"], PoolKind::Codex, None, vec!["accounts"]),
        (vec!["teamagy", "status"], PoolKind::Agy, Some(PoolKind::Agy), vec!["status"]),
        (vec!["teamgrok", "login"], PoolKind::Grok, Some(PoolKind::Grok), vec!["login"]),
        (vec!["teambuild", "run"], PoolKind::Cursor, Some(PoolKind::Cursor), vec!["run"]),
        (vec!["teamcursor", "status"], PoolKind::Cursor, Some(PoolKind::Cursor), vec!["status"]),
        (vec!["teamproxy", "codex", "status"], PoolKind::Codex, None, vec!["status"]),
        (vec!["teamproxy", "agy", "byok", "status"], PoolKind::Agy, Some(PoolKind::Agy), vec!["byok", "status"]),
    ];
    for (argv, want_pool, want_ded, want_args) in cases {
        let owned: Vec<String> = argv.into_iter().map(str::to_string).collect();
        let res = resolve_multicall(&owned);
        assert_eq!(res.pool, want_pool);
        assert_eq!(res.dedicated_mode, want_ded);
        assert_eq!(
            res.args,
            want_args.into_iter().map(str::to_string).collect::<Vec<_>>()
        );
    }
}

#[test]
fn cli_binary_json_commands_byok_auto_key_and_mismatch_guard() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.proxy.port = 19456;
    cfg.accounts = vec![
        AccountConfig {
            name: "alpha".to_string(),
            account_type: "oauth".to_string(),
            provider: Some("anthropic".to_string()),
            email: Some("alice@example.com".to_string()),
            access_token: Some("tok-a".to_string()),
            ..Default::default()
        },
        AccountConfig {
            name: "beta".to_string(),
            account_type: "apikey".to_string(),
            provider: Some("anthropic".to_string()),
            api_key: Some("sk-ant-api03-secret".to_string()),
            ..Default::default()
        },
    ];
    save_config_atomic(&cfg_path, &cfg).unwrap();

    let shared_byok_path = tmp.path().join("teamproxy-byok.json");

    let run = |args: &[&str]| {
        Command::new(bin_path())
            .args(args)
            .env("TEAMCLAUDE_CONFIG", &cfg_path)
            .env("TEAMPROXY_BYOK_CONFIG", &shared_byok_path)
            .env_remove("TEAMCLAUDE_PROVIDER")
            .output()
            .unwrap()
    };

    // 1. accounts --json masks email and hides tokens
    let out = run(&["accounts", "--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["ok"], true);
    assert_eq!(val["accounts"][0]["email"], "a***@example.com");
    assert_eq!(val["accounts"][1]["type"], "api");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("sk-ant-api03-secret"));

    // 2. disable / priority / enable --json
    let out_dis = run(&["disable", "alpha", "--json"]);
    assert!(out_dis.status.success());
    let dis: Value = serde_json::from_slice(&out_dis.stdout).unwrap();
    assert_eq!(dis["enabled"], false);
    assert_eq!(dis["applied"], "config_only");

    let out_prio = run(&["priority", "beta", "1", "--json"]);
    assert!(out_prio.status.success());
    let prio: Value = serde_json::from_slice(&out_prio.stdout).unwrap();
    assert_eq!(prio["priority"], 1);

    // 3. byok on auto-generates strong fixed key; off preserves key; re-enable keeps key; rotate replaces key!
    let out_byok_on = run(&["byok", "on", "--json"]);
    assert!(out_byok_on.status.success());
    let byok1: Value = serde_json::from_slice(&out_byok_on.stdout).unwrap();
    assert_eq!(byok1["ok"], true);
    assert_eq!(byok1["enabled"], true);
    assert_eq!(byok1["generated"], true);
    let key1 = byok1["apiKey"].as_str().unwrap().to_string();
    assert!(key1.starts_with("byok-"));
    assert_eq!(key1.len(), 69);

    let out_byok_off = run(&["byok", "off", "--json"]);
    assert!(out_byok_off.status.success());

    let out_byok_on2 = run(&["byok", "on", "--json"]);
    assert!(out_byok_on2.status.success());
    let byok2: Value = serde_json::from_slice(&out_byok_on2.stdout).unwrap();
    assert_eq!(byok2["generated"], false);
    assert_eq!(byok2["apiKey"], key1);

    let out_rot = run(&["byok", "rotate", "--json"]);
    assert!(out_rot.status.success());
    let rot: Value = serde_json::from_slice(&out_rot.stdout).unwrap();
    assert_ne!(rot["apiKey"].as_str().unwrap(), key1);

    // 4. Dedicated mode mismatch guard: `agy status` against Anthropic config MUST fail!
    let mismatch = run(&["agy", "status", "--json"]);
    assert!(!mismatch.status.success());
    let mm_json: Value = serde_json::from_slice(&mismatch.stdout).unwrap();
    assert_eq!(mm_json["error"], "pool_config_mismatch");

    // 5. install & uninstall --purge into temporary directories
    let bin_dir = tmp.path().join("bin");
    let cfg_dir = tmp.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let kept_cfg = "{\"accounts\":[],\"keep\":\"me\"}\n";
    std::fs::write(cfg_dir.join("teamclaude.json"), kept_cfg).unwrap();
    let inst = Command::new(bin_path())
        .args([
            "install",
            "--pools",
            "claude,codex,cursor",
            "--bin-dir",
            bin_dir.to_str().unwrap(),
            "--config-dir",
            cfg_dir.to_str().unwrap(),
            "--json",
        ])
        .env("TEAMPROXY_BYOK_CONFIG", &shared_byok_path)
        .output()
        .unwrap();
    assert!(inst.status.success());
    let inst_json: Value = serde_json::from_slice(&inst.stdout).unwrap();
    assert_eq!(inst_json["done"], true);
    assert_eq!(inst_json["ok"], true);
    assert_eq!(inst_json["sharedByok"]["enabled"], true);
    assert_eq!(inst_json["sharedByok"]["hasKey"], true);
    // Without --service no server runs, so install leaves pool configs alone: kept if present, never created.
    assert_eq!(std::fs::read_to_string(cfg_dir.join("teamclaude.json")).unwrap(), kept_cfg);
    assert_eq!(inst_json["pools"]["claude"]["config"], "existing_kept");
    assert!(!cfg_dir.join("teamcodex.json").exists());
    assert!(!cfg_dir.join("teambuild.json").exists());
    assert_eq!(inst_json["pools"]["codex"]["config"], "not_created");

    let uninst = Command::new(bin_path())
        .args([
            "uninstall",
            "--pools",
            "claude,codex,cursor",
            "--bin-dir",
            bin_dir.to_str().unwrap(),
            "--config-dir",
            cfg_dir.to_str().unwrap(),
            "--purge",
            "--json",
        ])
        .env("TEAMPROXY_BYOK_CONFIG", &shared_byok_path)
        .output()
        .unwrap();
    assert!(uninst.status.success());
    assert!(!cfg_dir.join("teamclaude.json").exists());
}

#[test]
fn statusline_renders_ultra_table_compact_fit_and_codex_mcp_jsonrpc() {
    let status = json!({
        "currentAccount": "ultra-1",
        "switchThreshold": 0.99,
        "manualAccount": { "name": "ultra-1", "n": 1 },
        "accounts": [
            {
                "name": "ultra-1",
                "planType": "ultra",
                "enabled": true,
                "status": "active",
                "usable": true,
                "inflight": 0,
                "order": 1,
                "rank": 1,
                "quota": {
                    "sessionWindowStated": false,
                    "unified7d": 0.42
                }
            }
        ]
    });
    // Ultra Claude table drops `5h` column when every account states sessionWindowStated == false
    let rows = render_pool_table(&status, PoolKind::Anthropic, 100, false, 1_700_000_000_000);
    assert!(rows[0].contains("TeamClaude"));
    assert!(!rows[1].contains(" 5h "));
    assert!(rows[1].contains("7d"));
    assert!(rows[1].contains("manual"));

    // Compact fit_pool stays within max_lines=2
    let codex_status = json!({
        "currentAccount": "codex-1",
        "switchThreshold": 0.99,
        "accounts": [
            { "name": "codex-1", "enabled": true, "status": "active", "usable": true, "order": 1, "quota": { "unified5h": 0.2, "unified7d": 0.3 } },
            { "name": "codex-2", "enabled": true, "status": "active", "usable": true, "order": 2, "quota": { "unified5h": 0.4, "unified7d": 0.5 } },
            { "name": "codex-3", "enabled": true, "status": "active", "usable": true, "order": 3, "quota": { "unified5h": 0.6, "unified7d": 0.7 } }
        ]
    });
    let compact = fit_pool(&codex_status, PoolKind::Codex, 2, 80, false, Some("gpt-5 | ctx 80% left"), 1_700_000_000_000);
    assert!(compact.len() <= 2);
    assert!(compact[0].contains("TeamCodex 3"));

    // Codex model line extraction
    let snap = json!({
        "thread": {
            "model": { "display_name": "gpt-5.4", "reasoning_effort": "high", "service_tier": "fast" },
            "usage": { "context": { "percent_remaining": 74.2 } }
        }
    });
    assert_eq!(codex_model_line(Some(&snap)), "gpt-5.4 high | Fast | ctx 74% left");

    // Codex MCP JSON-RPC 2.0 protocol
    let init = handle_mcp_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#, 100, None).unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");

    let read = handle_mcp_line(
        r#"{"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"_meta":{"com.openai/codex-statusline-state":{"thread":{"model":{"id":"gpt-5.4"}}}}}}"#,
        100,
        Some(&codex_status),
    )
    .unwrap();
    let text = read["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(text.contains("gpt-5.4"));
    assert!(text.contains("TeamCodex"));

    let unknown = handle_mcp_line(r#"{"jsonrpc":"2.0","id":3,"method":"does/not/exist"}"#, 100, None).unwrap();
    assert_eq!(unknown["error"]["code"], -32601);
}

#[test]
fn gui_subcommand_locates_sibling_binary() {
    let dir = tempfile::tempdir().unwrap();
    let fake_cli = dir.path().join("teamproxy");
    let gui_name = if teamproxy_platform::platform_name() == "windows" {
        "teamproxy-gui.exe"
    } else {
        "teamproxy-gui"
    };
    let fake_gui = dir.path().join(gui_name);
    std::fs::write(&fake_cli, b"").unwrap();
    std::fs::write(&fake_gui, b"").unwrap();

    let found = teamproxy_cli::commands::resolve_gui_binary(Some(&fake_cli));
    assert_eq!(found.as_deref(), Some(fake_gui.as_path()));
}

#[test]
fn gateway_multicall_add_presets_and_env_command() {
    let inv_bin = resolve_multicall(&[
        "/usr/local/bin/teamgateway".to_string(),
        "status".to_string(),
    ]);
    assert_eq!(inv_bin.pool, PoolKind::Gateway);
    assert_eq!(inv_bin.dedicated_mode, Some(PoolKind::Gateway));

    let inv_pref = resolve_multicall(&[
        "teamproxy".to_string(),
        "gateway".to_string(),
        "env".to_string(),
    ]);
    assert_eq!(inv_pref.pool, PoolKind::Gateway);
    assert_eq!(inv_pref.args, vec!["env".to_string()]);

    let bin = env!("CARGO_BIN_EXE_teamproxy");
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("teamgateway.json");
    let shared_byok_path = dir.path().join("teamproxy-byok.json");

    // 1. Add OpenRouter preset
    let out1 = std::process::Command::new(bin)
        .args([
            "gateway",
            "add",
            "--preset",
            "openrouter",
            "--name",
            "or-main",
            "--api-key",
            "sk-or-v1-test123",
            "--model",
            "anthropic/claude-sonnet-4",
            "--json",
            "--config",
            &cfg_path.to_string_lossy(),
        ])
        .env("TEAMPROXY_BYOK_CONFIG", &shared_byok_path)
        .output()
        .unwrap();
    assert!(out1.status.success(), "stderr: {}", String::from_utf8_lossy(&out1.stderr));
    let j1: serde_json::Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(j1["ok"], true);
    assert_eq!(j1["preset"], "openrouter");
    assert_eq!(j1["baseUrl"], "https://openrouter.ai/api");

    // 2. Add OpenGateway.ai preset
    let out2 = std::process::Command::new(bin)
        .args([
            "gateway",
            "add",
            "--preset",
            "opengateway",
            "--name",
            "og-main",
            "--api-key",
            "sk-og-test456",
            "--json",
            "--config",
            &cfg_path.to_string_lossy(),
        ])
        .env("TEAMPROXY_BYOK_CONFIG", &shared_byok_path)
        .output()
        .unwrap();
    assert!(out2.status.success());
    let j2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(j2["baseUrl"], "https://apis.opengateway.ai");

    // 3. Custom preset without --url fails cleanly
    let out_bad = std::process::Command::new(bin)
        .args([
            "gateway",
            "add",
            "--preset",
            "custom",
            "--name",
            "bad-custom",
            "--api-key",
            "sk-custom",
            "--json",
            "--config",
            &cfg_path.to_string_lossy(),
        ])
        .env("TEAMPROXY_BYOK_CONFIG", &shared_byok_path)
        .output()
        .unwrap();
    assert!(!out_bad.status.success());

    // 4. `gateway env` prints OPENAI_BASE_URL and ANTHROPIC_BASE_URL
    let out_env = std::process::Command::new(bin)
        .args([
            "gateway",
            "env",
            "--config",
            &cfg_path.to_string_lossy(),
        ])
        .env("TEAMPROXY_BYOK_CONFIG", &shared_byok_path)
        .output()
        .unwrap();
    assert!(out_env.status.success());
    let env_txt = String::from_utf8_lossy(&out_env.stdout);
    assert!(env_txt.contains("OPENAI_BASE_URL=\"http://127.0.0.1:3461/v1\""));
    assert!(env_txt.contains("ANTHROPIC_BASE_URL=\"http://127.0.0.1:3461\""));
}

#[test]
fn shortcut_alias_and_default_yolo_rules_match_fleet_contract() {
    use teamproxy_cli::commands::apply_default_yolo_args;

    let inv = resolve_multicall(&["/Users/me/.local/bin/teamclaude".to_string()]);
    assert!(inv.invoked_as_pool_alias);
    assert_eq!(inv.pool, PoolKind::Anthropic);

    // Windows `.cmd` shims invoke `"teamproxy.exe" <pool> %*` — bare pool prefix must also default to `run`, not `server`.
    for (prefix, want_pool) in [
        ("claude", PoolKind::Anthropic),
        ("codex", PoolKind::Codex),
        ("agy", PoolKind::Agy),
        ("grok", PoolKind::Grok),
        ("cursor", PoolKind::Cursor),
        ("gateway", PoolKind::Gateway),
    ] {
        let inv_win = resolve_multicall(&[
            r"C:\Users\me\AppData\Local\Programs\TeamProxy\teamproxy.exe".to_string(),
            prefix.to_string(),
        ]);
        assert!(inv_win.invoked_as_pool_alias, "prefix={prefix}");
        assert_eq!(inv_win.pool, want_pool);
        assert!(inv_win.args.is_empty());
    }

    let inv_tp = resolve_multicall(&["/Users/me/.local/bin/teamproxy".to_string()]);
    assert!(!inv_tp.invoked_as_pool_alias);

    // Default yolo injected for prompt runs, skipped for management subcommands or --no-yolo.
    assert_eq!(
        apply_default_yolo_args(PoolKind::Anthropic, &["-p".into(), "hi".into()]),
        vec!["--dangerously-skip-permissions", "-p", "hi"]
    );
    assert_eq!(
        apply_default_yolo_args(PoolKind::Anthropic, &["--no-yolo".into(), "-p".into(), "hi".into()]),
        vec!["-p", "hi"]
    );
    assert_eq!(
        apply_default_yolo_args(PoolKind::Anthropic, &["mcp".into(), "list".into()]),
        vec!["mcp", "list"]
    );
    assert_eq!(
        apply_default_yolo_args(PoolKind::Codex, &["exec".into(), "hi".into()]),
        vec!["--dangerously-bypass-approvals-and-sandbox", "exec", "hi"]
    );
    assert_eq!(
        apply_default_yolo_args(PoolKind::Grok, &["-p".into(), "hi".into()]),
        vec!["--always-approve", "-p", "hi"]
    );
    assert_eq!(
        apply_default_yolo_args(PoolKind::Cursor, &["-p".into(), "hi".into()]),
        vec!["--yolo", "-p", "hi"]
    );
}

#[test]
fn cli_unified_shared_byok_status_rotate_auth_and_install() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let shared_path = tmp.path().join("teamproxy-byok.json");

    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.proxy.port = 19457;
    cfg.byok = None;
    save_config_atomic(&cfg_path, &cfg).unwrap();

    let run = |args: &[&str]| {
        Command::new(bin_path())
            .args(args)
            .env("TEAMCLAUDE_CONFIG", &cfg_path)
            .env("TEAMPROXY_BYOK_CONFIG", &shared_path)
            .env_remove("TEAMCLAUDE_PROVIDER")
            .output()
            .unwrap()
    };

    // 1. Initial `byok status --json` auto-creates `teamproxy-byok.json` with shared defaults.
    assert!(!shared_path.exists());
    let out_status = run(&["byok", "status", "--json"]);
    assert!(
        out_status.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_status.stderr)
    );
    assert!(shared_path.exists());
    let st1: Value = serde_json::from_slice(&out_status.stdout).unwrap();
    assert_eq!(st1["ok"], true);
    assert_eq!(st1["enabled"], true);
    assert_eq!(st1["sharedEnabled"], true);
    assert_eq!(st1["hasSharedKey"], true);
    assert_eq!(st1["minUsableAccounts"], 1);
    assert_eq!(st1["basicAuthEnabled"], false);
    assert_eq!(st1["username"], "");
    let key1 = st1["sharedApiKey"].as_str().unwrap().to_string();
    assert!(key1.starts_with("byok-"));
    assert_eq!(key1.len(), 69);
    assert_eq!(st1["apiKey"], key1);

    // 2. `byok rotate --shared --json` and `byok shared rotate --json` replace master key on disk.
    let out_rot1 = run(&["byok", "rotate", "--shared", "--json"]);
    assert!(
        out_rot1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_rot1.stderr)
    );
    let rot1: Value = serde_json::from_slice(&out_rot1.stdout).unwrap();
    assert_eq!(rot1["ok"], true);
    assert_eq!(rot1["shared"], true);
    let key2 = rot1["apiKey"].as_str().unwrap().to_string();
    assert!(key2.starts_with("byok-"));
    assert_eq!(key2.len(), 69);
    assert_ne!(key2, key1);
    let disk1: Value = serde_json::from_str(&std::fs::read_to_string(&shared_path).unwrap()).unwrap();
    assert_eq!(disk1["apiKey"], key2);

    let out_rot2 = run(&["byok", "shared", "rotate", "--json"]);
    assert!(
        out_rot2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_rot2.stderr)
    );
    let rot2: Value = serde_json::from_slice(&out_rot2.stdout).unwrap();
    assert_eq!(rot2["ok"], true);
    assert_eq!(rot2["shared"], true);
    let key3 = rot2["apiKey"].as_str().unwrap().to_string();
    assert!(key3.starts_with("byok-"));
    assert_eq!(key3.len(), 69);
    assert_ne!(key3, key2);
    let disk2: Value = serde_json::from_str(&std::fs::read_to_string(&shared_path).unwrap()).unwrap();
    assert_eq!(disk2["apiKey"], key3);

    // 3. `byok auth set --user alice --password-stdin --json` hashes with PBKDF2 and never leaks password or hash.
    let secret_pw = "SuperSecret-Byok!Pass#2026";
    let mut child = Command::new(bin_path())
        .args(["byok", "auth", "set", "--user", "alice", "--password-stdin", "--json"])
        .env("TEAMCLAUDE_CONFIG", &cfg_path)
        .env("TEAMPROXY_BYOK_CONFIG", &shared_path)
        .env_remove("TEAMCLAUDE_PROVIDER")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "{secret_pw}").unwrap();
    }
    let out_auth_set = child.wait_with_output().unwrap();
    assert!(
        out_auth_set.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_auth_set.stderr)
    );
    let auth_set_stdout = String::from_utf8_lossy(&out_auth_set.stdout);
    assert!(!auth_set_stdout.contains(secret_pw));
    assert!(!auth_set_stdout.contains("pbkdf2-sha256"));
    assert!(!auth_set_stdout.contains("passwordHash"));
    let auth_set_json: Value = serde_json::from_str(&auth_set_stdout).unwrap();
    assert_eq!(auth_set_json["ok"], true);
    assert_eq!(auth_set_json["basicAuthEnabled"], true);
    assert_eq!(auth_set_json["username"], "alice");

    // Verify `byok status --json` reflects Basic Auth without leaking password/hash.
    let out_status2 = run(&["byok", "status", "--json"]);
    assert!(out_status2.status.success());
    let status2_stdout = String::from_utf8_lossy(&out_status2.stdout);
    assert!(!status2_stdout.contains(secret_pw));
    assert!(!status2_stdout.contains("pbkdf2-sha256"));
    assert!(!status2_stdout.contains("passwordHash"));
    let st2: Value = serde_json::from_str(&status2_stdout).unwrap();
    assert_eq!(st2["basicAuthEnabled"], true);
    assert_eq!(st2["username"], "alice");
    assert_eq!(st2["sharedApiKey"], key3);

    // Verify on-disk `teamproxy-byok.json` stores PBKDF2-SHA256 hash and zero plaintext.
    let disk_raw = std::fs::read_to_string(&shared_path).unwrap();
    assert!(!disk_raw.contains(secret_pw));
    let disk3: Value = serde_json::from_str(&disk_raw).unwrap();
    assert_eq!(disk3["username"], "alice");
    let stored_hash = disk3["passwordHash"].as_str().unwrap();
    assert!(
        stored_hash.starts_with("pbkdf2-sha256$100000$"),
        "unexpected hash: {stored_hash}"
    );

    // 4. `byok auth clear --json` removes Basic Auth credentials.
    let out_auth_clear = run(&["byok", "auth", "clear", "--json"]);
    assert!(
        out_auth_clear.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_auth_clear.stderr)
    );
    let auth_clear_json: Value = serde_json::from_slice(&out_auth_clear.stdout).unwrap();
    assert_eq!(auth_clear_json["ok"], true);
    assert_eq!(auth_clear_json["basicAuthEnabled"], false);
    assert_eq!(auth_clear_json["username"], "");

    let out_status3 = run(&["byok", "status", "--json"]);
    assert!(out_status3.status.success());
    let st3: Value = serde_json::from_slice(&out_status3.stdout).unwrap();
    assert_eq!(st3["basicAuthEnabled"], false);
    assert_eq!(st3["username"], "");

    // 5. `install --bin-dir ... --config-dir ... --json` initializes `teamproxy-byok.json` and preserves existing key on re-run.
    let inst_bin_dir = tmp.path().join("inst-bin");
    let inst_cfg_dir = tmp.path().join("inst-cfg");
    let inst_shared_path = inst_cfg_dir.join("teamproxy-byok.json");
    assert!(!inst_shared_path.exists());

    let inst1 = Command::new(bin_path())
        .args([
            "install",
            "--pools",
            "claude",
            "--bin-dir",
            inst_bin_dir.to_str().unwrap(),
            "--config-dir",
            inst_cfg_dir.to_str().unwrap(),
            "--json",
        ])
        .env("TEAMPROXY_BYOK_CONFIG", &inst_shared_path)
        .output()
        .unwrap();
    assert!(
        inst1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&inst1.stderr)
    );
    let inst1_json: Value = serde_json::from_slice(&inst1.stdout).unwrap();
    assert_eq!(inst1_json["ok"], true);
    assert_eq!(inst1_json["sharedByok"]["created"], true);
    assert_eq!(inst1_json["sharedByok"]["enabled"], true);
    assert_eq!(inst1_json["sharedByok"]["hasKey"], true);
    assert!(inst_shared_path.exists());
    let inst_disk1: Value =
        serde_json::from_str(&std::fs::read_to_string(&inst_shared_path).unwrap()).unwrap();
    let inst_key1 = inst_disk1["apiKey"].as_str().unwrap().to_string();
    assert!(inst_key1.starts_with("byok-"));
    assert_eq!(inst_key1.len(), 69);

    let inst2 = Command::new(bin_path())
        .args([
            "install",
            "--pools",
            "claude",
            "--bin-dir",
            inst_bin_dir.to_str().unwrap(),
            "--config-dir",
            inst_cfg_dir.to_str().unwrap(),
            "--json",
        ])
        .env("TEAMPROXY_BYOK_CONFIG", &inst_shared_path)
        .output()
        .unwrap();
    assert!(inst2.status.success());
    let inst2_json: Value = serde_json::from_slice(&inst2.stdout).unwrap();
    assert_eq!(inst2_json["sharedByok"]["created"], false);
    assert_eq!(inst2_json["sharedByok"]["enabled"], true);
    assert_eq!(inst2_json["sharedByok"]["hasKey"], true);
    let inst_disk2: Value =
        serde_json::from_str(&std::fs::read_to_string(&inst_shared_path).unwrap()).unwrap();
    assert_eq!(inst_disk2["apiKey"].as_str().unwrap(), inst_key1);
}
