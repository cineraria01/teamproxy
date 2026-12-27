//! The names of all tools, and the three read-only ones: `projects`, `read_file`, `search`.

use regex::{Regex, RegexBuilder};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::access::{open_allowed, open_tracked, relative_parts, Deny};
use super::config::{AllowedFolder, ToolsConfig};
use super::git::{tracked_files, TrackedFile};
use super::redact::{redact_tokens, MARKER};

/// Bigger files are refused (and passed over by a search).
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
pub const DEFAULT_PAGE_LINES: usize = 400;
pub const MAX_PAGE_LINES: usize = 2000;
/// A page also ends once it holds this much text.
pub const MAX_PAGE_BYTES: usize = 200 * 1024;
const MAX_LINE_CHARS: usize = 4000;
pub const DEFAULT_RESULTS: usize = 50;
pub const MAX_RESULTS: usize = 200;
pub const MAX_QUERY_CHARS: usize = 200;
const MAX_GLOB_CHARS: usize = 200;
const MATCH_TEXT_CHARS: usize = 300;
/// Text shown before the match when a long line is cut.
const MATCH_LEAD_CHARS: usize = 80;
/// A search stops looking this long before its deadline, so what it found still gets out.
const SEARCH_RESERVE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Projects,
    ReadFile,
    Search,
    TaskStart,
    TaskStatus,
    TaskCancel,
}

impl Tool {
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Projects, Self::ReadFile, Self::Search, Self::TaskStart, Self::TaskStatus, Self::TaskCancel]
            .into_iter()
            .find(|t| t.name() == name)
    }

    /// Whether it belongs to the handed-over work (`tasks/`), which has a switch of its own.
    pub fn is_task(self) -> bool {
        matches!(self, Self::TaskStart | Self::TaskStatus | Self::TaskCancel)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Projects => "projects",
            Self::ReadFile => "read_file",
            Self::Search => "search",
            Self::TaskStart => "task_start",
            Self::TaskStatus => "task_status",
            Self::TaskCancel => "task_cancel",
        }
    }
}

/// The reading tools as MCP `tools/list` describes them.
pub(super) fn catalog() -> Value {
    let read_only = json!({
        "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false
    });
    json!([
        {
            "name": Tool::Projects.name(),
            "title": "허용한 프로젝트 목록",
            "description": "List the names of the project folders the user allowed on their computer. Call this first; the other tools take one of these names.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": read_only
        },
        {
            "name": Tool::ReadFile.name(),
            "title": "파일 읽기",
            "description": format!(
                "Read a text file of a project, by lines. Only files tracked by git are available; secret files are refused. `hidden` is true when text that looks like a secret was replaced somewhere in the file (its lines may be empty here). When `next_offset` is not null there is more: call again with it as `offset`. A line over {MAX_LINE_CHARS} characters is cut (`cut_lines`)."
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "A name from `projects`." },
                    "path": { "type": "string", "description": "Path relative to the project folder, with `/`." },
                    "offset": { "type": "integer", "minimum": 1, "description": "First line to read, from 1 (default 1)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_PAGE_LINES, "description": format!("Most lines to return (default {DEFAULT_PAGE_LINES}).") }
                },
                "required": ["project", "path"],
                "additionalProperties": false
            },
            "annotations": read_only
        },
        {
            "name": Tool::Search.name(),
            "title": "파일 찾기",
            "description": "Find plain text (not a pattern, case ignored) in the files of a project tracked by git. Returns matching lines, and `paths` whose name contains the text. When `truncated` is true there may be more: narrow with `path_glob`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "A name from `projects`." },
                    "query": { "type": "string", "minLength": 1, "maxLength": MAX_QUERY_CHARS, "description": "One line of text to find." },
                    "path_glob": { "type": "string", "maxLength": MAX_GLOB_CHARS, "description": "Only these files: `*.rs` (any folder), `src/**/*.{ts,tsx}`." },
                    "max_results": { "type": "integer", "minimum": 1, "maximum": MAX_RESULTS, "description": format!("Most lines, and most paths, to return (default {DEFAULT_RESULTS}).") }
                },
                "required": ["project", "query"],
                "additionalProperties": false
            },
            "annotations": read_only
        }
    ])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    project: String,
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    project: String,
    query: String,
    path_glob: Option<String>,
    max_results: Option<usize>,
}

pub(super) fn parse_args<T: DeserializeOwned>(args: &Map<String, Value>) -> Result<T, Deny> {
    serde_json::from_value(Value::Object(args.clone())).map_err(|_| Deny::BadArguments)
}

pub(super) fn bounded(given: Option<usize>, default: usize, max: usize) -> Result<usize, Deny> {
    match given {
        None => Ok(default),
        Some(n) if (1..=max).contains(&n) => Ok(n),
        Some(_) => Err(Deny::BadArguments),
    }
}

pub(super) fn find_project<'a>(cfg: &'a ToolsConfig, name: &str) -> Result<&'a AllowedFolder, Deny> {
    cfg.folders.iter().find(|f| f.name == name).ok_or(Deny::UnknownProject)
}

/// Run `tool` for an already authorized caller. The answer is out by `deadline`.
pub(super) async fn run(
    tool: Tool,
    cfg: &ToolsConfig,
    args: &Map<String, Value>,
    deadline: Instant,
) -> Result<Value, Deny> {
    match tool {
        Tool::Projects => {
            parse_args::<NoArgs>(args)?;
            let names: Vec<_> = cfg.folders.iter().map(|f| json!({ "name": f.name })).collect();
            Ok(json!({ "projects": names }))
        }
        Tool::ReadFile => {
            let args: ReadArgs = parse_args(args)?;
            let offset = args.offset.unwrap_or(1);
            let limit = bounded(args.limit, DEFAULT_PAGE_LINES, MAX_PAGE_LINES)?;
            if offset == 0 {
                return Err(Deny::BadArguments);
            }
            // Refused by its spelling alone: git is not even asked.
            relative_parts(&args.path)?;
            let (root, tracked) = project_files(cfg, &args.project, deadline).await?;
            blocking(move || {
                let text = read_text(open_allowed(&root, &tracked, &args.path)?)?;
                let shown = redact_tokens(&text);
                let mut answer = page(&args.project, &args.path, &shown, offset, limit);
                answer["hidden"] = json!(shown != text);
                Ok(answer)
            })
            .await
        }
        Tool::Search => {
            let args: SearchArgs = parse_args(args)?;
            let max = bounded(args.max_results, DEFAULT_RESULTS, MAX_RESULTS)?;
            let query = literal(&args.query)?;
            let only = args.path_glob.as_deref().map(glob).transpose()?;
            let (root, tracked) = project_files(cfg, &args.project, deadline).await?;
            let stop_at = deadline.checked_sub(SEARCH_RESERVE).unwrap_or(deadline);
            blocking(move || {
                Ok(Search { root: &root, query: &query, only: only.as_ref(), max, stop_at }.run(&args.project, &tracked))
            })
            .await
        }
        Tool::TaskStart | Tool::TaskStatus | Tool::TaskCancel => Err(Deny::UnknownTool),
    }
}

async fn project_files(
    cfg: &ToolsConfig,
    name: &str,
    deadline: Instant,
) -> Result<(PathBuf, Vec<TrackedFile>), Deny> {
    let root = find_project(cfg, name)?.path.clone();
    let left = deadline.saturating_duration_since(Instant::now());
    let tracked = tracked_files(&root, left).await?;
    Ok((root, tracked))
}

pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Deny> + Send + 'static,
) -> Result<T, Deny> {
    tokio::task::spawn_blocking(work).await.unwrap_or(Err(Deny::Unreadable))
}

/// The whole content of an opened file as text (bytes that are not UTF-8 become `�`).
fn read_text(file: File) -> Result<String, Deny> {
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Deny::Unreadable)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(Deny::TooLarge);
    }
    if bytes.contains(&0) {
        return Err(Deny::Binary);
    }
    Ok(String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

/// Up to `max` characters of `text`, and whether something was cut.
fn cut_chars(text: &str, max: usize) -> (&str, bool) {
    match text.char_indices().nth(max) {
        Some((at, _)) => (&text[..at], true),
        None => (text, false),
    }
}

pub(super) fn page(project: &str, path: &str, text: &str, offset: usize, limit: usize) -> Value {
    let total = text.lines().count();
    let mut out = String::new();
    let mut taken = 0;
    let mut cut_lines = Vec::new();
    for (i, line) in text.lines().enumerate().skip(offset - 1).take(limit) {
        let (line, cut) = cut_chars(line, MAX_LINE_CHARS);
        if taken > 0 && out.len() + line.len() >= MAX_PAGE_BYTES {
            break;
        }
        if cut {
            cut_lines.push(i + 1);
        }
        out.push_str(line);
        out.push('\n');
        taken += 1;
    }
    let next = offset.saturating_add(taken);
    let more = taken > 0 && next <= total;
    json!({
        "project": project,
        "path": path,
        "text": out,
        "offset": offset,
        "lines": taken,
        "total_lines": total,
        "truncated": more || !cut_lines.is_empty(),
        "next_offset": more.then_some(next),
        "cut_lines": cut_lines,
    })
}

fn literal(query: &str) -> Result<Regex, Deny> {
    if query.trim().is_empty()
        || query.chars().count() > MAX_QUERY_CHARS
        || query.chars().any(|c| matches!(c, '\n' | '\r' | '\0'))
    {
        return Err(Deny::BadArguments);
    }
    RegexBuilder::new(&regex::escape(query))
        .case_insensitive(true)
        .build()
        .map_err(|_| Deny::BadArguments)
}

/// `*` and `?` stay inside one name, `**` crosses folders, `{a,b}` is either. Without a `/` the
/// pattern is matched against the file name in any folder.
fn glob(pattern: &str) -> Result<Regex, Deny> {
    if pattern.is_empty() || pattern.chars().count() > MAX_GLOB_CHARS {
        return Err(Deny::BadArguments);
    }
    let mut re = String::from(if pattern.contains('/') { "^" } else { "^(?:.*/)?" });
    let mut rest = pattern;
    let mut depth = 0usize;
    while let Some(c) = rest.chars().next() {
        let (piece, used) = match c {
            '*' if rest.starts_with("**/") => ("(?:.*/)?".to_string(), 3),
            '*' if rest.starts_with("**") => (".*".to_string(), 2),
            '*' => ("[^/]*".to_string(), 1),
            '?' => ("[^/]".to_string(), 1),
            '{' => {
                depth += 1;
                ("(?:".to_string(), 1)
            }
            '}' if depth > 0 => {
                depth -= 1;
                (")".to_string(), 1)
            }
            ',' if depth > 0 => ("|".to_string(), 1),
            other => (regex::escape(&other.to_string()), other.len_utf8()),
        };
        re.push_str(&piece);
        rest = &rest[used..];
    }
    re.push('$');
    Regex::new(&re).map_err(|_| Deny::BadArguments)
}

struct Search<'a> {
    root: &'a Path,
    query: &'a Regex,
    only: Option<&'a Regex>,
    max: usize,
    stop_at: Instant,
}

impl Search<'_> {
    fn run(&self, project: &str, tracked: &[TrackedFile]) -> Value {
        let (mut matches, mut paths) = (Vec::new(), Vec::new());
        let (mut searched, mut skipped) = (0usize, 0usize);
        let mut stopped = None;
        for file in tracked.iter().filter(|f| self.only.is_none_or(|g| g.is_match(&f.path))) {
            if Instant::now() >= self.stop_at {
                stopped = Some("time");
                break;
            }
            // Refused files are not named, only counted.
            let Ok(opened) = open_tracked(self.root, file) else {
                skipped += 1;
                continue;
            };
            if self.query.is_match(&file.path) {
                if paths.len() == self.max {
                    stopped = Some("max_results");
                } else {
                    paths.push(file.path.clone());
                }
            }
            let Ok(text) = read_text(opened) else {
                skipped += 1;
                continue;
            };
            searched += 1;
            if self.query.is_match(&text) && !self.add_lines(&file.path, &text, &mut matches) {
                stopped = Some("max_results");
                break;
            }
        }
        json!({
            "project": project,
            "matches": matches,
            "paths": paths,
            "truncated": stopped.is_some(),
            "truncated_by": stopped,
            "files_searched": searched,
            "files_skipped": skipped,
        })
    }

    /// Add the matching lines of one file; `false` when there was no room for all of them. The
    /// text is looked through as it would be shown, so a hidden token cannot be guessed by
    /// searching for it.
    fn add_lines(&self, path: &str, text: &str, matches: &mut Vec<Value>) -> bool {
        for (i, line) in redact_tokens(text).lines().enumerate() {
            let Some(found) = self.query.find(line) else {
                continue;
            };
            if matches.len() == self.max {
                return false;
            }
            let from = if cut_chars(line, MATCH_TEXT_CHARS).1 {
                line[..found.start()]
                    .char_indices()
                    .rev()
                    .nth(MATCH_LEAD_CHARS)
                    .map_or(0, |(at, _)| at)
            } else {
                0
            };
            let (shown, cut) = cut_chars(&line[from..], MATCH_TEXT_CHARS);
            matches.push(json!({
                "path": path,
                "line": i + 1,
                "text": shown,
                "cut": cut || from > 0,
                "hidden": line.contains(MARKER),
            }));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_glob_matches_names_anywhere_or_whole_paths() {
        let hits = |pattern: &str, path: &str| glob(pattern).unwrap().is_match(path);
        assert!(hits("*.rs", "a.rs") && hits("*.rs", "src/deep/a.rs") && !hits("*.rs", "a.rs.bak"));
        assert!(hits("src/**/*.{ts,tsx}", "src/a.ts") && hits("src/**/*.{ts,tsx}", "src/x/y/a.tsx"));
        assert!(!hits("src/*.ts", "src/x/a.ts") && !hits("src/*.ts", "lib/src/a.ts"));
        assert!(hits("a?c.md", "abc.md") && hits("[x].md", "[x].md") && hits("a,b", "a,b"));
        assert!(glob("a{b").is_err() && glob("").is_err());
    }

    #[test]
    fn pages_join_up_to_the_whole_file_and_say_when_they_are_cut() {
        let text: String = (1..=5).map(|n| format!("line {n}\n")).collect();
        let first = page("p", "f", &text, 1, 2);
        assert_eq!(first["truncated"], true);
        assert_eq!(first["next_offset"], 3);
        assert_eq!(first["total_lines"], 5);
        let last = page("p", "f", &text, 5, 2);
        assert_eq!(last["truncated"], false);
        assert_eq!(last["next_offset"], Value::Null);
        assert_eq!(last["text"], "line 5\n");
        assert_eq!(page("p", "f", &text, 9, 2)["lines"], 0);

        // A very long line is cut and named.
        let long = format!("{}\nshort\n", "가".repeat(MAX_LINE_CHARS + 1));
        let cut = page("p", "f", &long, 1, 10);
        assert_eq!(cut["truncated"], true);
        assert_eq!(cut["cut_lines"], json!([1]));
        assert_eq!(cut["lines"], 2);

        // A page also ends by size, never beyond the bound.
        let wide = format!("{}\n", "x".repeat(3000)).repeat(100);
        let by_size = page("p", "f", &wide, 1, 100);
        assert!(by_size["text"].as_str().unwrap().len() <= MAX_PAGE_BYTES);
        assert_eq!(by_size["truncated"], true);
        assert_eq!(by_size["next_offset"].as_u64().unwrap(), by_size["lines"].as_u64().unwrap() + 1);
    }

    #[test]
    fn a_match_far_into_a_long_line_is_shown_with_its_surroundings() {
        let line = format!("{}NEEDLE{}", "가".repeat(1000), "나".repeat(1000));
        let query = literal("needle").unwrap();
        let search = Search { root: Path::new("/"), query: &query, only: None, max: 5, stop_at: Instant::now() };
        let mut matches = Vec::new();
        assert!(search.add_lines("f", &line, &mut matches));
        let shown = matches[0]["text"].as_str().unwrap();
        assert!(shown.contains("NEEDLE") && shown.chars().count() == MATCH_TEXT_CHARS, "{shown}");
        assert_eq!(matches[0]["cut"], true);
    }
}
