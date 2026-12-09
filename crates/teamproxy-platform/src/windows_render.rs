//! Pure text renderers for the Windows scheduled-task service (`.cmd`, `.vbs`, task XML, process query).
//! No OS API and no `cfg` branches here: lib.rs builds this for Windows and for tests on every OS,
//! so the generated scripts are checked by the 3-OS verification, not only on a Windows machine.

use crate::ServiceConfig;
use std::path::{Path, PathBuf};

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Literal text inside a `.cmd` file: `%` starts a variable expansion there even inside quotes.
pub(crate) fn cmd_literal(value: &str) -> String {
    value.replace('%', "%%")
}

/// cmd reads a batch file in the console code page (e.g. CP949), so UTF-8 bytes of a non-ASCII path
/// (`C:\Users\홍길동\…`) would be garbled; switching to 65001 first makes every later line read as UTF-8.
const CMD_UTF8_CODEPAGE: &str = "chcp 65001 >nul\r\n";

/// Server wrapper the task runs: keeps one old log of up to 10 MB, runs the server, returns its exit code.
pub(crate) fn render_server_cmd(config: &ServiceConfig) -> String {
    // Runs in its own hidden console, so the code page change needs no restore.
    let mut cmd_body = format!("@echo off\r\n{CMD_UTF8_CODEPAGE}setlocal\r\n");
    for (k, v) in &config.env {
        cmd_body.push_str(&format!("set \"{}={}\"\r\n", cmd_literal(k), cmd_literal(v)));
    }
    cmd_body.push_str(&format!(
        "set \"LOG={}\"\r\n",
        cmd_literal(&config.log_path.to_string_lossy())
    ));
    cmd_body.push_str(
        "if exist \"%LOG%\" for %%F in (\"%LOG%\") do if %%~zF GTR 10485760 move /y \"%LOG%\" \"%LOG%.1\" >nul\r\n",
    );
    let args = config
        .args
        .iter()
        .map(|a| format!("\"{}\"", cmd_literal(&a.replace('"', "\"\""))))
        .collect::<Vec<_>>()
        .join(" ");
    // `call` reads ERRORLEVEL after the server exits; a bare `exit /b` ends 0 under `cmd /c`.
    cmd_body.push_str(&format!(
        "\"{}\" {} >> \"%LOG%\" 2>&1 & call exit /b %%ERRORLEVEL%%\r\n",
        cmd_literal(&config.program.to_string_lossy()),
        args,
    ));
    cmd_body
}

/// Value of `key` from the `set "KEY=VALUE"` lines of a rendered server `.cmd` (the inverse of
/// [`render_server_cmd`], undoing [`cmd_literal`]'s `%%`). Variable names compare case-insensitively.
pub(crate) fn cmd_env_value(cmd: &str, key: &str) -> Option<String> {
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
            found = Some(v.replace("%%", "%"));
        }
    }
    found
}

/// Multicall launcher `teamclaude.cmd` etc.: runs `target` (with the pool `prefix`, if any) under
/// code page 65001 so a non-ASCII target path survives, then restores the caller's code page
/// (an interactive console keeps it after the shim exits) and returns the program's exit code.
pub(crate) fn render_multicall_shim(target: &Path, prefix: &str) -> String {
    let prefix = if prefix.is_empty() {
        String::new()
    } else {
        format!(" {}", cmd_literal(prefix))
    };
    format!(
        "@echo off\r\n\
         setlocal\r\n\
         for /f \"tokens=2 delims=:\" %%P in ('chcp') do set \"TEAMPROXY_PREV_CP=%%P\"\r\n\
         {CMD_UTF8_CODEPAGE}\
         \"{}\"{prefix} %*\r\n\
         set \"TEAMPROXY_RC=%ERRORLEVEL%\"\r\n\
         chcp %TEAMPROXY_PREV_CP% >nul\r\n\
         exit /b %TEAMPROXY_RC%\r\n",
        cmd_literal(&target.to_string_lossy()),
    )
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

/// SID from `whoami /user /fo csv /nh` (`"pc\user","S-1-5-21-…"`); the user name part may be in
/// any code page, the SID is always ASCII.
pub(crate) fn parse_whoami_sid(stdout: &str) -> Option<String> {
    let start = stdout.find("S-1-")?;
    let sid: String = stdout[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    (sid.len() > "S-1-".len()).then_some(sid)
}

/// wscript waits for the hidden cmd (`, 0, True`), so the task stays Running as long as the server and sees its exit code.
pub(crate) fn render_server_vbs(cmd_path: &Path) -> String {
    // cmd /s /c ""path"": the outer quotes are always the ones removed, whatever the path holds.
    format!(
        "Set shell = CreateObject(\"WScript.Shell\")\r\n\
         WScript.Quit shell.Run(\"cmd.exe /d /s /c \"\"\"\"{}\"\"\"\"\", 0, True)\r\n",
        cmd_path.to_string_lossy()
    )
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
        assert!(cmd.starts_with("@echo off\r\nchcp 65001 >nul\r\nsetlocal\r\n"));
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
        assert!(xml.contains("<Enabled>true</Enabled>\n    <Hidden>"));
    }

    #[test]
    fn server_cmd_escapes_percent_and_keeps_non_ascii_paths_under_utf8_codepage() {
        let mut config = sample_config();
        config.program = PathBuf::from(r"C:\Users\홍길동\100%\teamproxy.exe");
        config.env = vec![("TEAMCLAUDE_CONFIG".to_string(), r"C:\Users\홍길동\%TEMP%\c.json".to_string())];
        config.args = vec!["50%".to_string()];
        let cmd = render_server_cmd(&config);
        let chcp = cmd.find("chcp 65001 >nul\r\n").expect("chcp line");
        let first_non_ascii = cmd.find('홍').expect("non-ascii path");
        assert!(chcp < first_non_ascii, "code page must switch before any non-ASCII line");
        assert!(cmd.contains("set \"TEAMCLAUDE_CONFIG=C:\\Users\\홍길동\\%%TEMP%%\\c.json\"\r\n"));
        assert!(cmd.contains("\"C:\\Users\\홍길동\\100%%\\teamproxy.exe\" \"50%%\" >> \"%LOG%\""));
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
            let cmd = render_server_cmd(&config);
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
        let shim = render_multicall_shim(Path::new(r"C:\Users\홍길동\.local\bin\100%\teamproxy.exe"), "claude");
        let lines: Vec<&str> = shim.split("\r\n").collect();
        assert_eq!(lines[0], "@echo off");
        assert_eq!(lines[1], "setlocal");
        assert_eq!(
            lines[2],
            "for /f \"tokens=2 delims=:\" %%P in ('chcp') do set \"TEAMPROXY_PREV_CP=%%P\""
        );
        assert_eq!(lines[3], "chcp 65001 >nul");
        assert_eq!(lines[4], "\"C:\\Users\\홍길동\\.local\\bin\\100%%\\teamproxy.exe\" claude %*");
        assert_eq!(lines[5], "set \"TEAMPROXY_RC=%ERRORLEVEL%\"");
        assert_eq!(lines[6], "chcp %TEAMPROXY_PREV_CP% >nul");
        assert_eq!(lines[7], "exit /b %TEAMPROXY_RC%");
        assert!(shim.ends_with("\r\n"));
        assert!(lines[..4].iter().all(|l| l.is_ascii()), "lines before chcp 65001 must be ASCII");
        assert!(!shim.replace("\r\n", "").contains('\n'), "shim lines must be CRLF");

        let bare = render_multicall_shim(Path::new(r"C:\bin\teamproxy.exe"), "");
        assert!(bare.contains("\"C:\\bin\\teamproxy.exe\" %*\r\n"));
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

    #[test]
    fn whoami_sid_is_parsed_whatever_the_user_name_encoding() {
        assert_eq!(
            parse_whoami_sid("\"desktop-1\\\u{fffd}\u{fffd}\",\"S-1-5-21-111-222-333-1001\"\r\n").as_deref(),
            Some("S-1-5-21-111-222-333-1001")
        );
        assert_eq!(parse_whoami_sid("no sid here"), None);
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
