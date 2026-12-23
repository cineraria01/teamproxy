//! The one ChatGPT account that may call the tools. Its identifier (`openai/subject`) is kept as
//! a SHA-256 hash. Without an owner nobody may call, except the first identified caller during
//! the few minutes after the user asked for it (`chatgpt-tools pair`), who becomes the owner.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

use super::access::Deny;
use super::config::{with_state_lock, write_json, LEGACY_SPOOL_DIRNAME};
use crate::config::now_ms;

/// How long `pair` waits for the first caller.
pub const PAIRING_WINDOW_MS: i64 = 5 * 60 * 1000;

const SUBJECT_KEY: &str = "openai/subject";

/// The Dot mode's file: `{"allowedSubjects": ["<sha256 hex>"]}`.
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OwnerDoc {
    #[serde(default)]
    allowed_subjects: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairingDoc {
    until_ms: i64,
}

/// Who is calling, as the hash of the identifier ChatGPT sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    /// No identifier at all.
    Missing,
    /// Identifiers that disagree or are malformed.
    Conflicting,
    Subject(String),
}

impl Caller {
    /// Read the caller from the call's `_meta` and the tunnel's request headers. All identifiers
    /// present must be the same one.
    pub fn from_call(meta: Option<&Map<String, Value>>, header_subjects: &[String]) -> Self {
        let mut seen: Option<&str> = None;
        let in_meta = meta.and_then(|m| m.get(SUBJECT_KEY)).map(|v| v.as_str().unwrap_or(""));
        for subject in in_meta.into_iter().chain(header_subjects.iter().map(String::as_str)) {
            let subject = subject.trim();
            if subject.is_empty() || seen.is_some_and(|s| s != subject) {
                return Self::Conflicting;
            }
            seen = Some(subject);
        }
        match seen {
            Some(s) => Self::Subject(hex::encode(Sha256::digest(s.as_bytes()))),
            None => Self::Missing,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    None,
    Pinned(String),
    /// The file is there but does not name exactly one account.
    Unreadable,
}

pub(super) fn owner_path(dir: &Path) -> PathBuf {
    dir.join(LEGACY_SPOOL_DIRNAME).join("security.json")
}

fn pairing_path(dir: &Path) -> PathBuf {
    dir.join("pairing.json")
}

pub fn load(dir: &Path) -> Owner {
    let text = match fs::read_to_string(owner_path(dir)) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Owner::None,
        Err(_) => return Owner::Unreadable,
    };
    let Ok(doc) = serde_json::from_str::<OwnerDoc>(&text) else {
        return Owner::Unreadable;
    };
    match doc.allowed_subjects.as_slice() {
        [] => Owner::None,
        [one] if one.len() == 64 && one.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Owner::Pinned(one.to_ascii_lowercase())
        }
        _ => Owner::Unreadable,
    }
}

fn save(dir: &Path, subjects: Vec<String>) -> Result<()> {
    let path = owner_path(dir);
    if let Some(parent) = path.parent() {
        teamproxy_platform::create_private_dir_all(parent)?;
    }
    write_json(&path, &OwnerDoc { allowed_subjects: subjects })
}

/// When the open pairing window ends. A window longer than [`PAIRING_WINDOW_MS`] (the clock was
/// set back) counts as closed.
pub fn pairing_until(dir: &Path) -> Option<i64> {
    let text = fs::read_to_string(pairing_path(dir)).ok()?;
    let until = serde_json::from_str::<PairingDoc>(&text).ok()?.until_ms;
    let left = until.checked_sub(now_ms())?;
    (left > 0 && left <= PAIRING_WINDOW_MS).then_some(until)
}

fn remove_pairing(dir: &Path) -> Result<()> {
    match fs::remove_file(pairing_path(dir)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Wait for the first caller from now on. Refused while an owner is set.
pub fn open_pairing(dir: &Path) -> Result<i64> {
    with_state_lock(dir, || {
        if load(dir) != Owner::None {
            bail!("이미 연결된 ChatGPT 계정이 있습니다. 바꾸려면 먼저 `teamproxy chatgpt-tools reset-owner`를 실행하세요.");
        }
        let until_ms = now_ms() + PAIRING_WINDOW_MS;
        write_json(&pairing_path(dir), &PairingDoc { until_ms })?;
        Ok(until_ms)
    })
}

pub fn close_pairing(dir: &Path) -> Result<()> {
    with_state_lock(dir, || remove_pairing(dir))
}

/// Forget the owner: every call is refused again until the next pairing.
pub fn reset(dir: &Path) -> Result<()> {
    with_state_lock(dir, || {
        remove_pairing(dir)?;
        save(dir, Vec::new())
    })
}

/// Whether `caller` is the owner right now. Never makes it one.
pub(super) fn is_owner(dir: &Path, caller: &Caller) -> bool {
    matches!((load(dir), caller), (Owner::Pinned(owner), Caller::Subject(s)) if owner == *s)
}

/// May `caller` use the tools? `Ok(true)` when this very call made it the owner.
pub(super) fn authorize(dir: &Path, caller: &Caller) -> Result<bool, Deny> {
    let subject = match caller {
        Caller::Subject(s) => s,
        Caller::Missing => return Err(Deny::NoIdentity),
        Caller::Conflicting => return Err(Deny::IdentityConflict),
    };
    let decided = with_state_lock(dir, || {
        Ok(match load(dir) {
            Owner::Pinned(owner) if owner == *subject => Ok(false),
            Owner::Pinned(_) => Err(Deny::NotOwner),
            Owner::Unreadable => Err(Deny::OwnerUnreadable),
            Owner::None if pairing_until(dir).is_none() => Err(Deny::NoOwner),
            Owner::None => {
                save(dir, vec![subject.clone()])?;
                remove_pairing(dir)?;
                Ok(true)
            }
        })
    });
    decided.unwrap_or(Err(Deny::OwnerUnreadable))
}
