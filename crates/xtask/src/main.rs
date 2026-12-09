//! Pure-Rust build, icon generation, 3-OS packaging, and macOS signing/notarization tool.

mod icons;
mod package;

use anyhow::{bail, Result};

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    for (i, a) in args.iter().enumerate() {
        if a == flag {
            return args.get(i + 1).cloned();
        }
        if let Some(rest) = a.strip_prefix(&format!("{flag}=")) {
            return Some(rest.to_string());
        }
    }
    None
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        print_usage();
        return Ok(());
    };
    let rest = &args[1..];
    let target = flag_value(rest, "--target");

    match cmd {
        "generate-icons" => {
            let root = package::workspace_root();
            icons::generate_all_icons(&package::assets_dir(&root))
        }
        "package-macos" => {
            let sign = has_flag(rest, "--sign");
            let notarize = has_flag(rest, "--notarize");
            package::package_macos(sign, notarize, target.as_deref())
        }
        "staple-macos" => package::staple_macos(rest.first().map(String::as_str)),
        "package-windows" => package::package_windows(target.as_deref()),
        "package-linux" => {
            let cli_only = has_flag(rest, "--cli-only");
            let cli_target = flag_value(rest, "--cli-target");
            package::package_linux(target.as_deref(), cli_only, cli_target.as_deref())
        }
        "checksums" => {
            let dir = match rest.first() {
                Some(p) => std::path::PathBuf::from(p),
                None => package::workspace_root().join("dist"),
            };
            package::generate_checksums(&dir).map(|_| ())
        }
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(())
        }
        other => bail!("알 수 없는 xtask 명령: {other}"),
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

package-linux:
  --cli-only             teamproxy CLI만 묶음: TeamProxy-<버전>-linux-<arch>[-musl]-cli.tar.gz
  --cli-target <triple>  CLI만 이 타깃으로 빌드 (예: x86_64-unknown-linux-musl — 정적 CLI라
                         GLIBC 2.35 등 오래된 배포판에서도 실행). GUI는 --target(없으면 호스트)
package-macos --notarize:
  asc.env의 ASC_KEYCHAIN_PROFILE을 우선 쓰고, 없으면 ASC_KEY_ID·ASC_ISSUER_ID·ASC_KEY_PATH가
  모두 있어야 빌드를 시작합니다. 서명마다 TeamIdentifier=9LNWS9X5P2를 다시 확인합니다.
"#
    );
}
