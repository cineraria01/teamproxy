//! Keeps the two timing habits out of test code (every crate's `tests/` and each `src` file's
//! `#[cfg(test)] mod`): a fixed sleep or an ad-hoc short `timeout(Duration…)` used to order
//! events, and a port grabbed with `bind(…:0)` then released so only its number is handed on.
//! Use `teamproxy_testkit` instead (`wait_until`, `within`, `HANG_GUARD`, `NEVER_HAPPENS`,
//! `closed_port`, `ReservedPort`, `daemon_port`). A line that must stay goes in [`ALLOWED`] with
//! its reason; every entry must match exactly `count` lines, so a stale entry fails too.

use std::path::{Path, PathBuf};

/// `(path from the workspace root, text the offending line contains, how many lines, why)`.
const ALLOWED: &[(&str, &str, usize, &str)] = &[
    (
        "crates/teamproxy-server/src/upgrade_watcher.rs",
        "tokio::time::sleep(Duration::from_millis(",
        3,
        "paused-clock test: virtual sleeps step the watcher's idle sampling one tick at a time, no real time",
    ),
    (
        "crates/teamproxy-server/src/auto_update_task.rs",
        "tokio::time::sleep(SLOW_SWAP)",
        1,
        "paused-clock test: the fake swap outlasts any short guard without spending real time",
    ),
    (
        "crates/teamproxy-server/tests/audit_cursor.rs",
        "std::thread::sleep(Duration::from_secs(30))",
        1,
        "the fake cursor-agent's never-answering scenario: a lifetime cap so an unkilled child never lingers; the test ends it by deadline/kill, it orders nothing",
    ),
    (
        "crates/teamproxy-server/tests/proxy_integration.rs",
        "Step::Sleep(ms) => tokio::time::sleep(Duration::from_millis(ms)).await",
        1,
        "scripted upstream step: a lower-bound delay that outlasts a short header deadline while the idle deadline is HANG_GUARD (no race)",
    ),
    (
        "crates/teamproxy-server/tests/proxy_integration.rs",
        "tokio::time::sleep(Duration::from_millis(200)).await",
        1,
        "scene setup only (first token save parks behind the config lock); no public signal for it, and the assertion holds whichever path the save takes",
    ),
];

/// What a test-code line must not contain, with the habit it stands for.
const RULES: &[(&str, &[&str])] = &[
    ("fixed sleep (wait for the completion signal: testkit::wait_until, a channel, Notify)", &["thread::sleep(", "time::sleep("]),
    (
        "ad-hoc timeout literal (use testkit::within / HANG_GUARD, or NEVER_HAPPENS for an event that never comes)",
        &["timeout(Duration::from_", "timeout(std::time::Duration::from_"],
    ),
    (
        "port helper that releases the port (use testkit::closed_port / ReservedPort / daemon_port)",
        &["fn free_port(", "fn closed_port(", "fn unused_port(", "fn ephemeral_port_low("],
    ),
];

const INLINE_RELEASE: &str =
    "port read off a listener dropped on the same line (keep the listener, or use testkit::ReservedPort / closed_port)";

/// Extract the balanced argument slice inside `bind(…)` starting at `rest` (which starts with `bind(`).
fn bind_arg(rest: &str) -> Option<&str> {
    let after = rest.strip_prefix("bind(")?;
    let mut depth = 1usize;
    for (idx, ch) in after.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&after[..idx]);
                }
            }
            _ => {}
        }
    }
    None
}

/// True when the `bind(…)` argument requests ephemeral port `0` — whether via `":0"` string,
/// tuple `("127.0.0.1", 0)`, or `SocketAddr::from/new(…, 0)`.
fn binds_ephemeral_zero_port(arg: &str) -> bool {
    let compact: String = arg.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    compact.contains(":0")
        || compact.contains(",0)")
        || compact.contains(",0u16)")
        || compact.contains(",0_u16)")
        || (compact.contains("SocketAddrV6::new(") && compact.contains(",0,"))
}

/// `bind(…0)…port()` chained on one line: the listener is a temporary, so only the number
/// survives — whatever the helper around it is called.
fn releases_port_inline(line: &str) -> bool {
    let Some(at) = line.find("bind(") else { return false };
    let rest = &line[at..];
    let zero_port = bind_arg(rest).map_or_else(|| rest.contains(":0"), binds_ephemeral_zero_port);
    zero_port && rest.contains(".local_addr()") && rest.contains(".port()") && !rest.contains("= ")
}

/// [`releases_port_inline`] on the statement that starts at `lines[i]`: a `bind(` line is joined
/// with the lines after it up to the one that ends the statement (`;`), so a chain `cargo fmt`
/// split over lines reads as one.
fn releases_port_in_statement(lines: &[&str], i: usize) -> bool {
    if !lines[i].contains("bind(") {
        return false;
    }
    let mut statement = lines[i].trim_end().to_string();
    for next in lines.iter().skip(i + 1).take(8) {
        if statement.contains(';') {
            break;
        }
        statement.push_str(next.trim());
    }
    releases_port_inline(&statement)
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap().to_path_buf()
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// 1-based line numbers of test code in `text`: all of it under `tests/`, otherwise the body of
/// every `#[cfg(test)] mod … {` (brace-matched).
fn test_lines(text: &str, whole_file: bool) -> Vec<usize> {
    let lines: Vec<&str> = text.lines().collect();
    if whole_file {
        return (1..=lines.len()).collect();
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let next_is_mod = lines.get(i + 1).is_some_and(|l| {
            let t = l.trim_start();
            (t.starts_with("mod ") || t.starts_with("pub mod ") || t.starts_with("pub(crate) mod ")) && t.ends_with('{')
        });
        if lines[i].trim() == "#[cfg(test)]" && next_is_mod {
            let mut depth = 0i64;
            let mut j = i + 1;
            while j < lines.len() {
                depth += lines[j].matches('{').count() as i64 - lines[j].matches('}').count() as i64;
                out.push(j + 1);
                j += 1;
                if depth <= 0 {
                    break;
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

/// Every offending test-code line in the workspace: `(path, line number, line, rule)`.
fn violations() -> Vec<(String, usize, String, &'static str)> {
    let root = workspace_root();
    let mut files = Vec::new();
    rust_files(&root.join("crates"), &mut files);
    files.sort();
    let mut found = Vec::new();
    for path in files {
        let rel = path.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
        // The kit itself polls inside its waits and names the patterns this lint looks for.
        if rel.starts_with("crates/teamproxy-testkit/") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        for n in test_lines(&text, rel.contains("/tests/")) {
            let line = lines[n - 1];
            if line.trim_start().starts_with("//") {
                continue;
            }
            for (rule, needles) in RULES {
                if needles.iter().any(|needle| line.contains(needle)) {
                    found.push((rel.clone(), n, line.trim().to_string(), *rule));
                }
            }
            if releases_port_in_statement(&lines, n - 1) {
                found.push((rel.clone(), n, line.trim().to_string(), INLINE_RELEASE));
            }
        }
    }
    found
}

#[test]
fn test_code_waits_for_signals_and_never_releases_a_port_it_hands_on() {
    let found = violations();
    let mut problems = Vec::new();
    for (path, needle, count, why) in ALLOWED {
        let hits = found.iter().filter(|(p, _, l, _)| p == path && l.contains(needle)).count();
        if hits != *count {
            problems.push(format!("allow-list entry matches {hits} lines, not {count}: {path} `{needle}` ({why})"));
        }
    }
    for (path, n, line, rule) in &found {
        if !ALLOWED.iter().any(|(p, needle, _, _)| p == path && line.contains(needle)) {
            problems.push(format!("{path}:{n}: {rule}\n    {line}"));
        }
    }
    assert!(problems.is_empty(), "{} timing-lint problem(s):\n{}", problems.len(), problems.join("\n"));
}

/// An inline grab-and-release is caught under any helper name; a kept listener is not.
#[test]
fn an_inline_port_release_is_caught_whatever_the_helper_is_called() {
    assert!(releases_port_inline(
        r#"fn pick_port() -> u16 { TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port() }"#
    ));
    assert!(releases_port_inline(r#"let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();"#));
    assert!(!releases_port_inline(r#"let listener = TcpListener::bind("127.0.0.1:0").unwrap();"#));
    assert!(!releases_port_inline(r#"let port = listener.local_addr().unwrap().port();"#));
}

#[test]
fn tuple_and_socketaddr_inline_port_releases_are_caught() {
    assert!(releases_port_inline(
        r#"let port = TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();"#
    ));
    assert!(releases_port_inline(
        r#"let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0u16)).unwrap().local_addr().unwrap().port();"#
    ));
    assert!(releases_port_inline(
        r#"let port = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap().local_addr().unwrap().port();"#
    ));
    assert!(releases_port_inline(
        r#"let port = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap().local_addr().unwrap().port();"#
    ));
    // Kept listeners (not immediately dropped after `.port()`) are allowed.
    assert!(!releases_port_inline(
        r#"let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();"#
    ));
    assert!(!releases_port_inline(
        r#"let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();"#
    ));
}

/// The same grab-and-release split over lines (as `cargo fmt` lays out a long chain) is caught
/// at the `bind(` line; a kept listener split the same way is not.
#[test]
fn a_port_release_chain_split_over_lines_is_caught() {
    let split = [
        "        let port = std::net::TcpListener::bind(\"127.0.0.1:0\")",
        "            .unwrap()",
        "            .local_addr()",
        "            .unwrap()",
        "            .port();",
    ];
    assert!(releases_port_in_statement(&split, 0));
    let kept = ["        let listener = std::net::TcpListener::bind(\"127.0.0.1:0\")", "            .unwrap();", "        let port = listener.local_addr().unwrap().port();"];
    assert!(!releases_port_in_statement(&kept, 0));
}

/// The lint really sees test code — a `#[cfg(test)] mod` body and nothing outside it.
#[test]
fn test_regions_cover_cfg_test_modules_only() {
    let src = "fn prod() { std::thread::sleep(d); }\n#[cfg(test)]\nmod tests {\n    fn t() {\n        std::thread::sleep(d);\n    }\n}\nfn after() {}\n";
    assert_eq!(test_lines(src, false), vec![3, 4, 5, 6, 7]);
    assert_eq!(test_lines(src, true).len(), 8);
}
