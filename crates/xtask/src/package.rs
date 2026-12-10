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

/// File name prefix of every release archive of this version (`TeamProxy-<ver>-…`).
fn release_prefix() -> String {
    format!("TeamProxy-{VERSION}-")
}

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

/// Icon assets every package needs (macOS bundle, Linux/GUI window, Windows exe, tray) — the
/// names `icons::generate_all_icons` writes, so a regenerated set always satisfies this check.
const REQUIRED_ICONS: [&str; 4] = [
    icons::APP_ICNS,
    icons::WINDOW_PNG,
    icons::WINDOWS_ICO,
    icons::TRAY_PNG,
];

fn missing_icons(dir: &Path) -> Vec<&'static str> {
    REQUIRED_ICONS
        .into_iter()
        .filter(|name| !dir.join(name).is_file())
        .collect()
}

fn ensure_icons_exist(root: &Path) -> Result<()> {
    let dir = assets_dir(root);
    if !missing_icons(&dir).is_empty() {
        icons::generate_all_icons(&dir)?;
    }
    let still_missing = missing_icons(&dir);
    if !still_missing.is_empty() {
        bail!("아이콘 생성 후에도 없는 파일: {}", still_missing.join(", "));
    }
    Ok(())
}

/// Release archive architecture label from a target triple (`x86_64-…` → `x64`, `aarch64-…` → `arm64`),
/// or from the host when no `--target` is given.
fn arch_label(target: Option<&str>) -> String {
    let arch = match target {
        Some(t) => t.split('-').next().unwrap_or(t),
        None => std::env::consts::ARCH,
    };
    match arch {
        "x86_64" => "x64".to_string(),
        "aarch64" => "arm64".to_string(),
        other => other.to_string(),
    }
}

/// Final result of `xcrun notarytool submit --wait --output-format json`.
#[derive(Debug, PartialEq, Eq)]
struct NotaryOutcome {
    id: String,
    status: String,
    message: String,
}

/// Parse notarytool's JSON and require `status == "Accepted"`; `Invalid`/`Rejected`/`In Progress`
/// (timeout) all fail so stapling never runs on an un-notarized DMG.
fn parse_notary_submit(json: &str) -> Result<NotaryOutcome> {
    // notarytool may print progress lines before the JSON object.
    let start = json
        .find('{')
        .ok_or_else(|| anyhow!("notarytool 출력에 JSON이 없습니다: {}", json.trim()))?;
    let value: serde_json::Value = serde_json::from_str(json[start..].trim())
        .with_context(|| format!("notarytool JSON 파싱 실패: {}", json.trim()))?;
    let field = |k: &str| {
        value
            .get(k)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let outcome = NotaryOutcome {
        id: field("id"),
        status: field("status"),
        message: field("message"),
    };
    if outcome.status != "Accepted" {
        bail!(
            "Apple 공증 실패: status={:?} id={} message={:?} — 상세: xcrun notarytool log {} --key … --key-id … --issuer …",
            outcome.status,
            outcome.id,
            outcome.message,
            outcome.id
        );
    }
    Ok(outcome)
}

/// Executable file suffix for a target triple (`.exe` for Windows), or the host's without one.
fn exe_suffix(target: Option<&str>) -> &'static str {
    match target {
        Some(t) if t.contains("-windows") => ".exe",
        Some(_) => "",
        None => std::env::consts::EXE_SUFFIX,
    }
}

/// Where `cargo build --release [--target t]` puts binary `bin_name`.
fn release_bin_path(root: &Path, bin_name: &str, target: Option<&str>) -> PathBuf {
    let dir = match target {
        Some(t) => root.join("target").join(t).join("release"),
        None => root.join("target").join("release"),
    };
    dir.join(format!("{bin_name}{}", exe_suffix(target)))
}

/// `cargo build --release --bin <bin_name> [--target <triple>]`, returning the built binary.
/// One binary per call, so the CLI and the GUI can be built for different targets
/// (e.g. a static musl CLI next to a host-glibc GUI).
fn build_release_bin(root: &Path, bin_name: &str, target: Option<&str>) -> Result<PathBuf> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args(["build", "--release", "--bin", bin_name]);
    if let Some(t) = target {
        cmd.args(["--target", t]);
    }
    let status = cmd
        .status()
        .with_context(|| format!("cargo build --release --bin {bin_name} 실행 실패"))?;
    if !status.success() {
        bail!(
            "cargo build --release --bin {bin_name}{} 실패 (exit {:?})",
            target.map(|t| format!(" --target {t}")).unwrap_or_default(),
            status.code()
        );
    }
    let path = release_bin_path(root, bin_name, target);
    if !path.is_file() {
        bail!("릴리스 바이너리를 찾지 못했습니다: {}", path.display());
    }
    Ok(path)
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

/// How `notarytool` authenticates.
#[derive(Debug, Clone, PartialEq, Eq)]
enum NotaryAuth {
    /// `ASC_KEYCHAIN_PROFILE`: credentials stored with `notarytool store-credentials` (preferred).
    KeychainProfile(String),
    /// App Store Connect API key (`ASC_KEY_ID` / `ASC_ISSUER_ID` / `ASC_KEY_PATH`).
    ApiKey {
        key_id: String,
        issuer_id: String,
        key_path: PathBuf,
    },
}

impl NotaryAuth {
    /// `notarytool submit` authentication arguments.
    fn args(&self) -> Vec<String> {
        match self {
            NotaryAuth::KeychainProfile(profile) => {
                vec!["--keychain-profile".into(), profile.clone()]
            }
            NotaryAuth::ApiKey {
                key_id,
                issuer_id,
                key_path,
            } => vec![
                "--key".into(),
                key_path.to_string_lossy().into_owned(),
                "--key-id".into(),
                key_id.clone(),
                "--issuer".into(),
                issuer_id.clone(),
            ],
        }
    }
}

/// Everything signing (and, with `--notarize`, notarizing) needs, validated up front from
/// `asc.env` — before any build — so a missing value fails in seconds, not after a release build.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SigningConfig {
    identity: String,
    notary: Option<NotaryAuth>,
}

impl SigningConfig {
    fn from_env(
        env: &HashMap<String, String>,
        notarize: bool,
        file_exists: impl Fn(&Path) -> bool,
    ) -> Result<Self> {
        let get = |k: &str| env.get(k).map(|v| v.trim()).filter(|v| !v.is_empty());
        let identity = get("APPLE_SIGNING_IDENTITY")
            .ok_or_else(|| anyhow!("asc.env에 APPLE_SIGNING_IDENTITY가 없습니다."))?
            .to_string();
        validate_suyalabs_identity(&identity)?;
        let notary = if !notarize {
            None
        } else if let Some(profile) = get("ASC_KEYCHAIN_PROFILE") {
            Some(NotaryAuth::KeychainProfile(profile.to_string()))
        } else {
            let missing: Vec<&str> = ["ASC_KEY_ID", "ASC_ISSUER_ID", "ASC_KEY_PATH"]
                .into_iter()
                .filter(|k| get(k).is_none())
                .collect();
            if !missing.is_empty() {
                bail!(
                    "공증(--notarize)에 필요한 값이 asc.env에 없습니다: {} (또는 ASC_KEYCHAIN_PROFILE)",
                    missing.join(", ")
                );
            }
            let key_path = teamproxy_platform::expand_tilde(get("ASC_KEY_PATH").unwrap_or_default());
            if !file_exists(&key_path) {
                bail!("ASC p8 키 파일을 찾지 못했습니다: {}", key_path.display());
            }
            Some(NotaryAuth::ApiKey {
                key_id: get("ASC_KEY_ID").unwrap_or_default().to_string(),
                issuer_id: get("ASC_ISSUER_ID").unwrap_or_default().to_string(),
                key_path,
            })
        };
        Ok(Self { identity, notary })
    }
}

/// Check `codesign -dv --verbose=4` output of a signed item: it must name SuyaLabs' team
/// (`TeamIdentifier=9LNWS9X5P2`, on every such line) and must not mention Selvi's team anywhere.
/// An ad-hoc signature has `TeamIdentifier=not set` and fails too.
fn verify_team_identifier(details: &str) -> Result<()> {
    if details.contains(FORBIDDEN_SELVI_TEAM) {
        bail!("보안 차단: 서명 결과에 셀비 팀 ID({FORBIDDEN_SELVI_TEAM})가 있습니다.");
    }
    let teams: Vec<&str> = details
        .lines()
        .filter_map(|l| l.trim().strip_prefix("TeamIdentifier="))
        .map(str::trim)
        .collect();
    if teams.is_empty() {
        bail!("서명 결과에 TeamIdentifier가 없습니다.");
    }
    if let Some(other) = teams.iter().find(|t| **t != SUYALABS_REQUIRED_TEAM) {
        bail!(
            "보안 차단: 서명 TeamIdentifier={other} — 수야랩스 팀 ID({SUYALABS_REQUIRED_TEAM})여야 합니다."
        );
    }
    Ok(())
}

/// Read back the signature of `item` and run [`verify_team_identifier`] on it (codesign prints
/// the details on stderr).
fn verify_signed_team(item: &Path) -> Result<()> {
    let out = Command::new("codesign")
        .args(["-dv", "--verbose=4"])
        .arg(item)
        .output()
        .with_context(|| format!("codesign -dv 실행 실패 ({})", item.display()))?;
    let details = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() {
        bail!(
            "codesign -dv 실패 ({}, exit {:?}): {}",
            item.display(),
            out.status.code(),
            details.trim()
        );
    }
    verify_team_identifier(&details)
        .with_context(|| format!("서명 사후 검증 실패: {}", item.display()))?;
    println!(
        "[xtask] 서명 팀 확인 (TeamIdentifier={SUYALABS_REQUIRED_TEAM}): {}",
        item.display()
    );
    Ok(())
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

/// The locally assembled `dist/TeamProxy.app`. Dropping it (after the DMG is built, or on any error
/// on the way) unregisters it from LaunchServices and deletes it, so no stray copy ever shows up
/// next to `/Applications/TeamProxy.app` in Spotlight / Launchpad.
struct LocalAppBundleGuard {
    dir: PathBuf,
}

impl Drop for LocalAppBundleGuard {
    fn drop(&mut self) {
        discard_local_app_bundle(&self.dir);
    }
}

pub fn package_macos(sign: bool, notarize: bool, target: Option<&str>) -> Result<()> {
    if teamproxy_platform::platform_name() != "macos" {
        bail!("package-macos는 macOS 호스트에서만 실행할 수 있습니다.");
    }
    // Apple only notarizes signed code, so `--notarize` always signs.
    let sign = sign || notarize;
    let root = workspace_root();
    ensure_icons_exist(&root)?;

    // Fail fast: every signing/notarization value is checked before the (long) release build.
    let signing = if sign {
        Some(SigningConfig::from_env(
            &load_suyalabs_asc_env()?,
            notarize,
            Path::is_file,
        )?)
    } else {
        None
    };

    let gui_bin = build_release_bin(&root, "teamproxy-gui", target)?;
    let cli_bin = build_release_bin(&root, "teamproxy", target)?;

    let dist = root.join("dist");
    fs::create_dir_all(&dist)?;
    let app_dir = dist.join(APP_BUNDLE_NAME);
    if app_dir.exists() {
        fs::remove_dir_all(&app_dir)?;
    }
    let app_guard = LocalAppBundleGuard {
        dir: app_dir.clone(),
    };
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

    // Codesign inner binaries -> app bundle -> verify deep strict, each checked for SuyaLabs' team.
    if let Some(ref signing) = signing {
        for item in [&dst_cli, &dst_gui, &app_dir] {
            run_checked(
                Command::new("codesign").args([
                    "--force",
                    "--options",
                    "runtime",
                    "--timestamp",
                    "--sign",
                    &signing.identity,
                    &item.to_string_lossy(),
                ]),
                &format!("codesign ({})", item.display()),
            )?;
            verify_signed_team(item)?;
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

    // Build DMG staging folder with TeamProxy.app + /Applications symlink
    let arch = arch_label(target);
    let dmg_path = dist.join(format!("TeamProxy-{VERSION}-macos-{arch}.dmg"));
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
    // The DMG now carries the app: unregister and delete `dist/TeamProxy.app` right away.
    drop(app_guard);

    if let Some(ref signing) = signing {
        run_checked(
            Command::new("codesign").args([
                "--force",
                "--timestamp",
                "--sign",
                &signing.identity,
                &dmg_path.to_string_lossy(),
            ]),
            "codesign DMG",
        )?;
        verify_signed_team(&dmg_path)?;
        println!("[xtask] DMG 서명 완료");
        if let Some(ref auth) = signing.notary {
            println!("[xtask] Apple notarytool 공증 제출 중 (완료까지 대기)...");
            let notary_out = run_checked(
                Command::new("xcrun")
                    .args(["notarytool", "submit"])
                    .arg(&dmg_path)
                    .args(auth.args())
                    .args(["--wait", "--output-format", "json"]),
                "xcrun notarytool submit",
            )?;
            let notary = parse_notary_submit(&notary_out)?;
            println!(
                "[xtask] notarytool 공증 승인: id={} status={} ({})",
                notary.id, notary.status, notary.message
            );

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
    let dmg_path = match dmg_override {
        Some(p) => PathBuf::from(p),
        None => root
            .join("dist")
            .join(format!("TeamProxy-{VERSION}-macos-{}.dmg", arch_label(None))),
    };
    if !dmg_path.is_file() {
        bail!("DMG 파일을 찾지 못했습니다: {}", dmg_path.display());
    }
    // Never staple/publish a DMG signed by anyone but SuyaLabs.
    verify_signed_team(&dmg_path)?;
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

fn readme_cli_txt() -> String {
    format!(
        "TeamProxy CLI v{VERSION} (100% Pure Rust, no desktop GUI)\n\
         ========================================\n\
         1. Put `teamproxy` on PATH (e.g. ~/.local/bin) and run `teamproxy --help`.\n\
         2. `teamproxy install` registers the user services and the CLI aliases\n\
            (teamclaude, teamcodex, teamagy, teamgrok, teambuild, teamgateway).\n"
    )
}

pub fn package_windows(target: Option<&str>) -> Result<()> {
    let root = workspace_root();
    ensure_icons_exist(&root)?;
    if let Some(t) = target.filter(|t| !t.contains("-windows")) {
        bail!("package-windows에는 Windows 타깃만 쓸 수 있습니다: {t}");
    }
    let gui_bin = build_release_bin(&root, "teamproxy-gui", target)?;
    let cli_bin = build_release_bin(&root, "teamproxy", target)?;

    let dist = root.join("dist");
    fs::create_dir_all(&dist)?;
    let zip_path = dist.join(format!("TeamProxy-{VERSION}-windows-{}.zip", arch_label(target)));
    write_archive_atomically(&zip_path, |file| {
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        for (name, path) in [("teamproxy-gui.exe", &gui_bin), ("teamproxy.exe", &cli_bin)] {
            zip.start_file(name, opts)?;
            // Stream the binary instead of loading it whole into memory.
            let mut f = File::open(path).with_context(|| format!("파일 열기 실패: {}", path.display()))?;
            std::io::copy(&mut f, &mut zip)?;
        }
        zip.start_file("README.txt", opts)?;
        zip.write_all(readme_release_txt().as_bytes())?;
        Ok(zip.finish()?)
    })?;

    println!("[xtask] Windows ZIP 패키징 완료: {}", zip_path.display());
    generate_checksums(&dist)?;
    Ok(())
}

/// What `package-linux` builds: the GUI (unless `--cli-only`) for `--target` (host when absent),
/// the CLI for `--cli-target` (else `--target`), and the archive name. Pure, so names are tested.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LinuxPackagePlan {
    /// `Some(target)` = include the GUI built for `target` (`None` inside = host).
    gui: Option<Option<String>>,
    cli_target: Option<String>,
    archive: String,
}

///
/// `host_os` is the building host (`std::env::consts::OS`): a binary built without a target is a
/// host binary, so on a non-Linux host every packaged binary needs an explicit Linux target —
/// otherwise a Mach-O/PE file would ship under a `linux` archive name.
fn plan_linux_package(
    target: Option<&str>,
    cli_only: bool,
    cli_target: Option<&str>,
    host_os: &str,
) -> Result<LinuxPackagePlan> {
    for t in [target, cli_target].into_iter().flatten() {
        if !t.contains("-linux") {
            bail!("package-linux에는 Linux 타깃만 쓸 수 있습니다: {t}");
        }
    }
    let cli = cli_target.or(target);
    if host_os != "linux" {
        if cli.is_none() {
            bail!(
                "package-linux: 이 호스트({host_os})에서는 CLI가 호스트용으로 빌드됩니다 — \
                 --cli-target 또는 --target으로 Linux 타깃을 지정하세요 \
                 (예: --cli-target x86_64-unknown-linux-musl)"
            );
        }
        if !cli_only && target.is_none() {
            bail!(
                "package-linux: 이 호스트({host_os})에서는 GUI가 호스트용으로 빌드됩니다 — \
                 --target으로 Linux 타깃을 지정하거나 --cli-only를 쓰세요"
            );
        }
    }
    let archive = if cli_only {
        // `-musl`: a static CLI that runs on any glibc (e.g. Ubuntu 22.04 / GLIBC 2.35).
        let libc = if cli.is_some_and(|t| t.contains("musl")) { "-musl" } else { "" };
        format!("{}linux-{}{libc}-cli.tar.gz", release_prefix(), arch_label(cli))
    } else {
        format!("{}linux-{}.tar.gz", release_prefix(), arch_label(target))
    };
    Ok(LinuxPackagePlan {
        gui: (!cli_only).then(|| target.map(str::to_string)),
        cli_target: cli.map(str::to_string),
        archive,
    })
}

fn append_text(tar_builder: &mut tar::Builder<GzEncoder<File>>, name: &str, text: &str) -> Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(text.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar_builder.append_data(&mut header, name, text.as_bytes())?;
    Ok(())
}

pub fn package_linux(
    target: Option<&str>,
    cli_only: bool,
    cli_target: Option<&str>,
    host_os: &str,
) -> Result<()> {
    let plan = plan_linux_package(target, cli_only, cli_target, host_os)?;
    let root = workspace_root();
    let gui_bin = match &plan.gui {
        Some(gui_target) => {
            ensure_icons_exist(&root)?;
            Some(build_release_bin(&root, "teamproxy-gui", gui_target.as_deref())?)
        }
        None => None,
    };
    let cli_bin = build_release_bin(&root, "teamproxy", plan.cli_target.as_deref())?;

    let dist = root.join("dist");
    fs::create_dir_all(&dist)?;
    let tgz_path = dist.join(&plan.archive);
    write_archive_atomically(&tgz_path, |file| {
        let enc = GzEncoder::new(file, Compression::default());
        let mut tar_builder = tar::Builder::new(enc);

        if let Some(gui_bin) = &gui_bin {
            tar_builder.append_path_with_name(gui_bin, "teamproxy-gui")?;
        }
        tar_builder.append_path_with_name(&cli_bin, "teamproxy")?;
        let readme = if gui_bin.is_some() {
            readme_release_txt().replace("\r\n", "\n")
        } else {
            readme_cli_txt()
        };
        append_text(&mut tar_builder, "README.txt", &readme)?;

        Ok(tar_builder.into_inner()?.finish()?)
    })?;

    println!("[xtask] Linux tar.gz 패키징 완료: {}", tgz_path.display());
    generate_checksums(&dist)?;
    Ok(())
}

/// Where [`write_archive_atomically`] builds `archive` before it is complete: the same name plus
/// `.tmp`, which [`is_current_release_archive`] never matches, so a half-written archive is never
/// checksummed.
fn archive_temp_path(archive: &Path) -> PathBuf {
    let mut name = archive.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    archive.with_file_name(name)
}

/// Build a release archive in its `.tmp` file and move it to `archive` only after `write` finished
/// it (and it is flushed to disk). On any failure the temp file is removed and an existing
/// `archive` from an earlier run is left as it was — never replaced by a truncated one.
fn write_archive_atomically(archive: &Path, write: impl FnOnce(File) -> Result<File>) -> Result<()> {
    let tmp = archive_temp_path(archive);
    let result = (|| {
        let file = File::create(&tmp).with_context(|| format!("임시 아카이브 만들기 실패: {}", tmp.display()))?;
        write(file)?.sync_all()?;
        fs::rename(&tmp, archive)
            .with_context(|| format!("아카이브 이름 바꾸기 실패: {} → {}", tmp.display(), archive.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// A release archive of the current version (`TeamProxy-<ver>-….{dmg,zip,tar.gz}`); archives
/// of older versions left in `dist/` are not part of this release's checksums.
fn is_current_release_archive(name: &str) -> bool {
    name.starts_with(&release_prefix())
        && (name.ends_with(".dmg") || name.ends_with(".zip") || name.ends_with(".tar.gz"))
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

/// Generate standard sorted `SHA256SUMS.txt` (`<64-hex>  <filename>`) for this version's release
/// archives (`TeamProxy-<ver>-*.{dmg,zip,tar.gz}`) in `dir`, written atomically (temp file +
/// rename) so a reader never sees a half-written list.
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
        if is_current_release_archive(&name) {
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
    teamproxy_platform::write_atomic_file(&out_path, content.as_bytes(), false)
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
    fn local_app_bundle_guard_removes_dist_app_when_packaging_fails_midway() {
        fn assemble_then_fail(app: PathBuf) -> Result<()> {
            let _guard = LocalAppBundleGuard { dir: app.clone() };
            fake_app_bundle(&app);
            bail!("codesign 실패 (모의)");
        }
        let dist = fresh_tmp("app-guard-err");
        let app = dist.join(APP_BUNDLE_NAME);
        take_unregistered();
        assert!(assemble_then_fail(app.clone()).is_err());
        assert!(!app.exists(), "중도 실패에도 dist/TeamProxy.app이 지워져야 함");
        assert_eq!(take_unregistered(), vec![app.clone()]);
        let _ = fs::remove_dir_all(&dist);
    }

    #[test]
    fn arch_label_follows_target_triple_or_host() {
        assert_eq!(arch_label(Some("x86_64-pc-windows-msvc")), "x64");
        assert_eq!(arch_label(Some("aarch64-pc-windows-msvc")), "arm64");
        assert_eq!(arch_label(Some("aarch64-unknown-linux-gnu")), "arm64");
        assert_eq!(arch_label(Some("x86_64-apple-darwin")), "x64");
        assert_eq!(arch_label(Some("riscv64gc-unknown-linux-gnu")), "riscv64gc");
        let host = match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            other => other,
        };
        assert_eq!(arch_label(None), host);
    }

    #[test]
    fn notary_result_must_be_accepted() {
        let ok = parse_notary_submit(
            "Conducting pre-submission checks...\n{\"id\":\"2efe2717-52ef-43a5-96dc-0797e4ca1041\",\"status\":\"Accepted\",\"message\":\"Processing complete\"}\n",
        )
        .unwrap();
        assert_eq!(
            ok,
            NotaryOutcome {
                id: "2efe2717-52ef-43a5-96dc-0797e4ca1041".into(),
                status: "Accepted".into(),
                message: "Processing complete".into(),
            }
        );
        for bad in [
            r#"{"id":"abc","status":"Invalid","message":"Processing complete"}"#,
            r#"{"id":"abc","status":"In Progress","message":"timed out"}"#,
            r#"{"id":"abc","message":"no status"}"#,
            "Successfully uploaded file",
            "{not json",
        ] {
            assert!(parse_notary_submit(bad).is_err(), "{bad:?} must fail");
        }
        let err = parse_notary_submit(r#"{"id":"abc","status":"Invalid","message":"x"}"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("notarytool log abc"), "{err}");
    }

    #[test]
    fn icon_check_requires_all_four_assets() {
        let dir = fresh_tmp("icons");
        assert_eq!(missing_icons(&dir), REQUIRED_ICONS.to_vec());
        for name in ["AppIcon.icns", "icon.png"] {
            fs::write(dir.join(name), b"x").unwrap();
        }
        assert_eq!(missing_icons(&dir), vec!["icon.ico", "tray-icon.png"]);
        for name in ["icon.ico", "tray-icon.png"] {
            fs::write(dir.join(name), b"x").unwrap();
        }
        assert!(missing_icons(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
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
    fn generates_sorted_standard_sha256sums_for_current_version_archives_only() {
        let tmp = fresh_tmp("sha256");
        let v = VERSION;
        let win = format!("TeamProxy-{v}-windows-x64.zip");
        let mac = format!("TeamProxy-{v}-macos-arm64.dmg");
        let lin = format!("TeamProxy-{v}-linux-x64.tar.gz");
        let cli = format!("TeamProxy-{v}-linux-x64-musl-cli.tar.gz");
        fs::write(tmp.join(&win), b"win-zip-bytes").unwrap();
        fs::write(tmp.join(&mac), b"mac-dmg-bytes").unwrap();
        fs::write(tmp.join(&lin), b"lin-tgz-bytes").unwrap();
        fs::write(tmp.join(&cli), b"cli-tgz-bytes").unwrap();
        fs::write(tmp.join("README.txt"), b"ignored-non-archive").unwrap();
        // Archives of other versions (or other products) left in dist/ are not part of this release.
        fs::write(tmp.join("TeamProxy-0.0.1-linux-x64.tar.gz"), b"old").unwrap();
        fs::write(tmp.join(format!("Other-{v}-linux-x64.tar.gz")), b"other").unwrap();
        // A stale list is replaced, not appended to.
        fs::write(tmp.join("SHA256SUMS.txt"), b"stale\n").unwrap();

        let sums_path = generate_checksums(&tmp).unwrap();
        assert_eq!(sums_path, tmp.join("SHA256SUMS.txt"));

        let text = fs::read_to_string(&sums_path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let line = |bytes: &[u8], name: &str| format!("{}  {name}", hex::encode(Sha256::digest(bytes)));
        assert_eq!(
            lines,
            vec![
                line(b"cli-tgz-bytes", &cli),
                line(b"lin-tgz-bytes", &lin),
                line(b"mac-dmg-bytes", &mac),
                line(b"win-zip-bytes", &win),
            ]
        );
        assert!(!text.contains("README.txt") && !text.contains("0.0.1") && !text.contains("stale"));
        // Atomic write: no temp file left next to the list.
        let leftovers: Vec<String> = fs::read_dir(&tmp)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn linux_package_names_cli_only_and_musl_archives() {
        let v = VERSION;
        let linux = "linux";
        // --cli-only with a musl CLI target: static CLI archive, marked `-musl`.
        let p = plan_linux_package(None, true, Some("x86_64-unknown-linux-musl"), linux).unwrap();
        assert_eq!(p.archive, format!("TeamProxy-{v}-linux-x64-musl-cli.tar.gz"));
        assert_eq!(p.gui, None, "--cli-only never builds the GUI");
        assert_eq!(p.cli_target.as_deref(), Some("x86_64-unknown-linux-musl"));
        // --cli-only falls back to --target for the CLI.
        let p = plan_linux_package(Some("aarch64-unknown-linux-musl"), true, None, linux).unwrap();
        assert_eq!(p.archive, format!("TeamProxy-{v}-linux-arm64-musl-cli.tar.gz"));
        assert_eq!(p.cli_target.as_deref(), Some("aarch64-unknown-linux-musl"));
        // --cli-only for a glibc target: no `-musl` mark.
        let p = plan_linux_package(Some("x86_64-unknown-linux-gnu"), true, None, linux).unwrap();
        assert_eq!(p.archive, format!("TeamProxy-{v}-linux-x64-cli.tar.gz"));
        // Full desktop package: GUI for the host, CLI for --cli-target, regular archive name.
        let p = plan_linux_package(None, false, Some("x86_64-unknown-linux-musl"), linux).unwrap();
        assert_eq!(p.gui, Some(None));
        assert_eq!(p.cli_target.as_deref(), Some("x86_64-unknown-linux-musl"));
        assert_eq!(p.archive, format!("TeamProxy-{v}-linux-{}.tar.gz", arch_label(None)));
        // Defaults on a Linux host: host GUI + host CLI.
        let p = plan_linux_package(None, false, None, linux).unwrap();
        assert_eq!((p.gui, p.cli_target), (Some(None), None));
        // Non-Linux triples are refused.
        assert!(plan_linux_package(None, true, Some("x86_64-pc-windows-msvc"), linux).is_err());
        assert!(plan_linux_package(Some("aarch64-apple-darwin"), false, None, linux).is_err());
    }

    #[test]
    fn linux_package_on_a_non_linux_host_requires_linux_targets_for_host_builds() {
        for host in ["macos", "windows"] {
            // --cli-only without any target would ship a host (Mach-O/PE) CLI as `linux`.
            let err = plan_linux_package(None, true, None, host).unwrap_err().to_string();
            assert!(err.contains(host) && err.contains("--cli-target"), "{err}");
            // The full package would do the same with the GUI, even with --cli-target.
            let err = plan_linux_package(None, false, Some("x86_64-unknown-linux-musl"), host)
                .unwrap_err()
                .to_string();
            assert!(err.contains("GUI") && err.contains("--target"), "{err}");
            assert!(plan_linux_package(None, false, None, host).is_err());
            // Explicit Linux targets are cross builds: fine on any host.
            let p = plan_linux_package(None, true, Some("x86_64-unknown-linux-musl"), host).unwrap();
            assert_eq!(p.cli_target.as_deref(), Some("x86_64-unknown-linux-musl"));
            let p = plan_linux_package(Some("aarch64-unknown-linux-gnu"), true, None, host).unwrap();
            assert_eq!(p.cli_target.as_deref(), Some("aarch64-unknown-linux-gnu"));
            let p = plan_linux_package(Some("x86_64-unknown-linux-gnu"), false, None, host).unwrap();
            assert_eq!(p.gui, Some(Some("x86_64-unknown-linux-gnu".to_string())));
        }
    }

    #[test]
    fn archives_are_written_to_a_temp_file_and_renamed_only_when_complete() {
        let tmp = fresh_tmp("archive-atomic");
        let archive = tmp.join(format!("TeamProxy-{VERSION}-linux-x64.tar.gz"));
        let temp = archive_temp_path(&archive);
        assert_eq!(
            temp.file_name().unwrap().to_string_lossy(),
            format!("TeamProxy-{VERSION}-linux-x64.tar.gz.tmp")
        );
        assert!(!is_current_release_archive(&temp.file_name().unwrap().to_string_lossy()));

        // A failure midway: no final archive, no temp file, and the checksum list stays empty.
        let err = write_archive_atomically(&archive, |mut f| {
            f.write_all(b"half an archive")?;
            assert!(temp.exists(), "written to the temp file, not the final name");
            bail!("tar append failed")
        })
        .unwrap_err();
        assert!(err.to_string().contains("tar append failed"));
        assert!(!archive.exists() && !temp.exists());
        let sums = fs::read_to_string(generate_checksums(&tmp).unwrap()).unwrap();
        assert!(sums.is_empty(), "{sums}");

        // Success: the complete archive appears under its final name, the temp file is gone.
        write_archive_atomically(&archive, |mut f| {
            f.write_all(b"complete archive")?;
            Ok(f)
        })
        .unwrap();
        assert_eq!(fs::read(&archive).unwrap(), b"complete archive");
        assert!(!temp.exists());

        // A later failed run never replaces (or truncates) the earlier complete archive.
        assert!(write_archive_atomically(&archive, |_| bail!("zip finish failed")).is_err());
        assert_eq!(fs::read(&archive).unwrap(), b"complete archive");
        assert!(!temp.exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn release_bin_path_follows_target_and_exe_suffix() {
        let root = Path::new("/w");
        assert_eq!(
            release_bin_path(root, "teamproxy", Some("x86_64-unknown-linux-musl")),
            PathBuf::from("/w/target/x86_64-unknown-linux-musl/release/teamproxy")
        );
        assert_eq!(
            release_bin_path(root, "teamproxy-gui", Some("x86_64-pc-windows-msvc")),
            PathBuf::from("/w/target/x86_64-pc-windows-msvc/release/teamproxy-gui.exe")
        );
        assert_eq!(
            release_bin_path(root, "teamproxy", None),
            PathBuf::from(format!("/w/target/release/teamproxy{}", std::env::consts::EXE_SUFFIX))
        );
    }

    #[test]
    fn codesign_details_must_name_suyalabs_team_only() {
        let ok = "Executable=/dist/TeamProxy.app/Contents/MacOS/teamproxy-gui\n\
                  Identifier=com.suyalabs.teamproxy\n\
                  Authority=Developer ID Application: Hyeongsu Kim (9LNWS9X5P2)\n\
                  Authority=Developer ID Certification Authority\n\
                  TeamIdentifier=9LNWS9X5P2\n";
        assert!(verify_team_identifier(ok).is_ok());
        let selvi = ok.replace("9LNWS9X5P2", "22SPZTUMWM");
        assert!(verify_team_identifier(&selvi).unwrap_err().to_string().contains("22SPZTUMWM"));
        // Selvi anywhere (e.g. an Authority line) fails even if TeamIdentifier looks right.
        let mixed = format!("{ok}Authority=Developer ID Application: Hanul Choi (22SPZTUMWM)\n");
        assert!(verify_team_identifier(&mixed).is_err());
        assert!(verify_team_identifier(&ok.replace("9LNWS9X5P2", "ZZZZZZZZZZ")).is_err());
        assert!(verify_team_identifier("Signature=adhoc\nTeamIdentifier=not set\n").is_err());
        assert!(verify_team_identifier("Executable=/x\n").is_err(), "missing TeamIdentifier");
        // Every TeamIdentifier line must match.
        assert!(verify_team_identifier(&format!("{ok}TeamIdentifier=ABCDEFGHIJ\n")).is_err());
    }

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn signing_config_fails_fast_and_prefers_keychain_profile() {
        let identity = ("APPLE_SIGNING_IDENTITY", "Developer ID Application: Hyeongsu Kim (9LNWS9X5P2)");
        // Signing only: identity is enough.
        let cfg = SigningConfig::from_env(&env(&[identity]), false, |_| false).unwrap();
        assert_eq!(cfg.notary, None);
        assert!(SigningConfig::from_env(&env(&[]), false, |_| true).is_err());
        let selvi = ("APPLE_SIGNING_IDENTITY", "Developer ID Application: Hanul Choi (22SPZTUMWM)");
        assert!(SigningConfig::from_env(&env(&[selvi]), false, |_| true).is_err());

        // Notarize without any credentials: every missing key is named before any build.
        let err = SigningConfig::from_env(&env(&[identity, ("ASC_KEY_ID", " ")]), true, |_| true)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("ASC_KEY_ID") && err.contains("ASC_ISSUER_ID") && err.contains("ASC_KEY_PATH"),
            "{err}"
        );
        // API key whose file is missing.
        let api = [identity, ("ASC_KEY_ID", "K1"), ("ASC_ISSUER_ID", "I1"), ("ASC_KEY_PATH", "/k/AuthKey.p8")];
        assert!(SigningConfig::from_env(&env(&api), true, |_| false).is_err());
        let cfg = SigningConfig::from_env(&env(&api), true, |p| p == Path::new("/k/AuthKey.p8")).unwrap();
        assert_eq!(
            cfg.notary.as_ref().unwrap().args(),
            vec!["--key", "/k/AuthKey.p8", "--key-id", "K1", "--issuer", "I1"]
        );
        // Keychain profile wins over the API key and needs no key file.
        let mut both = api.to_vec();
        both.push(("ASC_KEYCHAIN_PROFILE", "suyalabs-notary"));
        let cfg = SigningConfig::from_env(&env(&both), true, |_| false).unwrap();
        assert_eq!(cfg.notary, Some(NotaryAuth::KeychainProfile("suyalabs-notary".into())));
        assert_eq!(cfg.notary.unwrap().args(), vec!["--keychain-profile", "suyalabs-notary"]);
    }

    #[test]
    fn required_icons_are_generated_and_committed() {
        // The GUI embeds these at compile time and every package ships them.
        let committed = assets_dir(&workspace_root());
        assert!(missing_icons(&committed).is_empty(), "{:?}", missing_icons(&committed));
        // A regenerated set satisfies the packager's check by construction.
        let dir = fresh_tmp("icons-generated");
        icons::generate_all_icons(&dir).unwrap();
        assert!(missing_icons(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
