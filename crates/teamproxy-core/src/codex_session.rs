//! Exact Codex resume session ID validation.

use regex::Regex;
use std::sync::OnceLock;

static CODEX_SESSION_RE: OnceLock<Regex> = OnceLock::new();

/// Validates RFC 4122 UUID session IDs (`codex resume <SESSION_ID>`).
pub fn is_codex_session_id(value: &str) -> bool {
    let re = CODEX_SESSION_RE.get_or_init(|| {
        Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
            .expect("valid uuid regex")
    });
    re.is_match(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_uuid_v4_and_v7() {
        assert!(is_codex_session_id("550e8400-e29b-41d4-a716-446655440000"));
        assert!(is_codex_session_id("0190c42a-7b8e-7a10-9c3d-123456789abc"));
        assert!(!is_codex_session_id("--last"));
        assert!(!is_codex_session_id("not-a-uuid"));
    }
}
