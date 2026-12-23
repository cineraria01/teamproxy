//! The access log: when, which tool, which project and path, allowed or refused and why. Never
//! file content, never what was searched for, never who (only the owner can be allowed at all).

use anyhow::Result;
use chrono::{DateTime, SecondsFormat, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::access::Deny;
use super::config::with_state_lock;
use super::redact::redact_tokens;
use crate::config::now_ms;

/// Above this the older half is dropped.
const MAX_LOG_BYTES: u64 = 1024 * 1024;
const MAX_PATH_CHARS: usize = 300;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub at: String,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub allowed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Entry {
    /// `path` is what the caller sent, so it is cut and cleaned before it is kept.
    pub fn new(tool: &str, project: Option<&str>, path: Option<&str>, refused: Option<Deny>) -> Self {
        let at = DateTime::<Utc>::from_timestamp_millis(now_ms()).unwrap_or_default();
        Self {
            at: at.to_rfc3339_opts(SecondsFormat::Secs, true),
            tool: tool.to_string(),
            project: project.map(str::to_string),
            path: path.map(clean_path),
            allowed: refused.is_none(),
            reason: refused.map(|d| d.code().to_string()),
        }
    }
}

fn clean_path(raw: &str) -> String {
    static EMAIL: OnceLock<Regex> = OnceLock::new();
    let email = EMAIL.get_or_init(|| {
        Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+").expect("e-mail pattern")
    });
    let line: String = raw.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let clean = email.replace_all(&redact_tokens(&line), "[이메일]").into_owned();
    match clean.char_indices().nth(MAX_PATH_CHARS) {
        Some((cut, _)) => format!("{}…", &clean[..cut]),
        None => clean,
    }
}

pub fn log_path(dir: &Path) -> PathBuf {
    dir.join("access.jsonl")
}

pub(super) fn record(dir: &Path, entry: &Entry) -> Result<()> {
    let mut line = serde_json::to_string(entry)?;
    line.push('\n');
    with_state_lock(dir, || {
        let path = log_path(dir);
        let mut file = teamproxy_platform::open_private_log_file(&path)?;
        // A line cut short (full disk, power loss) is ended first, or this entry is lost with it.
        if !ends_with_line_break(&path)? {
            line.insert(0, '\n');
        }
        if file.metadata()?.len() + line.len() as u64 > MAX_LOG_BYTES {
            let old = fs::read(&path)?;
            let newer = &old[old.len() / 2..];
            let start = newer.iter().position(|b| *b == b'\n').map_or(newer.len(), |i| i + 1);
            let mut kept = newer[start..].to_vec();
            kept.extend_from_slice(line.as_bytes());
            drop(file);
            return teamproxy_platform::write_atomic_file(&path, &kept, true);
        }
        file.write_all(line.as_bytes())?;
        Ok(())
    })
}

/// Whether the file is empty or its last byte is a line break.
fn ends_with_line_break(path: &Path) -> std::io::Result<bool> {
    let mut file = fs::File::open(path)?;
    if file.metadata()?.len() == 0 {
        return Ok(true);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0u8];
    file.read_exact(&mut last)?;
    Ok(last == *b"\n")
}

/// The newest `count` entries, oldest first. A damaged line is passed over.
pub fn recent(dir: &Path, count: usize) -> Result<Vec<Entry>> {
    let bytes = match fs::read(log_path(dir)) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut newest: Vec<Entry> = bytes
        .rsplit(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .take(count)
        .collect();
    newest.reverse();
    Ok(newest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_is_private_capped_and_keeps_the_newest_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("state");
        let old = Entry::new("read_file", Some("p"), Some(&"x".repeat(280)), None);
        let filler = format!("{}\n", serde_json::to_string(&old).unwrap());
        teamproxy_platform::create_private_dir_all(&dir).unwrap();
        fs::write(log_path(&dir), filler.repeat(MAX_LOG_BYTES as usize / filler.len() + 1)).unwrap();

        record(&dir, &Entry::new("search", Some("p"), None, Some(Deny::NotOwner))).unwrap();

        let size = fs::metadata(log_path(&dir)).unwrap().len();
        assert!(size < MAX_LOG_BYTES * 6 / 10, "{size}");
        assert_ne!(teamproxy_platform::file_is_private(&log_path(&dir)), Some(false));
        let last = recent(&dir, 2).unwrap();
        assert_eq!((last[0].tool.as_str(), last[0].allowed), ("read_file", true));
        assert_eq!((last[1].tool.as_str(), last[1].reason.as_deref()), ("search", Some("not_owner")));
    }

    /// A line cut in the middle of a character (full disk, power loss) costs that line only.
    #[test]
    fn a_damaged_line_neither_stops_the_log_nor_hides_the_others() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("state");
        let line = format!("{}\n", serde_json::to_string(&Entry::new("projects", None, None, None)).unwrap());
        let mut bytes = line.repeat(MAX_LOG_BYTES as usize / line.len()).into_bytes();
        bytes.extend_from_slice(b"{\"at\":\"\xed\x95\n");
        bytes.extend_from_slice(line.repeat(2).as_bytes());
        teamproxy_platform::create_private_dir_all(&dir).unwrap();
        fs::write(log_path(&dir), bytes).unwrap();
        assert_eq!(recent(&dir, 3).unwrap().len(), 3);
        record(&dir, &Entry::new("search", None, None, None)).unwrap();
        assert!(fs::metadata(log_path(&dir)).unwrap().len() < MAX_LOG_BYTES * 6 / 10);
        assert_eq!(recent(&dir, 1).unwrap()[0].tool, "search");
    }

    /// A line cut before its line break is not glued to the entries written after it.
    #[test]
    fn an_entry_after_a_cut_line_is_kept() {
        let tools = |dir: &Path| recent(dir, 10).unwrap().into_iter().map(|e| e.tool).collect::<Vec<_>>();
        let cut = |dir: &Path| {
            let mut log = fs::OpenOptions::new().append(true).open(log_path(dir)).unwrap();
            log.write_all(b"{\"at\":\"2026").unwrap();
        };
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("state");
        record(&dir, &Entry::new("one", None, None, None)).unwrap();
        cut(&dir);
        record(&dir, &Entry::new("two", None, None, None)).unwrap();
        record(&dir, &Entry::new("three", None, None, None)).unwrap();
        assert_eq!(tools(&dir), ["one", "two", "three"]);
        assert!(!fs::read_to_string(log_path(&dir)).unwrap().contains("\n\n"), "no empty lines");

        // The same when the older half is dropped with that entry.
        let line = format!("{}\n", serde_json::to_string(&Entry::new("old", None, None, None)).unwrap());
        fs::write(log_path(&dir), line.repeat(MAX_LOG_BYTES as usize / line.len())).unwrap();
        cut(&dir);
        record(&dir, &Entry::new("four", None, None, None)).unwrap();
        assert!(fs::metadata(log_path(&dir)).unwrap().len() < MAX_LOG_BYTES * 6 / 10);
        assert_eq!(tools(&dir).last().map(String::as_str), Some("four"));
    }

    #[test]
    fn a_logged_path_holds_no_email_token_or_line_break() {
        let token = format!("ghp_{}", "a1B2c3D4".repeat(5));
        let entry = Entry::new("read_file", None, Some(&format!("a\nme@example.com/{token}")), None);
        assert_eq!(entry.path.unwrap(), format!("a [이메일]/{}", super::super::redact::MARKER));
    }
}
