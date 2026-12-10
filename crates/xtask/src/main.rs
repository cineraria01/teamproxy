//! Pure-Rust build, icon generation, 3-OS packaging, and macOS signing/notarization tool.

mod icons;
mod package;

use anyhow::{bail, Result};
use std::collections::{BTreeMap, BTreeSet};

/// The options a command accepts: flags taking a value (`--target <v>` / `--target=<v>`),
/// switches (`--sign`) and at most `max_positionals` plain arguments.
struct CommandSpec {
    value_flags: &'static [&'static str],
    switches: &'static [&'static str],
    max_positionals: usize,
}

/// Parsed arguments of one command. Anything the command does not know — an unknown `--flag`,
/// a value flag with no value, a switch given a value, an extra argument — is a usage error,
/// never silently ignored (a typo such as `--tagret` would otherwise build for the wrong target).
#[derive(Debug, Default, PartialEq, Eq)]
struct ParsedArgs {
    values: BTreeMap<&'static str, String>,
    switches: BTreeSet<&'static str>,
    positionals: Vec<String>,
}

impl ParsedArgs {
    fn value(&self, flag: &str) -> Option<&str> {
        self.values.get(flag).map(String::as_str)
    }

    fn has(&self, switch: &str) -> bool {
        self.switches.contains(switch)
    }

    fn positional(&self) -> Option<&str> {
        self.positionals.first().map(String::as_str)
    }
}

fn parse_args(cmd: &str, args: &[String], spec: &CommandSpec) -> Result<ParsedArgs> {
    let mut parsed = ParsedArgs::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let Some(body) = arg.strip_prefix("--") else {
            if parsed.positionals.len() == spec.max_positionals {
                bail!("{cmd}: 예상하지 못한 인자: {arg} (사용법: xtask help)");
            }
            parsed.positionals.push(arg.clone());
            continue;
        };
        let (name, inline) = match body.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (body, None),
        };
        if let Some(&flag) = spec.value_flags.iter().find(|f| f[2..] == *name) {
            let value = match inline {
                Some(v) => Some(v.to_string()),
                None => iter.next().filter(|v| !v.starts_with("--")).cloned(),
            };
            match value.filter(|v| !v.trim().is_empty()) {
                Some(v) => {
                    parsed.values.insert(flag, v);
                }
                None => bail!("{cmd}: {flag}에 값이 없습니다 (예: {flag} <triple>)"),
            }
        } else if let Some(&switch) = spec.switches.iter().find(|f| f[2..] == *name) {
            if inline.is_some() {
                bail!("{cmd}: {switch}는 값을 받지 않습니다: {arg}");
            }
            parsed.switches.insert(switch);
        } else {
            bail!("{cmd}: 알 수 없는 옵션: {arg} (사용법: xtask help)");
        }
    }
    Ok(parsed)
}

/// What each command accepts (`None` for an unknown command).
fn command_spec(cmd: &str) -> Option<CommandSpec> {
    let spec = |value_flags, switches, max_positionals| CommandSpec {
        value_flags,
        switches,
        max_positionals,
    };
    Some(match cmd {
        "generate-icons" | "-h" | "--help" | "help" => spec(&[], &[], 0),
        "package-macos" => spec(&["--target"], &["--sign", "--notarize"], 0),
        "staple-macos" | "checksums" => spec(&[], &[], 1),
        "package-windows" => spec(&["--target"], &[], 0),
        "package-linux" => spec(&["--target", "--cli-target"], &["--cli-only"], 0),
        _ => return None,
    })
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        print_usage();
        return Ok(());
    };
    let Some(spec) = command_spec(cmd) else {
        bail!("알 수 없는 xtask 명령: {cmd}");
    };
    let opts = parse_args(cmd, &args[1..], &spec)?;
    let target = opts.value("--target");

    match cmd {
        "generate-icons" => {
            let root = package::workspace_root();
            icons::generate_all_icons(&package::assets_dir(&root))
        }
        "package-macos" => package::package_macos(opts.has("--sign"), opts.has("--notarize"), target),
        "staple-macos" => package::staple_macos(opts.positional()),
        "package-windows" => package::package_windows(target),
        "package-linux" => package::package_linux(
            target,
            opts.has("--cli-only"),
            opts.value("--cli-target"),
            std::env::consts::OS,
        ),
        "checksums" => {
            let dir = match opts.positional() {
                Some(p) => std::path::PathBuf::from(p),
                None => package::workspace_root().join("dist"),
            };
            package::generate_checksums(&dir).map(|_| ())
        }
        _ => {
            print_usage();
            Ok(())
        }
    }
}

fn print_usage() {
    println!(
        r#"TeamProxy xtask (순수 Rust 패키징·서명·공증 도구)

사용법:
  cargo run -p xtask -- generate-icons
  cargo run -p xtask -- package-macos [--sign] [--notarize] [--target <triple>]
  cargo run -p xtask -- staple-macos [dmg_path]
  cargo run -p xtask -- package-windows [--target <triple>]
  cargo run -p xtask -- package-linux [--target <triple>] [--cli-target <triple>] [--cli-only]
  cargo run -p xtask -- checksums [dir]

알 수 없는 옵션, 값 없는 --target/--cli-target, 남는 인자는 사용법 오류로 거부합니다.

package-linux:
  --cli-only             teamproxy CLI만 묶음: TeamProxy-<버전>-linux-<arch>[-musl]-cli.tar.gz
  --cli-target <triple>  CLI만 이 타깃으로 빌드 (예: x86_64-unknown-linux-musl — 정적 CLI라
                         GLIBC 2.35 등 오래된 배포판에서도 실행). GUI는 --target(없으면 호스트)
  리눅스가 아닌 호스트에서는 호스트용으로 빌드될 바이너리마다 리눅스 타깃을 지정해야 합니다
  (--cli-only면 --cli-target 또는 --target, 전체 패키지면 --target).
package-macos --notarize:
  asc.env의 ASC_KEYCHAIN_PROFILE을 우선 쓰고, 없으면 ASC_KEY_ID·ASC_ISSUER_ID·ASC_KEY_PATH가
  모두 있어야 빌드를 시작합니다. 서명마다 TeamIdentifier=9LNWS9X5P2를 다시 확인합니다.
"#
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(cmd: &str, args: &[&str]) -> Result<ParsedArgs> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        parse_args(cmd, &args, &command_spec(cmd).expect("known command"))
    }

    #[test]
    fn parses_values_switches_and_positionals() {
        let p = parse(
            "package-linux",
            &["--target", "x86_64-unknown-linux-gnu", "--cli-target=x86_64-unknown-linux-musl", "--cli-only"],
        )
        .unwrap();
        assert_eq!(p.value("--target"), Some("x86_64-unknown-linux-gnu"));
        assert_eq!(p.value("--cli-target"), Some("x86_64-unknown-linux-musl"));
        assert!(p.has("--cli-only"));
        let p = parse("package-macos", &["--sign", "--notarize"]).unwrap();
        assert!(p.has("--sign") && p.has("--notarize") && p.value("--target").is_none());
        assert_eq!(parse("checksums", &["dist"]).unwrap().positional(), Some("dist"));
        assert_eq!(parse("staple-macos", &[]).unwrap(), ParsedArgs::default());
    }

    #[test]
    fn value_flags_without_a_value_are_usage_errors() {
        for args in [
            &["--target"][..],
            &["--target="][..],
            &["--target", "--cli-only"][..],
            &["--cli-target"][..],
            &["--cli-target", "--target", "x86_64-unknown-linux-gnu"][..],
            &["--cli-only", "--cli-target="][..],
        ] {
            let err = parse("package-linux", args).unwrap_err().to_string();
            assert!(err.contains("값이 없습니다"), "{args:?}: {err}");
        }
        assert!(parse("package-windows", &["--target"]).is_err());
        assert!(parse("package-macos", &["--sign", "--target"]).is_err());
    }

    #[test]
    fn unknown_flags_and_stray_arguments_are_usage_errors() {
        for (cmd, args) in [
            ("package-linux", &["--tagret", "x86_64-unknown-linux-gnu"][..]),
            ("package-linux", &["--cli"][..]),
            ("package-linux", &["--sign"][..]),
            ("package-windows", &["--cli-target", "x86_64-pc-windows-msvc"][..]),
            ("package-macos", &["--notarise"][..]),
            ("generate-icons", &["--force"][..]),
            ("checksums", &["--all"][..]),
        ] {
            let err = parse(cmd, args).unwrap_err().to_string();
            assert!(err.contains("알 수 없는 옵션"), "{cmd} {args:?}: {err}");
        }
        // A switch never takes a value; positionals beyond what a command takes are refused.
        assert!(parse("package-linux", &["--cli-only=yes"]).is_err());
        assert!(parse("package-linux", &["x86_64-unknown-linux-gnu"]).is_err());
        assert!(parse("checksums", &["a", "b"]).is_err());
        assert!(command_spec("package-everything").is_none());
    }
}
