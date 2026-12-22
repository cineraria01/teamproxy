//! `uninstall` removes exactly what was named. Every run points `--config-dir` and `--bin-dir` at
//! a temp dir, whose pool configs own no OS service on this machine, so none is touched.

use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};

const POOL_FILES: [&str; 6] =
    ["teamclaude.json", "teamcodex.json", "teamagy.json", "teamgrok.json", "teambuild.json", "teamgateway.json"];

struct Scene {
    tmp: tempfile::TempDir,
}

impl Scene {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("cfg")).unwrap();
        std::fs::create_dir_all(tmp.path().join("bin")).unwrap();
        for f in POOL_FILES {
            // A closed port: "is a server up?" can never meet a real pool server on this machine.
            let cfg = format!("{{\"proxy\":{{\"port\":{}}},\"accounts\":[]}}\n", teamproxy_testkit::closed_port());
            std::fs::write(tmp.path().join("cfg").join(f), cfg).unwrap();
        }
        Self { tmp }
    }

    /// `teamproxy <args>` with both dirs pinned in front of the caller's own arguments.
    fn run(&self, before: &[&str], after: &[&str]) -> Output {
        let (cfg, bin) = (self.tmp.path().join("cfg"), self.tmp.path().join("bin"));
        Command::new(env!("CARGO_BIN_EXE_teamproxy"))
            .args(before)
            .args(["--config-dir", cfg.to_str().unwrap(), "--bin-dir", bin.to_str().unwrap()])
            .args(after)
            .env("TEAMPROXY_BYOK_CONFIG", self.tmp.path().join("teamproxy-byok.json"))
            .env_remove("TEAMCLAUDE_CONFIG")
            .env_remove("TEAMCLAUDE_PROVIDER")
            .output()
            .unwrap()
    }

    fn left(&self) -> Vec<&'static str> {
        let has = |f: &&str| Path::new(&self.tmp.path().join("cfg").join(f)).exists();
        POOL_FILES.into_iter().filter(has).collect()
    }
}

fn all_but(gone: &str) -> Vec<&'static str> {
    POOL_FILES.into_iter().filter(|f| *f != gone).collect()
}

#[test]
fn a_pool_prefix_purges_only_that_pool() {
    let s = Scene::new();
    let out = s.run(&["claude", "uninstall"], &["--purge", "--json"]);
    assert_eq!(s.left(), all_but("teamclaude.json"));
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["removed"], serde_json::json!(["claude"]), "{j}");
}

#[test]
fn an_explicit_pools_flag_wins_over_the_prefix() {
    let s = Scene::new();
    let out = s.run(&["claude", "uninstall"], &["--pools", "codex", "--purge", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(s.left(), all_but("teamcodex.json"));
}

#[test]
fn an_argument_it_does_not_take_is_refused_by_name_and_nothing_is_removed() {
    for (args, named) in [
        (&["claude", "--purge"][..], "claude"),
        (&["--pool", "claude", "--purge"], "--pool"),
        (&["--purge", "--pools"], "--pools"),
        (&["--purge", "--pools="], "--pools"),
        (&["--pools", "claude", "--purge", "--config-dir"], "--config-dir"),
        (&["--pools", "claude", "--purge", "--bin-dir="], "--bin-dir"),
    ] {
        let s = Scene::new();
        let out = s.run(&["uninstall"], args);
        assert_eq!(s.left(), POOL_FILES, "{args:?} removed a pool config");
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(named), "{args:?}: {err}");
    }
}

#[test]
fn purging_every_pool_must_be_spelled_out() {
    let s = Scene::new();
    let out = s.run(&["uninstall"], &["--purge"]);
    assert_eq!(s.left(), POOL_FILES);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--pools all"));

    let out = s.run(&["uninstall"], &["--pools", "all", "--purge", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(s.left().is_empty());
}

#[test]
fn without_purge_a_bare_uninstall_still_covers_every_pool_and_keeps_the_configs() {
    let s = Scene::new();
    let out = s.run(&["uninstall"], &["--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["removed"].as_array().unwrap().len(), POOL_FILES.len(), "{j}");
    assert_eq!(s.left(), POOL_FILES);
}
