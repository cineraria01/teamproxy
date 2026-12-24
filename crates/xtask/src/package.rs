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
use teamproxy_core::updater::{
    parse_ed25519_signing_key, parse_sha256sums, public_key_b64_from_seed, release_asset_name,
    sign_checksums_ed25519, verify_checksums_ed25519, ReleaseAssetKind, CHECKSUMS_NAME,
    CHECKSUMS_SIG_NAME, RELEASE_NEXT_PUBLIC_KEYS_B64, RELEASE_PUBLIC_KEY_B64,
};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// File name prefix of every release archive of this version (`TeamProxy-<ver>-…`).
fn release_prefix() -> String {
    format!("TeamProxy-{VERSION}-")
}

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The one SuyaLabs team ID, shared with the self-updater's install-time check.
const SUYALABS_REQUIRED_TEAM: &str = teamproxy_platform::SELF_UPDATE_REQUIRED_TEAM;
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

/// Check `codesign -dv --verbose=4` output of a signed item with the same rule the self-updater
/// applies before installing (one definition: `teamproxy_platform::verify_suyalabs_team_identifier`):
/// every `TeamIdentifier=` line is SuyaLabs' team, Selvi's team appears nowhere, ad-hoc fails.
fn verify_team_identifier(details: &str) -> Result<()> {
    Ok(teamproxy_platform::verify_suyalabs_team_identifier(details)?)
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

/// Dot-prefixed temporary DMG path (`.TeamProxy-<ver>-macos-<arch>.tmp.dmg`): keeps the `.dmg`
/// suffix required by `hdiutil`/`codesign`/`notarytool`/`stapler`/`spctl`, while the leading dot
/// prevents [`is_current_release_archive`] and `SHA256SUMS.txt` from ever picking it up.
fn dmg_temp_path(dmg_dest: &Path) -> PathBuf {
    let stem = dmg_dest.file_stem().and_then(|s| s.to_str()).unwrap_or("archive");
    dmg_dest.with_file_name(format!(".{stem}.tmp.dmg"))
}

/// Build, sign, notarize, staple, and Gatekeeper-verify the macOS DMG inside its hidden
/// `.TeamProxy-...tmp.dmg` path, and atomically move it into `dmg_dest` only after every step
/// succeeds. On any failure `PendingArchive::drop` deletes the temp file and any pre-existing
/// good DMG at `dmg_dest` remains untouched (never polluting `SHA256SUMS.txt`).
fn build_and_commit_macos_dmg(
    dmg_dest: &Path,
    build_and_verify: impl FnOnce(&Path) -> Result<()>,
) -> Result<PathBuf> {
    let pending = PendingArchive::new_dmg(dmg_dest)?;
    build_and_verify(pending.tmp())?;
    let final_path = pending.dest.clone();
    pending.commit()?;
    Ok(final_path)
}

/// Finalize `dist/TeamProxy.app` into the self-update `.app.zip` and then discard the local bundle:
/// when notarization succeeded, `staple_app` staples the ticket onto `TeamProxy.app` first so the
/// zipped bundle passes offline Gatekeeper verification; `zip_app` packs the bundle into the `.tmp`
/// archive while `dist/TeamProxy.app` still exists; `app_guard` then unregisters and deletes
/// `dist/TeamProxy.app` before committing the final archive path.
fn build_and_commit_macos_app_zip(
    app_guard: LocalAppBundleGuard,
    zip_dest: &Path,
    notarized: bool,
    staple_app: impl FnOnce(&Path) -> Result<()>,
    zip_app: impl FnOnce(&Path, &Path) -> Result<()>,
) -> Result<PathBuf> {
    if notarized {
        staple_app(&app_guard.dir)?;
    }
    let app_zip = PendingArchive::new(zip_dest)?;
    zip_app(&app_guard.dir, app_zip.tmp())?;
    // Both the DMG and `.app.zip` now carry the app: unregister and delete `dist/TeamProxy.app`.
    drop(app_guard);
    let app_zip_path = app_zip.dest.clone();
    app_zip.commit()?;
    Ok(app_zip_path)
}

/// `TeamProxy-<ver>-macos-<arch>.app.zip` — named by the updater's own asset naming, so the
/// archive `package-macos` publishes is exactly the one a macOS install looks for.
fn macos_app_zip_name(arch: &str) -> String {
    release_asset_name(VERSION, ReleaseAssetKind::MacosAppZip { arch: arch.to_string() })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MacosPackagePlan {
    target: Option<String>,
    arch: String,
    dmg_archive: String,
    app_zip_archive: String,
}

fn plan_macos_package(target: Option<&str>, host_os: &str) -> Result<MacosPackagePlan> {
    if host_os != "macos" {
        bail!("package-macos는 macOS 호스트에서만 실행할 수 있습니다.");
    }
    if let Some(t) = target.filter(|t| !t.contains("-apple-darwin")) {
        bail!("package-macos에는 macOS(-apple-darwin) 타깃만 쓸 수 있습니다: {t}");
    }
    let arch = arch_label(target).to_string();
    Ok(MacosPackagePlan {
        target: target.map(str::to_string),
        dmg_archive: format!("TeamProxy-{VERSION}-macos-{arch}.dmg"),
        app_zip_archive: macos_app_zip_name(&arch),
        arch,
    })
}

pub fn package_macos(sign: bool, notarize: bool, target: Option<&str>, sign_key: Option<&str>) -> Result<()> {
    let plan = plan_macos_package(target, teamproxy_platform::platform_name())?;
    let target = plan.target.as_deref();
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
    preflight_sign_key(sign_key)?;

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
    fs::write(res_dir.join(NOTICES_NAME), THIRD_PARTY_NOTICES)?;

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

    // Build, sign, notarize, staple, and Gatekeeper-verify the DMG in a hidden `.tmp.dmg` first,
    // promoting it to `dmg_path` only after every gate passes so a failure preserves any existing
    // good DMG and never leaves an unverified archive for `SHA256SUMS.txt`.
    let dmg_dest = dist.join(&plan.dmg_archive);

    // Older builds staged into an indexable `dist/.dmg-stage`; drop any leftover so Spotlight forgets it.
    let _ = fs::remove_dir_all(dist.join(LEGACY_DMG_STAGE_DIR_NAME));
    let dmg_path = build_and_commit_macos_dmg(&dmg_dest, |work_dmg| {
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
                    &work_dmg.to_string_lossy(),
                ]),
                "hdiutil create DMG",
            )?;
        }
        println!("[xtask] DMG 임시 생성 완료: {}", work_dmg.display());

        if let Some(ref signing) = signing {
            run_checked(
                Command::new("codesign").args([
                    "--force",
                    "--timestamp",
                    "--sign",
                    &signing.identity,
                    &work_dmg.to_string_lossy(),
                ]),
                "codesign DMG",
            )?;
            verify_signed_team(work_dmg)?;
            println!("[xtask] DMG 서명 완료");
            if let Some(ref auth) = signing.notary {
                println!("[xtask] Apple notarytool 공증 제출 중 (완료까지 대기)...");
                let notary_out = run_checked(
                    Command::new("xcrun")
                        .args(["notarytool", "submit"])
                        .arg(work_dmg)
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
                    Command::new("xcrun").args(["stapler", "staple", &work_dmg.to_string_lossy()]),
                    "xcrun stapler staple",
                )?;
                println!("[xtask] stapler staple 결과:\n{}", staple_out.trim());

                let validate_out = run_checked(
                    Command::new("xcrun").args(["stapler", "validate", &work_dmg.to_string_lossy()]),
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
                        &work_dmg.to_string_lossy(),
                    ]),
                    "spctl --assess DMG",
                )?;
                println!("[xtask] spctl Gatekeeper 검증 통과:\n{}", spctl_out.trim());
            }
        }
        Ok(())
    })?;
    println!("[xtask] DMG 생성 완료: {}", dmg_path.display());

    // Self-update archive: built after DMG notarization so `--notarize` staples `TeamProxy.app`
    // before zipping (offline Gatekeeper pass) and before `app_guard` removes `dist/TeamProxy.app`.
    let notarized = signing.as_ref().is_some_and(|s| s.notary.is_some());
    let app_zip_dest = dist.join(&plan.app_zip_archive);
    let app_zip_path = build_and_commit_macos_app_zip(
        app_guard,
        &app_zip_dest,
        notarized,
        |app| {
            let staple_out = run_checked(
                Command::new("xcrun").args(["stapler", "staple"]).arg(app),
                "xcrun stapler staple TeamProxy.app",
            )?;
            println!("[xtask] TeamProxy.app stapler staple 결과:\n{}", staple_out.trim());
            let validate_out = run_checked(
                Command::new("xcrun").args(["stapler", "validate"]).arg(app),
                "xcrun stapler validate TeamProxy.app",
            )?;
            println!(
                "[xtask] TeamProxy.app stapler validate 결과:\n{}",
                validate_out.trim()
            );
            Ok(())
        },
        |app, tmp_zip| {
            run_checked(
                Command::new("ditto")
                    .args(["-c", "-k", "--keepParent"])
                    .arg(app)
                    .arg(tmp_zip),
                "ditto -c -k --keepParent TeamProxy.app",
            )?;
            Ok(())
        },
    )?;
    println!("[xtask] 자동 업데이트용 앱 ZIP 생성 완료: {}", app_zip_path.display());
    finalize_checksums(&dist, sign_key)
}

/// Staple & Gatekeeper-validate an already notarized macOS DMG (`dist/TeamProxy-<ver>-macos-<arch>.dmg`).
pub fn staple_macos(dmg_override: Option<&str>, sign_key: Option<&str>) -> Result<()> {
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
    // Stapling rewrote the DMG: refresh the checksums and their signature.
    match dmg_path.parent() {
        Some(parent) => finalize_checksums(parent, sign_key),
        None => Ok(()),
    }
}

fn readme_release_txt() -> String {
    format!(
        "TeamProxy v{VERSION} (100% Pure Rust)\r\n\
         ========================================\r\n\
         1. Run `teamproxy-gui` to open the desktop dashboard.\r\n\
         2. Turn on '로그인 자동 시작' in the right panel to register login autostart,\r\n\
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
         2. `teamproxy install --service` registers the user services and the CLI aliases\n\
            (teamclaude, teamcodex, teamagy, teamgrok, teambuild, teamgateway);\n\
            without `--service` it only links the aliases.\n"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WindowsPackagePlan {
    target: Option<String>,
    archive: String,
}

fn plan_windows_package(target: Option<&str>, host_os: &str) -> Result<WindowsPackagePlan> {
    if let Some(t) = target.filter(|t| !t.contains("-windows")) {
        bail!("package-windows에는 Windows 타깃만 쓸 수 있습니다: {t}");
    }
    if host_os != "windows" && target.is_none() {
        bail!(
            "package-windows: 이 호스트({host_os})에서는 바이너리가 호스트용으로 빌드됩니다 — \
             --target으로 Windows 타깃을 지정하세요 (예: --target x86_64-pc-windows-msvc)"
        );
    }
    Ok(WindowsPackagePlan {
        target: target.map(str::to_string),
        archive: format!("TeamProxy-{VERSION}-windows-{}.zip", arch_label(target)),
    })
}

pub fn package_windows(target: Option<&str>, sign_key: Option<&str>) -> Result<()> {
    let root = workspace_root();
    ensure_icons_exist(&root)?;
    let plan = plan_windows_package(target, std::env::consts::OS)?;
    let target = plan.target.as_deref();
    preflight_sign_key(sign_key)?;
    let gui_bin = build_release_bin(&root, "teamproxy-gui", target)?;
    let cli_bin = build_release_bin(&root, "teamproxy", target)?;

    let dist = root.join("dist");
    fs::create_dir_all(&dist)?;
    let zip_path = dist.join(&plan.archive);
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
        zip.start_file(NOTICES_NAME, opts)?;
        zip.write_all(THIRD_PARTY_NOTICES.replace('\n', "\r\n").as_bytes())?;
        Ok(zip.finish()?)
    })?;

    println!("[xtask] Windows ZIP 패키징 완료: {}", zip_path.display());
    finalize_checksums(&dist, sign_key)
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
    if !cli_only {
        let gui_arch = arch_label(target);
        let cli_arch = arch_label(cli);
        if gui_arch != cli_arch {
            bail!(
                "package-linux: GUI 아키텍처({gui_arch})와 CLI 아키텍처({cli_arch})가 다릅니다 — \
                 --target과 --cli-target의 아키텍처를 맞추세요"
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

/// Third-party notices shipped in every package (macOS `Resources`, Windows ZIP, Linux tar.gz).
const NOTICES_NAME: &str = "THIRD_PARTY_NOTICES.txt";
const THIRD_PARTY_NOTICES: &str = include_str!("../../../THIRD_PARTY_NOTICES.txt");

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
    sign_key: Option<&str>,
) -> Result<()> {
    let plan = plan_linux_package(target, cli_only, cli_target, host_os)?;
    preflight_sign_key(sign_key)?;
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
    write_linux_tar_gz(&tgz_path, gui_bin.as_deref(), &cli_bin)?;

    println!("[xtask] Linux tar.gz 패키징 완료: {}", tgz_path.display());
    finalize_checksums(&dist, sign_key)
}

trait LinuxTarBuilderConfig {
    fn set_sparse(&mut self, sparse: bool);
}

impl<W: Write> LinuxTarBuilderConfig for tar::Builder<W> {
    fn set_sparse(&mut self, sparse: bool) {
        self.sparse(sparse);
    }
}

fn configure_linux_tar_builder<B: LinuxTarBuilderConfig>(builder: &mut B) {
    // `tar` 0.4 defaults `sparse(true)`, which emits GNU sparse entries (`EntryType::GNUSparse`,
    // header byte `'S'`) on Linux/FreeBSD/Android when a binary contains zero holes.
    // `teamproxy-core`'s updater intentionally refuses non-regular entries (including already-
    // shipped updaters), so always write plain `EntryType::Regular` entries.
    builder.set_sparse(false);
}

fn write_linux_tar_gz(tgz_path: &Path, gui_bin: Option<&Path>, cli_bin: &Path) -> Result<()> {
    write_archive_atomically(tgz_path, |file| {
        let enc = GzEncoder::new(file, Compression::default());
        let mut tar_builder = tar::Builder::new(enc);
        configure_linux_tar_builder(&mut tar_builder);

        if let Some(gui_bin) = gui_bin {
            tar_builder.append_path_with_name(gui_bin, "teamproxy-gui")?;
        }
        tar_builder.append_path_with_name(cli_bin, "teamproxy")?;
        let readme = if gui_bin.is_some() {
            readme_release_txt().replace("\r\n", "\n")
        } else {
            readme_cli_txt()
        };
        append_text(&mut tar_builder, "README.txt", &readme)?;
        append_text(&mut tar_builder, NOTICES_NAME, THIRD_PARTY_NOTICES)?;

        Ok(tar_builder.into_inner()?.finish()?)
    })
}

/// Where [`write_archive_atomically`] builds `archive` before it is complete: the same name plus
/// `.tmp`, which [`is_current_release_archive`] never matches, so a half-written archive is never
/// checksummed.
fn archive_temp_path(archive: &Path) -> PathBuf {
    let mut name = archive.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    archive.with_file_name(name)
}

/// A release archive being built in its `.tmp` file ([`archive_temp_path`]). [`commit`] flushes it
/// and moves it to the final name; dropping it uncommitted (any error on the way) removes the temp
/// file, so an existing archive from an earlier run is never replaced by a truncated or unverified one.
///
/// [`commit`]: PendingArchive::commit
struct PendingArchive {
    tmp: PathBuf,
    dest: PathBuf,
    committed: bool,
}

impl PendingArchive {
    fn with_temp(dest: &Path, tmp: PathBuf) -> Result<Self> {
        if tmp.exists() {
            fs::remove_file(&tmp)
                .with_context(|| format!("이전 임시 아카이브 삭제 실패: {}", tmp.display()))?;
        }
        Ok(Self {
            tmp,
            dest: dest.to_path_buf(),
            committed: false,
        })
    }

    fn new(dest: &Path) -> Result<Self> {
        Self::with_temp(dest, archive_temp_path(dest))
    }

    fn new_dmg(dest: &Path) -> Result<Self> {
        Self::with_temp(dest, dmg_temp_path(dest))
    }

    fn tmp(&self) -> &Path {
        &self.tmp
    }

    fn commit(mut self) -> Result<()> {
        // Write access: Windows refuses to flush a read-only handle (opening does not truncate).
        fs::OpenOptions::new()
            .write(true)
            .open(&self.tmp)
            .and_then(|f| f.sync_all())
            .with_context(|| format!("임시 아카이브 디스크 기록 실패: {}", self.tmp.display()))?;
        fs::rename(&self.tmp, &self.dest).with_context(|| {
            format!("아카이브 이름 바꾸기 실패: {} → {}", self.tmp.display(), self.dest.display())
        })?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for PendingArchive {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.tmp);
        }
    }
}

/// Build a release archive in its `.tmp` file and move it to `archive` only after `write` finished
/// it (and it is flushed to disk). On any failure the temp file is removed and an existing
/// `archive` from an earlier run is left as it was — never replaced by a truncated one.
fn write_archive_atomically(archive: &Path, write: impl FnOnce(File) -> Result<File>) -> Result<()> {
    let pending = PendingArchive::new(archive)?;
    let file = File::create(pending.tmp())
        .with_context(|| format!("임시 아카이브 만들기 실패: {}", pending.tmp().display()))?;
    // Close the handle before `commit` flushes and renames it (Windows cannot rename an open file).
    drop(write(file)?);
    pending.commit()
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

    let out_path = dir.join(CHECKSUMS_NAME);
    // A signature only covers the list it was made for: when the list changes, drop the old
    // `SHA256SUMS.txt.sig` first so a stale signature is never published next to a new list.
    if fs::read(&out_path).ok().as_deref() != Some(content.as_bytes()) {
        let sig_path = dir.join(CHECKSUMS_SIG_NAME);
        if sig_path.exists() {
            fs::remove_file(&sig_path)
                .with_context(|| format!("낡은 서명 파일 삭제 실패: {}", sig_path.display()))?;
            println!("[xtask] 체크섬 목록이 바뀌어 이전 서명을 지웠습니다: {}", sig_path.display());
        }
    }
    teamproxy_platform::write_atomic_file(&out_path, content.as_bytes(), false)
        .with_context(|| format!("SHA256SUMS.txt 쓰기 실패: {}", out_path.display()))?;
    println!(
        "[xtask] SHA256SUMS.txt 생성 완료 ({}개 아카이브): {}",
        archives.len(),
        out_path.display()
    );
    Ok(out_path)
}

/// Where the TeamProxy release Ed25519 signing key lives (Base64 32-byte seed or 64-byte keypair).
const DEFAULT_RELEASE_KEY_PATH: &str = "~/.config/suyalabs/teamproxy-release.key";

fn default_release_key_path() -> PathBuf {
    teamproxy_platform::expand_tilde(DEFAULT_RELEASE_KEY_PATH)
}

/// The tag a release of this version is published (and signed) under.
fn default_release_tag() -> String {
    format!("v{VERSION}")
}

/// Public keys the updater trusts: the current release key and the standby rotation keys.
fn trusted_release_keys() -> Vec<&'static str> {
    std::iter::once(RELEASE_PUBLIC_KEY_B64)
        .chain(RELEASE_NEXT_PUBLIC_KEYS_B64.iter().copied())
        .collect()
}

/// `v<ver>` with a non-empty version of `[0-9A-Za-z.+-]` only — the tag is part of the signed
/// message, so a stray space or newline would silently sign something the updater never checks.
fn validate_release_tag(tag: &str) -> Result<&str> {
    let ver = tag
        .strip_prefix('v')
        .filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || ".+-".contains(c)))
        .ok_or_else(|| anyhow!("릴리스 태그 형식이 잘못되었습니다: {tag:?} (예: v{VERSION})"))?;
    Ok(ver)
}

/// Read the signing key at `key_path`. Errors name the file, never its contents.
fn load_release_signing_key(key_path: &Path) -> Result<[u8; 32]> {
    let text = fs::read_to_string(key_path)
        .map_err(|e| anyhow!("릴리스 서명 키 파일을 읽을 수 없습니다 ({}): {}", key_path.display(), e.kind()))?;
    // The parser's own message is not chained: it could echo part of the key text.
    parse_ed25519_signing_key(&text).map_err(|_| {
        anyhow!(
            "릴리스 서명 키 형식 오류 ({}): 32바이트 seed 또는 64바이트 keypair의 Base64여야 합니다",
            key_path.display()
        )
    })
}

/// [`load_release_signing_key`] + its Base64 public key, which must be one of `trusted_keys`.
fn load_trusted_signing_key(key_path: &Path, trusted_keys: &[&str]) -> Result<([u8; 32], String)> {
    let seed = load_release_signing_key(key_path)?;
    let public_key = public_key_b64_from_seed(&seed);
    if !trusted_keys.contains(&public_key.as_str()) {
        bail!(
            "보안 차단: 서명 키({})의 공개키 {public_key}가 업데이터에 내장된 릴리스 공개키와 다릅니다",
            key_path.display()
        );
    }
    Ok((seed, public_key))
}

/// The key [`finalize_checksums_in`] will sign with: `sign_key` when given, else `default_key`
/// when that file exists, else none.
fn release_signing_key_choice<'a>(sign_key: Option<&'a Path>, default_key: &'a Path) -> Option<&'a Path> {
    sign_key.or_else(|| default_key.is_file().then_some(default_key))
}

/// Fail fast, before a long release build: the key the package will be signed with must load and
/// match the updater's embedded public key.
pub fn preflight_sign_key(sign_key: Option<&str>) -> Result<()> {
    let sign_key = sign_key.map(teamproxy_platform::expand_tilde);
    let default_key = default_release_key_path();
    match release_signing_key_choice(sign_key.as_deref(), &default_key) {
        Some(key) => load_trusted_signing_key(key, &trusted_release_keys()).map(|_| ()),
        None => Ok(()),
    }
}

/// Sign `dist/SHA256SUMS.txt` for `tag` with the key at `key_path` into `dist/SHA256SUMS.txt.sig`.
///
/// The key must belong to one of `trusted_keys` (the keys the updater embeds) — otherwise nothing
/// is written. The signature is checked with the updater's own verifier before it is written and
/// again on the bytes read back from disk, so a `.sig` that the updater would reject never stays.
fn sign_checksums_in(dist: &Path, key_path: &Path, tag: &str, trusted_keys: &[&str]) -> Result<PathBuf> {
    let ver = validate_release_tag(tag)?;
    let sums_path = dist.join(CHECKSUMS_NAME);
    let sums = fs::read(&sums_path).with_context(|| {
        format!("{} 를 읽을 수 없습니다 — 먼저 패키징하거나 `xtask checksums`를 실행하세요", sums_path.display())
    })?;
    let names: Vec<String> = parse_sha256sums(&String::from_utf8_lossy(&sums))?.into_keys().collect();
    if names.is_empty() {
        bail!("{}에 서명할 아카이브가 없습니다", sums_path.display());
    }
    // The updater checks the signature against the release tag: every listed archive must be of it.
    let prefix = format!("TeamProxy-{ver}-");
    if let Some(other) = names.iter().find(|n| !n.starts_with(&prefix)) {
        bail!("태그 {tag}와 버전이 다른 아카이브가 체크섬 목록에 있습니다: {other}");
    }

    let (seed, public_key) = load_trusted_signing_key(key_path, trusted_keys)?;
    let signature = sign_checksums_ed25519(tag, &sums, &seed);
    verify_checksums_ed25519(tag, &sums, &signature, trusted_keys).context("서명 자가 검증 실패")?;

    let sig_path = dist.join(CHECKSUMS_SIG_NAME);
    teamproxy_platform::write_atomic_file(&sig_path, format!("{signature}\n").as_bytes(), false)
        .with_context(|| format!("{} 쓰기 실패", sig_path.display()))?;
    let written = fs::read_to_string(&sig_path).with_context(|| format!("{} 읽기 실패", sig_path.display()));
    if let Err(e) = written.and_then(|text| {
        verify_checksums_ed25519(tag, &sums, &text, trusted_keys).context("기록된 서명 자가 검증 실패")
    }) {
        let _ = fs::remove_file(&sig_path);
        return Err(e);
    }
    println!(
        "[xtask] {CHECKSUMS_SIG_NAME} 서명·자가 검증 완료 (태그 {tag}, 공개키 {public_key}, {}개 아카이브): {}",
        names.len(),
        sig_path.display()
    );
    Ok(sig_path)
}

/// `xtask sign-checksums [--key <path>] [--tag <vX.Y.Z>] [<dist dir>]`.
pub fn sign_checksums(key: Option<&str>, tag: Option<&str>, dist: Option<&str>) -> Result<()> {
    let key_path = key.map_or_else(default_release_key_path, teamproxy_platform::expand_tilde);
    let tag = tag.map_or_else(default_release_tag, str::to_string);
    let dist = dist.map_or_else(|| workspace_root().join("dist"), PathBuf::from);
    sign_checksums_in(&dist, &key_path, &tag, &trusted_release_keys()).map(|_| ())
}

/// Regenerate `SHA256SUMS.txt` and keep its signature in step: sign with `sign_key` when given
/// (failing if it cannot), else with `default_key` when that file exists, else leave it unsigned
/// (machines without the release key — workers, CI — skip signing silently).
fn finalize_checksums_in(
    dist: &Path,
    sign_key: Option<&Path>,
    default_key: &Path,
    tag: &str,
    trusted_keys: &[&str],
) -> Result<()> {
    generate_checksums(dist)?;
    match release_signing_key_choice(sign_key, default_key) {
        Some(key) => sign_checksums_in(dist, key, tag, trusted_keys).map(|_| ()),
        None => Ok(()),
    }
}

/// The one way every command that rewrites `SHA256SUMS.txt` finishes (`package-*`, `staple-macos`,
/// `checksums`): checksums, then the release signature per [`finalize_checksums_in`].
pub fn finalize_checksums(dist: &Path, sign_key: Option<&str>) -> Result<()> {
    let sign_key = sign_key.map(teamproxy_platform::expand_tilde);
    finalize_checksums_in(
        dist,
        sign_key.as_deref(),
        &default_release_key_path(),
        &default_release_tag(),
        &trusted_release_keys(),
    )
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
    fn third_party_notices_ship_in_all_three_packages_with_the_real_source() {
        // The notice names the real source, carries the full MIT text and only lists files
        // that exist in this workspace.
        for must in [
            "https://github.com/xsser/agx",
            "645ddce2e779b35cbb9891b8cc3527e7ec3777bc",
            "MIT License",
            "Copyright (c) 2026 Contributors",
            "THE SOFTWARE IS PROVIDED \"AS IS\"",
        ] {
            assert!(THIRD_PARTY_NOTICES.contains(must), "{must}");
        }
        let root = workspace_root();
        for path in THIRD_PARTY_NOTICES.split_whitespace().filter(|w| w.starts_with("crates/")) {
            let path = path.trim_end_matches(',');
            assert!(root.join(path).is_file(), "listed ported file exists: {path}");
        }
        // Each packager writes it (the packagers build release binaries, so their bodies are
        // checked here instead of being run).
        let src = include_str!("package.rs");
        let body = |name: &str| {
            let start = src.find(&format!("pub fn {name}(")).unwrap_or_else(|| panic!("{name}"));
            let rest = &src[start + 1..];
            &src[start..start + 1 + rest.find("\npub fn ").unwrap_or(rest.len())]
        };
        for packager in ["package_macos", "package_windows", "package_linux"] {
            assert!(body(packager).contains("NOTICES_NAME"), "{packager} ships the notices");
        }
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
        // Full desktop package: GUI for the host, matching-arch CLI for --cli-target, regular archive name.
        let host_musl = format!("{}-unknown-linux-musl", std::env::consts::ARCH);
        let p = plan_linux_package(None, false, Some(&host_musl), linux).unwrap();
        assert_eq!(p.gui, Some(None));
        assert_eq!(p.cli_target.as_deref(), Some(host_musl.as_str()));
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

    /// Test-only release key: the 32-byte seed `[7; 32]`, Base64 (never a real key).
    const TEST_SEED_B64: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";

    fn test_public_key() -> String {
        public_key_b64_from_seed(&[7u8; 32])
    }

    /// A dist folder with two current-version archives, their `SHA256SUMS.txt`, and the test key.
    fn signed_dist_fixture(tag: &str) -> (PathBuf, PathBuf) {
        let dist = fresh_tmp(tag);
        fs::write(dist.join(format!("TeamProxy-{VERSION}-linux-x64.tar.gz")), b"tgz").unwrap();
        fs::write(dist.join(macos_app_zip_name("arm64")), b"app-zip").unwrap();
        generate_checksums(&dist).unwrap();
        let key = dist.join("keys").join("release.key");
        fs::create_dir_all(key.parent().unwrap()).unwrap();
        fs::write(&key, format!("{TEST_SEED_B64}\n")).unwrap();
        (dist, key)
    }

    #[test]
    fn sign_checksums_writes_a_signature_the_updater_accepts() {
        let (dist, key) = signed_dist_fixture("sign-ok");
        let tag = default_release_tag();
        let public_key = test_public_key();
        let sig_path = sign_checksums_in(&dist, &key, &tag, &[public_key.as_str()]).unwrap();
        assert_eq!(sig_path, dist.join("SHA256SUMS.txt.sig"));

        let sums = fs::read(dist.join("SHA256SUMS.txt")).unwrap();
        let sig = fs::read_to_string(&sig_path).unwrap();
        // The updater's verifier accepts it (also among standby keys) …
        verify_checksums_ed25519(&tag, &sums, &sig, &[public_key.as_str()]).unwrap();
        verify_checksums_ed25519(&tag, &sums, &sig, &[RELEASE_PUBLIC_KEY_B64, public_key.as_str()]).unwrap();
        // … but not for another tag (no replay) or another list.
        assert!(verify_checksums_ed25519("v0.0.1", &sums, &sig, &[public_key.as_str()]).is_err());
        let mut tampered = sums.clone();
        tampered[0] ^= 1;
        assert!(verify_checksums_ed25519(&tag, &tampered, &sig, &[public_key.as_str()]).is_err());
        // Atomic write: nothing but the signature next to the list.
        let leftovers: Vec<String> = fs::read_dir(&dist)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = fs::remove_dir_all(&dist);
    }

    #[test]
    fn sign_checksums_refuses_a_key_the_updater_does_not_embed() {
        let (dist, key) = signed_dist_fixture("sign-mismatch");
        let err = sign_checksums_in(&dist, &key, &default_release_tag(), &trusted_release_keys())
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("보안 차단") && msg.contains(&test_public_key()), "{msg}");
        assert!(!msg.contains(TEST_SEED_B64), "the key text never appears in errors: {msg}");
        assert!(!dist.join("SHA256SUMS.txt.sig").exists(), "no signature is written");
        // The fail-fast check before a release build refuses it the same way.
        assert!(load_trusted_signing_key(&key, &trusted_release_keys()).is_err());
        assert!(load_trusted_signing_key(&key, &[test_public_key().as_str()]).is_ok());
        let _ = fs::remove_dir_all(&dist);
    }

    #[test]
    fn sign_checksums_reports_missing_or_malformed_keys_without_echoing_them() {
        let (dist, key) = signed_dist_fixture("sign-badkey");
        let public_key = test_public_key();
        let trusted = [public_key.as_str()];
        let tag = default_release_tag();

        let missing = dist.join("keys").join("absent.key");
        let msg = format!("{:#}", sign_checksums_in(&dist, &missing, &tag, &trusted).unwrap_err());
        assert!(msg.contains("absent.key"), "{msg}");

        let secretish = "c2VjcmV0LWtleS1tYXRlcmlhbA-not-a-key!!";
        fs::write(&key, secretish).unwrap();
        let msg = format!("{:#}", sign_checksums_in(&dist, &key, &tag, &trusted).unwrap_err());
        assert!(msg.contains("형식 오류") && msg.contains("release.key"), "{msg}");
        assert!(!msg.contains(secretish) && !msg.contains("c2VjcmV0"), "{msg}");
        assert!(!dist.join("SHA256SUMS.txt.sig").exists());
        let _ = fs::remove_dir_all(&dist);
    }

    #[test]
    fn sign_checksums_requires_a_list_of_the_tagged_version() {
        let (dist, key) = signed_dist_fixture("sign-tag");
        let public_key = test_public_key();
        let trusted = [public_key.as_str()];
        // Archives are of VERSION: another tag would ship a signature the updater rejects.
        let msg = sign_checksums_in(&dist, &key, "v0.0.1", &trusted).unwrap_err().to_string();
        assert!(msg.contains("v0.0.1"), "{msg}");
        for bad in ["", "v", "2.0.0", "v2.0.0\n", "v2.0 .0"] {
            assert!(sign_checksums_in(&dist, &key, bad, &trusted).is_err(), "{bad:?}");
        }
        assert!(!dist.join("SHA256SUMS.txt.sig").exists());

        // No list, or an empty one, is never signed.
        fs::remove_file(dist.join("SHA256SUMS.txt")).unwrap();
        assert!(sign_checksums_in(&dist, &key, &default_release_tag(), &trusted).is_err());
        fs::write(dist.join("SHA256SUMS.txt"), b"").unwrap();
        assert!(sign_checksums_in(&dist, &key, &default_release_tag(), &trusted).is_err());
        assert!(!dist.join("SHA256SUMS.txt.sig").exists());
        let _ = fs::remove_dir_all(&dist);
    }

    #[test]
    fn finalize_signs_with_the_given_or_default_key_and_otherwise_skips() {
        let (dist, key) = signed_dist_fixture("finalize");
        let public_key = test_public_key();
        let trusted = [public_key.as_str()];
        let tag = default_release_tag();
        let sig = dist.join("SHA256SUMS.txt.sig");
        let absent = dist.join("keys").join("absent.key");

        // No key given and no default key file: checksums only, silently.
        finalize_checksums_in(&dist, None, &absent, &tag, &trusted).unwrap();
        assert!(dist.join("SHA256SUMS.txt").is_file() && !sig.exists());
        // The default key file exists: signed automatically.
        finalize_checksums_in(&dist, None, &key, &tag, &trusted).unwrap();
        let sums = fs::read(dist.join("SHA256SUMS.txt")).unwrap();
        verify_checksums_ed25519(&tag, &sums, &fs::read_to_string(&sig).unwrap(), &trusted).unwrap();
        // An explicit key must work: a missing one fails (the default is not used instead).
        fs::remove_file(&sig).unwrap();
        assert!(finalize_checksums_in(&dist, Some(&absent), &key, &tag, &trusted).is_err());
        assert!(!sig.exists());
        finalize_checksums_in(&dist, Some(&key), &absent, &tag, &trusted).unwrap();
        assert!(sig.is_file());
        // A default key that does not match the embedded public key fails loudly, not silently.
        fs::remove_file(&sig).unwrap();
        assert!(finalize_checksums_in(&dist, None, &key, &tag, &trusted_release_keys()).is_err());
        assert!(!sig.exists());
        let _ = fs::remove_dir_all(&dist);
    }

    #[test]
    fn regenerating_checksums_drops_a_stale_signature_only_when_the_list_changes() {
        let (dist, key) = signed_dist_fixture("stale-sig");
        let public_key = test_public_key();
        let sig = sign_checksums_in(&dist, &key, &default_release_tag(), &[public_key.as_str()]).unwrap();
        // Same archives, same list: the signature stays valid and is kept.
        generate_checksums(&dist).unwrap();
        assert!(sig.is_file());
        // A rebuilt archive changes the list: the old signature no longer covers it.
        fs::write(dist.join(format!("TeamProxy-{VERSION}-linux-x64.tar.gz")), b"rebuilt").unwrap();
        generate_checksums(&dist).unwrap();
        assert!(!sig.exists(), "stale signature must be removed");
        let _ = fs::remove_dir_all(&dist);
    }

    #[test]
    fn macos_app_zip_is_named_like_the_updater_asset_and_checksummed() {
        let name = macos_app_zip_name("arm64");
        assert_eq!(name, format!("TeamProxy-{VERSION}-macos-arm64.app.zip"));
        assert_eq!(macos_app_zip_name("x64"), format!("TeamProxy-{VERSION}-macos-x64.app.zip"));
        assert!(is_current_release_archive(&name));
        assert!(!is_current_release_archive(&format!("{name}.tmp")));

        let dist = fresh_tmp("app-zip-sums");
        fs::write(dist.join(&name), b"app-zip-bytes").unwrap();
        fs::write(dist.join(format!("TeamProxy-{VERSION}-macos-arm64.dmg")), b"dmg-bytes").unwrap();
        fs::write(dist.join(format!("{name}.tmp")), b"half").unwrap();
        let sums = fs::read_to_string(generate_checksums(&dist).unwrap()).unwrap();
        let expected = format!("{}  {name}", hex::encode(Sha256::digest(b"app-zip-bytes")));
        assert!(sums.lines().any(|l| l == expected), "{sums}");
        assert_eq!(sums.lines().count(), 2, "dmg + app.zip, never the .tmp: {sums}");
        let _ = fs::remove_dir_all(&dist);
    }

    #[test]
    fn linux_archive_names_match_the_updater_assets() {
        let v = VERSION;
        let arch = |a: &str| a.to_string();
        let p = plan_linux_package(Some("x86_64-unknown-linux-gnu"), false, None, "linux").unwrap();
        assert_eq!(p.archive, release_asset_name(v, ReleaseAssetKind::LinuxDesktopTarGz { arch: arch("x64") }));
        let p = plan_linux_package(None, true, Some("aarch64-unknown-linux-musl"), "linux").unwrap();
        assert_eq!(p.archive, release_asset_name(v, ReleaseAssetKind::LinuxMuslCliTarGz { arch: arch("arm64") }));
        assert_eq!(
            format!("TeamProxy-{v}-windows-x64.zip"),
            release_asset_name(v, ReleaseAssetKind::WindowsZip { arch: arch("x64") })
        );
    }

    fn write_sparse_file(path: &Path, head: &[u8], hole_offset: u64, tail: &[u8]) -> Vec<u8> {
        use std::io::{Seek, SeekFrom};

        let total = hole_offset + tail.len() as u64;
        let mut file = File::create(path).unwrap();
        file.set_len(total).unwrap();
        file.write_all(head).unwrap();
        file.seek(SeekFrom::Start(hole_offset)).unwrap();
        file.write_all(tail).unwrap();
        file.flush().unwrap();

        let mut expected = vec![0u8; total as usize];
        expected[..head.len()].copy_from_slice(head);
        expected[hole_offset as usize..].copy_from_slice(tail);
        expected
    }

    /// `teamproxy install` alone only links the aliases; the services need `--service`.
    #[test]
    fn cli_readme_names_the_flag_that_registers_services() {
        let readme = readme_cli_txt();
        assert!(readme.contains("`teamproxy install --service` registers the user services"), "{readme}");
        assert!(!readme.contains("`teamproxy install` registers"), "{readme}");
    }

    #[test]
    fn linux_tar_gz_writes_regular_entries_for_sparse_files_and_passes_updater() {
        use flate2::read::GzDecoder;
        use teamproxy_core::updater::{extract_tar_gz, MAX_EXTRACTED_BYTES};

        let dir = fresh_tmp("linux-tar-sparse");
        // Leave a 508 KiB zero hole (>= 256 KiB, larger than any filesystem block size) between
        // non-zero head and tail blocks so Linux `SEEK_HOLE` detects a sparse file if `sparse(true)`
        // is ever re-enabled on `tar::Builder`.
        let hole_offset: u64 = 512 * 1024;
        let mut gui_head = vec![0x11u8; 4096];
        gui_head[..8].copy_from_slice(b"\x7fELF-GUI");
        let mut cli_head = vec![0x22u8; 4096];
        cli_head[..8].copy_from_slice(b"\x7fELF-CLI");
        let gui_tail = vec![0x33u8; 4096];
        let cli_tail = vec![0x44u8; 4096];

        let gui_src = dir.join("teamproxy-gui");
        let cli_src = dir.join("teamproxy");
        let expected_gui = write_sparse_file(&gui_src, &gui_head, hole_offset, &gui_tail);
        let expected_cli = write_sparse_file(&cli_src, &cli_head, hole_offset, &cli_tail);

        let inspect_regular_entries = |archive: &Path| -> Vec<String> {
            let file = File::open(archive).unwrap();
            let mut tar = tar::Archive::new(GzDecoder::new(file));
            tar.entries()
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    let path = entry.path().unwrap().to_string_lossy().into_owned();
                    assert_eq!(
                        entry.header().entry_type(),
                        tar::EntryType::Regular,
                        "tar entry {path} must be Regular (not GNUSparse)"
                    );
                    path
                })
                .collect()
        };

        // 1. Desktop archive (`gui_bin: Some`): GUI + CLI + README + THIRD_PARTY_NOTICES.
        let desktop_tgz = dir.join(format!("TeamProxy-{VERSION}-linux-x64.tar.gz"));
        write_linux_tar_gz(&desktop_tgz, Some(&gui_src), &cli_src).unwrap();
        assert_eq!(
            inspect_regular_entries(&desktop_tgz),
            vec!["teamproxy-gui", "teamproxy", "README.txt", NOTICES_NAME]
        );
        let desktop_out = dir.join("out-desktop");
        fs::create_dir(&desktop_out).unwrap();
        extract_tar_gz(&desktop_tgz, &desktop_out, MAX_EXTRACTED_BYTES).unwrap();
        assert_eq!(fs::read(desktop_out.join("teamproxy-gui")).unwrap(), expected_gui);
        assert_eq!(fs::read(desktop_out.join("teamproxy")).unwrap(), expected_cli);
        assert_eq!(
            fs::read_to_string(desktop_out.join("README.txt")).unwrap(),
            readme_release_txt().replace("\r\n", "\n")
        );
        assert_eq!(fs::read_to_string(desktop_out.join(NOTICES_NAME)).unwrap(), THIRD_PARTY_NOTICES);

        // 2. CLI-only / musl archive (`gui_bin: None`): CLI + README + THIRD_PARTY_NOTICES.
        let cli_tgz = dir.join(format!("TeamProxy-{VERSION}-linux-x64-musl-cli.tar.gz"));
        write_linux_tar_gz(&cli_tgz, None, &cli_src).unwrap();
        assert_eq!(
            inspect_regular_entries(&cli_tgz),
            vec!["teamproxy", "README.txt", NOTICES_NAME]
        );
        let cli_out = dir.join("out-cli");
        fs::create_dir(&cli_out).unwrap();
        extract_tar_gz(&cli_tgz, &cli_out, MAX_EXTRACTED_BYTES).unwrap();
        assert!(!cli_out.join("teamproxy-gui").exists());
        assert_eq!(fs::read(cli_out.join("teamproxy")).unwrap(), expected_cli);
        assert_eq!(fs::read_to_string(cli_out.join("README.txt")).unwrap(), readme_cli_txt());
        assert_eq!(fs::read_to_string(cli_out.join(NOTICES_NAME)).unwrap(), THIRD_PARTY_NOTICES);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_tar_builder_explicitly_disables_sparse_even_on_non_linux_hosts() {
        // 1. `configure_linux_tar_builder` must explicitly invoke `sparse(false)` so Linux/FreeBSD
        //    builds never emit `EntryType::GNUSparse` entries even when tested on macOS/Windows.
        struct SpyBuilder {
            sparse_calls: Vec<bool>,
        }
        impl LinuxTarBuilderConfig for SpyBuilder {
            fn set_sparse(&mut self, sparse: bool) {
                self.sparse_calls.push(sparse);
            }
        }
        let mut spy = SpyBuilder { sparse_calls: Vec::new() };
        configure_linux_tar_builder(&mut spy);
        assert_eq!(
            spy.sparse_calls,
            vec![false],
            "configure_linux_tar_builder must explicitly call sparse(false)"
        );

        // 2. `write_linux_tar_gz` must actually wire `configure_linux_tar_builder` (catches
        //    accidental removal of the call on macOS where `tar` 0.4 skips SEEK_HOLE).
        let src = include_str!("package.rs");
        let start = src
            .find("fn write_linux_tar_gz(")
            .expect("write_linux_tar_gz must exist");
        let rest = &src[start..];
        let body_end = rest[1..]
            .find("\nfn ")
            .map(|i| i + 1)
            .unwrap_or(rest.len());
        let body = &rest[..body_end];
        assert!(
            body.contains("configure_linux_tar_builder(&mut tar_builder)"),
            "write_linux_tar_gz must call configure_linux_tar_builder(&mut tar_builder):\n{body}"
        );
    }

    #[test]
    fn pending_archive_is_renamed_on_commit_and_removed_when_dropped() {
        let dir = fresh_tmp("pending-archive");
        let dest = dir.join(macos_app_zip_name("arm64"));
        fs::write(&dest, b"previous release").unwrap();
        {
            let pending = PendingArchive::new(&dest).unwrap();
            fs::write(pending.tmp(), b"unverified").unwrap();
            // Dropped without commit (e.g. notarization failed).
        }
        assert!(!archive_temp_path(&dest).exists());
        assert_eq!(fs::read(&dest).unwrap(), b"previous release");

        // A stale temp file from a crashed run is cleared, then the commit replaces the archive.
        fs::write(archive_temp_path(&dest), b"stale").unwrap();
        let pending = PendingArchive::new(&dest).unwrap();
        assert!(!pending.tmp().exists());
        fs::write(pending.tmp(), b"notarized").unwrap();
        pending.commit().unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"notarized");
        assert!(!archive_temp_path(&dest).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn macos_app_zip_staples_bundle_before_zipping_when_notarized_and_discards_local_app() {
        // 1. Notarized: staple runs first (while dist/TeamProxy.app exists), zip packs the stapled
        //    bundle, then dist/TeamProxy.app is unregistered and deleted before commit.
        let dist = fresh_tmp("app-zip-notarized");
        let app = dist.join(APP_BUNDLE_NAME);
        let dest = dist.join(macos_app_zip_name("arm64"));
        fake_app_bundle(&app);
        take_unregistered();

        let steps: std::cell::RefCell<Vec<&'static str>> = std::cell::RefCell::new(Vec::new());
        let out = build_and_commit_macos_app_zip(
            LocalAppBundleGuard { dir: app.clone() },
            &dest,
            true,
            |bundle| {
                assert!(bundle.is_dir());
                steps.borrow_mut().push("staple");
                fs::write(bundle.join("Contents").join("CodeResources.ticket"), b"stapled")?;
                Ok(())
            },
            |bundle, tmp_zip| {
                assert!(
                    bundle.join("Contents").join("CodeResources.ticket").is_file(),
                    "zip must see the stapled ticket"
                );
                steps.borrow_mut().push("zip");
                fs::write(tmp_zip, b"stapled-app-zip")?;
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(*steps.borrow(), vec!["staple", "zip"]);
        assert_eq!(out, dest);
        assert_eq!(fs::read(&dest).unwrap(), b"stapled-app-zip");
        assert!(!app.exists(), "dist/TeamProxy.app must be removed after zipping");
        assert_eq!(take_unregistered(), vec![app.clone()]);

        // 2. Non-notarized (--sign only or unsigned): staple is skipped, app is zipped and removed.
        fake_app_bundle(&app);
        take_unregistered();
        let out = build_and_commit_macos_app_zip(
            LocalAppBundleGuard { dir: app.clone() },
            &dest,
            false,
            |_| bail!("비공증 경로에서는 stapler를 호출하면 안 됩니다"),
            |bundle, tmp_zip| {
                assert!(bundle.is_dir());
                fs::write(tmp_zip, b"signed-only-app-zip")?;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(out, dest);
        assert_eq!(fs::read(&dest).unwrap(), b"signed-only-app-zip");
        assert!(!app.exists());
        assert_eq!(take_unregistered(), vec![app.clone()]);

        // 3. Staple failure leaves previous .app.zip untouched and still cleans up dist/TeamProxy.app.
        fake_app_bundle(&app);
        take_unregistered();
        let err = build_and_commit_macos_app_zip(
            LocalAppBundleGuard { dir: app.clone() },
            &dest,
            true,
            |_| bail!("stapler 실패 (모의)"),
            |_, _| bail!("stapler 실패 후 zip이 실행되면 안 됩니다"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("stapler 실패"));
        assert!(!app.exists(), "실패 시에도 dist/TeamProxy.app이 삭제되어야 함");
        assert_eq!(fs::read(&dest).unwrap(), b"signed-only-app-zip");
        assert!(!archive_temp_path(&dest).exists());
        let _ = fs::remove_dir_all(&dist);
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

    #[test]
    fn macos_dmg_build_is_atomic_preserves_existing_and_excludes_tmp_from_checksums() {
        let dist = fresh_tmp("macos-dmg-atomic");
        let dmg_dest = dist.join(format!("TeamProxy-{VERSION}-macos-arm64.dmg"));
        let tmp_dmg = dmg_temp_path(&dmg_dest);

        // Temp DMG name must start with '.' (excluded from SHA256SUMS.txt) and keep '.dmg' extension
        // (required by hdiutil/codesign/notarytool/stapler/spctl).
        let tmp_name = tmp_dmg.file_name().unwrap().to_string_lossy();
        assert!(tmp_name.starts_with('.'), "tmp DMG must be dot-prefixed: {tmp_name}");
        assert!(tmp_name.ends_with(".dmg"), "tmp DMG must keep .dmg extension: {tmp_name}");
        assert!(
            !is_current_release_archive(&tmp_name),
            "tmp DMG must never match release archive checksum glob: {tmp_name}"
        );

        // Seed an existing good DMG from an earlier release build.
        fs::write(&dmg_dest, b"previous-good-dmg").unwrap();

        // 1. Mid-pipeline failure (e.g. notarization/stapler/spctl failure) after DMG bytes are
        //    written must preserve the previous good DMG and clean up the temporary file.
        let err = build_and_commit_macos_dmg(&dmg_dest, |work_dmg| {
            assert_eq!(work_dmg, tmp_dmg, "must build and verify in temp DMG path");
            fs::write(work_dmg, b"unverified-broken-dmg")?;
            bail!("notarytool 실패 (모의)")
        })
        .unwrap_err();
        assert!(err.to_string().contains("notarytool 실패"));
        assert_eq!(
            fs::read(&dmg_dest).unwrap(),
            b"previous-good-dmg",
            "existing good DMG must remain untouched when a new build/notarization fails"
        );
        assert!(!tmp_dmg.exists(), "temp DMG must be removed on failure");

        // 2. When no prior DMG exists and notarization fails, nothing enters SHA256SUMS.txt.
        fs::remove_file(&dmg_dest).unwrap();
        let _ = build_and_commit_macos_dmg(&dmg_dest, |work_dmg| {
            fs::write(work_dmg, b"failed-dmg")?;
            bail!("spctl 실패 (모의)")
        });
        assert!(!dmg_dest.exists());
        assert!(!tmp_dmg.exists());
        let sums = generate_checksums(&dist).unwrap();
        assert_eq!(
            fs::read_to_string(&sums).unwrap(),
            "",
            "failed DMG must never pollute SHA256SUMS.txt"
        );

        // 3. Full success atomically promotes the temp DMG into the final path.
        let out = build_and_commit_macos_dmg(&dmg_dest, |work_dmg| {
            assert_eq!(work_dmg, tmp_dmg);
            fs::write(work_dmg, b"verified-notarized-dmg")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(out, dmg_dest);
        assert_eq!(fs::read(&dmg_dest).unwrap(), b"verified-notarized-dmg");
        assert!(!tmp_dmg.exists());

        let _ = fs::remove_dir_all(&dist);
    }

    #[test]
    fn linux_full_package_rejects_mismatched_gui_and_cli_arches() {
        let err = plan_linux_package(
            Some("x86_64-unknown-linux-gnu"),
            false,
            Some("aarch64-unknown-linux-musl"),
            "linux",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("아키텍처") && err.contains("x64") && err.contains("arm64"),
            "mismatched GUI/CLI arch must be rejected: {err}"
        );
        // Matching architectures (e.g. x86_64 gnu GUI + x86_64 musl CLI) are allowed.
        let ok = plan_linux_package(
            Some("x86_64-unknown-linux-gnu"),
            false,
            Some("x86_64-unknown-linux-musl"),
            "linux",
        )
        .unwrap();
        assert_eq!(ok.archive, format!("TeamProxy-{VERSION}-linux-x64.tar.gz"));
    }

    #[test]
    fn windows_package_requires_windows_target_on_non_windows_host() {
        for host in ["macos", "linux"] {
            let err = plan_windows_package(None, host).unwrap_err().to_string();
            assert!(
                err.contains(host) && err.contains("--target"),
                "non-Windows host without --target must be rejected: {err}"
            );
            let ok = plan_windows_package(Some("x86_64-pc-windows-msvc"), host).unwrap();
            assert_eq!(ok.archive, format!("TeamProxy-{VERSION}-windows-x64.zip"));
        }
        assert!(plan_windows_package(None, "windows").is_ok());
        assert!(plan_windows_package(Some("x86_64-unknown-linux-gnu"), "windows").is_err());
    }

    #[test]
    fn macos_package_rejects_non_darwin_targets_and_non_macos_hosts() {
        for bad_target in ["x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"] {
            let err = plan_macos_package(Some(bad_target), "macos").unwrap_err().to_string();
            assert!(
                err.contains("-apple-darwin") && err.contains(bad_target),
                "non-darwin target must be rejected: {err}"
            );
        }
        assert!(plan_macos_package(None, "linux").is_err());
        assert!(plan_macos_package(Some("aarch64-apple-darwin"), "windows").is_err());
        let ok = plan_macos_package(Some("aarch64-apple-darwin"), "macos").unwrap();
        assert_eq!(ok.arch, "arm64");
        assert_eq!(ok.dmg_archive, format!("TeamProxy-{VERSION}-macos-arm64.dmg"));
        assert!(plan_macos_package(None, "macos").is_ok());
    }
}
