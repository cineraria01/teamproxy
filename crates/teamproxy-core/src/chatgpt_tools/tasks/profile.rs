//! What Codex may do while it works on a task: its own `CODEX_HOME` with a permission profile, an
//! environment of only what it needs, and the command lines that use them.
//!
//! The profile is the only thing that keeps the task's commands from reading the rest of this
//! computer. Codex ignores it as soon as a `--sandbox` option or a `sandbox_mode` setting is
//! there, so neither may ever appear here; nor may anything that trusts a folder or skips an
//! approval. `run.rs` tries the profile out before every task.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::providers::codex::build_codex_proxy_args;

/// The folders of one task, all below its `work/`. Real paths: the profile names no links.
pub(super) struct Work {
    /// Where Codex works, the only folder besides `tmp` it may write.
    pub copy: PathBuf,
    /// Our own git folder of the copy, out of the task's reach.
    pub git: PathBuf,
    pub codex_home: PathBuf,
    /// Its `TMPDIR`. No other process has the same: that is how leftovers are recognized.
    pub tmp: PathBuf,
    /// A file no command of the task may read.
    pub outside: PathBuf,
}

impl Work {
    pub fn below(work: &Path) -> Self {
        Self {
            copy: work.join("copy"),
            git: work.join("base.git"),
            codex_home: work.join("codex-home"),
            tmp: work.join("tmp"),
            outside: work.join("outside"),
        }
    }
}

fn toml_string(raw: &str) -> String {
    let mut out = String::from("\"");
    for c in raw.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `config.toml` of the task's `CODEX_HOME`, as measured with codex-cli 0.180.0. `readable` are the
/// tool folders of this computer (`~/…` or absolute). There is no `[projects]`: in a trusted
/// folder a project's own MCP servers run outside the sandbox.
pub(super) fn config_toml(model: Option<&str>, readable: &[String]) -> String {
    let mut out = String::new();
    if let Some(model) = model {
        out.push_str(&format!("model = {}\n", toml_string(model)));
    }
    // `approval_policy`: nobody is there to ask, so what the profile denies stays denied. Off is
    // whatever the work does not need; without `[skills]` the names of the user's own skills
    // (`~/.agents/skills`) would go out with every request.
    out.push_str(
        r#"model_reasoning_effort = "high"
web_search = "disabled"
approval_policy = "never"
default_permissions = "task"
[features]
plugins = false
hooks = false
memories = false
view_image = false
image_generation = false
apps = false
goals = false
browser_use = false
computer_use = false
[skills]
include_instructions = false
[skills.bundled]
enabled = false
[agents]
enabled = false
[permissions.task]
extends = ":workspace"
[permissions.task.filesystem]
":root" = "deny"
":minimal" = "read"
":slash_tmp" = "deny"
":tmpdir" = "write"
"~/.cargo/credentials.toml" = "deny"
"#,
    );
    for path in readable {
        out.push_str(&format!("{} = \"read\"\n", toml_string(path)));
    }
    out.push_str(
        r#"[permissions.task.filesystem.":workspace_roots"]
"." = "write"
[permissions.task.network]
enabled = false
"#,
    );
    out
}

/// The model the user's own Codex uses: `model` at the top of its `config.toml`.
pub(super) fn user_model(config: &Path) -> Option<String> {
    let text = std::fs::read_to_string(config).ok()?;
    let value = text
        .lines()
        .map(str::trim)
        .take_while(|line| !line.starts_with('['))
        .find_map(|line| line.strip_prefix("model")?.trim_start().strip_prefix('='))?
        .trim();
    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let model = value[1..].split(quote).next()?;
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '/');
    (!model.is_empty() && model.chars().all(plain)).then(|| model.to_string())
}

/// The whole environment of the task's Codex: nothing else of this server's is passed on.
pub(super) fn environment(work: &Work) -> Vec<(&'static str, OsString)> {
    let mut path = teamproxy_platform::developer_bin_dirs();
    path.extend(std::env::var_os("PATH").iter().flat_map(std::env::split_paths).filter(|p| p.is_absolute()));
    let mut env = vec![
        ("HOME", teamproxy_platform::home_dir().into_os_string()),
        ("PATH", std::env::join_paths(path).unwrap_or_default()),
        ("TMPDIR", work.tmp.clone().into_os_string()),
        ("GIT_CONFIG_GLOBAL", "/dev/null".into()),
        // There is no network: cargo uses what it has instead of trying for long.
        ("CARGO_NET_OFFLINE", "true".into()),
        ("CODEX_HOME", work.codex_home.clone().into_os_string()),
    ];
    env.extend(["USER", "LOGNAME"].into_iter().filter_map(|key| Some((key, std::env::var_os(key)?))));
    env
}

/// `codex exec` through the pool server on `port`; the instructions come from its input. With
/// `--strict-config` a setting that a later Codex no longer knows ends it, instead of being passed
/// over and leaving the profile with a hole.
pub(super) fn exec_args(port: u16) -> Vec<String> {
    let exec = ["exec", "--strict-config", "--ephemeral", "--ignore-rules", "--json", "--color", "never", "-"];
    build_codex_proxy_args(port, &exec.map(String::from), None, &[])
}

/// `command` under the profile of the same `CODEX_HOME`, without a model. Its output must be a
/// pipe: a file outside the sandbox is refused even as standard output.
pub(super) fn sandbox_args(command: &[&str]) -> Vec<String> {
    ["sandbox", "-P", "task", "--"].iter().chain(command).map(|a| a.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_in_the_settings_or_arguments_turns_the_profile_off() {
        let config = config_toml(Some("gpt-6.3-astra"), &["~/.cargo".into(), "/a \"b\"\\c".into()]);
        assert!(config.contains("default_permissions = \"task\"") && config.contains("\":root\" = \"deny\""));
        assert!(config.contains("\n\"/a \\\"b\\\"\\\\c\" = \"read\"\n"), "{config}");
        let all = format!("{config}{:?}{:?}", exec_args(3457), sandbox_args(&["/bin/sh"]));
        for never in ["--sandbox", "sandbox_mode", "trust", "projects", "bypass", "danger", "yolo", "full-auto", "mcp_servers"] {
            assert!(!all.contains(never), "{never}");
        }
        // A setting below a `[table]` would be that table's.
        let top: Vec<&str> = config.lines().take_while(|l| !l.starts_with('[')).filter_map(|l| l.split(' ').next()).collect();
        assert_eq!(top, ["model", "model_reasoning_effort", "web_search", "approval_policy", "default_permissions"]);
    }

    /// Every line of the profile that was measured is in the one written.
    #[test]
    fn the_profile_is_the_measured_one() {
        let measured = r#"default_permissions = "task"
[permissions.task]
extends = ":workspace"
[permissions.task.filesystem]
":root" = "deny"
":minimal" = "read"
":slash_tmp" = "deny"
":tmpdir" = "write"
"~/.cargo" = "read"
"~/.codex/packages/standalone" = "read"
"~/.rustup" = "read"
"~/.cargo/credentials.toml" = "deny"
[permissions.task.filesystem.":workspace_roots"]
"." = "write"
[permissions.task.network]
enabled = false
"#;
        let tables = |text: &str| {
            let mut table = String::new();
            let mut all = std::collections::BTreeSet::new();
            for line in text.lines() {
                if line.starts_with('[') {
                    table = line.to_string();
                }
                all.insert((table.clone(), line.to_string()));
            }
            all
        };
        let readable = ["~/.cargo", "~/.codex/packages/standalone", "~/.rustup"].map(String::from);
        let written = tables(&config_toml(None, &readable));
        assert!(written.is_superset(&tables(measured)), "{written:?}");
    }

    #[test]
    fn the_users_model_is_read_from_the_top_of_their_settings_only() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let read = |text: &str| {
            std::fs::write(&path, text).unwrap();
            user_model(&path)
        };
        assert_eq!(read("model_provider = \"x\"\nmodel = \"gpt-6.3-astra\" # mine\n").as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(read("model='gpt-6'\n[a]\nmodel = \"other\"").as_deref(), Some("gpt-6"));
        assert_eq!(read("[profiles.a]\nmodel = \"other\"\n"), None);
        assert_eq!(read("model = \"a\\\" b\"\n"), None);
        assert_eq!(user_model(&tmp.path().join("none")), None);
    }
}
