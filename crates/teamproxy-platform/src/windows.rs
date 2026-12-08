#![cfg(any(target_os = "windows", test))]
#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use crate::{ProcessIdentity, ServiceConfig, ServiceStatus};
use anyhow::{anyhow, Context, Result};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const PLATFORM_NAME: &str = "windows";

pub fn default_service_label(pool: &str) -> String {
    match pool {
        "cursor" => "teambuild".to_string(),
        other => format!("team{other}"),
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:\\"))
}

pub fn default_config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg);
        }
    }
    home_dir().join(".config")
}

pub fn default_bin_dir() -> PathBuf {
    home_dir().join(".local").join("bin")
}

fn local_app_data() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join("AppData").join("Local"))
}

pub fn default_log_dir() -> PathBuf {
    local_app_data().join("teamproxy").join("logs")
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn task_user() -> String {
    if let Ok(out) = Command::new("whoami").output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    std::env::var("USERNAME").unwrap_or_else(|_| "User".to_string())
}

/// Server wrapper the task runs: keeps one old log of up to 10 MB, runs the server, returns its exit code.
fn render_server_cmd(config: &ServiceConfig) -> String {
    let mut cmd_body = String::from("@echo off\r\nsetlocal\r\n");
    for (k, v) in &config.env {
        cmd_body.push_str(&format!("set \"{k}={v}\"\r\n"));
    }
    cmd_body.push_str(&format!("set \"LOG={}\"\r\n", config.log_path.to_string_lossy()));
    cmd_body.push_str(
        "if exist \"%LOG%\" for %%F in (\"%LOG%\") do if %%~zF GTR 10485760 move /y \"%LOG%\" \"%LOG%.1\" >nul\r\n",
    );
    let args = config
        .args
        .iter()
        .map(|a| format!("\"{}\"", a.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ");
    // `call` reads ERRORLEVEL after the server exits; a bare `exit /b` ends 0 under `cmd /c`.
    cmd_body.push_str(&format!(
        "\"{}\" {} >> \"%LOG%\" 2>&1 & call exit /b %%ERRORLEVEL%%\r\n",
        config.program.to_string_lossy(),
        args,
    ));
    cmd_body
}

/// wscript waits for the hidden cmd (`, 0, True`), so the task stays Running as long as the server and sees its exit code.
fn render_server_vbs(cmd_path: &Path) -> String {
    // cmd /s /c ""path"": the outer quotes are always the ones removed, whatever the path holds.
    format!(
        "Set shell = CreateObject(\"WScript.Shell\")\r\n\
         WScript.Quit shell.Run(\"cmd.exe /d /s /c \"\"\"\"{}\"\"\"\"\", 0, True)\r\n",
        cmd_path.to_string_lossy()
    )
}

/// PowerShell that prints the pids whose command line runs this task's `.vbs` or `.cmd` (wscript and cmd), never itself.
fn task_process_query(dir: &Path, label: &str) -> String {
    let lit = |p: PathBuf| p.to_string_lossy().replace('\'', "''");
    format!(
        "$n = @('{}', '{}'); Get-CimInstance Win32_Process | Where-Object {{ $c = $_.CommandLine; $_.ProcessId -ne $PID -and $c -and ($n | Where-Object {{ $c.IndexOf($_, [StringComparison]::OrdinalIgnoreCase) -ge 0 }}) }} | ForEach-Object {{ $_.ProcessId }}",
        lit(dir.join(format!("{label}-server.vbs"))),
        lit(dir.join(format!("{label}-server.cmd"))),
    )
}

fn render_task_xml(config: &ServiceConfig, user: &str, runner_cmd: &Path) -> String {
    let user = xml_escape(user);
    let cmd = xml_escape(&runner_cmd.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>TeamProxy ({pool})</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Enabled>true</Enabled>
    <Hidden>true</Hidden>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>9999</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>wscript.exe</Command>
      <Arguments>//B //Nologo "{cmd}"</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        pool = xml_escape(&config.pool)
    )
}

pub fn service_install(config: &ServiceConfig) -> Result<ServiceStatus> {
    if let Some(parent) = config.log_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let dir = local_app_data().join("teamproxy");
    fs::create_dir_all(&dir)?;

    let cmd_path = dir.join(format!("{}-server.cmd", config.label));
    let vbs_path = dir.join(format!("{}-server.vbs", config.label));
    let xml_path = dir.join(format!("{}-task.xml", config.label));

    // A running cmd re-reads its batch file after each command, and `/Run` below would start a second server.
    let _ = service_stop(&config.label);
    write_atomic_file(&cmd_path, render_server_cmd(config).as_bytes(), false)?;
    write_atomic_file(&vbs_path, render_server_vbs(&cmd_path).as_bytes(), false)?;

    let xml = render_task_xml(config, &task_user(), &vbs_path);
    write_atomic_file(&xml_path, xml.as_bytes(), false)?;

    let out = Command::new("schtasks")
        .args([
            "/Create",
            "/TN",
            &config.label,
            "/XML",
            &xml_path.to_string_lossy(),
            "/F",
        ])
        .output()
        .context("failed to run schtasks /Create")?;
    if !out.status.success() {
        return Err(anyhow!(
            "schtasks /Create failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let _ = service_start(&config.label);
    service_status(&config.label)
}

pub fn service_uninstall(label: &str) -> Result<()> {
    let _ = service_stop(label);
    let _ = Command::new("schtasks")
        .args(["/Delete", "/TN", label, "/F"])
        .status();
    let dir = local_app_data().join("teamproxy");
    for suffix in ["-server.cmd", "-server.vbs", "-task.xml"] {
        let p = dir.join(format!("{label}{suffix}"));
        if p.exists() {
            let _ = fs::remove_file(p);
        }
    }
    Ok(())
}

/// Inspect `<Enabled>` inside the task XML so a disabled task is never misreported as enabled.
pub fn parse_task_xml_enabled(xml: &str) -> bool {
    if let Some(settings_start) = xml.find("<Settings>") {
        let rest = &xml[settings_start..];
        if let Some(end) = rest.find("</Settings>") {
            let settings = &rest[..end];
            if let Some(s) = settings.find("<Enabled>") {
                let after = &settings[s + "<Enabled>".len()..];
                if let Some(e) = after.find("</Enabled>") {
                    return after[..e].trim().eq_ignore_ascii_case("true");
                }
            }
        }
    }
    true
}

pub fn service_status(label: &str) -> Result<ServiceStatus> {
    let xml_out = Command::new("schtasks")
        .args(["/Query", "/TN", label, "/XML"])
        .output()
        .context("failed to run schtasks /Query /XML")?;
    if !xml_out.status.success() {
        return Ok(ServiceStatus {
            label: label.to_string(),
            installed: false,
            enabled: false,
            running: false,
            pid: None,
            detail: None,
        });
    }
    let xml_text = String::from_utf8_lossy(&xml_out.stdout);
    let enabled = parse_task_xml_enabled(&xml_text);

    let list_out = Command::new("schtasks")
        .args(["/Query", "/TN", label, "/FO", "LIST", "/V"])
        .output()
        .ok();
    let running = list_out
        .as_ref()
        .map(|o| {
            let text = String::from_utf8_lossy(&o.stdout);
            text.lines().any(|line| {
                let lower = line.to_ascii_lowercase();
                (lower.contains("status:") || lower.contains("상태:"))
                    && (lower.contains("running") || lower.contains("실행 중"))
            })
        })
        .unwrap_or(false);

    Ok(ServiceStatus {
        label: label.to_string(),
        installed: true,
        enabled,
        running,
        pid: None,
        detail: Some(if enabled { "schtasks enabled" } else { "schtasks disabled" }.to_string()),
    })
}

pub fn service_start(label: &str) -> Result<()> {
    let out = Command::new("schtasks")
        .args(["/Run", "/TN", label])
        .output()
        .context("schtasks /Run failed")?;
    if !out.status.success() {
        return Err(anyhow!(
            "schtasks /Run failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

pub fn service_stop(label: &str) -> Result<()> {
    // `/End` ends only the task's wscript; the cmd and server under it would keep the port, so end that tree first.
    let query = task_process_query(&local_app_data().join("teamproxy"), label);
    if let Ok(out) = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &query])
        .output()
    {
        for pid in String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.trim().parse::<u32>().ok())
        {
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .output();
        }
    }
    let out = Command::new("schtasks")
        .args(["/End", "/TN", label])
        .output()
        .context("schtasks /End failed")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !stderr.to_ascii_lowercase().contains("not currently running") {
            return Err(anyhow!("schtasks /End failed: {}", stderr.trim()));
        }
    }
    Ok(())
}

pub fn service_restart(label: &str) -> Result<()> {
    let _ = service_stop(label);
    thread::sleep(Duration::from_millis(500));
    service_start(label)
}

pub fn read_keychain_secret(service: &str, account: &str) -> Result<Option<String>> {
    let file = local_app_data()
        .join("teamproxy")
        .join("secrets")
        .join(format!("{service}_{account}"));
    if file.is_file() {
        let val = fs::read_to_string(&file)?.trim().to_string();
        if !val.is_empty() {
            return Ok(Some(val));
        }
    }
    Ok(None)
}

pub fn open_browser(url: &str) -> Result<()> {
    Command::new("cmd")
        .args(["/c", "start", "", url])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to launch browser via cmd /c start")?;
    Ok(())
}

fn query_win_process(pid: u32) -> Option<(String, String)> {
    let script = format!(
        "$p = Get-CimInstance Win32_Process -Filter \"ProcessId = {pid}\"; if ($p) {{ Write-Output \"$($p.CreationDate)|$($p.CommandLine)\" }}"
    );
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if line.is_empty() {
        return None;
    }
    let mut parts = line.splitn(2, '|');
    let creation = parts.next()?.trim().to_string();
    let cmd = parts.next().unwrap_or("").trim().to_string();
    Some((creation, cmd))
}

pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let out = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output();
    if let Ok(o) = out {
        if o.status.success() {
            let text = String::from_utf8_lossy(&o.stdout);
            return text.contains(&format!("\"{pid}\""));
        }
    }
    false
}

pub fn process_start_token(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    query_win_process(pid).map(|(creation, _)| format!("win:{creation}"))
}

pub fn terminate_verified_process(expected: &ProcessIdentity) -> Result<bool> {
    if !is_process_alive(expected.pid) {
        return Ok(false);
    }
    let info = query_win_process(expected.pid);
    if let Some(ref want_token) = expected.start_token {
        let actual = info.as_ref().map(|(c, _)| format!("win:{c}"));
        if actual.as_deref() != Some(want_token.as_str()) {
            return Err(anyhow!(
                "refused to terminate pid {}: start token mismatch",
                expected.pid
            ));
        }
    }
    if let Some(ref needle) = expected.command_contains {
        let actual = info.as_ref().map(|(_, cmd)| cmd.as_str()).unwrap_or("");
        if !actual.contains(needle) {
            return Err(anyhow!(
                "refused to terminate pid {}: command line mismatch",
                expected.pid
            ));
        }
    }
    let status = Command::new("taskkill")
        .args(["/PID", &expected.pid.to_string(), "/T", "/F"])
        .status()
        .context("taskkill failed")?;
    Ok(status.success())
}

pub fn send_sighup(_pid: u32) -> Result<bool> {
    // Windows has no SIGHUP; callers fall back to HTTP POST /teamclaude/accounts/sync.
    Ok(false)
}

pub fn write_atomic_file(path: &Path, content: &[u8], _secret_mode: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let tmp = path.with_file_name(format!(".{file_name}.tmp-{}-{stamp}", std::process::id()));
    {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(content)?;
        f.sync_all()?;
    }
    // Windows AV / search indexer retry loop (~1.4s total across 8 attempts).
    let mut last_err = None;
    for attempt in 1..=8u64 {
        match fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt < 8 {
                    thread::sleep(Duration::from_millis(50 * attempt));
                }
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err
        .map(anyhow::Error::from)
        .unwrap_or_else(|| anyhow!("atomic rename failed")))
}

pub fn create_multicall_link(target_bin: &Path, bin_dir: &Path, alias_name: &str) -> Result<PathBuf> {
    fs::create_dir_all(bin_dir)?;
    let shim_path = bin_dir.join(format!("{alias_name}.cmd"));
    let prefix = match alias_name {
        "teamcodex" => "codex",
        "teamagy" => "agy",
        "teamgrok" => "grok",
        "teambuild" | "teamcursor" => "cursor",
        _ => "",
    };
    let line = if prefix.is_empty() {
        format!("@echo off\r\n\"{}\" %*\r\n", target_bin.to_string_lossy())
    } else {
        format!(
            "@echo off\r\n\"{}\" {} %*\r\n",
            target_bin.to_string_lossy(),
            prefix
        )
    };
    write_atomic_file(&shim_path, line.as_bytes(), false)?;
    Ok(shim_path)
}

pub fn remove_multicall_link(bin_dir: &Path, alias_name: &str) -> Result<bool> {
    let shim_path = bin_dir.join(format!("{alias_name}.cmd"));
    if shim_path.exists() {
        fs::remove_file(&shim_path)?;
        return Ok(true);
    }
    Ok(false)
}

pub fn resolve_binary_in_path(name: &str) -> Option<PathBuf> {
    let candidate = PathBuf::from(name);
    if name.contains('\\') || name.contains('/') {
        return candidate.is_file().then_some(candidate);
    }
    let path_var = std::env::var_os("PATH")?;
    let exts = ["", ".exe", ".com", ".cmd", ".bat"];
    for dir in std::env::split_paths(&path_var) {
        for ext in exts {
            let p = dir.join(format!("{name}{ext}"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

pub fn default_tailscale_bin() -> PathBuf {
    let default_path = PathBuf::from("C:\\Program Files\\Tailscale\\tailscale.exe");
    if default_path.exists() {
        default_path
    } else {
        PathBuf::from("tailscale.exe")
    }
}

pub fn default_cursor_auth_file() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join("AppData").join("Roaming"))
        .join("Cursor")
        .join("auth.json")
}

pub fn default_agy_bin_candidates() -> Vec<PathBuf> {
    vec![local_app_data().join("agy").join("bin").join("agy.exe")]
}

pub fn default_codex_bin_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let triple = if cfg!(target_arch = "aarch64") {
        "aarch64-pc-windows-msvc"
    } else {
        "x86_64-pc-windows-msvc"
    };
    let plat = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
        let npm_openai = appdata.join("npm").join("node_modules").join("@openai");
        out.push(
            npm_openai
                .join("codex")
                .join("node_modules")
                .join("@openai")
                .join(format!("codex-win32-{plat}"))
                .join("vendor")
                .join(triple)
                .join("bin")
                .join("codex.exe"),
        );
        out.push(
            npm_openai
                .join(format!("codex-win32-{plat}"))
                .join("vendor")
                .join(triple)
                .join("bin")
                .join("codex.exe"),
        );
        out.push(
            npm_openai
                .join("codex")
                .join("vendor")
                .join(triple)
                .join("bin")
                .join("codex.exe"),
        );
    }
    out
}

pub fn find_system_cjk_font() -> Option<crate::SystemCjkFont> {
    let windir = std::env::var_os("WINDIR")
        .or_else(|| std::env::var_os("SystemRoot"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let fonts_dir = windir.join("Fonts");
    let candidates: &[(&str, &'static str)] = &[
        ("malgun.ttf", "Malgun Gothic"),
        ("malgunbd.ttf", "Malgun Gothic"),
        ("gulim.ttc", "Gulim"),
        ("batang.ttc", "Batang"),
    ];
    for (file, family) in candidates {
        let path = fonts_dir.join(file);
        if let Ok(bytes) = fs::read(&path) {
            if !bytes.is_empty() {
                return Some(crate::SystemCjkFont {
                    family,
                    path,
                    bytes,
                });
            }
        }
    }
    None
}

const WIN_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const WIN_RUN_VALUE: &str = "TeamProxy";

pub fn autostart_enable(gui_bin: &Path) -> Result<()> {
    let cmd_data = format!("\"{}\" --minimized", gui_bin.to_string_lossy());
    let output = Command::new("reg.exe")
        .args([
            "add",
            WIN_RUN_KEY,
            "/v",
            WIN_RUN_VALUE,
            "/t",
            "REG_SZ",
            "/d",
            &cmd_data,
            "/f",
        ])
        .output()
        .context("failed to invoke reg.exe add for autostart")?;
    if !output.status.success() {
        anyhow::bail!(
            "Windows autostart registration failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

pub fn autostart_disable() -> Result<()> {
    let _ = Command::new("reg.exe")
        .args(["delete", WIN_RUN_KEY, "/v", WIN_RUN_VALUE, "/f"])
        .output();
    Ok(())
}

pub fn autostart_status() -> bool {
    Command::new("reg.exe")
        .args(["query", WIN_RUN_KEY, "/v", WIN_RUN_VALUE])
        .output()
        .is_ok_and(|o| o.status.success())
}

pub(crate) struct SignalWatcher;

impl SignalWatcher {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) async fn next(&mut self) -> crate::ProcessSignal {
        let _ = tokio::signal::ctrl_c().await;
        crate::ProcessSignal::Shutdown
    }
}

pub(crate) fn activate_current_app() {}

pub(crate) fn register_app_reopen_handler(_callback: std::sync::Arc<dyn Fn() + Send + Sync>) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> ServiceConfig {
        ServiceConfig {
            pool: "claude".to_string(),
            label: "teamclaude".to_string(),
            program: PathBuf::from(r"C:\Users\u\.local\bin\teamproxy.exe"),
            args: vec!["claude".to_string(), "server".to_string()],
            env: vec![("TEAMCLAUDE_CONFIG".to_string(), r"C:\Users\u\.config\teamclaude.json".to_string())],
            log_path: PathBuf::from(r"C:\Users\u\AppData\Local\teamproxy\logs\claude.log"),
        }
    }

    #[test]
    fn server_vbs_waits_for_the_hidden_cmd_and_returns_its_exit_code() {
        let vbs = render_server_vbs(Path::new(r"C:\Users\u\AppData\Local\teamproxy\teamclaude-server.cmd"));
        assert_eq!(
            vbs,
            "Set shell = CreateObject(\"WScript.Shell\")\r\n\
             WScript.Quit shell.Run(\"cmd.exe /d /s /c \"\"\"\"C:\\Users\\u\\AppData\\Local\\teamproxy\\teamclaude-server.cmd\"\"\"\"\", 0, True)\r\n"
        );
    }

    #[test]
    fn server_cmd_rotates_log_and_passes_server_exit_code() {
        let cmd = render_server_cmd(&sample_config());
        assert!(cmd.starts_with("@echo off\r\nsetlocal\r\n"));
        assert!(cmd.contains("set \"TEAMCLAUDE_CONFIG=C:\\Users\\u\\.config\\teamclaude.json\"\r\n"));
        assert!(cmd.contains("set \"LOG=C:\\Users\\u\\AppData\\Local\\teamproxy\\logs\\claude.log\"\r\n"));
        assert!(cmd.contains(
            "if exist \"%LOG%\" for %%F in (\"%LOG%\") do if %%~zF GTR 10485760 move /y \"%LOG%\" \"%LOG%.1\" >nul\r\n"
        ));
        assert!(cmd.ends_with(
            "\"C:\\Users\\u\\.local\\bin\\teamproxy.exe\" \"claude\" \"server\" >> \"%LOG%\" 2>&1 & call exit /b %%ERRORLEVEL%%\r\n"
        ));
        assert!(!cmd.replace("\r\n", "").contains('\n'), "cmd lines must be CRLF");
    }

    #[test]
    fn task_xml_runs_wscript_in_batch_mode_on_the_vbs() {
        let xml = render_task_xml(&sample_config(), r"PC\u", Path::new(r"C:\t\teamclaude-server.vbs"));
        assert!(xml.contains("<Command>wscript.exe</Command>"));
        assert!(xml.contains("<Arguments>//B //Nologo \"C:\\t\\teamclaude-server.vbs\"</Arguments>"));
        assert!(xml.contains("<UserId>PC\\u</UserId>"));
        assert!(parse_task_xml_enabled(&xml));
    }

    #[test]
    fn task_process_query_matches_only_this_tasks_scripts_and_not_itself() {
        let dir = Path::new(r"C:\Users\o'k\AppData\Local\teamproxy");
        let q = task_process_query(dir, "teamagy");
        for name in ["teamagy-server.vbs", "teamagy-server.cmd"] {
            let quoted = dir.join(name).to_string_lossy().replace('\'', "''");
            assert!(q.contains(&format!("'{quoted}'")), "{q}");
        }
        assert!(q.contains(r"o''k"));
        assert!(q.contains("$_.ProcessId -ne $PID"));
        assert!(q.contains("OrdinalIgnoreCase"));
    }
}
