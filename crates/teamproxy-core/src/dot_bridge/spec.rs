//! Verified ChatGPT Dot native sub-lane specifications, model mapping, and effort clamping.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const DEFAULT_DOT_MODEL: &str = "gpt-6.3-astra";
pub const DEFAULT_DOT_EFFORT: &str = "high";
pub const DEFAULT_FORK_TURNS: &str = "none";
pub const MAX_CONCURRENT_SUBAGENTS: usize = 6;

pub const DOT_MODELS: &[&str] = &[
    "gpt-6.3-astra",
    "gpt-6.2-sol",
    "gpt-6.1-terra",
    "inherit",
];

pub const EXPOSED_MODEL_IDS: &[&str] = &[
    "dot-agent",
    "dot-tools",
    "dot-direct",
    "dot-astra",
    "dot-sol",
    "dot-terra",
    "dot-cloud",
    "gpt-6.3-astra",
    "gpt-6.2-sol",
    "gpt-6.1-terra",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedDotSpec {
    pub requested_model: String,
    pub dot_model: String,
    pub reasoning_effort: String,
    pub fork_turns: String,
    pub task_name: String,
}

/// Sanitize a task name to Dot's strict `^[a-z0-9_]{1,48}$` rule.
pub fn sanitize_task_name(raw: Option<&str>, fallback: &str) -> String {
    let mut out = String::new();
    let mut prev_underscore = false;
    for ch in raw.unwrap_or("").trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Normalize a requested model name (including Codex CLI defaults such as `gpt-6-astra`, `gpt-5.4`,
/// or `agent-board/dot-*` aliases) onto one of Dot's verified sub-lane models.
pub fn normalize_dot_model(requested: Option<&str>, configured_default: &str) -> String {
    let fallback = if DOT_MODELS.contains(&configured_default) {
        configured_default
    } else {
        DEFAULT_DOT_MODEL
    };
    let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        return fallback.to_string();
    };
    let leaf = raw
        .strip_prefix("agent-board/")
        .or_else(|| raw.strip_prefix("dot/"))
        .unwrap_or(raw)
        .to_ascii_lowercase();

    match leaf.as_str() {
        "gpt-6.3-astra" | "6.3-astra" | "astra" | "dot-astra" | "dot-agent" | "dot-tools"
        | "dot-direct" | "dot-batch" | "gpt-6-astra" => "gpt-6.3-astra".to_string(),
        "gpt-6.2-sol" | "6.2-sol" | "sol" | "dot-sol" | "gpt-6.1-sol" | "gpt-6-sol" => {
            "gpt-6.2-sol".to_string()
        }
        "gpt-6.1-terra" | "6.1-terra" | "terra" | "dot-terra" | "gpt-6-terra" => {
            "gpt-6.1-terra".to_string()
        }
        "inherit" | "dot-cloud" | "cloud" => "inherit".to_string(),
        other if other.contains("sol") || other.contains("mini") || other.contains("fast") => {
            "gpt-6.2-sol".to_string()
        }
        other if other.contains("terra") => "gpt-6.1-terra".to_string(),
        other if other.contains("astra") => "gpt-6.3-astra".to_string(),
        _ => fallback.to_string(),
    }
}

/// Allowed reasoning efforts for a given Dot model.
pub fn allowed_efforts_for(dot_model: &str) -> &'static [&'static str] {
    match dot_model {
        "gpt-6.1-terra" => &["low", "medium", "high", "xhigh", "max"],
        "gpt-6.2-sol" => &["low", "medium", "high", "xhigh", "max", "ultra"],
        _ => &["low", "medium", "high", "xhigh", "max", "ultra", "persistent"],
    }
}

/// Clamp `requested_effort` (or `configured_default`) into the valid set for `dot_model`.
pub fn clamp_dot_effort(
    dot_model: &str,
    requested_effort: Option<&str>,
    configured_default: &str,
) -> String {
    let allowed = allowed_efforts_for(dot_model);
    let candidate = requested_effort
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(configured_default)
        .to_ascii_lowercase();

    if allowed.contains(&candidate.as_str()) {
        return candidate;
    }
    match (dot_model, candidate.as_str()) {
        ("gpt-6.1-terra", "ultra" | "persistent") => "max".to_string(),
        ("gpt-6.2-sol", "persistent") => "ultra".to_string(),
        (_, "minimal" | "none") => "low".to_string(),
        _ if allowed.contains(&configured_default) => configured_default.to_string(),
        _ => "high".to_string(),
    }
}

/// Resolve the 5-parameter Dot launch specification for an incoming request.
pub fn resolve_dot_spec(
    requested_model: Option<&str>,
    requested_effort: Option<&str>,
    default_model: &str,
    default_effort: &str,
    session_hint: Option<&str>,
) -> ResolvedDotSpec {
    let req_name = requested_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_model)
        .to_string();
    let dot_model = normalize_dot_model(Some(&req_name), default_model);
    let model_specific_default = match req_name.strip_prefix("agent-board/").unwrap_or(&req_name) {
        "dot-sol" | "dot-direct" | "dot-batch" | "dot-cloud" => "low",
        "dot-terra" => "medium",
        "dot-tools" => "ultra",
        "dot-astra" => "high",
        _ => default_effort,
    };
    let reasoning_effort = clamp_dot_effort(&dot_model, requested_effort, model_specific_default);
    let task_name = sanitize_task_name(session_hint, "codex_turn");
    ResolvedDotSpec {
        requested_model: req_name,
        dot_model,
        reasoning_effort,
        fork_turns: DEFAULT_FORK_TURNS.to_string(),
        task_name,
    }
}

/// OpenAI `/v1/models` list body exposed while Dot mode is active.
pub fn models_list_json() -> Value {
    let data: Vec<Value> = EXPOSED_MODEL_IDS
        .iter()
        .map(|id| {
            json!({
                "id": id,
                "object": "model",
                "created": 1_760_000_000_i64,
                "owned_by": "chatgpt-dot-bridge",
            })
        })
        .collect();
    json!({
        "object": "list",
        "data": data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_models_and_clamps_efforts_per_dot_sublane() {
        assert_eq!(
            normalize_dot_model(Some("gpt-6-astra"), DEFAULT_DOT_MODEL),
            "gpt-6.3-astra"
        );
        assert_eq!(
            normalize_dot_model(Some("agent-board/dot-sol"), DEFAULT_DOT_MODEL),
            "gpt-6.2-sol"
        );
        assert_eq!(
            normalize_dot_model(Some("dot-terra"), DEFAULT_DOT_MODEL),
            "gpt-6.1-terra"
        );
        assert_eq!(
            normalize_dot_model(Some("dot-cloud"), DEFAULT_DOT_MODEL),
            "inherit"
        );
        assert_eq!(
            clamp_dot_effort("gpt-6.1-terra", Some("persistent"), "high"),
            "max"
        );
        assert_eq!(
            clamp_dot_effort("gpt-6.2-sol", Some("persistent"), "low"),
            "ultra"
        );
        assert_eq!(
            sanitize_task_name(Some("  Session-ABC #12! "), "codex_turn"),
            "session_abc_12"
        );
        assert_eq!(sanitize_task_name(Some("---"), "codex_turn"), "codex_turn");
    }
}
