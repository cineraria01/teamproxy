//! Pure-Rust statusline renderer for all 5 pools (Claude Code, Codex, Agy, Grok, Cursor)
//! plus the Codex line-delimited stdio MCP status-line provider (`teamproxy statusline --mcp`).

use http::Method;
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use teamproxy_core::account_manager::threshold_consistent_pct;
use teamproxy_core::app_json::claude_session_window;
use teamproxy_core::config::{
    load_config, now_ms, read_server_state, PoolKind, TeamProxyConfig, DEFAULT_SWITCH_THRESHOLD,
};
use teamproxy_core::tls::build_http_client;
use teamproxy_server::lifecycle::verified_local_server;
use teamproxy_server::remote::{account_state, remote_call_with_timeout};

pub const MCP_RESOURCE_URI: &str = "ui://teamproxy/footer";
pub const CODEX_SNAPSHOT_KEY: &str = "com.openai/codex-statusline-state";

/// Printable ASCII only; replaces control sequences and non-ASCII with `?`.
pub fn ascii_name(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            let cp = ch as u32;
            if (32..127).contains(&cp) {
                ch
            } else {
                '?'
            }
        })
        .collect()
}

/// Extract bracketed `[label]` when present, else trimmed name.
pub fn display_account_name(value: &str) -> String {
    let clean = value.trim();
    if let (Some(s), Some(e)) = (clean.find('['), clean.find(']')) {
        if e > s + 1 {
            let inner = clean[s + 1..e].trim();
            if !inner.is_empty() {
                return format!("[{inner}]");
            }
        }
    }
    clean.to_string()
}

/// Cut `s` to `width` visible columns. ANSI CSI sequences (`ESC [ … final`) take no width and
/// are never split; when the cut drops text after a style was opened, a reset (`ESC[0m`) is
/// appended so the colour cannot bleed into the next line.
pub fn truncate_ansi_visible(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(s.len().min(width.saturating_mul(4).saturating_add(8)));
    let mut visible = 0usize;
    let mut saw_escape = false;
    let mut truncated = false;
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        // At the boundary, stop before copying anything more — a style opened past the last
        // visible column would only be closed again by the reset below.
        if visible >= width {
            truncated = true;
            break;
        }
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            // Copy the whole CSI sequence: ESC '[' params… final byte (0x40..=0x7E).
            out.push(ch);
            out.push(chars.next().unwrap_or('['));
            for c in chars.by_ref() {
                out.push(c);
                if ('\x40'..='\x7e').contains(&c) {
                    break;
                }
            }
            saw_escape = true;
            continue;
        }
        out.push(ch);
        visible += 1;
    }
    if truncated && saw_escape && !out.ends_with("\x1b[0m") {
        out.push_str("\x1b[0m");
    }
    out
}

/// Every state [`account_state`] can produce; a payload that already carries one of these
/// (the remote `/teamproxy/status` schema) is shown as-is.
const ROW_STATES: [&str; 8] = ["off", "error", "wait", "cool", "busy", "limit", "back", "ready"];

/// The row state: the server-computed `state` when the payload has it, else derived locally.
fn row_state(acct: &Value, now: i64) -> &'static str {
    acct.get("state")
        .and_then(|v| v.as_str())
        .and_then(|s| ROW_STATES.iter().find(|k| **k == s).copied())
        .unwrap_or_else(|| account_state(acct, now))
}

fn iso_to_ms(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => chrono::DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|dt| dt.timestamp_millis()),
        _ => None,
    }
}

/// A remote `{pct, resetsAt}` gauge as the local `(utilization, reset_ms)` pair.
fn remote_gauge(g: Option<&Value>) -> Option<(f64, Option<i64>)> {
    let g = g?.as_object()?;
    let pct = g.get("pct")?.as_f64()?;
    Some((pct / 100.0, iso_to_ms(g.get("resetsAt"))))
}

/// Whether an account entry uses the remote `/teamproxy/status` schema (`tag`, `state`,
/// `session`/`weekly` gauges) rather than the local snapshot (`planType`, `status`, `quota`).
fn is_remote_account(a: &Value) -> bool {
    a.get("quota").is_none()
        && ["state", "tag", "session", "weekly"]
            .iter()
            .any(|k| a.get(*k).is_some())
}

fn remote_account_to_local(a: &Map<String, Value>) -> Value {
    let mut o = a.clone();
    let state = a.get("state").and_then(|v| v.as_str());
    if !o.contains_key("planType") {
        o.insert("planType".into(), a.get("tag").cloned().unwrap_or(Value::Null));
    }
    if !o.contains_key("status") {
        o.insert(
            "status".into(),
            json!(if state == Some("error") { "error" } else { "active" }),
        );
    }
    if !o.contains_key("inflight") {
        o.insert("inflight".into(), json!(u64::from(state == Some("busy"))));
    }
    let mut q = Map::new();
    if let Some((u, r)) = remote_gauge(a.get("session")) {
        q.insert("unified5h".into(), json!(u));
        q.insert("unified5hReset".into(), json!(r));
    }
    if let Some((u, r)) = remote_gauge(a.get("weekly")) {
        q.insert("unified7d".into(), json!(u));
        q.insert("unified7dReset".into(), json!(r));
    }
    if let Some(sws) = a.get("fiveHourWindow").and_then(|v| v.as_bool()) {
        q.insert("sessionWindowStated".into(), json!(sws));
    }
    if let Some((u, r)) = remote_gauge(a.get("thirdParty")) {
        q.insert(
            "agyGroups".into(),
            json!({ "3p": { "weekly": { "utilization": u, "reset": r } } }),
        );
    }
    if let Some(credit) = a.get("gatewayCredit").filter(|v| !v.is_null()) {
        q.insert("gatewayCredit".into(), credit.clone());
    }
    o.insert("quota".into(), Value::Object(q));
    Value::Object(o)
}

/// The status payload in the shape the renderers read. The local `/teamclaude/status` snapshot
/// passes through untouched; the remote `/teamproxy/status` schema (`tag`, `active`, `state`,
/// `errorReason`, `session`/`weekly` `{pct, resetsAt}`, `fiveHourWindow`, `thirdParty`,
/// `gatewayCredit`) is mapped onto it, so remote rows keep their real state (an `error` account
/// is not shown as `limit`) and their gauges. Idempotent.
pub fn normalize_status_for_render(data: &Value) -> Cow<'_, Value> {
    let Some(accounts) = data.get("accounts").and_then(|v| v.as_array()) else {
        return Cow::Borrowed(data);
    };
    if !accounts.iter().any(is_remote_account) {
        return Cow::Borrowed(data);
    }
    let mut out = data.clone();
    let mut current: Option<String> = None;
    if let Some(arr) = out.get_mut("accounts").and_then(|v| v.as_array_mut()) {
        for acct in arr.iter_mut() {
            if !is_remote_account(acct) {
                continue;
            }
            if let Some(obj) = acct.as_object() {
                if current.is_none() && obj.get("active").and_then(|v| v.as_bool()) == Some(true) {
                    current = obj.get("name").and_then(|v| v.as_str()).map(str::to_string);
                }
                *acct = remote_account_to_local(obj);
            }
        }
    }
    if let Some(obj) = out.as_object_mut() {
        if obj.get("currentAccount").is_none_or(|v| v.is_null()) {
            if let Some(c) = current {
                obj.insert("currentAccount".into(), json!(c));
            }
        }
    }
    Cow::Owned(out)
}

/// Whether this row has a 5h window to show. Claude accounts have one only while the server
/// reports a live reading; every other pool's cell is always there (`-` until measured).
fn has_5h_window(acct: &Value, pool: PoolKind, now: i64) -> bool {
    pool != PoolKind::Anthropic || acct.get("quota").is_some_and(|q| claude_session_window(q, now))
}

/// `$used/$limit` (or `$used`) for a Gateway account's credit, empty when unknown.
fn gateway_credit_text(q: &Value) -> String {
    let Some(c) = q.get("gatewayCredit") else {
        return String::new();
    };
    let limit = c.get("limit").and_then(|v| v.as_f64());
    let usage = c.get("usage").and_then(|v| v.as_f64()).or_else(|| {
        let rem = c.get("limitRemaining").and_then(|v| v.as_f64())?;
        Some(limit? - rem)
    });
    match (usage, limit) {
        (Some(u), Some(l)) => format!("${u:.2}/${l:.2}"),
        (Some(u), None) => format!("${u:.2}"),
        (None, Some(l)) => format!("-/${l:.2}"),
        (None, None) => String::new(),
    }
}

fn until_short(reset_ms: Option<i64>, now: i64) -> String {
    let Some(r) = reset_ms else {
        return String::new();
    };
    let secs = (r - now) / 1000;
    if secs <= 0 {
        return "now".to_string();
    }
    let mut mins = secs / 60;
    if mins == 0 {
        return "<1m".to_string();
    }
    let days = mins / 1440;
    mins %= 1440;
    let hours = mins / 60;
    mins %= 60;
    if days > 0 {
        format!("{days}d{hours}h")
    } else if hours > 0 {
        format!("{hours}h{mins}m")
    } else {
        format!("{mins}m")
    }
}

fn center(s: &str, width: usize) -> String {
    let len = s.chars().count();
    if len >= width {
        return s.chars().take(width).collect();
    }
    let margin = width - len;
    let left = margin / 2 + (margin & width & 1);
    let right = margin - left;
    format!("{}{}{}", " ".repeat(left), s, " ".repeat(right))
}

fn ljust(s: &str, width: usize) -> String {
    let clipped: String = s.chars().take(width).collect();
    let len = clipped.chars().count();
    format!("{clipped}{}", " ".repeat(width.saturating_sub(len)))
}

fn render_bar(
    util: Option<f64>,
    reset_ms: Option<i64>,
    now: i64,
    width: usize,
    color: bool,
    switch_threshold: f64,
) -> String {
    let Some(val) = util.filter(|v| v.is_finite()) else {
        let text = center("-", width);
        return if color {
            format!("\x1b[100;37m{text}\x1b[0m")
        } else {
            format!("[{text}]")
        };
    };
    let ratio = val.clamp(0.0, 1.0);
    let pct_str = format!("{}%", threshold_consistent_pct(ratio, switch_threshold));
    let rem = until_short(reset_ms, now);
    let full_label = if rem.is_empty() {
        pct_str.clone()
    } else {
        format!("{pct_str} {rem}")
    };
    let chosen = if full_label.len() <= width {
        full_label
    } else {
        pct_str
    };
    let text = center(&chosen, width);
    if !color {
        return format!("[{text}]");
    }
    let filled = (ratio * width as f64).round() as usize;
    let filled = filled.min(text.len());
    let bg = if ratio < 0.7 {
        42
    } else if ratio < 0.9 {
        43
    } else {
        41
    };
    format!(
        "\x1b[{bg};97m{}\x1b[0m\x1b[100;37m{}\x1b[0m",
        &text[..filled],
        &text[filled..]
    )
}

fn display_bucket(acct: &Value) -> u8 {
    if acct.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
        return 2;
    }
    if acct.get("usable").and_then(|v| v.as_bool()) == Some(false)
        || acct.get("status").and_then(|v| v.as_str()) == Some("error")
    {
        return 1;
    }
    0
}

fn sorted_accounts(accounts: &[Value]) -> Vec<(usize, &Value)> {
    let mut rows: Vec<(usize, &Value)> = accounts
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let n = a
                .get("n")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize)
                .unwrap_or(i + 1);
            (n, a)
        })
        .collect();
    let has_order = !rows.is_empty() && rows.iter().all(|(_, a)| a.get("order").and_then(|v| v.as_u64()).is_some());
    rows.sort_by(|(na, a), (nb, b)| {
        let ba = display_bucket(a);
        let bb = display_bucket(b);
        if ba != bb {
            return ba.cmp(&bb);
        }
        if has_order {
            let oa = a.get("order").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
            let ob = b.get("order").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
            oa.cmp(&ob).then_with(|| na.cmp(nb))
        } else {
            na.cmp(nb)
        }
    });
    rows
}

/// Render a full multi-row status table for any of the 5 pools.
pub fn render_pool_table(data: &Value, pool: PoolKind, width: usize, color: bool, now: i64) -> Vec<String> {
    let normalized = normalize_status_for_render(data);
    let data = normalized.as_ref();
    let empty = Vec::new();
    let accounts = data
        .get("accounts")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty);
    let switch_threshold_opt = data
        .get("switchThreshold")
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v > 0.0 && *v <= 1.0);
    let switch_threshold = switch_threshold_opt.unwrap_or(DEFAULT_SWITCH_THRESHOLD);
    let threshold = switch_threshold_opt
        .map(|v| format!("{}%", (v * 100.0).round() as i64))
        .unwrap_or_else(|| "-".to_string());
    let legend = match pool {
        PoolKind::Agy => " | 5h 7d Gemini, 3p Claude/GPT",
        PoolKind::Grok => " | RL rate limit",
        PoolKind::Cursor => " | Use included usage",
        PoolKind::Gateway => " | Credit usage",
        _ => "",
    };
    let header = format!(
        "{} | {} accounts | switch {}{} | > selected, * busy",
        pool.display_title(),
        accounts.len(),
        threshold,
        legend
    );
    let mut rows = vec![if color {
        format!("\x1b[1;36m{}\x1b[0m", header.chars().take(width).collect::<String>())
    } else {
        header.chars().take(width).collect()
    }];
    if accounts.is_empty() {
        rows.push(format!("No accounts. Run: {} login", pool.cli_name()));
        return rows;
    }

    let narrow = width < 95;
    let name_w: usize = if narrow { 9 } else { 15 };
    let plan_w: usize = if narrow { 4 } else { 7 };
    let state_w: usize = if narrow { 8 } else { 10 };
    let bar_w: usize = if narrow { 6 } else { 13 };
    let current_name = data.get("currentAccount").and_then(|v| v.as_str());
    let manual_name = data
        .get("manualAccount")
        .and_then(|m| m.get("name"))
        .and_then(|v| v.as_str());

    // No 5h column when no Claude account has a 5h window now.
    let show_5h = accounts.iter().any(|a| has_5h_window(a, pool, now));

    for (n, acct) in sorted_accounts(accounts) {
        let q = acct.get("quota").unwrap_or(&Value::Null);
        let state = row_state(acct, now);
        let busy = acct.get("inflight").and_then(|v| v.as_u64()).unwrap_or(0) > 0;
        let name_raw = acct.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let is_cur = current_name.is_some() && current_name == Some(name_raw);
        let marker = if busy {
            '*'
        } else if is_cur && matches!(state, "ready" | "back") {
            '>'
        } else {
            ' '
        };
        let shown_name = display_account_name(name_raw);
        let badge = acct
            .get("rank")
            .and_then(|v| v.as_u64())
            .map(|r| format!(" #{r}"))
            .unwrap_or_default();
        let label = format!(
            "{}{}",
            ascii_name(&format!("{n}.{shown_name}"))
                .chars()
                .take(name_w.saturating_sub(badge.len()))
                .collect::<String>(),
            badge
        );
        let plan = ascii_name(acct.get("planType").and_then(|v| v.as_str()).unwrap_or("-"));
        let u5 = q.get("unified5h").and_then(|v| v.as_f64());
        let r5 = q.get("unified5hReset").and_then(|v| v.as_i64());
        let u7 = q.get("unified7d").and_then(|v| v.as_f64());
        let r7 = q.get("unified7dReset").and_then(|v| v.as_i64());

        let mut line = format!(
            "{marker} {} {} {}",
            ljust(&label, name_w),
            ljust(&plan, plan_w),
            ljust(state, state_w)
        );
        match pool {
            PoolKind::Grok => {
                line.push_str(&format!(
                    " RL {}",
                    render_bar(u5, r5, now, bar_w, color, switch_threshold)
                ));
            }
            PoolKind::Cursor => {
                line.push_str(&format!(
                    " Use {}",
                    render_bar(u5, r5, now, bar_w, color, switch_threshold)
                ));
            }
            // Gateway keys have one credit window: its utilization is reported as `unified7d`.
            PoolKind::Gateway => {
                line.push_str(&format!(
                    " Credit {}",
                    render_bar(u7, r7, now, bar_w, color, switch_threshold)
                ));
                let credit = gateway_credit_text(q);
                if !credit.is_empty() {
                    line.push(' ');
                    line.push_str(&credit);
                }
            }
            PoolKind::Agy => {
                line.push_str(&format!(
                    " 5h {} 7d {}",
                    render_bar(u5, r5, now, bar_w, color, switch_threshold),
                    render_bar(u7, r7, now, bar_w, color, switch_threshold)
                ));
                let g3 = q.get("agyGroups").and_then(|g| g.get("3p"));
                let (u3, r3) = g3
                    .and_then(|g| {
                        let fh = g.get("fiveHour");
                        let wk = g.get("weekly");
                        [fh, wk]
                            .into_iter()
                            .flatten()
                            .filter_map(|w| {
                                Some((
                                    w.get("utilization")?.as_f64()?,
                                    w.get("reset").and_then(|v| v.as_i64()),
                                ))
                            })
                            .max_by(|x, y| x.0.partial_cmp(&y.0).unwrap_or(std::cmp::Ordering::Equal))
                    })
                    .map(|(u, r)| (Some(u), r))
                    .unwrap_or((None, None));
                line.push_str(&format!(
                    " 3p {}",
                    render_bar(u3, r3, now, bar_w, color, switch_threshold)
                ));
            }
            _ => {
                if show_5h {
                    if !has_5h_window(acct, pool, now) {
                        // Same visible width as a bar: coloured bars have no brackets.
                        let cell_w = if color { bar_w } else { bar_w + 2 };
                        line.push_str(&format!(" 5h {}", center("none", cell_w)));
                    } else {
                        line.push_str(&format!(
                            " 5h {}",
                            render_bar(u5, r5, now, bar_w, color, switch_threshold)
                        ));
                    }
                }
                line.push_str(&format!(
                    " 7d {}",
                    render_bar(u7, r7, now, bar_w, color, switch_threshold)
                ));
            }
        }
        // Every concurrency slot taken (the server's `saturated` verdict): a new request waits or
        // goes elsewhere even though the quota bars look fine. ASCII like the rest of the row
        // (status lines measure width in chars).
        if acct.get("saturated").and_then(|v| v.as_bool()) == Some(true) {
            let used = acct.get("inflight").and_then(|v| v.as_u64()).unwrap_or(0);
            let max = acct.get("maxConcurrent").and_then(|v| v.as_u64()).unwrap_or(used);
            line.push_str(&format!(" full {used}/{max}"));
        }
        if manual_name.is_some() && manual_name == Some(name_raw) {
            line.push_str(" manual");
        }
        rows.push(line);
    }
    rows
}

/// Fit the pool status table into `(max_lines, width)` — uses full table when it fits, else compact side-by-side layout.
pub fn fit_pool(
    data: &Value,
    pool: PoolKind,
    max_lines: usize,
    width: usize,
    color: bool,
    lead: Option<&str>,
    now: i64,
) -> Vec<String> {
    if max_lines == 0 || width == 0 {
        return Vec::new();
    }
    let normalized = normalize_status_for_render(data);
    let data = normalized.as_ref();
    let full = render_pool_table(data, pool, width, color, now);
    let lead_lines = usize::from(lead.is_some());
    if full.len() + lead_lines <= max_lines {
        let mut out = Vec::new();
        if let Some(l) = lead {
            out.push(truncate_ansi_visible(l, width));
        }
        // Colored rows carry escape sequences: cut by visible width, never inside an escape.
        out.extend(full.iter().map(|s| truncate_ansi_visible(s, width)));
        return out;
    }

    let empty = Vec::new();
    let accounts = data
        .get("accounts")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty);
    let head = format!("{} {}", pool.display_title(), accounts.len());
    let first_line = match lead {
        Some(l) if !l.is_empty() => format!("{l} | {head}"),
        _ => head,
    };
    let mut lines = vec![truncate_ansi_visible(&first_line, width)];

    let switch_threshold = data
        .get("switchThreshold")
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v > 0.0 && *v <= 1.0)
        .unwrap_or(DEFAULT_SWITCH_THRESHOLD);
    let current_name = data.get("currentAccount").and_then(|v| v.as_str());
    let manual_name = data
        .get("manualAccount")
        .and_then(|m| m.get("name"))
        .and_then(|v| v.as_str());
    let show_5h = accounts.iter().any(|a| has_5h_window(a, pool, now));
    let cells: Vec<String> = sorted_accounts(accounts)
        .into_iter()
        .map(|(n, acct)| {
            let q = acct.get("quota").unwrap_or(&Value::Null);
            let state = row_state(acct, now);
            let busy = acct.get("inflight").and_then(|v| v.as_u64()).unwrap_or(0) > 0;
            let name_raw = acct.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let marker = if busy {
                "*"
            } else if current_name == Some(name_raw) && matches!(state, "ready" | "back") {
                ">"
            } else {
                ""
            };
            let state_tag = if matches!(state, "ready" | "busy" | "back") {
                String::new()
            } else {
                format!(" {state}")
            };
            let pct_fmt = |v: Option<f64>| {
                v.filter(|x| x.is_finite())
                    .map(|x| format!("{}", threshold_consistent_pct(x, switch_threshold)))
                    .unwrap_or_else(|| "-".to_string())
            };
            let bars = match pool {
                PoolKind::Grok => format!("RL{}", pct_fmt(q.get("unified5h").and_then(|v| v.as_f64()))),
                PoolKind::Cursor => format!("Use{}", pct_fmt(q.get("unified5h").and_then(|v| v.as_f64()))),
                PoolKind::Gateway => format!("Cr{}", pct_fmt(q.get("unified7d").and_then(|v| v.as_f64()))),
                _ => {
                    let five = if !show_5h {
                        String::new()
                    } else if has_5h_window(acct, pool, now) {
                        format!("5h{} ", pct_fmt(q.get("unified5h").and_then(|v| v.as_f64())))
                    } else {
                        "5hnone ".to_string()
                    };
                    format!("{five}7d{}", pct_fmt(q.get("unified7d").and_then(|v| v.as_f64())))
                }
            };
            let manual_tag = if manual_name == Some(name_raw) {
                " manual"
            } else {
                ""
            };
            let short_name: String = ascii_name(&display_account_name(name_raw))
                .chars()
                .take(12)
                .collect();
            format!("{marker}{n}.{short_name}{state_tag} {bars}{manual_tag}")
        })
        .collect();

    let mut idx = 0usize;
    while lines.len() < max_lines && idx < cells.len() {
        let mut row_items = vec![cells[idx].clone()];
        idx += 1;
        while idx < cells.len() {
            let candidate = format!("{} | {}", row_items.join(" | "), cells[idx]);
            if candidate.chars().count() <= width {
                row_items.push(cells[idx].clone());
                idx += 1;
            } else {
                break;
            }
        }
        lines.push(truncate_ansi_visible(&row_items.join(" | "), width));
    }
    if idx < cells.len() && lines.len() > 1 {
        let mut left = cells.len() - idx;
        let Some(last) = lines.last_mut() else {
            return lines;
        };
        let mut parts: Vec<String> = last.split(" | ").map(str::to_string).collect();
        while parts.len() > 1 && format!("{} +{left}", parts.join(" | ")).chars().count() > width {
            parts.pop();
            left += 1;
        }
        *last = truncate_ansi_visible(&format!("{} +{left}", parts.join(" | ")), width);
    }
    lines
}

/// Format Codex's own first status-line lead (`model effort | Fast | ctx N% left`).
pub fn codex_model_line(snapshot: Option<&Value>) -> String {
    let Some(snap) = snapshot.and_then(|v| v.as_object()) else {
        return String::new();
    };
    let thread = snap.get("thread").and_then(|v| v.as_object());
    let model = thread.and_then(|t| t.get("model")).and_then(|v| v.as_object());
    let model_name = model
        .and_then(|m| m.get("display_name").or_else(|| m.get("id")))
        .and_then(|v| v.as_str())
        .map(ascii_name)
        .unwrap_or_default();
    let effort = model
        .and_then(|m| m.get("reasoning_effort").or_else(|| m.get("effort")))
        .or_else(|| thread.and_then(|t| t.get("reasoning_effort")))
        .and_then(|v| v.as_str())
        .map(ascii_name)
        .unwrap_or_default();
    let mut parts = Vec::new();
    let head = [model_name.trim(), effort.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if !head.is_empty() {
        parts.push(head);
    }
    let tier = model
        .and_then(|m| m.get("service_tier"))
        .or_else(|| thread.and_then(|t| t.get("service_tier")))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if tier.eq_ignore_ascii_case("fast") || tier.eq_ignore_ascii_case("priority") {
        parts.push("Fast".to_string());
    }
    if let Some(ctx) = thread
        .and_then(|t| t.get("usage"))
        .and_then(|u| u.get("context"))
        .and_then(|c| c.as_object())
    {
        let left = ctx
            .get("percent_remaining")
            .or_else(|| ctx.get("remaining_percent"))
            .or_else(|| ctx.get("percent_left"))
            .or_else(|| ctx.get("remaining_percentage"))
            .and_then(|v| v.as_f64())
            .map(|v| v.round() as i64)
            .or_else(|| {
                ctx.get("percent_used")
                    .or_else(|| ctx.get("used_percent"))
                    .and_then(|v| v.as_f64())
                    .map(|v| (100.0 - v).round() as i64)
            });
        if let Some(pct) = left {
            parts.push(format!("ctx {}% left", pct.clamp(0, 100)));
        }
    }
    parts.join(" | ")
}

/// Handle a single JSON-RPC 2.0 line for Codex's `--mcp` statusline server.
pub fn handle_mcp_line(line: &str, width: usize, cached_status: Option<&Value>) -> Option<Value> {
    let msg: Value = serde_json::from_str(line).ok()?;
    let obj = msg.as_object()?;
    let id = obj.get("id")?.clone();
    if !(id.is_string() || id.is_number()) {
        return None;
    }
    let method = obj.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = obj.get("params");

    let result = match method {
        "initialize" => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {
                "tools": {},
                "resources": { "subscribe": true, "listChanged": true }
            },
            "serverInfo": { "name": "teamproxy-statusline", "version": "2" }
        }),
        "ping" | "resources/subscribe" | "resources/unsubscribe" => json!({}),
        "tools/list" => json!({
            "tools": [{
                "name": "statusline",
                "title": "TeamProxy",
                "description": "TeamCodex account table for the Codex status line.",
                "inputSchema": { "type": "object", "properties": {} },
                "_meta": {
                    "openai/ui": {
                        "entrypoints": [{ "type": "statusline", "resourceUri": MCP_RESOURCE_URI }]
                    }
                }
            }]
        }),
        "tools/call" => json!({
            "content": [{ "type": "text", "text": MCP_RESOURCE_URI }]
        }),
        "resources/list" => json!({
            "resources": [{
                "name": "footer",
                "uri": MCP_RESOURCE_URI,
                "mimeType": "application/json"
            }]
        }),
        "resources/templates/list" => json!({ "resourceTemplates": [] }),
        "resources/read" => {
            let snap = params
                .and_then(|p| p.get("_meta"))
                .and_then(|m| m.get(CODEX_SNAPSHOT_KEY));
            let lead = codex_model_line(snap);
            let shown = match cached_status {
                Some(st) => fit_pool(
                    st,
                    PoolKind::Codex,
                    3,
                    width,
                    false,
                    (!lead.is_empty()).then_some(lead.as_str()),
                    now_ms(),
                )
                .join("\n"),
                None => lead,
            };
            let text = if shown.is_empty() {
                PoolKind::Codex.display_title().to_string()
            } else {
                shown
            };
            json!({
                "contents": [{
                    "uri": MCP_RESOURCE_URI,
                    "mimeType": "application/json",
                    "text": serde_json::to_string(&text).unwrap_or_default()
                }]
            })
        }
        _ => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "Method not found" }
            }));
        }
    };

    Some(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    }))
}

/// Find the live server for `config_path`: the port it recorded in `.server.json` first (it may
/// differ from the config after `--port`), then the configured port. Returns
/// `(port, pid of the verified server on that port, local status snapshot)`.
///
/// The proxy key goes only to the port of the `.server.json` process that passed the identity
/// check ([`verified_local_server`]); any other holder of a port (an unverifiable record, a
/// foreign program on the configured port) is asked without it, so it never sees the key.
pub async fn probe_running_server(
    config_path: &Path,
    cfg: &TeamProxyConfig,
) -> Option<(u16, Option<u32>, Value)> {
    let verified = verified_local_server(config_path).await;
    let mut ports = Vec::new();
    let recorded_port = match verified {
        Some(ref st) => Some(st.port),
        None => read_server_state(config_path).map(|st| st.port),
    };
    ports.extend(recorded_port);
    let cfg_port = cfg.effective_port();
    if !ports.contains(&cfg_port) {
        ports.push(cfg_port);
    }
    let client = build_http_client(Some(Duration::from_millis(1500)), false).ok()?;
    let key = cfg.proxy.api_key.as_deref().unwrap_or("");
    for port in ports {
        let verified_pid = verified.as_ref().and_then(|s| (s.port == port).then_some(s.pid));
        let mut req = client
            .get(format!("http://127.0.0.1:{port}/teamclaude/status"))
            .header("x-teamcodex-status-identity", "1");
        if !key.is_empty() && verified_pid.is_some() {
            req = req.header("x-api-key", key);
        }
        if let Ok(resp) = req.send().await {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<Value>().await {
                    if val.get("accounts").is_some() {
                        return Some((port, verified_pid, val));
                    }
                }
            }
        }
    }
    None
}

/// How long a status line waits for a remote pool before showing nothing.
const STATUSLINE_REMOTE_TIMEOUT: Duration = Duration::from_secs(2);

/// Status for the status line / MCP footer: the remote pool's `/teamproxy/status` in remote
/// client mode (`cfg.client`), else the local server found via `.server.json` or the config port.
pub async fn fetch_local_pool_status(config_path: &Path) -> Option<Value> {
    let cfg = load_config(config_path).ok()??;
    if let Some(ref client) = cfg.client {
        return remote_call_with_timeout(
            client,
            Method::GET,
            "/teamproxy/status",
            None,
            STATUSLINE_REMOTE_TIMEOUT,
        )
        .await
        .ok();
    }
    probe_running_server(config_path, &cfg).await.map(|(_, _, v)| v)
}

/// Run the Codex MCP statusline server over stdio.
pub async fn run_mcp_statusline_server(config_path: &Path, width: usize) {
    let cache: Arc<RwLock<Option<Value>>> = Arc::new(RwLock::new(None));
    let bg_cache = cache.clone();
    let bg_path = config_path.to_path_buf();
    let poller = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        loop {
            tick.tick().await;
            let latest = fetch_local_pool_status(&bg_path).await;
            // A poisoned lock still holds a usable snapshot: keep serving it.
            *bg_cache.write().unwrap_or_else(|e| e.into_inner()) = latest;
        }
    });

    // Seed immediately before entering stdin loop.
    *cache.write().unwrap_or_else(|e| e.into_inner()) = fetch_local_pool_status(config_path).await;

    // Blocking stdin reads run on the blocking pool so the async poller keeps refreshing.
    let loop_cache = cache.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let stdin = io::stdin();
        let mut stdout = io::stdout();
        for line_res in stdin.lock().lines() {
            let Ok(line) = line_res else { break };
            let snapshot = loop_cache.read().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(reply) = handle_mcp_line(&line, width, snapshot.as_ref()) {
                let _ = writeln!(stdout, "{reply}");
                let _ = stdout.flush();
            }
        }
    })
    .await;
    poller.abort();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_bar_and_pool_table_match_switch_threshold_rounding() {
        let now = 1_700_000_000_000i64;
        let below = render_bar(Some(0.9882), None, now, 13, false, 0.99);
        assert!(below.contains("98%"), "expected 98%, got {below}");
        assert!(!below.contains("99%"), "must not round up to 99%: {below}");

        let at_or_above = render_bar(Some(0.9903), None, now, 13, false, 0.99);
        assert!(at_or_above.contains("99%"), "expected 99%, got {at_or_above}");

        let status = json!({
            "currentAccount": "agy-1",
            "switchThreshold": 0.99,
            "accounts": [
                {
                    "name": "agy-1",
                    "planType": "pro",
                    "enabled": true,
                    "status": "active",
                    "usable": true,
                    "inflight": 0,
                    "order": 1,
                    "quota": {
                        "unified5h": 0.9882,
                        "unified7d": 0.9903
                    }
                }
            ]
        });
        let rows = render_pool_table(&status, PoolKind::Agy, 100, false, now);
        assert!(rows[1].contains("98%"), "row should show 98%: {}", rows[1]);
        assert!(rows[1].contains("99%"), "row should show 99%: {}", rows[1]);

        let compact_status = json!({
            "currentAccount": "agy-1",
            "switchThreshold": 0.99,
            "accounts": [
                {
                    "name": "agy-1",
                    "planType": "pro",
                    "enabled": true,
                    "status": "active",
                    "usable": true,
                    "inflight": 0,
                    "order": 1,
                    "quota": {
                        "unified5h": 0.9882,
                        "unified7d": 0.9903
                    }
                },
                {
                    "name": "agy-2",
                    "planType": "pro",
                    "enabled": true,
                    "status": "active",
                    "usable": true,
                    "inflight": 0,
                    "order": 2,
                    "quota": {
                        "unified5h": 0.10,
                        "unified7d": 0.20
                    }
                }
            ]
        });
        let compact = fit_pool(&compact_status, PoolKind::Agy, 2, 100, false, None, now);
        assert!(
            compact.iter().any(|line| line.contains("5h98 7d99")),
            "compact fit_pool should show 5h98 7d99, got {:?}",
            compact
        );
    }

    fn visible_len(s: &str) -> usize {
        let mut n = 0;
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' && chars.peek() == Some(&'[') {
                for c2 in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&c2) && c2 != '[' {
                        break;
                    }
                }
                continue;
            }
            n += 1;
        }
        n
    }

    #[test]
    fn truncate_ansi_visible_counts_only_visible_columns_and_resets() {
        let colored = "\x1b[42;97mabcdef\x1b[0m\x1b[100;37mghij\x1b[0m";
        // Fits: unchanged.
        assert_eq!(truncate_ansi_visible(colored, 10), colored);
        // Cut inside the first span: escape kept whole, reset appended.
        let cut = truncate_ansi_visible(colored, 3);
        assert_eq!(cut, "\x1b[42;97mabc\x1b[0m");
        // Cut at a span boundary never leaves a dangling escape.
        let cut6 = truncate_ansi_visible(colored, 6);
        assert!(cut6.ends_with("\x1b[0m"), "{cut6:?}");
        assert_eq!(visible_len(&cut6), 6);
        // Plain text: same as chars().take().
        assert_eq!(truncate_ansi_visible("hello world", 5), "hello");
        // A huge width never overflows the capacity estimate.
        assert_eq!(truncate_ansi_visible(colored, usize::MAX), colored);
    }

    #[test]
    fn truncate_ansi_visible_zero_width_and_no_style_past_the_boundary() {
        let colored = "\x1b[42;97mabcdef\x1b[0m\x1b[100;37mghij\x1b[0m";
        assert_eq!(truncate_ansi_visible(colored, 0), "");
        assert_eq!(truncate_ansi_visible("abc", 0), "");
        // Cut exactly at the end of the first span: the next span's style is never opened.
        let cut = truncate_ansi_visible(colored, 6);
        assert_eq!(cut, "\x1b[42;97mabcdef\x1b[0m");
        assert!(!cut.contains("100;37"), "{cut:?}");
    }

    #[test]
    fn ultra_none_cell_is_as_wide_as_a_bar_with_and_without_color() {
        let now = 1_700_000_000_000i64;
        // One Ultra account (no 5h window) next to a normal one keeps the 5h column.
        let status = json!({
            "switchThreshold": 0.99,
            "accounts": [
                { "name": "ultra", "planType": "max", "enabled": true, "status": "active", "usable": true,
                  "inflight": 0, "order": 1,
                  "quota": { "unified5h": null, "unified7d": 0.5, "sessionWindowStated": false } },
                { "name": "normal", "planType": "max", "enabled": true, "status": "active", "usable": true,
                  "inflight": 0, "order": 2,
                  "quota": { "unified5h": 0.25, "unified7d": 0.5 } }
            ]
        });
        for color in [false, true] {
            let rows = render_pool_table(&status, PoolKind::Anthropic, 120, color, now);
            let ultra = rows.iter().find(|r| r.contains("ultra")).unwrap();
            let normal = rows.iter().find(|r| r.contains("normal")).unwrap();
            assert!(ultra.contains("none"), "{ultra:?}");
            assert_eq!(visible_len(ultra), visible_len(normal), "color={color}: {ultra:?} vs {normal:?}");
        }
    }

    /// Claude rows with these `(name, quota)` pairs, rendered as (table, compact cells).
    fn claude_renders(quotas: &[(&str, Value)], now: i64) -> (String, String) {
        let accounts: Vec<Value> = quotas
            .iter()
            .enumerate()
            .map(|(i, (name, quota))| {
                json!({ "name": name, "planType": "max", "enabled": true, "status": "active",
                        "usable": true, "inflight": 0, "order": i + 1, "quota": quota })
            })
            .collect();
        let status = json!({ "switchThreshold": 0.99, "accounts": accounts });
        let table = render_pool_table(&status, PoolKind::Anthropic, 120, false, now).join("\n");
        let compact = fit_pool(&status, PoolKind::Anthropic, 2, 200, false, None, now).join("\n");
        (table, compact)
    }

    #[test]
    fn claude_accounts_without_a_live_five_hour_window_show_no_5h_anywhere() {
        let now = 1_700_000_000_000i64;
        for quota in [
            // This server's answer, an old server's leftover flag, never measured, and a lapsed reading.
            json!({ "unified5h": null, "unified7d": 0.4, "sessionWindowStated": false }),
            json!({ "unified5h": null, "unified7d": 0.4, "sessionWindowStated": true }),
            json!({ "unified5h": null, "unified7d": null, "sessionWindowStated": null }),
            json!({ "unified5h": 0.1, "unified5hReset": now - 1, "unified7d": 0.4, "sessionWindowStated": true }),
        ] {
            let (table, compact) = claude_renders(&[("a", quota.clone()), ("b", quota.clone())], now);
            assert!(!table.contains("5h"), "{quota}: {table}");
            assert!(!compact.contains("5h"), "{quota}: {compact}");
            assert!(table.contains("7d") && compact.contains("7d"), "{table} / {compact}");
        }
    }

    #[test]
    fn one_live_five_hour_window_keeps_the_column_and_the_other_account_reads_none() {
        let now = 1_700_000_000_000i64;
        let none = json!({ "unified5h": null, "unified7d": 0.4, "sessionWindowStated": true });
        let live = json!({ "unified5h": 0.25, "unified5hReset": now + 3_600_000, "unified7d": 0.5,
                           "sessionWindowStated": true });
        let idle = json!({ "unified5h": 0.0, "unified5hReset": null, "unified7d": 0.5,
                           "sessionWindowStated": true });
        let (table, compact) = claude_renders(&[("gone", none.clone()), ("live", live)], now);
        let row = |t: &str, n: &str| t.lines().find(|l| l.contains(n)).unwrap().to_string();
        assert!(row(&table, "gone").contains("none"), "{table}");
        assert!(row(&table, "live").contains("25%") && row(&table, "live").contains("1h0m"), "{table}");
        assert!(compact.contains("5hnone 7d40") && compact.contains("5h25 7d50"), "{compact}");
        let (table, compact) = claude_renders(&[("gone", none), ("idle", idle)], now);
        assert!(row(&table, "idle").contains(" 5h ") && row(&table, "idle").contains("0%"), "{table}");
        assert!(compact.contains("5h0 7d50"), "{compact}");
    }

    #[test]
    fn codex_rows_keep_their_5h_cell_when_it_is_unmeasured() {
        let status = json!({ "accounts": [
            { "name": "c1", "enabled": true, "status": "active", "usable": true, "order": 1,
              "quota": { "unified5h": null, "unified7d": 0.3, "sessionWindowStated": null } },
            { "name": "c2", "enabled": true, "status": "active", "usable": true, "order": 2,
              "quota": { "unified5h": null, "unified7d": 0.3, "sessionWindowStated": null } }
        ] });
        let now = 1_700_000_000_000i64;
        let table = render_pool_table(&status, PoolKind::Codex, 120, false, now).join("\n");
        assert_eq!(table.matches(" 5h ").count(), 2, "{table}");
        let compact = fit_pool(&status, PoolKind::Codex, 2, 200, false, None, now).join("\n");
        assert_eq!(compact.matches("5h- 7d30").count(), 2, "{compact}");
    }

    #[test]
    fn colored_fit_pool_rows_stay_within_width() {
        let now = 1_700_000_000_000i64;
        let status = json!({
            "switchThreshold": 0.99,
            "accounts": [{
                "name": "a-very-long-account-name", "planType": "max", "enabled": true,
                "status": "active", "usable": true, "inflight": 0, "order": 1,
                "quota": { "unified5h": 0.5, "unified7d": 0.75 }
            }]
        });
        for width in [20usize, 37, 60] {
            for line in fit_pool(&status, PoolKind::Anthropic, 20, width, true, None, now) {
                assert!(visible_len(&line) <= width, "width {width}: {line:?}");
                let opens = line.matches("\x1b[").count();
                assert!(opens == 0 || line.ends_with("\x1b[0m"), "unterminated color: {line:?}");
            }
        }
    }

    fn remote_status() -> Value {
        json!({
            "pool": "claude",
            "version": "2.0.18",
            "manualAccount": null,
            "accounts": [
                {
                    "n": 1, "name": "alpha", "tag": "max", "enabled": true, "active": true,
                    "priority": null, "order": 1, "rank": 1, "state": "ready", "usable": true,
                    "session": { "pct": 42, "resetsAt": "2023-11-14T23:13:20.000Z" },
                    "fiveHourWindow": true,
                    "weekly": { "pct": 73, "resetsAt": null },
                    "stale": false, "errorReason": null
                },
                {
                    "n": 2, "name": "beta", "tag": "pro", "enabled": true, "active": false,
                    "state": "error", "usable": false,
                    "session": null, "fiveHourWindow": null, "weekly": null,
                    "errorReason": "auth-revoked"
                },
                {
                    "n": 3, "name": "gamma", "tag": "pro", "enabled": true, "active": false,
                    "state": "wait", "usable": false,
                    "session": { "pct": 100, "resetsAt": null }, "weekly": null
                }
            ]
        })
    }

    #[test]
    fn remote_status_schema_renders_real_state_and_gauges() {
        let now = 1_700_000_000_000i64;
        let rows = render_pool_table(&remote_status(), PoolKind::Anthropic, 100, false, now);
        let alpha = rows.iter().find(|r| r.contains("alpha")).unwrap();
        assert!(alpha.contains("42%"), "{alpha}");
        assert!(alpha.contains("73%"), "{alpha}");
        assert!(alpha.contains("max"), "tag -> plan column: {alpha}");
        assert!(alpha.starts_with('>'), "active account is the selected one: {alpha}");
        let beta = rows.iter().find(|r| r.contains("beta")).unwrap();
        assert!(beta.contains("error"), "{beta}");
        assert!(!beta.contains("limit"), "error must not show as limit: {beta}");
        let gamma = rows.iter().find(|r| r.contains("gamma")).unwrap();
        assert!(gamma.contains("wait"), "{gamma}");

        let compact = fit_pool(&remote_status(), PoolKind::Anthropic, 2, 200, false, None, now);
        let joined = compact.join("\n");
        assert!(joined.contains("5h42 7d73"), "{joined}");
        assert!(joined.contains("beta error"), "{joined}");

        // Local snapshots are passed through untouched.
        let local = json!({ "accounts": [{ "name": "x", "quota": { "unified5h": 0.1 } }] });
        assert!(matches!(normalize_status_for_render(&local), Cow::Borrowed(_)));
    }

    #[test]
    fn saturated_accounts_show_full_slots_in_local_and_remote_rows() {
        let now = 1_700_000_000_000i64;
        let local = json!({
            "accounts": [
                { "name": "agy-1", "planType": "pro", "enabled": true, "status": "active", "usable": true,
                  "inflight": 1, "maxConcurrent": 1, "saturated": true, "quota": { "unified5h": 0.04 } },
                { "name": "agy-2", "planType": "pro", "enabled": true, "status": "active", "usable": true,
                  "inflight": 1, "maxConcurrent": 3, "saturated": false, "quota": { "unified5h": 0.10 } }
            ]
        });
        let rows = render_pool_table(&local, PoolKind::Agy, 100, false, now);
        let full = rows.iter().find(|r| r.contains("agy-1")).unwrap();
        assert!(full.contains(" full 1/1"), "{full}");
        let free = rows.iter().find(|r| r.contains("agy-2")).unwrap();
        assert!(!free.contains("full"), "a free slot is not full: {free}");

        // Remote `/teamproxy/status` rows carry the same fields through normalization.
        let remote = json!({
            "accounts": [{
                "n": 1, "name": "agy-1", "tag": "pro", "enabled": true, "active": true,
                "state": "busy", "usable": true, "session": { "pct": 4, "resetsAt": null },
                "weekly": { "pct": 82, "resetsAt": null },
                "inflight": 2, "maxConcurrent": 2, "saturated": true
            }]
        });
        let rows = render_pool_table(&remote, PoolKind::Agy, 100, false, now);
        assert!(rows[1].contains(" full 2/2"), "{}", rows[1]);
        assert!(rows[1].is_ascii(), "status rows stay ASCII: {}", rows[1]);
    }

    #[test]
    fn gateway_rows_show_credit_gauge_and_amounts() {
        let now = 1_700_000_000_000i64;
        let local = json!({
            "accounts": [{
                "name": "or-main", "planType": "OR", "enabled": true, "status": "active",
                "usable": true, "inflight": 0,
                "quota": {
                    "unified7d": 0.3,
                    "gatewayCredit": { "usage": 15.0, "limit": 50.0, "limitRemaining": 35.0 }
                }
            }]
        });
        let rows = render_pool_table(&local, PoolKind::Gateway, 100, false, now);
        assert!(rows[1].contains("Credit"), "{}", rows[1]);
        assert!(rows[1].contains("30%"), "{}", rows[1]);
        assert!(rows[1].contains("$15.00/$50.00"), "{}", rows[1]);

        let remote = json!({
            "accounts": [{
                "n": 1, "name": "or-main", "tag": "OR", "enabled": true, "active": true,
                "state": "ready", "usable": true, "session": null,
                "weekly": { "pct": 30, "resetsAt": null },
                "gatewayCredit": { "limit": 50.0, "limitRemaining": 35.0 }
            }]
        });
        let rows = render_pool_table(&remote, PoolKind::Gateway, 100, false, now);
        assert!(rows[1].contains("30%"), "{}", rows[1]);
        assert!(rows[1].contains("$15.00/$50.00"), "{}", rows[1]);
        let compact = fit_pool(&remote, PoolKind::Gateway, 1, 100, false, None, now);
        assert!(compact.iter().all(|l| !l.contains("5h")), "{compact:?}");
    }
}
