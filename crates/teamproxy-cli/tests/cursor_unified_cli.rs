//! The Grok "unified" build (`~/.grok/bin/agent-host`) took over the `cursor-agent` link; it cannot
//! go through the proxy, so the lookup must land on a standalone build under
//! `~/.local/share/cursor-agent/versions/<YYYY.MM.DD-hash>/`. Seen through `teambuild cli status`,
//! which never starts a server; the fakes are POSIX scripts, so there is nothing to run on Windows.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use teamproxy_core::cli_tools::ALL_EXTERNAL_CLIS;

fn tool(name: &str) -> Command {
    Command::new(["/bin", "/usr/bin"].iter().map(|d| Path::new(d).join(name)).find(|p| p.is_file()).unwrap())
}

/// An executable that records its start in `<home>/started` and prints `version`.
fn script(home: &Path, path: &Path, version: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body = format!("#!/bin/sh\necho \"$0\" >> '{}'\necho '{version}'\n", home.join("started").display());
    std::fs::write(path, body).unwrap();
    assert!(tool("chmod").arg("755").arg(path).status().unwrap().success());
}

/// `~/.local/bin/{cursor-agent,agent}` → the unified build, as its installer leaves them.
fn install_unified(home: &Path) -> PathBuf {
    let host = home.join(".grok/bin/agent-host");
    script(home, &host, "grok 2.0.25 (test) [unified]");
    let bin = home.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    for name in ["cursor-agent", "agent"] {
        assert!(tool("ln").arg("-s").arg(&host).arg(bin.join(name)).status().unwrap().success());
    }
    host
}

fn standalone(home: &Path, version: &str) -> PathBuf {
    let path = home.join(".local/share/cursor-agent/versions").join(version).join("cursor-agent");
    script(home, &path, version);
    path
}

fn cursor_row(home: &Path, bin_override: Option<&Path>) -> Value {
    let empty = home.join("empty-path");
    std::fs::create_dir_all(&empty).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_teamproxy"));
    cmd.args(["cursor", "cli", "status", "--json"])
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("xdg-config"))
        .env("XDG_DATA_HOME", home.join("xdg-data"))
        .env("GROK_HOME", home.join(".grok"))
        .env("PATH", &empty)
        .env_remove("TEAMCLAUDE_CONFIG")
        .env_remove("TEAMCLAUDE_PROVIDER");
    for spec in &ALL_EXTERNAL_CLIS {
        cmd.env_remove(spec.env_override);
        for legacy in spec.legacy_env_overrides {
            cmd.env_remove(legacy);
        }
    }
    if let Some(bin) = bin_override {
        cmd.env("TEAMBUILD_CURSOR_BIN", bin);
    }
    let out = cmd.output().unwrap();
    let j: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    j["clis"].as_array().unwrap().iter().find(|r| r["id"] == "cursor-agent").unwrap().clone()
}

fn posix() -> bool {
    teamproxy_platform::platform_name() != "windows"
}

#[test]
fn a_unified_link_is_skipped_for_the_newest_standalone_build() {
    if !posix() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    install_unified(&home);
    standalone(&home, "2026.11.22-aaaaaaa");
    let newest = standalone(&home, "2026.12.04-1111111");
    // Newer by name, but not runnable builds: an empty folder and a name that is no version.
    std::fs::create_dir_all(home.join(".local/share/cursor-agent/versions/2026.12.20-ccccccc")).unwrap();
    standalone(&home, "tmp-download");

    let row = cursor_row(&home, None);
    assert_eq!(row["binPath"], newest.display().to_string(), "{row}");
    assert_eq!(row["version"], "2026.12.04-1111111", "{row}");
}

#[test]
fn only_a_unified_build_counts_as_not_installed_and_never_starts() {
    if !posix() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    install_unified(&home);
    let row = cursor_row(&home, None);
    assert_eq!(row["installed"], false, "{row}");
    assert!(!home.join("started").exists(), "the unified build was started");
}

#[test]
fn an_explicit_override_still_wins_over_everything() {
    if !posix() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    install_unified(&home);
    standalone(&home, "2026.12.04-1111111");
    let custom = home.join("opt/cursor-agent");
    script(&home, &custom, "custom 1");
    let row = cursor_row(&home, Some(&custom));
    assert_eq!(row["binPath"], custom.display().to_string(), "{row}");
    assert_eq!(row["source"], "envOverride", "{row}");
}
