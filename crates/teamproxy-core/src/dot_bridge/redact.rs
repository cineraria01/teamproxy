//! Secret scrubbing before local prompts, tool outputs, or context leave the host toward Dot.

use regex::Regex;
use std::sync::OnceLock;

use crate::config::redact_log_line;

fn secret_patterns() -> &'static [(Regex, &'static str)] {
    static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        vec![
            (
                Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----")
                    .expect("valid pem regex"),
                "[REDACTED-SECRET:private_key]",
            ),
            (
                Regex::new(r"\bwhsec_[A-Za-z0-9+/=_-]{16,}\b").expect("valid whsec regex"),
                "[REDACTED-SECRET:webhook_secret]",
            ),
            (
                Regex::new(r"\bbyok-[0-9a-fA-F]{32,}\b").expect("valid byok regex"),
                "[REDACTED-SECRET:byok_key]",
            ),
            (
                Regex::new(r"\bsk-(?:proj-|ant-|live-|test-)?[A-Za-z0-9_-]{20,}\b")
                    .expect("valid sk regex"),
                "[REDACTED-SECRET:api_key]",
            ),
            (
                Regex::new(r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{24,}\b")
                    .expect("valid gh token regex"),
                "[REDACTED-SECRET:github_token]",
            ),
            (
                Regex::new(r"\beyJ[A-Za-z0-9_-]{12,}\.[A-Za-z0-9_-]{12,}\.[A-Za-z0-9_-]{12,}\b")
                    .expect("valid jwt regex"),
                "[REDACTED-SECRET:jwt]",
            ),
        ]
    })
}

/// Scrub common API keys, Bearer/OAuth tokens, webhook secrets, and PEM private keys from `text`.
pub fn redact_for_dot(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut current = redact_log_line(text);
    for (re, marker) in secret_patterns() {
        if re.is_match(&current) {
            current = re.replace_all(&current, *marker).into_owned();
        }
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_api_keys_jwts_webhooks_and_private_keys() {
        let fake_sk = format!("sk-proj-{}", "A1b2C3d4E5f6".repeat(3));
        let fake_wh = format!("whsec_{}", "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo=");
        let fake_jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.c2lnbmF0dXJlX2hlcmVfMTIzNDU2";
        let input = format!(
            "key={fake_sk} wh={fake_wh} jwt={fake_jwt}\n-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----"
        );
        let out = redact_for_dot(&input);
        assert!(!out.contains(&fake_sk), "{out}");
        assert!(!out.contains(&fake_wh), "{out}");
        assert!(!out.contains(fake_jwt), "{out}");
        assert!(!out.contains("BEGIN PRIVATE KEY"), "{out}");
        assert!(out.contains("[REDACTED"), "{out}");
    }
}
