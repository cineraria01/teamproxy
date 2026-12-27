#![cfg(target_os = "windows")]

use crate::windows_render::{
    cmd_can_start, cmd_path_value, handover_server_cmd, server_cmd_program,
    CmdHost, encode_powershell_encoded_command, encode_utf16le_bom,
    format_detached_powershell_command_line, format_task_user_from_env,
    has_active_staged_handover_in_dir, is_teamproxy_multicall_shim,
    parse_scheduled_service_membership, parse_task_state, parse_whoami_sid, parse_win_process,
    render_detached_service_handover_ps, render_multicall_shim,
    render_server_cmd, render_server_vbs, render_task_xml, resolve_handover_log_path,
    restart_windows_service_with, scheduled_service_membership_query, stop_windows_service_with,
    toast_invocation, task_action_query, task_files, task_runs_process_from_query, task_script_owner, task_state_query, task_tree_pids_from_query, win_process_query,
    win_process_table_query, win_start_token, win_start_token_for, windows_service_status,
    PreviousTask, TaskRegistrar, TaskScriptOwner, TaskState, WinProcessInfo, WindowsRestartRunner, WindowsStopRunner,
    WINDOWS_POWERSHELL_REL_PATH,
};
use crate::{ProcessIdentity, ServiceConfig, ServiceDefinition, ServiceStatus};
use anyhow::{anyhow, Context, Result};
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

pub const PLATFORM_NAME: &str = "windows";

/// Restart interval Windows Task Scheduler enforces via `<RestartOnFailure><Interval>`
/// in `windows_render::render_task_xml`.
pub const SUPERVISOR_RESTART_INTERVAL: Duration =
    Duration::from_secs(crate::windows_render::TASK_RESTART_INTERVAL_SECS);

/// Win32 `CREATE_NO_WINDOW` creation flag preventing console child processes
/// (`schtasks`, `tasklist`, `reg.exe`, `powershell`, `teamproxy.exe`) from flashing
/// black CMD windows when invoked from the GUI.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn hidden_command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.stdin(Stdio::null());
    cmd
}

pub(crate) fn configure_hidden_command(cmd: &mut Command) {
    cmd.creation_flags(CREATE_NO_WINDOW);
}

pub(crate) fn configure_hidden_tokio_command(cmd: &mut tokio::process::Command) {
    cmd.creation_flags(CREATE_NO_WINDOW);
}

pub(crate) fn hand_over_process(cmd: &mut Command) -> std::io::Result<i32> {
    // No exec on Windows: run the program to completion and pass its exit code on.
    cmd.status().map(|s| s.code().unwrap_or(1))
}

/// The console on stdin with echo, line editing and Ctrl-C processing off, until dropped.
pub(crate) struct HiddenInput {
    saved: u32,
}

impl HiddenInput {
    pub(crate) fn begin() -> std::io::Result<Self> {
        const ENABLE_PROCESSED_INPUT: u32 = 0x1;
        const ENABLE_LINE_INPUT: u32 = 0x2;
        const ENABLE_ECHO_INPUT: u32 = 0x4;
        let mut saved = 0u32;
        // SAFETY: `saved` is a live u32 for the call; the handle is this process's own stdin.
        if unsafe { GetConsoleMode(stdin_handle(), &mut saved) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        set_stdin_mode(saved & !(ENABLE_PROCESSED_INPUT | ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT))?;
        Ok(Self { saved })
    }
}

impl Drop for HiddenInput {
    fn drop(&mut self) {
        let _ = set_stdin_mode(self.saved);
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn GetStdHandle(std_handle: u32) -> *mut std::ffi::c_void;
    fn GetConsoleMode(console: *mut std::ffi::c_void, mode: *mut u32) -> i32;
    fn SetConsoleMode(console: *mut std::ffi::c_void, mode: u32) -> i32;
}

fn stdin_handle() -> *mut std::ffi::c_void {
    const STD_INPUT_HANDLE: u32 = -10i32 as u32;
    // SAFETY: no pointers go in; an invalid handle only makes the console calls fail.
    unsafe { GetStdHandle(STD_INPUT_HANDLE) }
}

fn set_stdin_mode(mode: u32) -> std::io::Result<()> {
    // SAFETY: plain values only; the handle is this process's own stdin.
    if unsafe { SetConsoleMode(stdin_handle(), mode) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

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

fn task_user() -> String {
    let domain = std::env::var("USERDOMAIN").ok();
    let user = std::env::var("USERNAME").ok();
    if let Some(id) = format_task_user_from_env(domain.as_deref(), user.as_deref()) {
        return id;
    }
    if let Some(sid) = current_user_sid() {
        return sid;
    }
    if let Ok(out) = hidden_command("whoami").output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() && !s.contains('\u{FFFD}') {
                return s;
            }
        }
    }
    "User".to_string()
}

/// What a finished install replaced ([`crate::ServiceInstallUndo`]).
#[derive(Debug)]
pub(crate) struct InstallUndo(PreviousTask);

impl InstallUndo {
    pub(crate) fn undo(self) -> Result<Vec<String>> {
        self.0.put_back(&mut OsTaskRegistrar)
    }
}

struct OsTaskRegistrar;

impl TaskRegistrar for OsTaskRegistrar {
    fn stop(&mut self, label: &str) -> Result<()> {
        service_stop(label)
    }

    fn uninstall(&mut self, label: &str) -> Result<()> {
        service_uninstall(label)
    }

    fn create(&mut self, label: &str, xml: &Path) -> Result<()> {
        run_schtasks(&["/Create", "/TN", label, "/XML", &xml.to_string_lossy(), "/F"])
    }

    fn disable(&mut self, label: &str) -> Result<()> {
        run_schtasks(&["/Change", "/TN", label, "/DISABLE"])
    }

    fn start(&mut self, label: &str) -> Result<()> {
        service_start(label)
    }
}

fn run_schtasks(args: &[&str]) -> Result<()> {
    let verb = args.first().copied().unwrap_or_default();
    let out = hidden_command("schtasks")
        .args(args)
        .output()
        .with_context(|| format!("failed to run schtasks {verb}"))?;
    if !out.status.success() {
        return Err(anyhow!("schtasks {verb} failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(())
}

pub fn service_install(config: &ServiceConfig) -> Result<(ServiceStatus, InstallUndo)> {
    if let Some(parent) = config.log_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let dir = local_app_data().join("teamproxy");
    fs::create_dir_all(&dir)?;
    let [cmd_path, vbs_path, xml_path] = task_files(&dir, &config.label);

    // Render first: a value that cannot be written safely stops the install before anything changes.
    let server_cmd = render_server_cmd(config)?;
    let server_vbs = render_server_vbs(&cmd_path)?;
    let previous = PreviousTask::read(&dir, &config.label, query_task_state(&config.label)?)?;
    // A running cmd re-reads its batch file after each command, and `/Run` below would start a second server.
    service_stop(&config.label)?;
    write_atomic_file(&cmd_path, server_cmd.as_bytes(), false)?;
    // wscript and `schtasks /XML` read UTF-16LE+BOM regardless of the ANSI code page (non-ASCII user paths).
    write_atomic_file(&vbs_path, &encode_utf16le_bom(&server_vbs), false)?;

    let xml = render_task_xml(config, &task_user(), &vbs_path);
    write_atomic_file(&xml_path, &encode_utf16le_bom(&xml), false)?;

    OsTaskRegistrar.create(&config.label, &xml_path)?;
    service_start(&config.label)
        .with_context(|| format!("scheduled task {} was registered but did not start", config.label))?;
    Ok((service_status(&config.label)?, InstallUndo(previous)))
}

pub fn service_uninstall(label: &str) -> Result<()> {
    // Stopping is idempotent for a missing or idle task; a task that keeps running is an error,
    // since deleting it would orphan the server on the port.
    service_stop(label)?;
    let out = hidden_command("schtasks")
        .args(["/Delete", "/TN", label, "/F"])
        .output()
        .context("failed to run schtasks /Delete")?;
    // `/Delete` reports a missing task with a localized message: only that case is fine.
    if !out.status.success() && query_task_state(label)? != TaskState::Missing {
        return Err(anyhow!(
            "schtasks /Delete failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let dir = local_app_data().join("teamproxy");
    for p in task_files(&dir, label) {
        match fs::remove_file(&p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(anyhow!(e).context(format!("failed to remove {}", p.display())));
            }
            _ => {}
        }
    }
    Ok(())
}

/// The config the server `.cmd` of `label` sets, expanded as cmd reads it (UTF-8, see
/// `render_server_cmd`); one that is not an absolute path there counts as none.
pub fn service_definition(label: &str) -> ServiceDefinition {
    let dir = local_app_data().join("teamproxy");
    let Ok(action) = query_task(&task_action_query(label)) else {
        return ServiceDefinition::Unknown;
    };
    match task_script_owner(&action, &dir, label) {
        TaskScriptOwner::Elsewhere => ServiceDefinition::Unknown,
        owner => match fs::read(dir.join(format!("{label}-server.cmd"))) {
            Ok(text) => ServiceDefinition::new(
                cmd_path_value(&String::from_utf8_lossy(&text), crate::SERVICE_CONFIG_ENV, &OsCmdHost),
                Some(default_config_dir()),
            ),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => ServiceDefinition::Unknown,
            // A task that starts the server without our script opens this user's default config.
            Err(_) if owner == TaskScriptOwner::Ours => ServiceDefinition::DefaultsIn(default_config_dir()),
            Err(_) => ServiceDefinition::Absent,
        },
    }
}

/// UTF-8 output of a `Get-ScheduledTask` PowerShell query.
fn query_task(script: &str) -> Result<String> {
    let out = hidden_command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .context("failed to run powershell Get-ScheduledTask")?;
    if !out.status.success() {
        return Err(anyhow!(
            "Get-ScheduledTask failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// State of the scheduled task from `Get-ScheduledTask` (locale-independent enum name).
fn query_task_state(label: &str) -> Result<TaskState> {
    Ok(parse_task_state(&query_task(&task_state_query(label))?))
}

pub fn service_status(label: &str) -> Result<ServiceStatus> {
    let state = query_task_state(label)?;
    let dir = local_app_data().join("teamproxy");
    let active_handover = has_active_staged_handover_in_dir(
        &dir,
        label,
        std::time::SystemTime::now(),
        SUPERVISOR_RESTART_INTERVAL,
    );
    Ok(windows_service_status(label, state, active_handover))
}

pub fn service_status_for_display(label: &str) -> Result<ServiceStatus> {
    service_status(label)
}

pub fn service_start(label: &str) -> Result<()> {
    let out = hidden_command("schtasks")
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

/// The [`win_process_table_query`] of every process on this machine.
fn query_process_table() -> Result<std::process::Output> {
    hidden_command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &win_process_table_query()])
        .output()
        .context("failed to run powershell Get-CimInstance Win32_Process")
}

pub fn service_runs_process(label: &str, pid: u32) -> Option<bool> {
    let out = query_process_table().ok()?;
    let dir = local_app_data().join("teamproxy");
    task_runs_process_from_query(out.status.success(), &String::from_utf8_lossy(&out.stdout), pid, &dir, label)
}

struct OsWindowsStopRunner {
    killed_pids: Vec<u32>,
}

impl WindowsStopRunner for OsWindowsStopRunner {
    fn collect_target_pids(&mut self, dir: &Path, label: &str) -> Result<Vec<u32>> {
        let out = query_process_table()?;
        task_tree_pids_from_query(
            out.status.success(),
            &String::from_utf8_lossy(&out.stdout),
            &String::from_utf8_lossy(&out.stderr),
            std::process::id(),
            dir,
            label,
        )
    }

    fn schtasks_end(&mut self, label: &str) -> Result<(bool, String)> {
        let out = hidden_command("schtasks")
            .args(["/End", "/TN", label])
            .output()
            .context("schtasks /End failed")?;
        Ok((
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ))
    }

    fn query_task_state(&mut self, label: &str) -> Result<TaskState> {
        query_task_state(label)
    }

    fn is_process_alive(&mut self, pid: u32) -> bool {
        is_process_alive(pid)
    }

    fn kill_process_tree(&mut self, pid: u32) {
        let _ = hidden_command("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .output();
        self.killed_pids.push(pid);
    }
}

pub fn service_stop(label: &str) -> Result<()> {
    let dir = local_app_data().join("teamproxy");
    let mut runner = OsWindowsStopRunner { killed_pids: Vec::new() };
    stop_windows_service_with(&dir, label, &mut runner)?;
    // `taskkill /F` can return slightly before the kernel reaps the processes and releases the port.
    for _ in 0..40 {
        if runner.killed_pids.iter().all(|&pid| !is_process_alive(pid)) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

struct OsWindowsRestartRunner;

impl WindowsRestartRunner for OsWindowsRestartRunner {
    fn stop(&mut self, label: &str) -> Result<()> {
        service_stop(label)
    }

    fn read_cmd(&mut self, cmd_path: &Path) -> Option<String> {
        fs::read_to_string(cmd_path).ok()
    }

    fn write_cmd(&mut self, cmd_path: &Path, content: &str) -> Result<()> {
        write_atomic_file(cmd_path, content.as_bytes(), false)
    }

    fn record_cmd_upgrade_failure(
        &mut self,
        log_path: &Path,
        cmd_path: &Path,
        label: &str,
        err: &anyhow::Error,
    ) {
        if let Some(parent) = log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut file) = open_private_log_file(log_path) {
            let _ = write!(
                file,
                "[service-restart] WARN: failed to upgrade '{}' for scheduled task '{}': {err:#}; starting with existing .cmd\r\n",
                cmd_path.display(),
                label,
            );
        }
    }

    fn query_task_state(&mut self, label: &str) -> Result<TaskState> {
        query_task_state(label)
    }

    fn sleep_poll(&mut self) {
        thread::sleep(Duration::from_millis(100));
    }

    fn start(&mut self, label: &str) -> Result<()> {
        service_start(label)
    }
}

/// The real environment and file system, for the `.cmd` path checks.
struct OsCmdHost;

impl CmdHost for OsCmdHost {
    fn env_var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }
}

pub fn service_restart(config: &ServiceConfig) -> Result<()> {
    let dir = local_app_data().join("teamproxy");
    let mut runner = OsWindowsRestartRunner;
    restart_windows_service_with(&dir, config, &mut runner, &OsCmdHost)
}

/// Why the installed `{label}-server.cmd` cannot start the server: its program, with variables
/// expanded as cmd would, is not a file. `None` when there is no `.cmd` or it is fine.
pub fn service_definition_problem(label: &str) -> Option<String> {
    let cmd_path = local_app_data()
        .join("teamproxy")
        .join(format!("{label}-server.cmd"));
    let cmd = String::from_utf8_lossy(&fs::read(&cmd_path).ok()?).into_owned();
    match server_cmd_program(&cmd, &OsCmdHost) {
        Some(program) if cmd_can_start(&program, &OsCmdHost) => None,
        Some(program) => Some(format!(
            "{}의 실행 파일 '{}'을(를) cmd가 시작할 수 없습니다 (파일이 없거나 절대 경로가 아니거나 \\\\?\\ 경로)",
            cmd_path.display(),
            program.display()
        )),
        None => Some(format!("{}에서 서버 실행 줄을 읽을 수 없습니다", cmd_path.display())),
    }
}

fn system_powershell_exe() -> PathBuf {
    if let Some(root) = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("WINDIR")) {
        let candidate = PathBuf::from(root).join(WINDOWS_POWERSHELL_REL_PATH);
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("powershell.exe")
}

fn probe_current_scheduled_service_uncached(pool: &str) -> Option<String> {
    let label = default_service_label(pool);
    let query = scheduled_service_membership_query(&label);
    let out = hidden_command(system_powershell_exe())
        .args(["-NoProfile", "-NonInteractive", "-Command", &query])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let dir = local_app_data().join("teamproxy");
    parse_scheduled_service_membership(
        &String::from_utf8_lossy(&out.stdout),
        std::process::id(),
        &dir,
        &label,
    )
    .then_some(label)
}

pub fn detect_current_scheduled_service(pool: &str) -> Option<String> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    // Process ancestry is immutable for the lifetime of this server process: measure at most once
    // per pool (at the top of `cmd_server`) so later calls inside async `start_proxy_server`
    // return from memory without spawning a second PowerShell CIM query.
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(cached) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(pool)
        .cloned()
    {
        return cached;
    }
    let measured = probe_current_scheduled_service_uncached(pool);
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(pool.to_string(), measured.clone());
    measured
}

/// Spawn a detached PowerShell `-EncodedCommand` helper via `CreateProcessW` with
/// `bInheritHandles = 0` (`FALSE`).
///
/// Rust's `std::process::Command` sets `bInheritHandles = TRUE` whenever `Stdio::null()` is
/// configured, which duplicates `cmd.exe`'s redirected `>> "%LOG%" 2>&1` handle (opened without
/// `FILE_SHARE_WRITE`) into the child helper process. If the helper inherits that handle, `%LOG%`
/// stays write-locked even after the old `cmd.exe` and server exit — blocking both the helper's
/// own `AppendAllText($logPath, ...)` diagnostic log lines and an un-upgraded one-shot `.cmd`
/// fallback's `>> "%LOG%"` redirection on `schtasks /Run`.
fn spawn_detached_powershell_uninherited(program: &Path, encoded_command: &str) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        lp_reserved: *mut u16,
        lp_desktop: *mut u16,
        lp_title: *mut u16,
        dw_x: u32,
        dw_y: u32,
        dw_x_size: u32,
        dw_y_size: u32,
        dw_x_count_chars: u32,
        dw_y_count_chars: u32,
        dw_fill_attribute: u32,
        dw_flags: u32,
        w_show_window: u16,
        cb_reserved2: u16,
        lp_reserved2: *mut u8,
        h_std_input: *mut std::ffi::c_void,
        h_std_output: *mut std::ffi::c_void,
        h_std_error: *mut std::ffi::c_void,
    }

    #[repr(C)]
    struct ProcessInformation {
        h_process: *mut std::ffi::c_void,
        h_thread: *mut std::ffi::c_void,
        dw_process_id: u32,
        dw_thread_id: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateProcessW(
            lp_application_name: *const u16,
            lp_command_line: *mut u16,
            lp_process_attributes: *const std::ffi::c_void,
            lp_thread_attributes: *const std::ffi::c_void,
            b_inherit_handles: i32,
            dw_creation_flags: u32,
            lp_environment: *const std::ffi::c_void,
            lp_current_directory: *const u16,
            lp_startup_info: *const StartupInfoW,
            lp_process_information: *mut ProcessInformation,
        ) -> i32;
        fn CloseHandle(object: *mut std::ffi::c_void) -> i32;
    }

    let cmd_line_str = format_detached_powershell_command_line(program, encoded_command)?;
    let app_wide: Option<Vec<u16>> = program
        .is_absolute()
        .then(|| program.as_os_str().encode_wide().chain(std::iter::once(0)).collect());
    let mut cmd_wide: Vec<u16> = OsStr::new(&cmd_line_str)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let si = StartupInfoW {
        cb: std::mem::size_of::<StartupInfoW>() as u32,
        lp_reserved: ptr::null_mut(),
        lp_desktop: ptr::null_mut(),
        lp_title: ptr::null_mut(),
        dw_x: 0,
        dw_y: 0,
        dw_x_size: 0,
        dw_y_size: 0,
        dw_x_count_chars: 0,
        dw_y_count_chars: 0,
        dw_fill_attribute: 0,
        dw_flags: 0,
        w_show_window: 0,
        cb_reserved2: 0,
        lp_reserved2: ptr::null_mut(),
        h_std_input: ptr::null_mut(),
        h_std_output: ptr::null_mut(),
        h_std_error: ptr::null_mut(),
    };
    let mut pi = ProcessInformation {
        h_process: ptr::null_mut(),
        h_thread: ptr::null_mut(),
        dw_process_id: 0,
        dw_thread_id: 0,
    };

    let ok = unsafe {
        CreateProcessW(
            app_wide.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
            cmd_wide.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            /* b_inherit_handles = */ 0,
            CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
            ptr::null(),
            ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    unsafe {
        let _ = CloseHandle(pi.h_thread);
        let _ = CloseHandle(pi.h_process);
    }
    Ok(())
}

pub fn hand_over_service_restart(fallback: &ServiceConfig) -> Result<()> {
    let dir = local_app_data().join("teamproxy");
    fs::create_dir_all(&dir)?;
    let cmd_path = dir.join(format!("{}-server.cmd", fallback.label));
    let existing = fs::read_to_string(&cmd_path).ok();
    let (new_cmd, warning) = handover_server_cmd(existing.as_deref(), fallback, &OsCmdHost)?;
    let log_path = resolve_handover_log_path(&new_cmd, &fallback.log_path, &OsCmdHost);
    if let Some(reason) = warning {
        if let Ok(mut file) = open_private_log_file(&log_path) {
            let _ = write!(
                file,
                "[upgrade-handover] WARN: kept '{}' for scheduled task '{}': {reason}\r\n",
                cmd_path.display(),
                fallback.label,
            );
        }
    }
    let self_pid = std::process::id();
    let staged_path = dir.join(format!(".{}-server.cmd.next-{self_pid}", fallback.label));
    write_atomic_file(&staged_path, new_cmd.as_bytes(), false)?;

    let ps_script = render_detached_service_handover_ps(
        self_pid,
        &dir,
        &fallback.label,
        &staged_path,
        &cmd_path,
        &log_path,
    );
    let encoded = encode_powershell_encoded_command(&ps_script);
    if let Err(err) = spawn_detached_powershell_uninherited(&system_powershell_exe(), &encoded) {
        let _ = fs::remove_file(&staged_path);
        return Err(err.context(format!(
            "failed to spawn detached scheduled-task handover for {}",
            fallback.label
        )));
    }
    Ok(())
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

/// `url` is already checked by `crate::validate_browser_url` (http(s), no spaces/quotes/controls).
/// No `cmd /c start`: cmd would split the URL at `&`/`|` and run the rest as commands.
pub fn open_browser(url: &str) -> Result<()> {
    hidden_command("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", url])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to launch browser via rundll32 url.dll,FileProtocolHandler")?;
    Ok(())
}

pub fn show_notification(title: &str, body: &str) -> Result<()> {
    let (args, env) = toast_invocation(title, body);
    let mut cmd = hidden_command(system_powershell_exe());
    cmd.args(args).envs(env);
    crate::notify::run(cmd, crate::notify::LIMIT)
}

/// Creation time and command line of `pid` (UTF-8 PowerShell output, see `win_process_query`).
fn query_win_process(pid: u32) -> Option<WinProcessInfo> {
    let out = hidden_command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &win_process_query(pid)])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_win_process(&String::from_utf8_lossy(&out.stdout))
}

pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: u32 = 5;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(
            desired_access: u32,
            inherit_handle: i32,
            process_id: u32,
        ) -> *mut std::ffi::c_void;
        fn GetExitCodeProcess(process: *mut std::ffi::c_void, exit_code: *mut u32) -> i32;
        fn CloseHandle(object: *mut std::ffi::c_void) -> i32;
        fn GetLastError() -> u32;
    }

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut exit_code);
        CloseHandle(handle);
        ok != 0 && exit_code == STILL_ACTIVE
    }
}

/// Stable Windows file ids need an unstable std API; length + mtime fingerprint the file instead.
pub fn file_dev_ino(_meta: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

pub fn process_start_token(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    query_win_process(pid).map(|info| win_start_token(&info))
}

pub fn process_start_token_for_old_builds(_pid: u32) -> Option<String> {
    None
}

pub(crate) fn process_start_token_for(pid: u32, recorded: &str) -> Option<String> {
    if pid == 0 {
        return None;
    }
    query_win_process(pid).map(|info| win_start_token_for(&info, recorded))
}

pub fn process_env_values(_pid: u32, _keys: &[&str]) -> Vec<(String, String)> {
    Vec::new()
}

pub fn process_is_descendant_of(_child_pid: u32, _ancestor_pid: u32) -> bool {
    false
}

pub(crate) fn verify_process_identity(expected: &ProcessIdentity) -> Result<()> {
    // One PowerShell query answers both checks, and only when a check is actually requested.
    let info = std::cell::OnceCell::new();
    let query = || info.get_or_init(|| query_win_process(expected.pid)).clone();
    let recorded = expected.start_token.as_deref().unwrap_or_default();
    crate::check_process_identity_outcome(
        expected,
        || query().map(|info| win_start_token_for(&info, recorded)),
        || query().map(|info| info.command),
    )
    .into_result()
}

pub fn terminate_verified_process_with_grace(
    expected: &ProcessIdentity,
    _grace: Duration,
) -> Result<bool> {
    terminate_verified_process(expected)
}

pub fn terminate_verified_process(expected: &ProcessIdentity) -> Result<bool> {
    if !is_process_alive(expected.pid) {
        return Ok(false);
    }
    verify_process_identity(expected)?;
    let status = hidden_command("taskkill")
        .args(["/PID", &expected.pid.to_string(), "/T", "/F"])
        .status()
        .context("taskkill failed")?;
    // `taskkill /F` returns before the process is gone; callers rebind its port right after.
    for _ in 0..40 {
        if !is_process_alive(expected.pid) {
            return Ok(true);
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(anyhow!(
        "pid {} is still running 2s after taskkill /F (exit {:?})",
        expected.pid,
        status.code()
    ))
}

pub fn send_sighup(_pid: u32) -> Result<bool> {
    // Windows has no SIGHUP; callers fall back to HTTP POST /teamclaude/accounts/sync.
    Ok(false)
}

pub fn create_private_dir_all(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    Ok(())
}

/// Create exactly `path` (non-recursive, fails with `AlreadyExists` if present). The profile
/// ACLs under the config dir already keep it to the current user.
pub(crate) fn create_private_dir_exclusive(path: &Path) -> std::io::Result<()> {
    fs::create_dir(path)
}

pub(crate) fn open_private_log_file(path: &Path) -> Result<fs::File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open log {}", path.display()))
}

/// Windows protects files with ACLs, not mode bits: nothing to report.
pub(crate) fn file_is_private(_path: &Path) -> Option<bool> {
    None
}

/// SID of the current user (`whoami /user`). Only a successful lookup is cached: a transient
/// `whoami` failure (e.g. antivirus, a busy system at login) is retried by the next secret write
/// instead of disabling the ACL restriction for the rest of the process.
fn current_user_sid() -> Option<String> {
    static SID: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    crate::cached_on_success(&SID, || {
        let out = hidden_command("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        parse_whoami_sid(&String::from_utf8_lossy(&out.stdout))
    })
}

/// Replace inherited ACEs with a single full-control entry for the current user (by SID, so a
/// non-ASCII account name never matters), the Windows counterpart of Unix mode 0600.
fn restrict_to_current_user(path: &Path) -> Result<()> {
    let sid = current_user_sid().ok_or_else(|| anyhow!("could not determine the current user SID"))?;
    let out = hidden_command("icacls")
        .arg(path)
        .args(["/inheritance:r", "/grant:r", &format!("*{sid}:(F)")])
        .output()
        .context("failed to run icacls")?;
    if !out.status.success() {
        return Err(anyhow!("icacls exited with {:?}", out.status.code()));
    }
    Ok(())
}

pub fn write_atomic_file(path: &Path, content: &[u8], secret_mode: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let path = &crate::atomic_write_target(path)?;
    let tmp = crate::atomic_temp_path(path);
    {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        if secret_mode {
            // Tighten the still-empty file before any secret byte reaches it (the rename keeps
            // this ACL). Fail closed: never write a secret into a file others may read.
            if let Err(err) = restrict_to_current_user(&tmp) {
                drop(f);
                let _ = fs::remove_file(&tmp);
                return Err(err.context(format!(
                    "could not restrict {} to the current user; secret not written",
                    path.display()
                )));
            }
        }
        if let Err(err) = f.write_all(content).and_then(|()| f.sync_all()) {
            drop(f);
            let _ = fs::remove_file(&tmp);
            return Err(err.into());
        }
    }
    if let Err(err) = rename_with_retry(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

/// `fs::rename` with the Windows AV / search indexer retry loop (~1.4s total across 8 attempts):
/// a scanner briefly holding a freshly written file makes the first rename fail.
fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempt = 1u64;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) if attempt >= 8 => return Err(err),
            Err(_) => {
                thread::sleep(Duration::from_millis(50 * attempt));
                attempt += 1;
            }
        }
    }
}

/// Where `create_multicall_link` puts `alias_name` in `bin_dir`: a `<alias>.cmd` launcher shim.
pub(crate) fn multicall_link_path(bin_dir: &Path, alias_name: &str) -> PathBuf {
    bin_dir.join(format!("{alias_name}.cmd"))
}

pub fn create_multicall_link(target_bin: &Path, bin_dir: &Path, alias_name: &str) -> Result<PathBuf> {
    fs::create_dir_all(bin_dir)?;
    let shim_path = multicall_link_path(bin_dir, alias_name);
    // Never overwrite the target itself with a shim that would call itself; other shims are rewritten.
    if crate::plan_multicall_link(target_bin, &shim_path)? == crate::ExistingLink::AlreadyTarget {
        return Ok(shim_path);
    }
    // A link here leads to another teamproxy binary: the shim replaces the link, not that binary.
    if shim_path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
        fs::remove_file(&shim_path)?;
    }
    let prefix = match alias_name {
        "teamclaude" => "claude",
        "teamcodex" => "codex",
        "teamagy" => "agy",
        "teamgrok" => "grok",
        "teambuild" | "teamcursor" => "cursor",
        "teamgateway" => "gateway",
        _ => "",
    };
    write_atomic_file(
        &shim_path,
        render_multicall_shim(target_bin, prefix)?.as_bytes(),
        false,
    )?;
    Ok(shim_path)
}

pub fn remove_multicall_link(bin_dir: &Path, alias_name: &str) -> Result<bool> {
    let shim_path = multicall_link_path(bin_dir, alias_name);
    let Ok(meta) = shim_path.symlink_metadata() else {
        return Ok(false);
    };
    if !meta.file_type().is_file() {
        return Ok(false);
    }
    let Ok(content) = fs::read_to_string(&shim_path) else {
        return Ok(false);
    };
    if !is_teamproxy_multicall_shim(&content) {
        return Ok(false);
    }
    fs::remove_file(&shim_path)?;
    Ok(true)
}

pub fn resolve_binary_in_path(name: &str) -> Option<PathBuf> {
    if name.contains('\\') || name.contains('/') {
        return resolve_binary_in_path_var(name, OsStr::new(""));
    }
    resolve_binary_in_path_var(name, &std::env::var_os("PATH")?)
}

pub fn resolve_binary_in_path_var(name: &str, path_var: &OsStr) -> Option<PathBuf> {
    let candidate = PathBuf::from(name);
    if name.contains('\\') || name.contains('/') {
        return candidate.is_file().then_some(candidate);
    }
    // Runnable extensions first: npm installs an extensionless POSIX shell shim next to `name.cmd`,
    // and Windows cannot execute that one.
    let exts = [".exe", ".com", ".cmd", ".bat", ""];
    for dir in std::env::split_paths(path_var) {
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
    vec![
        local_app_data().join("agy").join("bin").join("agy.exe"),
        default_bin_dir().join("agy.exe"),
    ]
}

/// Legacy `com.hyeongsu.team*` services only ever existed as macOS LaunchAgents.
pub fn detect_legacy_services(_pool: &str) -> Vec<crate::LegacyService> {
    Vec::new()
}

pub fn retire_legacy_services(_pool: &str) -> Result<Vec<crate::LegacyService>> {
    Ok(Vec::new())
}

pub fn stop_legacy_services(_pool: &str) -> Result<Vec<crate::LegacyService>> {
    Ok(Vec::new())
}

pub fn restart_legacy_services(_pool: &str) -> Result<Vec<crate::LegacyService>> {
    Ok(Vec::new())
}

/// No locked-in task runs here yet.
pub(crate) const DEVELOPER_TOOL_DIRS: &[&str] = &[];
pub(crate) const DEVELOPER_BIN_DIRS: &[&str] = &[];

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
    // The official standalone installer (`chatgpt.com/codex/install.ps1`).
    out.push(default_bin_dir().join("codex.exe"));
    out.push(
        home_dir()
            .join(".codex")
            .join("packages")
            .join("standalone")
            .join("current")
            .join("bin")
            .join("codex.exe"),
    );
    out
}

/// `claude.ai/install.ps1` puts `claude.exe` in `%USERPROFILE%\.local\bin`.
pub fn default_claude_bin_candidates() -> Vec<PathBuf> {
    vec![default_bin_dir().join("claude.exe")]
}

/// `$GROK_HOME\bin\grok.exe` (default `%USERPROFILE%\.grok\bin`) first, then the user bin dir.
pub fn default_grok_bin_candidates() -> Vec<PathBuf> {
    let grok_home = std::env::var_os("GROK_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".grok"));
    vec![
        grok_home.join("bin").join("grok.exe"),
        default_bin_dir().join("grok.exe"),
    ]
}

/// The Cursor installer's `%LOCALAPPDATA%\cursor-agent` dir first, then the user bin dir;
/// `cursor-agent` before its `agent` alias, a real `.exe` before a `.cmd` launcher.
pub fn default_cursor_bin_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in [local_app_data().join("cursor-agent"), default_bin_dir()] {
        for name in ["cursor-agent", "agent"] {
            for ext in ["exe", "cmd"] {
                out.push(dir.join(format!("{name}.{ext}")));
            }
        }
    }
    out
}

pub fn default_cursor_versions_dir() -> PathBuf {
    crate::windows_render::cursor_versions_dir(&local_app_data())
}

pub fn cursor_build_executable(build_dir: &Path) -> Option<PathBuf> {
    crate::windows_render::cursor_build_executable(build_dir, Path::is_file)
}

/// `ego-browser` outside `PATH` (assumed locations — the official install path is unconfirmed):
/// the user bin dir, then a per-user `%LOCALAPPDATA%\Programs` install; a real `.exe` before a
/// `.cmd` launcher.
pub fn default_ego_browser_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in [default_bin_dir(), local_app_data().join("Programs").join("ego-browser")] {
        out.push(dir.join("ego-browser.exe"));
        out.push(dir.join("ego-browser.cmd"));
    }
    out
}

pub fn current_os_installer_kind() -> crate::InstallerKind {
    crate::InstallerKind::PowerShell
}

// ── External CLI installer runner (Windows half of `crate::run_installer_script_with`) ──

pub(crate) const HOME_ENV_KEY: &str = "USERPROFILE";
pub(crate) const ENV_NAMES_CASE_INSENSITIVE: bool = true;

/// Write `install.ps1` atomically with a user-only ACL (`secret_mode = true`) into the private
/// scratch `dir`. UTF-8 *with* a BOM: Windows PowerShell 5.1 reads a BOM-less script as the ANSI
/// code page and garbles non-ASCII.
pub(crate) fn write_installer_script(dir: &Path, body: &str) -> Result<PathBuf> {
    let path = dir.join("install.ps1");
    let body = body.strip_prefix('\u{feff}').unwrap_or(body);
    let mut bytes = Vec::with_capacity(3 + body.len());
    bytes.extend_from_slice(b"\xEF\xBB\xBF");
    bytes.extend_from_slice(body.as_bytes());
    write_atomic_file(&path, &bytes, true)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(path)
}

/// Fixed `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe` first (falling back to
/// `powershell` / `pwsh` on `child_path` only when absent), running `script` non-interactively
/// without a console window.
pub(crate) fn installer_command(script: &Path, child_path: Option<&OsStr>) -> Command {
    let mut fixed = Vec::new();
    if let Some(root) = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("WINDIR")) {
        fixed.push(
            PathBuf::from(root)
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe"),
        );
    }
    let interpreter = crate::select_installer_interpreter(
        &fixed,
        &["powershell", "pwsh"],
        "powershell.exe",
        |p| p.is_file(),
        |name| child_path.and_then(|p| resolve_binary_in_path_var(name, p)),
    );
    let mut cmd = hidden_command(interpreter);
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(script);
    cmd
}

pub(crate) fn configure_isolated_process_group(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
}

pub(crate) fn kill_process_tree(pid: u32) {
    let _ = hidden_command("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Windows half of `crate::kill_task_processes`: the process tree of `root_pid`, and whether that
/// process still runs. No task is started here, so nothing is looked for by its marker.
pub(crate) fn kill_task_processes(root_pid: Option<u32>, _marker: (&str, &str)) -> usize {
    let Some(pid) = root_pid.filter(|&pid| pid > 1 && pid != std::process::id()) else {
        return 0;
    };
    kill_process_tree(pid);
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while is_process_alive(pid) {
        if std::time::Instant::now() >= deadline {
            return 1;
        }
        thread::sleep(Duration::from_millis(25));
    }
    0
}

/// Kill the installer's whole process tree (`taskkill /T /F`), then make sure the interpreter
/// itself is gone within [`crate::INSTALLER_KILL_GRACE`]. A leader that already exited has no
/// tree left to walk. The caller reaps it.
pub(crate) fn terminate_installer_tree(child: &mut std::process::Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let _ = hidden_command("taskkill")
        .args(["/PID", &child.id().to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let deadline = std::time::Instant::now() + crate::INSTALLER_KILL_GRACE;
    while std::time::Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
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
    let output = hidden_command("reg.exe")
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
    let _ = hidden_command("reg.exe")
        .args(["delete", WIN_RUN_KEY, "/v", WIN_RUN_VALUE, "/f"])
        .output();
    Ok(())
}

pub fn autostart_status() -> bool {
    hidden_command("reg.exe")
        .args(["query", WIN_RUN_KEY, "/v", WIN_RUN_VALUE])
        .output()
        .is_ok_and(|o| o.status.success())
}

pub(crate) fn open_for_read_nofollow(path: &Path) -> std::io::Result<Option<fs::File>> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    // Opens a link itself instead of its target, so the handle tells what the path really is.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    if meta.file_type().is_symlink() {
        return Ok(None);
    }
    // Not a link but another reparse point (a cloud or deduplicated file): only a normal open
    // reads its content.
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return fs::File::open(path).map(Some);
    }
    Ok(Some(file))
}

/// Nothing that writes below a folder runs on Windows: no sandbox a task could work in passes its
/// check there.
fn writing_beneath_is_unsupported<T>() -> std::io::Result<T> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "not available on Windows"))
}

pub(crate) fn replace_beneath(_root: &Path, _rel: &[&str], _content: &[u8], _executable: bool) -> std::io::Result<()> {
    writing_beneath_is_unsupported()
}

pub(crate) fn create_beneath(
    _root: &Path,
    _rel: &[&str],
    _content: &[u8],
    _executable: bool,
) -> std::io::Result<Vec<String>> {
    writing_beneath_is_unsupported()
}

pub(crate) fn remove_beneath(_root: &Path, _rel: &[&str]) -> std::io::Result<()> {
    writing_beneath_is_unsupported()
}

pub(crate) fn remove_empty_dir_beneath(_root: &Path, _rel: &[&str]) -> std::io::Result<()> {
    writing_beneath_is_unsupported()
}

pub(crate) fn is_executable(_meta: &fs::Metadata) -> bool {
    false
}

pub(crate) fn has_other_names(_meta: &fs::Metadata) -> bool {
    true
}

pub(crate) fn available_disk_bytes(_path: &Path) -> Option<u64> {
    None
}

/// Windows half of `crate::open_regular_beneath`: opens the path without following a link at its
/// end, then asks the *opened handle* where it really is. A junction or link anywhere on the way
/// (whenever it was put there) gives another place than `root`\\`rel` and is refused.
pub(crate) fn open_beneath_nofollow(root: &Path, rel: &[&str]) -> std::io::Result<Option<fs::File>> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFinalPathNameByHandleW(
            file: *mut std::ffi::c_void,
            path: *mut u16,
            path_chars: u32,
            flags: u32,
        ) -> u32;
    }

    // `:` would name an alternate data stream, `\\` a further directory level.
    if rel.is_empty() || !root.is_absolute() || rel.iter().any(|c| c.contains([':', '\\', '/'])) {
        return Ok(None);
    }
    let mut path = root.to_path_buf();
    path.extend(rel);
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)?;
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Ok(None);
    }
    let mut buf = vec![0u16; 32 * 1024];
    // SAFETY: the handle is open for the whole call and `buf` holds the length passed with it.
    let len = unsafe {
        GetFinalPathNameByHandleW(file.as_raw_handle().cast(), buf.as_mut_ptr(), buf.len() as u32, 0)
    } as usize;
    if len == 0 {
        return Err(std::io::Error::last_os_error());
    }
    if len >= buf.len() {
        return Ok(None);
    }
    let real = PathBuf::from(std::ffi::OsString::from_wide(&buf[..len]));
    let plain = |p: &Path| crate::strip_windows_verbatim(p).to_string_lossy().to_lowercase();
    Ok((plain(&real) == plain(&path)).then_some(file))
}

pub(crate) struct SignalWatcher {
    ctrl_c: Option<tokio::signal::windows::CtrlC>,
}

impl SignalWatcher {
    pub(crate) fn new() -> Self {
        Self { ctrl_c: tokio::signal::windows::ctrl_c().ok() }
    }

    pub(crate) async fn next(&mut self) -> crate::ProcessSignal {
        if let Some(ref mut s) = self.ctrl_c {
            s.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
        crate::ProcessSignal::Shutdown
    }
}

pub(crate) fn activate_current_app() {}

pub(crate) fn register_app_reopen_handler(_callback: std::sync::Arc<dyn Fn() + Send + Sync>) {}

pub(crate) enum SingleInstanceOutcome {
    Primary(SingleInstanceGuard),
    Secondary { notified: bool },
}

pub(crate) struct SingleInstanceGuard {
    _lock_file: fs::File,
    /// The activation descriptor and its port, when they could be set up (the lock protects either way).
    ipc: Option<(PathBuf, u16)>,
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    slot: std::sync::Arc<crate::ActivationSlot>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SingleInstanceGuard {
    pub(crate) fn set_activation_handler(&self, handler: std::sync::Arc<dyn Fn() + Send + Sync>) {
        self.slot.set_handler(handler);
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        self.shutdown
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some((ipc_path, port)) = &self.ipc {
            // Wake the listener so it sees `shutdown`.
            let _ = std::net::TcpStream::connect(("127.0.0.1", *port));
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
            let _ = fs::remove_file(ipc_path);
        }
        let _ = self._lock_file.unlock();
    }
}

fn generate_ipc_token() -> String {
    use rand::RngCore;
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    let mut out = String::with_capacity(64);
    for b in raw {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// The lock alone is the single-instance protection; the loopback listener and its descriptor
/// file only carry "show the window" requests. When they cannot be set up the primary keeps the
/// lock without them, and a secondary simply cannot notify (as on macOS and Linux).
pub(crate) fn acquire_single_instance(
    dir: &Path,
    app_name: &str,
    notify_existing: bool,
) -> Result<SingleInstanceOutcome> {
    use std::io::Read;
    use std::net::{TcpListener, TcpStream};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use subtle::ConstantTimeEq;

    fs::create_dir_all(dir)?;
    let lock_path = dir.join(format!("{app_name}.lock"));
    let ipc_path = dir.join(format!("{app_name}.ipc"));
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("failed to open single-instance lock {}", lock_path.display()))?;

    match lock_file.try_lock() {
        Ok(()) => {
            let token = generate_ipc_token();
            let published = TcpListener::bind(("127.0.0.1", 0))
                .context("failed to bind local single-instance IPC listener")
                .and_then(|listener| {
                    let port = listener.local_addr()?.port();
                    write_atomic_file(&ipc_path, format!("{port} {token}\n").as_bytes(), true)?;
                    Ok((listener, port))
                });
            let shutdown = Arc::new(AtomicBool::new(false));
            let slot = Arc::new(crate::ActivationSlot::new());
            let (ipc, handle) = match published {
                Ok((listener, port)) => {
                    let expected = format!("SHOW {token}");
                    let shutdown_bg = Arc::clone(&shutdown);
                    let slot_bg = Arc::clone(&slot);
                    let handle = thread::Builder::new()
                        .name(format!("{app_name}-single-instance"))
                        .spawn(move || {
                            for conn in listener.incoming() {
                                if shutdown_bg.load(Ordering::SeqCst) {
                                    break;
                                }
                                if let Ok(mut stream) = conn {
                                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                                    let mut buf = [0u8; 160];
                                    if let Ok(n) = stream.read(&mut buf) {
                                        let line = String::from_utf8_lossy(&buf[..n]);
                                        let trimmed = line.trim();
                                        if trimmed.len() == expected.len()
                                            && bool::from(trimmed.as_bytes().ct_eq(expected.as_bytes()))
                                        {
                                            slot_bg.trigger();
                                        }
                                    }
                                }
                            }
                        })
                        .ok();
                    (Some((ipc_path, port)), handle)
                }
                Err(err) => {
                    eprintln!(
                        "single-instance activation listener unavailable (duplicate launches are still blocked): {err:#}"
                    );
                    // An earlier run's descriptor names a port nobody of ours listens on any more.
                    let _ = fs::remove_file(&ipc_path);
                    (None, None)
                }
            };

            Ok(SingleInstanceOutcome::Primary(SingleInstanceGuard {
                _lock_file: lock_file,
                ipc,
                shutdown,
                slot,
                thread: handle,
            }))
        }
        Err(fs::TryLockError::WouldBlock) => {
            if !notify_existing {
                return Ok(SingleInstanceOutcome::Secondary { notified: false });
            }
            let mut notified = false;
            for _ in 0..10 {
                if let Ok(text) = fs::read_to_string(&ipc_path) {
                    let mut parts = text.split_whitespace();
                    if let (Some(port_str), Some(token)) = (parts.next(), parts.next()) {
                        if let Ok(port) = port_str.parse::<u16>() {
                            if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
                                let _ =
                                    stream.set_write_timeout(Some(Duration::from_millis(500)));
                                if stream
                                    .write_all(format!("SHOW {token}\n").as_bytes())
                                    .is_ok()
                                {
                                    let _ = stream.flush();
                                    notified = true;
                                }
                                break;
                            }
                        }
                    }
                }
                thread::sleep(Duration::from_millis(50));
            }
            Ok(SingleInstanceOutcome::Secondary { notified })
        }
        Err(fs::TryLockError::Error(err)) => Err(err.into()),
    }
}

// --- Self-update -------------------------------------------------------------------------------

pub(crate) const INSTALL_OS: crate::InstallOs = crate::InstallOs::Windows;

/// Win32 `DETACHED_PROCESS` / `CREATE_NEW_PROCESS_GROUP`: the relaunched GUI gets no console and
/// is not in this process's Ctrl-C group, so it outlives the GUI that is about to exit.
const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

pub(crate) fn self_update_facts(exe: &Path) -> crate::InstallFacts {
    crate::InstallFacts {
        os: INSTALL_OS,
        temp_dirs: crate::temp_dir_candidates(&["TEMP", "TMP"], &[], true),
        read_only_volume: false,
        siblings: crate::existing_siblings(exe, &[crate::WINDOWS_GUI_NAME, crate::WINDOWS_CLI_NAME]),
    }
}

pub(crate) fn set_update_exec_mode(_file: &fs::File) -> std::io::Result<()> {
    Ok(())
}

pub(crate) fn open_private_lock_file(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

pub(crate) fn file_mode_bits(_path: &Path) -> Option<u32> {
    None
}

#[cfg(test)]
pub(crate) fn set_file_mode_bits(_path: &Path, _mode: u32) {}

/// `WindowsDesktop`: rename the running `.exe`s aside (`.exe.old`) and move the new copies in,
/// with the AV-retrying rename; see `crate::swap_windows_binaries_with`.
pub(crate) fn apply_staged_self_update(
    target: &crate::SelfUpdateTarget,
    staged_dir: &Path,
) -> std::result::Result<crate::AppliedSelfUpdate, crate::SelfUpdateError> {
    let crate::SelfUpdateTarget::WindowsDesktop { install_dir, has_gui, has_cli, .. } = target else {
        return Err(crate::foreign_target_error(target));
    };
    let names = crate::windows_desktop_file_names(*has_gui, *has_cli);
    crate::swap_windows_binaries_with(install_dir, staged_dir, &names, &rename_with_retry)
        .map(|replaced| crate::AppliedSelfUpdate { replaced })
}

/// Start the new `teamproxy-gui.exe` detached (no console, own process group, null stdio).
pub(crate) fn relaunch_self_app(target: &crate::SelfUpdateTarget) -> Result<()> {
    let crate::SelfUpdateTarget::WindowsDesktop { install_dir, has_gui: true, .. } = target else {
        return Err(crate::foreign_target_error(target).into());
    };
    let gui = install_dir.join(crate::WINDOWS_GUI_NAME);
    Command::new(&gui)
        .current_dir(install_dir)
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("새 TeamProxy GUI 실행 실패: {}", gui.display()))?;
    Ok(())
}

pub(crate) fn extract_macos_app_zip(
    _zip_path: &Path,
    _dest_dir: &Path,
) -> std::result::Result<(), crate::SelfUpdateError> {
    Err(crate::macos_only_error())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The descriptor only carries "show the window"; failing to write it (blocked `icacls`, a
    /// volume without ACLs; here a folder in its place) must not cost the lock.
    #[test]
    fn single_instance_protection_survives_an_unwritable_descriptor() {
        let dir = std::env::temp_dir().join(format!("tp-win-ipc-{}-{}", std::process::id(), crate::random_hex_suffix()));
        fs::create_dir_all(dir.join("tp-test.ipc").join("busy")).unwrap();
        let _guard = crate::TempDirGuard(dir.clone());
        let primary = match acquire_single_instance(&dir, "tp-test", true).unwrap() {
            SingleInstanceOutcome::Primary(guard) => guard,
            SingleInstanceOutcome::Secondary { .. } => panic!("first launch must be primary"),
        };
        assert!(primary.ipc.is_none() && primary.thread.is_none());
        assert!(matches!(
            acquire_single_instance(&dir, "tp-test", true).unwrap(),
            SingleInstanceOutcome::Secondary { notified: false }
        ));
        drop(primary);
        assert!(matches!(acquire_single_instance(&dir, "tp-test", false).unwrap(), SingleInstanceOutcome::Primary(_)));
    }

    #[test]
    fn macos_zip_extraction_is_macos_only() {
        let dir = std::env::temp_dir().join(format!(
            "tp-win-ditto-{}-{}",
            std::process::id(),
            crate::random_hex_suffix()
        ));
        fs::create_dir_all(&dir).unwrap();
        let _guard = crate::TempDirGuard(dir.clone());
        let err = crate::extract_macos_app_zip(&dir.join("a.app.zip"), &dir).unwrap_err();
        assert_eq!(err.kind, crate::UpdateFailureKind::UnsupportedPath);
    }
}
