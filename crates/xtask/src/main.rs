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
        "package-linux" => package::package_linux(target.as_deref()),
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
  cargo run -p xtask -- package-linux [--target <triple>]
  cargo run -p xtask -- checksums [dir]
"#
    );
}
