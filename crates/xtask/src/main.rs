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
                None => bail!("{cmd}: {flag}에 값이 없습니다 (사용법: xtask help)"),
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
        "package-macos" => spec(&["--target", "--sign-key"], &["--sign", "--notarize"], 0),
        "staple-macos" | "checksums" => spec(&["--sign-key"], &[], 1),
        "package-windows" => spec(&["--target", "--sign-key"], &[], 0),
        "package-linux" => spec(&["--target", "--cli-target", "--sign-key"], &["--cli-only"], 0),
        "sign-checksums" => spec(&["--key", "--tag"], &[], 1),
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
    let sign_key = opts.value("--sign-key");

    match cmd {
        "generate-icons" => {
            let root = package::workspace_root();
            icons::generate_all_icons(&package::assets_dir(&root))
        }
        "package-macos" => {
            package::package_macos(opts.has("--sign"), opts.has("--notarize"), target, sign_key)
        }
        "staple-macos" => package::staple_macos(opts.positional(), sign_key),
        "package-windows" => package::package_windows(target, sign_key),
        "package-linux" => package::package_linux(
            target,
            opts.has("--cli-only"),
            opts.value("--cli-target"),
            std::env::consts::OS,
            sign_key,
        ),
        "checksums" => {
            let dir = match opts.positional() {
                Some(p) => std::path::PathBuf::from(p),
                None => package::workspace_root().join("dist"),
            };
            package::finalize_checksums(&dir, sign_key)
        }
        "sign-checksums" => {
            package::sign_checksums(opts.value("--key"), opts.value("--tag"), opts.positional())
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
  cargo run -p xtask -- package-macos [--sign] [--notarize] [--target <triple>] [--sign-key <path>]
  cargo run -p xtask -- staple-macos [dmg_path] [--sign-key <path>]
  cargo run -p xtask -- package-windows [--target <triple>] [--sign-key <path>]
  cargo run -p xtask -- package-linux [--target <triple>] [--cli-target <triple>] [--cli-only] [--sign-key <path>]
  cargo run -p xtask -- checksums [dir] [--sign-key <path>]
  cargo run -p xtask -- sign-checksums [--key <path>] [--tag <vX.Y.Z>] [dist_dir]

알 수 없는 옵션, 값 없는 --target/--cli-target/--sign-key/--key/--tag, 남는 인자는 사용법 오류로 거부합니다.

릴리스 서명 (자동 업데이트용 SHA256SUMS.txt.sig, Ed25519):
  sign-checksums         dist/SHA256SUMS.txt를 서명해 dist/SHA256SUMS.txt.sig를 원자적으로 저장하고,
                         업데이터와 같은 검증 함수로 바로 자가 검증합니다.
    --key <path>         서명 키 (기본 ~/.config/suyalabs/teamproxy-release.key — 32바이트 seed 또는
                         64바이트 keypair의 Base64). 공개키가 업데이터 내장 공개키와 다르면 거부합니다.
    --tag <vX.Y.Z>       서명에 묶을 릴리스 태그 (기본 v<현재 버전>). 목록의 아카이브 버전과 같아야 합니다.
  --sign-key <path>      package-*/staple-macos/checksums: 체크섬을 만든 뒤 이 키로 반드시 서명 (실패 시 오류).
                         없으면 기본 키 파일이 있을 때만 서명하고, 없으면 서명 없이 끝냅니다.
                         체크섬 목록이 바뀌면 이전 SHA256SUMS.txt.sig는 지웁니다.
package-macos:
  DMG와 함께 자동 업데이트용 TeamProxy-<버전>-macos-<arch>.app.zip(루트 TeamProxy.app/)을 만듭니다.
  서명·공증을 모두 통과해야 최종 이름이 됩니다.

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

    #[test]
    fn release_signing_flags_are_parsed_and_typos_refused() {
        let p = parse("sign-checksums", &["--key", "/k/release.key", "--tag=v2.1.0", "dist"]).unwrap();
        assert_eq!(p.value("--key"), Some("/k/release.key"));
        assert_eq!(p.value("--tag"), Some("v2.1.0"));
        assert_eq!(p.positional(), Some("dist"));
        assert_eq!(parse("sign-checksums", &[]).unwrap(), ParsedArgs::default());
        for cmd in ["package-macos", "package-windows", "package-linux", "staple-macos", "checksums"] {
            let p = parse(cmd, &["--sign-key", "~/k.key"]).unwrap();
            assert_eq!(p.value("--sign-key"), Some("~/k.key"), "{cmd}");
            let err = parse(cmd, &["--sign-key"]).unwrap_err().to_string();
            assert!(err.contains("값이 없습니다"), "{cmd}: {err}");
            let err = parse(cmd, &["--signkey", "k"]).unwrap_err().to_string();
            assert!(err.contains("알 수 없는 옵션"), "{cmd}: {err}");
        }
        for args in [&["--keys", "k"][..], &["--sign-key", "k"][..], &["--target", "t"][..]] {
            let err = parse("sign-checksums", args).unwrap_err().to_string();
            assert!(err.contains("알 수 없는 옵션"), "{args:?}: {err}");
        }
        for args in [&["--key"][..], &["--tag="][..], &["--tag", "--key", "k"][..]] {
            assert!(parse("sign-checksums", args).is_err(), "{args:?}");
        }
        assert!(parse("sign-checksums", &["a", "b"]).is_err());
    }
}
