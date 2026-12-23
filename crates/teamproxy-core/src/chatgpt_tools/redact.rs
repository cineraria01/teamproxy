//! Hides text shaped like a token before file content leaves this computer. Only the shapes of
//! real keys are touched — the log rules (`redact_log_line`) would garble source code such as
//! `let token = read();`.

use regex::{Captures, Regex};
use std::borrow::Cow;
use std::sync::OnceLock;

pub const MARKER: &str = "[가림:비밀값]";

struct Shape {
    pattern: Regex,
    /// Also plain hyphenated words (`sk-loading-placeholder`): hidden only with a digit in it.
    needs_digit: bool,
}

fn shapes() -> &'static [Shape] {
    static SHAPES: OnceLock<Vec<Shape>> = OnceLock::new();
    SHAPES.get_or_init(|| {
        [
            // A private key block, up to its end line.
            (r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----", false),
            (r"(?:\b|_)eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}", false),
            (r"(?:\b|_)sk-[A-Za-z0-9_-]{20,}", true),
            (r"(?:\b|_)[srp]k_(?:live|test)_[A-Za-z0-9]{16,}", false),
            (r"(?:\b|_)gh[pousr]_[A-Za-z0-9]{20,}", false),
            (r"(?:\b|_)github_pat_[A-Za-z0-9_]{20,}", false),
            (r"(?:\b|_)glpat-[A-Za-z0-9_-]{16,}", false),
            (r"(?:\b|_)(?:AKIA|ASIA)[A-Z0-9]{16}", false),
            (r"(?:\b|_)xox[a-z]-[A-Za-z0-9-]{10,}", true),
            (r"(?:\b|_)npm_[A-Za-z0-9]{30,}", false),
            (r"(?:\b|_)hf_[A-Za-z0-9]{30,}", false),
            (r"(?:\b|_)AIza[A-Za-z0-9_-]{30,}", false),
            (r"(?:\b|_)GOCSPX-[A-Za-z0-9_-]{20,}", false),
            (r"(?:\b|_)ya29\.[A-Za-z0-9_-]{20,}", false),
            (r"(?:\b|_)whsec_[A-Za-z0-9+/=_-]{16,}", false),
            (r"(?:\b|_)byok-[0-9a-fA-F]{32,}", false),
        ]
        .into_iter()
        .map(|(pattern, needs_digit)| Shape {
            pattern: Regex::new(pattern).expect("token pattern"),
            needs_digit,
        })
        .collect()
    })
}

/// How many lines below a key's heading its body is looked for.
const NEAR_LINES: usize = 10;

/// Where a private key without its end line starts: a heading with a key's body or its headers
/// right after it (past line breaks, quotes, comment signs), or with a long base64 run within the
/// next lines, whatever stands between. Source code that merely names the heading has neither.
fn unfinished_key(text: &str) -> Option<usize> {
    static PATTERNS: OnceLock<[Regex; 3]> = OnceLock::new();
    let [heading, right_after, long_run] = PATTERNS.get_or_init(|| {
        [
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----",
            r#"\A(?:\s|\\[nrt]|["'`,+\\#>|*/])*(?:[A-Za-z0-9+/=]{16}|(?:Proc-Type|DEK-Info|Version|Comment|Hash|Charset)\s*:)"#,
            r"[A-Za-z0-9+/=]{40,}",
        ]
        .map(|pattern| Regex::new(pattern).expect("key pattern"))
    });
    // A rule (`=====`), a path or a hex digest can be as long, but does not mix all three.
    let is_base64 = |run: &str| {
        run.bytes().any(|b| b.is_ascii_uppercase())
            && run.bytes().any(|b| b.is_ascii_lowercase())
            && run.bytes().any(|b| b.is_ascii_digit())
    };
    let has_key = |rest: &str| {
        let near: usize = rest.split_inclusive('\n').take(NEAR_LINES + 1).map(str::len).sum();
        right_after.is_match(rest) || long_run.find_iter(&rest[..near]).any(|run| is_base64(run.as_str()))
    };
    heading.find_iter(text).find(|h| has_key(&text[h.end()..])).map(|h| h.start())
}

/// [`MARKER`] in place of `hidden`, followed by its line breaks.
fn mark(hidden: &str) -> String {
    format!("{MARKER}{}", "\n".repeat(hidden.bytes().filter(|b| *b == b'\n').count()))
}

/// `text` with every token-shaped piece replaced by [`MARKER`]. Line breaks inside a hidden piece
/// are kept, so line numbers stay those of the file.
pub fn redact_tokens(text: &str) -> Cow<'_, str> {
    let mut out = Cow::Borrowed(text);
    for shape in shapes() {
        let changed = match shape.pattern.replace_all(&out, |found: &Captures<'_>| {
            let found = &found[0];
            if shape.needs_digit && !found.bytes().any(|b| b.is_ascii_digit()) {
                return found.to_string();
            }
            mark(found)
        }) {
            Cow::Owned(changed) => changed,
            Cow::Borrowed(_) => continue,
        };
        out = Cow::Owned(changed);
    }
    if let Some(start) = unfinished_key(&out) {
        out = Cow::Owned(format!("{}{}", &out[..start], mark(&out[start..])));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_shapes_are_hidden_and_source_code_is_not() {
        let fill = |n: usize| "a1B2c3D4".repeat(8)[..n].to_string();
        for token in [
            format!("sk-proj-{}", fill(30)),
            format!("ghp_{}", fill(36)),
            format!("github_pat_{}", fill(40)),
            format!("AKIA{}", "ABCD1234EFGH5678"),
            format!("eyJ{}.{}.{}", fill(20), fill(20), fill(20)),
            format!("xoxb-{}", fill(20)),
            format!("glpat-{}", fill(20)),
            format!("sk_live_{}", fill(24)),
            format!("byok-{}", "0123456789abcdef".repeat(4)),
        ] {
            let out = redact_tokens(&format!("let k = \"{token}\";")).into_owned();
            assert_eq!(out, format!("let k = \"{MARKER}\";"), "{}", &token[..6]);
        }
        let code = "let token = read_token();\nAuthorization: Bearer <x>\npassword = \"\"\n.sk-loading-placeholder-wide {}\ntask-0123456789012345678901\n";
        assert_eq!(redact_tokens(code), code);
    }

    #[test]
    fn a_hidden_key_block_keeps_the_line_count_even_without_its_end() {
        let whole = "a\n-----BEGIN PRIVATE KEY-----\nMII\nabc\n-----END PRIVATE KEY-----\nb";
        assert_eq!(redact_tokens(whole), format!("a\n{MARKER}\n\n\n\nb"));
        let body = "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAAB";
        for cut in [
            format!("-----BEGIN OPENSSH PRIVATE KEY-----\n{body}\nabc"),
            format!("-----BEGIN PRIVATE KEY-----\\n\" +\n  \"{body}\nabc"),
            format!("-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\n{body}"),
            format!("-----BEGIN PRIVATE KEY-----\n# {body}\n#"),
        ] {
            assert_eq!(redact_tokens(&format!("a\n{cut}")), format!("a\n{MARKER}\n\n"), "{cut}");
        }
    }

    /// Whatever stands between the heading and the key's body, the body never shows.
    #[test]
    fn an_unfinished_key_is_hidden_whatever_stands_before_its_body() {
        let body = "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAAB";
        for between in [
            "\");\n  key.push(\"",
            "\";\nlet body = \"",
            "]\n[",
            "}\n{",
            " <- the heading\n",
            "\n// the body follows\n",
            "\n<!-- body --> ",
            "\n%%\n@@ ~ $ & ^ ! ?\n",
            "\n\u{ac00}\u{b098}\n",
            "\nX-Note: made by hand\nX-Other: 1\n\n",
        ] {
            let text = format!("a\n-----BEGIN PRIVATE KEY-----{between}{body}\nabc");
            let breaks = "\n".repeat(between.matches('\n').count() + 1);
            assert_eq!(redact_tokens(&text), format!("a\n{MARKER}{breaks}"), "{between:?}");
        }
    }

    /// Source code that only names the heading stays readable after it.
    #[test]
    fn a_key_heading_without_a_key_hides_nothing() {
        let code = "const A: &str = \"-----BEGIN PRIVATE KEY-----\";\nfn after() {}\nlet a_rather_long_identifier_here = 1;\n";
        assert_eq!(redact_tokens(code), code);
        let check = "if text.contains(\"-----BEGIN RSA PRIVATE KEY-----\") {\n    refuse();\n}\n";
        assert_eq!(redact_tokens(check), check);
        // Long runs that are no key: a rule, a path, a digest.
        let near = format!(
            "const A: &str = \"-----BEGIN PRIVATE KEY-----\";\n{}\n// {}\nuse crates/teamproxy/core/src/chatgpt/tools/redact/tests;\nlet sha = \"{}\";\n",
            "/".repeat(60),
            "=".repeat(60),
            "0123456789abcdef".repeat(4),
        );
        assert_eq!(redact_tokens(&near), near);
        // A key-like run far below the heading belongs to something else.
        let far = format!("{code}{}let icon = \"{}\";\n", "next();\n".repeat(20), "aB3d".repeat(20));
        assert_eq!(redact_tokens(&far), far);
    }
}
