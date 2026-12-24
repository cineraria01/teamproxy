//! The parts of [`crate::show_notification`] every OS shares.

use anyhow::{anyhow, bail, Result};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long the helper program may take. Long enough for a cold PowerShell on a slow disk.
pub(crate) const LIMIT: Duration = Duration::from_secs(15);

/// Arguments of macOS `osascript`: a fixed script, then the texts as its `argv`. `--` ends the
/// options, so a text that starts with `-` stays a text.
#[allow(dead_code)]
pub(crate) fn osascript_args<'a>(title: &'a str, body: &'a str) -> [&'a str; 9] {
    [
        "-e",
        "on run argv",
        "-e",
        "display notification (item 2 of argv) with title (item 1 of argv)",
        "-e",
        "end run",
        "--",
        title,
        body,
    ]
}

/// Run the helper program to its end. One that cannot start, fails, or is still running after
/// `limit` (it is then killed with its children) is an error.
pub(crate) fn run(mut cmd: Command, limit: Duration) -> Result<()> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    crate::configure_isolated_process_group(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| anyhow!("알림 프로그램 {name}을(를) 실행할 수 없습니다: {e}"))?;
    let deadline = Instant::now() + limit;
    let ended = loop {
        match child.try_wait() {
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            ended => break ended,
        }
    };
    match ended {
        Ok(Some(status)) if status.success() => Ok(()),
        Ok(Some(status)) => bail!("알림 프로그램 {name}이(가) 실패했습니다 ({status})"),
        Ok(None) | Err(_) => {
            crate::kill_process_tree(child.id());
            let _ = child.kill();
            let _ = child.wait();
            bail!("알림 프로그램 {name}이(가) {limit:?} 안에 끝나지 않아 멈췄습니다")
        }
    }
}

/// Texts that would do something if a helper program read them as an option, a script or markup.
#[cfg(test)]
pub(crate) const HOSTILE: [&str; 2] = [
    "--help \"; $(touch x) `id` 'q' & <b>\n둘째 줄",
    "-e C:\\new\\x \" & (do shell script \"id\") & \" </text><b>&amp;",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osascript_gets_a_fixed_script_and_the_texts_only_as_its_arguments() {
        let [title, body] = HOSTILE;
        let args = osascript_args(title, body);
        let end = args.iter().position(|a| *a == "--").unwrap();
        assert_eq!(args[end + 1..], [title, body]);
        assert_eq!(args[..end], osascript_args("a", "b")[..end], "the script never depends on the texts");
        assert!(args.contains(&"display notification (item 2 of argv) with title (item 1 of argv)"));
    }
}
