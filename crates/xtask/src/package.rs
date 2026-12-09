//! Pure-Rust 3-OS release packaging + macOS codesign / Apple notarization (`xtask`).
//!
//! Enforces SuyaLabs signing identity (`9LNWS9X5P2`, Hyeongsu Kim) and strictly refuses
//! Selvi's certificate (`22SPZTUMWM`) so signing identities can never be mixed.

use crate::icons;
use anyhow::{anyhow, bail, Context, Result};
use flate2::write::GzEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const SUYALABS_REQUIRED_TEAM: &str = "9LNWS9X5P2";
const FORBIDDEN_SELVI_TEAM: &str = "22SPZTUMWM";

pub fn workspace_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest_dir)
}

pub fn assets_dir(root: &Path) -> PathBuf {
    root.join("crates").join("teamproxy-gui").join("assets")
}

fn run_checked(cmd: &mut Command, label: &str) -> Result<String> {
    let out = cmd
        .output()
        .with_context(|| format!("{label} 실행 실패"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if !out.status.success() {
        bail!(
            "{label} 실패 (exit {:?}):\nstdout: {}\nstderr: {}",
            out.status.code(),
            stdout.trim(),
            stderr.trim()
        );
    }
    Ok(if stdout.trim().is_empty() {
        stderr
    } else {
        stdout
    })
}

fn ensure_icons_exist(root: &Path) -> Result<()> {
    let dir = assets_dir(root);
    if !dir.join("AppIcon.icns").is_file() || !dir.join("icon.png").is_file() {
        icons::generate_all_icons(&dir)?;
    }
    Ok(())
}

fn build_release_bins(root: &Path, target: Option<&str>) -> Result<PathBuf> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args(["build", "--release", "--bin", "teamproxy", "--bin", "teamproxy-gui"]);
    if let Some(t) = target {
        cmd.args(["--target", t]);
    }
    let status = cmd.status().context("cargo build --release 실행 실패")?;
    if !status.success() {
        bail!("cargo build --release 실패 (exit {:?})", status.code());
    }
    let out_dir = match target {
        Some(t) => root.join("target").join(t).join("release"),
        None => root.join("target").join("release"),
    };
    Ok(out_dir)
}

/// Parse `~/.config/suyalabs/apple/asc.env` without ever printing secret values.
fn load_suyalabs_asc_env() -> Result<HashMap<String, String>> {
    let path = teamproxy_platform::expand_tilde("~/.config/suyalabs/apple/asc.env");
    let raw = fs::read_to_string(&path).with_context(|| {
        format!(
            "수야랩스 Apple 서명 설정 파일({})을 읽을 수 없습니다.",
            path.display()
        )
    })?;
    let mut map = HashMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let clean = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        if let Some((k, v)) = clean.split_once('=') {
            let key = k.trim().to_string();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            map.insert(key, val);
        }
    }
    Ok(map)
}

fn validate_suyalabs_identity(identity: &str) -> Result<()> {
    if identity.contains(FORBIDDEN_SELVI_TEAM) {
        bail!(
            "보안 차단: 셀비 인증서({FORBIDDEN_SELVI_TEAM})가 감지되었습니다! 수야랩스 전용 김형수 님 인증서({SUYALABS_REQUIRED_TEAM})만 허용됩니다."
        );
    }
    if !identity.contains(SUYALABS_REQUIRED_TEAM) {
        bail!(
            "보안 차단: APPLE_SIGNING_IDENTITY에 수야랩스 팀 ID({SUYALABS_REQUIRED_TEAM})가 포함되어 있지 않습니다."
        );
    }
    Ok(())
}

const APP_BUNDLE_NAME: &str = "TeamProxy.app";
/// `.noindex` suffix keeps Spotlight from indexing the staged app copy.
const DMG_STAGE_DIR_NAME: &str = ".dmg-stage.noindex";
const LEGACY_DMG_STAGE_DIR_NAME: &str = ".dmg-stage";
#[cfg(not(test))]
const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

fn dmg_stage_dir(dist: &Path) -> PathBuf {
    dist.join(DMG_STAGE_DIR_NAME)
}

/// DMG staging folder that is (re)created empty and always removed when dropped,
/// so an error between staging and `hdiutil create` never leaves a stray app copy behind.
struct StageDirGuard {
    dir: PathBuf,
}

impl StageDirGuard {
    fn create(dir: PathBuf) -> Result<Self> {
        if dir.exists() {
            fs::remove_dir_all(&dir)
                .with_context(|| format!("DMG 스테이징 폴더 정리 실패: {}", dir.display()))?;
        }
        fs::create_dir_all(&dir)
            .with_context(|| format!("DMG 스테이징 폴더 생성 실패: {}", dir.display()))?;
        Ok(Self { dir })
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for StageDirGuard {
    fn drop(&mut self) {
        unregister_from_launch_services(&self.dir.join(APP_BUNDLE_NAME));
        if self.dir.exists() {
            if let Err(e) = fs::remove_dir_all(&self.dir) {
                eprintln!(
                    "[xtask] 경고: DMG 스테이징 폴더 삭제 실패 ({}): {e}",
                    self.dir.display()
                );
            }
        }
    }
}

/// Best-effort `lsregister -u`; never fails the build.
#[cfg(not(test))]
fn unregister_from_launch_services(app: &Path) {
    if !app.exists() {
        return;
    }
    match Command::new(LSREGISTER).arg("-u").arg(app).output() {
        Ok(out) if out.status.success() => {
            println!("[xtask] LaunchServices 등록 해제: {}", app.display());
        }
        Ok(out) => eprintln!(
            "[xtask] 경고: lsregister -u 실패 (exit {:?}, 계속 진행): {}",
            out.status.code(),
            app.display()
        ),
        Err(e) => eprintln!(
            "[xtask] 경고: lsregister 실행 실패 (계속 진행): {} — {e}",
            app.display()
        ),
    }
}

/// Tests never touch the host LaunchServices database; they only record the request.
#[cfg(test)]
fn unregister_from_launch_services(app: &Path) {
    tests::UNREGISTERED.with(|calls| calls.borrow_mut().push(app.to_path_buf()));
}

/// Unregister the locally assembled `dist/TeamProxy.app` from LaunchServices and delete it.
/// Failures are reported as warnings only: the DMG is already complete at this point.
fn discard_local_app_bundle(app_dir: &Path) {
    unregister_from_launch_services(app_dir);
    if !app_dir.exists() {
        return;
    }
    match fs::remove_dir_all(app_dir) {
        Ok(()) => println!(
            "[xtask] 로컬 앱 번들 삭제 (Spotlight 중복 방지): {}",
            app_dir.display()
        ),
        Err(e) => eprintln!(
            "[xtask] 경고: 로컬 앱 번들 삭제 실패, 직접 지워 주세요 ({}): {e}",
            app_dir.display()
        ),
    }
}

pub fn package_macos(sign: bool, notarize: bool, target: Option<&str>) -> Result<()> {
    if teamproxy_platform::platform_name() != "macos" {
        bail!("package-macos는 macOS 호스트에서만 실행할 수 있습니다.");
    }
    let root = workspace_root();
    ensure_icons_exist(&root)?;

    let asc = if sign || notarize {
        let env_map = load_suyalabs_asc_env()?;
        let identity = env_map
            .get("APPLE_SIGNING_IDENTITY")
            .ok_or_else(|| anyhow!("asc.env에 APPLE_SIGNING_IDENTITY가 없습니다."))?;
        validate_suyalabs_identity(identity)?;
        Some(env_map)
    } else {
        None
    };

    let rel_dir = build_release_bins(&root, target)?;
    let gui_bin = rel_dir.join("teamproxy-gui");
    let cli_bin = rel_dir.join("teamproxy");
    if !gui_bin.is_file() || !cli_bin.is_file() {
        bail!("릴리스 바이너리를 찾지 못했습니다: {}", rel_dir.display());
    }

    let dist = root.join("dist");
    fs::create_dir_all(&dist)?;
    let app_dir = dist.join(APP_BUNDLE_NAME);
    if app_dir.exists() {
        fs::remove_dir_all(&app_dir)?;
    }
    let macos_dir = app_dir.join("Contents").join("MacOS");
    let res_dir = app_dir.join("Contents").join("Resources");
    fs::create_dir_all(&macos_dir)?;
    fs::create_dir_all(&res_dir)?;

    let dst_gui = macos_dir.join("teamproxy-gui");
    let dst_cli = macos_dir.join("teamproxy");
    fs::copy(&gui_bin, &dst_gui)?;
    fs::copy(&cli_bin, &dst_cli)?;
    fs::copy(
        assets_dir(&root).join("AppIcon.icns"),
        res_dir.join("AppIcon.icns"),
    )?;

    let info_plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>ko</string>
  <key>CFBundleDisplayName</key>
  <string>TeamProxy</string>
  <key>CFBundleExecutable</key>
  <string>teamproxy-gui</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundleIdentifier</key>
  <string>com.suyalabs.teamproxy</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>TeamProxy</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>{VERSION}</string>
  <key>CFBundleVersion</key>
  <string>{VERSION}</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key>
  <true/>
</dict>
</plist>
"#
    );
    fs::write(app_dir.join("Contents").join("Info.plist"), info_plist)?;
    println!("[xtask] macOS 앱 번들 조립 완료: {}", app_dir.display());

    // Codesign inner binaries -> app bundle -> verify deep strict
    if let Some(ref env_map) = asc {
        if sign {
            let identity = env_map.get("APPLE_SIGNING_IDENTITY").unwrap();
            for item in [&dst_cli, &dst_gui, &app_dir] {
                run_checked(
                    Command::new("codesign").args([
                        "--force",
                        "--options",
                        "runtime",
                        "--timestamp",
                        "--sign",
                        identity,
                        &item.to_string_lossy(),
                    ]),
                    &format!("codesign ({})", item.display()),
                )?;
            }
            let verify_out = run_checked(
                Command::new("codesign").args([
                    "--verify",
                    "--deep",
                    "--strict",
                    "--verbose=2",
                    &app_dir.to_string_lossy(),
                ]),
                "codesign --verify --deep --strict",
            )?;
            println!("[xtask] codesign 검증 통과:\n{}", verify_out.trim());
        }
    }

    // Build DMG staging folder with TeamProxy.app + /Applications symlink
    let arch_label = match target {
        Some(t) if t.starts_with("x86_64") => "x64",
        Some(t) if t.starts_with("aarch64") => "arm64",
        _ => match std::env::consts::ARCH {
            "aarch64" => "arm64",
            "x86_64" => "x64",
            other => other,
        },
    };
    let dmg_path = dist.join(format!("TeamProxy-{VERSION}-macos-{arch_label}.dmg"));
    if dmg_path.exists() {
        fs::remove_file(&dmg_path)?;
    }

    // Older builds staged into an indexable `dist/.dmg-stage`; drop any leftover so Spotlight forgets it.
    let _ = fs::remove_dir_all(dist.join(LEGACY_DMG_STAGE_DIR_NAME));
    {
        // The guard removes `.dmg-stage.noindex` on every exit path, including `?` errors below.
        let stage = StageDirGuard::create(dmg_stage_dir(&dist))?;
        // Preserve code signature & permissions when copying .app bundle via `ditto`
        run_checked(
            Command::new("ditto").args([
                app_dir.as_os_str(),
                stage.path().join(APP_BUNDLE_NAME).as_os_str(),
            ]),
            "ditto TeamProxy.app",
        )?;
        teamproxy_platform::create_multicall_link(
            Path::new("/Applications"),
            stage.path(),
            "Applications",
        )?;

        run_checked(
            Command::new("hdiutil").args([
                "create",
                "-volname",
                "TeamProxy",
                "-srcfolder",
                &stage.path().to_string_lossy(),
                "-ov",
                "-format",
                "UDZO",
                &dmg_path.to_string_lossy(),
            ]),
            "hdiutil create DMG",
        )?;
    }
    println!("[xtask] DMG 생성 완료: {}", dmg_path.display());
    // The DMG now carries the app; a leftover `dist/TeamProxy.app` would show up next to
    // `/Applications/TeamProxy.app` in Spotlight / Launchpad, so unregister and delete it.
    discard_local_app_bundle(&app_dir);

    if let Some(ref env_map) = asc {
        if sign {
            let identity = env_map.get("APPLE_SIGNING_IDENTITY").unwrap();
            run_checked(
                Command::new("codesign").args([
                    "--force",
                    "--timestamp",
                    "--sign",
                    identity,
                    &dmg_path.to_string_lossy(),
                ]),
                "codesign DMG",
            )?;
            println!("[xtask] DMG 서명 완료");
        }
        if notarize {
            let key_id = env_map
                .get("ASC_KEY_ID")
                .ok_or_else(|| anyhow!("asc.env에 ASC_KEY_ID가 없습니다."))?;
            let issuer_id = env_map
                .get("ASC_ISSUER_ID")
                .ok_or_else(|| anyhow!("asc.env에 ASC_ISSUER_ID가 없습니다."))?;
            let key_path_raw = env_map
                .get("ASC_KEY_PATH")
                .ok_or_else(|| anyhow!("asc.env에 ASC_KEY_PATH가 없습니다."))?;
            let key_path = teamproxy_platform::expand_tilde(key_path_raw);
            if !key_path.is_file() {
                bail!("ASC p8 키 파일을 찾지 못했습니다: {}", key_path.display());
            }

            println!("[xtask] Apple notarytool 공증 제출 중 (완료까지 대기)...");
            let notary_out = run_checked(
                Command::new("xcrun").args([
                    "notarytool",
                    "submit",
                    &dmg_path.to_string_lossy(),
                    "--key",
                    &key_path.to_string_lossy(),
                    "--key-id",
                    key_id,
                    "--issuer",
                    issuer_id,
                    "--wait",
                ]),
                "xcrun notarytool submit",
            )?;
            println!("[xtask] notarytool 결과:\n{}", notary_out.trim());

            let staple_out = run_checked(
                Command::new("xcrun").args(["stapler", "staple", &dmg_path.to_string_lossy()]),
                "xcrun stapler staple",
            )?;
            println!("[xtask] stapler staple 결과:\n{}", staple_out.trim());

            let validate_out = run_checked(
                Command::new("xcrun").args(["stapler", "validate", &dmg_path.to_string_lossy()]),
                "xcrun stapler validate",
            )?;
            println!("[xtask] stapler validate 결과:\n{}", validate_out.trim());

            let spctl_out = run_checked(
                Command::new("spctl").args([
                    "--assess",
                    "--type",
                    "open",
                    "--context",
                    "context:primary-signature",
                    "-v",
                    &dmg_path.to_string_lossy(),
                ]),
                "spctl --assess DMG",
            )?;
            println!("[xtask] spctl Gatekeeper 검증 통과:\n{}", spctl_out.trim());
        }
    }

    generate_checksums(&dist)?;
    Ok(())
}

/// Staple & Gatekeeper-validate an already notarized macOS DMG (`dist/TeamProxy-<ver>-macos-<arch>.dmg`).
pub fn staple_macos(dmg_override: Option<&str>) -> Result<()> {
    if teamproxy_platform::platform_name() != "macos" {
        bail!("staple-macos는 macOS 호스트에서만 실행할 수 있습니다.");
    }
    let root = workspace_root();
    let arch_label = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    };
    let dmg_path = match dmg_override {
        Some(p) => PathBuf::from(p),
        None => root
            .join("dist")
            .join(format!("TeamProxy-{VERSION}-macos-{arch_label}.dmg")),
    };
    if !dmg_path.is_file() {
        bail!("DMG 파일을 찾지 못했습니다: {}", dmg_path.display());
    }
    let staple_out = run_checked(
        Command::new("xcrun").args(["stapler", "staple", &dmg_path.to_string_lossy()]),
        "xcrun stapler staple",
    )?;
    println!("[xtask] stapler staple:\n{}", staple_out.trim());
    let validate_out = run_checked(
        Command::new("xcrun").args(["stapler", "validate", &dmg_path.to_string_lossy()]),
        "xcrun stapler validate",
    )?;
    println!("[xtask] stapler validate:\n{}", validate_out.trim());
    let spctl_out = run_checked(
        Command::new("spctl").args([
            "--assess",
            "--type",
            "open",
            "--context",
            "context:primary-signature",
            "-v",
            &dmg_path.to_string_lossy(),
        ]),
        "spctl --assess DMG",
    )?;
    println!("[xtask] spctl Gatekeeper 검증 통과:\n{}", spctl_out.trim());
    if let Some(parent) = dmg_path.parent() {
        generate_checksums(parent)?;
    }
    Ok(())
}

fn readme_release_txt() -> String {
    format!(
        "TeamProxy v{VERSION} (100% Pure Rust)\r\n\
         ========================================\r\n\
         1. Run `teamproxy-gui` to open the desktop dashboard.\r\n\
         2. Enable '항상 켜두기 (자동 실행)' in the sidebar to register login autostart,\r\n\
            install all 6 CLI aliases (teamclaude, teamcodex, teamagy, teamgrok, teambuild, teamgateway),\r\n\
            and keep active pool proxies running in the system tray.\r\n\
         3. Or use the CLI directly: `teamproxy --help`, `teamproxy install`.\r\n"
    )
}

pub fn package_windows(target: Option<&str>) -> Result<()> {
    let root = workspace_root();
    ensure_icons_exist(&root)?;
    let rel_dir = build_release_bins(&root, target)?;
    let gui_bin = rel_dir.join("teamproxy-gui.exe");
    let cli_bin = rel_dir.join("teamproxy.exe");
    if !gui_bin.is_file() || !cli_bin.is_file() {
        bail!("Windows 릴리스 바이너리를 찾지 못했습니다: {}", rel_dir.display());
    }

    let dist = root.join("dist");
    fs::create_dir_all(&dist)?;
    let zip_path = dist.join(format!("TeamProxy-{VERSION}-windows-x64.zip"));
    let file = File::create(&zip_path)?;
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    for (name, path) in [("teamproxy-gui.exe", &gui_bin), ("teamproxy.exe", &cli_bin)] {
        zip.start_file(name, opts)?;
        let mut f = File::open(path)?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        zip.write_all(&buf)?;
    }
    zip.start_file("README.txt", opts)?;
    zip.write_all(readme_release_txt().as_bytes())?;
    zip.finish()?;

    println!("[xtask] Windows ZIP 패키징 완료: {}", zip_path.display());
    generate_checksums(&dist)?;
    Ok(())
}

pub fn package_linux(target: Option<&str>) -> Result<()> {
    let root = workspace_root();
    ensure_icons_exist(&root)?;
    let rel_dir = build_release_bins(&root, target)?;
    let gui_bin = rel_dir.join("teamproxy-gui");
    let cli_bin = rel_dir.join("teamproxy");
    if !gui_bin.is_file() || !cli_bin.is_file() {
        bail!("Linux 릴리스 바이너리를 찾지 못했습니다: {}", rel_dir.display());
    }

    let dist = root.join("dist");
    fs::create_dir_all(&dist)?;
    let tgz_path = dist.join(format!("TeamProxy-{VERSION}-linux-x64.tar.gz"));
    let file = File::create(&tgz_path)?;
    let enc = GzEncoder::new(file, Compression::default());
    let mut tar_builder = tar::Builder::new(enc);

    tar_builder.append_path_with_name(&gui_bin, "teamproxy-gui")?;
    tar_builder.append_path_with_name(&cli_bin, "teamproxy")?;

    let readme = readme_release_txt().replace("\r\n", "\n");
    let mut header = tar::Header::new_gnu();
    header.set_size(readme.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar_builder.append_data(&mut header, "README.txt", readme.as_bytes())?;

    let enc = tar_builder.into_inner()?;
    enc.finish()?;

    println!("[xtask] Linux tar.gz 패키징 완료: {}", tgz_path.display());
    generate_checksums(&dist)?;
    Ok(())
}

fn is_release_archive(name: &str) -> bool {
    name.ends_with(".dmg") || name.ends_with(".zip") || name.ends_with(".tar.gz")
}

fn sha256_file_hex(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("파일 열기 실패: {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Generate standard sorted `SHA256SUMS.txt` (`<64-hex>  <filename>`) for all release archives
/// (`.dmg`, `.zip`, `.tar.gz`) in `dir`.
pub fn generate_checksums(dir: &Path) -> Result<PathBuf> {
    if !dir.is_dir() {
        bail!("체크섬 대상 디렉터리가 존재하지 않습니다: {}", dir.display());
    }
    let mut archives: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if is_release_archive(&name) {
            archives.push((name, path));
        }
    }
    archives.sort_by(|a, b| a.0.cmp(&b.0));

    let mut content = String::new();
    for (name, path) in &archives {
        let digest = sha256_file_hex(path)?;
        content.push_str(&format!("{digest}  {name}\n"));
    }

    let out_path = dir.join("SHA256SUMS.txt");
    fs::write(&out_path, content.as_bytes())
        .with_context(|| format!("SHA256SUMS.txt 쓰기 실패: {}", out_path.display()))?;
    println!(
        "[xtask] SHA256SUMS.txt 생성 완료 ({}개 아카이브): {}",
        archives.len(),
        out_path.display()
    );
    Ok(out_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        /// Paths the cfg(test) `unregister_from_launch_services` stub was asked to unregister.
        pub(super) static UNREGISTERED: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    }

    fn take_unregistered() -> Vec<PathBuf> {
        UNREGISTERED.with(|calls| std::mem::take(&mut *calls.borrow_mut()))
    }

    fn fresh_tmp(tag: &str) -> PathBuf {
        let tmp = std::env::temp_dir().join(format!("xtask-{tag}-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        tmp
    }

    fn fake_app_bundle(dir: &Path) {
        let macos = dir.join("Contents").join("MacOS");
        fs::create_dir_all(&macos).unwrap();
        fs::write(macos.join("teamproxy-gui"), b"bin").unwrap();
        fs::write(dir.join("Contents").join("Info.plist"), b"plist").unwrap();
    }

    #[test]
    fn dmg_stage_dir_is_excluded_from_spotlight() {
        let dist = Path::new("/tmp/dist");
        let stage = dmg_stage_dir(dist);
        assert_eq!(stage, dist.join(".dmg-stage.noindex"));
        assert!(stage.file_name().unwrap().to_string_lossy().ends_with(".noindex"));
        assert_ne!(stage, dist.join(LEGACY_DMG_STAGE_DIR_NAME));
    }

    #[test]
    fn stage_guard_recreates_empty_dir_and_cleans_up_on_drop() {
        let dist = fresh_tmp("stage-guard");
        let stage_path = dmg_stage_dir(&dist);
        fs::create_dir_all(stage_path.join("stale")).unwrap();
        take_unregistered();
        {
            let stage = StageDirGuard::create(stage_path.clone()).unwrap();
            assert!(stage.path().is_dir());
            assert!(!stage.path().join("stale").exists(), "이전 스테이징 잔여물이 비워져야 함");
            fake_app_bundle(&stage.path().join(APP_BUNDLE_NAME));
        }
        assert!(!stage_path.exists(), "drop 시 스테이징 폴더가 지워져야 함");
        assert_eq!(take_unregistered(), vec![stage_path.join(APP_BUNDLE_NAME)]);
        let _ = fs::remove_dir_all(&dist);
    }

    #[test]
    fn stage_guard_cleans_up_when_a_later_step_fails() {
        fn staged_then_fail(stage_path: PathBuf) -> Result<()> {
            let stage = StageDirGuard::create(stage_path)?;
            fake_app_bundle(&stage.path().join(APP_BUNDLE_NAME));
            bail!("hdiutil create DMG 실패 (모의)");
        }
        let dist = fresh_tmp("stage-guard-err");
        let stage_path = dmg_stage_dir(&dist);
        assert!(staged_then_fail(stage_path.clone()).is_err());
        assert!(!stage_path.exists(), "오류 경로에서도 스테이징 폴더가 지워져야 함");
        let _ = fs::remove_dir_all(&dist);
    }

    #[test]
    fn discard_local_app_bundle_unregisters_then_deletes_and_keeps_dmg() {
        let dist = fresh_tmp("discard-app");
        let app = dist.join(APP_BUNDLE_NAME);
        fake_app_bundle(&app);
        let dmg = dist.join("TeamProxy-2.0.0-macos-arm64.dmg");
        fs::write(&dmg, b"dmg").unwrap();
        take_unregistered();

        discard_local_app_bundle(&app);
        assert!(!app.exists(), "dist/TeamProxy.app이 지워져야 함");
        assert!(dmg.is_file(), "DMG는 남아야 함");
        assert_eq!(take_unregistered(), vec![app.clone()]);

        // Second call (already gone) must not panic or error.
        discard_local_app_bundle(&app);
        assert!(!app.exists());
        let _ = fs::remove_dir_all(&dist);
    }

    #[test]
    fn signing_identity_guard_blocks_selvi_and_requires_suyalabs() {
        assert!(validate_suyalabs_identity(
            "Developer ID Application: Hyeongsu Kim (9LNWS9X5P2)"
        )
        .is_ok());
        assert!(validate_suyalabs_identity(
            "Developer ID Application: Hanul Choi (22SPZTUMWM)"
        )
        .is_err());
        assert!(validate_suyalabs_identity("Developer ID Application: Unknown (ZZZZZZZZZZ)").is_err());
    }

    #[test]
    fn generates_sorted_standard_sha256sums_for_release_archives_only() {
        let tmp = std::env::temp_dir().join(format!("xtask-sha256-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        fs::write(tmp.join("TeamProxy-2.0.0-windows-x64.zip"), b"win-zip-bytes").unwrap();
        fs::write(tmp.join("TeamProxy-2.0.0-macos-arm64.dmg"), b"mac-dmg-bytes").unwrap();
        fs::write(tmp.join("TeamProxy-2.0.0-linux-x64.tar.gz"), b"lin-tgz-bytes").unwrap();
        fs::write(tmp.join("README.txt"), b"ignored-non-archive").unwrap();

        let sums_path = generate_checksums(&tmp).unwrap();
        assert_eq!(sums_path, tmp.join("SHA256SUMS.txt"));

        let text = fs::read_to_string(&sums_path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);

        let expected_lin = hex::encode(Sha256::digest(b"lin-tgz-bytes"));
        let expected_mac = hex::encode(Sha256::digest(b"mac-dmg-bytes"));
        let expected_win = hex::encode(Sha256::digest(b"win-zip-bytes"));

        assert_eq!(lines[0], format!("{expected_lin}  TeamProxy-2.0.0-linux-x64.tar.gz"));
        assert_eq!(lines[1], format!("{expected_mac}  TeamProxy-2.0.0-macos-arm64.dmg"));
        assert_eq!(lines[2], format!("{expected_win}  TeamProxy-2.0.0-windows-x64.zip"));
        assert!(!text.contains("README.txt"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
