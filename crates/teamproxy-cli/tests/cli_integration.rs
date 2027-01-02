//! Integration tests for `teamproxy-cli`:
//! - Multicall `argv[0]` & subcommand prefix resolution
//! - Actual binary execution (`accounts`, `status`, `enable`, `disable`, `priority`, `remove`,
//!   `byok on|off|rotate|status`, `remote token`, `install`/`uninstall`, `pool_config_mismatch`)
//! - `statusline` rendering (normal, Ultra 5h-dropped, compact `fit_pool`) and Codex `--mcp` JSON-RPC 2.0

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use teamproxy_cli::commands::resolve_multicall;
use teamproxy_cli::statusline::{codex_model_line, fit_pool, handle_mcp_line, render_pool_table};
use teamproxy_core::config::{
    save_config_atomic, write_server_state, AccountConfig, PoolKind, RemoteClientConfig,
    ServerStateFile, TeamProxyConfig,
};
use teamproxy_testkit::{
    closed_port, daemon_port, wait_child, wait_child_or_kill, wait_until_blocking, ReservedPort, HANG_GUARD,
    NEVER_HAPPENS,
};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_teamproxy")
}

/// One request a [`MockServer`] received.
#[derive(Debug, Clone)]
struct SeenRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

/// Minimal loopback HTTP/1.1 server (no external traffic). `route(method, path)` returns
/// `(status, json body)`; every request is recorded. Dropping it stops the accept loop.
struct MockServer {
    port: u16,
    seen: Arc<Mutex<Vec<SeenRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockServer {
    fn start<F>(route: F) -> Self
    where
        F: Fn(&str, &str) -> (u16, Value) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen2, stop2) = (seen.clone(), stop.clone());
        let route = Arc::new(route);
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                // `Drop` sets `stop`, then connects once to wake this blocking accept.
                if stop2.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(stream) = stream {
                    let _ = serve_one(stream, &*route, &seen2);
                }
            }
        });
        Self { port, seen, stop, handle: Some(handle) }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn seen(&self) -> Vec<SeenRequest> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_one(
    stream: TcpStream,
    route: &(dyn Fn(&str, &str) -> (u16, Value) + Send + Sync),
    seen: &Mutex<Vec<SeenRequest>>,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(HANG_GUARD))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().to_string());
            if k == "content-length" {
                content_length = v.parse().unwrap_or(0);
            }
            headers.push((k, v));
        }
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;
    seen.lock().unwrap().push(SeenRequest {
        method: method.clone(),
        path: path.clone(),
        headers,
        body: String::from_utf8_lossy(&body).to_string(),
    });
    let (status, json_body) = route(&method, &path);
    let text = json_body.to_string();
    let mut out = stream;
    write!(
        out,
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
        text.len()
    )?;
    out.flush()
}

/// The remote `/teamproxy/status` schema (as built by `teamproxy_server::remote::build_teamproxy_status`).
fn remote_status_body() -> Value {
    json!({
        "pool": "claude",
        "version": "2.0.18",
        "manualAccount": null,
        "byok": null,
        "accounts": [
            {
                "n": 1, "name": "alpha", "tag": "max", "enabled": true, "active": true,
                "priority": null, "order": 1, "rank": 1, "state": "ready", "usable": true,
                "session": { "pct": 42, "resetsAt": null }, "fiveHourWindow": true,
                "weekly": { "pct": 73, "resetsAt": null }, "stale": false, "errorReason": null
            },
            {
                "n": 2, "name": "beta", "tag": "pro", "enabled": true, "active": false,
                "priority": null, "order": 2, "rank": 2, "state": "error", "usable": false,
                "session": null, "fiveHourWindow": null, "weekly": null, "stale": false,
                "errorReason": "auth-revoked"
            }
        ]
    })
}

/// A Claude config in remote client mode pointing at `url`, under a throwaway HOME.
fn remote_client_env(url: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    cfg.client = Some(RemoteClientConfig {
        url: url.to_string(),
        token: "remote-token-abc".to_string(),
        extra: Default::default(),
    });
    save_config_atomic(&cfg_path, &cfg).unwrap();
    (tmp, cfg_path)
}

fn run_in(home: &std::path::Path, cfg_path: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(bin_path())
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("TEAMCLAUDE_CONFIG", cfg_path)
        .env("TEAMPROXY_BYOK_CONFIG", home.join("teamproxy-byok.json"))
        .env_remove("TEAMCLAUDE_PROVIDER")
        .env_remove("TEAMCLAUDE_HUD")
        .env_remove("TEAMCLAUDE_STATUSLINE_WRAPPED")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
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
    // A closed port (here and in every `--purge` test): purge keeps a config whose port is held by a
    // server it cannot verify, and a real pool server may hold the default port on this machine.
    let kept_cfg = format!("{{\"proxy\":{{\"port\":{}}},\"accounts\":[],\"keep\":\"me\"}}\n", closed_port());
    std::fs::write(cfg_dir.join("teamclaude.json"), &kept_cfg).unwrap();
    let inst = Command::new(bin_path())
        .args([
            "install",
            "--no-clis",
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
    // The generic `teamproxy` name is linked next to the pool aliases.
    assert_eq!(inst_json["selfLink"]["name"], "teamproxy", "{inst_json}");
    assert_eq!(inst_json["selfLink"]["status"], "linked", "{inst_json}");
    assert!(inst_json["pools"]["claude"].get("legacyRetired").is_none(), "{inst_json}");

    let uninst = Command::new(bin_path())
        .args([
            "uninstall",
            "--pools",
            "claude,codex",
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
    // A non-default config dir does not own the machine's OS services: none were touched.
    let uninst_json: Value = serde_json::from_slice(&uninst.stdout).unwrap();
    for pool in ["claude", "codex"] {
        assert_eq!(
            uninst_json["services"][pool]["action"], "skipped_not_owned",
            "{pool}: {uninst_json}"
        );
    }
    // `cursor` still remains in `bin_dir`: a partial uninstall keeps the generic link.
    assert_eq!(uninst_json["selfLink"], "kept_other_pools", "{uninst_json}");

    // Removing the last remaining pool (`cursor`) now removes the generic `teamproxy` link too.
    let uninst_last = Command::new(bin_path())
        .args([
            "uninstall",
            "--pools",
            "cursor",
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
    assert!(uninst_last.status.success());
    let uninst_last_json: Value = serde_json::from_slice(&uninst_last.stdout).unwrap();
    assert_eq!(uninst_last_json["services"]["cursor"]["action"], "skipped_not_owned");
    assert_eq!(uninst_last_json["selfLink"], "removed", "{uninst_last_json}");
}

#[test]
fn full_uninstall_removes_the_teamproxy_link_but_never_a_real_binary() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(bin_path())
            .args(args)
            .args(["--bin-dir", bin_dir.to_str().unwrap(), "--config-dir", cfg_dir.to_str().unwrap(), "--json"])
            .env("HOME", tmp.path())
            .env("TEAMPROXY_BYOK_CONFIG", tmp.path().join("teamproxy-byok.json"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?} stderr: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let inst = run(&["install", "--no-clis"]);
    assert_eq!(inst["selfLink"]["status"], "linked", "{inst}");
    // Re-running install finds the link already pointing at this binary.
    assert_eq!(run(&["install", "--no-clis"])["selfLink"]["status"], "already_target");
    let link = bin_dir.join("teamproxy");
    let link_is_symlink = link.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink());
    let un = run(&["uninstall"]);
    if link_is_symlink {
        assert_eq!(un["selfLink"], "removed", "{un}");
        assert!(link.symlink_metadata().is_err(), "link must be gone");
    }

    // A real binary named `teamproxy` in the link folder is never replaced nor deleted.
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::write(&link, b"real binary").unwrap();
    assert_eq!(run(&["install", "--no-clis"])["selfLink"]["status"], "kept_existing_binary");
    // The text output says so too (L16).
    let text = Command::new(bin_path())
        .args(["install", "--no-clis", "--bin-dir", bin_dir.to_str().unwrap(), "--config-dir", cfg_dir.to_str().unwrap()])
        .env("HOME", tmp.path())
        .env("TEAMPROXY_BYOK_CONFIG", tmp.path().join("teamproxy-byok.json"))
        .output()
        .unwrap();
    assert!(text.status.success(), "stderr: {}", String::from_utf8_lossy(&text.stderr));
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(stdout.contains("기존 실물 바이너리 보존"), "{stdout}");
    assert_eq!(run(&["uninstall"])["selfLink"], "kept_real_binary");
    assert_eq!(std::fs::read(&link).unwrap(), b"real binary");
}

/// A binary run from a temp folder (or a disk image) will be gone: `install` links nothing to it.
#[test]
fn install_refuses_a_binary_that_will_not_last() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let bin = home.join(format!("teamproxy{}", std::env::consts::EXE_SUFFIX));
    if std::fs::hard_link(bin_path(), &bin).is_err() {
        std::fs::copy(bin_path(), &bin).unwrap();
    }
    let (bin_dir, cfg_dir) = (home.join("bin"), home.join("cfg"));
    let args =
        ["install", "--no-clis", "--json", "--bin-dir", bin_dir.to_str().unwrap(), "--config-dir", cfg_dir.to_str().unwrap()];
    let out = run_isolated(&mut isolated_cli_command_with_bin(&bin, home, &args));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((out.status.code(), &v["done"]), (Some(1), &Value::Bool(true)), "{v}");
    assert!(v.to_string().contains("임시 폴더"), "{v}");
    assert!(!bin_dir.exists(), "no command was linked");
}

#[test]
fn json_after_double_dash_is_not_teamproxys_and_errors_end_with_done() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    std::fs::write(&cfg_path, "{ not json").unwrap();
    // `--json` before `--`: the error is one terminal JSON line (`done` + `ok:false`).
    let out = run_in(tmp.path(), &cfg_path, &["status", "--json", "--config", cfg_path.to_str().unwrap()]);
    assert!(!out.status.success());
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["done"], true, "{j}");
    assert_eq!(j["ok"], false);
    assert_eq!(j["error"], "config_error");
    // `--json` after `--` belongs to the pool CLI: teamproxy answers in text on stderr, stdout empty.
    let out = run_in(tmp.path(), &cfg_path, &["status", "--config", cfg_path.to_str().unwrap(), "--", "--json"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "stdout: {}", String::from_utf8_lossy(&out.stdout));
    assert!(String::from_utf8_lossy(&out.stderr).contains("설정을 읽지 못했습니다"));
}

/// Recursively snapshot every directory and regular-file byte content under `root`
/// (relative paths) so read-only commands can be proved to leave the entire isolated `HOME` untouched.
fn snapshot_tree(root: &std::path::Path) -> std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>> {
    fn walk(
        base: &std::path::Path,
        dir: &std::path::Path,
        out: &mut std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>>,
    ) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path.strip_prefix(base).unwrap().to_path_buf();
            let ft = entry.file_type().unwrap();
            if ft.is_dir() {
                out.insert(rel, None);
                walk(base, &path, out);
            } else if ft.is_file() {
                out.insert(rel, Some(std::fs::read(&path).unwrap()));
            } else {
                out.insert(rel, Some(b"<non-regular>".to_vec()));
            }
        }
    }
    let mut map = std::collections::BTreeMap::new();
    walk(root, root, &mut map);
    map
}

#[test]
fn doctor_runs_read_only_without_a_server_and_reports_json() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    // Claude: a config with remote sharing on and nobody allowed (403 lockout), and one account
    // the config itself marks as parked.
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    cfg.remote = Some(teamproxy_core::config::RemoteConfig { enabled: true, ..Default::default() });
    cfg.accounts = vec![AccountConfig {
        name: "org".into(),
        account_type: "oauth".into(),
        subscription_disabled: Some(true),
        ..Default::default()
    }];
    let claude_cfg = cfg_dir.join("teamclaude.json");
    save_config_atomic(&claude_cfg, &cfg).unwrap();
    // Codex: broken JSON. Grok: no config. Both are looked for on their default ports, whoever
    // holds those: no assertion below depends on it.
    std::fs::write(cfg_dir.join("teamcodex.json"), "{ broken").unwrap();
    close_missing_pools(&cfg_dir);
    std::fs::remove_file(cfg_dir.join("teamgrok.json")).unwrap();
    let before_tree = snapshot_tree(tmp.path());

    let child = Command::new(bin_path())
        .args(["doctor", "--json", "--config-dir", cfg_dir.to_str().unwrap()])
        .env("HOME", tmp.path())
        .env("USERPROFILE", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
        .env("TEAMPROXY_BYOK_CONFIG", tmp.path().join("teamproxy-byok.json"))
        .env("PATH", tmp.path().join("empty-path"))
        .env_remove("TEAMCLAUDE_CONFIG")
        .env_remove("TEAMCLAUDE_PROVIDER")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = wait_child(child);
    // Errors found → exit 1, but the report is complete JSON.
    assert_eq!(out.status.code(), Some(1), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["ok"], false);
    let checks = j["checks"].as_array().unwrap();
    let find = |area: &str, pool: Option<&str>, level: &str| {
        checks.iter().find(|c| {
            c["area"] == area && c["level"] == level && pool.is_none_or(|p| c["pool"] == p)
        })
    };
    // (a) configs: broken codex JSON is an error, missing pools are info, shared BYOK missing.
    assert!(find("config", Some("codex"), "error").is_some(), "{j}");
    assert!(find("config", Some("grok"), "info").is_some(), "{j}");
    assert!(find("config", Some("claude"), "ok").is_some(), "{j}");
    assert!(find("byok", None, "warn").is_some(), "{j}");
    // (b) no server anywhere.
    assert!(find("server", Some("claude"), "info").is_some(), "{j}");
    // (d) the 403 lockout with its fix.
    let lock = find("remote", Some("claude"), "error").expect("remote lockout reported");
    assert!(lock["fix"].as_str().unwrap().contains("--allow-login"), "{lock}");
    // (e) the parked account with Korean text and a recovery command.
    let acct = find("account", Some("claude"), "warn").expect("account reported");
    assert!(acct["message"].as_str().unwrap().contains("조직 구독 접근이 거부되었습니다"), "{acct}");
    assert!(acct["fix"].as_str().unwrap().contains("teamclaude subscription org ok"), "{acct}");
    // (f) an empty PATH: the multicall names and external CLIs are reported missing.
    let path = find("path", None, "warn").expect("missing multicall names reported");
    assert!(path["message"].as_str().unwrap().contains("teamproxy"), "{path}");
    assert!(find("cli", None, "info").unwrap()["message"].as_str().unwrap().contains("claude"));

    // Read-only (#64): nothing anywhere under the isolated HOME tree was created, removed, or rewritten.
    assert_eq!(snapshot_tree(tmp.path()), before_tree);

    // Text mode prints the same findings in Korean and is also strictly read-only.
    let text = Command::new(bin_path())
        .args(["doctor", "--config-dir", cfg_dir.to_str().unwrap()])
        .env("HOME", tmp.path())
        .env("USERPROFILE", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
        .env("TEAMPROXY_BYOK_CONFIG", tmp.path().join("teamproxy-byok.json"))
        .env("PATH", tmp.path().join("empty-path"))
        .output()
        .unwrap();
    let t = String::from_utf8_lossy(&text.stdout);
    assert!(t.contains("[오류]") && t.contains("403") && t.contains("결과: 오류"), "{t}");
    assert_eq!(snapshot_tree(tmp.path()), before_tree);
}

#[test]
fn uninstall_of_non_default_config_never_touches_os_services() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let cfg = format!("{{\"proxy\":{{\"port\":{}}},\"accounts\":[]}}\n", closed_port());
    std::fs::write(cfg_dir.join("teamgrok.json"), cfg).unwrap();
    let out = Command::new(bin_path())
        .args([
            "uninstall",
            "--pools",
            "grok,gateway",
            "--bin-dir",
            bin_dir.to_str().unwrap(),
            "--config-dir",
            cfg_dir.to_str().unwrap(),
            "--purge",
            "--json",
        ])
        .env("HOME", tmp.path())
        .env("TEAMPROXY_BYOK_CONFIG", tmp.path().join("teamproxy-byok.json"))
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["services"]["grok"]["action"], "skipped_not_owned", "{j}");
    assert_eq!(j["services"]["gateway"]["action"], "skipped_not_owned", "{j}");
    assert!(j["services"]["grok"].get("label").is_none(), "no service label was acted on: {j}");
    // The config it was pointed at is still purged.
    assert!(!cfg_dir.join("teamgrok.json").exists());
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
    let cfg = config_on_closed_port(PoolKind::Gateway);
    save_config_atomic(&cfg_path, &cfg).unwrap();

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
    let url = format!("http://127.0.0.1:{}", cfg.proxy.port);
    assert!(env_txt.contains(&format!("export OPENAI_BASE_URL='{url}/v1'")), "{env_txt}");
    assert!(env_txt.contains(&format!("export ANTHROPIC_BASE_URL='{url}'")), "{env_txt}");

    // 5. A default model carrying shell syntax is printed as one inert single-quoted word.
    let hostile_cfg = dir.path().join("teamgateway-hostile.json");
    save_config_atomic(&hostile_cfg, &cfg).unwrap();
    let out_add = std::process::Command::new(bin)
        .args([
            "gateway", "add", "--preset", "openrouter", "--name", "evil", "--api-key", "sk-or-v1-x",
            "--model", "m'; touch pwned; echo '$(id)\"", "--json", "--config", &hostile_cfg.to_string_lossy(),
        ])
        .env("TEAMPROXY_BYOK_CONFIG", &shared_byok_path)
        .output()
        .unwrap();
    assert!(out_add.status.success(), "stderr: {}", String::from_utf8_lossy(&out_add.stderr));
    let out_env = std::process::Command::new(bin)
        .args(["gateway", "env", "--config", &hostile_cfg.to_string_lossy()])
        .env("TEAMPROXY_BYOK_CONFIG", &shared_byok_path)
        .output()
        .unwrap();
    let env_txt = String::from_utf8_lossy(&out_env.stdout);
    let model_lines: Vec<&str> = env_txt.lines().filter(|l| l.contains("touch pwned")).collect();
    assert!(!model_lines.is_empty(), "{env_txt}");
    for line in model_lines {
        let (_, value) = line.split_once('=').unwrap();
        assert_eq!(value, r#"'m'\''; touch pwned; echo '\''$(id)"'"#, "{line}");
    }
}

/// `gateway add` without `--api-key` takes the key from standard input, so it never has to be in
/// the process list or the shell history; an empty one adds nothing.
#[test]
fn gateway_add_reads_the_key_from_standard_input() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamgateway.json");
    save_config_atomic(&cfg_path, &config_on_closed_port(PoolKind::Gateway)).unwrap();
    let add = |name: &str, extra: &[&str], piped: &str| {
        let mut args = vec!["gateway", "add", "--name", name, "--json", "--config", cfg_path.to_str().unwrap()];
        args.extend(extra);
        let mut child = isolated_cli_command(tmp.path(), &args).stdin(Stdio::piped()).spawn().unwrap();
        // The write fails when the command is done without reading: that is asserted below.
        let _ = child.stdin.take().unwrap().write_all(piped.as_bytes());
        wait_child(child)
    };
    let keys = || -> Vec<(String, Option<String>)> {
        teamproxy_core::config::load_config(&cfg_path)
            .unwrap()
            .map(|c| c.accounts.into_iter().map(|a| (a.name, a.api_key)).collect())
            .unwrap_or_default()
    };

    let out = add("piped", &[], "sk-or-v1-piped\n");
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{text}");
    assert!(!text.contains("sk-or-v1-piped"), "the key is never printed: {text}");
    assert_eq!(keys(), [("piped".to_string(), Some("sk-or-v1-piped".to_string()))]);

    // The argument still works and wins over standard input.
    let out = add("arg", &["--api-key", "sk-or-v1-arg"], "sk-or-v1-other\n");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(keys()[1], ("arg".to_string(), Some("sk-or-v1-arg".to_string())));

    for (extra, piped) in [(&[][..], "\n"), (&["--api-key", ""], "sk-or-v1-ignored\n")] {
        let out = add("empty", extra, piped);
        assert!(!out.status.success(), "an empty key adds nothing ({extra:?})");
        assert_eq!(keys().len(), 2, "{extra:?}");
    }
}

/// `gateway add --route` stores the paths the account takes, `accounts` shows them, and a prefix
/// that cannot be one adds nothing.
#[test]
fn gateway_add_route_is_stored_shown_and_checked() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamgateway.json");
    save_config_atomic(&cfg_path, &config_on_closed_port(PoolKind::Gateway)).unwrap();
    let add = |name: &str, extra: &[&str]| {
        let mut args = vec!["gateway", "add", "--preset", "custom", "--url", "http://127.0.0.1:8940/v1"];
        args.extend(["--api-key", "sk-local", "--name", name]);
        args.extend(extra);
        run_in(tmp.path(), &cfg_path, &args)
    };
    let on_disk = || -> Value { serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap() };

    let out = add("plain", &["--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let out = add("video", &["--route", "/v1/videos", "--route=/v1/images/", "--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let routes = json!(["/v1/videos", "/v1/images"]);
    let added: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(added["routePrefixes"], routes, "{added}");
    assert_eq!(on_disk()["accounts"][1]["routePrefixes"], routes);
    assert!(on_disk()["accounts"][0].get("routePrefixes").is_none(), "nothing is written without --route");

    let before = on_disk();
    for bad in [
        &["--route", "v1/videos"][..],
        &["--route", "/v1/../x"],
        &["--route", "/v1/%2e%2e"],
        &["--route", "/"],
        &["--route="],
        &["--route", "/v1/videos", "--route"],
        &["--route", "/v1/videos", "--route", "--json"],
    ] {
        let out = add("bad", bad);
        assert_eq!(out.status.code(), Some(2), "{bad:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    let out = add("bad", &["--json", "--route", "v1/videos"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap()["error"], "invalid_route");
    assert_eq!(on_disk(), before, "a refused add writes nothing");

    // Other commands that save the file keep it, and both listings show it.
    assert!(run_in(tmp.path(), &cfg_path, &["gateway", "rename", "video", "영상"]).status.success());
    let out = run_in(tmp.path(), &cfg_path, &["gateway", "accounts", "--json"]);
    let listed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(listed["accounts"][1]["name"], "영상", "{listed}");
    assert_eq!(listed["accounts"][1]["routePrefixes"], routes, "{listed}");
    assert!(listed["accounts"][0].get("routePrefixes").is_none(), "{listed}");
    let out = run_in(tmp.path(), &cfg_path, &["gateway", "accounts"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let lines: Vec<&str> = text.lines().collect();
    assert!(!lines[0].contains("route=") && lines[1].ends_with("route=/v1/videos,/v1/images"), "{text}");
    let out = run_in(tmp.path(), &cfg_path, &["gateway", "add", "--help"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("--route"), "the help names it");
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
            "--no-clis",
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
            "--no-clis",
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

/// The running server of a purged pool is stopped first (it would write its accounts back into the
/// deleted config); the other pools' files stay.
#[test]
fn uninstall_purge_stops_the_running_server_and_deletes_only_that_pool() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    let cfg_path = cfg_dir.join("teamclaude.json");
    save_config_atomic(&cfg_path, &lifecycle_config(PoolKind::Anthropic)).unwrap();
    let other = cfg_dir.join("teamcodex.json");
    std::fs::write(&other, "{\"accounts\":[]}\n").unwrap();
    let _guard = ServerGuard::new(tmp.path(), &cfg_path);
    let read_server_state = teamproxy_core::config::read_server_state;
    let start = ["server", "--daemon", "--port", "0", "--config", cfg_path.to_str().unwrap()];
    let up = run_lifecycle(tmp.path(), &cfg_path, &start);
    assert!(up.status.success(), "stderr: {}", String::from_utf8_lossy(&up.stderr));
    let server = read_server_state(&cfg_path).expect("daemon wrote .server.json");

    let bin_dir = tmp.path().join("bin");
    let args = ["claude", "uninstall", "--purge", "--json", "--config-dir", cfg_dir.to_str().unwrap()];
    let out = run_lifecycle(tmp.path(), &cfg_path, &[&args[..], &["--bin-dir", bin_dir.to_str().unwrap()]].concat());
    assert!(out.status.success(), "stdout: {}", String::from_utf8_lossy(&out.stdout));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((&j["purged"], &j["purgeFailures"]), (&json!(true), &json!([])), "{j}");
    assert!(!teamproxy_platform::is_process_alive(server.pid), "the server still runs");
    assert!(!cfg_path.exists() && read_server_state(&cfg_path).is_none());
    assert!(other.exists());
}

/// A linked config loses only its link: the accounts file behind it stays, and the result says so
/// instead of "deleted".
#[test]
fn uninstall_purge_of_a_linked_config_says_the_real_file_stays() {
    if std::env::consts::FAMILY != "unix" {
        return;
    }
    for as_json in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let (cfg_dir, bin_dir) = (home.join("cfg"), home.join("bin"));
        let real = home.join("dotfiles").join("claude.json");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        save_config_atomic(&real, &config_on_closed_port(PoolKind::Anthropic)).unwrap();
        let cfg_path = cfg_dir.join("teamclaude.json");
        assert!(Command::new("ln").arg("-s").args([&real, &cfg_path]).status().unwrap().success());

        let mut args = vec!["claude", "uninstall", "--purge", "--config-dir", cfg_dir.to_str().unwrap()];
        args.extend(["--bin-dir", bin_dir.to_str().unwrap()]);
        if as_json {
            args.push("--json");
        }
        let out = run_lifecycle(&home, &cfg_path, &args);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "stdout: {stdout}");
        assert!(cfg_path.symlink_metadata().is_err() && real.is_file());
        let kept = if as_json {
            let j: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!((&j["ok"], &j["purged"]), (&json!(true), &json!(false)), "{j}");
            assert_eq!(j["purgeKept"].as_array().map(Vec::len), Some(1), "{j}");
            j["purgeKept"][0].as_str().unwrap().to_string()
        } else {
            assert!(stdout.contains("설정 삭제: false"), "{stdout}");
            stdout.to_string()
        };
        assert!(kept.contains(real.to_str().unwrap()) && kept.contains("남아"), "{kept}");
    }
}

#[test]
fn uninstall_purge_with_mistyped_pool_deletes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    for f in ["teamclaude.json", "teamcodex.json", "teamagy.json"] {
        std::fs::write(cfg_dir.join(f), "{\"accounts\":[]}\n").unwrap();
    }
    for pools in ["claude,cdex", "cdex", "--purge", ""] {
        let mut args = vec!["uninstall", "--bin-dir", bin_dir.to_str().unwrap()];
        args.extend(["--config-dir", cfg_dir.to_str().unwrap()]);
        if pools.is_empty() {
            args.push("--pools");
            args.push("--purge");
        } else {
            args.extend(["--pools", pools, "--purge"]);
        }
        args.push("--json");
        let out = Command::new(bin_path())
            .args(&args)
            .env("HOME", tmp.path())
            .env("TEAMPROXY_BYOK_CONFIG", tmp.path().join("teamproxy-byok.json"))
            .output()
            .unwrap();
        assert!(!out.status.success(), "pools={pools:?} must fail");
        let j: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(j["ok"], false);
        assert_eq!(j["error"], "usage");
        for f in ["teamclaude.json", "teamcodex.json", "teamagy.json"] {
            assert!(cfg_dir.join(f).exists(), "pools={pools:?} deleted {f}");
        }
    }
}

#[test]
fn remote_client_status_accounts_and_statusline_use_remote_schema() {
    let mock = MockServer::start(|method, path| match (method, path) {
        ("GET", "/teamproxy/status") => (200, remote_status_body()),
        ("POST", "/teamproxy/accounts/1/remove") => (200, json!({ "ok": true, "removed": "alpha" })),
        ("POST", "/teamproxy/use/auto") => (403, json!({ "error": { "message": "forbidden" } })),
        ("GET", "/teamproxy/ping") => (200, json!({ "pong": true })),
        _ => (404, json!({ "error": "not_found" })),
    });
    let (home, cfg_path) = remote_client_env(&mock.url());
    let home = home.path();

    // 1. Text status: the error account shows `error`, not `limit`; gauges show real percentages.
    let out = run_in(home, &cfg_path, &["status"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    let beta = text.lines().find(|l| l.contains("beta")).expect("beta row");
    assert!(beta.contains("error") && !beta.contains("limit"), "{beta}");
    let alpha = text.lines().find(|l| l.contains("alpha")).expect("alpha row");
    assert!(alpha.contains("42%") && alpha.contains("73%"), "{alpha}");

    // 2. JSON status: `error` carries the server's errorReason.
    let out = run_in(home, &cfg_path, &["status", "--json"]);
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["currentAccount"], "alpha");
    assert_eq!(j["accounts"][1]["error"], "auth-revoked");
    assert_eq!(j["accounts"][0]["fiveHour"]["usedPct"], 42);

    // 3. statusline reads the remote pool (cfg.client) instead of the local port.
    let out = run_in(
        home,
        &cfg_path,
        &["statusline", "--pool", "claude", "--config", cfg_path.to_str().unwrap(), "--no-color"],
    );
    assert!(out.status.success());
    let line = String::from_utf8_lossy(&out.stdout);
    assert!(line.contains("alpha") && line.contains("beta"), "{line}");
    assert!(line.contains("error"), "{line}");

    // 4. remove in remote mode posts to the remote account route.
    let out = run_in(home, &cfg_path, &["remove", "alpha", "--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["applied"], "remote");
    let seen = mock.seen();
    let rm = seen
        .iter()
        .find(|r| r.path == "/teamproxy/accounts/1/remove")
        .expect("remote remove call");
    assert_eq!(rm.method, "POST");
    assert!(rm.body.contains("alpha"));

    // 5. Not-found in text mode fails with a message, not a JSON blob on stdout.
    let out = run_in(home, &cfg_path, &["disable", "ghost"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "stdout: {}", String::from_utf8_lossy(&out.stdout));
    assert!(String::from_utf8_lossy(&out.stderr).contains("ghost"));

    // 6. `use auto` answered 403 is a failure, never reported as success.
    let out = run_in(home, &cfg_path, &["use", "auto", "--json"]);
    assert!(!out.status.success());
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["ok"], false);
    assert!(j["message"].as_str().unwrap().contains("403"));

    // 7. `api --header` is really sent, to the remote pool, with the remote token.
    let out = run_in(
        home,
        &cfg_path,
        &["api", "GET", "/teamproxy/ping", "--header", "X-Trace-Id: t-123"],
    );
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let seen = mock.seen();
    let ping = seen.iter().find(|r| r.path == "/teamproxy/ping").expect("ping");
    assert!(ping.headers.iter().any(|(k, v)| k == "x-trace-id" && v == "t-123"));
    assert!(ping.headers.iter().any(|(k, v)| k == "x-api-key" && v == "remote-token-abc"));
}

#[test]
fn statusline_uses_port_from_server_state_file() {
    let local_status = json!({
        "currentAccount": "solo",
        "switchThreshold": 0.99,
        "accounts": [{
            "name": "solo", "planType": "max", "enabled": true, "status": "active",
            "usable": true, "inflight": 0, "order": 1,
            "quota": { "unified5h": 0.25, "unified7d": 0.5 }
        }]
    });
    let mock = MockServer::start(move |_, path| {
        if path == "/teamclaude/status" {
            (200, local_status.clone())
        } else {
            (404, json!({}))
        }
    });
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    save_config_atomic(&cfg_path, &cfg).unwrap();
    // The live server bound another port (`server --port`), recorded in `.server.json`.
    write_server_state(
        &cfg_path,
        &ServerStateFile {
            pid: std::process::id(),
            port: mock.port,
            provider: "anthropic".to_string(),
            started_at: "2026-12-10T00:00:00Z".to_string(),
            start_token: None,
            start_token_utc: None,
            lifecycle_id: None,
            config_path: Some(cfg_path.to_string_lossy().to_string()),
            supervision: None,
            identity_proof: None,
        },
    )
    .unwrap();
    let out = run_in(
        tmp.path(),
        &cfg_path,
        &["statusline", "--pool", "claude", "--config", cfg_path.to_str().unwrap(), "--no-color"],
    );
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("solo") && text.contains("25%"), "{text}");
}

#[test]
fn statusline_mcp_answers_even_inside_teamclaude_hud() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamcodex.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
    cfg.proxy.port = closed_port();
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let mut child = Command::new(bin_path())
        .args(["codex", "statusline", "--mcp", "--config", cfg_path.to_str().unwrap()])
        .env("HOME", tmp.path())
        .env("TEAMCLAUDE_HUD", "1")
        .env("TEAMCLAUDE_STATUSLINE_WRAPPED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize"}}"#).unwrap();
    } // stdin closed → server loop ends
    let out = wait_child(child);
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().next().unwrap_or("");
    let reply: Value = serde_json::from_str(first).unwrap_or(Value::Null);
    assert_eq!(reply["id"], 1, "stdout: {text}");
    assert_eq!(reply["result"]["protocolVersion"], "2025-06-18");
}

/// A `pool` config a daemon test starts, stops and restarts through the CLI: it runs with no
/// accounts, never reaches a real upstream, and the CLI's start/restart waits are the one
/// [`HANG_GUARD`] (`lifecycleWaitMs`) — a success never bets on the product's 15 s / 6 s default
/// holding on a loaded machine.
fn lifecycle_config(pool: PoolKind) -> TeamProxyConfig {
    let mut cfg = TeamProxyConfig::create_default(pool);
    cfg.proxy.allow_no_accounts = Some(true);
    cfg.upstream = Some(format!("http://127.0.0.1:{}", closed_port()));
    cfg.lifecycle_wait_ms = Some(HANG_GUARD.as_millis() as u64);
    cfg
}

/// A default `pool` config whose port no server on this machine holds.
fn config_on_closed_port(pool: PoolKind) -> TeamProxyConfig {
    let mut cfg = TeamProxyConfig::create_default(pool);
    cfg.proxy.port = closed_port();
    cfg
}

/// Gives every pool without a config in `cfg_dir` one on a closed port: a pool without a config is
/// looked for on its default port, where this machine's real server may run.
fn close_missing_pools(cfg_dir: &std::path::Path) {
    for pool in PoolKind::ALL {
        let path = teamproxy_core::config::pool_config_path(cfg_dir, pool);
        if !path.exists() {
            save_config_atomic(&path, &config_on_closed_port(pool)).unwrap();
        }
    }
}

/// The CLI's start wait is the config's `lifecycleWaitMs`, not the product default — which is
/// what lets [`lifecycle_config`] put every daemon test here under [`HANG_GUARD`]. The child can
/// never be ready (its `.server.json` path is a directory, so it serves but never records
/// itself): the CLI gives up after exactly the configured wait and kills it.
#[test]
fn cli_lifecycle_waits_follow_the_config_wait_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let mut cfg = lifecycle_config(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    cfg.lifecycle_wait_ms = Some(NEVER_HAPPENS.as_millis() as u64);
    save_config_atomic(&cfg_path, &cfg).unwrap();
    std::fs::create_dir(teamproxy_core::config::get_server_state_path(&cfg_path)).unwrap();
    let cfg_s = cfg_path.to_str().unwrap();

    let out = run_lifecycle(tmp.path(), &cfg_path, &["server", "--daemon", "--port", "0", "--config", cfg_s]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "a child that never records itself is never ready: {err}");
    let waited = format!("{}초 안에 응답하지 않았습니다", NEVER_HAPPENS.as_secs_f32());
    assert!(err.contains(&waited), "the configured wait, not the product default: {err}");
}

/// [`run_in`] with [`wait_child`]: a hung lifecycle call fails the test instead of hanging it.
fn run_lifecycle(home: &std::path::Path, cfg_path: &std::path::Path, args: &[&str]) -> std::process::Output {
    wait_child(spawn_cli(home, cfg_path, args))
}

/// The CLI under the same environment as [`run_in`], spawned with piped output.
fn spawn_cli(home: &std::path::Path, cfg_path: &std::path::Path, args: &[&str]) -> std::process::Child {
    Command::new(bin_path())
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("TEAMCLAUDE_CONFIG", cfg_path)
        .env("TEAMPROXY_BYOK_CONFIG", home.join("teamproxy-byok.json"))
        .env_remove("TEAMCLAUDE_PROVIDER")
        .env_remove("TEAMCLAUDE_HUD")
        .env_remove("TEAMCLAUDE_STATUSLINE_WRAPPED")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Stops whatever server a test started for `cfg_path` when dropped — also when an assertion
/// fails midway — so no daemon outlives the test.
struct ServerGuard {
    home: std::path::PathBuf,
    cfg_path: std::path::PathBuf,
    pool: &'static str,
}

impl ServerGuard {
    fn new(home: &std::path::Path, cfg_path: &std::path::Path) -> Self {
        Self::for_pool(home, cfg_path, "claude")
    }

    fn for_pool(home: &std::path::Path, cfg_path: &std::path::Path, pool: &'static str) -> Self {
        Self { home: home.to_path_buf(), cfg_path: cfg_path.to_path_buf(), pool }
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        // Neither a config nor a recorded server (purged): `stop` would look at the default port.
        if !self.cfg_path.exists() && teamproxy_core::config::read_server_state(&self.cfg_path).is_none() {
            return;
        }
        let cfg = self.cfg_path.to_string_lossy().to_string();
        let stop = spawn_cli(&self.home, &self.cfg_path, &[self.pool, "stop", "--json", "--config", &cfg]);
        let _ = wait_child_or_kill(stop);
    }
}

#[test]
fn daemon_server_honours_port_override_and_reports_early_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let mut cfg = lifecycle_config(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let cfg_s = cfg_path.to_str().unwrap();
    let _guard = ServerGuard::new(tmp.path(), &cfg_path);

    // 1. `--port` reaches the daemon child: it binds the override, not the config port (held
    //    closed). `--port 0` lets the OS pick the port; the child records the one it got and the
    //    parent reports exactly that — no number is chosen in advance and handed to the child.
    let out = run_lifecycle(tmp.path(), &cfg_path, &["server", "--daemon", "--port", "0", "--config", cfg_s]);
    let started = out.status.success();
    let state = teamproxy_core::config::read_server_state(&cfg_path);
    // Always stop what was started before asserting.
    let stop = run_lifecycle(tmp.path(), &cfg_path, &["stop", "--json", "--config", cfg_s]);
    assert!(started, "stdout: {} stderr: {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let state = state.expect("daemon wrote .server.json");
    assert!(state.port > 0 && state.port != cfg.proxy.port, "daemon must bind the override: {}", state.port);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(&format!("포트 {}", state.port)), "the parent reports the port the child got: {stdout}");
    assert!(stop.status.success(), "stop stderr: {}", String::from_utf8_lossy(&stop.stderr));
    let sj: Value = serde_json::from_slice(&stop.stdout).unwrap();
    assert_eq!(sj["stopped"], true, "{sj}");
    assert_eq!(sj["pid"], state.pid);

    // 2. A port another program holds (no `.server.json`, no teamproxy status answer) is never
    //    reported as "already running" nor fought over: refused at once, not a 6-second timeout.
    //    The listener plays that program and stays held until the CLI is done.
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    let busy_port = busy.local_addr().unwrap().port().to_string();
    let out = run_lifecycle(tmp.path(), &cfg_path, &["server", "--daemon", "--port", &busy_port, "--config", cfg_s]);
    drop(busy);
    if out.status.success() {
        // Never leave an unexpected daemon behind: stop it (verified pid) before failing.
        let _ = run_lifecycle(tmp.path(), &cfg_path, &["stop", "--json", "--config", cfg_s]);
    }
    assert!(!out.status.success(), "daemon must not start on a busy port");
    let err = String::from_utf8_lossy(&out.stderr);
    // This message is the early `UnownedPortHeld` refusal, returned before any stop/ready wait
    // (a wait that ran out would report `StillRunning` / `NotReady` instead).
    assert!(err.contains(&format!("포트 {busy_port}")) && err.contains("상태 파일"), "stderr: {err}");

    // 3. A second `server --daemon` while one runs reports it instead of starting another;
    //    `restart --json` goes through the shared plan (a daemon for a foreign config).
    //    `--port 0` again: any port will do, so the running one counts.
    let first = run_lifecycle(tmp.path(), &cfg_path, &["server", "--daemon", "--port", "0", "--config", cfg_s]);
    let running = teamproxy_core::config::read_server_state(&cfg_path).map(|s| s.port);
    let again = run_lifecycle(tmp.path(), &cfg_path, &["server", "--daemon", "--port", "0", "--config", cfg_s]);
    // 4. `--port` naming another port while this config's server runs: refused at once, never
    //    "already running" on the old port nor a second server for the same config.
    let other = closed_port().to_string();
    let elsewhere = run_lifecycle(tmp.path(), &cfg_path, &["server", "--daemon", "--port", &other, "--config", cfg_s]);
    let restart = run_lifecycle(tmp.path(), &cfg_path, &["restart", "--json", "--port", "0", "--config", cfg_s]);
    let after_restart = teamproxy_core::config::read_server_state(&cfg_path);
    let stop = run_lifecycle(tmp.path(), &cfg_path, &["stop", "--json", "--config", cfg_s]);
    assert!(first.status.success(), "stderr: {}", String::from_utf8_lossy(&first.stderr));
    let running = running.expect("the first daemon wrote .server.json");
    assert!(again.status.success(), "stderr: {}", String::from_utf8_lossy(&again.stderr));
    let again_out = String::from_utf8_lossy(&again.stdout);
    assert!(again_out.contains("이미 실행 중") && again_out.contains(&format!("포트 {running}")), "{again_out}");
    assert!(!elsewhere.status.success(), "stdout: {}", String::from_utf8_lossy(&elsewhere.stdout));
    let err = String::from_utf8_lossy(&elsewhere.stderr);
    // The early `AlreadyRunningElsewhere` refusal (both ports named), before any wait.
    assert!(err.contains(&format!("포트 {running}")) && err.contains(&format!("포트 {other}")), "stderr: {err}");
    assert!(restart.status.success(), "stderr: {}", String::from_utf8_lossy(&restart.stderr));
    let rj: Value = serde_json::from_slice(&restart.stdout).unwrap();
    assert_eq!(rj["plan"], "daemon", "{rj}");
    let new_state = after_restart.expect("restarted daemon wrote .server.json");
    assert_eq!(rj["port"], new_state.port, "the port the restarted child got: {rj}");
    assert_eq!(rj["pid"], new_state.pid, "{rj}");
    assert_ne!(rj["stoppedPid"], rj["pid"], "a new process: {rj}");
    let sj: Value = serde_json::from_slice(&stop.stdout).unwrap();
    assert_eq!(sj["stopped"], true, "{sj}");
    // The daemon log is private (0600) where the OS has modes.
    let log = tmp.path().join(".local/state/teamproxy/logs/claude.log");
    if let Some(private) = teamproxy_platform::file_is_private(&log) {
        assert!(private, "{} must be 0600", log.display());
    }
}

/// `server --json` answers with one JSON object on stdout, like every other command: the daemon
/// that was started, the one already running, and the foreground server.
#[test]
fn server_json_prints_one_json_object_on_stdout() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let mut cfg = lifecycle_config(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let cfg_s = cfg_path.to_str().unwrap();
    let _guard = ServerGuard::new(tmp.path(), &cfg_path);
    let state = || teamproxy_core::config::read_server_state(&cfg_path);
    let json_of = |out: &std::process::Output| -> Value {
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!("stdout is not one JSON object ({e}): {:?}", String::from_utf8_lossy(&out.stdout))
        })
    };

    for already in [false, true] {
        let out = run_lifecycle(tmp.path(), &cfg_path, &["server", "--daemon", "--json", "--port", "0", "--config", cfg_s]);
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let v = json_of(&out);
        let st = state().expect("daemon wrote .server.json");
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["port"], st.port, "{v}");
        assert_eq!(v["pid"], st.pid, "{v}");
        assert_eq!(v["alreadyRunning"], already, "{v}");
    }
    let stop = run_lifecycle(tmp.path(), &cfg_path, &["stop", "--json", "--config", cfg_s]);
    assert!(stop.status.success(), "stderr: {}", String::from_utf8_lossy(&stop.stderr));

    // The foreground server: the object once it serves, nothing else until it has stopped.
    let mut server = spawn_cli(tmp.path(), &cfg_path, &["server", "--json", "--port", "0", "--config", cfg_s]);
    let mut stdout = BufReader::new(server.stdout.take().unwrap());
    let mut first = String::new();
    // Returns with the line, or empty when the server exited without one.
    stdout.read_line(&mut first).unwrap();
    let st = state();
    let _ = run_lifecycle(tmp.path(), &cfg_path, &["stop", "--json", "--config", cfg_s]);
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    let out = wait_child(server);
    let st = st.unwrap_or_else(|| panic!("no server: {}", String::from_utf8_lossy(&out.stderr)));
    let v: Value = serde_json::from_str(&first).unwrap_or_else(|e| panic!("not JSON ({e}): {first:?}"));
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["port"], st.port, "{v}");
    assert_eq!(v["pid"], st.pid, "{v}");
    assert_eq!(rest, "", "nothing after the object");
}

/// `env` names the port the server is really on (`run` does the same), not the configured one;
/// without a server it stays the configured port.
#[test]
fn env_prints_the_port_of_the_running_server() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let mut cfg = lifecycle_config(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let cfg_s = cfg_path.to_str().unwrap();
    let _guard = ServerGuard::new(tmp.path(), &cfg_path);
    let env_line = || {
        let out = run_lifecycle(tmp.path(), &cfg_path, &["claude", "env", "--config", cfg_s]);
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let line_for = |port: u16| format!("export ANTHROPIC_BASE_URL=\"http://127.0.0.1:{port}\"");

    assert_eq!(env_line(), line_for(cfg.proxy.port), "no server: the configured port");
    let up = run_lifecycle(tmp.path(), &cfg_path, &["server", "--daemon", "--port", "0", "--config", cfg_s]);
    assert!(up.status.success(), "stderr: {}", String::from_utf8_lossy(&up.stderr));
    let state = teamproxy_core::config::read_server_state(&cfg_path).expect("daemon wrote .server.json");
    assert_ne!(state.port, cfg.proxy.port);
    assert_eq!(env_line(), line_for(state.port), "the running server's own port");
}

/// cursor-agent builds its login page's address from an API endpoint it does not know, so the
/// proxy's own address alone opens a 404 (`http://localhost:<port>/loginDeepControl…`): `run` and
/// `env` name Cursor's web address too, and leave one the user has set as it is.
#[test]
fn cursor_login_page_stays_on_the_cursor_website() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let cfg_path = home.join("teambuild.json");
    let mut cfg = lifecycle_config(PoolKind::Cursor);
    cfg.proxy.port = closed_port();
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let cfg_s = cfg_path.to_str().unwrap();
    // (what the user's shell has, what cursor-agent must get); empty is the same as unset.
    let own = "https://own.example/a'b";
    let cases = [(None, "https://cursor.com"), (Some(""), "https://cursor.com"), (Some(own), own)];
    let cli = |args: &[&str], set: Option<&str>| {
        let mut cmd = isolated_cli_command(home, args);
        cmd.env("TEAMCLAUDE_CONFIG", &cfg_path).env_remove("CURSOR_WEBSITE_URL").stdin(Stdio::null());
        cmd.envs(set.map(|v| ("CURSOR_WEBSITE_URL", v)));
        cmd
    };

    for (set, want) in cases {
        let out = run_isolated(&mut cli(&["cursor", "env", "--config", cfg_s], set));
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8(out.stdout).unwrap();
        let expected = [
            format!("export CURSOR_API_ENDPOINT=\"http://localhost:{}\"", cfg.proxy.port),
            format!("export CURSOR_WEBSITE_URL='{}'", want.replace('\'', r"'\''")),
        ];
        assert_eq!(text.lines().collect::<Vec<_>>(), expected, "{set:?}");
    }

    let bin_dir = home.join("fake-bin");
    let Some(fake) = fake_cli(&bin_dir, "cursor-agent", "unused") else { return };
    std::fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"${CURSOR_API_ENDPOINT-unset}\" \"${CURSOR_WEBSITE_URL-unset}\" > \"${0%/*}/env\"\nexit 7\n",
    )
    .unwrap();
    let _guard = ServerGuard::for_pool(home, &cfg_path, "cursor");
    let up = run_lifecycle(home, &cfg_path, &["cursor", "server", "--daemon", "--port", "0", "--config", cfg_s]);
    assert!(up.status.success(), "stderr: {}", String::from_utf8_lossy(&up.stderr));
    let port = teamproxy_core::config::read_server_state(&cfg_path).expect("daemon wrote .server.json").port;
    for (set, want) in cases {
        let out = run_isolated(cli(&["cursor", "run"], set).env("TEAMBUILD_CURSOR_BIN", &fake));
        assert_eq!(out.status.code(), Some(7), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let env = std::fs::read_to_string(bin_dir.join("env")).unwrap();
        assert_eq!(env.lines().collect::<Vec<_>>(), [format!("http://localhost:{port}").as_str(), want], "{set:?}");
    }
}

/// A `tailscale` that only writes down, one line per call, what it was asked. `None` on Windows.
fn fake_tailscale(dir: &std::path::Path) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let ts = fake_cli(dir, "tailscale", "unused")?;
    std::fs::write(&ts, "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"${0%/*}/calls\"\n").unwrap();
    Some((ts, dir.join("calls")))
}

/// `remote on` serves the port the server is really on (`server --port N`), not the configured
/// one nobody listens on; without a server it stays the configured port. `off` only names the
/// HTTPS port.
#[tokio::test(flavor = "multi_thread")]
async fn remote_on_serves_the_port_of_the_running_server() {
    let tmp = tempfile::tempdir().unwrap();
    let Some((ts, calls)) = fake_tailscale(&tmp.path().join("fake-bin")) else { return };
    let cfg_path = tmp.path().join("teamclaude.json");
    let mut cfg = lifecycle_config(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let cfg_s = cfg_path.to_str().unwrap();
    let _guard = ServerGuard::new(tmp.path(), &cfg_path);
    let remote = |args: &'static [&'static str]| {
        let (ts, calls, cfg_path) = (ts.clone(), calls.clone(), cfg_path.clone());
        async move {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let code = teamproxy_cli::commands::run_remote(PoolKind::Anthropic, &cfg_path, &args, &ts).await;
            assert_eq!(code.unwrap(), 0, "{args:?}");
            std::fs::read_to_string(&calls).unwrap().lines().last().unwrap().to_string()
        }
    };
    const ON: &[&str] = &["on", "--allow-login", "me@example.com", "--json"];
    let serve = |port: u16| format!("serve --bg --https=8456 http://127.0.0.1:{port}");

    assert_eq!(remote(ON).await, serve(cfg.proxy.port), "no server: the configured port");
    let up = run_lifecycle(tmp.path(), &cfg_path, &["server", "--daemon", "--port", "0", "--config", cfg_s]);
    assert!(up.status.success(), "stderr: {}", String::from_utf8_lossy(&up.stderr));
    let state = teamproxy_core::config::read_server_state(&cfg_path).expect("daemon wrote .server.json");
    assert_ne!(state.port, cfg.proxy.port);
    assert_eq!(remote(ON).await, serve(state.port), "the running server's own port");
    assert_eq!(remote(&["off", "--json"]).await, "serve --https=8456 off");
}

/// The BYOK address the CLI hands out for other apps is the running server's, too.
#[test]
fn byok_addresses_name_the_port_of_the_running_server() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let mut cfg = lifecycle_config(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let cfg_s = cfg_path.to_str().unwrap();
    let _guard = ServerGuard::new(tmp.path(), &cfg_path);
    let base_url = |sub: &str| {
        let out = run_lifecycle(tmp.path(), &cfg_path, &["claude", "byok", sub, "--json", "--config", cfg_s]);
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v["baseUrl"].as_str().unwrap().to_string()
    };
    let url = |port: u16| format!("http://127.0.0.1:{port}/byok/v1");

    assert_eq!(base_url("status"), url(cfg.proxy.port), "no server: the configured port");
    let up = run_lifecycle(tmp.path(), &cfg_path, &["server", "--daemon", "--port", "0", "--config", cfg_s]);
    assert!(up.status.success(), "stderr: {}", String::from_utf8_lossy(&up.stderr));
    let state = teamproxy_core::config::read_server_state(&cfg_path).expect("daemon wrote .server.json");
    for sub in ["status", "on"] {
        assert_eq!(base_url(sub), url(state.port), "byok {sub}");
    }
}

/// A Claude config that can run a local server with no accounts and never reaches a real
/// upstream, optionally in remote-client (relay) mode pointing at `remote`.
fn local_server_config(dir: &std::path::Path, remote: Option<&str>, port: u16) -> std::path::PathBuf {
    let cfg_path = dir.join("teamclaude.json");
    let mut cfg = lifecycle_config(PoolKind::Anthropic);
    cfg.proxy.port = port;
    cfg.client = remote.map(|url| RemoteClientConfig {
        url: url.to_string(),
        token: "remote-token-abc".to_string(),
        extra: Default::default(),
    });
    save_config_atomic(&cfg_path, &cfg).unwrap();
    cfg_path
}

#[test]
fn use_off_twice_restarts_the_relay_once_then_is_config_only() {
    let mock = MockServer::start(|_, _| (200, json!({ "pool": "claude", "accounts": [] })));
    let tmp = tempfile::tempdir().unwrap();
    // The config port is the contract here (the relay and the pool server replacing it bind it).
    let port = daemon_port();
    let cfg_path = local_server_config(tmp.path(), Some(&mock.url()), port);
    let cfg_s = cfg_path.to_str().unwrap();
    let _guard = ServerGuard::new(tmp.path(), &cfg_path);
    let pid_now = || teamproxy_core::config::read_server_state(&cfg_path).map(|s| s.pid);
    let port_now = || teamproxy_core::config::read_server_state(&cfg_path).map(|s| s.port);

    // A relay daemon runs for the remote-client config.
    let out = run_lifecycle(tmp.path(), &cfg_path, &["server", "--daemon", "--config", cfg_s]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let relay_pid = pid_now().expect("relay wrote .server.json");
    assert_eq!(port_now(), Some(port), "the relay binds the configured port");

    // 1st `use --off`: the mode changed, the verified relay is replaced by a local pool server.
    let first = run_lifecycle(tmp.path(), &cfg_path, &["remote", "use", "--off", "--json", "--config", cfg_s]);
    assert!(first.status.success(), "stderr: {}", String::from_utf8_lossy(&first.stderr));
    let j: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(j["applied"], "restarted", "{j}");
    let local_pid = pid_now().expect("local server wrote .server.json");
    assert_ne!(local_pid, relay_pid, "a new process");
    assert_eq!(j["pid"], local_pid, "{j}");
    assert_eq!(port_now(), Some(port), "the pool server binds the configured port");

    // 2nd `use --off`: nothing changed — no restart, the same process keeps running.
    let second = run_lifecycle(tmp.path(), &cfg_path, &["remote", "use", "--off", "--json", "--config", cfg_s]);
    assert!(second.status.success(), "stderr: {}", String::from_utf8_lossy(&second.stderr));
    let j: Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(j["applied"], "config_only", "{j}");
    assert_eq!(j["ok"], true, "{j}");
    assert_eq!(pid_now(), Some(local_pid), "the running server was not restarted");
    let text = run_lifecycle(tmp.path(), &cfg_path, &["remote", "use", "--off", "--config", cfg_s]);
    assert!(String::from_utf8_lossy(&text.stdout).contains("이미 로컬 모드"), "{}", String::from_utf8_lossy(&text.stdout));
    assert_eq!(pid_now(), Some(local_pid));
}

#[test]
fn remote_use_with_an_unverified_port_holder_saves_config_and_asks_for_manual_check() {
    let mock = MockServer::start(|_, _| (200, json!({ "pool": "claude", "accounts": [] })));
    let tmp = tempfile::tempdir().unwrap();
    // Some other program holds the local port (no `.server.json`, not a teamproxy server): this
    // process, on a port it reserved before writing it into the config.
    let reserved = ReservedPort::new();
    let port = reserved.port();
    let cfg_path = local_server_config(tmp.path(), None, port);
    let cfg_s = cfg_path.to_str().unwrap();
    let holder = reserved.listen();
    let token_file = tmp.path().join("token.txt");
    std::fs::write(&token_file, "remote-token-abc").unwrap();

    let out = run_lifecycle(
        tmp.path(),
        &cfg_path,
        &["remote", "use", &mock.url(), "--token-file", token_file.to_str().unwrap(), "--json", "--config", cfg_s],
    );
    // Not a failure: the config is saved, the unknown holder is left alone with a notice.
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["ok"], true, "{j}");
    assert_eq!(j["applied"], "manual_check", "{j}");
    assert!(j["notice"].as_str().unwrap().contains(&port.to_string()), "{j}");
    let saved = teamproxy_core::config::load_config(&cfg_path).unwrap().unwrap();
    assert_eq!(saved.client.map(|c| c.url), Some(mock.url()));
    // The holder still owns its port: nothing was stopped or signalled.
    assert!(TcpStream::connect(("127.0.0.1", port)).is_ok());
    drop(holder);
}

#[test]
fn remote_byok_rotate_and_enable_explain_a_withheld_key() {
    let mock = MockServer::start(|method, path| match (method, path) {
        // The remote host never sends the new plaintext key back.
        ("POST", "/teamproxy/byok/rotate") => (200, json!({ "ok": true, "enabled": true })),
        ("POST", "/teamproxy/byok/enable") => (200, json!({ "ok": true, "enabled": true, "apiKey": "" })),
        _ => (404, json!({})),
    });
    let (home, cfg_path) = remote_client_env(&mock.url());
    let notice = "새 BYOK 키는 보안상 원격으로 표시되지 않습니다. 서버 호스트에서 'byok status'로 확인하세요.";

    for sub in ["rotate", "on"] {
        let out = run_in(home.path(), &cfg_path, &["byok", sub]);
        assert!(out.status.success(), "{sub} stderr: {}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains(notice), "{sub}: {text}");
        assert!(!text.contains("API Key"), "{sub}: no empty key line: {text}");

        let out = run_in(home.path(), &cfg_path, &["byok", sub, "--json"]);
        let j: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(j["apiKeyHidden"], true, "{sub}: {j}");
        assert_eq!(j["notice"], notice, "{sub}: {j}");
    }
}

#[test]
fn byok_off_then_on_keeps_the_shared_prefix_and_concurrency() {
    let home = tempfile::tempdir().unwrap();
    let cfg_path = home.path().join("teamclaude.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let shared = json!({ "enabled": true, "apiKey": format!("byok-{}", "0".repeat(64)), "prefix": "/ai", "maxConcurrent": 10 });
    std::fs::write(home.path().join("teamproxy-byok.json"), shared.to_string()).unwrap();
    assert!(run_in(home.path(), &cfg_path, &["byok", "off", "--json"]).status.success());
    let out = run_in(home.path(), &cfg_path, &["byok", "on", "--json"]);
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((&j["prefix"], &j["maxConcurrent"]), (&json!("/ai"), &json!(10)), "{j}");
    assert!(j["baseUrl"].as_str().unwrap().ends_with("/ai/v1"), "{j}");
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert!(saved["byok"].get("prefix").is_none() && saved["byok"].get("maxConcurrent").is_none(), "{}", saved["byok"]);
}

#[test]
fn uninstall_without_a_service_manager_succeeds_when_no_unit_exists() {
    // Linux only: with `PATH` emptied, `systemctl` cannot run there, so the machine's real user
    // services are never touched. Other OS service managers may be found outside `PATH`.
    if teamproxy_platform::platform_name() != "linux" {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cfg_dir = tmp.path().join(".config");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    // The default pool config, so `uninstall` owns (and removes) the OS service step.
    let cfg_path = cfg_dir.join("teamclaude.json");
    save_config_atomic(&cfg_path, &TeamProxyConfig::create_default(PoolKind::Anthropic)).unwrap();
    let out = Command::new(bin_path())
        .args(["uninstall", "--pools", "claude", "--json"])
        .args(["--bin-dir", bin_dir.to_str().unwrap(), "--config-dir", cfg_dir.to_str().unwrap()])
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("PATH", "/nonexistent")
        .env("TEAMPROXY_BYOK_CONFIG", tmp.path().join("teamproxy-byok.json"))
        .env_remove("TEAMCLAUDE_CONFIG")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .output()
        .unwrap();
    assert!(out.status.success(), "stdout: {} stderr: {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["ok"], true, "{j}");
    assert_eq!(j["services"]["claude"]["action"], "removed", "{j}");
    assert_eq!(j["serviceFailures"], json!([]), "{j}");
}

/// An unsigned JWT carrying `payload` (only the payload part is ever decoded).
fn fake_jwt(payload: &Value) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::from("e30.");
    for chunk in payload.to_string().as_bytes().chunks(3) {
        let bits = chunk.iter().fold(0u32, |acc, b| (acc << 8) | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..=chunk.len() {
            out.push(char::from(ALPHABET[(bits >> (18 - 6 * i)) as usize & 63]));
        }
    }
    out + ".sig"
}

/// The `auth.json` Codex writes for `user` of the ChatGPT workspace `ws-1`.
fn chatgpt_auth(user: &str, refresh: &str) -> Value {
    let access = fake_jwt(&json!({
        "https://api.openai.com/auth": { "chatgpt_account_id": "ws-1", "chatgpt_user_id": user },
        "https://api.openai.com/profile": { "email": format!("{user}@example.com") },
        "rt": refresh,
    }));
    json!({ "tokens": { "access_token": access, "refresh_token": refresh, "account_id": "ws-1" } })
}

/// `login` and `reauth` revoke the token they replace — and only the same person's: a second
/// member of the same ChatGPT workspace becomes a second account and nothing is revoked.
#[test]
fn codex_login_of_another_workspace_member_revokes_and_replaces_nothing() {
    let mock = MockServer::start(|_, _| (200, json!({})));
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let auth = home.join("next-auth.json");
    let Some(codex) = fake_cli(&home.join("fake-bin"), "codex", "codex-cli 0.172.0") else { return };
    std::fs::write(
        &codex,
        format!("#!/bin/sh\n[ \"$1\" = login ] && /bin/cp '{}' \"$CODEX_HOME/auth.json\"\n", auth.display()),
    )
    .unwrap();
    let cfg_path = home.join("teamcodex.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
    cfg.proxy.port = closed_port();
    cfg.codex_revoke_url = Some(format!("{}/oauth/revoke", mock.url()));
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let run = |login: Value, args: &[&str]| {
        std::fs::write(&auth, login.to_string()).unwrap();
        let mut all = vec!["codex"];
        all.extend_from_slice(args);
        all.extend_from_slice(&["--json", "--config", cfg_path.to_str().unwrap()]);
        let out = run_isolated(isolated_cli_command(home, &all).env("TEAMCODEX_CODEX_BIN", &codex));
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        (out.status.success(), text)
    };
    let stored = || -> Vec<(String, String)> {
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        let text = |a: &Value, k: &str| a[k].as_str().unwrap_or("").to_string();
        saved["accounts"].as_array().unwrap().iter().map(|a| (text(a, "name"), text(a, "refreshToken"))).collect()
    };
    let pair = |n: &str, r: &str| (n.to_string(), r.to_string());

    let (ok, text) = run(chatgpt_auth("alice", "rt-a1"), &["login"]);
    assert!(ok, "{text}");
    let (ok, text) = run(chatgpt_auth("bob", "rt-b1"), &["login"]);
    assert!(ok, "{text}");
    let both = vec![pair("alice@example.com", "rt-a1"), pair("bob@example.com", "rt-b1")];
    assert_eq!(stored(), both);
    assert!(mock.seen().is_empty(), "nobody's token may be revoked: {:?}", mock.seen());

    // Re-authenticating Alice with Bob's login is refused: nothing written, nothing revoked.
    let (ok, text) = run(chatgpt_auth("bob", "rt-b2"), &["reauth", "alice@example.com"]);
    assert!(!ok && text.contains("일치하지 않아"), "{text}");
    assert_eq!(stored(), both);
    assert!(mock.seen().is_empty(), "{:?}", mock.seen());

    // Alice herself: her entry is updated and exactly her own old token is revoked.
    let (ok, text) = run(chatgpt_auth("alice", "rt-a2"), &["reauth", "alice@example.com"]);
    assert!(ok, "{text}");
    assert_eq!(stored(), vec![pair("alice@example.com", "rt-a2"), pair("bob@example.com", "rt-b1")]);
    let revoked: Vec<Value> = mock.seen().iter().map(|r| serde_json::from_str::<Value>(&r.body).unwrap()["token"].clone()).collect();
    assert_eq!(revoked, [json!("rt-a1")]);
}

/// A login that cannot be told apart is reported as such, not as "a different account".
#[test]
fn codex_reauth_says_when_the_identity_cannot_be_checked() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let auth = home.join("next-auth.json");
    std::fs::write(&auth, chatgpt_auth("alice", "rt-a2").to_string()).unwrap();
    let Some(codex) = fake_cli(&home.join("fake-bin"), "codex", "codex-cli 0.172.0") else { return };
    std::fs::write(
        &codex,
        format!("#!/bin/sh\n[ \"$1\" = login ] && /bin/cp '{}' \"$CODEX_HOME/auth.json\"\n", auth.display()),
    )
    .unwrap();
    let cfg_path = home.join("teamcodex.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
    cfg.proxy.port = closed_port();
    cfg.accounts = vec![AccountConfig {
        name: "old".into(),
        account_type: "oauth".into(),
        account_uuid: Some("ws-1".into()),
        access_token: Some("opaque".into()),
        refresh_token: Some("rt-old".into()),
        ..Default::default()
    }];
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let args = ["codex", "reauth", "old", "--config", cfg_path.to_str().unwrap()];
    let out = run_isolated(isolated_cli_command(home, &args).env("TEAMCODEX_CODEX_BIN", &codex));
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(text.contains("확인할 수 없어") && !text.contains("일치하지 않아"), "{text}");
}

/// An import whose account cannot be confirmed saves nothing — above all it does not replace the
/// tokens of the account named with `--name`.
#[test]
fn claude_import_without_a_confirmed_identity_changes_nothing() {
    let mock = MockServer::start(|_, _| (503, json!({ "error": "who@example.com" })));
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    cfg.anthropic_profile_url = Some(format!("{}/profile", mock.url()));
    cfg.accounts = vec![AccountConfig {
        name: "lt-1".into(),
        account_type: "oauth".into(),
        account_uuid: Some("uuid-1".into()),
        refresh_token: Some("rt-1".into()),
        ..Default::default()
    }];
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let creds = tmp.path().join("credentials.json");
    let import = |expires_at: i64| {
        let login = json!({ "claudeAiOauth": { "accessToken": "secret-at", "refreshToken": "secret-rt", "expiresAt": expires_at } });
        std::fs::write(&creds, login.to_string()).unwrap();
        let args = ["claude", "import", "--name", "lt-1", "--file", creds.to_str().unwrap(), "--config", cfg_path.to_str().unwrap()];
        let out = run_in(tmp.path(), &cfg_path, &args);
        assert!(!out.status.success());
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(saved["accounts"].as_array().unwrap().len(), 1);
        assert_eq!(saved["accounts"][0]["refreshToken"], "rt-1");
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(!text.contains("secret") && !text.contains("who@"), "{text}");
        text
    };
    let text = import(4_000_000_000_000);
    assert!(text.contains("503") && text.contains("잠시 뒤"), "{text}");
    assert_eq!(mock.seen().len(), 1);
    let text = import(1_000);
    assert!(text.contains("만료") && text.contains("다시 로그인"), "{text}");
    assert_eq!(mock.seen().len(), 1, "an expired token is not even asked about");
}

/// A long-lived `claude setup-token` token may not read its own profile (403): it is saved under
/// the name the user gives it, and only ever replaces another long-lived token.
#[test]
fn claude_setup_token_import_is_saved_only_under_a_name_that_is_free_or_a_setup_token() {
    use std::sync::atomic::{AtomicU16, Ordering};
    let status = std::sync::Arc::new(AtomicU16::new(403));
    let answer = status.clone();
    let mock = MockServer::start(move |_, _| (answer.load(Ordering::SeqCst), json!({ "error": "who@example.com" })));
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    cfg.anthropic_profile_url = Some(format!("{}/profile", mock.url()));
    let oauth = |name: &str| AccountConfig {
        id: format!("id-{name}"),
        name: name.into(),
        account_type: "oauth".into(),
        ..Default::default()
    };
    cfg.accounts = vec![
        AccountConfig {
            source: Some("setup-token".into()),
            access_token: Some("secret-old".into()),
            enabled: Some(false),
            priority: Some(3),
            max_concurrent: Some(7),
            ..oauth("lt-1")
        },
        AccountConfig { access_token: Some("secret-at".into()), refresh_token: Some("rt-1".into()), ..oauth("mine") },
        AccountConfig { account_type: "apikey".into(), api_key: Some("secret-key".into()), ..oauth("key") },
    ];
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let creds = tmp.path().join("token.json");
    let saved = || -> Value {
        let cfg: Value = serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        cfg["accounts"].clone()
    };
    let import = |login: Value, name: Option<&str>| {
        std::fs::write(&creds, login.to_string()).unwrap();
        let mut args = vec!["claude", "import", "--file", creds.to_str().unwrap(), "--config", cfg_path.to_str().unwrap()];
        args.extend(name.iter().flat_map(|n| ["--name", n]));
        let out = run_in(tmp.path(), &cfg_path, &args);
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(!text.contains("secret") && !text.contains("who@"), "{text}");
        (out.status.success(), text)
    };
    let token = |t: &str| json!({ "accessToken": t });

    // A free name: a new account at the end.
    let (ok, text) = import(token("secret-2"), Some("lt-2"));
    assert!(ok, "{text}");
    let accounts = saved();
    assert_eq!(accounts.as_array().unwrap().len(), 4);
    assert_eq!((&accounts[3]["name"], &accounts[3]["source"]), (&json!("lt-2"), &json!("setup-token")));
    assert_eq!((&accounts[3]["type"], &accounts[3]["accessToken"]), (&json!("oauth"), &json!("secret-2")));
    assert!(accounts[3].get("refreshToken").is_none_or(Value::is_null));

    // The name of a long-lived token: only its token changes.
    let (ok, text) = import(token("secret-new"), Some("lt-1"));
    assert!(ok, "{text}");
    let mut want = accounts.clone();
    want[0]["accessToken"] = json!("secret-new");
    assert_eq!(saved(), want);

    // Refused, each saying why, and nothing changes: a login that refreshes, an API key, a token
    // that is already there under another name, no name, a refreshing login without the scope.
    let refreshing = json!({ "accessToken": "secret-3", "refreshToken": "secret-rt" });
    for (login, name, why) in [
        (token("secret-3"), Some("mine"), "장기 토큰 계정이 아니"),
        (token("secret-3"), Some("key"), "장기 토큰 계정이 아니"),
        (token("secret-2"), Some("lt-9"), "\"lt-2\""),
        (token("secret-3"), None, "teamclaude import --name <이름> --file"),
        (token("secret-3"), Some(" "), "teamclaude import --name <이름> --file"),
        (refreshing, Some("lt-9"), "다시 로그인"),
    ] {
        let (ok, text) = import(login, name);
        assert!(!ok && text.contains(why), "{name:?} {why}: {text}");
        assert_eq!(saved(), want, "{name:?}");
    }
    // Only a 403 says "a valid token without the scope".
    for (code, why) in [(401, "다시 로그인"), (500, "잠시 뒤")] {
        status.store(code, Ordering::SeqCst);
        let (ok, text) = import(token("secret-3"), Some("lt-9"));
        assert!(!ok && text.contains(why), "{code}: {text}");
        assert_eq!(saved(), want, "{code}");
    }
}

#[test]
fn codex_import_never_revokes_the_replaced_refresh_token() {
    // Any revoke call would land on this loopback mock (never on OpenAI).
    let mock = MockServer::start(|_, _| (200, json!({})));
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamcodex.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
    cfg.proxy.port = closed_port();
    cfg.codex_revoke_url = Some(format!("{}/oauth/revoke", mock.url()));
    cfg.accounts = vec![AccountConfig {
        name: "work".into(),
        account_type: "oauth".into(),
        provider: Some("codex".into()),
        account_uuid: Some("ws-1".into()),
        account_id: Some("ws-1".into()),
        email: Some("alice@example.com".into()),
        access_token: Some("old-at".into()),
        refresh_token: Some("old-rt".into()),
        ..Default::default()
    }];
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let auth = tmp.path().join("auth.json");
    std::fs::write(&auth, chatgpt_auth("alice", "new-rt").to_string()).unwrap();

    let out = run_in(
        tmp.path(),
        &cfg_path,
        &["codex", "import", "--file", auth.to_str().unwrap(), "--json", "--config", cfg_path.to_str().unwrap()],
    );
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["account"], "work");
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(saved["accounts"][0]["refreshToken"], "new-rt");
    assert!(mock.seen().is_empty(), "import must not revoke: {:?}", mock.seen());
}

// ── External AI CLIs (`cli status` / `cli install`, doctor, login preflight) ─────────────

/// A `teamproxy` child with every place a pool CLI could be found pointed into `home`: HOME /
/// USERPROFILE / XDG / LOCALAPPDATA / GROK_HOME under it, an empty `PATH`, and no catalog env
/// override inherited from the test runner (the caller sets the ones it wants).
fn isolated_cli_command(home: &std::path::Path, args: &[&str]) -> Command {
    isolated_cli_command_with_bin(std::path::Path::new(bin_path()), home, args)
}

fn isolated_cli_command_with_bin(
    bin: &std::path::Path,
    home: &std::path::Path,
    args: &[&str],
) -> Command {
    let empty_path = home.join("empty-path");
    std::fs::create_dir_all(&empty_path).unwrap();
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join("xdg-config"))
        .env("XDG_DATA_HOME", home.join("xdg-data"))
        .env("LOCALAPPDATA", home.join("localappdata"))
        .env("APPDATA", home.join("appdata"))
        .env("GROK_HOME", home.join("grok-home"))
        .env("PATH", &empty_path)
        .env("TEAMPROXY_BYOK_CONFIG", home.join("teamproxy-byok.json"))
        .env("NO_COLOR", "1")
        .env_remove("TEAMCLAUDE_CONFIG")
        .env_remove("TEAMCLAUDE_PROVIDER")
        .env_remove("TEAMCLAUDE_HUD")
        .env_remove("TEAMCLAUDE_STATUSLINE_WRAPPED")
        .env_remove("CLAUDE_CONFIG_DIR")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for spec in &teamproxy_core::cli_tools::ALL_EXTERNAL_CLIS {
        cmd.env_remove(spec.env_override);
        for legacy in spec.legacy_env_overrides {
            cmd.env_remove(legacy);
        }
    }
    cmd
}

fn run_isolated(cmd: &mut Command) -> std::process::Output {
    wait_child(cmd.spawn().unwrap())
}

/// A fake CLI that prints `version` for `--version` (a POSIX script, so only where `/bin/sh`
/// runs scripts — `None` on Windows).
fn fake_cli(dir: &std::path::Path, name: &str, version: &str) -> Option<std::path::PathBuf> {
    if teamproxy_platform::platform_name() == "windows" {
        return None;
    }
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\necho '{version}'\n")).unwrap();
    let chmod = Command::new("/bin/chmod").arg("755").arg(&path).status().unwrap();
    assert!(chmod.success());
    Some(path)
}

/// `install`'s automatic CLI step never touches an installed CLI nor one an env override names,
/// and covers only Claude Code · Codex · agy — all checked without any download.
#[test]
fn install_auto_cli_step_keeps_present_clis_and_skips_overrides_and_other_pools() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let (bin_dir, cfg_dir) = (home.join("bin"), home.join("cfg"));
    let missing = home.join("no-such-cli");
    let claude = fake_cli(&home.join("fake-bin"), "claude", "2.1.0 (Claude Code)").unwrap_or_else(|| missing.clone());
    let run = |pools: &str, env: &[(&str, &std::path::Path)]| {
        let args = ["install", "--pools", pools, "--bin-dir", bin_dir.to_str().unwrap(), "--config-dir", cfg_dir.to_str().unwrap(), "--json"];
        let mut cmd = isolated_cli_command(home, &args);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = run_isolated(&mut cmd);
        assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        // No installer started: stderr carries no "자동 설치합니다" line.
        assert!(!String::from_utf8_lossy(&out.stderr).contains("자동 설치합니다"), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    // Claude present, Codex/agy overridden to missing files (the user's choice): nothing installed;
    // Grok and Cursor are missing too but stay opt-in.
    let env = [
        ("TEAMCLAUDE_CLAUDE_BIN", claude.as_path()),
        ("TEAMCODEX_CODEX_BIN", missing.as_path()),
        ("TEAMAGY_AGY_BIN", missing.as_path()),
    ];
    let j = run("claude,codex,agy,grok,cursor,gateway", &env);
    assert_eq!(j["ok"], true, "{j}");
    assert_eq!(j["clis"], serde_json::json!([]), "{j}");
    // Pools outside the three never get a CLI step, even with nothing installed.
    let j = run("grok,cursor,gateway", &[]);
    assert_eq!(j["clis"], serde_json::json!([]), "{j}");
}

#[test]
fn cli_status_json_reports_installed_and_missing_external_clis() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let claude = fake_cli(&home.join("fake-bin"), "claude", "2.1.0 (Claude Code)");
    let grok = fake_cli(&home.join("fake-bin"), "grok", "grok 0.9.1");

    let with_fakes = |args: &[&str]| {
        let mut cmd = isolated_cli_command(home, args);
        if let (Some(c), Some(g)) = (&claude, &grok) {
            cmd.env("TEAMCLAUDE_CLAUDE_BIN", c).env("TEAMGROK_GROK_BIN", g);
        }
        cmd
    };

    let out = run_isolated(&mut with_fakes(&["cli", "status", "--json"]));
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["ok"], true, "{j}");
    let rows = j["clis"].as_array().unwrap();
    let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["claude", "codex", "agy", "grok", "cursor-agent"], "{j}");
    let row = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap();
    for id in ["codex", "agy", "cursor-agent"] {
        assert_eq!(row(id)["installed"], false, "{id}: {j}");
        assert_eq!(row(id)["binPath"], Value::Null, "{id}: {j}");
        assert!(row(id)["installerUrl"].as_str().unwrap().starts_with("https://"), "{id}: {j}");
    }
    assert_eq!(row("agy")["requiredForLogin"], true);
    assert_eq!(row("codex")["requiredForLogin"], false);
    if let (Some(c), Some(g)) = (&claude, &grok) {
        assert_eq!(row("claude")["installed"], true, "{j}");
        assert_eq!(row("claude")["binPath"], c.display().to_string());
        assert_eq!(row("claude")["version"], "2.1.0 (Claude Code)");
        assert_eq!(row("claude")["source"], "envOverride");
        assert_eq!(row("grok")["installed"], true, "{j}");
        assert_eq!(row("grok")["binPath"], g.display().to_string());
        assert_eq!(row("grok")["version"], "grok 0.9.1");

        // Text mode, and a pool-scoped status (prefix form) lists that pool only.
        let out = run_isolated(&mut with_fakes(&["cli", "status"]));
        let t = String::from_utf8_lossy(&out.stdout);
        assert!(t.contains("[설치됨] Claude Code CLI (claude) 2.1.0 (Claude Code)"), "{t}");
        assert!(t.contains("[미설치] OpenAI Codex CLI (codex)") && t.contains("teamproxy cli install codex"), "{t}");
        let out = run_isolated(&mut with_fakes(&["grok", "cli", "status", "--json"]));
        let j: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(j["clis"].as_array().unwrap().len(), 1, "{j}");
        assert_eq!(j["clis"][0]["id"], "grok");

        // Already installed: no download, "이미 설치됨" and exit 0 (text and JSON).
        let out = run_isolated(&mut with_fakes(&["cli", "install", "claude"]));
        assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let t = String::from_utf8_lossy(&out.stdout);
        assert!(t.contains("이미 설치됨") && t.contains(&c.display().to_string()) && t.contains("2.1.0"), "{t}");
        let out = run_isolated(&mut with_fakes(&["cli", "install", "claude", "--json"]));
        assert_eq!(out.status.code(), Some(0));
        let lines: Vec<Value> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let done = &lines[0];
        assert_eq!((done["event"].as_str(), done["done"].as_bool(), done["ok"].as_bool()), (Some("done"), Some(true), Some(true)), "{done}");
        assert_eq!(done["alreadyInstalled"], true);
        assert_eq!(done["installed"], true);
        assert_eq!(done["version"], "2.1.0 (Claude Code)");
    }

    // A name that is no pool is a usage error, never "all".
    let out = run_isolated(&mut isolated_cli_command(home, &["cli", "install", "cdex", "--json"]));
    assert_eq!(out.status.code(), Some(1));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((j["done"].as_bool(), j["ok"].as_bool()), (Some(true), Some(false)), "{j}");
    assert!(j["message"].as_str().unwrap_or_default().contains("cdex") || j.to_string().contains("cdex"), "{j}");
    // `cli install` with neither a name nor a pool alias asks for one.
    let out = run_isolated(&mut isolated_cli_command(home, &["cli", "install"]));
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("설치할 풀을 지정하세요"));
}

#[test]
fn gateway_cli_install_needs_no_external_cli_and_exits_zero() {
    let tmp = tempfile::tempdir().unwrap();
    let out = run_isolated(&mut isolated_cli_command(tmp.path(), &["gateway", "cli", "install"]));
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("별도 외부 CLI가 필요 없는 풀입니다"));
    let out = run_isolated(&mut isolated_cli_command(tmp.path(), &["cli", "install", "gateway", "--json"]));
    assert_eq!(out.status.code(), Some(0));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["event"], "done", "{j}");
    assert_eq!((j["done"].as_bool(), j["ok"].as_bool()), (Some(true), Some(true)), "{j}");
    assert_eq!(j["notRequired"], true);
    let out = run_isolated(&mut isolated_cli_command(tmp.path(), &["gateway", "cli", "status"]));
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("별도 외부 CLI가 필요 없는 풀입니다"));
}

#[test]
fn doctor_suggests_cli_install_for_missing_external_clis() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    close_missing_pools(&cfg_dir);
    let dir = cfg_dir.to_str().unwrap();

    let out = run_isolated(&mut isolated_cli_command(tmp.path(), &["doctor", "--json", "--config-dir", dir]));
    let j: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)));
    let checks = j["checks"].as_array().unwrap();
    for pool in ["claude", "codex", "agy", "grok", "cursor"] {
        let fix = format!("teamproxy cli install {pool}");
        assert!(
            checks.iter().any(|c| c["area"] == "cli" && c["fix"] == fix.as_str()),
            "no `{fix}` fix: {j}"
        );
    }
    let out = run_isolated(&mut isolated_cli_command(tmp.path(), &["doctor", "--config-dir", dir]));
    let t = String::from_utf8_lossy(&out.stdout);
    assert!(t.contains("teamproxy cli install agy") && t.contains("로그인에 필수"), "{t}");
}

#[test]
fn agy_login_without_the_binary_or_a_configured_client_stops_with_the_install_command() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamagy.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
    // Any OAuth traffic would hit a closed loopback port, never the network.
    cfg.agy_token_url = Some(format!("http://127.0.0.1:{}/token", closed_port()));
    cfg.agy_auth_url = Some(format!("http://127.0.0.1:{}/auth", closed_port()));
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let cfg_arg = cfg_path.to_str().unwrap();

    let out = run_isolated(&mut isolated_cli_command(tmp.path(), &["agy", "login", "--json", "--config", cfg_arg]));
    assert_eq!(out.status.code(), Some(1), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    // stdout stays one terminal JSON line.
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((j["done"].as_bool(), j["ok"].as_bool()), (Some(true), Some(false)), "{j}");
    assert!(j.to_string().contains("teamproxy cli install agy"), "{j}");

    let out = run_isolated(&mut isolated_cli_command(tmp.path(), &["agy", "login", "--config", cfg_arg]));
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("Antigravity (agy) CLI가 아직 설치되지 않았습니다") && err.contains("teamproxy cli install agy"), "{err}");
    assert!(out.stdout.is_empty(), "no login URL was printed: {}", String::from_utf8_lossy(&out.stdout));
}

#[test]
fn run_passthrough_never_leaks_teamproxy_flags_into_pool_cli() {
    use teamproxy_cli::commands::build_pool_cli_args;
    let args: Vec<String> = ["--config", "/x/teamclaude.json", "--", "--config", "mine", "-p", "hi"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let built = build_pool_cli_args(PoolKind::Anthropic, &args, false).unwrap();
    assert_eq!(
        built,
        vec!["--dangerously-skip-permissions", "--config", "mine", "-p", "hi"]
    );
    // `teamclaude -- --config x` keeps the `--` for `run`, so `--config` is the CLI's.
    let inv = resolve_multicall(&["teamclaude".to_string(), "--".to_string(), "--config".to_string(), "x".to_string()]);
    assert_eq!(inv.args, vec!["--", "--config", "x"]);
}

/// A GitHub `releases/latest` API answer for a version far ahead of this build, with all asset
/// download URLs pointing back at the loopback test server.
fn mock_latest_release_body(base_url: &str) -> Value {
    let tag = "v99.0.0";
    let base = base_url.trim_end_matches('/');
    let asset = |name: &str| {
        json!({
            "name": name,
            "size": 1024,
            "browser_download_url":
                format!("{base}/cineraria01/teamproxy/releases/download/{tag}/{name}"),
        })
    };
    json!({
        "tag_name": tag,
        "name": "TeamProxy 99.0.0",
        "body": "테스트 릴리스",
        "assets": [
            asset("SHA256SUMS.txt"),
            asset("SHA256SUMS.txt.sig"),
            asset("TeamProxy-99.0.0-linux-x64.tar.gz"),
            asset("TeamProxy-99.0.0-linux-x64-musl-cli.tar.gz"),
            asset("TeamProxy-99.0.0-windows-x64.zip"),
            asset("TeamProxy-99.0.0-macos-arm64.app.zip"),
        ],
    })
}

/// The last non-empty stdout line as JSON (NDJSON streams end on `done`).
fn last_json_line(out: &std::process::Output) -> Value {
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or_else(|| {
        panic!("no stdout; stderr: {}", String::from_utf8_lossy(&out.stderr))
    });
    serde_json::from_str(line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}"))
}

#[test]
fn self_update_check_reads_a_loopback_release_and_a_dev_build_never_downloads() {
    use teamproxy_cli::commands::{self_update_check_json, self_update_check_lines};
    use teamproxy_core::updater::{
        check_for_update, ReleaseSourceConfig, SelfUpdateTarget, UnsupportedInstallReason,
        CURRENT_VERSION, RELEASE_PUBLIC_KEY_B64, RELEASE_REPO,
    };

    const API_PATH: &str = "/repos/cineraria01/teamproxy/releases/latest";
    let base_url_slot: Arc<std::sync::OnceLock<String>> = Arc::new(std::sync::OnceLock::new());
    let base_for_route = base_url_slot.clone();
    let server = MockServer::start(move |method, path| {
        if method == "GET" && path == API_PATH {
            let base = base_for_route.get().map(String::as_str).unwrap_or("http://127.0.0.1");
            (200, mock_latest_release_body(base))
        } else {
            (404, json!({ "message": "Not Found" }))
        }
    });
    let _ = base_url_slot.set(server.url());

    // Place a copy/hard-link of the compiled CLI under `<tmp>/target/debug/<exe>` so this test
    // always classifies as `DevBuild` regardless of what `CARGO_TARGET_DIR` is named, guaranteeing
    // zero external network requests.
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let real_bin = std::path::Path::new(bin_path());
    let bin_name = real_bin.file_name().unwrap();
    let dev_dir = home.join("target").join("debug");
    std::fs::create_dir_all(&dev_dir).unwrap();
    let dev_bin = dev_dir.join(bin_name);
    if std::fs::hard_link(real_bin, &dev_bin).is_err() {
        std::fs::copy(real_bin, &dev_bin).unwrap();
    }
    let dev_target = teamproxy_platform::inspect_self_update_target_for(&dev_bin);
    assert_eq!(dev_target, SelfUpdateTarget::Unsupported(UnsupportedInstallReason::DevBuild));

    // Direct test seam (`ReleaseSourceConfig`) against the loopback mock server: production
    // binaries never honor an env var for loopback HTTP release sources.
    let cfg = ReleaseSourceConfig {
        repo: RELEASE_REPO.to_string(),
        api_base: server.url(),
        web_base: server.url(),
        public_keys: vec![RELEASE_PUBLIC_KEY_B64.to_string()],
        allow_loopback_for_test: true,
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let info = rt.block_on(check_for_update(&cfg, CURRENT_VERSION, &dev_target)).unwrap();
    assert!(
        info.release.assets.iter().all(|a| a.url.starts_with(&server.url())),
        "all mock asset URLs stay on loopback: {:?}",
        info.release.assets
    );

    // --check --json contract: one JSON object from the mock API, dev build marked unsupported.
    let v = self_update_check_json(&info, Some(UnsupportedInstallReason::DevBuild));
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["current"].as_str(), Some(env!("CARGO_PKG_VERSION")), "{v}");
    assert_eq!(v["latest"].as_str().map(|l| l.trim_start_matches('v')), Some("99.0.0"), "{v}");
    assert_eq!(v["updateAvailable"], true, "{v}");
    assert_eq!(v["supported"], false, "{v}");
    assert!(v["reason"].as_str().is_some_and(|r| !r.is_empty()), "{v}");
    assert!(v.get("asset").is_some(), "{v}");
    assert_eq!(v["reasonCode"], "devBuild", "{v}");
    let seen = server.seen();
    assert!(seen.iter().any(|r| r.method == "GET" && r.path == API_PATH), "{seen:?}");

    // --check for humans.
    let text = self_update_check_lines(&info).join("\n");
    assert!(text.contains("새 버전 v99.0.0"), "{text}");
    assert!(text.contains("자동 업데이트를 할 수 없습니다"), "{text}");

    let self_update = |args: &[&str]| {
        let mut full = vec!["self-update"];
        full.extend_from_slice(args);
        run_isolated(&mut isolated_cli_command_with_bin(&dev_bin, home, &full))
    };

    // Applying from a dev build is refused before any request reaches the release source.
    let before = server.seen().len();
    let out = self_update(&["--json"]);
    assert_eq!(out.status.code(), Some(1), "stdout: {}", String::from_utf8_lossy(&out.stdout));
    let done = last_json_line(&out);
    assert_eq!(done["event"], "done", "{done}");
    assert_eq!((done["done"].as_bool(), done["ok"].as_bool()), (Some(true), Some(false)), "{done}");
    assert_eq!(done["kind"], "unsupportedPath", "{done}");
    assert!(done["error"].as_str().is_some_and(|e| !e.is_empty()), "{done}");
    assert_eq!(done["reasonCode"], "devBuild", "{done}");

    let out = self_update(&["--force"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("자체 업데이트 실패"), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(server.seen().len(), before, "a refused update makes no request: {:?}", server.seen());

    // Unknown arguments are a usage error, also before any request.
    let out = self_update(&["--chek", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(last_json_line(&out)["error"], "usage");
    assert_eq!(server.seen().len(), before);

    // Help: the top-level one lists the command, `self-update --help` explains it.
    let out = run_isolated(&mut isolated_cli_command_with_bin(&dev_bin, home, &["--help"]));
    assert_eq!(out.status.code(), Some(0));
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("self-update [--check] [--force] [--json]"), "{help}");
    let out = self_update(&["--help"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("사용법: teamproxy self-update"));
    assert_eq!(server.seen().len(), before);
    drop(server);
}

#[test]
fn cli_rename_by_index_and_name_and_validation_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamgateway.json");
    let raw = json!({
        "provider": "gateway",
        "proxy": { "port": closed_port(), "apiKey": "tc-test-key-0123456789abcdef" },
        "accounts": [
            { "name": "opengateway-1", "type": "apikey", "apiKey": "sk-gw-1" },
            { "name": "alpha-2", "type": "apikey", "apiKey": "sk-gw-2" }
        ]
    });
    std::fs::write(&cfg_path, raw.to_string()).unwrap();

    // 1. Rename by 1-based index
    let out = run_in(tmp.path(), &cfg_path, &["gateway", "rename", "1", "gw-main", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "rename by index failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["oldName"], "opengateway-1", "{body}");
    assert_eq!(body["newName"], "gw-main", "{body}");
    let disk1: Value = serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    let persisted_id = disk1["accounts"][0]["id"].as_str().unwrap_or("").to_string();
    assert!(!persisted_id.is_empty(), "id must be persisted on disk: {disk1}");
    assert_eq!(disk1["accounts"][0]["name"], "gw-main");

    // 2. Rename by current name (and allow bracketed HUD alias `lt-1 [cine]` style)
    let out = run_in(tmp.path(), &cfg_path, &["gateway", "rename", "gw-main", "gw [cine]", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let disk2: Value = serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(disk2["accounts"][0]["name"], "gw [cine]");
    assert_eq!(disk2["accounts"][0]["id"].as_str(), Some(persisted_id.as_str()));

    // 3. Empty / whitespace-only new name must fail
    let out = run_in(tmp.path(), &cfg_path, &["gateway", "rename", "1", "   ", "--json"]);
    assert_eq!(out.status.code(), Some(1), "empty name must be rejected");
    let err_empty: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(err_empty["error"], "invalid_name", "{err_empty}");

    // 4. Duplicate name within pool must fail
    let out = run_in(tmp.path(), &cfg_path, &["gateway", "rename", "1", "alpha-2", "--json"]);
    assert_eq!(out.status.code(), Some(1), "duplicate name must be rejected");
    let err_dup: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(err_dup["error"], "invalid_name", "{err_dup}");

    // 5. Missing target (name or out-of-range index) must fail
    let out = run_in(tmp.path(), &cfg_path, &["gateway", "rename", "ghost", "new-name", "--json"]);
    assert_eq!(out.status.code(), Some(1), "missing name target must fail");
    let err_ghost: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(err_ghost["error"], "account_not_found", "{err_ghost}");
    let out = run_in(tmp.path(), &cfg_path, &["gateway", "rename", "99", "new-name", "--json"]);
    assert_eq!(out.status.code(), Some(1), "out-of-range index target must fail");
    let err_oob: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(err_oob["error"], "account_not_found", "{err_oob}");

    // 6. Control characters / newlines and >64 chars must fail without modifying disk
    let before_invalid = std::fs::read_to_string(&cfg_path).unwrap();
    for bad in ["line1\nline2", "has\ttab", "has\rreturn"] {
        let out = run_in(tmp.path(), &cfg_path, &["gateway", "rename", "1", bad, "--json"]);
        assert_eq!(out.status.code(), Some(1), "control char name {bad:?} must be rejected");
        let err_ctrl: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(err_ctrl["error"], "invalid_name", "{err_ctrl}");
    }
    let too_long_ascii = "a".repeat(65);
    let out = run_in(tmp.path(), &cfg_path, &["gateway", "rename", "1", &too_long_ascii, "--json"]);
    assert_eq!(out.status.code(), Some(1), "65-char ASCII name must be rejected");
    let err_len: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(err_len["error"], "invalid_name", "{err_len}");
    let too_long_korean = "가".repeat(65);
    let out = run_in(tmp.path(), &cfg_path, &["gateway", "rename", "1", &too_long_korean, "--json"]);
    assert_eq!(out.status.code(), Some(1), "65-char Korean name must be rejected");
    let err_klen: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(err_klen["error"], "invalid_name", "{err_klen}");
    assert_eq!(
        std::fs::read_to_string(&cfg_path).unwrap(),
        before_invalid,
        "rejected renames must not rewrite config on disk"
    );
}

#[test]
fn cli_rename_across_pools_remote_guard_and_help_listing() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. `--help` lists `rename` in account management section for generic & pool-prefixed CLI
    for args in [&["--help"][..], &["codex", "--help"][..], &["agy", "--help"][..]] {
        let out = Command::new(bin_path()).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(0));
        let help = String::from_utf8_lossy(&out.stdout);
        assert!(
            help.contains("rename <번호|이름> <새 이름> [--json]"),
            "help for {args:?} missing rename line:\n{help}"
        );
    }

    // 2. Rename works across claude, codex, and agy pools (JSON and text output)
    let pools = [
        ("claude", PoolKind::Anthropic, "teamclaude.json", "teamclaude"),
        ("codex", PoolKind::Codex, "teamcodex.json", "teamcodex"),
        ("agy", PoolKind::Agy, "teamagy.json", "teamagy"),
    ];
    for (prefix, pool, filename, cli_name) in pools {
        let cfg_path = tmp.path().join(filename);
        let mut cfg = TeamProxyConfig::create_default(pool);
        cfg.proxy.port = closed_port();
        cfg.accounts = vec![AccountConfig {
            name: "acct-old".to_string(),
            account_type: "oauth".to_string(),
            provider: Some(pool.as_provider_str().to_string()),
            access_token: Some("tok-1".to_string()),
            ..Default::default()
        }];
        save_config_atomic(&cfg_path, &cfg).unwrap();

        let out = run_in(tmp.path(), &cfg_path, &[prefix, "rename", "1", "acct-mid", "--json"]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{prefix} json rename failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let body: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(body["n"], 1, "{body}");
        assert_eq!(body["oldName"], "acct-old", "{body}");
        assert_eq!(body["newName"], "acct-mid", "{body}");
        assert_eq!(body["applied"], "config_only", "{body}");
        let id = body["id"].as_str().unwrap().to_string();
        assert!(!id.is_empty(), "{body}");

        let out_txt = run_in(tmp.path(), &cfg_path, &[prefix, "rename", "acct-mid", "lt-1 [cine]"]);
        assert_eq!(
            out_txt.status.code(),
            Some(0),
            "{prefix} text rename failed: {}",
            String::from_utf8_lossy(&out_txt.stderr)
        );
        let stdout = String::from_utf8_lossy(&out_txt.stdout);
        assert!(
            stdout.contains(&format!("[{cli_name}] 계정 이름 변경: \"acct-mid\" → \"lt-1 [cine]\" (config_only)")),
            "unexpected text output: {stdout}"
        );
        let disk: Value = serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(disk["accounts"][0]["name"], "lt-1 [cine]");
        assert_eq!(disk["accounts"][0]["id"].as_str(), Some(id.as_str()));
    }

    // 3. Remote client mode refuses rename without overwriting local config
    let (remote_tmp, remote_cfg) = remote_client_env("https://example.ts.net:8456");
    let before_remote = std::fs::read_to_string(&remote_cfg).unwrap();
    let out_remote = run_in(remote_tmp.path(), &remote_cfg, &["claude", "rename", "1", "new-name", "--json"]);
    assert_eq!(out_remote.status.code(), Some(1), "remote mode must refuse rename");
    assert_eq!(
        std::fs::read_to_string(&remote_cfg).unwrap(),
        before_remote,
        "remote config must remain untouched"
    );
}

/// A fake `claude` for `run`: `auth status` answers "logged in" (the local-mode OAuth fallback
/// probe); otherwise it writes its own pid and the variables `run` hands over next to itself and
/// exits 7. A POSIX script written at test time — `None` on Windows (no exec hand-over there).
fn fake_handover_cli(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    if teamproxy_platform::platform_name() == "windows" {
        return None;
    }
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("claude");
    // Builtins only: the isolated child runs with an empty PATH.
    let script = r#"#!/bin/sh
if [ "$1" = auth ]; then echo '{"loggedIn":true}'; exit 0; fi
here="${0%/*}"
echo $$ > "$here/pid"
printf '%s\n' "${TEAMCLAUDE_SESSION_SUPERVISED-unset}" "${ANTHROPIC_BASE_URL-unset}" "${ANTHROPIC_API_KEY-unset}" "${TEAMCLAUDE_CONFIG-unset}" "$*" > "$here/env"
exit 7
"#;
    std::fs::write(&path, script).unwrap();
    let chmod = Command::new("/bin/chmod").arg("755").arg(&path).status().unwrap();
    assert!(chmod.success());
    Some(path)
}

/// Run `teamproxy claude run` against `cfg_path` with `claude` = `fake`; returns the launched
/// `teamproxy` pid and its output.
fn run_with_fake_claude(
    home: &std::path::Path,
    cfg_path: &std::path::Path,
    fake: &std::path::Path,
) -> (u32, std::process::Output) {
    let child = isolated_cli_command(home, &["claude", "run", "--", "--fake-flag"])
        .env("TEAMCLAUDE_CONFIG", cfg_path)
        .env("TEAMCLAUDE_CLAUDE_BIN", fake)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    (pid, wait_child(child))
}

fn read_handover(dir: &std::path::Path) -> (u32, Vec<String>) {
    let pid = std::fs::read_to_string(dir.join("pid")).expect("fake CLI ran");
    let env = std::fs::read_to_string(dir.join("env")).unwrap();
    (pid.trim().parse().unwrap(), env.lines().map(str::to_string).collect())
}

/// `run` hands its own process over to the pool CLI (Unix exec): the CLI runs under the pid
/// that was launched, its exit code comes back unchanged and it gets the variables `run` sets —
/// so no `teamproxy` process stays behind under a user's session for an updater to stop.
#[test]
fn run_hands_its_process_over_to_the_pool_cli() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let bin_dir = home.join("fake-bin");
    let Some(fake) = fake_handover_cli(&bin_dir) else { return };
    // Remote client mode for Claude starts no relay and no server: nothing to reach.
    let url = format!("http://127.0.0.1:{}", closed_port());
    let (_cfg_tmp, cfg_path) = remote_client_env(&url);

    let (launched, out) = run_with_fake_claude(home, &cfg_path, &fake);
    assert_eq!(out.status.code(), Some(7), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let (cli_pid, env) = read_handover(&bin_dir);
    assert_eq!(cli_pid, launched, "the pool CLI must run as the launched teamproxy process (exec)");
    assert_eq!(env[0], "1", "TEAMCLAUDE_SESSION_SUPERVISED: {env:?}");
    assert_eq!(env[1], url, "ANTHROPIC_BASE_URL: {env:?}");
    assert_eq!(env[2], "remote-token-abc", "ANTHROPIC_API_KEY: {env:?}");
    assert_eq!(env[3], "unset", "teamproxy routing variables never reach the CLI: {env:?}");
    assert!(env[4].contains("--fake-flag"), "argv after -- is passed: {env:?}");
}

/// Claude Code keeps its settings and login in `CLAUDE_CONFIG_DIR` when it is set: the key
/// pre-approval and the default import source follow it there and leave `HOME` alone.
#[test]
fn claude_config_dir_is_where_the_approval_and_the_default_import_go() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = tmp.path().join("claude-dir");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&claude_dir).unwrap();

    // A login file without a token: read (from the right place) and refused before any request.
    std::fs::write(claude_dir.join(".credentials.json"), r#"{"claudeAiOauth":{}}"#).unwrap();
    let local = home.join("teamclaude.json");
    save_config_atomic(&local, &config_on_closed_port(PoolKind::Anthropic)).unwrap();
    let out = run_isolated(
        isolated_cli_command(&home, &["claude", "import", "--json", "--config", local.to_str().unwrap()])
            .env("CLAUDE_CONFIG_DIR", &claude_dir),
    );
    let msg = String::from_utf8_lossy(&out.stdout);
    assert!(msg.contains("missing accessToken"), "import must read CLAUDE_CONFIG_DIR's login: {msg}");

    let bin_dir = home.join("fake-bin");
    let Some(fake) = fake_handover_cli(&bin_dir) else { return };
    let (_cfg_tmp, cfg_path) = remote_client_env(&format!("http://127.0.0.1:{}", closed_port()));
    let out = run_isolated(
        isolated_cli_command(&home, &["claude", "run"])
            .env("TEAMCLAUDE_CONFIG", &cfg_path)
            .env("TEAMCLAUDE_CLAUDE_BIN", &fake)
            .env("CLAUDE_CONFIG_DIR", &claude_dir)
            .stdin(Stdio::null()),
    );
    assert_eq!(out.status.code(), Some(7), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(!home.join(".claude.json").exists(), "Claude Code never reads HOME's file here");
    let raw = std::fs::read_to_string(claude_dir.join(".claude.json")).expect("approval in CLAUDE_CONFIG_DIR");
    let v: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["customApiKeyResponses"]["approved"][0], "remote-token-abc", "{v}");
}

/// The login check of local mode sees what the launched Claude Code will see: a key or token in
/// the shell is removed for `run`, so it must not make `claude auth status` answer "logged in" —
/// that dropped the pool-token fallback and left the worker at the login screen.
#[test]
fn a_shell_api_key_never_hides_that_claude_needs_the_pool_token() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let bin_dir = home.join("fake-bin");
    let Some(fake) = fake_handover_cli(&bin_dir) else { return };
    // This `claude` has no login of its own: only a variable makes it one.
    std::fs::write(
        &fake,
        r#"#!/bin/sh
if [ "$1" = auth ]; then
  if [ -n "$ANTHROPIC_API_KEY$ANTHROPIC_AUTH_TOKEN" ]; then echo '{"loggedIn":true}'; else echo '{"loggedIn":false}'; fi
  exit 0
fi
printf '%s\n' "${CLAUDE_CODE_OAUTH_TOKEN-unset}" "${ANTHROPIC_API_KEY-unset}" "${ANTHROPIC_AUTH_TOKEN-unset}" > "${0%/*}/env"
exit 7
"#,
    )
    .unwrap();
    let cfg_path = home.join("teamclaude.json");
    let mut cfg = lifecycle_config(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    cfg.active_warmup = Some(false);
    cfg.anthropic_token_url = Some(format!("http://127.0.0.1:{}/token", closed_port()));
    cfg.accounts.push(AccountConfig {
        name: "lt-1".to_string(),
        account_type: "oauth".to_string(),
        access_token: Some("pool-token-1".to_string()),
        enabled: Some(true),
        ..Default::default()
    });
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let _guard = ServerGuard::new(home, &cfg_path);
    let cfg_s = cfg_path.to_str().unwrap();
    let up = run_lifecycle(home, &cfg_path, &["server", "--daemon", "--port", "0", "--config", cfg_s]);
    assert!(up.status.success(), "stderr: {}", String::from_utf8_lossy(&up.stderr));

    for var in ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"] {
        let out = run_isolated(
            isolated_cli_command(home, &["claude", "run"])
                .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
                .env_remove("ANTHROPIC_API_KEY")
                .env_remove("ANTHROPIC_AUTH_TOKEN")
                .env(var, "shell-value")
                .env("TEAMCLAUDE_CONFIG", &cfg_path)
                .env("TEAMCLAUDE_CLAUDE_BIN", &fake)
                .stdin(Stdio::null()),
        );
        assert_eq!(out.status.code(), Some(7), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let env = std::fs::read_to_string(bin_dir.join("env")).unwrap();
        let env: Vec<&str> = env.lines().collect();
        assert_eq!(env, ["pool-token-1", "unset", "unset"], "{var} in the shell");
    }
}

/// A shell that points Claude Code at another provider (Bedrock, Vertex, …) would have the session
/// pass the pool by: `run` and `resume` start it without those switches in both modes, say so once
/// by name (never the value), and say nothing when there was nothing to remove.
#[test]
fn claude_never_starts_with_a_switch_to_another_provider() {
    const SWITCHES: [&str; 6] = [
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_MANTLE",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
        "CLAUDE_CODE_USE_ANTHROPIC_AWS",
        "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    ];
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let bin_dir = home.join("fake-bin");
    let Some(fake) = fake_handover_cli(&bin_dir) else { return };
    // Logged in only through a switch: the pool token must still reach the session.
    let seen: String = SWITCHES.iter().map(|name| format!(" \"${{{name}-unset}}\"")).collect();
    let any: String = SWITCHES.iter().map(|name| format!("${name}")).collect();
    std::fs::write(
        &fake,
        format!(
            r#"#!/bin/sh
if [ "$1" = auth ]; then
  if [ -n "{any}" ]; then echo '{{"loggedIn":true}}'; else echo '{{"loggedIn":false}}'; fi
  exit 0
fi
printf '%s\n' "${{CLAUDE_CODE_USE_POWERSHELL_TOOL-unset}}" "${{CLAUDE_CODE_OAUTH_TOKEN-unset}}"{seen} > "${{0%/*}}/env"
exit 7
"#
        ),
    )
    .unwrap();

    let remote_url = format!("http://127.0.0.1:{}", closed_port());
    let (_cfg_tmp, remote_cfg) = remote_client_env(&remote_url);
    let local_cfg = home.join("teamclaude.json");
    let mut cfg = lifecycle_config(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    cfg.active_warmup = Some(false);
    cfg.accounts.push(AccountConfig {
        name: "lt-1".to_string(),
        account_type: "oauth".to_string(),
        access_token: Some("pool-token-1".to_string()),
        enabled: Some(true),
        ..Default::default()
    });
    save_config_atomic(&local_cfg, &cfg).unwrap();
    let _guard = ServerGuard::new(home, &local_cfg);
    let local_s = local_cfg.to_str().unwrap();
    let up = run_lifecycle(home, &local_cfg, &["server", "--daemon", "--port", "0", "--config", local_s]);
    assert!(up.status.success(), "stderr: {}", String::from_utf8_lossy(&up.stderr));

    let launch = |cfg_path: &std::path::Path, args: &[&str], set: &[(&str, &str)]| {
        let mut cmd = isolated_cli_command(home, args);
        for name in SWITCHES {
            cmd.env_remove(name);
        }
        let out = run_isolated(
            cmd.env_remove("CLAUDE_CODE_OAUTH_TOKEN")
                .env("CLAUDE_CODE_USE_POWERSHELL_TOOL", "1")
                .envs(set.iter().copied())
                .env("TEAMCLAUDE_CONFIG", cfg_path)
                .env("TEAMCLAUDE_CLAUDE_BIN", &fake)
                .stdin(Stdio::null()),
        );
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(out.status.code(), Some(7), "stderr: {err}");
        let env = std::fs::read_to_string(bin_dir.join("env")).unwrap();
        (env.lines().map(str::to_string).collect::<Vec<_>>(), err)
    };
    for (cfg_path, token) in [(&remote_cfg, "unset"), (&local_cfg, "pool-token-1")] {
        for args in [&["claude", "run"][..], &["claude", "resume", "session-1"][..]] {
            let all: Vec<(&str, &str)> = SWITCHES.iter().map(|name| (*name, "shell-value-9")).collect();
            let (env, err) = launch(cfg_path, args, &all);
            assert_eq!(env[..2], ["1", token], "only the switches go: {env:?}");
            assert!(env[2..].iter().all(|v| v == "unset"), "{args:?}: {env:?}");
            let notes: Vec<&str> = err.lines().filter(|l| l.contains("CLAUDE_CODE_USE_")).collect();
            assert_eq!(notes.len(), 1, "one line: {err}");
            assert!(SWITCHES.iter().all(|name| notes[0].contains(name)), "{err}");
            assert!(!err.contains("shell-value-9"), "never the value: {err}");

            let (_, err) = launch(cfg_path, args, &[("CLAUDE_CODE_USE_VERTEX", "1")]);
            assert!(err.contains("CLAUDE_CODE_USE_VERTEX") && !err.contains("BEDROCK"), "{err}");
            // Unset, or empty (what Claude Code reads as unset): nothing removed, nothing said.
            for set in [&[][..], &[("CLAUDE_CODE_USE_BEDROCK", "")][..]] {
                let (_, err) = launch(cfg_path, args, set);
                assert!(!err.contains("CLAUDE_CODE_USE_"), "{set:?}: {err}");
            }
        }
    }
}

/// The switches are Claude Code's: another pool's CLI keeps the shell's environment as it is.
#[test]
fn other_pools_keep_the_claude_provider_switches_of_the_shell() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let bin_dir = home.join("fake-bin");
    let Some(fake) = fake_cli(&bin_dir, "codex", "unused") else { return };
    std::fs::write(&fake, "#!/bin/sh\nprintf '%s' \"${CLAUDE_CODE_USE_BEDROCK-unset}\" > \"${0%/*}/env\"\nexit 7\n").unwrap();
    let cfg_path = home.join("teamcodex.json");
    let mut cfg = lifecycle_config(PoolKind::Codex);
    cfg.proxy.port = closed_port();
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let _guard = ServerGuard::for_pool(home, &cfg_path, "codex");
    let cfg_s = cfg_path.to_str().unwrap();
    let up = run_lifecycle(home, &cfg_path, &["codex", "server", "--daemon", "--port", "0", "--config", cfg_s]);
    assert!(up.status.success(), "stderr: {}", String::from_utf8_lossy(&up.stderr));
    let out = run_isolated(
        isolated_cli_command(home, &["codex", "run"])
            .env("CLAUDE_CODE_USE_BEDROCK", "1")
            .env("TEAMCLAUDE_CONFIG", &cfg_path)
            .env("TEAMCODEX_CODEX_BIN", &fake)
            .stdin(Stdio::null()),
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(7), "stderr: {err}");
    assert_eq!(std::fs::read_to_string(bin_dir.join("env")).unwrap(), "1");
    assert!(!err.contains("CLAUDE_CODE_USE_"), "{err}");
}

/// A missing pool CLI still stops with the install hint (nothing to hand over to).
#[test]
fn run_without_the_pool_cli_prints_the_install_hint() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let (_cfg_tmp, cfg_path) = remote_client_env(&format!("http://127.0.0.1:{}", closed_port()));
    let (_, out) = run_with_fake_claude(home, &cfg_path, &home.join("no-such-claude"));
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("아직 설치되지 않았습니다") && err.contains("cli install"), "stderr: {err}");
}

/// Local mode, a pool whose CLI path is not pre-checked (Codex): the hand-over itself finds no
/// such file, and that `NotFound` still becomes the install hint — not a bare "No such file or
/// directory". The daemon `run` hands over to is stopped by the guard.
#[test]
fn run_in_local_mode_turns_a_missing_pool_cli_at_hand_over_into_the_install_hint() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let cfg_path = home.join("teamcodex.json");
    let mut cfg = lifecycle_config(PoolKind::Codex);
    cfg.proxy.port = closed_port();
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let _guard = ServerGuard::new(home, &cfg_path);
    // The local daemon is up on a port the OS picked (`--port 0`); `run` uses it as it is.
    let cfg_s = cfg_path.to_str().unwrap();
    let up = run_lifecycle(home, &cfg_path, &["codex", "server", "--daemon", "--port", "0", "--config", cfg_s]);
    assert!(up.status.success(), "stderr: {}", String::from_utf8_lossy(&up.stderr));
    let daemon = teamproxy_core::config::read_server_state(&cfg_path).expect("daemon wrote .server.json");

    let child = isolated_cli_command(home, &["codex", "run"])
        .env("TEAMCLAUDE_CONFIG", &cfg_path)
        .env("TEAMCODEX_CODEX_BIN", home.join("no-such-codex"))
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let out = wait_child(child);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        teamproxy_core::config::read_server_state(&cfg_path).map(|s| s.pid),
        Some(daemon.pid),
        "run reached the local hand-over with the running daemon (no second one): {err}"
    );
    assert_eq!(out.status.code(), Some(1), "stderr: {err}");
    assert!(err.contains("아직 설치되지 않았습니다") && err.contains("cli install"), "stderr: {err}");
    assert!(err.contains("teamproxy cli install codex"), "the Codex hint: {err}");
}

/// Local mode: the background server `run` starts is its own process and outlives the pool CLI
/// it handed over to (the CLI exiting never takes the daemon down).
#[test]
fn run_in_local_mode_hands_over_and_the_started_daemon_outlives_the_cli() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let bin_dir = home.join("fake-bin");
    let Some(fake) = fake_handover_cli(&bin_dir) else { return };
    // The daemon `run` starts binds the configured port (the contract checked below).
    let port = daemon_port();
    let cfg_path = local_server_config(home, None, port);
    let _guard = ServerGuard::new(home, &cfg_path);

    let (launched, out) = run_with_fake_claude(home, &cfg_path, &fake);
    let state = teamproxy_core::config::read_server_state(&cfg_path);
    assert_eq!(out.status.code(), Some(7), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let (cli_pid, env) = read_handover(&bin_dir);
    assert_eq!(cli_pid, launched, "the pool CLI must run as the launched teamproxy process (exec)");
    let state = state.expect("run started a daemon (.server.json)");
    assert_ne!(state.pid, launched, "the server is a separate process");
    assert_eq!(state.port, port, "run's daemon binds the configured port");
    assert_eq!(env[0], "1", "{env:?}");
    assert_eq!(env[1], format!("http://127.0.0.1:{}", state.port), "{env:?}");
    assert_eq!(env[2], "unset", "local mode removes ANTHROPIC_API_KEY: {env:?}");

    // The CLI is gone; the daemon still answers and is stopped by its verified pid.
    let cfg_s = cfg_path.to_str().unwrap();
    let stop = run_lifecycle(home, &cfg_path, &["stop", "--json", "--config", cfg_s]);
    assert!(stop.status.success(), "stop stderr: {}", String::from_utf8_lossy(&stop.stderr));
    let sj: Value = serde_json::from_slice(&stop.stdout).unwrap();
    assert_eq!(sj["stopped"], true, "daemon must outlive the CLI: {sj}");
    assert_eq!(sj["pid"], state.pid, "{sj}");
}

/// 2026-12-16: 2.0.34 refused `teamclaude server --headless` (exit 2) — the argument the old
/// `systemd --user` units of the Linux machines still start the server with — and systemd
/// restarted it in a loop. The argument is taken and does nothing: the foreground server comes
/// up on a temp config (`--port 0`), and `restart --headless` replaces it.
#[test]
fn server_and_restart_take_the_old_systemd_headless_argument() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let mut cfg = lifecycle_config(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let cfg_s = cfg_path.to_str().unwrap();
    let _guard = ServerGuard::new(tmp.path(), &cfg_path);
    let state = || teamproxy_core::config::read_server_state(&cfg_path).map(|s| (s.pid, s.port));

    let mut server = spawn_cli(tmp.path(), &cfg_path, &["server", "--headless", "--port", "0", "--config", cfg_s]);
    wait_until_blocking("server --headless records itself or exits", || {
        state().is_some() || matches!(server.try_wait(), Ok(Some(_)) | Err(_))
    });
    let Some(before) = state() else {
        let out = wait_child(server);
        panic!(
            "server --headless exited {:?} without serving — stdout: {} stderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    assert_eq!(before.0, server.id(), "the foreground process itself serves");

    let restart = run_lifecycle(tmp.path(), &cfg_path, &["restart", "--json", "--headless", "--port", "0", "--config", cfg_s]);
    assert!(
        restart.status.success(),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&restart.stdout),
        String::from_utf8_lossy(&restart.stderr)
    );
    assert_ne!(state().map(|s| s.0), Some(before.0), "restart --headless starts a new process");
    // The replaced foreground server exits on its own.
    let _ = wait_child(server);
}

/// 2026-12-16: `teamclaude restart --help` restarted the real server — the lifecycle commands
/// read their flags with a lookup that skipped anything else. `-h`/`--help` before `--` now
/// prints that command's usage and touches nothing, and an argument a lifecycle command does
/// not take stops it with exit 2 naming the argument. A daemon on a temp config (`--port 0`)
/// plays the running server; its `.server.json` (pid, port) must be unchanged after each call.
#[test]
fn lifecycle_help_and_unknown_arguments_never_touch_the_server() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("teamclaude.json");
    let mut cfg = lifecycle_config(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let cfg_s = cfg_path.to_str().unwrap();
    let _guard = ServerGuard::new(tmp.path(), &cfg_path);
    let state = || teamproxy_core::config::read_server_state(&cfg_path).map(|s| (s.pid, s.port));
    let call = |args: &[&str]| {
        let mut all: Vec<&str> = args.to_vec();
        all.extend(["--config", cfg_s]);
        let out = wait_child_or_kill(spawn_cli(tmp.path(), &cfg_path, &all));
        out.unwrap_or_else(|| panic!("{args:?} kept running (it started a server instead of printing help)"))
    };
    let text = |out: &std::process::Output| {
        (String::from_utf8_lossy(&out.stdout).to_string(), String::from_utf8_lossy(&out.stderr).to_string())
    };

    // No server yet: `server --help` (which used to run a foreground server) starts nothing.
    for args in [&["server", "--help"][..], &["server", "-h"], &["server", "--daemon", "--port", "0", "--help"]] {
        let out = call(args);
        let (so, se) = text(&out);
        assert_eq!(out.status.code(), Some(0), "{args:?} stdout: {so} stderr: {se}");
        assert!(so.contains("server [--daemon]"), "{args:?} prints the server usage line: {so}");
        assert!(!so.contains("restart"), "{args:?} only the server line: {so}");
        assert_eq!(state(), None, "{args:?} started a server");
    }
    // An argument `server` does not take: exit 2 naming it, nothing started.
    let out = call(&["server", "--bogus"]);
    let (so, se) = text(&out);
    assert_eq!(out.status.code(), Some(2), "stdout: {so} stderr: {se}");
    assert!(se.contains("--bogus"), "names the unknown argument: {se}");
    assert_eq!(state(), None, "server --bogus started a server");

    // The running server every following call must leave alone.
    let up = call(&["server", "--daemon", "--port", "0"]);
    assert!(up.status.success(), "stderr: {}", String::from_utf8_lossy(&up.stderr));
    let before = state().expect("daemon wrote .server.json");

    for (args, line) in [
        (&["restart", "--help"][..], "restart"),
        (&["restart", "-h"], "restart"),
        (&["restart", "--json", "--help"], "restart"),
        (&["restart", "--port", "0", "-h"], "restart"),
        (&["stop", "--help"], "stop"),
        (&["stop", "-h"], "stop"),
    ] {
        let out = call(args);
        let (so, se) = text(&out);
        assert_eq!(out.status.code(), Some(0), "{args:?} stdout: {so} stderr: {se}");
        assert!(so.lines().any(|l| l.trim_start().starts_with(line)), "{args:?} prints the {line} usage line: {so}");
        assert!(!so.contains("server [--daemon]"), "{args:?} only its own line: {so}");
        assert_eq!(state(), Some(before), "{args:?} touched the running server");
    }

    // Unknown arguments of the lifecycle commands: exit 2, one line naming it, server untouched.
    for (args, bad) in [
        (&["restart", "--bogus"][..], "--bogus"),
        (&["restart", "now"], "now"),
        (&["stop", "--force"], "--force"),
        (&["stop", "--port", "1"], "--port"),
    ] {
        let out = call(args);
        let (so, se) = text(&out);
        assert_eq!(out.status.code(), Some(2), "{args:?} stdout: {so} stderr: {se}");
        assert!(se.contains(bad), "{args:?} names {bad}: {se}");
        assert_eq!(state(), Some(before), "{args:?} touched the running server");
    }
    // `--json` callers get the one JSON error line (`usage`), still exit 2.
    let out = call(&["restart", "--json", "--bogus"]);
    assert_eq!(out.status.code(), Some(2));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["ok"], false, "{j}");
    assert_eq!(j["error"], "usage", "{j}");
    assert!(j["message"].as_str().unwrap_or_default().contains("--bogus"), "{j}");
    assert_eq!(state(), Some(before), "restart --json --bogus touched the running server");

    // `start` is no command: refused as before (exit 1), server untouched.
    let out = call(&["start", "--help"]);
    assert_eq!(out.status.code(), Some(1), "stdout: {}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(state(), Some(before), "start --help touched the running server");

    // The help request is for teamproxy only before `--`: known flags still restart for real.
    let restart = call(&["restart", "--json", "--port", "0"]);
    assert!(restart.status.success(), "stderr: {}", String::from_utf8_lossy(&restart.stderr));
    assert_ne!(state().map(|s| s.0), Some(before.0), "a real restart starts a new process");
}
/// #33 + #36 + #59 (비전송 끝): 신원이 확인되지 않은 포트 점유자(검증된 `.server.json` 없음)에게는
/// `run`(Gateway), `use`, `reload`, `api` 모두 `cfg.proxy.api_key`는 물론 빈 `x-api-key` 헤더도 보내지 않는다.
#[test]
fn unverified_port_holder_receives_no_proxy_key_from_run_use_reload_or_api() {
    let server = MockServer::start(|method, path| match (method, path) {
        ("GET", "/teamclaude/status") | ("GET", "/teamproxy/status") => (
            200,
            json!({
                "pool": "claude",
                "accounts": [{ "n": 1, "name": "alpha", "enabled": true, "usable": true }]
            }),
        ),
        ("POST", "/teamproxy/use/auto") => (200, json!({ "released": true, "current": "alpha" })),
        ("POST", "/teamproxy/accounts/1/use") => (200, json!({ "ok": true })),
        ("POST", "/teamproxy/reload") => (200, json!({ "measured": 1, "targets": 1 })),
        _ => (404, json!({ "error": "not_found" })),
    });

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();

    // 1. Gateway `run` (no program args → prints env vars) must NOT leak `cfg.proxy.api_key`.
    let gw_cfg_path = home.join("teamgateway.json");
    let mut gw_cfg = TeamProxyConfig::create_default(PoolKind::Gateway);
    gw_cfg.proxy.port = server.port;
    gw_cfg.proxy.api_key = Some("gw-secret-proxy-key-999".to_string());
    save_config_atomic(&gw_cfg_path, &gw_cfg).unwrap();

    let gw_out = run_in(
        home,
        &gw_cfg_path,
        &["gateway", "run", "--config", gw_cfg_path.to_str().unwrap()],
    );
    assert!(gw_out.status.success(), "stderr: {}", String::from_utf8_lossy(&gw_out.stderr));
    let gw_stdout = String::from_utf8_lossy(&gw_out.stdout);
    assert!(
        !gw_stdout.contains("gw-secret-proxy-key-999"),
        "gateway run must not leak proxy.api_key to an unverified port holder: {gw_stdout}"
    );
    assert!(
        gw_stdout.contains("OPENAI_API_KEY=teamgateway-local"),
        "unverified gateway run must fall back to teamgateway-local placeholder: {gw_stdout}"
    );

    // 2. Claude `use auto`, `use 1`, `reload`, `api` must never send `x-api-key` (not even empty).
    let cfg_path = home.join("teamclaude.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.proxy.port = server.port;
    cfg.proxy.api_key = Some("claude-secret-proxy-key-888".to_string());
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let cfg_s = cfg_path.to_str().unwrap();

    let use_auto = run_in(home, &cfg_path, &["claude", "use", "auto", "--json", "--config", cfg_s]);
    assert!(use_auto.status.success(), "stderr: {}", String::from_utf8_lossy(&use_auto.stderr));

    let use_one = run_in(home, &cfg_path, &["claude", "use", "1", "--json", "--config", cfg_s]);
    assert!(use_one.status.success(), "stderr: {}", String::from_utf8_lossy(&use_one.stderr));

    let reload = run_in(home, &cfg_path, &["claude", "reload", "--json", "--config", cfg_s]);
    assert!(reload.status.success(), "stderr: {}", String::from_utf8_lossy(&reload.stderr));

    let api = run_in(home, &cfg_path, &["claude", "api", "GET", "/teamproxy/status", "--config", cfg_s]);
    assert!(api.status.success(), "stderr: {}", String::from_utf8_lossy(&api.stderr));

    let seen = server.seen();
    assert!(!seen.is_empty(), "mock server should have seen requests");
    for req in &seen {
        let key_hdr = req.headers.iter().find(|(k, _)| k == "x-api-key");
        assert!(
            key_hdr.is_none(),
            "unverified port holder must never receive any x-api-key header (not even empty) on {} {}: {:?}",
            req.method,
            req.path,
            req.headers
        );
    }
}

/// `reload` ends with what the pass really did, the same way in all four ways to call it (local or
/// remote pool, text or `--json`): a pass that measured nothing or broke off is a failure and says
/// why, a partial one is a success that says how many it missed, and a pool with nothing to
/// measure is a failure too.
#[test]
fn reload_exit_code_and_text_follow_what_was_measured() {
    // (server answer, exit code, texts the answer must show)
    let cases = [
        (
            json!({ "targets": 2, "measured": 0, "total": 2,
                    "unmeasured": [{ "name": "a", "reason": "HTTP 429" }, { "name": "b", "reason": "HTTP 401" }] }),
            1,
            &["못 잰 계정 2개", "a: HTTP 429", "b: HTTP 401"][..],
        ),
        (json!({ "targets": 0, "measured": 0, "unmeasured": [], "error": "task panicked" }), 1, &["task panicked"][..]),
        (json!({ "ok": true }), 1, &["읽을 수 없습니다"][..]),
        (
            json!({ "targets": 3, "measured": 1, "total": 3,
                    "unmeasured": [{ "name": "b", "reason": "HTTP 429" }, { "name": "c", "reason": "timeout" }] }),
            0,
            &["1/3", "못 잰 계정 2개", "b: HTTP 429"][..],
        ),
        (json!({ "targets": 2, "measured": 2, "unmeasured": [], "total": 2 }), 0, &["2/2"][..]),
        (json!({ "targets": 0, "measured": 0, "unmeasured": [], "total": 0 }), 1, &["계정이 없습니다"][..]),
    ];
    for (answer, code, texts) in cases {
        let reply = answer.clone();
        let server = MockServer::start(move |method, path| match (method, path) {
            ("GET", "/teamclaude/status") => (200, json!({ "pool": "claude", "accounts": [] })),
            ("POST", "/teamproxy/reload") => (200, reply.clone()),
            _ => (404, json!({ "error": "not_found" })),
        });
        let (remote_tmp, remote_cfg) = remote_client_env(&server.url());
        let local_tmp = tempfile::tempdir().unwrap();
        let local_cfg = local_server_config(local_tmp.path(), None, server.port);
        for (whose, home, cfg_path) in
            [("local", local_tmp.path(), &local_cfg), ("remote", remote_tmp.path(), &remote_cfg)]
        {
            let cfg_s = cfg_path.to_str().unwrap();
            let out = run_in(home, cfg_path, &["claude", "reload", "--config", cfg_s]);
            let (so, se) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert_eq!(out.status.code(), Some(code), "{whose} {answer}: stdout: {so} stderr: {se}");
            let said = if code == 0 { &so } else { &se };
            for text in texts {
                assert!(said.contains(text), "{whose} {answer} must say {text}: stdout: {so} stderr: {se}");
            }

            let out = run_in(home, cfg_path, &["claude", "reload", "--json", "--config", cfg_s]);
            assert_eq!(out.status.code(), Some(code), "{whose} --json {answer}");
            let v: Value = serde_json::from_slice(&out.stdout).expect("one JSON object");
            for key in ["targets", "measured", "unmeasured"] {
                if answer.get(key).is_some() {
                    assert_eq!(v[key], answer[key], "{whose} {key}: {v}");
                }
            }
            if code == 0 {
                assert_ne!(v["ok"], false, "{v}");
            } else {
                assert_eq!(v["ok"], false, "{v}");
                assert_eq!(v["error"], "reload_failed", "{v}");
                assert!(v["message"].as_str().unwrap().contains(texts[0]), "{v}");
            }
        }
    }
}

/// #33 + #59 (전송 끝): 검증된 `.server.json`을 가진 실제 로컬 데몬 서버에는
/// `use`, `reload`, `api`, `gateway run` 모두 `cfg.proxy.api_key`를 정상 전달한다.
#[test]
fn verified_local_server_receives_proxy_key_from_run_use_reload_and_api() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();

    // 1. Verified Claude daemon requiring proxy.api_key on control endpoints.
    let cfg_path = home.join("teamclaude.json");
    let mut cfg = lifecycle_config(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    cfg.proxy.api_key = Some("verified-local-secret-777".to_string());
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let _guard = ServerGuard::new(home, &cfg_path);
    let cfg_s = cfg_path.to_str().unwrap();

    let up = run_lifecycle(home, &cfg_path, &["claude", "server", "--daemon", "--port", "0", "--config", cfg_s]);
    assert!(up.status.success(), "stderr: {}", String::from_utf8_lossy(&up.stderr));
    assert!(teamproxy_core::config::read_server_state(&cfg_path).is_some());

    let use_auto = run_in(home, &cfg_path, &["claude", "use", "auto", "--json", "--config", cfg_s]);
    assert!(
        use_auto.status.success(),
        "verified server must accept use auto with proxy key: stdout={} stderr={}",
        String::from_utf8_lossy(&use_auto.stdout),
        String::from_utf8_lossy(&use_auto.stderr)
    );

    let reload = run_in(home, &cfg_path, &["claude", "reload", "--json", "--config", cfg_s]);
    let reload_v: Value = serde_json::from_slice(&reload.stdout).expect("reload json");
    assert_eq!(
        reload_v["message"].as_str(),
        Some("No request has flowed through the proxy yet."),
        "verified server must pass auth on reload (not 401): {reload_v}"
    );

    let api = run_in(home, &cfg_path, &["claude", "api", "GET", "/teamproxy/status", "--config", cfg_s]);
    assert!(
        api.status.success(),
        "verified server must accept api GET /teamproxy/status with proxy key: stdout={} stderr={}",
        String::from_utf8_lossy(&api.stdout),
        String::from_utf8_lossy(&api.stderr)
    );

    // 2. Verified Gateway daemon: `gateway run` receives the configured proxy.api_key.
    let gw_cfg_path = home.join("teamgateway.json");
    let mut gw_cfg = lifecycle_config(PoolKind::Gateway);
    gw_cfg.proxy.port = closed_port();
    gw_cfg.proxy.api_key = Some("verified-gw-key-555".to_string());
    save_config_atomic(&gw_cfg_path, &gw_cfg).unwrap();
    let gw_guard = ServerGuard::for_pool(home, &gw_cfg_path, "gateway");
    let gw_s = gw_cfg_path.to_str().unwrap();

    let gw_up = run_lifecycle(home, &gw_cfg_path, &["gateway", "server", "--daemon", "--port", "0", "--config", gw_s]);
    assert!(gw_up.status.success(), "stderr: {}", String::from_utf8_lossy(&gw_up.stderr));
    let gw_pid = teamproxy_core::config::read_server_state(&gw_cfg_path)
        .expect("gateway server state written")
        .pid;

    let gw_run = run_in(home, &gw_cfg_path, &["gateway", "run", "--config", gw_s]);
    assert!(gw_run.status.success(), "stderr: {}", String::from_utf8_lossy(&gw_run.stderr));
    let gw_stdout = String::from_utf8_lossy(&gw_run.stdout);
    assert!(
        gw_stdout.contains("OPENAI_API_KEY=verified-gw-key-555"),
        "verified gateway daemon must receive proxy.api_key: {gw_stdout}"
    );

    drop(gw_guard);
    assert!(
        !teamproxy_platform::is_process_alive(gw_pid),
        "gateway test daemon (pid {gw_pid}) must be stopped by ServerGuard::for_pool"
    );
}

/// #37: `.server.json`이 없는 옛 레거시 서버(`verified_pid == None`)가 401을 반환하면
/// `use`, `reload`, `api` 모두 상태 파일 미확인으로 키를 보내지 않았음과 `restart` 재기동 안내를 출력한다.
#[test]
fn unverified_legacy_server_401_explains_missing_state_and_restart_hint() {
    let server = MockServer::start(|method, path| match (method, path) {
        // `/teamclaude/status` answers 200 so `probe_running_server` discovers the legacy port holder.
        ("GET", "/teamclaude/status") => (200, json!({ "pool": "claude", "accounts": [] })),
        _ => (401, json!({ "error": { "message": "Unauthorized" } })),
    });

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let cfg_path = home.join("teamclaude.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.proxy.port = server.port;
    cfg.proxy.api_key = Some("legacy-secret-key".to_string());
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let cfg_s = cfg_path.to_str().unwrap();

    // 1. `use auto`
    let use_out = run_in(home, &cfg_path, &["claude", "use", "auto", "--config", cfg_s]);
    assert!(!use_out.status.success());
    let use_err = String::from_utf8_lossy(&use_out.stderr);
    assert!(
        use_err.contains(".server.json") && use_err.contains("restart"),
        "use 401 must explain missing .server.json and suggest restart: {use_err}"
    );

    // 2. `reload`
    let reload_out = run_in(home, &cfg_path, &["claude", "reload", "--config", cfg_s]);
    assert!(!reload_out.status.success());
    let reload_err = String::from_utf8_lossy(&reload_out.stderr);
    assert!(
        reload_err.contains(".server.json") && reload_err.contains("restart"),
        "reload 401 must explain missing .server.json and suggest restart: {reload_err}"
    );

    // 3. `api`
    let api_out = run_in(home, &cfg_path, &["claude", "api", "GET", "/teamproxy/status", "--config", cfg_s]);
    assert!(!api_out.status.success());
    let api_err = String::from_utf8_lossy(&api_out.stderr);
    assert!(
        api_err.contains(".server.json") && api_err.contains("restart"),
        "api 401 must explain missing .server.json and suggest restart on stderr: {api_err}"
    );
}

/// #38: `shared.enabled == false`일 때 Basic Auth 자격이 남아 있어도 `byok` 5개 경로
/// (`status`, `shared status`, `shared rotate`, `rotate --shared`, `auth set`) 모두
/// `basicAuthEnabled: false`를 보고한다(`core/byok.rs`의 `s.enabled && s.has_basic_auth()`와 일치).
#[test]
fn byok_commands_report_basic_auth_disabled_when_shared_byok_is_disabled() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let cfg_path = home.join("teamclaude.json");
    let cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let cfg_s = cfg_path.to_str().unwrap();

    // Create shared BYOK with basic auth set, then disable shared BYOK.
    let shared_path = home.join("teamproxy-byok.json");
    let _ = teamproxy_core::byok::ensure_shared_byok_config(&shared_path).unwrap();
    let mut shared =
        teamproxy_core::byok::set_shared_byok_basic_auth(&shared_path, "alice", "secret-pass")
            .unwrap();
    shared.enabled = false;
    teamproxy_core::byok::save_shared_byok_config_atomic(&shared_path, &shared).unwrap();

    let cases: &[(&str, &[&str])] = &[
        ("status", &["claude", "byok", "status", "--json", "--config", cfg_s]),
        ("shared status", &["claude", "byok", "shared", "status", "--json", "--config", cfg_s]),
        ("shared rotate", &["claude", "byok", "shared", "rotate", "--json", "--config", cfg_s]),
        ("rotate --shared", &["claude", "byok", "rotate", "--shared", "--json", "--config", cfg_s]),
        (
            "auth set",
            &[
                "claude", "byok", "auth", "set", "--user", "bob", "--password", "secret-2",
                "--json", "--config", cfg_s,
            ],
        ),
    ];

    for (label, args) in cases {
        let out = Command::new(bin_path())
            .args(*args)
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("TEAMPROXY_BYOK_CONFIG", &shared_path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{label} failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            v["basicAuthEnabled"],
            json!(false),
            "{label} must report basicAuthEnabled=false when shared.enabled=false: {v}"
        );
    }
}

/// #41 + #44: `install`은 불완전한 기존 공용 BYOK 파일을 수리할 때 `created: false, repaired: true`로
/// 구분 보고하고, 부분 제거 누적으로 다른 풀 링크가 0개가 되면 `teamproxy` 자체 링크를 제거한다.
/// 공용 BYOK 파일(`teamproxy-byok.json`)은 2.0.40과 같게 `uninstall --purge`에서도 삭제하지 않는다.
#[test]
fn install_reports_repaired_shared_byok_and_cumulative_uninstall_keeps_shared_and_cleans_self_link() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let bin_dir = home.join("bin");
    let cfg_dir = home.join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();

    // Pre-populate an incomplete teamproxy-byok.json (empty apiKey → ensure_shared_byok_config repairs it)
    // where the pool servers of `cfg_dir` open it: their configs name no `sharedByokConfig` and
    // `TEAMPROXY_BYOK_CONFIG` is unset, so it is the default config dir (#1: never `cfg_dir`'s copy).
    let shared_path = home.join(".config").join("teamproxy-byok.json");
    std::fs::create_dir_all(home.join(".config")).unwrap();
    std::fs::write(
        &shared_path,
        r#"{"enabled":true,"apiKey":"","prefix":"/byok","minUsableAccounts":1,"maxConcurrent":2}"#,
    )
    .unwrap();

    // Also create two pool config files so we can verify --purge preserves shared BYOK until the last pool is purged.
    for (file, pool) in [("teamclaude.json", PoolKind::Anthropic), ("teamcodex.json", PoolKind::Codex)] {
        save_config_atomic(&cfg_dir.join(file), &config_on_closed_port(pool)).unwrap();
    }

    let run = |args: &[&str]| {
        Command::new(bin_path())
            .args(args)
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env_remove("TEAMPROXY_BYOK_CONFIG")
            .output()
            .unwrap()
    };

    let inst = run(&[
        "install",
        "--no-clis",
        "--pools",
        "claude,codex",
        "--bin-dir",
        bin_dir.to_str().unwrap(),
        "--config-dir",
        cfg_dir.to_str().unwrap(),
        "--json",
    ]);
    assert!(inst.status.success(), "stderr: {}", String::from_utf8_lossy(&inst.stderr));
    let inst_v: Value = serde_json::from_slice(&inst.stdout).unwrap();
    assert_eq!(inst_v["sharedByok"]["created"], json!(false), "{inst_v}");
    assert_eq!(inst_v["sharedByok"]["repaired"], json!(true), "{inst_v}");
    assert_eq!(inst_v["sharedByok"]["hasKey"], json!(true), "{inst_v}");

    // 1st partial uninstall --purge (claude only): codex remains → keep selfLink and shared BYOK.
    let un1 = run(&[
        "uninstall",
        "--pools",
        "claude",
        "--bin-dir",
        bin_dir.to_str().unwrap(),
        "--config-dir",
        cfg_dir.to_str().unwrap(),
        "--purge",
        "--json",
    ]);
    assert!(un1.status.success(), "stderr: {}", String::from_utf8_lossy(&un1.stderr));
    let un1_v: Value = serde_json::from_slice(&un1.stdout).unwrap();
    assert_eq!(un1_v["selfLink"], json!("kept_other_pools"), "{un1_v}");
    assert!(shared_path.exists(), "shared BYOK must stay while another pool config remains");

    // 2nd partial uninstall --purge (codex, the last remaining pool): no pool links left
    // -> selfLink is removed, while shared BYOK stays intact (matching 2.0.40).
    let un2 = run(&[
        "uninstall",
        "--pools",
        "codex",
        "--bin-dir",
        bin_dir.to_str().unwrap(),
        "--config-dir",
        cfg_dir.to_str().unwrap(),
        "--purge",
        "--json",
    ]);
    assert!(un2.status.success(), "stderr: {}", String::from_utf8_lossy(&un2.stderr));
    let un2_v: Value = serde_json::from_slice(&un2.stdout).unwrap();
    assert_eq!(un2_v["selfLink"], json!("removed"), "{un2_v}");
    assert!(
        shared_path.exists(),
        "uninstall --purge must preserve shared BYOK even after purging the last pool (matching 2.0.40)"
    );
}

/// #42: 앞선 `remote use` / `remote use --off`가 설정만 저장하고 `RestartFailed`로 끝난 뒤
/// 같은 인자로 재실행할 때(`client_mode_changed == false`), 실행 중인 서버의 실제 모드가
/// 저장된 설정과 어긋나면 `config_only`로 끝내지 않고 재시작을 재시도한다.
#[test]
fn remote_use_retry_restarts_when_running_server_mode_drifts_from_saved_config() {
    let mock = MockServer::start(|_, _| (200, json!({ "pool": "claude", "accounts": [] })));
    let tmp = tempfile::tempdir().unwrap();
    let port = daemon_port();
    let cfg_path = local_server_config(tmp.path(), None, port);
    let cfg_s = cfg_path.to_str().unwrap();
    let _guard = ServerGuard::new(tmp.path(), &cfg_path);

    // 1. Start a verified local pool server.
    let up = run_lifecycle(tmp.path(), &cfg_path, &["server", "--daemon", "--config", cfg_s]);
    assert!(up.status.success(), "stderr: {}", String::from_utf8_lossy(&up.stderr));
    let local_pid = teamproxy_core::config::read_server_state(&cfg_path)
        .expect("local server wrote .server.json")
        .pid;

    // 2. Simulate an earlier `remote use` that saved `cfg.client` and then hit `RestartFailed`:
    //    the config now has `client = Some(mock)` while the running daemon is still local mode.
    let mut drifted = teamproxy_core::config::load_config(&cfg_path).unwrap().unwrap();
    drifted.client = Some(RemoteClientConfig {
        url: mock.url(),
        token: "remote-token-abc".to_string(),
        extra: Default::default(),
    });
    save_config_atomic(&cfg_path, &drifted).unwrap();

    // 3. Re-running `remote use` with the exact same URL/token has `client_mode_changed == false`,
    //    yet must detect the running local server disagrees with the saved remote client config
    //    and restart it into relay mode.
    let token_file = tmp.path().join("token.txt");
    std::fs::write(&token_file, "remote-token-abc").unwrap();
    let retry_use = run_lifecycle(
        tmp.path(),
        &cfg_path,
        &[
            "remote",
            "use",
            &mock.url(),
            "--token-file",
            token_file.to_str().unwrap(),
            "--json",
            "--config",
            cfg_s,
        ],
    );
    assert!(
        retry_use.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&retry_use.stderr)
    );
    let j: Value = serde_json::from_slice(&retry_use.stdout).unwrap();
    assert_eq!(j["applied"], json!("restarted"), "must retry restart when server mode drifted: {j}");
    let relay_state = teamproxy_core::config::read_server_state(&cfg_path).expect("relay state");
    assert_ne!(relay_state.pid, local_pid);
    assert!(
        relay_state.lifecycle_id.as_deref().unwrap_or("").starts_with("relay-"),
        "restarted server must be in relay mode: {relay_state:?}"
    );

    // 4. Now simulate `remote use --off` saving `client = None` before a failed restart while
    //    the relay is still running; re-running `remote use --off` must restart back to local mode.
    let mut drifted_off = teamproxy_core::config::load_config(&cfg_path).unwrap().unwrap();
    drifted_off.client = None;
    save_config_atomic(&cfg_path, &drifted_off).unwrap();

    let retry_off = run_lifecycle(
        tmp.path(),
        &cfg_path,
        &["remote", "use", "--off", "--json", "--config", cfg_s],
    );
    assert!(
        retry_off.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&retry_off.stderr)
    );
    let j_off: Value = serde_json::from_slice(&retry_off.stdout).unwrap();
    assert_eq!(j_off["applied"], json!("restarted"), "must retry restart on drifted use --off: {j_off}");
    let local_state2 = teamproxy_core::config::read_server_state(&cfg_path).expect("local state");
    assert_ne!(local_state2.pid, relay_state.pid);
    assert!(
        !local_state2.lifecycle_id.as_deref().unwrap_or("").starts_with("relay-"),
        "restarted server must be back in local mode: {local_state2:?}"
    );
}

/// #47: `cli --json` 사용법 오류는 `"event": "error"`를 포함하고,
/// `gateway` `done` 이벤트는 단일/전체 `done` 스키마와 대칭 필드를 갖춘다.
#[test]
fn cli_json_usage_error_emits_error_event_and_gateway_done_has_symmetric_fields() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();

    // 1. Usage error under `--json` emits `"event": "error"`.
    let bad = run_isolated(&mut isolated_cli_command(home, &["cli", "install", "--json"]));
    assert_eq!(bad.status.code(), Some(1));
    let bad_v: Value = serde_json::from_slice(&bad.stdout).expect("usage error json");
    assert_eq!(bad_v["event"], json!("error"), "{bad_v}");
    assert_eq!(bad_v["ok"], json!(false), "{bad_v}");
    assert_eq!(bad_v["done"], json!(true), "{bad_v}");
    assert_eq!(bad_v["error"], json!("usage"), "{bad_v}");

    // 2. Gateway `done` event has symmetric fields matching single/all install reports.
    let gw = run_isolated(&mut isolated_cli_command(home, &["cli", "install", "gateway", "--json"]));
    assert_eq!(gw.status.code(), Some(0));
    let gw_v: Value = serde_json::from_slice(&gw.stdout).expect("gateway done json");
    assert_eq!(gw_v["event"], json!("done"), "{gw_v}");
    assert_eq!(gw_v["done"], json!(true), "{gw_v}");
    assert_eq!(gw_v["ok"], json!(true), "{gw_v}");
    assert_eq!(gw_v["alreadyInstalled"], json!(false), "{gw_v}");
    assert!(gw_v.get("id").is_some(), "gateway done must include id: {gw_v}");
    assert!(gw_v.get("path").is_some(), "gateway done must include path: {gw_v}");
    assert!(gw_v.get("version").is_some(), "gateway done must include version: {gw_v}");
    assert!(gw_v.get("error").is_some(), "gateway done must include error: {gw_v}");
    assert!(gw_v.get("pathHint").is_some(), "gateway done must include pathHint: {gw_v}");
    assert_eq!(gw_v["results"], json!([]), "gateway done must include results array: {gw_v}");
}

/// #51: 같은 포트에 확인된 서버가 이미 떠 있을 때 `--host` 덮어쓰기를 주면
/// 조용히 `already_running: true`로 무시하지 않고 명확한 오류/재기동 안내를 반환한다.
#[test]
fn start_daemon_refuses_host_override_when_verified_server_already_running() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let cfg_path = home.join("teamclaude.json");
    let mut cfg = lifecycle_config(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let _guard = ServerGuard::new(home, &cfg_path);
    let cfg_s = cfg_path.to_str().unwrap();

    let up = run_lifecycle(home, &cfg_path, &["claude", "server", "--daemon", "--port", "0", "--config", cfg_s]);
    assert!(up.status.success(), "stderr: {}", String::from_utf8_lossy(&up.stderr));
    let state = teamproxy_core::config::read_server_state(&cfg_path).expect("state written");

    let with_host = run_lifecycle(
        home,
        &cfg_path,
        &[
            "claude",
            "server",
            "--daemon",
            "--port",
            &state.port.to_string(),
            "--host",
            "0.0.0.0",
            "--json",
            "--config",
            cfg_s,
        ],
    );
    assert!(
        !with_host.status.success(),
        "must refuse --host override on already-running server: stdout={} stderr={}",
        String::from_utf8_lossy(&with_host.stdout),
        String::from_utf8_lossy(&with_host.stderr)
    );
    let body = format!(
        "{}\n{}",
        String::from_utf8_lossy(&with_host.stdout),
        String::from_utf8_lossy(&with_host.stderr)
    );
    assert!(
        body.contains("--host") && body.contains("restart"),
        "error must explain --host override cannot apply to running server and suggest restart: {body}"
    );
}

/// #160: CLI/헤드리스 서버 기동 시 설치 폴더의 오래된 자체 업데이트 잔재(`.new-*`/`.old-*`)를 정리한다.
#[test]
fn server_startup_cleans_up_old_self_update_leftovers() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let bin_dir = home.join("install-bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let real_bin = std::path::Path::new(bin_path());
    let bin_name = real_bin.file_name().unwrap();
    let installed_bin = bin_dir.join(bin_name);
    if std::fs::hard_link(real_bin, &installed_bin).is_err() {
        std::fs::copy(real_bin, &installed_bin).unwrap();
    }

    let old_temp = bin_dir.join(".teamproxy.new-1000000000-deadbeef");
    let old_win = bin_dir.join("teamproxy.exe.old-1000000000-abcd1234");
    let keep_file = bin_dir.join("notes.txt");
    std::fs::write(&old_temp, b"stale temp").unwrap();
    std::fs::write(&old_win, b"stale old").unwrap();
    std::fs::write(&keep_file, b"keep").unwrap();

    let cfg_path = home.join("teamclaude.json");
    let mut cfg = lifecycle_config(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let _guard = ServerGuard::new(home, &cfg_path);
    let cfg_s = cfg_path.to_str().unwrap();

    let mut server = Command::new(&installed_bin)
        .args(["claude", "server", "--port", "0", "--config", cfg_s])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("TEAMCLAUDE_CONFIG", &cfg_path)
        .env("TEAMPROXY_BYOK_CONFIG", home.join("teamproxy-byok.json"))
        .env_remove("TEAMCLAUDE_PROVIDER")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    wait_until_blocking("server writes .server.json or exits", || {
        teamproxy_core::config::read_server_state(&cfg_path).is_some()
            || matches!(server.try_wait(), Ok(Some(_)) | Err(_))
    });
    assert!(
        teamproxy_core::config::read_server_state(&cfg_path).is_some(),
        "server should start cleanly"
    );

    let stop = run_lifecycle(home, &cfg_path, &["stop", "--json", "--config", cfg_s]);
    assert!(stop.status.success(), "stop failed: {}", String::from_utf8_lossy(&stop.stderr));
    let _ = wait_child(server);

    assert!(!old_temp.exists(), "old .new-* leftover must be cleaned up on server startup");
    assert!(!old_win.exists(), "old .old-* leftover must be cleaned up on server startup");
    assert!(keep_file.exists(), "unrelated files must never be removed");
    assert!(installed_bin.exists(), "running binary must stay intact");
}

/// META #27 (CLI): `byok auth set --password`가 `teamproxy-byok.json`을 `0600` 권한으로 저장하고
/// 비밀번호 평문을 노출하지 않으며, 깨진 `teamproxy-byok.json`에서는 `byok status`와
/// `byok shared status` 모두 비-0 종료·오류 보고하며 원본 파일을 덮어쓰지 않는다.
#[test]
fn shared_byok_auth_set_password_enforces_0600_and_corrupt_json_fails_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let cfg_path = home.join("teamclaude.json");
    let shared_path = home.join("teamproxy-byok.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let cfg_s = cfg_path.to_str().unwrap();

    let run_byok = |args: &[&str]| {
        Command::new(bin_path())
            .args(args)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("TEAMPROXY_BYOK_CONFIG", &shared_path)
            .env_remove("TEAMCLAUDE_PROVIDER")
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    };

    // 1. `byok auth set --user alice --password secretpw --json` succeeds, stores 0600,
    //    and never leaks plaintext password in stdout or on disk.
    let set_out = run_byok(&[
        "claude",
        "byok",
        "auth",
        "set",
        "--user",
        "alice",
        "--password",
        "secretpw",
        "--config",
        cfg_s,
        "--json",
    ]);
    assert!(
        set_out.status.success(),
        "byok auth set failed: stdout={} stderr={}",
        String::from_utf8_lossy(&set_out.stdout),
        String::from_utf8_lossy(&set_out.stderr)
    );
    let set_stdout = String::from_utf8_lossy(&set_out.stdout);
    assert!(!set_stdout.contains("secretpw"), "stdout must never echo password: {set_stdout}");
    let set_json: Value = serde_json::from_str(set_stdout.trim()).unwrap();
    assert_eq!(set_json["ok"], true, "{set_json}");
    assert_eq!(set_json["basicAuthEnabled"], true, "{set_json}");
    assert_eq!(set_json["username"], "alice", "{set_json}");

    if let Some(mode) = teamproxy_platform::file_mode_bits(&shared_path) {
        assert_eq!(mode, 0o600, "teamproxy-byok.json must be 0600, got {mode:#o}");
    }
    let disk_raw = std::fs::read_to_string(&shared_path).unwrap();
    assert!(!disk_raw.contains("secretpw"), "plaintext password must never be saved to disk");

    // 2. Corrupt `teamproxy-byok.json`: both `byok status` and `byok shared status` fail closed
    //    (non-zero exit, error reported) and never overwrite the corrupt file.
    let corrupt_bytes = "{ broken shared byok json";
    std::fs::write(&shared_path, corrupt_bytes).unwrap();

    for (label, args) in [
        ("byok status", &["claude", "byok", "status", "--config", cfg_s, "--json"][..]),
        ("byok shared status", &["claude", "byok", "shared", "status", "--config", cfg_s, "--json"][..]),
    ] {
        let out = run_byok(args);
        assert!(
            !out.status.success(),
            "{label} must exit non-zero on corrupt teamproxy-byok.json: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let parsed: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
            panic!("{label} --json error should emit JSON on stdout ({e}): stdout={stdout:?} stderr={stderr:?}")
        });
        assert_eq!(parsed["ok"], false, "{label}: {parsed}");
        assert!(
            parsed["message"].as_str().is_some_and(|m| !m.is_empty()),
            "{label} must report an error message: {parsed}"
        );
        assert_eq!(
            std::fs::read_to_string(&shared_path).unwrap(),
            corrupt_bytes,
            "{label} must not overwrite corrupt teamproxy-byok.json"
        );
    }
}

/// #23: CLI(`install`, `cli install`)는 GUI와 공유하는 단일 프로세스 간 설치 잠금을 사용하며,
/// 다른 프로세스가 잠금을 쥔 동안 기다리지 않고 즉시 비-0 종료와 안내 오류를 반환한다.
#[test]
fn install_and_cli_install_fail_immediately_when_shared_install_lock_is_held() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let bin_dir = home.join("bin");
    let cfg_dir = home.join("xdg-config");
    let claude = fake_cli(&home.join("fake-bin"), "claude", "2.1.0 (Claude Code)");

    // Hold the shared inter-process install lock in this process (simulating GUI or another CLI).
    let held = teamproxy_core::cli_tools::try_acquire_install_lock_in(&cfg_dir)
        .expect("test process acquires shared install lock");

    // 1. `teamproxy install --json` fails immediately without creating links.
    let out = run_isolated(&mut isolated_cli_command(
        home,
        &[
            "install",
            "--no-clis",
            "--bin-dir",
            bin_dir.to_str().unwrap(),
            "--config-dir",
            cfg_dir.to_str().unwrap(),
            "--json",
        ],
    ));
    assert_ne!(out.status.code(), Some(0), "stdout={} stderr={}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let j: Value = serde_json::from_slice(&out.stdout).expect("install --json error output");
    assert_eq!((j["done"].as_bool(), j["ok"].as_bool()), (Some(true), Some(false)), "{j}");
    assert!(
        j["message"].as_str().is_some_and(|m| m.contains("다른 설치가 진행 중")),
        "expected lock contention message: {j}"
    );
    assert!(!bin_dir.exists(), "locked install must not create bin_dir");

    // 2. `teamproxy install` (text) fails immediately with stderr notice.
    let out = run_isolated(&mut isolated_cli_command(
        home,
        &[
            "install",
            "--no-clis",
            "--bin-dir",
            bin_dir.to_str().unwrap(),
            "--config-dir",
            cfg_dir.to_str().unwrap(),
        ],
    ));
    assert_ne!(out.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("다른 설치가 진행 중"), "stderr={stderr}");

    // 3. `teamproxy cli install claude --json` fails immediately with `done`/`ok:false`/`error`.
    let mut cmd = isolated_cli_command(home, &["cli", "install", "claude", "--json"]);
    if let Some(ref c) = claude {
        cmd.env("TEAMCLAUDE_CLAUDE_BIN", c);
    }
    let out = run_isolated(&mut cmd);
    assert_ne!(out.status.code(), Some(0), "stdout={} stderr={}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let j: Value = serde_json::from_slice(&out.stdout).expect("cli install --json lock error");
    assert_eq!(
        (j["event"].as_str(), j["done"].as_bool(), j["ok"].as_bool()),
        (Some("done"), Some(true), Some(false)),
        "{j}"
    );
    assert!(
        j["error"].as_str().is_some_and(|m| m.contains("다른 설치가 진행 중")),
        "cli install --json must report lock contention in error: {j}"
    );

    // 4. `teamproxy cli install all --json` also reports lock contention on top-level `error`.
    let out = run_isolated(&mut isolated_cli_command(home, &["cli", "install", "all", "--json"]));
    assert_ne!(out.status.code(), Some(0));
    let j: Value = serde_json::from_slice(&out.stdout).expect("cli install all --json lock error");
    assert_eq!(
        (j["event"].as_str(), j["done"].as_bool(), j["ok"].as_bool()),
        (Some("done"), Some(true), Some(false)),
        "{j}"
    );
    assert!(
        j["error"].as_str().is_some_and(|m| m.contains("다른 설치가 진행 중")),
        "cli install all --json must report lock contention in error: {j}"
    );

    // 5. `teamproxy cli install claude` (text) fails immediately with stderr notice.
    let mut cmd = isolated_cli_command(home, &["cli", "install", "claude"]);
    if let Some(ref c) = claude {
        cmd.env("TEAMCLAUDE_CLAUDE_BIN", c);
    }
    let out = run_isolated(&mut cmd);
    assert_ne!(out.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("다른 설치가 진행 중"), "stderr={stderr}");

    // 6. Once the lock is dropped, `teamproxy install --no-clis` succeeds immediately.
    drop(held);
    let out = run_isolated(&mut isolated_cli_command(
        home,
        &[
            "install",
            "--no-clis",
            "--bin-dir",
            bin_dir.to_str().unwrap(),
            "--config-dir",
            cfg_dir.to_str().unwrap(),
            "--json",
        ],
    ));
    assert_eq!(out.status.code(), Some(0), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["ok"], true, "{j}");
}

/// 감사 #11 (#44): `TEAMPROXY_BYOK_CONFIG`가 `--config-dir` 바깥의 외부 폴더에 있는
/// `teamproxy-byok.json`을 가리킨 채 빈 `--config-dir`에 `uninstall --purge`를 실행해도
/// 외부 공용 BYOK 파일은 절대 삭제되지 않는다.
#[test]
fn uninstall_purge_preserves_external_shared_byok_from_env() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let bin_dir = home.join("bin");
    let cfg_dir = home.join("empty-cfg");
    let ext_dir = home.join("external-byok");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(&ext_dir).unwrap();

    let ext_byok = ext_dir.join("teamproxy-byok.json");
    let content = r#"{"enabled":true,"apiKey":"byok-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","prefix":"/byok","minUsableAccounts":1,"maxConcurrent":2}"#;
    std::fs::write(&ext_byok, content).unwrap();

    let out = Command::new(bin_path())
        .args([
            "uninstall",
            "--pools",
            "claude",
            "--bin-dir",
            bin_dir.to_str().unwrap(),
            "--config-dir",
            cfg_dir.to_str().unwrap(),
            "--purge",
            "--json",
        ])
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("TEAMPROXY_BYOK_CONFIG", &ext_byok)
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v.get("sharedByokRemoved").is_none(), "{v}");
    assert!(
        ext_byok.exists(),
        "uninstall --purge must never delete an external TEAMPROXY_BYOK_CONFIG file outside --config-dir"
    );
    assert_eq!(std::fs::read_to_string(&ext_byok).unwrap(), content);
}

/// 감사 3차 (1): 2.0.40과 동일하게 기본 설정 폴더에서 `uninstall --purge`를 실행해도
/// 전역 공용 BYOK 파일(`~/.config/teamproxy-byok.json`)은 절대 삭제되지 않는다.
#[test]
fn uninstall_purge_in_default_config_dir_preserves_global_shared_byok() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let bin_dir = home.join("bin");
    let default_cfg_dir = home.join(".config");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&default_cfg_dir).unwrap();

    let global_byok = default_cfg_dir.join("teamproxy-byok.json");
    let content = r#"{"enabled":true,"apiKey":"byok-fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210","prefix":"/byok","minUsableAccounts":1,"maxConcurrent":2}"#;
    std::fs::write(&global_byok, content).unwrap();
    let claude_cfg = default_cfg_dir.join("teamclaude.json");
    save_config_atomic(&claude_cfg, &config_on_closed_port(PoolKind::Anthropic)).unwrap();

    let out = Command::new(bin_path())
        .args([
            "uninstall",
            "--pools",
            "claude",
            "--bin-dir",
            bin_dir.to_str().unwrap(),
            "--config-dir",
            default_cfg_dir.to_str().unwrap(),
            "--purge",
            "--json",
        ])
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", &default_cfg_dir)
        .env_remove("TEAMPROXY_BYOK_CONFIG")
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], json!(true), "{v}");
    assert_eq!(v["purged"], json!(true), "{v}");
    assert!(!claude_cfg.exists(), "pool config must be purged");
    assert!(
        global_byok.exists(),
        "uninstall --purge in default config dir must never delete the global shared BYOK file"
    );
    assert_eq!(std::fs::read_to_string(&global_byok).unwrap(), content);
}

// ── Shared BYOK file (#1): CLI `byok`, install and doctor follow the pool server's rule ──────
//
// The server opens `TeamProxyConfig::effective_shared_byok_path` (`proxy.rs`):
// `sharedByokConfig` → `TEAMPROXY_BYOK_CONFIG` → `<default config dir>/teamproxy-byok.json`.
// Every scenario compares the bytes of each candidate file (`~/.config`, the `--config-dir`
// copy, `sharedByokConfig`) before and after, so no key a running server holds ever changes.

/// An isolated child whose default config dir is `home/.config` and that has no
/// `TEAMPROXY_BYOK_CONFIG`, so the pool config alone decides the shared BYOK file.
fn byok_location_cmd(home: &std::path::Path, args: &[&str]) -> Command {
    let mut cmd = isolated_cli_command(home, args);
    cmd.env("XDG_CONFIG_HOME", home.join(".config"))
        .env_remove("TEAMPROXY_BYOK_CONFIG");
    cmd
}

/// A complete shared BYOK file at `path` (as a server or an older install leaves it); its key.
fn ready_shared_byok(path: &std::path::Path) -> String {
    teamproxy_core::byok::ensure_shared_byok_config(path).unwrap().api_key
}

/// The bytes of each candidate file, `None` when absent.
fn byok_bytes(paths: &[&std::path::Path]) -> Vec<Option<Vec<u8>>> {
    paths.iter().map(|p| std::fs::read(p).ok()).collect()
}

fn disk_api_key(path: &std::path::Path) -> String {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    v["apiKey"].as_str().unwrap().to_string()
}

#[test]
fn byok_shared_status_reads_shared_byok_config_path_like_server() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let default_file = home.join(".config").join("teamproxy-byok.json");
    let p_file = home.join("p").join("teamproxy-byok.json");
    let default_key = ready_shared_byok(&default_file);
    let p_key = ready_shared_byok(&p_file);
    assert_ne!(default_key, p_key);
    let cfg_path = home.join("cfg").join("teamclaude.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    cfg.shared_byok_config = Some(p_file.to_string_lossy().into_owned());
    save_config_atomic(&cfg_path, &cfg).unwrap();
    // The file the pool server opens for this config.
    assert_eq!(cfg.effective_shared_byok_path(), p_file);
    let p_text = p_file.to_string_lossy().into_owned();

    let run = |args: &[&str]| {
        let out = run_isolated(byok_location_cmd(home, args).env("TEAMCLAUDE_CONFIG", &cfg_path));
        assert!(out.status.success(), "{args:?} stderr: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };

    // 2.0.40 server + this CLI: what `byok` shows is the key the server checks.
    let before = byok_bytes(&[&default_file, &p_file]);
    for args in [
        &["claude", "byok", "shared", "status", "--json"][..],
        &["claude", "byok", "status", "--json"][..],
    ] {
        let j = run(args);
        assert_eq!(j["sharedConfigPath"], p_text.as_str(), "{args:?}: {j}");
        assert_eq!(j["sharedApiKey"], p_key.as_str(), "{args:?}: {j}");
    }
    assert_eq!(byok_bytes(&[&default_file, &p_file]), before, "reading must change no key");

    // Writes land in the server's file only; `~/.config` stays byte-identical.
    let default_before = std::fs::read(&default_file).unwrap();
    let mut last_key = p_key.clone();
    for args in [
        &["claude", "byok", "rotate", "--shared", "--json"][..],
        &["claude", "byok", "shared", "rotate", "--json"][..],
    ] {
        let j = run(args);
        assert_eq!(j["sharedConfigPath"], p_text.as_str(), "{args:?}: {j}");
        let key = j["apiKey"].as_str().unwrap().to_string();
        assert_ne!(key, last_key, "{args:?}");
        assert_eq!(disk_api_key(&p_file), key, "{args:?}");
        last_key = key;
    }
    let set = run(&["claude", "byok", "auth", "set", "--user", "alice", "--password", "pw-1234", "--json"]);
    assert_eq!(set["sharedConfigPath"], p_text.as_str(), "{set}");
    let on_disk: Value = serde_json::from_str(&std::fs::read_to_string(&p_file).unwrap()).unwrap();
    assert_eq!(on_disk["username"], "alice");
    let clear = run(&["claude", "byok", "auth", "clear", "--json"]);
    assert_eq!(clear["sharedConfigPath"], p_text.as_str(), "{clear}");
    assert_eq!(std::fs::read(&default_file).unwrap(), default_before, "~/.config copy must stay untouched");
    assert_eq!(disk_api_key(&default_file), default_key);
}

#[test]
fn install_config_dir_does_not_create_or_touch_dir_local_shared_byok() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let bin_dir = home.join("bin");
    let default_file = home.join(".config").join("teamproxy-byok.json");
    let install = |dir: &std::path::Path| {
        let out = run_isolated(&mut byok_location_cmd(
            home,
            &[
                "install",
                "--no-clis",
                "--pools",
                "claude",
                "--bin-dir",
                bin_dir.to_str().unwrap(),
                "--config-dir",
                dir.to_str().unwrap(),
                "--json",
            ],
        ));
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };

    // A machine an older `install --config-dir X` set up: X holds a copy no server ever read.
    let x = home.join("x");
    let x_copy = x.join("teamproxy-byok.json");
    ready_shared_byok(&x_copy);
    ready_shared_byok(&default_file);
    let before = byok_bytes(&[&default_file, &x_copy]);
    for round in 0..2 {
        // Re-running (this install, or 2.0.40's which only rewrites its own X copy) is the same.
        let j = install(&x);
        assert_eq!(j["sharedByok"]["path"], default_file.to_string_lossy().as_ref(), "round {round}: {j}");
        assert_eq!(j["sharedByok"]["created"], false, "round {round}: {j}");
        assert_eq!(byok_bytes(&[&default_file, &x_copy]), before, "round {round}: no key may change");
    }

    // A fresh dir: no dir-local copy is created next to the configs.
    let y = home.join("y");
    std::fs::create_dir_all(&y).unwrap();
    let j = install(&y);
    assert_eq!(j["sharedByok"]["path"], default_file.to_string_lossy().as_ref(), "{j}");
    assert!(!y.join("teamproxy-byok.json").exists(), "install must not create {}", y.display());
    assert_eq!(byok_bytes(&[&default_file, &x_copy]), before);

    // X's pool config names P: install prepares P (its server would create the same file).
    let z = home.join("z");
    let p_file = home.join("p").join("teamproxy-byok.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.shared_byok_config = Some(p_file.to_string_lossy().into_owned());
    save_config_atomic(&z.join("teamclaude.json"), &cfg).unwrap();
    let j = install(&z);
    assert_eq!(j["sharedByok"]["path"], p_file.to_string_lossy().as_ref(), "{j}");
    assert_eq!(j["sharedByok"]["created"], true, "{j}");
    assert!(p_file.exists());
    assert!(!z.join("teamproxy-byok.json").exists());
    assert_eq!(byok_bytes(&[&default_file, &x_copy]), before);
}

#[test]
fn uninstall_purge_keeps_every_shared_byok_candidate() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let x = home.join("x");
    let default_file = home.join(".config").join("teamproxy-byok.json");
    let x_copy = x.join("teamproxy-byok.json");
    let p_file = home.join("p").join("teamproxy-byok.json");
    for f in [&default_file, &x_copy, &p_file] {
        ready_shared_byok(f);
    }
    let mut cfg = config_on_closed_port(PoolKind::Anthropic);
    cfg.shared_byok_config = Some(p_file.to_string_lossy().into_owned());
    save_config_atomic(&x.join("teamclaude.json"), &cfg).unwrap();
    let before = byok_bytes(&[&default_file, &x_copy, &p_file]);
    let out = run_isolated(&mut byok_location_cmd(
        home,
        &[
            "uninstall",
            "--pools",
            "claude",
            "--bin-dir",
            home.join("bin").to_str().unwrap(),
            "--config-dir",
            x.to_str().unwrap(),
            "--purge",
            "--json",
        ],
    ));
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(!x.join("teamclaude.json").exists(), "the pool config is purged");
    assert_eq!(byok_bytes(&[&default_file, &x_copy, &p_file]), before, "no shared BYOK file is deleted");
}

#[test]
fn doctor_config_dir_reports_server_path_and_flags_unused_legacy_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let default_dir = home.join(".config");
    let default_file = default_dir.join("teamproxy-byok.json");
    let x = home.join("x");
    let x_copy = x.join("teamproxy-byok.json");
    ready_shared_byok(&default_file);
    ready_shared_byok(&x_copy);
    let mut claude = TeamProxyConfig::create_default(PoolKind::Anthropic);
    claude.proxy.port = closed_port();
    save_config_atomic(&x.join("teamclaude.json"), &claude).unwrap();
    close_missing_pools(&x);
    close_missing_pools(&default_dir);

    let doctor = |dir: &std::path::Path, env: Option<&std::path::Path>| {
        let mut cmd = byok_location_cmd(home, &["doctor", "--json", "--config-dir", dir.to_str().unwrap()]);
        if let Some(e) = env {
            cmd.env("TEAMPROXY_BYOK_CONFIG", e);
        }
        let out = run_isolated(&mut cmd);
        let j: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)));
        j["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["area"] == "byok")
            .cloned()
            .collect::<Vec<Value>>()
    };
    let says = |checks: &[Value], level: &str, needle: &str| {
        checks
            .iter()
            .any(|c| c["level"] == level && c["message"].as_str().unwrap().contains(needle))
    };
    let unused = "서버가 쓰지 않는";
    // The empty PATH folder the child helper makes, so the snapshot sees only doctor's doing.
    std::fs::create_dir_all(home.join("empty-path")).unwrap();
    let before = snapshot_tree(home);

    // X's pools use `~/.config`: that file is reported, X's copy is flagged as unused.
    let checks = doctor(&x, None);
    let default_text = default_file.to_string_lossy().into_owned();
    let x_text = x_copy.to_string_lossy().into_owned();
    assert!(says(&checks, "ok", &default_text), "{checks:?}");
    assert!(
        checks.iter().any(|c| c["level"] == "warn"
            && c["message"].as_str().unwrap().contains(unused)
            && c["message"].as_str().unwrap().contains(&x_text)),
        "{checks:?}"
    );

    // The default dir itself: its file is the server's, nothing is flagged.
    let checks = doctor(&default_dir, None);
    assert!(says(&checks, "ok", &default_text), "{checks:?}");
    assert!(!checks.iter().any(|c| c["message"].as_str().unwrap().contains(unused)), "{checks:?}");

    // `TEAMPROXY_BYOK_CONFIG` in this shell: the same rule as the server, plus a note that the
    // OS services teamproxy registers do not carry it.
    let e_file = home.join("e").join("teamproxy-byok.json");
    let checks = doctor(&x, Some(&e_file));
    let e_text = e_file.to_string_lossy().into_owned();
    assert!(says(&checks, "warn", &e_text), "missing E is reported as the server file: {checks:?}");
    assert!(says(&checks, "info", "TEAMPROXY_BYOK_CONFIG"), "{checks:?}");

    // Pools that disagree are named with each file.
    let p_file = home.join("p").join("teamproxy-byok.json");
    let mut codex = TeamProxyConfig::create_default(PoolKind::Codex);
    codex.proxy.port = closed_port();
    codex.shared_byok_config = Some(p_file.to_string_lossy().into_owned());
    let agreeing_codex = std::fs::read(x.join("teamcodex.json")).unwrap();
    save_config_atomic(&x.join("teamcodex.json"), &codex).unwrap();
    let before_split = snapshot_tree(home);
    let checks = doctor(&x, None);
    let p_text = p_file.to_string_lossy().into_owned();
    assert!(
        checks.iter().any(|c| c["level"] == "warn"
            && ["teamclaude", "teamcodex", default_text.as_str(), p_text.as_str()]
                .iter()
                .all(|n| c["message"].as_str().unwrap().contains(n))),
        "{checks:?}"
    );
    // doctor stays read-only throughout.
    assert_eq!(snapshot_tree(home), before_split);
    std::fs::write(x.join("teamcodex.json"), agreeing_codex).unwrap();
    assert_eq!(snapshot_tree(home), before);
}

/// The `byok` checks of `doctor --json --config-dir <dir>` run like [`byok_location_cmd`], with
/// `TEAMPROXY_BYOK_CONFIG=<env>` when given. The caller calls [`close_missing_pools`] first.
fn doctor_byok_checks(home: &std::path::Path, dir: &std::path::Path, env: Option<&std::path::Path>) -> Vec<Value> {
    let mut cmd = byok_location_cmd(home, &["doctor", "--json", "--config-dir", dir.to_str().unwrap()]);
    if let Some(e) = env {
        cmd.env("TEAMPROXY_BYOK_CONFIG", e);
    }
    let out = run_isolated(&mut cmd);
    let j: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)));
    j["checks"].as_array().unwrap().iter().filter(|c| c["area"] == "byok").cloned().collect()
}

/// audit atq9pwf 중간 1: a `TEAMPROXY_BYOK_CONFIG` in the shell does not reach the OS services
/// teamproxy registers, so the file a service-run server opens (`~/.config` here) is never
/// called an unused copy; doctor says instead that the file depends on how the server runs.
#[test]
fn doctor_with_shell_byok_env_never_calls_the_service_file_unused() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let default_dir = home.join(".config");
    let default_file = default_dir.join("teamproxy-byok.json");
    let e_file = home.join("e").join("teamproxy-byok.json");
    ready_shared_byok(&default_file);
    ready_shared_byok(&e_file);
    let mut claude = TeamProxyConfig::create_default(PoolKind::Anthropic);
    claude.proxy.port = closed_port();
    save_config_atomic(&default_dir.join("teamclaude.json"), &claude).unwrap();
    close_missing_pools(&default_dir);
    std::fs::create_dir_all(home.join("empty-path")).unwrap();
    let before = snapshot_tree(home);

    let checks = doctor_byok_checks(home, &default_dir, Some(&e_file));
    assert!(
        !checks.iter().any(|c| c["message"].as_str().unwrap().contains("서버가 쓰지 않는")),
        "the service server's own file must not be flagged unused: {checks:?}"
    );
    let (d_text, e_text) = (default_file.to_string_lossy().into_owned(), e_file.to_string_lossy().into_owned());
    assert!(
        checks.iter().any(|c| c["level"] == "info"
            && ["TEAMPROXY_BYOK_CONFIG", d_text.as_str(), e_text.as_str()]
                .iter()
                .all(|n| c["message"].as_str().unwrap().contains(n))),
        "info must name both files a server may open: {checks:?}"
    );
    assert_eq!(snapshot_tree(home), before, "doctor is read-only");
}

/// audit atq9pwf 낮음 12: when pools use different files, every one of them is checked, not
/// only the first pool's.
#[test]
fn doctor_checks_every_pool_file_when_pools_disagree() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let x = home.join("x");
    let default_file = home.join(".config").join("teamproxy-byok.json");
    let p_file = home.join("p").join("teamproxy-byok.json");
    ready_shared_byok(&default_file);
    let mut claude = TeamProxyConfig::create_default(PoolKind::Anthropic);
    claude.proxy.port = closed_port();
    save_config_atomic(&x.join("teamclaude.json"), &claude).unwrap();
    let mut codex = TeamProxyConfig::create_default(PoolKind::Codex);
    codex.proxy.port = closed_port();
    codex.shared_byok_config = Some(p_file.to_string_lossy().into_owned());
    save_config_atomic(&x.join("teamcodex.json"), &codex).unwrap();
    close_missing_pools(&x);

    // Codex's file P is missing: reported with its own path.
    let checks = doctor_byok_checks(home, &x, None);
    let p_text = p_file.to_string_lossy().into_owned();
    assert!(
        checks.iter().any(|c| c["level"] == "warn"
            && c["message"].as_str().unwrap().contains("파일이 없습니다")
            && c["message"].as_str().unwrap().contains(&p_text)),
        "{checks:?}"
    );
    // Broken JSON in P is an error naming P.
    std::fs::create_dir_all(p_file.parent().unwrap()).unwrap();
    std::fs::write(&p_file, "{ broken").unwrap();
    let checks = doctor_byok_checks(home, &x, None);
    assert!(
        checks.iter().any(|c| c["level"] == "error" && c["message"].as_str().unwrap().contains(&p_text)),
        "{checks:?}"
    );
}

/// audit atq9pwf 낮음 11: install reports (and prepares) the file the *installed* pool's server
/// opens — its own config, or a default config when it has none — never another pool's
/// `sharedByokConfig`, whose key would get a 401 from this pool.
#[test]
fn install_reports_the_installed_pools_own_server_file() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let x = home.join("x");
    let default_file = home.join(".config").join("teamproxy-byok.json");
    let p_file = home.join("p").join("teamproxy-byok.json");
    let mut codex = TeamProxyConfig::create_default(PoolKind::Codex);
    codex.shared_byok_config = Some(p_file.to_string_lossy().into_owned());
    save_config_atomic(&x.join("teamcodex.json"), &codex).unwrap();

    let out = run_isolated(&mut byok_location_cmd(
        home,
        &[
            "install",
            "--no-clis",
            "--pools",
            "claude",
            "--bin-dir",
            home.join("bin").to_str().unwrap(),
            "--config-dir",
            x.to_str().unwrap(),
            "--json",
        ],
    ));
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    // claude has no config in X: its server starts from a default config → the default file.
    assert_eq!(j["sharedByok"]["path"], default_file.to_string_lossy().as_ref(), "{j}");
    assert!(default_file.exists());
    assert!(!p_file.exists(), "codex's file is not install's to create");
}

/// audit atq9pwf 낮음 9: a relative `sharedByokConfig` means the server's working dir (launchd
/// `/`, systemd home) to the server but this shell's current dir to the CLI, so CLI `byok …` and
/// install never create or write it there; they refuse with the reason, and doctor says so.
#[test]
fn relative_shared_byok_config_is_never_created_in_the_shell_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let cwd = home.join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let x = home.join("x");
    let cfg_path = x.join("teamclaude.json");
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.proxy.port = closed_port();
    cfg.shared_byok_config = Some("rel/teamproxy-byok.json".into());
    save_config_atomic(&cfg_path, &cfg).unwrap();
    let default_file = home.join(".config").join("teamproxy-byok.json");
    let stray = cwd.join("rel").join("teamproxy-byok.json");

    for args in [
        &["claude", "byok", "status", "--json"][..],
        &["claude", "byok", "shared", "status", "--json"][..],
        &["claude", "byok", "rotate", "--shared", "--json"][..],
        &["claude", "byok", "shared", "rotate", "--json"][..],
        &["claude", "byok", "auth", "set", "--user", "alice", "--password", "pw-1234", "--json"][..],
        &["claude", "byok", "auth", "clear", "--json"][..],
    ] {
        let out = run_isolated(byok_location_cmd(home, args).env("TEAMCLAUDE_CONFIG", &cfg_path).current_dir(&cwd));
        assert!(!out.status.success(), "{args:?} must refuse");
        let all = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(all.contains("상대 경로") && all.contains("rel/teamproxy-byok.json"), "{args:?}: {all}");
        assert!(!stray.exists(), "{args:?} created {}", stray.display());
        assert!(!default_file.exists(), "{args:?} must not fall back to another file");
    }

    let out = run_isolated(
        byok_location_cmd(
            home,
            &[
                "install",
                "--no-clis",
                "--pools",
                "claude",
                "--bin-dir",
                home.join("bin").to_str().unwrap(),
                "--config-dir",
                x.to_str().unwrap(),
                "--json",
            ],
        )
        .current_dir(&cwd),
    );
    assert!(!out.status.success(), "install must refuse");
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["error"], "shared_byok_failed", "{j}");
    assert!(j["message"].as_str().unwrap_or_default().contains("상대 경로"), "{j}");
    assert!(!stray.exists() && !default_file.exists());

    close_missing_pools(&x);
    let checks = doctor_byok_checks(home, &x, None);
    assert!(
        checks.iter().any(|c| c["level"] == "warn"
            && ["teamclaude", "상대 경로", "rel/teamproxy-byok.json"]
                .iter()
                .all(|n| c["message"].as_str().unwrap().contains(n))),
        "{checks:?}"
    );
}
