//! Pure-Rust statusline renderer for all 5 pools (Claude Code, Codex, Agy, Grok, Cursor)
//! plus the Codex line-delimited stdio MCP status-line provider (`teamproxy statusline --mcp`).

use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use teamproxy_core::account_manager::threshold_consistent_pct;
use teamproxy_core::config::{load_config, now_ms, PoolKind, DEFAULT_SWITCH_THRESHOLD};
use teamproxy_core::tls::build_http_client;
use teamproxy_server::remote::account_state;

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

    // Ultra accounts state `sessionWindowStated: false` — drop 5h column when EVERY Claude account states it.
    let drop_5h = pool == PoolKind::Anthropic
        && !accounts.is_empty()
        && accounts.iter().all(|a| {
            a.get("quota")
                .and_then(|q| q.get("sessionWindowStated"))
                .and_then(|v| v.as_bool())
                == Some(false)
        });

    for (n, acct) in sorted_accounts(accounts) {
        let q = acct.get("quota").unwrap_or(&Value::Null);
        let state = account_state(acct, now);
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
                if !drop_5h {
                    let sws = q.get("sessionWindowStated").and_then(|v| v.as_bool());
                    if sws == Some(false) {
                        line.push_str(&format!(" 5h {}", center("none", bar_w + 2)));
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
    let full = render_pool_table(data, pool, width, color, now);
    let lead_lines = usize::from(lead.is_some());
    if full.len() + lead_lines <= max_lines {
        let mut out = Vec::new();
        if let Some(l) = lead {
            out.push(l.chars().take(width).collect());
        }
        out.extend(full.into_iter().map(|s| s.chars().take(width).collect()));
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
    let mut lines = vec![first_line.chars().take(width).collect()];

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
    let cells: Vec<String> = sorted_accounts(accounts)
        .into_iter()
        .map(|(n, acct)| {
            let q = acct.get("quota").unwrap_or(&Value::Null);
            let state = account_state(acct, now);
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
                _ => format!(
                    "5h{} 7d{}",
                    pct_fmt(q.get("unified5h").and_then(|v| v.as_f64())),
                    pct_fmt(q.get("unified7d").and_then(|v| v.as_f64()))
                ),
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
        lines.push(row_items.join(" | "));
    }
    if idx < cells.len() && lines.len() > 1 {
        let mut left = cells.len() - idx;
        let last = lines.last_mut().unwrap();
        let mut parts: Vec<String> = last.split(" | ").map(str::to_string).collect();
        while parts.len() > 1 && format!("{} +{left}", parts.join(" | ")).chars().count() > width {
            parts.pop();
            left += 1;
        }
        *last = format!("{} +{left}", parts.join(" | "))
            .chars()
            .take(width)
            .collect();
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

pub async fn fetch_local_pool_status(config_path: &Path) -> Option<Value> {
    let cfg = load_config(config_path).ok()??;
    let port = cfg.effective_port();
    let api_key = cfg.proxy.api_key.as_deref().unwrap_or("");
    let client = build_http_client(Some(Duration::from_millis(1000)), false).ok()?;
    let mut req = client
        .get(format!("http://127.0.0.1:{port}/teamclaude/status"))
        .header("x-teamcodex-status-identity", "1");
    if !api_key.is_empty() {
        req = req.header("x-api-key", api_key);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

/// Run the Codex MCP statusline server over stdio.
pub async fn run_mcp_statusline_server(config_path: &Path, width: usize) {
    let cache: Arc<RwLock<Option<Value>>> = Arc::new(RwLock::new(None));
    let bg_cache = cache.clone();
    let bg_path = config_path.to_path_buf();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        loop {
            tick.tick().await;
            let latest = fetch_local_pool_status(&bg_path).await;
            *bg_cache.write().unwrap() = latest;
        }
    });

    // Seed immediately before entering stdin loop.
    *cache.write().unwrap() = fetch_local_pool_status(config_path).await;

    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else { break };
        let snapshot = cache.read().unwrap().clone();
        if let Some(reply) = handle_mcp_line(&line, width, snapshot.as_ref()) {
            let _ = writeln!(stdout, "{reply}");
            let _ = stdout.flush();
        }
    }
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
}
