//! Pure text renderers for the Windows scheduled-task service (`.cmd`, `.vbs`, task XML, process query).
//! No OS API and no `cfg` branches here: lib.rs builds this for Windows and for tests on every OS,
//! so the generated scripts are checked by the 3-OS verification, not only on a Windows machine.

use crate::ServiceConfig;
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

/// `cursor.com/install?win32=true` unpacks each Cursor build into
/// `%LOCALAPPDATA%\cursor-agent\versions\<build>`.
pub(crate) fn cursor_versions_dir(local_app_data: &Path) -> PathBuf {
    local_app_data.join("cursor-agent").join("versions")
}

/// The launcher inside one unpacked Cursor build: a real `.exe` before the `.cmd`, the order of
/// the default candidates (the `.ps1` beside them is not something a process spawn can start).
pub(crate) fn cursor_build_executable(build_dir: &Path, is_file: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    ["cursor-agent.exe", "cursor-agent.cmd"]
        .iter()
        .map(|name| build_dir.join(name))
        .find(|p| is_file(p))
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Refuse `\r`, `\n` and `\0`: in a `.cmd`/`.vbs` file a line break ends the quoted text and
/// starts a new command or statement, and no escape exists for it.
fn reject_line_breaks(value: &str, what: &str) -> Result<()> {
    if value.contains(['\r', '\n', '\0']) {
        bail!("{what} must not contain line breaks or NUL characters: {value:?}");
    }
    Ok(())
}

/// Literal text inside a `.cmd` file: `%` starts a variable expansion there even inside quotes,
/// so it is doubled; line breaks and NUL are refused.
pub(crate) fn cmd_literal(value: &str) -> Result<String> {
    reject_line_breaks(value, "batch file text")?;
    Ok(value.replace('%', "%%"))
}

/// Text placed between `"…"` in a `.cmd` file (a `set "K=V"` value, a quoted path): a `"` would
/// close the quotes and let `&`, `|`, `>` … run as commands, and cmd has no escape for it there,
/// so it is refused (Windows paths never contain one).
fn cmd_quoted(value: &str, what: &str) -> Result<String> {
    if value.contains('"') {
        bail!("{what} must not contain a double quote: {value:?}");
    }
    cmd_literal(value)
}

/// cmd reads a batch file in the console code page (e.g. CP949), so UTF-8 bytes of a non-ASCII path
/// (`C:\Users\홍길동\…`) would be garbled; switching to 65001 first makes every later line read as UTF-8.
/// `chcp` failing (no console) must neither print nor stop the script.
const CMD_UTF8_CODEPAGE: &str = "chcp 65001 >nul 2>nul\r\n";

/// `setlocal` that also turns delayed expansion off whatever the registry default is, so a `!`
/// in a path or argument is never expanded as `!VAR!`.
const CMD_SETLOCAL: &str = "setlocal EnableExtensions DisableDelayedExpansion\r\n";

/// Restart interval (in whole minutes) Windows Task Scheduler enforces via
/// `<RestartOnFailure><Interval>PT{N}M</Interval>` (Windows Task Scheduler requires >= 1 minute).
pub(crate) const TASK_RESTART_INTERVAL_MINUTES: u64 = 1;

/// Same restart interval in seconds, shared as the single source of truth with
/// `windows::SUPERVISOR_RESTART_INTERVAL`.
pub(crate) const TASK_RESTART_INTERVAL_SECS: u64 = TASK_RESTART_INTERVAL_MINUTES * 60;

/// Relative path under `%SystemRoot%` / `%WINDIR%` to the inbox Windows PowerShell executable,
/// shared by `windows::system_powershell_exe` and [`render_server_cmd`]'s crash backoff.
pub(crate) const WINDOWS_POWERSHELL_REL_PATH: &str =
    r"System32\WindowsPowerShell\v1.0\powershell.exe";

/// Environment marker telling the server process a supervisor loop restarts it on `exit(0)`.
pub(crate) const SUPERVISED_ENV_KEY: &str = "TEAMPROXY_SUPERVISED";

fn render_cmd_backoff_line() -> String {
    // Follow the same `SystemRoot` -> `WINDIR` -> `powershell.exe` resolution rule as
    // `windows::system_powershell_exe`, and fall back to `PING.EXE -n (SECS + 1) 127.0.0.1`
    // (1 s between each of the N echo requests = N - 1 seconds) whenever PowerShell cannot be
    // found or fails so a broken server never respawns in a tight zero-delay loop.
    let ping_count = TASK_RESTART_INTERVAL_SECS + 1;
    let ps_args = format!(
        "-NoProfile -NonInteractive -Command \"Start-Sleep -Seconds {TASK_RESTART_INTERVAL_SECS}\" >nul 2>nul"
    );
    let ping_fallback = format!(
        "\"%SystemRoot%\\System32\\PING.EXE\" -n {ping_count} 127.0.0.1 >nul 2>nul || ping.exe -n {ping_count} 127.0.0.1 >nul 2>nul"
    );
    format!(
        "if exist \"%SystemRoot%\\{WINDOWS_POWERSHELL_REL_PATH}\" (\"%SystemRoot%\\{WINDOWS_POWERSHELL_REL_PATH}\" {ps_args} || {ping_fallback}) else if exist \"%WINDIR%\\{WINDOWS_POWERSHELL_REL_PATH}\" (\"%WINDIR%\\{WINDOWS_POWERSHELL_REL_PATH}\" {ps_args} || {ping_fallback}) else (powershell.exe {ps_args} || {ping_fallback})\r\n"
    )
}

/// Server wrapper the task runs: marks `TEAMPROXY_SUPERVISED=1`, rotates logs up to 10 MB on each
/// launch, immediately respawns on clean `exit(0)` (post-update hand-over), and backs off for
/// [`TASK_RESTART_INTERVAL_SECS`] before retrying after any non-zero exit.
pub(crate) fn render_server_cmd(config: &ServiceConfig) -> Result<String> {
    // Runs in its own hidden console, so the code page change needs no restore.
    // Clear any inherited literal `ERRORLEVEL` variable so `%ERRORLEVEL%` always reads cmd's dynamic exit code.
    let mut cmd_body = format!(
        "@echo off\r\n{CMD_UTF8_CODEPAGE}{CMD_SETLOCAL}set \"ERRORLEVEL=\"\r\n"
    );
    let has_supervised_env = config
        .env
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case(SUPERVISED_ENV_KEY));
    if !has_supervised_env {
        cmd_body.push_str(&format!("set \"{SUPERVISED_ENV_KEY}=1\"\r\n"));
    }
    for (k, v) in &config.env {
        if k.is_empty() || k.contains('=') {
            bail!("invalid service environment variable name: {k:?}");
        }
        cmd_body.push_str(&format!(
            "set \"{}={}\"\r\n",
            cmd_quoted(k, "service environment variable name")?,
            cmd_quoted(v, "service environment value")?
        ));
    }
    cmd_body.push_str(&format!(
        "set \"LOG={}\"\r\n",
        cmd_quoted(&config.log_path.to_string_lossy(), "service log path")?
    ));
    cmd_body.push_str(":loop\r\n");
    cmd_body.push_str(
        "if exist \"%LOG%\" for %%F in (\"%LOG%\") do if %%~zF GTR 10485760 move /y \"%LOG%\" \"%LOG%.1\" >nul\r\n",
    );
    // Inside quotes `""` stands for one `"` (the quoting never ends), so arguments keep theirs.
    let args = config
        .args
        .iter()
        .map(|a| Ok(format!("\"{}\"", cmd_literal(&a.replace('"', "\"\""))?)))
        .collect::<Result<Vec<_>>>()?
        .join(" ");
    let program = cmd_quoted(&config.program.to_string_lossy(), "server program path")?;
    if args.is_empty() {
        cmd_body.push_str(&format!("\"{program}\" >> \"%LOG%\" 2>&1\r\n"));
    } else {
        cmd_body.push_str(&format!("\"{program}\" {args} >> \"%LOG%\" 2>&1\r\n"));
    }
    cmd_body.push_str("if \"%ERRORLEVEL%\"==\"0\" goto loop\r\n");
    cmd_body.push_str(&render_cmd_backoff_line());
    cmd_body.push_str("goto loop\r\n");
    Ok(cmd_body)
}

/// `true` when `cmd` is already a supervised-loop server `.cmd` (`TEAMPROXY_SUPERVISED` enabled +
/// `:loop` / `goto loop`).
pub(crate) fn is_supervised_server_cmd(cmd: &str) -> bool {
    let supervised = cmd_env_value(cmd, SUPERVISED_ENV_KEY)
        .is_some_and(|v| !v.trim().is_empty() && v.trim() != "0");
    let has_loop_label = cmd.lines().any(|l| l.trim().eq_ignore_ascii_case(":loop"));
    let has_goto_loop = cmd
        .lines()
        .any(|l| l.trim().eq_ignore_ascii_case("goto loop"));
    supervised && has_loop_label && has_goto_loop
}

/// What a `.cmd` path check needs from the machine: environment variables and existing files.
/// The OS gives the real ones (`windows.rs`); tests give fixed ones.
pub(crate) trait CmdHost {
    fn env_var(&self, name: &str) -> Option<String>;
    fn is_file(&self, path: &Path) -> bool;
}

/// `text` from a batch file as cmd reads it: `%%` is one `%`, `%NAME%` the variable's value (empty
/// when unset), `%0`..`%9`/`%*` the (empty) script arguments. `None` for forms whose value cannot be
/// known here (`%~…` modifiers, `%NAME:…%` substitutions).
pub(crate) fn expand_batch_text(text: &str, host: &dyn CmdHost) -> Option<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        match after.chars().next() {
            Some('%') => {
                out.push('%');
                rest = &after[1..];
            }
            Some('~') => return None,
            Some(c) if c.is_ascii_digit() || c == '*' => rest = &after[1..],
            _ => match after.find('%') {
                Some(end) if after[..end].contains(':') => return None,
                Some(end) => {
                    out.push_str(&host.env_var(&after[..end]).unwrap_or_default());
                    rest = &after[end + 1..];
                }
                // cmd drops a `%` that opens no variable.
                None => rest = after,
            },
        }
    }
    out.push_str(rest);
    Some(out)
}

/// The line that runs the server: every `{label}-server.cmd` teamproxy ever wrote (JS installer,
/// Rust 2.0.0 – 2.0.40 one-shot, supervised loop) and the hand-written ones measured on machines
/// start it with the quoted program and send its output to the log with `2>&1`.
fn server_exec_line(cmd: &str) -> Option<&str> {
    cmd.lines()
        .map(str::trim)
        .find(|l| l.starts_with('"') && l.contains(">>") && l.contains(" 2>&1"))
}

/// The program the server line of `cmd` runs, with its variables expanded as cmd would.
pub(crate) fn server_cmd_program(cmd: &str, host: &dyn CmdHost) -> Option<PathBuf> {
    let raw = server_exec_line(cmd)?[1..].split('"').next()?;
    let program = expand_batch_text(raw, host)?;
    (!program.is_empty()).then(|| PathBuf::from(program))
}

/// cmd can start `program`: a real file, not spelled with the `\\?\` verbatim prefix (cmd answers
/// "The system cannot find the path specified." for that — measured with 2.0.40's `.cmd`).
pub(crate) fn cmd_can_start(program: &Path, host: &dyn CmdHost) -> bool {
    let text = program.to_string_lossy();
    !text.starts_with(r"\\?\") && is_windows_absolute(&text) && host.is_file(program)
}

/// `C:\…`, `C:/…` or a UNC `\\server\…` path, judged on the text so tests on every OS agree.
fn is_windows_absolute(path: &str) -> bool {
    let b = path.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
        || path.starts_with(r"\\")
}

/// The path in `set "KEY=…"` of a server `.cmd` as cmd expands it; `None` when there is none or it
/// does not come out as an absolute Windows path (2.0.41's `%%LOCALAPPDATA%%\…` stays the literal,
/// relative text `%LOCALAPPDATA%\…` in cmd, so it names no file).
pub(crate) fn cmd_path_value(cmd: &str, key: &str, host: &dyn CmdHost) -> Option<String> {
    cmd_set_value_raw(cmd, key)
        .and_then(|raw| expand_batch_text(&raw, host))
        .filter(|s| is_windows_absolute(s))
}

/// The `LOG` path of `cmd` as cmd expands it, or `fallback` when it has none or it is not an
/// absolute path (a variable form like `%LOCALAPPDATA%\…` is never taken as a literal, relative path).
pub(crate) fn resolve_handover_log_path(cmd: &str, fallback: &Path, host: &dyn CmdHost) -> PathBuf {
    cmd_path_value(cmd, "LOG", host)
        .map(PathBuf::from)
        .unwrap_or_else(|| fallback.to_path_buf())
}

/// What `restart` and the post-update hand-over do with `{label}-server.cmd`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ServerCmdPlan {
    /// Replace it with this text (always [`render_server_cmd`] of the service config).
    Write(String),
    /// Leave it as it is; with a reason when it should have been replaced but could not be.
    Leave(Option<String>),
}

/// The one rule for rewriting an existing server `.cmd`. The new text never comes from the old
/// file's characters: it is [`render_server_cmd`] of `config`, the same rule `install` uses. The old
/// file only tells its shape — a supervised loop whose program resolves to a real file is kept, a
/// one-shot wrapper (or a loop whose program does not resolve, like 2.0.41's `%%LOCALAPPDATA%%`) is
/// replaced, anything else is left. The new text is written only when its program resolves to a real
/// file, so no path writes a `.cmd` that cannot start the server.
pub(crate) fn plan_server_cmd(
    existing: Option<&str>,
    config: &ServiceConfig,
    host: &dyn CmdHost,
) -> ServerCmdPlan {
    let runs_a_file = |cmd: &str| server_cmd_program(cmd, host).is_some_and(|p| cmd_can_start(&p, host));
    if let Some(old) = existing {
        if server_exec_line(old).is_none() {
            return ServerCmdPlan::Leave(Some(
                "not a server .cmd teamproxy knows (no server line)".to_string(),
            ));
        }
        let supervised = is_supervised_server_cmd(old);
        if supervised && runs_a_file(old) {
            return ServerCmdPlan::Leave(None);
        }
        if !supervised && old.lines().any(|l| l.trim().eq_ignore_ascii_case(":loop")) {
            return ServerCmdPlan::Leave(Some("a loop .cmd teamproxy did not write".to_string()));
        }
    }
    match render_server_cmd(config) {
        Ok(new) if runs_a_file(&new) => ServerCmdPlan::Write(new),
        Ok(_) => ServerCmdPlan::Leave(Some(format!(
            "the new .cmd would run '{}', which is not a file",
            config.program.display()
        ))),
        Err(e) => ServerCmdPlan::Leave(Some(format!("{e:#}"))),
    }
}

/// The `.cmd` the detached hand-over stages, plus the warning to log when the existing one stays.
pub(crate) fn handover_server_cmd(
    existing: Option<&str>,
    config: &ServiceConfig,
    host: &dyn CmdHost,
) -> Result<(String, Option<String>)> {
    match plan_server_cmd(existing, config, host) {
        ServerCmdPlan::Write(new) => Ok((new, None)),
        ServerCmdPlan::Leave(reason) => match existing {
            Some(old) => Ok((old.to_string(), reason)),
            None => bail!(
                "no {}-server.cmd to start: {}",
                config.label,
                reason.unwrap_or_default()
            ),
        },
    }
}

/// Raw value (as written in the file) of `key` from the `set "KEY=VALUE"` lines of a server `.cmd`.
/// Variable names compare case-insensitively; the last one wins, as in cmd.
fn cmd_set_value_raw(cmd: &str, key: &str) -> Option<String> {
    let mut found = None;
    for line in cmd.lines() {
        let line = line.trim();
        let Some(head) = line.get(..5) else { continue };
        if !head.eq_ignore_ascii_case("set \"") || !line.ends_with('"') || line.len() < 6 {
            continue;
        }
        let Some((k, v)) = line[5..line.len() - 1].split_once('=') else {
            continue;
        };
        if k.replace("%%", "%").eq_ignore_ascii_case(key) {
            found = Some(v.to_string());
        }
    }
    found
}

/// Value of `key` from the `set "KEY=VALUE"` lines of a rendered server `.cmd` (the inverse of
/// [`render_server_cmd`], undoing [`cmd_literal`]'s `%%`). Variable names compare case-insensitively.
pub(crate) fn cmd_env_value(cmd: &str, key: &str) -> Option<String> {
    cmd_set_value_raw(cmd, key).map(|v| v.replace("%%", "%"))
}

/// Multicall launcher `teamclaude.cmd` etc.: runs `target` (with the pool `prefix`, if any) under
/// code page 65001 so a non-ASCII target path survives, then restores the caller's code page
/// (an interactive console keeps it after the shim exits) and returns the program's exit code.
/// The saved code page is the number after `:` in `chcp`'s output with spaces and a trailing `.`
/// trimmed (`Aktive Codepage: 850.`); when none was read the code page is left as it is.
pub(crate) fn render_multicall_shim(target: &Path, prefix: &str) -> Result<String> {
    let prefix = if prefix.is_empty() {
        String::new()
    } else {
        format!(" {}", cmd_literal(prefix)?)
    };
    Ok(format!(
        "@echo off\r\n\
         {CMD_SETLOCAL}\
         for /f \"tokens=2 delims=:\" %%P in ('chcp') do for /f \"tokens=1 delims=. \" %%Q in (\"%%P\") do set \"TEAMPROXY_PREV_CP=%%Q\"\r\n\
         {CMD_UTF8_CODEPAGE}\
         \"{}\"{prefix} %*\r\n\
         set \"TEAMPROXY_RC=%ERRORLEVEL%\"\r\n\
         if defined TEAMPROXY_PREV_CP chcp %TEAMPROXY_PREV_CP% >nul 2>nul\r\n\
         exit /b %TEAMPROXY_RC%\r\n",
        cmd_quoted(&target.to_string_lossy(), "multicall target path")?,
    ))
}

/// `true` when `content` is a TeamProxy-generated multicall `.cmd` launcher shim (current
/// `TEAMPROXY_PREV_CP` + `TEAMPROXY_RC` layout, or an older minimal two-line `@echo off` +
/// quoted `teamproxy*.exe ... %*` shim). Foreign `.cmd` files return `false` so `uninstall`
/// and `install` never delete or overwrite another program's wrapper.
pub(crate) fn is_teamproxy_multicall_shim(content: &str) -> bool {
    let lines: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let Some(first) = lines.first() else {
        return false;
    };
    if !first.eq_ignore_ascii_case("@echo off") {
        return false;
    }
    fn quoted_target_of(line: &str) -> Option<&str> {
        let rest = line.strip_prefix('"')?;
        let end = rest.find('"')?;
        let after = rest[end + 1..].trim();
        let has_forward_args = after == "%*" || after.ends_with(" %*");
        has_forward_args.then_some(&rest[..end])
    }
    let has_modern_markers = lines.iter().any(|l| l.contains("TEAMPROXY_PREV_CP"))
        && lines.iter().any(|l| l.contains("TEAMPROXY_RC"));
    if has_modern_markers {
        return lines.iter().any(|l| quoted_target_of(l).is_some());
    }
    // Legacy minimal 2-line shim: `@echo off` + `"<path to teamproxy>" [prefix] %*`.
    if lines.len() == 2 {
        if let Some(target) = quoted_target_of(lines[1]) {
            let file_name = target.rsplit(['\\', '/']).next().unwrap_or(target);
            return crate::is_teamproxy_binary_name(file_name);
        }
    }
    false
}

/// UTF-16LE with a BOM: what `schtasks /Create /XML` (whose XML declares `encoding="UTF-16"`) and
/// `wscript` both read without depending on the system ANSI code page.
pub(crate) fn encode_utf16le_bom(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + text.len() * 2);
    out.extend_from_slice(&[0xFF, 0xFE]);
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// Encode a PowerShell script as UTF-16LE Base64 (no BOM) for `powershell.exe -EncodedCommand`,
/// eliminating every command-line quote/escape hazard across `CreateProcessW`.
pub(crate) fn encode_powershell_encoded_command(script: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Shows one toast. The app ID is Windows PowerShell's own, which every Windows has registered:
/// Windows silently drops a toast whose app ID no Start menu shortcut or installer registered.
const TOAST_SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'
$null = [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]
$null = [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom, ContentType = WindowsRuntime]
$doc = [xml]'<toast><visual><binding template="ToastGeneric"><text/><text/></binding></visual></toast>'
$texts = $doc.GetElementsByTagName('text')
$null = $texts.Item(0).AppendChild($doc.CreateTextNode($env:TEAMPROXY_TOAST_TITLE))
$null = $texts.Item(1).AppendChild($doc.CreateTextNode($env:TEAMPROXY_TOAST_BODY))
$toastXml = [Windows.Data.Xml.Dom.XmlDocument]::new()
$toastXml.LoadXml($doc.OuterXml)
$toast = [Windows.UI.Notifications.ToastNotification]::new($toastXml)
$appId = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe'
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($appId).Show($toast)
"#;

/// PowerShell arguments and environment that show a toast; the texts are only in the environment.
pub(crate) fn toast_invocation<'a>(title: &'a str, body: &'a str) -> ([String; 4], [(&'static str, &'a str); 2]) {
    let script = encode_powershell_encoded_command(TOAST_SCRIPT);
    (
        ["-NoProfile".into(), "-NonInteractive".into(), "-EncodedCommand".into(), script],
        [("TEAMPROXY_TOAST_TITLE", title), ("TEAMPROXY_TOAST_BODY", body)],
    )
}

/// Format the `CreateProcessW` command line for a detached, zero-handle-inheritance PowerShell
/// `-EncodedCommand` helper (`bInheritHandles = FALSE`).
pub(crate) fn format_detached_powershell_command_line(
    program: &Path,
    encoded_command: &str,
) -> Result<String> {
    let prog = program.to_string_lossy();
    reject_line_breaks(&prog, "powershell executable path")?;
    if prog.trim().is_empty() || prog.contains('"') {
        bail!("invalid powershell executable path: {prog:?}");
    }
    if encoded_command.is_empty()
        || !encoded_command
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        bail!("invalid Base64 -EncodedCommand payload");
    }
    Ok(format!(
        "\"{prog}\" -NoProfile -NonInteractive -EncodedCommand {encoded_command}"
    ))
}

/// Scheduled task state as reported by `Get-ScheduledTask` (`[string]$t.State` is the English
/// enum name on every display language, unlike the localized `schtasks /FO LIST` text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskState {
    Missing,
    Disabled,
    Queued,
    Ready,
    Running,
    Unknown,
}

const TASK_MISSING_MARKER: &str = "__TEAMPROXY_TASK_MISSING__";

fn ps_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// PowerShell printing the task's state name (UTF-8), or a marker line when no such task exists.
pub(crate) fn task_state_query(label: &str) -> String {
    format!(
        "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
         $t = Get-ScheduledTask -TaskPath '\\' -TaskName {} -ErrorAction SilentlyContinue | Select-Object -First 1; \
         if ($t) {{ Write-Output ([string]$t.State) }} else {{ Write-Output '{TASK_MISSING_MARKER}' }}",
        ps_literal(label)
    )
}

/// PowerShell printing what the task starts (`<Execute> <Arguments>`, UTF-8), or the marker line.
pub(crate) fn task_action_query(label: &str) -> String {
    format!(
        "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
         $t = Get-ScheduledTask -TaskPath '\\' -TaskName {} -ErrorAction SilentlyContinue | Select-Object -First 1; \
         if ($t) {{ $t.Actions | ForEach-Object {{ Write-Output ($_.Execute + ' ' + $_.Arguments) }} }} \
         else {{ Write-Output '{TASK_MISSING_MARKER}' }}",
        ps_literal(label)
    )
}

/// Whose server script the registered task runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskScriptOwner {
    /// No such task.
    Missing,
    /// The script in this user's own folder, or no `{label}-server` script at all.
    Ours,
    /// A `{label}-server` script in another folder.
    Elsewhere,
}

/// [`TaskScriptOwner`] of a [`task_action_query`] answer. An unexpanded `%VAR%` folder names no
/// other user's, so it is not taken for one.
pub(crate) fn task_script_owner(action: &str, dir: &Path, label: &str) -> TaskScriptOwner {
    if action.lines().any(|l| l.trim() == TASK_MISSING_MARKER) {
        return TaskScriptOwner::Missing;
    }
    let text = normalize_win_cmd_for_match(action).to_lowercase();
    let runs_script = ["vbs", "cmd"].iter().any(|ext| text.contains(&format!(r"\{label}-server.{ext}").to_lowercase()));
    if runs_script && !text.contains('%') && !command_mentions_task_script(action, dir, label) {
        return TaskScriptOwner::Elsewhere;
    }
    TaskScriptOwner::Ours
}

pub(crate) fn parse_task_state(stdout: &str) -> TaskState {
    let line = stdout
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("");
    match line {
        TASK_MISSING_MARKER => TaskState::Missing,
        l if l.eq_ignore_ascii_case("Disabled") => TaskState::Disabled,
        l if l.eq_ignore_ascii_case("Queued") => TaskState::Queued,
        l if l.eq_ignore_ascii_case("Ready") => TaskState::Ready,
        l if l.eq_ignore_ascii_case("Running") => TaskState::Running,
        _ => TaskState::Unknown,
    }
}

/// Fields of one CSV record (`"a","b ""q""",c`): quotes removed, `""` inside quotes is one `"`.
fn csv_fields(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                field.push('"');
            }
            '"' => quoted = !quoted,
            ',' if !quoted => fields.push(std::mem::take(&mut field)),
            other => field.push(other),
        }
    }
    fields.push(field);
    fields
}

/// SID from `whoami /user /fo csv /nh` (`"pc\user","S-1-5-21-…"`): the last field of the last
/// record. Only that field is read — a user or domain name may itself contain `S-1-` (and be in
/// any code page) — and it must be a well-formed SID.
pub(crate) fn parse_whoami_sid(stdout: &str) -> Option<String> {
    let record = stdout.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    let sid = csv_fields(record).pop()?.trim().to_string();
    let valid = sid
        .strip_prefix("S-1-")
        .is_some_and(|rest| {
            !rest.is_empty()
                && rest.split('-').all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
        });
    valid.then_some(sid)
}

/// wscript waits for the hidden cmd (`, 0, True`), so the task stays Running as long as the server and sees its exit code.
/// The path sits inside a VBScript string (where `"` is written `""`) and then on a `cmd /c`
/// command line, which expands `%VAR%` even inside quotes and has no escape for it there; so a
/// `"`, `%`, line break or NUL in the path is refused rather than rendered.
pub(crate) fn render_server_vbs(cmd_path: &Path) -> Result<String> {
    let path = cmd_path.to_string_lossy();
    reject_line_breaks(&path, "server script path")?;
    if path.contains(['"', '%']) {
        bail!("server script path must not contain '\"' or '%': {path:?}");
    }
    // cmd /s /c ""path"": the outer quotes are always the ones removed, whatever the path holds;
    // /v:off keeps a `!` in the path literal whatever the registry default for delayed expansion.
    Ok(format!(
        "Set shell = CreateObject(\"WScript.Shell\")\r\n\
         WScript.Quit shell.Run(\"cmd.exe /d /v:off /s /c \"\"\"\"{path}\"\"\"\"\", 0, True)\r\n"
    ))
}

/// PowerShell printing `<creation UTC, ISO 8601>|<creation, legacy text>|<command line>` of
/// `pid` (UTF-8), or nothing when no such process exists. The UTC round-trip form is the start
/// token: it does not depend on time zone or culture. The legacy text is what older builds
/// recorded, so their pid files still verify (see [`win_start_token_for`]).
pub(crate) fn win_process_query(pid: u32) -> String {
    format!(
        "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
         $p = Get-CimInstance Win32_Process -Filter \"ProcessId = {pid}\"; \
         if ($p) {{ Write-Output \"$($p.CreationDate.ToUniversalTime().ToString('o'))|$($p.CreationDate)|$($p.CommandLine)\" }}"
    )
}

/// One process as read by [`win_process_query`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WinProcessInfo {
    pub(crate) created_utc: String,
    pub(crate) created_legacy: String,
    pub(crate) command: String,
}

pub(crate) fn parse_win_process(stdout: &str) -> Option<WinProcessInfo> {
    let line = stdout.lines().map(str::trim).find(|l| !l.is_empty())?;
    // The command line may itself contain `|`: it is the last field.
    let mut parts = line.splitn(3, '|');
    let created_utc = parts.next()?.trim().to_string();
    let created_legacy = parts.next()?.trim().to_string();
    let command = parts.next().unwrap_or("").trim().to_string();
    (!created_utc.is_empty()).then_some(WinProcessInfo {
        created_utc,
        created_legacy,
        command,
    })
}

/// Start token of a live process: `win:<creation UTC ISO 8601>`.
pub(crate) fn win_start_token(info: &WinProcessInfo) -> String {
    format!("win:{}", info.created_utc)
}

/// Live start token to compare with `recorded`: a token an older build recorded in the legacy
/// form is compared in that form, every other one in the current UTC form.
pub(crate) fn win_start_token_for(info: &WinProcessInfo, recorded: &str) -> String {
    let legacy = format!("win:{}", info.created_legacy);
    if !info.created_legacy.is_empty() && recorded == legacy {
        legacy
    } else {
        win_start_token(info)
    }
}

/// PowerShell pipeline printing `<pid>|<ppid>|<creation, UTC ticks>|<command line>` of every Win32
/// process (creation 0 when Windows does not say), read by [`parse_win_process_table`].
const WIN_PROCESS_ROWS: &str = "Get-CimInstance Win32_Process | ForEach-Object { \
     $born = if ($_.CreationDate) { $_.CreationDate.ToUniversalTime().Ticks } else { 0 }; \
     Write-Output \"$($_.ProcessId)|$($_.ParentProcessId)|$born|$($_.CommandLine)\" }";

/// PowerShell that prints [`WIN_PROCESS_ROWS`] in UTF-8 so Rust can walk the task wrapper tree
/// (`wscript.exe` → `cmd.exe` → `teamproxy.exe`) deterministically.
pub(crate) fn win_process_table_query() -> String {
    format!("[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); {WIN_PROCESS_ROWS}")
}

/// One row from [`WIN_PROCESS_ROWS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WinProcessRow {
    pub(crate) pid: u32,
    pub(crate) ppid: u32,
    /// Creation time in UTC ticks; 0 when unknown.
    pub(crate) born: u64,
    pub(crate) command: String,
}

impl WinProcessRow {
    /// Started by `parent`. Windows keeps the parent pid of a process whose parent has ended, and
    /// that pid may since belong to another program: a process older than `parent` is not its
    /// child, and neither is one whose age cannot be told (it would be killed on a guess).
    fn is_child_of(&self, parent: &WinProcessRow) -> bool {
        self.ppid == parent.pid && parent.born > 0 && self.born >= parent.born
    }
}

pub(crate) fn parse_win_process_table(stdout: &str) -> Vec<WinProcessRow> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(4, '|');
        let (Some(pid_raw), Some(ppid_raw), Some(born_raw)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(pid), Ok(ppid), Ok(born)) =
            (pid_raw.trim().parse::<u32>(), ppid_raw.trim().parse::<u32>(), born_raw.trim().parse::<u64>())
        else {
            continue;
        };
        let command = parts.next().unwrap_or("").trim().to_string();
        out.push(WinProcessRow { pid, ppid, born, command });
    }
    out
}

/// [`collect_task_tree_pids`] over what the [`win_process_table_query`] process returned. A failed
/// query is an error, never "nothing to stop": the caller would leave the server running and call
/// it stopped. So is an empty table — the query's own process is always in it.
pub(crate) fn task_tree_pids_from_query(
    success: bool,
    stdout: &str,
    stderr: &str,
    exclude_pid: u32,
    dir: &Path,
    label: &str,
) -> Result<Vec<u32>> {
    let rows = parse_win_process_table(stdout);
    if !success || rows.is_empty() {
        bail!("could not list the running processes (Win32_Process): {}", stderr.trim());
    }
    Ok(collect_task_tree_pids(exclude_pid, &rows, dir, label))
}

fn normalize_win_cmd_for_match(raw: &str) -> String {
    raw.replace(r"\\?\", "")
        .replace('/', r"\")
        .to_lowercase()
}

fn win_join_script(dir: &Path, file_name: &str) -> String {
    let base = normalize_win_cmd_for_match(&dir.to_string_lossy());
    let base = base.trim_end_matches('\\');
    format!(r"{base}\{file_name}").to_lowercase()
}

fn contains_exact_path_token(haystack_norm: &str, needle_norm: &str) -> bool {
    if needle_norm.is_empty() {
        return false;
    }
    let mut search_from = 0;
    while let Some(rel) = haystack_norm[search_from..].find(needle_norm) {
        let idx = search_from + rel;
        let after = idx + needle_norm.len();
        let boundary_ok = matches!(
            haystack_norm[after..].chars().next(),
            None | Some('"' | '\'' | ' ' | '\t')
        );
        if boundary_ok {
            return true;
        }
        search_from = idx + needle_norm.chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// `true` when `command` invokes `{dir}\{label}-server.vbs` or `{dir}\{label}-server.cmd`
/// (case- and slash-insensitive, bounded so `.cmd.next-…` staging paths never match).
pub(crate) fn command_mentions_task_script(command: &str, dir: &Path, label: &str) -> bool {
    let cmd_norm = normalize_win_cmd_for_match(command);
    let vbs = win_join_script(dir, &format!("{label}-server.vbs"));
    let cmd = win_join_script(dir, &format!("{label}-server.cmd"));
    contains_exact_path_token(&cmd_norm, &vbs) || contains_exact_path_token(&cmd_norm, &cmd)
}

/// Collect PIDs belonging to `label`'s scheduled-task runner tree (`wscript.exe`, `cmd.exe`, and
/// all descendant processes such as `teamproxy.exe` or a backoff sleep), ordered parents-first
/// (BFS) so killing an outer wrapper terminates its children before the loop can iterate again.
/// `exclude_pid` (the caller itself) is never included.
pub(crate) fn collect_task_tree_pids(
    exclude_pid: u32,
    rows: &[WinProcessRow],
    dir: &Path,
    label: &str,
) -> Vec<u32> {
    let mut targets: Vec<&WinProcessRow> = Vec::new();
    for row in rows {
        if row.pid > 0
            && row.pid != exclude_pid
            && command_mentions_task_script(&row.command, dir, label)
            && !targets.iter().any(|t| t.pid == row.pid)
        {
            targets.push(row);
        }
    }
    let mut idx = 0;
    while idx < targets.len() {
        let parent = targets[idx];
        for row in rows {
            if row.pid > 0
                && row.pid != exclude_pid
                && row.is_child_of(parent)
                && !targets.iter().any(|t| t.pid == row.pid)
            {
                targets.push(row);
            }
        }
        idx += 1;
    }
    targets.iter().map(|t| t.pid).collect()
}

/// `true` when `target_pid` (or one of its ancestors up to 32 hops) executes `label`'s scheduled
/// task `.vbs` or `.cmd` script under `dir`.
pub(crate) fn process_runs_under_task_scripts(
    target_pid: u32,
    rows: &[WinProcessRow],
    dir: &Path,
    label: &str,
) -> bool {
    let mut cur = rows.iter().find(|r| target_pid != 0 && r.pid == target_pid);
    let mut visited = Vec::with_capacity(32);
    while let Some(row) = cur {
        if visited.len() == 32 || visited.contains(&row.pid) {
            return false;
        }
        visited.push(row.pid);
        if command_mentions_task_script(&row.command, dir, label) {
            return true;
        }
        cur = rows.iter().find(|parent| parent.pid != 0 && row.is_child_of(parent));
    }
    false
}

/// [`process_runs_under_task_scripts`] over what the [`win_process_table_query`] process returned;
/// `None` when the query failed or does not list `pid`.
pub(crate) fn task_runs_process_from_query(
    success: bool,
    stdout: &str,
    pid: u32,
    dir: &Path,
    label: &str,
) -> Option<bool> {
    let rows = parse_win_process_table(stdout);
    (success && pid != 0 && rows.iter().any(|r| r.pid == pid))
        .then(|| process_runs_under_task_scripts(pid, &rows, dir, label))
}

/// Single PowerShell query checking whether scheduled task `label` is both `Enabled` and
/// `Running`, and — only when it is — emitting the Win32 process table so Rust can verify
/// whether the current server PID descends from that task's `.vbs`/`.cmd` wrapper.
pub(crate) fn scheduled_service_membership_query(label: &str) -> String {
    format!(
        "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
         $t = Get-ScheduledTask -TaskPath '\\' -TaskName {} -ErrorAction SilentlyContinue | Select-Object -First 1; \
         if ($t -and $t.Settings.Enabled -and ([string]$t.State -eq 'Running')) {{ \
           Write-Output 'TASK|1'; \
           {WIN_PROCESS_ROWS} \
         }} else {{ Write-Output 'TASK|0' }}",
        ps_literal(label)
    )
}

/// Parse the output of [`scheduled_service_membership_query`] and return `true` iff the task is
/// enabled + running and `self_pid` runs under `label`'s `.vbs`/`.cmd` script in `dir`.
pub(crate) fn parse_scheduled_service_membership(
    stdout: &str,
    self_pid: u32,
    dir: &Path,
    label: &str,
) -> bool {
    let mut lines = stdout.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines.next() != Some("TASK|1") {
        return false;
    }
    let rest: String = lines.collect::<Vec<_>>().join("\n");
    let rows = parse_win_process_table(&rest);
    process_runs_under_task_scripts(self_pid, &rows, dir, label)
}

/// `true` when `file_name` is a staged handover token (`.{label}-server.cmd.next-<pid>` or its
/// transient `.swap` copy) written by [`hand_over_service_restart`]. Deleting matching files in
/// `service_stop` cancels any in-flight detached handover helper so an explicit `stop` always wins.
pub(crate) fn is_staged_handover_file_name(file_name: &str, label: &str) -> bool {
    let prefix = format!(".{label}-server.cmd.next-");
    if !file_name
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(&prefix))
    {
        return false;
    }
    let tail = &file_name[prefix.len()..];
    let pid_part = if tail.len() > 5 && tail[tail.len() - 5..].eq_ignore_ascii_case(".swap") {
        &tail[..tail.len() - 5]
    } else {
        tail
    };
    !pid_part.is_empty() && pid_part.chars().all(|c| c.is_ascii_digit())
}

/// `true` when `dir` holds a fresh staged handover token for `label` (modified within `max_age` of
/// `now`) so `service_status` continues reporting the scheduled service as running across the
/// detached helper's `schtasks /End` → `.cmd` swap → `schtasks /Run` window.
pub(crate) fn has_active_staged_handover_in_dir(
    dir: &Path,
    label: &str,
    now: std::time::SystemTime,
    max_age: std::time::Duration,
) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_staged_handover_file_name(name_str, label) {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        let fresh = match now.duration_since(modified) {
            Ok(age) => age <= max_age,
            Err(_) => true,
        };
        if fresh {
            return true;
        }
    }
    false
}

/// Build [`crate::ServiceStatus`] for Windows scheduled task `label`, keeping `running = true`
/// while an active detached handover token is still transitioning an enabled task between `/End`
/// and `/Run` so an explicit `stop` always invokes `service_stop` instead of returning `not_running`.
pub(crate) fn windows_service_status(
    label: &str,
    state: TaskState,
    active_handover: bool,
) -> crate::ServiceStatus {
    let installed = state != TaskState::Missing;
    let enabled = installed && state != TaskState::Disabled;
    let handover_running = enabled && state != TaskState::Running && active_handover;
    let running = state == TaskState::Running || handover_running;
    let detail = if handover_running {
        Some(format!("scheduled task {state:?} (handover in progress)"))
    } else {
        installed.then(|| format!("scheduled task {state:?}"))
    };
    crate::ServiceStatus {
        label: label.to_string(),
        installed,
        enabled,
        running,
        pid: None,
        detail,
        legacy: Vec::new(),
    }
}

/// Remove every staged handover token for `label` under `dir` so an in-flight detached handover
/// helper sees the cancellation and does not revive a stopped task.
pub(crate) fn remove_staged_handover_files_in_dir(dir: &Path, label: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(name_str) = name.to_str() {
            if is_staged_handover_file_name(name_str, label) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// PowerShell script run by the detached helper process during `HandOver::RestartService`
/// (legacy one-shot `.cmd` → supervised-loop `.cmd` transition without re-running `install`):
/// 1. Waits briefly for the drained server `old_server_pid` to exit.
/// 2. Collects the old task wrapper PIDs (`wscript`/`cmd` + descendants excluding `$PID`) **before**
///    `/End`, by the rule of [`WinProcessRow::is_child_of`].
/// 3. Ends the scheduled task first (`schtasks.exe /End`) so `<RestartOnFailure>` is never armed.
/// 4. Terminates each surviving collected PID individually via `Stop-Process -Force` (never
///    `taskkill /T`, because this helper's own `ParentProcessId` chain descends from the old
///    `wscript`/`cmd` wrapper and `/T` on an ancestor would kill the helper itself before the swap!).
/// 5. Waits for Task Scheduler to leave `Running` (avoiding `<MultipleInstancesPolicy>IgnoreNew`).
/// 6. Keeps `staged_cmd` on disk as an active cancellation token across both the atomic `.cmd`
///    swap (`Copy-Item` to `$staged.swap` -> `Move-Item` to `dest_cmd`) and `schtasks.exe /Run`
///    retries: if `service_stop` removes `staged_cmd` (or the task is disabled/removed), the
///    helper aborts immediately — running the same `Stop-TaskTree` (`/End` + surviving wrapper
///    and server `Stop-Process -Force`) whenever `/Run` has already executed — so `stop` strictly
///    wins without leaving an orphaned `.cmd` supervisor loop or server process behind.
/// 7. Starts the task again (`schtasks.exe /Run`) — under the new supervised-loop `.cmd` when
///    swapped, or falling back to the existing `.cmd` after recording a `[upgrade-handover] WARN:`
///    diagnostic line to `log_path` when `.cmd` replacement failed — and if starting fails all
///    retries without cancellation, appends a `[upgrade-handover] ERROR:` line to `log_path` so
///    the pool never remains down silently.
pub(crate) fn render_detached_service_handover_ps(
    old_server_pid: u32,
    dir: &Path,
    label: &str,
    staged_cmd: &Path,
    dest_cmd: &Path,
    log_path: &Path,
) -> String {
    let vbs_path = dir.join(format!("{label}-server.vbs"));
    let cmd_match_path = dir.join(format!("{label}-server.cmd"));
    format!(
        "$ErrorActionPreference = 'SilentlyContinue'; \
         $ProgressPreference = 'SilentlyContinue'; \
         $oldPid = {old_server_pid}; \
         $label = {label_lit}; \
         $vbs = {vbs_lit}; \
         $cmdMatch = {cmd_match_lit}; \
         $staged = {staged_lit}; \
         $swapTmp = \"$staged.swap\"; \
         $dest = {dest_lit}; \
         $logPath = {log_lit}; \
         function Get-Born($p) {{ if ($p.CreationDate) {{ $p.CreationDate.ToUniversalTime().Ticks }} else {{ 0 }} }}; \
         function Stop-TaskTree {{ \
           $targets = New-Object 'System.Collections.Generic.List[uint32]'; \
           $seen = New-Object 'System.Collections.Generic.HashSet[uint32]'; \
           $born = @{{}}; \
           for ($pass = 0; $pass -lt 2; $pass++) {{ \
             $all = @(Get-CimInstance Win32_Process); \
             foreach ($p in $all) {{ \
               $c = $p.CommandLine; \
               if ($p.ProcessId -ne $PID -and $c -and ($c.IndexOf($vbs, [StringComparison]::OrdinalIgnoreCase) -ge 0 -or $c.IndexOf($cmdMatch, [StringComparison]::OrdinalIgnoreCase) -ge 0)) {{ \
                 if ($seen.Add([uint32]$p.ProcessId)) {{ [void]$targets.Add([uint32]$p.ProcessId); $born[[uint32]$p.ProcessId] = Get-Born $p }} \
               }} \
             }}; \
             for ($idx = 0; $idx -lt $targets.Count; $idx++) {{ \
               $parent = $targets[$idx]; \
               foreach ($p in $all) {{ \
                 if ($p.ProcessId -ne $PID -and [uint32]$p.ParentProcessId -eq $parent -and $born[$parent] -gt 0 -and (Get-Born $p) -ge $born[$parent]) {{ \
                   if ($seen.Add([uint32]$p.ProcessId)) {{ [void]$targets.Add([uint32]$p.ProcessId); $born[[uint32]$p.ProcessId] = Get-Born $p }} \
                 }} \
               }} \
             }}; \
             if ($pass -eq 0) {{ & schtasks.exe /End /TN $label >$null 2>$null }} \
           }}; \
           foreach ($tp in $targets) {{ \
             if (Get-Process -Id $tp -ErrorAction SilentlyContinue) {{ \
               Stop-Process -Id $tp -Force -ErrorAction SilentlyContinue \
             }} \
           }}; \
           for ($i = 0; $i -lt 40; $i++) {{ \
             $alive = $false; \
             foreach ($tp in $targets) {{ \
               if (Get-Process -Id $tp -ErrorAction SilentlyContinue) {{ $alive = $true; break }} \
             }}; \
             if (-not $alive) {{ break }}; \
             Start-Sleep -Milliseconds 50 \
           }} \
         }}; \
         for ($i = 0; $i -lt 100; $i++) {{ \
           if (-not (Get-Process -Id $oldPid -ErrorAction SilentlyContinue)) {{ break }}; \
           Start-Sleep -Milliseconds 50 \
         }}; \
         Stop-TaskTree; \
         for ($i = 0; $i -lt 50; $i++) {{ \
           $t = Get-ScheduledTask -TaskPath '\\' -TaskName $label -ErrorAction SilentlyContinue | Select-Object -First 1; \
           if (-not $t -or ([string]$t.State -ne 'Running')) {{ break }}; \
           Start-Sleep -Milliseconds 100 \
         }}; \
         if (-not (Test-Path -LiteralPath $staged)) {{ \
           Remove-Item -LiteralPath $swapTmp -Force -ErrorAction SilentlyContinue; \
           exit 0 \
         }}; \
         $tPre = Get-ScheduledTask -TaskPath '\\' -TaskName $label -ErrorAction SilentlyContinue | Select-Object -First 1; \
         if (-not $tPre -or (-not $tPre.Settings.Enabled)) {{ \
           Remove-Item -LiteralPath $staged, $swapTmp -Force -ErrorAction SilentlyContinue; \
           exit 0 \
         }}; \
         $swapped = $false; \
         for ($attempt = 1; $attempt -le 8; $attempt++) {{ \
           if (-not (Test-Path -LiteralPath $staged)) {{ \
             Remove-Item -LiteralPath $swapTmp -Force -ErrorAction SilentlyContinue; \
             exit 0 \
           }}; \
           Copy-Item -LiteralPath $staged -Destination $swapTmp -Force -ErrorAction SilentlyContinue; \
           if (Test-Path -LiteralPath $swapTmp) {{ \
             Move-Item -LiteralPath $swapTmp -Destination $dest -Force -ErrorAction SilentlyContinue; \
             if (-not (Test-Path -LiteralPath $swapTmp)) {{ $swapped = $true; break }} \
           }}; \
           Start-Sleep -Milliseconds (50 * $attempt) \
         }}; \
         if (-not (Test-Path -LiteralPath $staged)) {{ \
           Remove-Item -LiteralPath $swapTmp -Force -ErrorAction SilentlyContinue; \
           exit 0 \
         }}; \
         $tPreRun = Get-ScheduledTask -TaskPath '\\' -TaskName $label -ErrorAction SilentlyContinue | Select-Object -First 1; \
         if (-not $tPreRun -or (-not $tPreRun.Settings.Enabled) -or (-not (Test-Path -LiteralPath $dest))) {{ \
           Remove-Item -LiteralPath $staged, $swapTmp -Force -ErrorAction SilentlyContinue; \
           exit 0 \
         }}; \
         if (-not $swapped) {{ \
           try {{ \
             $logDir = Split-Path -Parent $logPath; \
             if ($logDir -and (-not (Test-Path -LiteralPath $logDir))) {{ New-Item -ItemType Directory -Force -Path $logDir | Out-Null }}; \
             $warnLine = \"[upgrade-handover] WARN: failed to replace '$dest' after 8 attempts; restarting scheduled task '$label' with existing .cmd (cmd_swapped=$swapped)`r`n\"; \
             [System.IO.File]::AppendAllText($logPath, $warnLine, [System.Text.UTF8Encoding]::new($false)) \
           }} catch {{}} \
         }}; \
         $started = $false; \
         $ranOnce = $false; \
         $finalState = 'Missing'; \
         for ($attempt = 1; $attempt -le 5; $attempt++) {{ \
           if (-not (Test-Path -LiteralPath $staged)) {{ \
             if ($ranOnce) {{ Stop-TaskTree }}; \
             Remove-Item -LiteralPath $swapTmp -Force -ErrorAction SilentlyContinue; \
             exit 0 \
           }}; \
           $tCur = Get-ScheduledTask -TaskPath '\\' -TaskName $label -ErrorAction SilentlyContinue | Select-Object -First 1; \
           if (-not $tCur -or (-not $tCur.Settings.Enabled) -or (-not (Test-Path -LiteralPath $dest))) {{ \
             if ($ranOnce) {{ Stop-TaskTree }}; \
             Remove-Item -LiteralPath $staged, $swapTmp -Force -ErrorAction SilentlyContinue; \
             exit 0 \
           }}; \
           $ranOnce = $true; \
           & schtasks.exe /Run /TN $label >$null 2>$null; \
           Start-Sleep -Milliseconds 300; \
           if (-not (Test-Path -LiteralPath $staged)) {{ \
             Stop-TaskTree; \
             Remove-Item -LiteralPath $swapTmp -Force -ErrorAction SilentlyContinue; \
             exit 0 \
           }}; \
           $tAfter = Get-ScheduledTask -TaskPath '\\' -TaskName $label -ErrorAction SilentlyContinue | Select-Object -First 1; \
           if ($tAfter) {{ $finalState = [string]$tAfter.State }}; \
           if ($tAfter -and ([string]$tAfter.State -eq 'Running')) {{ $started = $true; break }}; \
           Start-Sleep -Milliseconds 300 \
         }}; \
         if ($ranOnce -and (-not (Test-Path -LiteralPath $staged))) {{ \
           Stop-TaskTree; \
           Remove-Item -LiteralPath $swapTmp -Force -ErrorAction SilentlyContinue; \
           exit 0 \
         }}; \
         Remove-Item -LiteralPath $staged, $swapTmp -Force -ErrorAction SilentlyContinue; \
         if (-not $started) {{ \
           try {{ \
             $logDir = Split-Path -Parent $logPath; \
             if ($logDir -and (-not (Test-Path -LiteralPath $logDir))) {{ New-Item -ItemType Directory -Force -Path $logDir | Out-Null }}; \
             $line = \"[upgrade-handover] ERROR: scheduled task '$label' failed to restart after update (cmd_swapped=$swapped, state=$finalState)`r`n\"; \
             [System.IO.File]::AppendAllText($logPath, $line, [System.Text.UTF8Encoding]::new($false)) \
           }} catch {{}} \
         }}",
        label_lit = ps_literal(label),
        vbs_lit = ps_literal(&vbs_path.to_string_lossy()),
        cmd_match_lit = ps_literal(&cmd_match_path.to_string_lossy()),
        staged_lit = ps_literal(&staged_cmd.to_string_lossy()),
        dest_lit = ps_literal(&dest_cmd.to_string_lossy()),
        log_lit = ps_literal(&log_path.to_string_lossy()),
    )
}

/// Seam for unit-testing Windows `service_stop` command ordering on every OS.
pub(crate) trait WindowsStopRunner {
    fn collect_target_pids(&mut self, dir: &Path, label: &str) -> Result<Vec<u32>>;
    fn schtasks_end(&mut self, label: &str) -> Result<(bool, String)>;
    fn query_task_state(&mut self, label: &str) -> Result<TaskState>;
    fn is_process_alive(&mut self, pid: u32) -> bool;
    fn kill_process_tree(&mut self, pid: u32);
}

/// Stop a Windows scheduled-task service safely (#17):
/// 1. Collect the task's wrapper/descendant PIDs (`wscript.exe` → `cmd.exe` → `teamproxy.exe`) first.
/// 2. Run `schtasks /End` **before** killing anything so Task Scheduler marks the task stopped cleanly
///    and never arms its `<RestartOnFailure><Interval>PT1M</Interval>` timer.
/// 3. Terminate only the collected PIDs that are still alive after `/End` (`wscript.exe` exits on
///    `/End`, while the child `cmd.exe` supervisor loop and server process survive `/End` and are
///    reaped tree-first by `taskkill /T /F`).
pub(crate) fn stop_windows_service_with(
    dir: &Path,
    label: &str,
    runner: &mut dyn WindowsStopRunner,
) -> Result<()> {
    // Cancel any in-flight detached handover helper before and after stopping so its `/Run` step
    // sees the missing staging token and never revives a service the user explicitly stopped.
    remove_staged_handover_files_in_dir(dir, label);
    // Not knowing what runs is an error before `/End`: the loop and the server outlive `/End`.
    let pids = runner.collect_target_pids(dir, label)?;
    let (ok, stderr) = runner.schtasks_end(label)?;
    // `/End` fails (with a localized message) when the task is missing or not running: stopping is
    // idempotent, so only a task that is still Running counts as a failure — and we must not
    // `taskkill` while Task Scheduler still considers the task Running.
    if !ok && runner.query_task_state(label)? == TaskState::Running {
        bail!("schtasks /End failed: {}", stderr.trim());
    }
    for pid in pids {
        if runner.is_process_alive(pid) {
            runner.kill_process_tree(pid);
        }
    }
    remove_staged_handover_files_in_dir(dir, label);
    Ok(())
}

/// Seam for unit-testing Windows `service_restart` ordering (stop → in-place legacy `.cmd` upgrade
/// → wait out of `Running` → start) on every OS.
pub(crate) trait WindowsRestartRunner {
    fn stop(&mut self, label: &str) -> Result<()>;
    fn read_cmd(&mut self, cmd_path: &Path) -> Option<String>;
    fn write_cmd(&mut self, cmd_path: &Path, content: &str) -> Result<()>;
    fn record_cmd_upgrade_failure(
        &mut self,
        log_path: &Path,
        cmd_path: &Path,
        label: &str,
        err: &anyhow::Error,
    );
    fn query_task_state(&mut self, label: &str) -> Result<TaskState>;
    fn sleep_poll(&mut self);
    fn start(&mut self, label: &str) -> Result<()>;
}

pub(crate) fn restart_windows_service_with(
    dir: &Path,
    config: &ServiceConfig,
    runner: &mut dyn WindowsRestartRunner,
    host: &dyn CmdHost,
) -> Result<()> {
    let label = config.label.as_str();
    runner.stop(label)?;
    let cmd_path = dir.join(format!("{label}-server.cmd"));
    let existing = runner.read_cmd(&cmd_path);
    let (log_from, err) = match plan_server_cmd(existing.as_deref(), config, host) {
        ServerCmdPlan::Write(new) => match runner.write_cmd(&cmd_path, &new) {
            Ok(()) => (new, None),
            Err(err) => (new, Some(err)),
        },
        ServerCmdPlan::Leave(reason) => {
            (existing.unwrap_or_default(), reason.map(|r| anyhow::anyhow!(r)))
        }
    };
    if let Some(err) = err {
        let log_path = resolve_handover_log_path(&log_from, &config.log_path, host);
        runner.record_cmd_upgrade_failure(&log_path, &cmd_path, label, &err);
    }
    // Task XML sets `<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>`; wait until
    // Task Scheduler transitions out of `Running` so `schtasks /Run` is never silently ignored.
    for _ in 0..50 {
        if !matches!(runner.query_task_state(label), Ok(TaskState::Running)) {
            break;
        }
        runner.sleep_poll();
    }
    runner.start(label)
}

/// The files a task's service consists of: `[server .cmd, server .vbs, task definition .xml]`.
pub(crate) fn task_files(dir: &Path, label: &str) -> [PathBuf; 3] {
    ["-server.cmd", "-server.vbs", "-task.xml"].map(|suffix| dir.join(format!("{label}{suffix}")))
}

/// What an install does with Task Scheduler, for [`PreviousTask`] (tests record it on every OS).
pub(crate) trait TaskRegistrar {
    fn stop(&mut self, label: &str) -> Result<()>;
    /// Stop and delete the task and its files.
    fn uninstall(&mut self, label: &str) -> Result<()>;
    /// `schtasks /Create /F` from a definition file.
    fn create(&mut self, label: &str, xml: &Path) -> Result<()>;
    fn disable(&mut self, label: &str) -> Result<()>;
    fn start(&mut self, label: &str) -> Result<()>;
}

/// The task and files an install replaces, read before it changes anything.
#[derive(Debug)]
pub(crate) struct PreviousTask {
    label: String,
    state: TaskState,
    /// [`task_files`] that existed, with their bytes.
    files: Vec<(PathBuf, Vec<u8>)>,
    xml: PathBuf,
}

impl PreviousTask {
    pub(crate) fn read(dir: &Path, label: &str, state: TaskState) -> Result<Self> {
        let paths = task_files(dir, label);
        let xml = paths[2].clone();
        let mut files = Vec::new();
        for path in paths {
            match std::fs::read(&path) {
                Ok(bytes) => files.push((path, bytes)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(anyhow::anyhow!(e).context(format!("failed to read {}", path.display()))),
            }
        }
        Ok(Self { label: label.to_string(), state, files, xml })
    }

    /// Undo a finished install ([`crate::ServiceInstallUndo`]): the new task is stopped, and the old
    /// one registered again from its own files — or the new one deleted when there was none.
    pub(crate) fn put_back(&self, tasks: &mut dyn TaskRegistrar) -> Result<Vec<String>> {
        if self.state == TaskState::Missing {
            return tasks.uninstall(&self.label).map(|()| Vec::new());
        }
        let failures = self.register_again(tasks).err().map(|e| format!("{}: {e:#}", self.label));
        crate::undo_outcome(vec![self.label.clone()], failures.into_iter().collect(), Vec::new())
    }

    fn register_again(&self, tasks: &mut dyn TaskRegistrar) -> Result<()> {
        // A running cmd re-reads its batch file after each command.
        tasks.stop(&self.label)?;
        if !self.files.iter().any(|(path, _)| *path == self.xml) {
            bail!("전에 있던 예약 작업의 정의 파일({})이 없어 다시 등록할 수 없습니다", self.xml.display());
        }
        for (path, bytes) in &self.files {
            crate::write_atomic_file(path, bytes, false)
                .map_err(|e| e.context(format!("failed to write {}", path.display())))?;
        }
        tasks.create(&self.label, &self.xml)?;
        match self.state {
            TaskState::Disabled => tasks.disable(&self.label),
            TaskState::Running | TaskState::Queued => tasks.start(&self.label),
            TaskState::Ready | TaskState::Unknown | TaskState::Missing => Ok(()),
        }
    }
}

/// PowerShell that prints the pids whose command line runs this task's `.vbs` or `.cmd` (wscript and cmd), never itself.
pub(crate) fn task_process_query(dir: &Path, label: &str) -> String {
    let lit = |p: PathBuf| p.to_string_lossy().replace('\'', "''");
    format!(
        "$n = @('{}', '{}'); Get-CimInstance Win32_Process | Where-Object {{ $c = $_.CommandLine; $_.ProcessId -ne $PID -and $c -and ($n | Where-Object {{ $c.IndexOf($_, [StringComparison]::OrdinalIgnoreCase) -ge 0 }}) }} | ForEach-Object {{ $_.ProcessId }}",
        lit(dir.join(format!("{label}-server.vbs"))),
        lit(dir.join(format!("{label}-server.cmd"))),
    )
}

/// Combine Windows UTF-16 `USERDOMAIN` + `USERNAME` environment variables into the
/// `DOMAIN\User` (or bare `User`) identity for Scheduled Task XML `<UserId>`, avoiding
/// OEM/CP949 code-page corruption from `whoami` stdout on non-ASCII accounts.
pub(crate) fn format_task_user_from_env(
    domain: Option<&str>,
    user: Option<&str>,
) -> Option<String> {
    let user = user?.trim();
    if user.is_empty() {
        return None;
    }
    match domain.map(str::trim).filter(|d| !d.is_empty()) {
        Some(domain) => Some(format!("{domain}\\{user}")),
        None => Some(user.to_string()),
    }
}

pub(crate) fn render_task_xml(config: &ServiceConfig, user: &str, runner_cmd: &Path) -> String {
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
      <Interval>PT{restart_mins}M</Interval>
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
        pool = xml_escape(&config.pool),
        restart_mins = TASK_RESTART_INTERVAL_MINUTES,
    )
}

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
            stop_grace: std::time::Duration::from_secs(45),
        }
    }

    #[test]
    fn server_vbs_waits_for_the_hidden_cmd_and_returns_its_exit_code() {
        let vbs =
            render_server_vbs(Path::new(r"C:\Users\u\AppData\Local\teamproxy\teamclaude-server.cmd")).unwrap();
        assert_eq!(
            vbs,
            "Set shell = CreateObject(\"WScript.Shell\")\r\n\
             WScript.Quit shell.Run(\"cmd.exe /d /v:off /s /c \"\"\"\"C:\\Users\\u\\AppData\\Local\\teamproxy\\teamclaude-server.cmd\"\"\"\"\", 0, True)\r\n"
        );
        // `&` and non-ASCII stay inside the cmd quotes; nothing else is needed for them.
        assert!(render_server_vbs(Path::new(r"C:\Users\a&b 홍\t.cmd")).is_ok());
    }

    #[test]
    fn server_vbs_refuses_paths_that_could_break_out_of_the_string_or_expand() {
        for bad in [
            "C:\\Users\\a\"\r\nCreateObject(\"x\")\\t.cmd",
            "C:\\Users\\a\nb\\t.cmd",
            "C:\\Users\\a\0b\\t.cmd",
            "C:\\Users\\a\"b\\t.cmd",
            "C:\\Users\\%USERNAME%\\t.cmd",
        ] {
            assert!(render_server_vbs(Path::new(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn server_cmd_supervises_in_a_loop_and_backs_off_only_on_failure() {
        let cmd = render_server_cmd(&sample_config()).unwrap();
        assert!(cmd.starts_with(
            "@echo off\r\nchcp 65001 >nul 2>nul\r\nsetlocal EnableExtensions DisableDelayedExpansion\r\nset \"ERRORLEVEL=\"\r\n"
        ));
        assert_eq!(cmd_env_value(&cmd, "TEAMPROXY_SUPERVISED").as_deref(), Some("1"), "{cmd}");
        assert!(cmd.contains("set \"TEAMCLAUDE_CONFIG=C:\\Users\\u\\.config\\teamclaude.json\"\r\n"));
        assert!(cmd.contains("set \"LOG=C:\\Users\\u\\AppData\\Local\\teamproxy\\logs\\claude.log\"\r\n"));
        let loop_pos = cmd.find("\r\n:loop\r\n").expect("supervised :loop label");
        let rotate_pos = cmd
            .find("if exist \"%LOG%\" for %%F in (\"%LOG%\") do if %%~zF GTR 10485760 move /y \"%LOG%\" \"%LOG%.1\" >nul\r\n")
            .expect("10 MB log rotation inside loop");
        let exec_pos = cmd
            .find("\"C:\\Users\\u\\.local\\bin\\teamproxy.exe\" \"claude\" \"server\" >> \"%LOG%\" 2>&1\r\n")
            .expect("server execution line");
        let zero_restart_pos = cmd
            .find("if \"%ERRORLEVEL%\"==\"0\" goto loop\r\n")
            .expect("immediate restart on clean exit 0");
        let backoff_line = render_cmd_backoff_line();
        let backoff_pos = cmd
            .find(&backoff_line)
            .expect("non-zero exit backoff derived from TASK_RESTART_INTERVAL_SECS");
        assert!(
            loop_pos < rotate_pos
                && rotate_pos < exec_pos
                && exec_pos < zero_restart_pos
                && zero_restart_pos < backoff_pos
        );
        assert!(cmd.ends_with("\r\ngoto loop\r\n"), "{cmd}");
        assert!(!cmd.contains("exit /b"), "supervised loop must not exit on server exit: {cmd}");
        assert!(!cmd.replace("\r\n", "").contains('\n'), "cmd lines must be CRLF");
        assert!(is_supervised_server_cmd(&cmd));
    }

    #[test]
    fn server_cmd_backoff_follows_system_powershell_rule_with_ping_fallback() {
        let cmd = render_server_cmd(&sample_config()).unwrap();
        let sysroot_ps = format!("\"%SystemRoot%\\{WINDOWS_POWERSHELL_REL_PATH}\"");
        let windir_ps = format!("\"%WINDIR%\\{WINDOWS_POWERSHELL_REL_PATH}\"");
        let sysroot_pos = cmd
            .find(&format!("if exist {sysroot_ps} ({sysroot_ps} "))
            .expect("SystemRoot inbox PowerShell checked first");
        let windir_pos = cmd
            .find(&format!("else if exist {windir_ps} ({windir_ps} "))
            .expect("WINDIR inbox PowerShell checked second");
        let bare_pos = cmd
            .find("else (powershell.exe -NoProfile -NonInteractive")
            .expect("PATH powershell.exe checked only as third fallback");
        assert!(
            sysroot_pos < windir_pos && windir_pos < bare_pos,
            "resolution order must match system_powershell_exe: {cmd}"
        );
        assert!(
            !cmd.contains("\r\npowershell "),
            "backoff must never start with bare `powershell` on PATH: {cmd}"
        );
        let expected_ping = format!(
            "|| \"%SystemRoot%\\System32\\PING.EXE\" -n {} 127.0.0.1 >nul 2>nul || ping.exe -n {} 127.0.0.1 >nul 2>nul)",
            TASK_RESTART_INTERVAL_SECS + 1,
            TASK_RESTART_INTERVAL_SECS + 1,
        );
        assert_eq!(
            cmd.matches(&expected_ping).count(),
            3,
            "every branch must fall back to a {TASK_RESTART_INTERVAL_SECS}s ping delay when PowerShell is missing or fails: {cmd}"
        );
    }

    #[test]
    fn task_xml_runs_wscript_in_batch_mode_on_the_vbs() {
        let xml = render_task_xml(&sample_config(), r"PC\u", Path::new(r"C:\t\teamclaude-server.vbs"));
        assert!(xml.contains("<Command>wscript.exe</Command>"));
        assert!(xml.contains("<Arguments>//B //Nologo \"C:\\t\\teamclaude-server.vbs\"</Arguments>"));
        assert!(xml.contains("<UserId>PC\\u</UserId>"));
        assert!(xml.contains("<Enabled>true</Enabled>\n    <Hidden>"));
    }

    #[test]
    fn format_task_user_from_env_preserves_unicode_and_handles_missing_domain() {
        assert_eq!(
            format_task_user_from_env(Some("DESKTOP-1"), Some("홍길동")).as_deref(),
            Some(r"DESKTOP-1\홍길동")
        );
        assert_eq!(
            format_task_user_from_env(Some("  MY-PC  "), Some("  김형수  ")).as_deref(),
            Some(r"MY-PC\김형수")
        );
        assert_eq!(
            format_task_user_from_env(None, Some("홍길동")).as_deref(),
            Some("홍길동")
        );
        assert_eq!(
            format_task_user_from_env(Some("   "), Some("alice")).as_deref(),
            Some("alice")
        );
        assert_eq!(format_task_user_from_env(Some("DESKTOP-1"), None), None);
        assert_eq!(format_task_user_from_env(Some("DESKTOP-1"), Some("   ")), None);
        assert_eq!(format_task_user_from_env(None, None), None);
        // Combined result embeds cleanly into UTF-16 task XML without U+FFFD replacement chars.
        let id = format_task_user_from_env(Some("PC"), Some("홍길동")).unwrap();
        let xml = render_task_xml(&sample_config(), &id, Path::new(r"C:\t\teamclaude-server.vbs"));
        assert!(xml.contains("<UserId>PC\\홍길동</UserId>"), "{xml}");
        assert!(!xml.contains('\u{FFFD}'));
    }

    #[test]
    fn server_cmd_escapes_percent_and_keeps_non_ascii_paths_under_utf8_codepage() {
        let mut config = sample_config();
        config.program = PathBuf::from(r"C:\Users\홍길동\100%\teamproxy.exe");
        config.env = vec![("TEAMCLAUDE_CONFIG".to_string(), r"C:\Users\홍길동\%TEMP%\c.json".to_string())];
        config.args = vec!["50%".to_string()];
        let cmd = render_server_cmd(&config).unwrap();
        let chcp = cmd.find("chcp 65001 >nul 2>nul\r\n").expect("chcp line");
        let first_non_ascii = cmd.find('홍').expect("non-ascii path");
        assert!(chcp < first_non_ascii, "code page must switch before any non-ASCII line");
        assert!(cmd.contains("set \"TEAMCLAUDE_CONFIG=C:\\Users\\홍길동\\%%TEMP%%\\c.json\"\r\n"));
        assert!(cmd.contains("\"C:\\Users\\홍길동\\100%%\\teamproxy.exe\" \"50%%\" >> \"%LOG%\""));
    }

    #[test]
    fn server_cmd_refuses_injection_and_keeps_argument_quotes_closed() {
        // Each of these would end the quoted text or the line and run the rest as a command.
        let injections = ["x\r\ncalc.exe", "x\ncalc", "x\0y"];
        for bad in injections {
            let mut c = sample_config();
            c.env = vec![("TEAMCLAUDE_CONFIG".to_string(), bad.to_string())];
            assert!(render_server_cmd(&c).is_err(), "env {bad:?}");
            let mut c = sample_config();
            c.args = vec![bad.to_string()];
            assert!(render_server_cmd(&c).is_err(), "arg {bad:?}");
            let mut c = sample_config();
            c.program = PathBuf::from(bad);
            assert!(render_server_cmd(&c).is_err(), "program {bad:?}");
            let mut c = sample_config();
            c.log_path = PathBuf::from(bad);
            assert!(render_server_cmd(&c).is_err(), "log {bad:?}");
        }
        // A `"` cannot be escaped inside `set "K=V"` or a quoted path: refused there.
        let mut c = sample_config();
        c.env = vec![("TEAMCLAUDE_CONFIG".to_string(), "a\" & calc & \"".to_string())];
        assert!(render_server_cmd(&c).is_err());
        let mut c = sample_config();
        c.log_path = PathBuf::from("C:\\l\" & calc & \".log");
        assert!(render_server_cmd(&c).is_err());
        let mut c = sample_config();
        c.env = vec![("A=B".to_string(), "x".to_string())];
        assert!(render_server_cmd(&c).is_err(), "env name with '='");
        // In an argument `"` is doubled, so the quoting never closes around `&`.
        let mut c = sample_config();
        c.args = vec!["a\" & calc & \"b".to_string(), "!PATH!".to_string()];
        let cmd = render_server_cmd(&c).unwrap();
        assert!(cmd.contains(" \"a\"\" & calc & \"\"b\" \"!PATH!\" >> "), "{cmd}");
    }

    #[test]
    fn cmd_env_value_round_trips_rendered_server_cmd() {
        for value in [
            r"C:\Users\u\.config\teamclaude.json",
            r"C:\Users\홍 길동\100%\%TEMP%\team=claude.json",
        ] {
            let mut config = sample_config();
            config.env = vec![
                ("TEAMCLAUDE_PROVIDER".to_string(), "claude".to_string()),
                ("TEAMCLAUDE_CONFIG".to_string(), value.to_string()),
            ];
            let cmd = render_server_cmd(&config).unwrap();
            assert_eq!(cmd_env_value(&cmd, "TEAMCLAUDE_CONFIG").as_deref(), Some(value), "{cmd}");
            assert_eq!(cmd_env_value(&cmd, "teamclaude_config").as_deref(), Some(value));
            assert_eq!(cmd_env_value(&cmd, "TEAMCLAUDE_PROVIDER").as_deref(), Some("claude"));
            // `LOG` is a `set` line too, but not an env var of the definition we were asked about.
            assert_eq!(cmd_env_value(&cmd, "MISSING"), None);
        }
        assert_eq!(cmd_env_value("@echo off\r\nset \"\r\n", "X"), None);
    }

    #[test]
    fn multicall_shim_switches_to_utf8_restores_codepage_and_returns_exit_code() {
        let shim =
            render_multicall_shim(Path::new(r"C:\Users\홍길동\.local\bin\100%\teamproxy.exe"), "claude").unwrap();
        let lines: Vec<&str> = shim.split("\r\n").collect();
        assert_eq!(lines[0], "@echo off");
        assert_eq!(lines[1], "setlocal EnableExtensions DisableDelayedExpansion");
        // Code page = the number after `:`, with spaces and a trailing `.` (`Aktive Codepage: 850.`) trimmed.
        assert_eq!(
            lines[2],
            "for /f \"tokens=2 delims=:\" %%P in ('chcp') do for /f \"tokens=1 delims=. \" %%Q in (\"%%P\") do set \"TEAMPROXY_PREV_CP=%%Q\""
        );
        assert_eq!(lines[3], "chcp 65001 >nul 2>nul");
        assert_eq!(lines[4], "\"C:\\Users\\홍길동\\.local\\bin\\100%%\\teamproxy.exe\" claude %*");
        assert_eq!(lines[5], "set \"TEAMPROXY_RC=%ERRORLEVEL%\"");
        assert_eq!(lines[6], "if defined TEAMPROXY_PREV_CP chcp %TEAMPROXY_PREV_CP% >nul 2>nul");
        assert_eq!(lines[7], "exit /b %TEAMPROXY_RC%");
        assert!(shim.ends_with("\r\n"));
        assert!(lines[..4].iter().all(|l| l.is_ascii()), "lines before chcp 65001 must be ASCII");
        assert!(!shim.replace("\r\n", "").contains('\n'), "shim lines must be CRLF");

        let bare = render_multicall_shim(Path::new(r"C:\bin\teamproxy.exe"), "").unwrap();
        assert!(bare.contains("\"C:\\bin\\teamproxy.exe\" %*\r\n"));
        for bad in ["C:\\bin\\a\r\ncalc.exe", "C:\\bin\\a\"&calc&\".exe", "C:\\bin\\a\0.exe"] {
            assert!(render_multicall_shim(Path::new(bad), "claude").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn is_teamproxy_multicall_shim_matches_only_our_shims() {
        let modern =
            render_multicall_shim(Path::new(r"C:\Users\홍길동\.local\bin\teamproxy.exe"), "claude").unwrap();
        assert!(is_teamproxy_multicall_shim(&modern));
        let bare = render_multicall_shim(Path::new(r"C:\bin\teamproxy.exe"), "").unwrap();
        assert!(is_teamproxy_multicall_shim(&bare));
        let legacy_two_line = "@echo off\r\n\"C:\\Users\\u\\teamproxy.exe\" codex %*\r\n";
        assert!(is_teamproxy_multicall_shim(legacy_two_line));

        for foreign in [
            "",
            "@echo off\r\n",
            "@echo off\r\necho hello\r\n",
            "@echo off\r\n\"C:\\Program Files\\OtherTool\\tool.exe\" %*\r\n",
            "rem not a shim\r\nset TEAMPROXY_PREV_CP=65001\r\nset TEAMPROXY_RC=0\r\n",
            "@echo off\r\nset TEAMPROXY_PREV_CP=65001\r\nset TEAMPROXY_RC=0\r\necho no target\r\n",
        ] {
            assert!(!is_teamproxy_multicall_shim(foreign), "must reject foreign shim: {foreign:?}");
        }
    }

    #[test]
    fn task_xml_bytes_are_utf16le_with_bom_matching_its_declaration() {
        let xml = render_task_xml(&sample_config(), r"PC\홍길동", Path::new(r"C:\Users\홍길동\t.vbs"));
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-16\"?>"));
        let bytes = encode_utf16le_bom(&xml);
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
        assert_eq!(bytes.len(), 2 + xml.encode_utf16().count() * 2);
        // `<` as UTF-16LE right after the BOM.
        assert_eq!(&bytes[2..4], &[b'<', 0]);
        let units: Vec<u16> = (2..bytes.len())
            .step_by(2)
            .map(|i| u16::from_le_bytes([bytes[i], bytes[i + 1]]))
            .collect();
        assert_eq!(String::from_utf16(&units).unwrap(), xml);
    }

    #[test]
    fn task_state_query_and_parser_use_locale_independent_state_names() {
        let q = task_state_query("team'x");
        assert!(q.contains("-TaskName 'team''x'"), "{q}");
        // Root folder only: a same-named task in another folder is not ours.
        assert!(q.contains("Get-ScheduledTask -TaskPath '\\' -TaskName"), "{q}");
        assert!(q.contains("[string]$t.State"));
        assert!(q.contains("UTF8Encoding"));
        assert_eq!(parse_task_state("Running\r\n"), TaskState::Running);
        assert_eq!(parse_task_state("Ready\r\n"), TaskState::Ready);
        assert_eq!(parse_task_state("Disabled\r\n"), TaskState::Disabled);
        assert_eq!(parse_task_state("Queued"), TaskState::Queued);
        assert_eq!(parse_task_state(&format!("{TASK_MISSING_MARKER}\r\n")), TaskState::Missing);
        assert_eq!(parse_task_state(""), TaskState::Unknown);
    }

    #[derive(Default)]
    struct FakeRegistrar {
        events: Vec<String>,
        create_fails: bool,
    }

    impl TaskRegistrar for FakeRegistrar {
        fn stop(&mut self, label: &str) -> Result<()> {
            self.events.push(format!("stop {label}"));
            Ok(())
        }
        fn uninstall(&mut self, label: &str) -> Result<()> {
            self.events.push(format!("uninstall {label}"));
            Ok(())
        }
        fn create(&mut self, label: &str, xml: &Path) -> Result<()> {
            let definition = std::fs::read_to_string(xml)?;
            self.events.push(format!("create {label} from {definition:?}"));
            if self.create_fails {
                bail!("schtasks /Create failed: denied");
            }
            Ok(())
        }
        fn disable(&mut self, label: &str) -> Result<()> {
            self.events.push(format!("disable {label}"));
            Ok(())
        }
        fn start(&mut self, label: &str) -> Result<()> {
            self.events.push(format!("start {label}"));
            Ok(())
        }
    }

    /// An undone install registers the earlier task from its own files again, in the state it was in.
    #[test]
    fn undoing_an_install_registers_the_earlier_task_again() {
        let name = format!("tp-task-undo-{}-{}", std::process::id(), crate::random_hex_suffix());
        let dir = crate::TempDirGuard(std::env::temp_dir().join(name));
        std::fs::create_dir_all(&dir.0).unwrap();
        let files = task_files(&dir.0, "teamclaude");
        let write_all = |text: &str| files.iter().for_each(|f| std::fs::write(f, text).unwrap());
        for (state, last) in [
            (TaskState::Running, Some("start teamclaude")),
            (TaskState::Queued, Some("start teamclaude")),
            (TaskState::Disabled, Some("disable teamclaude")),
            (TaskState::Ready, None),
        ] {
            write_all("old");
            let previous = PreviousTask::read(&dir.0, "teamclaude", state).unwrap();
            write_all("new");
            let mut tasks = FakeRegistrar::default();
            assert_eq!(previous.put_back(&mut tasks).unwrap(), ["teamclaude"]);
            let mut expected = vec!["stop teamclaude", "create teamclaude from \"old\""];
            expected.extend(last);
            assert_eq!(tasks.events, expected, "{state:?}");
            for file in &files {
                assert_eq!(std::fs::read_to_string(file).unwrap(), "old", "{state:?}");
            }
        }

        write_all("old");
        let mut tasks = FakeRegistrar { create_fails: true, ..Default::default() };
        let previous = PreviousTask::read(&dir.0, "teamclaude", TaskState::Running).unwrap();
        let err = previous.put_back(&mut tasks).unwrap_err();
        assert_eq!(err.to_string(), "teamclaude: schtasks /Create failed: denied");

        // Registered without its definition file: said, not passed over.
        std::fs::remove_file(&files[2]).unwrap();
        let previous = PreviousTask::read(&dir.0, "teamclaude", TaskState::Ready).unwrap();
        let mut tasks = FakeRegistrar::default();
        let err = previous.put_back(&mut tasks).unwrap_err().to_string();
        assert!(err.contains("teamclaude-task.xml") && err.contains("다시 등록할 수 없습니다"), "{err}");

        // No task before: the new one goes.
        let previous = PreviousTask::read(&dir.0, "teamclaude", TaskState::Missing).unwrap();
        let mut tasks = FakeRegistrar::default();
        assert!(previous.put_back(&mut tasks).unwrap().is_empty());
        assert_eq!(tasks.events, ["uninstall teamclaude"]);
    }

    #[test]
    fn whoami_sid_is_parsed_whatever_the_user_name_encoding() {
        assert_eq!(
            parse_whoami_sid("\"desktop-1\\\u{fffd}\u{fffd}\",\"S-1-5-21-111-222-333-1001\"\r\n").as_deref(),
            Some("S-1-5-21-111-222-333-1001")
        );
        assert_eq!(parse_whoami_sid("no sid here"), None);
        // A user/domain name that itself contains `S-1-` (or commas, quotes) is never taken for the SID.
        assert_eq!(
            parse_whoami_sid("\"pc\\S-1-5-18-fake, \"\"x\"\"\",\"S-1-5-21-9-8-7-1002\"\r\n").as_deref(),
            Some("S-1-5-21-9-8-7-1002")
        );
        // The last field must itself be a SID.
        assert_eq!(parse_whoami_sid("\"pc\\S-1-5-21-1-2-3-4\",\"nope\"\r\n"), None);
        assert_eq!(parse_whoami_sid("\"pc\\u\",\"S-1-\"\r\n"), None);
        assert_eq!(parse_whoami_sid("\"pc\\u\",\"S-1-5-21-1-2-3-4; calc\"\r\n"), None);
        assert_eq!(parse_whoami_sid(""), None);
    }

    #[test]
    fn win_process_query_reads_utc_creation_time_in_utf8_and_keeps_old_tokens_valid() {
        let q = win_process_query(4242);
        assert!(q.starts_with("[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false);"), "{q}");
        assert!(q.contains("\"ProcessId = 4242\""), "{q}");
        assert!(q.contains("$p.CreationDate.ToUniversalTime().ToString('o')"), "{q}");

        let info = parse_win_process(
            "2026-12-10T06:04:05.1234560Z|12/10/2026 15:04:05|\"C:\\bin\\teamproxy.exe\" claude server | x\r\n",
        )
        .unwrap();
        assert_eq!(
            info,
            WinProcessInfo {
                created_utc: "2026-12-10T06:04:05.1234560Z".into(),
                created_legacy: "12/10/2026 15:04:05".into(),
                command: "\"C:\\bin\\teamproxy.exe\" claude server | x".into(),
            }
        );
        assert_eq!(win_start_token(&info), "win:2026-12-10T06:04:05.1234560Z");
        // A token recorded by this build compares in the UTC form…
        assert_eq!(
            win_start_token_for(&info, "win:2026-12-10T06:04:05.1234560Z"),
            "win:2026-12-10T06:04:05.1234560Z"
        );
        // …one an older build recorded still matches its own (legacy) form…
        assert_eq!(win_start_token_for(&info, "win:12/10/2026 15:04:05"), "win:12/10/2026 15:04:05");
        // …and anything else gets the UTC form (so it mismatches).
        assert_eq!(win_start_token_for(&info, "win:other"), "win:2026-12-10T06:04:05.1234560Z");
        assert_eq!(parse_win_process(""), None);
        assert_eq!(parse_win_process("|x|y"), None);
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

    #[test]
    fn task_xml_restart_interval_matches_shared_constant() {
        let xml = render_task_xml(&sample_config(), r"PC\user", Path::new(r"C:\Users\u\t.vbs"));
        let start = xml.find("<Interval>PT").expect("RestartOnFailure Interval tag");
        let after = &xml[start + "<Interval>PT".len()..];
        let end = after.find("M</Interval>").expect("Interval in minutes");
        let mins: u64 = after[..end].parse().expect("numeric minutes");
        assert_eq!(mins, TASK_RESTART_INTERVAL_MINUTES);
        assert_eq!(mins * 60, TASK_RESTART_INTERVAL_SECS);
        let win_src = include_str!("windows.rs");
        assert!(
            win_src.contains("TASK_RESTART_INTERVAL_SECS"),
            "windows.rs SUPERVISOR_RESTART_INTERVAL must derive from windows_render::TASK_RESTART_INTERVAL_SECS"
        );
    }

    struct FakeWindowsStopRunner {
        events: Vec<String>,
        initial_pids: Vec<u32>,
        alive: std::collections::HashSet<u32>,
        children: std::collections::HashMap<u32, Vec<u32>>,
        end_dies: Vec<u32>,
        end_result: (bool, String),
        state_after_end: TaskState,
    }

    impl FakeWindowsStopRunner {
        fn kill_tree_in_set(&mut self, pid: u32) {
            self.alive.remove(&pid);
            if let Some(kids) = self.children.get(&pid).cloned() {
                for k in kids {
                    self.kill_tree_in_set(k);
                }
            }
        }
    }

    impl WindowsStopRunner for FakeWindowsStopRunner {
        fn collect_target_pids(&mut self, _dir: &Path, label: &str) -> Result<Vec<u32>> {
            self.events.push(format!("collect_pids:{label}"));
            Ok(self.initial_pids.clone())
        }

        fn schtasks_end(&mut self, label: &str) -> Result<(bool, String)> {
            self.events.push(format!("schtasks_end:{label}"));
            for pid in self.end_dies.clone() {
                self.alive.remove(&pid);
            }
            Ok(self.end_result.clone())
        }

        fn query_task_state(&mut self, label: &str) -> Result<TaskState> {
            self.events.push(format!("query_state:{label}"));
            Ok(self.state_after_end)
        }

        fn is_process_alive(&mut self, pid: u32) -> bool {
            let alive = self.alive.contains(&pid);
            self.events.push(format!("is_alive:{pid}={alive}"));
            alive
        }

        fn kill_process_tree(&mut self, pid: u32) {
            self.events.push(format!("taskkill:{pid}"));
            self.kill_tree_in_set(pid);
        }
    }

    #[test]
    fn collect_task_tree_pids_orders_parents_before_children_and_excludes_caller() {
        let dir = Path::new(r"C:\Users\홍길동\AppData\Local\teamproxy");
        let stdout = "\
            100|4|50|wscript.exe //B //Nologo \"C:\\Users\\홍길동\\AppData\\Local\\teamproxy\\teamgateway-server.vbs\"\r\n\
            101|100|50|cmd.exe /d /v:off /s /c \"\"C:\\Users\\홍길동\\AppData\\Local\\teamproxy\\teamgateway-server.cmd\"\"\r\n\
            102|101|51|\"C:\\App\\teamproxy.exe\" \"gateway\" \"server\" \"--config\" \"C:\\cfg\\teamgateway.json\"\r\n\
            103|101|52|powershell -NoProfile -NonInteractive -Command \"Start-Sleep -Seconds 60\"\r\n\
            200|4|50|wscript.exe //B //Nologo \"C:\\Users\\홍길동\\AppData\\Local\\teamproxy\\teamclaude-server.vbs\"\r\n\
            201|200|51|\"C:\\App\\teamproxy.exe\" \"claude\" \"server\"\r\n\
            300|4|50|powershell.exe -File \"C:\\Users\\홍길동\\AppData\\Local\\teamproxy\\.teamgateway-server.cmd.next-99\"\r\n\
            999|101|53|caller-itself\r\n";
        let rows = parse_win_process_table(stdout);
        let pids = collect_task_tree_pids(999, &rows, dir, "teamgateway");
        assert_eq!(pids, vec![100, 101, 102, 103]);
    }

    /// Windows never rewrites a parent pid: a program whose parent ended long ago can name the
    /// very pid our wrapper, cmd or server got later.
    #[test]
    fn a_process_older_than_the_task_tree_is_never_part_of_it() {
        let dir = Path::new(r"C:\p");
        let table = "\
            100|4|638000000000000050|wscript.exe //B //Nologo \"C:\\p\\teamagy-server.vbs\"\r\n\
            101|100|638000000000000060|cmd.exe /c \"\"C:\\p\\teamagy-server.cmd\"\"\r\n\
            102|101|638000000000000070|\"C:\\App\\teamproxy.exe\" \"agy\" \"server\"\r\n\
            40|100|638000000000000010|C:\\Windows\\explorer.exe\r\n\
            41|40|638000000000000090|C:\\Apps\\editor.exe\r\n\
            42|102|638000000000000069|C:\\Apps\\game.exe\r\n\
            43|101|0|unknown age\r\n";
        let rows = parse_win_process_table(table);
        assert_eq!(rows.len(), 7);
        assert_eq!(collect_task_tree_pids(1, &rows, dir, "teamagy"), [100, 101, 102]);
        for (pid, inside) in [(102, true), (40, false), (41, false), (42, false), (43, false), (0, false)] {
            assert_eq!(process_runs_under_task_scripts(pid, &rows, dir, "teamagy"), inside, "{pid}");
        }

        // What the lifecycle asks about a server: under the task's scripts (its state, "Ready"
        // after an `/End`, does not matter), elsewhere, or not known.
        for (success, pid, runs) in
            [(true, 102, Some(true)), (true, 40, Some(false)), (true, 7, None), (true, 0, None), (false, 102, None)]
        {
            assert_eq!(task_runs_process_from_query(success, table, pid, dir, "teamagy"), runs, "{pid}");
        }

        // Both queries print the creation time the rows are read with…
        for query in [win_process_table_query(), scheduled_service_membership_query("teamagy")] {
            assert!(query.contains("$_.CreationDate.ToUniversalTime().Ticks"), "{query}");
            assert!(query.contains("$($_.ProcessId)|$($_.ParentProcessId)|$born|$($_.CommandLine)"), "{query}");
        }
        // …and the detached helper walks the tree by the same rule, remembering the creation time
        // of a wrapper that `/End` ends between its two passes.
        let ps = render_detached_service_handover_ps(
            7,
            dir,
            "teamagy",
            &dir.join("staged"),
            &dir.join("dest"),
            &dir.join("log"),
        );
        assert!(ps.contains("$born[$parent] -gt 0 -and (Get-Born $p) -ge $born[$parent]"), "{ps}");
        assert_eq!(ps.matches("$born[[uint32]$p.ProcessId] = Get-Born $p").count(), 2, "{ps}");
    }

    #[test]
    fn a_failed_process_query_is_an_error_not_an_empty_tree() {
        let dir = Path::new(r"C:\p");
        let from = |ok: bool, out: &str| task_tree_pids_from_query(ok, out, "Access denied\r\n", 1, dir, "teamagy");
        let err = from(false, "").unwrap_err();
        assert!(err.to_string().contains("Access denied"), "{err:#}");
        // An empty answer is a failure too: at least the query's own process is running.
        assert!(from(true, "\r\n").is_err());
        assert!(from(true, "4|0|0|System\r\n").unwrap().is_empty(), "no task process");
        assert_eq!(from(true, "9|4|5|cmd /c C:\\p\\teamagy-server.cmd\r\n").unwrap(), [9]);
    }

    /// `/End` leaves the cmd loop and the server running, so stopping without knowing them would
    /// report success (and an uninstall would delete the task) over a live server.
    #[test]
    fn service_stop_fails_before_end_when_the_process_query_fails() {
        struct Blind(Vec<&'static str>);
        impl WindowsStopRunner for Blind {
            fn collect_target_pids(&mut self, _dir: &Path, _label: &str) -> Result<Vec<u32>> {
                bail!("CIM is broken")
            }
            fn schtasks_end(&mut self, _label: &str) -> Result<(bool, String)> {
                self.0.push("end");
                Ok((true, String::new()))
            }
            fn query_task_state(&mut self, _label: &str) -> Result<TaskState> {
                Ok(TaskState::Ready)
            }
            fn is_process_alive(&mut self, _pid: u32) -> bool {
                false
            }
            fn kill_process_tree(&mut self, _pid: u32) {
                self.0.push("kill");
            }
        }
        let mut runner = Blind(Vec::new());
        let err = stop_windows_service_with(Path::new(r"C:\no-such-dir"), "teamagy", &mut runner).unwrap_err();
        assert!(err.to_string().contains("CIM is broken"));
        assert!(runner.0.is_empty());
    }

    #[test]
    fn service_stop_ends_scheduled_task_before_killing_only_surviving_pids() {
        let dir = Path::new(r"C:\Users\u\AppData\Local\teamproxy");
        let mut children = std::collections::HashMap::new();
        children.insert(100, vec![101]);
        children.insert(101, vec![102]);
        let mut fake = FakeWindowsStopRunner {
            events: Vec::new(),
            initial_pids: vec![100, 101, 102],
            alive: [100, 101, 102].into_iter().collect(),
            children,
            // `schtasks /End` terminates `wscript.exe` (100), leaving `cmd.exe` (101) and `teamproxy.exe` (102).
            end_dies: vec![100],
            end_result: (true, String::new()),
            state_after_end: TaskState::Ready,
        };
        stop_windows_service_with(dir, "teamgateway", &mut fake).unwrap();
        assert_eq!(
            fake.events,
            vec![
                "collect_pids:teamgateway",
                "schtasks_end:teamgateway",
                "is_alive:100=false",
                "is_alive:101=true",
                "taskkill:101",
                "is_alive:102=false",
            ]
        );
    }

    #[test]
    fn service_stop_kills_orphaned_descendant_when_wrapper_exited_on_end() {
        let dir = Path::new(r"C:\Users\u\AppData\Local\teamproxy");
        let mut fake = FakeWindowsStopRunner {
            events: Vec::new(),
            initial_pids: vec![100, 101, 102],
            alive: [100, 101, 102].into_iter().collect(),
            children: std::collections::HashMap::new(),
            // Both wscript (100) and cmd (101) died on `/End`, leaving orphaned server (102).
            end_dies: vec![100, 101],
            end_result: (true, String::new()),
            state_after_end: TaskState::Ready,
        };
        stop_windows_service_with(dir, "teamgateway", &mut fake).unwrap();
        assert_eq!(
            fake.events,
            vec![
                "collect_pids:teamgateway",
                "schtasks_end:teamgateway",
                "is_alive:100=false",
                "is_alive:101=false",
                "is_alive:102=true",
                "taskkill:102",
            ]
        );
    }

    #[test]
    fn service_stop_is_idempotent_when_task_already_ready_or_missing() {
        let dir = Path::new(r"C:\Users\u\AppData\Local\teamproxy");
        let mut fake = FakeWindowsStopRunner {
            events: Vec::new(),
            initial_pids: vec![102],
            alive: [102].into_iter().collect(),
            children: std::collections::HashMap::new(),
            end_dies: Vec::new(),
            end_result: (false, "오류: 시스템이 지정된 파일을 찾을 수 없습니다.".into()),
            state_after_end: TaskState::Missing,
        };
        stop_windows_service_with(dir, "teamgateway", &mut fake).unwrap();
        assert_eq!(
            fake.events,
            vec![
                "collect_pids:teamgateway",
                "schtasks_end:teamgateway",
                "query_state:teamgateway",
                "is_alive:102=true",
                "taskkill:102",
            ]
        );
    }

    #[test]
    fn service_stop_fails_without_killing_when_end_leaves_task_running() {
        let dir = Path::new(r"C:\Users\u\AppData\Local\teamproxy");
        let mut fake = FakeWindowsStopRunner {
            events: Vec::new(),
            initial_pids: vec![100, 101, 102],
            alive: [100, 101, 102].into_iter().collect(),
            children: std::collections::HashMap::new(),
            end_dies: Vec::new(),
            end_result: (false, "액세스가 거부되었습니다.".into()),
            state_after_end: TaskState::Running,
        };
        let err = stop_windows_service_with(dir, "teamgateway", &mut fake).unwrap_err();
        assert!(err.to_string().contains("schtasks /End failed"), "{err}");
        assert_eq!(
            fake.events,
            vec![
                "collect_pids:teamgateway",
                "schtasks_end:teamgateway",
                "query_state:teamgateway",
            ],
            "must never taskkill while Task Scheduler still considers the task Running (would arm RestartOnFailure)"
        );
    }

    #[test]
    fn legacy_one_shot_cmd_is_replaced_by_the_rendered_config_not_reassembled() {
        let legacy_v2040 = "\
@echo off\r\n\
chcp 65001 >nul 2>nul\r\n\
setlocal EnableExtensions DisableDelayedExpansion\r\n\
set \"TEAMCLAUDE_CONFIG=C:\\Users\\홍길동\\100%%\\teamgateway.json\"\r\n\
set \"TEAMCLAUDE_PROVIDER=gateway\"\r\n\
set \"CUSTOM_EXTRA=keep=me\"\r\n\
set \"LOG=C:\\Users\\홍길동\\AppData\\Local\\teamproxy\\logs\\gateway.log\"\r\n\
if exist \"%LOG%\" for %%F in (\"%LOG%\") do if %%~zF GTR 10485760 move /y \"%LOG%\" \"%LOG%.1\" >nul\r\n\
\"C:\\Users\\홍길동\\100%%\\teamproxy.exe\" \"gateway\" \"server\" \"--config\" \"C:\\Users\\홍길동\\100%%\\teamgateway.json\" >> \"%LOG%\" 2>&1 & call exit /b %%ERRORLEVEL%%\r\n";
        assert!(!is_supervised_server_cmd(legacy_v2040));
        let host = FakeHost::with_files(&[r"C:\Users\홍길동\100%\teamproxy.exe"]);
        // What the old file runs, read as cmd reads it (`%%` is one `%`).
        assert_eq!(
            server_cmd_program(legacy_v2040, &host),
            Some(PathBuf::from(r"C:\Users\홍길동\100%\teamproxy.exe"))
        );
        // The new text is the service config rendered, never the old file's characters.
        let mut config = sample_config();
        config.program = PathBuf::from(r"C:\Users\홍길동\100%\teamproxy.exe");
        let rendered = render_server_cmd(&config).unwrap();
        assert_eq!(
            plan_server_cmd(Some(legacy_v2040), &config, &host),
            ServerCmdPlan::Write(rendered.clone())
        );
        assert!(!rendered.contains("CUSTOM_EXTRA"), "{rendered}");
        // The rewritten file is kept on the next restart.
        assert_eq!(plan_server_cmd(Some(&rendered), &config, &host), ServerCmdPlan::Leave(None));
        // A file with no server line is left as it is, with the reason.
        assert!(matches!(
            plan_server_cmd(Some("corrupted content"), &config, &host),
            ServerCmdPlan::Leave(Some(_))
        ));
    }

    /// Fixed environment and files for the `.cmd` path checks.
    struct FakeHost {
        env: Vec<(&'static str, &'static str)>,
        files: Vec<PathBuf>,
    }

    impl FakeHost {
        fn with_files(files: &[&str]) -> Self {
            FakeHost {
                env: vec![
                    ("LOCALAPPDATA", r"C:\Users\ciner\AppData\Local"),
                    ("USERPROFILE", r"C:\Users\ciner"),
                ],
                files: files.iter().map(PathBuf::from).collect(),
            }
        }
    }

    impl CmdHost for FakeHost {
        fn env_var(&self, name: &str) -> Option<String> {
            // Windows variable names are case-insensitive.
            self.env
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.to_string())
        }
        fn is_file(&self, path: &Path) -> bool {
            self.files.iter().any(|f| f == path)
        }
    }

    #[test]
    fn batch_text_expands_like_cmd_and_refuses_what_it_cannot_know() {
        let host = FakeHost::with_files(&[]);
        let e = |t: &str| expand_batch_text(t, &host);
        assert_eq!(e(r"%LOCALAPPDATA%\x").as_deref(), Some(r"C:\Users\ciner\AppData\Local\x"));
        assert_eq!(e(r"%localappdata%\x").as_deref(), Some(r"C:\Users\ciner\AppData\Local\x"));
        assert_eq!(e(r"%%LOCALAPPDATA%%\x").as_deref(), Some(r"%LOCALAPPDATA%\x"));
        assert_eq!(e(r"C:\100%%\x").as_deref(), Some(r"C:\100%\x"));
        assert_eq!(e(r"%UNSET%\x").as_deref(), Some(r"\x"));
        assert_eq!(e(r"a%1b%*c").as_deref(), Some("abc"));
        assert_eq!(e("50%").as_deref(), Some("50"));
        assert_eq!(e(r"%~dp0x"), None);
        assert_eq!(e(r"%PATH:a=b%"), None);
    }

    #[test]
    fn a_task_running_another_folders_script_is_not_ours() {
        let dir = Path::new(r"C:\Users\u\AppData\Local\teamproxy");
        let owner = |action: &str| task_script_owner(action, dir, "teamclaude");
        assert_eq!(owner("__TEAMPROXY_TASK_MISSING__\r\n"), TaskScriptOwner::Missing);
        for ours in [
            "wscript.exe //B //Nologo \"C:\\Users\\u\\AppData\\Local\\teamproxy\\teamclaude-server.vbs\"\r\n",
            "cmd.exe /c \"c:/users/u/appdata/local/teamproxy/TeamClaude-server.cmd\"",
            r"cmd.exe /c %LOCALAPPDATA%\teamproxy\teamclaude-server.cmd",
            r"C:\Users\u\.local\bin\teamproxy.exe claude server",
        ] {
            assert_eq!(owner(ours), TaskScriptOwner::Ours, "{ours}");
        }
        let other = r#"wscript.exe //B //Nologo "D:\Real\AppData\Local\teamproxy\teamclaude-server.vbs""#;
        assert_eq!(owner(other), TaskScriptOwner::Elsewhere);
        assert!(task_action_query("teamclaude").contains("-TaskName 'teamclaude'"));
    }

    #[test]
    fn service_config_path_value_is_expanded_like_cmd_and_only_absolute_paths_count() {
        let host = FakeHost::with_files(&[]);
        // What `service_config_path` read before: the relative text, so the service never owned
        // the default config and `restart` took the daemon plan instead of rewriting the `.cmd`.
        assert_eq!(
            cmd_env_value(JS_804434E, "TEAMCLAUDE_CONFIG").as_deref(),
            Some(r"%USERPROFILE%\.config\teamcodex.json")
        );
        // The JS installers' `%USERPROFILE%` config: the real path, so `restart` sees the service owns it.
        assert_eq!(
            cmd_path_value(JS_804434E, "TEAMCLAUDE_CONFIG", &host).as_deref(),
            Some(r"C:\Users\ciner\.config\teamcodex.json")
        );
        // 2.0.41 doubled it: cmd reads the relative text `%USERPROFILE%\…`, which names no file, so
        // the service counts as running the default config.
        let broken_js = "set \"TEAMCLAUDE_CONFIG=%%USERPROFILE%%\\.config\\teamcodex.json\"\r\n";
        assert_eq!(cmd_path_value(broken_js, "TEAMCLAUDE_CONFIG", &host), None);
        // Today's rendered `.cmd` round-trips, a literal `%` included.
        let mut config = codex_config();
        config.env = vec![("TEAMCLAUDE_CONFIG".to_string(), r"C:\Users\홍길동\100%\%TEMP%\teamcodex.json".to_string())];
        let rendered = render_server_cmd(&config).unwrap();
        assert_eq!(
            cmd_path_value(&rendered, "TEAMCLAUDE_CONFIG", &host).as_deref(),
            Some(r"C:\Users\홍길동\100%\%TEMP%\teamcodex.json")
        );
        assert_eq!(cmd_path_value(RUST_2040, "TEAMCLAUDE_CONFIG", &host).as_deref(), Some(r"C:\Users\ciner\.config\teamcodex.json"));
        assert_eq!(cmd_path_value(CHW2372_CODEX, "TEAMCLAUDE_CONFIG", &host), None);
        assert_eq!(cmd_path_value("set \"LOG=\\\\srv\\share\\x.log\"\r\n", "LOG", &host).as_deref(), Some(r"\\srv\share\x.log"));
        assert_eq!(cmd_path_value("set \"LOG=%UNSET%\\x.log\"\r\n", "LOG", &host), None);
    }

    // Every `{label}-server.cmd` shape found in the repository history and on machines.
    // Each one-shot or broken shape is replaced by the config rendered; nothing of the old text is reused.
    const EXE: &str = r"C:\Users\ciner\AppData\Local\Programs\TeamProxy\teamproxy.exe";

    /// JS installer `scripts/install-win.mjs` 804434e: node + index.js, `%LOCALAPPDATA%`/`%USERPROFILE%`,
    /// unquoted `codex server`, last line `exit /b %ERRORLEVEL%`.
    /// Runs node.exe `…\index.js codex server`, log `%LOCALAPPDATA%\teamproxy\logs\teamcodex.log`.
    const JS_804434E: &str = "@echo off\r\nrem teamcodex server for the scheduled task teamcodex (scripts/install-win.mjs; rerun the installer instead of editing).\r\nsetlocal\r\nset \"TEAMCLAUDE_CONFIG=%USERPROFILE%\\.config\\teamcodex.json\"\r\nset \"TEAMCLAUDE_PROVIDER=\"\r\nset \"LOG=%LOCALAPPDATA%\\teamproxy\\logs\\teamcodex.log\"\r\nif not exist \"%LOCALAPPDATA%\\teamproxy\\logs\" mkdir \"%LOCALAPPDATA%\\teamproxy\\logs\"\r\nrem Keep one old log of up to 10 MB.\r\nif exist \"%LOG%\" for %%F in (\"%LOG%\") do if %%~zF GTR 10485760 move /y \"%LOG%\" \"%LOG%.1\" >nul\r\n\"%LOCALAPPDATA%\\node\\node.exe\" \"%USERPROFILE%\\teamproxy\\src\\index.js\" codex server >> \"%LOG%\" 2>&1\r\nexit /b %ERRORLEVEL%\r\n";
    /// JS installer c651b1d: same, ending `& exit /b` on the server line.
    const JS_C651B1D: &str = "@echo off\r\nsetlocal\r\nset \"TEAMCLAUDE_CONFIG=%USERPROFILE%\\.config\\teamcodex.json\"\r\nset \"TEAMCLAUDE_PROVIDER=\"\r\nset \"LOG=%LOCALAPPDATA%\\teamproxy\\logs\\teamcodex.log\"\r\nif not exist \"%LOCALAPPDATA%\\teamproxy\\logs\" mkdir \"%LOCALAPPDATA%\\teamproxy\\logs\"\r\n\"%LOCALAPPDATA%\\node\\node.exe\" \"%USERPROFILE%\\teamproxy\\src\\index.js\" codex server >> \"%LOG%\" 2>&1 & exit /b\r\n";
    /// JS installer 4ac72e5 … 6b41d42 (last JS): `& call exit /b %%ERRORLEVEL%%`.
    const JS_4AC72E5: &str = "@echo off\r\nsetlocal\r\nset \"TEAMCLAUDE_CONFIG=%USERPROFILE%\\.config\\teamcodex.json\"\r\nset \"TEAMCLAUDE_PROVIDER=\"\r\nset \"LOG=%LOCALAPPDATA%\\teamproxy\\logs\\teamcodex.log\"\r\nif not exist \"%LOCALAPPDATA%\\teamproxy\\logs\" mkdir \"%LOCALAPPDATA%\\teamproxy\\logs\"\r\n\"%LOCALAPPDATA%\\node\\node.exe\" \"%USERPROFILE%\\teamproxy\\src\\index.js\" codex server >> \"%LOG%\" 2>&1 & call exit /b %%ERRORLEVEL%%\r\n";
    /// Rust 2.0.0 b9f7cb6: absolute paths, no `LOG` variable, log path on the server line.
    const RUST_200: &str = "@echo off\r\nsetlocal\r\nset \"TEAMCLAUDE_CONFIG=C:\\Users\\ciner\\.config\\teamcodex.json\"\r\nset \"TEAMCLAUDE_PROVIDER=codex\"\r\n\"C:\\Users\\ciner\\AppData\\Local\\Programs\\TeamProxy\\teamproxy.exe\" \"codex\" \"server\" \"--config\" \"C:\\Users\\ciner\\.config\\teamcodex.json\" >> \"C:\\Users\\ciner\\AppData\\Local\\teamproxy\\logs\\codex.log\" 2>&1\r\n";
    /// Rust 2.0.9 76aba28: `LOG` variable + rotation, `& call exit /b %%ERRORLEVEL%%`, values unescaped.
    const RUST_209: &str = "@echo off\r\nsetlocal\r\nset \"TEAMCLAUDE_CONFIG=C:\\Users\\ciner\\.config\\teamcodex.json\"\r\nset \"TEAMCLAUDE_PROVIDER=codex\"\r\nset \"LOG=C:\\Users\\ciner\\AppData\\Local\\teamproxy\\logs\\codex.log\"\r\nif exist \"%LOG%\" for %%F in (\"%LOG%\") do if %%~zF GTR 10485760 move /y \"%LOG%\" \"%LOG%.1\" >nul\r\n\"C:\\Users\\ciner\\AppData\\Local\\Programs\\TeamProxy\\teamproxy.exe\" \"codex\" \"server\" \"--config\" \"C:\\Users\\ciner\\.config\\teamcodex.json\" >> \"%LOG%\" 2>&1 & call exit /b %%ERRORLEVEL%%\r\n";
    /// Rust a1fb588 / d6144d2 … 2.0.40: `chcp 65001`, `setlocal EnableExtensions DisableDelayedExpansion`, `%` doubled.
    const RUST_2040: &str = "@echo off\r\nchcp 65001 >nul 2>nul\r\nsetlocal EnableExtensions DisableDelayedExpansion\r\nset \"TEAMCLAUDE_CONFIG=C:\\Users\\ciner\\.config\\teamcodex.json\"\r\nset \"TEAMCLAUDE_PROVIDER=codex\"\r\nset \"LOG=C:\\Users\\ciner\\AppData\\Local\\teamproxy\\logs\\codex.log\"\r\nif exist \"%LOG%\" for %%F in (\"%LOG%\") do if %%~zF GTR 10485760 move /y \"%LOG%\" \"%LOG%.1\" >nul\r\n\"C:\\Users\\ciner\\AppData\\Local\\Programs\\TeamProxy\\teamproxy.exe\" \"codex\" \"server\" \"--config\" \"C:\\Users\\ciner\\.config\\teamcodex.json\" >> \"%LOG%\" 2>&1 & call exit /b %%ERRORLEVEL%%\r\n";
    /// What the released 2.0.40 `install --service` wrote on hyeongsu (2026-12-19): the program keeps the
    /// `\\?\` verbatim prefix, which cmd cannot start ("The system cannot find the path specified.").
    const RUST_2040_VERBATIM: &str = "@echo off\r\nchcp 65001 >nul 2>nul\r\nsetlocal EnableExtensions DisableDelayedExpansion\r\nset \"TEAMCLAUDE_CONFIG=C:\\Users\\ciner\\.config\\teamcodex.json\"\r\nset \"TEAMCLAUDE_PROVIDER=codex\"\r\nset \"LOG=C:\\Users\\ciner\\AppData\\Local\\teamproxy\\logs\\codex.log\"\r\nif exist \"%LOG%\" for %%F in (\"%LOG%\") do if %%~zF GTR 10485760 move /y \"%LOG%\" \"%LOG%.1\" >nul\r\n\"\\\\?\\C:\\Users\\ciner\\AppData\\Local\\Programs\\TeamProxy\\teamproxy.exe\" \"codex\" \"server\" \"--config\" \"C:\\Users\\ciner\\.config\\teamcodex.json\" >> \"%LOG%\" 2>&1 & call exit /b %%ERRORLEVEL%%\r\n";
    const VERBATIM_EXE: &str = r"\\?\C:\Users\ciner\AppData\Local\Programs\TeamProxy\teamproxy.exe";
    /// Measured on chw2372 (`teamcodex-server.cmd`, also teamagy·teamclaude): LF endings, no final
    /// newline, `%LOCALAPPDATA%`, unquoted `codex server`, `exit /b %ERRORLEVEL%`.
    const CHW2372_CODEX: &str = "@echo off\nsetlocal\nset \"LOG=%LOCALAPPDATA%\\teamproxy\\logs\\teamcodex.log\"\nif not exist \"%LOCALAPPDATA%\\teamproxy\\logs\" mkdir \"%LOCALAPPDATA%\\teamproxy\\logs\"\nif exist \"%LOG%\" for %%F in (\"%LOG%\") do if %%~zF GTR 10485760 move /y \"%LOG%\" \"%LOG%.1\" >nul\n\"%LOCALAPPDATA%\\Programs\\TeamProxy\\teamproxy.exe\" codex server >> \"%LOG%\" 2>&1\nexit /b %ERRORLEVEL%";
    const CHW2372_AGY: &str = "@echo off\nsetlocal\nset \"LOG=%LOCALAPPDATA%\\teamproxy\\logs\\teamagy.log\"\nif not exist \"%LOCALAPPDATA%\\teamproxy\\logs\" mkdir \"%LOCALAPPDATA%\\teamproxy\\logs\"\nif exist \"%LOG%\" for %%F in (\"%LOG%\") do if %%~zF GTR 10485760 move /y \"%LOG%\" \"%LOG%.1\" >nul\n\"%LOCALAPPDATA%\\Programs\\TeamProxy\\teamproxy.exe\" agy server >> \"%LOG%\" 2>&1\nexit /b %ERRORLEVEL%";
    const CHW2372_CLAUDE: &str = "@echo off\nsetlocal\nset \"LOG=%LOCALAPPDATA%\\teamproxy\\logs\\teamclaude.log\"\nif not exist \"%LOCALAPPDATA%\\teamproxy\\logs\" mkdir \"%LOCALAPPDATA%\\teamproxy\\logs\"\nif exist \"%LOG%\" for %%F in (\"%LOG%\") do if %%~zF GTR 10485760 move /y \"%LOG%\" \"%LOG%.1\" >nul\n\"%LOCALAPPDATA%\\Programs\\TeamProxy\\teamproxy.exe\" claude server >> \"%LOG%\" 2>&1\nexit /b %ERRORLEVEL%";
    /// What 2.0.41 wrote over `CHW2372_CODEX` (`teamcodex-server.cmd.broken-2041`): a supervised loop
    /// whose program and `LOG` are the literal text `%LOCALAPPDATA%\…`.
    const BROKEN_2041: &str = "@echo off\r\nchcp 65001 >nul 2>nul\r\nsetlocal EnableExtensions DisableDelayedExpansion\r\nset \"ERRORLEVEL=\"\r\nset \"TEAMPROXY_SUPERVISED=1\"\r\nset \"LOG=%%LOCALAPPDATA%%\\teamproxy\\logs\\teamcodex.log\"\r\n:loop\r\nif exist \"%LOG%\" for %%F in (\"%LOG%\") do if %%~zF GTR 10485760 move /y \"%LOG%\" \"%LOG%.1\" >nul\r\n\"%%LOCALAPPDATA%%\\Programs\\TeamProxy\\teamproxy.exe\" \"codex\" \"server\" >> \"%LOG%\" 2>&1\r\nif \"%ERRORLEVEL%\"==\"0\" goto loop\r\nif exist \"%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" (\"%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" -NoProfile -NonInteractive -Command \"Start-Sleep -Seconds 60\" >nul 2>nul || \"%SystemRoot%\\System32\\PING.EXE\" -n 61 127.0.0.1 >nul 2>nul || ping.exe -n 61 127.0.0.1 >nul 2>nul) else if exist \"%WINDIR%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" (\"%WINDIR%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" -NoProfile -NonInteractive -Command \"Start-Sleep -Seconds 60\" >nul 2>nul || \"%SystemRoot%\\System32\\PING.EXE\" -n 61 127.0.0.1 >nul 2>nul || ping.exe -n 61 127.0.0.1 >nul 2>nul) else (powershell.exe -NoProfile -NonInteractive -Command \"Start-Sleep -Seconds 60\" >nul 2>nul || \"%SystemRoot%\\System32\\PING.EXE\" -n 61 127.0.0.1 >nul 2>nul || ping.exe -n 61 127.0.0.1 >nul 2>nul)\r\ngoto loop\r\n";

    /// The config `service_config_for` gives `teamcodex restart` on chw2372.
    fn codex_config() -> ServiceConfig {
        ServiceConfig {
            pool: "codex".to_string(),
            label: "teamcodex".to_string(),
            program: PathBuf::from(EXE),
            args: vec![
                "codex".to_string(),
                "server".to_string(),
                "--config".to_string(),
                r"C:\Users\ciner\.config\teamcodex.json".to_string(),
            ],
            env: vec![
                ("TEAMCLAUDE_CONFIG".to_string(), r"C:\Users\ciner\.config\teamcodex.json".to_string()),
                ("TEAMCLAUDE_PROVIDER".to_string(), "codex".to_string()),
            ],
            log_path: PathBuf::from(r"C:\Users\ciner\AppData\Local\teamproxy\logs\codex.log"),
            stop_grace: std::time::Duration::from_secs(45),
        }
    }

    #[test]
    fn every_historic_one_shot_or_broken_cmd_is_replaced_by_the_rendered_config() {
        let node = r"C:\Users\ciner\AppData\Local\node\node.exe";
        let codex_log = r"C:\Users\ciner\AppData\Local\teamproxy\logs\codex.log";
        let teamcodex_log = r"C:\Users\ciner\AppData\Local\teamproxy\logs\teamcodex.log";
        // (name, file, program it runs as cmd reads it, its log)
        let shapes = [
            ("js-804434e", JS_804434E, node, teamcodex_log),
            ("js-c651b1d", JS_C651B1D, node, teamcodex_log),
            ("js-4ac72e5", JS_4AC72E5, node, teamcodex_log),
            ("rust-2.0.0", RUST_200, EXE, codex_log),
            ("rust-2.0.9", RUST_209, EXE, codex_log),
            ("rust-2.0.40", RUST_2040, EXE, codex_log),
            ("rust-2.0.40-verbatim", RUST_2040_VERBATIM, VERBATIM_EXE, codex_log),
            ("chw2372-codex", CHW2372_CODEX, EXE, teamcodex_log),
            ("chw2372-agy", CHW2372_AGY, EXE, r"C:\Users\ciner\AppData\Local\teamproxy\logs\teamagy.log"),
            ("chw2372-claude", CHW2372_CLAUDE, EXE, r"C:\Users\ciner\AppData\Local\teamproxy\logs\teamclaude.log"),
            // Its LOG is the relative text `%LOCALAPPDATA%\…` in cmd: never used, the fallback is.
            ("broken-2.0.41", BROKEN_2041, r"%LOCALAPPDATA%\Programs\TeamProxy\teamproxy.exe", codex_log),
        ];
        let host = FakeHost::with_files(&[EXE, node, VERBATIM_EXE]);
        // Even where the file exists, cmd cannot start a `\\?\` program.
        assert!(!cmd_can_start(Path::new(VERBATIM_EXE), &host));
        assert!(cmd_can_start(Path::new(EXE), &host));
        let config = codex_config();
        let rendered = render_server_cmd(&config).unwrap();
        // 2.0.0 had no LOG variable: the fallback is the config's log.
        let fallback = Path::new(codex_log);
        for (name, old, program, log) in shapes {
            assert_eq!(server_cmd_program(old, &host), Some(PathBuf::from(program)), "{name}");
            if name != "rust-2.0.0" {
                assert_eq!(resolve_handover_log_path(old, fallback, &host), PathBuf::from(log), "{name}");
            }
            assert_eq!(
                plan_server_cmd(Some(old), &config, &host),
                ServerCmdPlan::Write(rendered.clone()),
                "{name}"
            );
            // The detached hand-over stages the very same text.
            assert_eq!(handover_server_cmd(Some(old), &config, &host).unwrap(), (rendered.clone(), None), "{name}");
        }
        // The text written runs the config's exe with its arguments and logs to a real path.
        assert!(is_supervised_server_cmd(&rendered));
        assert_eq!(server_cmd_program(&rendered, &host), Some(PathBuf::from(EXE)));
        assert_eq!(resolve_handover_log_path(&rendered, Path::new("x"), &host), PathBuf::from(codex_log));
        assert!(rendered.contains(
            "\"codex\" \"server\" \"--config\" \"C:\\Users\\ciner\\.config\\teamcodex.json\" >> \"%LOG%\" 2>&1"
        ));
        assert!(!rendered.contains("%%LOCALAPPDATA%%") && !rendered.contains("%LOCALAPPDATA%"), "{rendered}");
        // Already rewritten: kept.
        assert_eq!(plan_server_cmd(Some(&rendered), &config, &host), ServerCmdPlan::Leave(None));
        assert_eq!(handover_server_cmd(Some(&rendered), &config, &host).unwrap(), (rendered.clone(), None));
        // No `.cmd` at all: the rendered one.
        assert_eq!(plan_server_cmd(None, &config, &host), ServerCmdPlan::Write(rendered.clone()));
        // A supervised loop cmd cannot start (`\\?\` program) is replaced, not kept.
        let mut verbatim = config.clone();
        verbatim.program = PathBuf::from(VERBATIM_EXE);
        let supervised_verbatim = render_server_cmd(&verbatim).unwrap();
        assert_eq!(
            plan_server_cmd(Some(&supervised_verbatim), &config, &host),
            ServerCmdPlan::Write(rendered.clone())
        );
        // And a config naming a `\\?\` program is never written.
        assert!(matches!(plan_server_cmd(None, &verbatim, &host), ServerCmdPlan::Leave(Some(_))));
    }

    #[test]
    fn a_cmd_is_never_written_when_its_program_is_not_a_file_or_the_old_shape_is_unknown() {
        let config = codex_config();
        // The exe the config names is missing (e.g. `restart` from the GUI without a CLI binary).
        let no_exe = FakeHost::with_files(&[]);
        for old in [CHW2372_CODEX, BROKEN_2041, RUST_2040, JS_804434E] {
            let ServerCmdPlan::Leave(Some(reason)) = plan_server_cmd(Some(old), &config, &no_exe) else {
                panic!("must not write over {old}");
            };
            assert!(reason.contains("not a file"), "{reason}");
            let (staged, warning) = handover_server_cmd(Some(old), &config, &no_exe).unwrap();
            assert_eq!(staged, old, "the hand-over restarts the existing .cmd");
            assert!(warning.is_some());
        }
        let mut no_cli = config.clone();
        no_cli.program = PathBuf::new();
        assert!(matches!(
            plan_server_cmd(Some(CHW2372_CODEX), &no_cli, &FakeHost::with_files(&[EXE])),
            ServerCmdPlan::Leave(Some(_))
        ));
        // Nothing to start and nothing provable to write: the hand-over refuses.
        assert!(handover_server_cmd(None, &config, &no_exe).is_err());

        // Shapes teamproxy never wrote are left alone even when the exe is there.
        let host = FakeHost::with_files(&[EXE]);
        for unknown in [
            "corrupted content",
            "@echo off\r\nstart teamproxy.exe codex server\r\n",
            "@echo off\r\n:loop\r\n\"C:\\x\\teamproxy.exe\" codex server >> \"C:\\x\\l.log\" 2>&1\r\ngoto loop\r\n",
        ] {
            assert!(
                matches!(plan_server_cmd(Some(unknown), &config, &host), ServerCmdPlan::Leave(Some(_))),
                "{unknown}"
            );
            assert_eq!(handover_server_cmd(Some(unknown), &config, &host).unwrap().0, unknown);
        }
        // A supervised loop whose exe resolves is kept as it is, even if it is not today's text.
        let mut other = config.clone();
        other.log_path = PathBuf::from(r"D:\logs\codex.log");
        let supervised_other = render_server_cmd(&other).unwrap();
        assert_eq!(plan_server_cmd(Some(&supervised_other), &config, &host), ServerCmdPlan::Leave(None));
    }

    #[test]
    fn process_runs_under_task_scripts_detects_only_ancestors_running_this_tasks_scripts() {
        let dir = Path::new(r"C:\Users\홍길동\AppData\Local\teamproxy");
        let running_stdout = "\
TASK|1\r\n\
4|0|10|System\r\n\
100|4|50|wscript.exe //B //Nologo \"C:\\Users\\홍길동\\AppData\\Local\\teamproxy\\teamgateway-server.vbs\"\r\n\
101|100|51|cmd.exe /d /v:off /s /c \"\"C:\\Users\\홍길동\\AppData\\Local\\teamproxy\\teamgateway-server.cmd\"\"\r\n\
102|101|52|\"C:\\App\\teamproxy.exe\" \"gateway\" \"server\"\r\n\
200|4|50|pwsh.exe\r\n\
201|200|51|\"C:\\App\\teamproxy.exe\" \"gateway\" \"server\"\r\n";

        assert!(parse_scheduled_service_membership(
            running_stdout,
            102,
            dir,
            "teamgateway"
        ));
        assert!(
            !parse_scheduled_service_membership(running_stdout, 201, dir, "teamgateway"),
            "foreground server in user terminal must not match"
        );
        assert!(
            !parse_scheduled_service_membership(running_stdout, 102, dir, "teamclaude"),
            "another pool's label must not match"
        );
        assert!(
            !parse_scheduled_service_membership("TASK|0\r\n", 102, dir, "teamgateway"),
            "disabled or non-running task must return false"
        );
    }

    #[test]
    fn detached_service_handover_ps_ends_task_before_swapping_cmd_and_restarting() {
        let dir = Path::new(r"C:\Users\o'k\AppData\Local\teamproxy");
        let staged = dir.join(".teamgateway-server.cmd.next-4242");
        let dest = dir.join("teamgateway-server.cmd");
        let log = dir.join("logs").join("gateway.log");
        let ps =
            render_detached_service_handover_ps(4242, dir, "teamgateway", &staged, &dest, &log);

        assert!(ps.contains("$oldPid = 4242;"), "{ps}");
        assert!(ps.contains("o''k"), "single quotes in paths must be escaped: {ps}");
        assert!(
            !ps.contains("taskkill") && !ps.contains(" /T "),
            "detached helper descends from the old task wrapper; tree-kill /T on an ancestor would kill the helper itself before swapping .cmd: {ps}"
        );
        let end_pos = ps.find("schtasks.exe /End /TN $label").expect("schtasks /End");
        let kill_pos = ps
            .find("Stop-Process -Id $tp -Force")
            .expect("Stop-Process surviving individual PIDs");
        let wait_not_running_pos = ps
            .find("[string]$t.State -ne 'Running'")
            .expect("wait out of Running before Move-Item / Run");
        let cancel_check_pos = ps
            .find("if (-not (Test-Path -LiteralPath $staged))")
            .expect("abort handover when service_stop deleted staged token");
        let swap_pos = ps
            .find("Move-Item -LiteralPath $swapTmp -Destination $dest -Force")
            .expect("atomic staged .cmd move via transient .swap copy");
        let run_pos = ps.find("schtasks.exe /Run /TN $label").expect("schtasks /Run");
        let cleanup_staged_pos = ps
            .find("Remove-Item -LiteralPath $staged, $swapTmp -Force -ErrorAction SilentlyContinue; if (-not $started)")
            .expect("staged token kept alive until /Run loop completes");
        let err_log_pos = ps
            .find("[upgrade-handover] ERROR:")
            .expect("append diagnostic error to pool log on failure");
        assert!(
            end_pos < kill_pos
                && kill_pos < wait_not_running_pos
                && wait_not_running_pos < cancel_check_pos
                && cancel_check_pos < swap_pos
                && swap_pos < run_pos
                && run_pos < cleanup_staged_pos
                && cleanup_staged_pos < err_log_pos,
            "order must be /End -> Stop-Process -> wait !Running -> cancel check -> swap .cmd -> /Run -> cleanup token -> log failure: {ps}"
        );

        let encoded = encode_powershell_encoded_command("Write-Output '홍길동'");
        assert_eq!(
            encoded,
            "VwByAGkAdABlAC0ATwB1AHQAcAB1AHQAIAAnAE3WOK7ZsycA"
        );
    }

    #[test]
    fn detached_handover_resolves_cmd_log_path_and_appends_error_on_failure() {
        let fallback_log = Path::new(r"C:\Users\u\AppData\Local\teamproxy\logs\gateway.log");
        let custom_cmd = "set \"LOG=D:\\Custom\\o'k\\gateway.log\"\r\n";
        let host = FakeHost::with_files(&[]);
        assert_eq!(
            resolve_handover_log_path(custom_cmd, fallback_log, &host),
            PathBuf::from(r"D:\Custom\o'k\gateway.log")
        );
        assert_eq!(
            resolve_handover_log_path("set \"LOG=   \"\r\n", fallback_log, &host),
            fallback_log.to_path_buf()
        );
        assert_eq!(
            resolve_handover_log_path("@echo off\r\n", fallback_log, &host),
            fallback_log.to_path_buf()
        );
        // A variable form is expanded, never taken as a literal relative path.
        assert_eq!(
            resolve_handover_log_path("set \"LOG=%LOCALAPPDATA%\\teamproxy\\logs\\teamcodex.log\"\r\n", fallback_log, &host),
            PathBuf::from(r"C:\Users\ciner\AppData\Local\teamproxy\logs\teamcodex.log")
        );
        assert_eq!(
            resolve_handover_log_path("set \"LOG=%~dp0x.log\"\r\n", fallback_log, &host),
            fallback_log.to_path_buf()
        );

        let dir = Path::new(r"C:\Users\u\AppData\Local\teamproxy");
        let ps = render_detached_service_handover_ps(
            100,
            dir,
            "teamgateway",
            &dir.join(".teamgateway-server.cmd.next-100"),
            &dir.join("teamgateway-server.cmd"),
            Path::new(r"D:\Custom\o'k\gateway.log"),
        );
        assert!(
            ps.contains("$logPath = 'D:\\Custom\\o''k\\gateway.log';"),
            "custom log path with single quote must be bound and escaped: {ps}"
        );
        assert!(
            ps.contains("if (-not $started)")
                && ps.contains("AppendAllText($logPath, $line, [System.Text.UTF8Encoding]::new($false))")
                && ps.contains("(cmd_swapped=$swapped, state=$finalState)"),
            "helper must record diagnostic state to logPath when swap or /Run fails: {ps}"
        );
    }

    #[test]
    fn service_stop_removes_staged_handover_tokens_and_cancels_helper_run() {
        assert!(is_staged_handover_file_name(
            ".teamgateway-server.cmd.next-4242",
            "teamgateway"
        ));
        assert!(is_staged_handover_file_name(
            ".TEAMGATEWAY-server.cmd.next-99.SWAP",
            "teamgateway"
        ));
        assert!(!is_staged_handover_file_name(
            "teamgateway-server.cmd",
            "teamgateway"
        ));
        assert!(!is_staged_handover_file_name(
            ".teamclaude-server.cmd.next-4242",
            "teamgateway"
        ));
        assert!(!is_staged_handover_file_name(
            ".teamgateway-server.cmd.next-",
            "teamgateway"
        ));
        assert!(!is_staged_handover_file_name(
            ".teamgateway-server.cmd.next-.swap",
            "teamgateway"
        ));

        let dir = std::env::temp_dir().join(format!(
            "tp-staged-cancel-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let gw_token = dir.join(".teamgateway-server.cmd.next-4242");
        let gw_swap = dir.join(".teamgateway-server.cmd.next-4242.swap");
        let gw_live = dir.join("teamgateway-server.cmd");
        let cl_token = dir.join(".teamclaude-server.cmd.next-4242");
        for p in [&gw_token, &gw_swap, &gw_live, &cl_token] {
            std::fs::write(p, b"@echo off\r\n").unwrap();
        }
        remove_staged_handover_files_in_dir(&dir, "teamgateway");
        assert!(!gw_token.exists(), "target pool staged token must be removed");
        assert!(!gw_swap.exists(), "target pool swap copy must be removed");
        assert!(gw_live.exists(), "live server .cmd must never be removed by stop");
        assert!(cl_token.exists(), "other pool's staged token must remain untouched");
        let _ = std::fs::remove_dir_all(&dir);

        let ps = render_detached_service_handover_ps(
            4242,
            Path::new(r"C:\Users\u\AppData\Local\teamproxy"),
            "teamgateway",
            Path::new(r"C:\Users\u\AppData\Local\teamproxy\.teamgateway-server.cmd.next-4242"),
            Path::new(r"C:\Users\u\AppData\Local\teamproxy\teamgateway-server.cmd"),
            Path::new(r"C:\Users\u\AppData\Local\teamproxy\logs\gateway.log"),
        );
        assert!(
            !ps.contains("Move-Item -LiteralPath $staged "),
            "helper must keep $staged on disk as cancellation token until /Run finishes: {ps}"
        );
        assert!(
            ps.contains("& schtasks.exe /Run /TN $label >$null 2>$null; Start-Sleep -Milliseconds 300; if (-not (Test-Path -LiteralPath $staged)) { Stop-TaskTree;"),
            "if service_stop races with /Run, helper must reap the full task runner tree via Stop-TaskTree and exit: {ps}"
        );
    }

    #[test]
    fn stop_windows_service_with_clears_staged_handover_tokens_before_and_after_stopping() {
        struct TokenRaceStopRunner {
            dir: PathBuf,
            cleared_before_collect: bool,
            late_token: PathBuf,
            alive: std::collections::HashSet<u32>,
        }
        impl WindowsStopRunner for TokenRaceStopRunner {
            fn collect_target_pids(&mut self, dir: &Path, _label: &str) -> Result<Vec<u32>> {
                let initial = dir.join(".teamgateway-server.cmd.next-4242");
                let swap = dir.join(".teamgateway-server.cmd.next-4242.swap");
                self.cleared_before_collect = !initial.exists() && !swap.exists();
                Ok(vec![101])
            }
            fn schtasks_end(&mut self, _label: &str) -> Result<(bool, String)> {
                Ok((true, String::new()))
            }
            fn query_task_state(&mut self, _label: &str) -> Result<TaskState> {
                Ok(TaskState::Ready)
            }
            fn is_process_alive(&mut self, pid: u32) -> bool {
                self.alive.contains(&pid)
            }
            fn kill_process_tree(&mut self, pid: u32) {
                self.alive.remove(&pid);
                // Simulate a dying legacy server staging a fresh handover token mid-stop.
                std::fs::write(&self.late_token, b"@echo off\r\n").unwrap();
                let _ = &self.dir;
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "tp-stop-token-wiring-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let gw_token = dir.join(".teamgateway-server.cmd.next-4242");
        let gw_swap = dir.join(".teamgateway-server.cmd.next-4242.swap");
        let gw_late = dir.join(".teamgateway-server.cmd.next-9999");
        let gw_live = dir.join("teamgateway-server.cmd");
        let cl_token = dir.join(".teamclaude-server.cmd.next-4242");
        for p in [&gw_token, &gw_swap, &gw_live, &cl_token] {
            std::fs::write(p, b"@echo off\r\n").unwrap();
        }

        let mut runner = TokenRaceStopRunner {
            dir: dir.clone(),
            cleared_before_collect: false,
            late_token: gw_late.clone(),
            alive: [101].into_iter().collect(),
        };
        stop_windows_service_with(&dir, "teamgateway", &mut runner).unwrap();
        let cleared_before = runner.cleared_before_collect;
        let late_exists = gw_late.exists();
        let live_exists = gw_live.exists();
        let other_pool_exists = cl_token.exists();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            cleared_before,
            "stop_windows_service_with must clear staged handover tokens before PID collection"
        );
        assert!(
            !late_exists,
            "stop_windows_service_with must clear staged handover tokens again after killing surviving PIDs"
        );
        assert!(live_exists, "live server .cmd must never be deleted");
        assert!(other_pool_exists, "other pool's staged token must remain untouched");
    }

    #[test]
    fn detached_handover_post_run_cancellation_reaps_surviving_cmd_and_server_tree() {
        let dir = Path::new(r"C:\Users\u\AppData\Local\teamproxy");
        let ps = render_detached_service_handover_ps(
            4242,
            dir,
            "teamgateway",
            &dir.join(".teamgateway-server.cmd.next-4242"),
            &dir.join("teamgateway-server.cmd"),
            &dir.join("logs").join("gateway.log"),
        );

        let fn_pos = ps
            .find("function Stop-TaskTree {")
            .expect("shared Stop-TaskTree helper must be defined");
        let pass_loop_pos = ps
            .find("for ($pass = 0; $pass -lt 2; $pass++)")
            .expect("Stop-TaskTree must collect PIDs both before and after schtasks /End");
        let end_in_fn_pos = ps
            .find("if ($pass -eq 0) { & schtasks.exe /End /TN $label >$null 2>$null }")
            .expect("Stop-TaskTree must end scheduled task between pass 0 and pass 1");
        let kill_in_fn_pos = ps
            .find("Stop-Process -Id $tp -Force -ErrorAction SilentlyContinue")
            .expect("Stop-TaskTree must terminate surviving wrapper and server PIDs");
        assert!(
            fn_pos < pass_loop_pos && pass_loop_pos < end_in_fn_pos && end_in_fn_pos < kill_in_fn_pos,
            "Stop-TaskTree must run pass 0 collect -> /End -> pass 1 collect -> Stop-Process: {ps}"
        );
        assert!(
            !ps.contains("if (-not (Test-Path -LiteralPath $staged)) { & schtasks.exe /End"),
            "cancellation after /Run must never call bare schtasks /End without reaping surviving cmd/server PIDs: {ps}"
        );

        let run_pos = ps
            .find("& schtasks.exe /Run /TN $label >$null 2>$null;")
            .expect("schtasks /Run invocation");
        let after_run = &ps[run_pos..];
        assert!(
            after_run.contains("if (-not (Test-Path -LiteralPath $staged)) { Stop-TaskTree; Remove-Item -LiteralPath $swapTmp -Force -ErrorAction SilentlyContinue; exit 0 }"),
            "post-/Run cancellation branch must reap the newly spawned runner tree via Stop-TaskTree: {after_run}"
        );
        assert!(
            ps.contains("if ($ranOnce) { Stop-TaskTree }")
                && after_run.contains("if ($ranOnce -and (-not (Test-Path -LiteralPath $staged))) { Stop-TaskTree;"),
            "retry-boundary and post-loop cancellation checks must also reap the runner tree once /Run has executed: {ps}"
        );
    }

    #[test]
    fn detached_handover_restarts_existing_cmd_and_logs_when_cmd_swap_fails() {
        let dir = Path::new(r"C:\Users\u\AppData\Local\teamproxy");
        let ps = render_detached_service_handover_ps(
            4242,
            dir,
            "teamgateway",
            &dir.join(".teamgateway-server.cmd.next-4242"),
            &dir.join("teamgateway-server.cmd"),
            Path::new(r"D:\Custom\o'k\gateway.log"),
        );

        assert!(
            !ps.contains("if ($swapped)"),
            "helper must never skip schtasks /Run when .cmd replacement fails; old .cmd must still start: {ps}"
        );
        let swap_pos = ps
            .find("Move-Item -LiteralPath $swapTmp -Destination $dest -Force")
            .expect("atomic staged .cmd move");
        let swap_fail_log_pos = ps
            .find("if (-not $swapped)")
            .expect("log .cmd swap failure before starting task");
        let warn_text_pos = ps
            .find("[upgrade-handover] WARN: failed to replace '$dest'")
            .expect("diagnostic warning naming failed .cmd replacement and fallback to existing .cmd");
        let run_pos = ps
            .find("& schtasks.exe /Run /TN $label >$null 2>$null;")
            .expect("schtasks /Run must still execute after swap failure");
        let err_log_pos = ps
            .find("[upgrade-handover] ERROR:")
            .expect("post-/Run failure log");
        assert!(
            swap_pos < swap_fail_log_pos
                && swap_fail_log_pos < warn_text_pos
                && warn_text_pos < run_pos
                && run_pos < err_log_pos,
            "swap failure warning must be written before /Run (while log file is unlocked) and followed by /Run on existing .cmd: {ps}"
        );
    }

    #[test]
    fn service_restart_upgrades_legacy_cmd_waits_out_of_running_and_starts() {
        struct FakeRestartRunner {
            events: Vec<String>,
            cmd_content: Option<String>,
            states: std::collections::VecDeque<TaskState>,
            fail_write: bool,
        }
        impl WindowsRestartRunner for FakeRestartRunner {
            fn stop(&mut self, label: &str) -> Result<()> {
                self.events.push(format!("stop:{label}"));
                Ok(())
            }
            fn read_cmd(&mut self, _cmd_path: &Path) -> Option<String> {
                self.events.push("read_cmd".into());
                self.cmd_content.clone()
            }
            fn write_cmd(&mut self, _cmd_path: &Path, content: &str) -> Result<()> {
                self.events.push("write_cmd".into());
                if self.fail_write {
                    bail!("access is denied");
                }
                self.cmd_content = Some(content.to_string());
                Ok(())
            }
            fn record_cmd_upgrade_failure(
                &mut self,
                log_path: &Path,
                _cmd_path: &Path,
                label: &str,
                err: &anyhow::Error,
            ) {
                self.events.push(format!(
                    "log_upgrade_failure:{label}:{}:{err}",
                    log_path.display()
                ));
            }
            fn query_task_state(&mut self, label: &str) -> Result<TaskState> {
                let st = self.states.pop_front().unwrap_or(TaskState::Ready);
                self.events.push(format!("state:{label}={st:?}"));
                Ok(st)
            }
            fn sleep_poll(&mut self) {
                self.events.push("sleep_poll".into());
            }
            fn start(&mut self, label: &str) -> Result<()> {
                self.events.push(format!("start:{label}"));
                Ok(())
            }
        }

        let dir = Path::new(r"C:\Users\u\AppData\Local\teamproxy");
        let legacy_cmd = "\
@echo off\r\n\
set \"TEAMCLAUDE_CONFIG=C:\\Users\\u\\.config\\teamgateway.json\"\r\n\
set \"TEAMCLAUDE_PROVIDER=gateway\"\r\n\
set \"LOG=C:\\Users\\u\\AppData\\Local\\teamproxy\\logs\\gateway.log\"\r\n\
\"C:\\Users\\u\\.local\\bin\\teamproxy.exe\" \"gateway\" \"server\" >> \"%LOG%\" 2>&1 & call exit /b %%ERRORLEVEL%%\r\n";
        let config = ServiceConfig {
            pool: "gateway".to_string(),
            label: "teamgateway".to_string(),
            program: PathBuf::from(r"C:\Users\u\.local\bin\teamproxy.exe"),
            args: vec!["gateway".to_string(), "server".to_string()],
            env: vec![("TEAMCLAUDE_PROVIDER".to_string(), "gateway".to_string())],
            log_path: PathBuf::from(r"C:\Users\u\AppData\Local\teamproxy\logs\gateway.log"),
            stop_grace: std::time::Duration::from_secs(45),
        };
        let host = FakeHost::with_files(&[r"C:\Users\u\.local\bin\teamproxy.exe"]);

        let mut runner = FakeRestartRunner {
            events: Vec::new(),
            cmd_content: Some(legacy_cmd.into()),
            states: [TaskState::Running, TaskState::Running, TaskState::Ready]
                .into_iter()
                .collect(),
            fail_write: false,
        };
        restart_windows_service_with(dir, &config, &mut runner, &host).unwrap();
        assert_eq!(
            runner.events,
            vec![
                "stop:teamgateway",
                "read_cmd",
                "write_cmd",
                "state:teamgateway=Running",
                "sleep_poll",
                "state:teamgateway=Running",
                "sleep_poll",
                "state:teamgateway=Ready",
                "start:teamgateway",
            ]
        );
        assert!(
            is_supervised_server_cmd(runner.cmd_content.as_deref().unwrap()),
            "legacy .cmd must be rewritten to supervised loop on restart"
        );

        // Second restart on an already-upgraded `.cmd` skips `write_cmd`.
        runner.events.clear();
        runner.states = [TaskState::Ready].into_iter().collect();
        restart_windows_service_with(dir, &config, &mut runner, &host).unwrap();
        assert_eq!(
            runner.events,
            vec![
                "stop:teamgateway",
                "read_cmd",
                "state:teamgateway=Ready",
                "start:teamgateway",
            ]
        );

        // When `.cmd` upgrade fails (e.g. locked by AV or read-only ACL), record the failure to
        // the pool log and still boot the service with the existing `.cmd` so the pool never stays down.
        let mut failing_runner = FakeRestartRunner {
            events: Vec::new(),
            cmd_content: Some(legacy_cmd.into()),
            states: [TaskState::Running, TaskState::Ready].into_iter().collect(),
            fail_write: true,
        };
        restart_windows_service_with(dir, &config, &mut failing_runner, &host).unwrap();
        assert_eq!(
            failing_runner.events,
            vec![
                "stop:teamgateway",
                "read_cmd",
                "write_cmd",
                r"log_upgrade_failure:teamgateway:C:\Users\u\AppData\Local\teamproxy\logs\gateway.log:access is denied",
                "state:teamgateway=Running",
                "sleep_poll",
                "state:teamgateway=Ready",
                "start:teamgateway",
            ]
        );
        assert_eq!(
            failing_runner.cmd_content.as_deref(),
            Some(legacy_cmd),
            "existing legacy .cmd must remain intact for the fallback start"
        );

        // chw2372's `%LOCALAPPDATA%` one-shot and 2.0.41's broken loop: `restart` writes the
        // config rendered (the same text the hand-over stages), then starts.
        let codex = codex_config();
        let codex_host = FakeHost::with_files(&[EXE]);
        for old in [CHW2372_CODEX, BROKEN_2041] {
            let mut r = FakeRestartRunner {
                events: Vec::new(),
                cmd_content: Some(old.into()),
                states: [TaskState::Ready].into_iter().collect(),
                fail_write: false,
            };
            restart_windows_service_with(dir, &codex, &mut r, &codex_host).unwrap();
            assert_eq!(
                r.events,
                vec!["stop:teamcodex", "read_cmd", "write_cmd", "state:teamcodex=Ready", "start:teamcodex"]
            );
            let written = r.cmd_content.unwrap();
            assert_eq!(written, render_server_cmd(&codex).unwrap());
            assert_eq!(handover_server_cmd(Some(old), &codex, &codex_host).unwrap().0, written);
            assert_eq!(server_cmd_program(&written, &codex_host), Some(PathBuf::from(EXE)));
        }
        // The exe cannot be proven: nothing is written, the warning goes to the old file's log
        // as cmd expands it, and the existing `.cmd` still starts.
        let mut r = FakeRestartRunner {
            events: Vec::new(),
            cmd_content: Some(CHW2372_CODEX.into()),
            states: [TaskState::Ready].into_iter().collect(),
            fail_write: false,
        };
        restart_windows_service_with(dir, &codex, &mut r, &FakeHost::with_files(&[])).unwrap();
        assert_eq!(r.events.len(), 5, "{:?}", r.events);
        assert!(!r.events.contains(&"write_cmd".to_string()), "{:?}", r.events);
        assert!(
            r.events[2].starts_with(
                r"log_upgrade_failure:teamcodex:C:\Users\ciner\AppData\Local\teamproxy\logs\teamcodex.log:the new .cmd would run"
            ),
            "{:?}",
            r.events
        );
        assert_eq!(r.events[4], "start:teamcodex");
        assert_eq!(r.cmd_content.as_deref(), Some(CHW2372_CODEX));

        // 2.0.41's broken file and no CLI binary (GUI restart): the warning goes to the config's
        // absolute log, never to the relative text `%LOCALAPPDATA%\…` under the current folder.
        let mut no_cli = codex.clone();
        no_cli.program = PathBuf::new();
        let mut r = FakeRestartRunner {
            events: Vec::new(),
            cmd_content: Some(BROKEN_2041.into()),
            states: [TaskState::Ready].into_iter().collect(),
            fail_write: false,
        };
        restart_windows_service_with(dir, &no_cli, &mut r, &codex_host).unwrap();
        assert!(
            r.events[2].starts_with(
                r"log_upgrade_failure:teamcodex:C:\Users\ciner\AppData\Local\teamproxy\logs\codex.log:"
            ),
            "{:?}",
            r.events
        );
        let (_, warning) = handover_server_cmd(Some(BROKEN_2041), &no_cli, &codex_host).unwrap();
        assert!(warning.is_some());
        assert_eq!(
            resolve_handover_log_path(BROKEN_2041, &no_cli.log_path, &codex_host),
            no_cli.log_path
        );
    }

    #[test]
    fn windows_service_status_reports_active_handover_as_running_until_cleared_or_stale() {
        use std::time::{Duration, SystemTime};

        let dir = std::env::temp_dir().join(format!(
            "tp-active-handover-status-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let ttl = Duration::from_secs(TASK_RESTART_INTERVAL_SECS);
        let now = SystemTime::now();

        assert!(
            !has_active_staged_handover_in_dir(&dir, "teamgateway", now, ttl),
            "empty dir has no active handover"
        );

        let token = dir.join(".teamgateway-server.cmd.next-4242");
        std::fs::write(&token, b"@echo off\r\n").unwrap();
        let mtime = std::fs::metadata(&token).unwrap().modified().unwrap();

        assert!(
            has_active_staged_handover_in_dir(&dir, "teamgateway", mtime + Duration::from_secs(5), ttl),
            "fresh staged token must mark handover active"
        );
        assert!(
            !has_active_staged_handover_in_dir(&dir, "teamclaude", mtime + Duration::from_secs(5), ttl),
            "another pool's token must not mark teamgateway active"
        );
        assert!(
            !has_active_staged_handover_in_dir(
                &dir,
                "teamgateway",
                mtime + ttl + Duration::from_secs(1),
                ttl
            ),
            "crashed/abandoned token older than TTL must not pin service running forever"
        );

        // During the detached helper's `/End` -> swap -> `/Run` window, Task Scheduler briefly
        // reports `Ready` while the handover token is live: `service_status` must still report
        // `running: true` so `teamproxy <pool> stop` calls `service_stop` instead of returning `not_running`.
        let during_swap = windows_service_status("teamgateway", TaskState::Ready, true);
        assert!(during_swap.installed && during_swap.enabled && during_swap.running);
        assert_eq!(
            during_swap.detail.as_deref(),
            Some("scheduled task Ready (handover in progress)")
        );

        // Disabled or missing tasks never count as running even if a leftover token exists.
        assert!(!windows_service_status("teamgateway", TaskState::Disabled, true).running);
        assert!(!windows_service_status("teamgateway", TaskState::Missing, true).running);

        // Once `stop_windows_service_with` clears the token, `service_status` immediately drops back to `!running`.
        remove_staged_handover_files_in_dir(&dir, "teamgateway");
        let active_after_stop =
            has_active_staged_handover_in_dir(&dir, "teamgateway", SystemTime::now(), ttl);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!active_after_stop);
        let after_stop = windows_service_status("teamgateway", TaskState::Ready, active_after_stop);
        assert!(!after_stop.running);
        assert_eq!(after_stop.detail.as_deref(), Some("scheduled task Ready"));
    }

    #[test]
    fn cursor_builds_live_under_local_app_data_and_start_by_exe_or_cmd() {
        let local = Path::new("local-app-data");
        let versions = cursor_versions_dir(local);
        assert_eq!(versions, local.join("cursor-agent").join("versions"));
        let build = versions.join("2026.12.04-1111111");
        let with = |names: &[&str]| cursor_build_executable(&build, |p| names.iter().any(|n| p == build.join(n)));
        // The POSIX launcher name and the `.ps1` are not startable by a process spawn.
        assert_eq!(with(&["cursor-agent", "cursor-agent.ps1"]), None);
        assert_eq!(with(&["cursor-agent.ps1", "cursor-agent.cmd"]), Some(build.join("cursor-agent.cmd")));
        assert_eq!(with(&["cursor-agent.cmd", "cursor-agent.exe"]), Some(build.join("cursor-agent.exe")));
    }

    #[test]
    fn detached_powershell_command_line_quotes_program_and_validates_base64_payload() {
        let encoded = encode_powershell_encoded_command("Write-Output 'ok'");
        let cmd_line = format_detached_powershell_command_line(
            Path::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
            &encoded,
        )
        .unwrap();
        assert_eq!(
            cmd_line,
            format!(
                "\"C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" -NoProfile -NonInteractive -EncodedCommand {encoded}"
            )
        );

        for bad_prog in ["", "C:\\bad\"path\\powershell.exe", "C:\\bad\r\npath\\ps.exe"] {
            assert!(
                format_detached_powershell_command_line(Path::new(bad_prog), &encoded).is_err(),
                "must reject unsafe program path: {bad_prog:?}"
            );
        }
        for bad_enc in ["", "not base64!", "abc\"def", "abc\ndef"] {
            assert!(
                format_detached_powershell_command_line(
                    Path::new("powershell.exe"),
                    bad_enc
                )
                .is_err(),
                "must reject non-base64 encoded command: {bad_enc:?}"
            );
        }
        let win_src = include_str!("windows.rs");
        assert!(
            win_src.contains("CreateProcessW(") && win_src.contains("/* b_inherit_handles = */ 0"),
            "detached handover spawn in windows.rs must pass bInheritHandles = 0 (FALSE) to CreateProcessW so redirected %LOG% handles never leak into the helper"
        );
    }

    #[test]
    fn toast_texts_travel_only_in_the_environment_and_enter_the_xml_as_text_nodes() {
        let [title, body] = crate::notify::HOSTILE;
        let (args, env) = toast_invocation(title, body);
        assert_eq!(env, [("TEAMPROXY_TOAST_TITLE", title), ("TEAMPROXY_TOAST_BODY", body)]);
        assert_eq!(args, toast_invocation("a", "b").0, "the command line never depends on the texts");
        assert_eq!(args[..3], ["-NoProfile", "-NonInteractive", "-EncodedCommand"]);
        assert_eq!(args[3], encode_powershell_encoded_command(TOAST_SCRIPT));
        for (name, _) in env {
            assert_eq!(TOAST_SCRIPT.matches(name).count(), 1);
            assert!(TOAST_SCRIPT.contains(&format!("CreateTextNode($env:{name})")), "{TOAST_SCRIPT}");
        }
        // Any failing step ends PowerShell with a non-zero exit code.
        assert!(TOAST_SCRIPT.starts_with("$ErrorActionPreference = 'Stop'"));
    }
}
