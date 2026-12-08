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

/// Server wrapper the task runs: keeps one old log of up to 10 MB, runs the server, returns its exit code.
pub(crate) fn render_server_cmd(config: &ServiceConfig) -> String {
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
        assert!(xml.contains("<Enabled>true</Enabled>\n    <Hidden>"));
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
