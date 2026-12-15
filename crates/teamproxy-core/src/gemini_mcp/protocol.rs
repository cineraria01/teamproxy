//! Gemini web protocol pieces: page context parsing, the live model list, the agent turn
//! request payload and its binary extension header.
//!
//! Third-party notice — portions of this file are a Rust port of the HTTP flow in
//! `src/agx_cli.py` (`parse_wiz_global_data`, `perform_sync` page values, `call_batchexecute`,
//! `fetch_available_models`, `build_ext_525001261`, `build_graphql_payloads`,
//! `resolve_effort_spec`) from xsser/agx at commit 645ddce2e779b35cbb9891b8cc3527e7ec3777bc,
//! used under the MIT License:
//!
//! ```text
//! MIT License
//!
//! Copyright (c) 2026 Contributors
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.
//! ```
//!
//! Values that change with each web release (`bl` build label, `f.sid`, the `at` token, the RPC
//! path prefix, the account locale and — when the page carries it — the GraphQL query
//! signature) are measured from the visited page on every turn and never stored. The few
//! protocol identifiers below cannot be read from the page; each names its source, and a web
//! release that changes them fails with an explicit error rather than a guess.

use std::sync::LazyLock;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use regex::Regex;
use serde_json::{json, Value};

use super::accounts::{hash_email, mask_email, AccountMode};
use super::error::GeminiError;
use super::usage::{
    parse_islands_bundle_url, parse_usage_query_signature_from_text, VXUBXB_RPC_ID,
};

/// Web page of the Gemini agent.
pub const AGENT_PATH: &str = "/agent";
/// Web page of plain Gemini web chat.
pub const CHAT_PATH: &str = "/app";
/// Fixed Gemini image upload endpoint (`h1eoVe` normalizes to this URL only).
pub const UPLOAD_URL: &str = "https://push.clients6.google.com/upload/";
/// Default RPC path prefix when the page does not name one. Source: 645ddce2 `DEFAULT_RPC_PREFIX`.
pub const RPC_PREFIX: &str = "/_/BardChatUi";
/// batchexecute RPC id that returns the account's model list (GetUserStatus).
/// Source: 645ddce2 `fetch_available_models`.
pub const MODELS_RPC_ID: &str = "otAQ7b";
/// GraphQL query signature of the web chat subscription, used only when the visited page does
/// not carry one. Source: 645ddce2 `GQL_SUB_SIGNATURE` (from the web client bundle).
/// Limit: changes when Google ships a new web client; a stale value surfaces as an upstream
/// error, never a silent fallback.
pub const QUERY_SIGNATURE: &str = "2//jkyLeqbh5nmFyM/1TSaWdaQv9jYNtCq858xN60Xi+M=";
/// Capability ids the web client announces in its turn header. Source: 645ddce2
/// `CLIENT_CAPABILITIES_IDS`. Same update limit as [`QUERY_SIGNATURE`].
pub const CLIENT_CAPABILITY_IDS: &[u64] = &[4, 33, 22, 6, 16, 19, 20, 38];
/// Agent feature mode the web agent page selects. Source: 645ddce2 `FEATURE_MODE_MAP["remy"]`.
pub const AGENT_FEATURE_MODE: &str = "FEATURE_MODE_REMY";
/// Web flag "default agent feature mode"; `false` means the account has no web agent.
/// Source: 645ddce2 `FLAG_LABELS["45829880"]` / `perform_sync`.
const AGENT_FLAG_ID: &str = "45829880";
/// Phases that end a turn. Source: 645ddce2 `TERMINAL_PHASES`.
pub const TERMINAL_PHASES: &[&str] = &[
    "COMPLETED",
    "FAILED",
    "STOPPED",
    "HANDED_OFF",
    "REQUIRES_CLIENT_ACTION",
];

static SIGNATURE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"graphqlSubscriptionChatTransportSubscription["']\s*[,:]\s*["']([A-Za-z0-9+/=_-]{24,80})["']"#,
    )
    .expect("signature regex")
});
static HTML_LANG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)<html[^>]*\blang=["']([A-Za-z0-9_-]{2,16})["']"#).expect("lang regex")
});

/// Context measured from the visited page (`window.WIZ_global_data` and the page markup).
#[derive(Clone, PartialEq, Eq)]
pub struct PageContext {
    /// `cfb2h`: web build label.
    pub bl: String,
    /// `FdrFJe`: session id for batchexecute.
    pub f_sid: String,
    /// `SNlM0e`: per-session request token (`at`). Secret; never printed.
    pub at: String,
    /// RPC path prefix (`eptZe`/`Im6cmf`), default [`RPC_PREFIX`].
    pub rpc_prefix: String,
    /// Account locale (`TuX5cc` or `<html lang>`), empty when the page gave none.
    pub locale: String,
    /// GraphQL query signature found in the page, if any.
    pub query_signature: Option<String>,
    /// The page says the account has no web agent (flag [`AGENT_FLAG_ID`] = false).
    pub agent_disabled: bool,
    /// Masked email measured from WIZ `oPEP7c` (raw email is never kept).
    pub masked_email: String,
    /// SHA-256 hex digest of the normalized email from `oPEP7c`. Never printed in Debug.
    pub email_sha256: String,
    /// Image upload endpoint (`h1eoVe`), always normalized to [`UPLOAD_URL`].
    pub upload_url: String,
    /// Upload push id (`qKIAYe`). Never printed in Debug.
    pub push_id: String,
    /// Upload client context header (`Ylro7b`). Never printed in Debug.
    pub client_pctx: String,
    /// `UsagePageQuery` GraphQL signature measured from page HTML, if present. Never printed in Debug.
    pub usage_query_signature: Option<String>,
    /// Allowlisted islands JS bundle URL measured from page HTML, if present.
    pub islands_bundle_url: Option<String>,
}

impl std::fmt::Debug for PageContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageContext")
            .field("bl", &self.bl)
            .field("rpc_prefix", &self.rpc_prefix)
            .field("locale", &self.locale)
            .field("agent_disabled", &self.agent_disabled)
            .field("masked_email", &self.masked_email)
            .field("upload_url", &self.upload_url)
            .finish_non_exhaustive()
    }
}

/// Why the page did not yield a usable context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageError {
    /// No `WIZ_global_data` or no `at` token: the session is not signed in (or expired).
    NotSignedIn,
    /// Signed in, but a needed value is missing: unknown page format.
    UnknownFormat(&'static str),
}

fn normalize_rpc_prefix(raw: &str) -> String {
    let cleaned = raw.trim().trim_end_matches('/');
    match cleaned.find(RPC_PREFIX) {
        Some(idx) if cleaned.starts_with('/') => format!("{}{RPC_PREFIX}", &cleaned[..idx]),
        _ => RPC_PREFIX.to_string(),
    }
}

fn normalize_upload_url(raw: &str) -> String {
    let cleaned = raw.trim();
    if cleaned == UPLOAD_URL {
        cleaned.to_string()
    } else {
        UPLOAD_URL.to_string()
    }
}

fn agent_flag_off(wiz: &Value) -> bool {
    let parsed = match wiz.get("TSDtV") {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
        Some(v) => Some(v.clone()),
        None => None,
    };
    let Some(flag) = parsed
        .as_ref()
        .and_then(|p| p.get("flags"))
        .and_then(|f| f.get(AGENT_FLAG_ID))
    else {
        return false;
    };
    match flag {
        Value::Bool(b) => !b,
        Value::String(s) => matches!(s.trim().to_ascii_lowercase().as_str(), "false" | "0"),
        Value::Number(n) => n.as_i64() == Some(0),
        _ => false,
    }
}

/// Parse the page context out of the Gemini web page HTML.
pub fn parse_page_context(html: &str) -> Result<PageContext, PageError> {
    const MARK: &str = "window.WIZ_global_data";
    let Some(pos) = html.find(MARK) else {
        return Err(PageError::NotSignedIn);
    };
    let after = &html[pos + MARK.len()..];
    let Some(eq) = after.find('=') else {
        return Err(PageError::UnknownFormat("WIZ_global_data"));
    };
    let obj_text = after[eq + 1..].trim_start();
    let wiz: Value = match serde_json::Deserializer::from_str(obj_text)
        .into_iter::<Value>()
        .next()
    {
        Some(Ok(v)) if v.is_object() => v,
        _ => return Err(PageError::UnknownFormat("WIZ_global_data")),
    };
    let field = |k: &str| {
        wiz.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let at = field("SNlM0e");
    if at.is_empty() {
        return Err(PageError::NotSignedIn);
    }
    let bl = field("cfb2h");
    if bl.is_empty() {
        return Err(PageError::UnknownFormat("cfb2h"));
    }
    let prefix_raw = Some(field("eptZe"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| field("Im6cmf"));
    let mut locale = field("TuX5cc");
    if locale.is_empty() {
        if let Some(c) = HTML_LANG_RE.captures(html) {
            locale = c[1].to_string();
        }
    }
    let raw_email = field("oPEP7c");
    Ok(PageContext {
        bl,
        f_sid: field("FdrFJe"),
        at,
        rpc_prefix: normalize_rpc_prefix(&prefix_raw),
        locale,
        query_signature: SIGNATURE_RE.captures(html).map(|c| c[1].to_string()),
        agent_disabled: agent_flag_off(&wiz),
        masked_email: mask_email(&raw_email),
        email_sha256: hash_email(&raw_email),
        upload_url: normalize_upload_url(&field("h1eoVe")),
        push_id: field("qKIAYe"),
        client_pctx: field("Ylro7b"),
        usage_query_signature: parse_usage_query_signature_from_text(html),
        islands_bundle_url: parse_islands_bundle_url(html),
    })
}

/// Strip Google's optional `)]}'` anti-XSSI prefix line.
pub fn strip_xssi_prefix(text: &str) -> &str {
    let t = text.trim_start();
    if let Some(rest) = t.strip_prefix(")]}'") {
        return rest.find('\n').map(|i| &rest[i + 1..]).unwrap_or("");
    }
    t
}

fn batchexecute_request(
    rpc_id: &str,
    page: &PageContext,
    page_path: &str,
    locale: &str,
    reqid: u32,
) -> (String, String) {
    let mut q = url::form_urlencoded::Serializer::new(String::new());
    q.append_pair("rpcids", rpc_id)
        .append_pair("source-path", page_path)
        .append_pair("bl", &page.bl)
        .append_pair("hl", locale)
        .append_pair("_reqid", &reqid.to_string())
        .append_pair("rt", "c");
    if !page.f_sid.is_empty() {
        q.append_pair("f.sid", &page.f_sid);
    }
    let f_req = json!([[[rpc_id, "[]", Value::Null, "generic"]]]).to_string();
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("f.req", &f_req)
        .append_pair("at", &page.at)
        .finish();
    (q.finish(), body)
}

/// Query string and form body of the model-list batchexecute call (`page_path` = the page the
/// context was read from).
pub fn models_request(page: &PageContext, page_path: &str, locale: &str, reqid: u32) -> (String, String) {
    batchexecute_request(MODELS_RPC_ID, page, page_path, locale, reqid)
}

/// Query string and form body of the mode-quota (`VxUbXb`) batchexecute call.
pub fn vxubxb_request(page: &PageContext, page_path: &str, locale: &str, reqid: u32) -> (String, String) {
    batchexecute_request(VXUBXB_RPC_ID, page, page_path, locale, reqid)
}

/// One model the account offers on the web.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebModel {
    /// Web mode id (sent as `requestedModeId`).
    pub id: String,
    /// Display name as the web shows it.
    pub title: String,
    pub description: String,
    /// `MODE_CATEGORY_*` enum name when the web gave a known one.
    pub mode_category: Option<&'static str>,
}

/// `MODE_CATEGORY_*` name for the numeric category at item index 17. Source: 645ddce2
/// `MODE_CATEGORY_SPECS` (web bundle `HvRw6c.js`). Unknown numbers yield `None`.
pub(crate) fn mode_category_name(n: i64) -> Option<&'static str> {
    Some(match n {
        1 => "MODE_CATEGORY_FAST",
        2 => "MODE_CATEGORY_THINKING",
        3 => "MODE_CATEGORY_PRO",
        4 => "MODE_CATEGORY_AUTO",
        5 => "MODE_CATEGORY_FAST_DYNAMIC_THINKING",
        6 => "MODE_CATEGORY_FLASH_LITE",
        7 => "MODE_CATEGORY_FLASH_PLUS",
        8 => "MODE_CATEGORY_ULTRA",
        _ => return None,
    })
}

/// `THINKING_LEVEL_*` name for the numeric protobuf thinking level. Unknown numbers yield `None`.
pub(crate) fn thinking_level_name(n: i64) -> Option<&'static str> {
    Some(match n {
        1 => "THINKING_LEVEL_STANDARD",
        2 => "THINKING_LEVEL_EXTENDED",
        3 => "THINKING_LEVEL_DEEP_THINK",
        4 => "THINKING_LEVEL_MEDIUM",
        _ => return None,
    })
}

fn mode_category_number(name: &str) -> u64 {
    (1..=8)
        .find(|n| mode_category_name(*n) == Some(name))
        .map_or(0, |n| n as u64)
}

/// Short lowercase hyphenated tier slug for a `MODE_CATEGORY_*` enum name.
/// Known categories map directly (`FAST` -> `fast`, `PRO` -> `pro`, `ULTRA` -> `ultra`,
/// `FLASH_LITE` / `AUTO` -> `auto`, ...); unknown `MODE_CATEGORY_*` names are normalized
/// mechanically from their suffix without hardcoding model names.
pub fn mode_category_slug(cat: &str) -> Option<String> {
    let trimmed = cat.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed {
        "MODE_CATEGORY_FAST" => Some("fast".to_string()),
        "MODE_CATEGORY_THINKING" => Some("thinking".to_string()),
        "MODE_CATEGORY_PRO" => Some("pro".to_string()),
        "MODE_CATEGORY_AUTO" | "MODE_CATEGORY_FLASH_LITE" => Some("auto".to_string()),
        "MODE_CATEGORY_FAST_DYNAMIC_THINKING" => Some("fast-thinking".to_string()),
        "MODE_CATEGORY_FLASH_PLUS" => Some("flash-plus".to_string()),
        "MODE_CATEGORY_ULTRA" => Some("ultra".to_string()),
        other => {
            let rest = other.strip_prefix("MODE_CATEGORY_").unwrap_or(other);
            let mut slug = String::new();
            let mut prev_dash = true;
            for ch in rest.chars() {
                if ch.is_ascii_alphanumeric() {
                    slug.push(ch.to_ascii_lowercase());
                    prev_dash = false;
                } else if !prev_dash {
                    slug.push('-');
                    prev_dash = true;
                }
            }
            while slug.ends_with('-') {
                slug.pop();
            }
            (!slug.is_empty()).then_some(slug)
        }
    }
}

/// Human-readable tier label for a `MODE_CATEGORY_*` enum name, shown in skill descriptions.
pub fn mode_category_label(cat: &str) -> Option<String> {
    let trimmed = cat.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed {
        "MODE_CATEGORY_FAST" => Some("Fast".to_string()),
        "MODE_CATEGORY_THINKING" => Some("Thinking".to_string()),
        "MODE_CATEGORY_PRO" => Some("Pro".to_string()),
        "MODE_CATEGORY_AUTO" => Some("Auto".to_string()),
        "MODE_CATEGORY_FAST_DYNAMIC_THINKING" => Some("Fast Thinking".to_string()),
        "MODE_CATEGORY_FLASH_LITE" => Some("Flash Lite".to_string()),
        "MODE_CATEGORY_FLASH_PLUS" => Some("Flash Plus".to_string()),
        "MODE_CATEGORY_ULTRA" => Some("Ultra".to_string()),
        other => {
            let rest = other.strip_prefix("MODE_CATEGORY_").unwrap_or(other);
            let words: Vec<String> = rest
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|w| !w.is_empty())
                .map(|w| {
                    let mut chars = w.chars();
                    match chars.next() {
                        Some(first) => {
                            let mut out = String::new();
                            out.push(first.to_ascii_uppercase());
                            out.push_str(&chars.as_str().to_ascii_lowercase());
                            out
                        }
                        None => String::new(),
                    }
                })
                .collect();
            (!words.is_empty()).then(|| words.join(" "))
        }
    }
}

fn parse_model_items(items: &[Value]) -> Vec<WebModel> {
    items
        .iter()
        .filter_map(|item| {
            let it = item.as_array().filter(|a| a.len() >= 3)?;
            let id = it[0].as_str().unwrap_or("").trim().to_string();
            (!id.is_empty()).then(|| WebModel {
                id,
                title: it[1].as_str().unwrap_or("").trim().to_string(),
                description: it[2].as_str().unwrap_or("").trim().to_string(),
                mode_category: it.get(17).and_then(Value::as_i64).and_then(mode_category_name),
            })
        })
        .collect()
}

/// Parse the batchexecute response into the model list. `None` = the response had no
/// recognizable model-list entry (unknown format or not signed in).
pub fn parse_models_response(body: &str) -> Option<Vec<WebModel>> {
    let mut found = None;
    for line in strip_xssi_prefix(body).lines() {
        let line = line.trim();
        if !line.starts_with('[') {
            continue;
        }
        let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        for entry in rows {
            let Some(e) = entry.as_array() else { continue };
            if e.len() < 3
                || e[0].as_str() != Some("wrb.fr")
                || e[1].as_str() != Some(MODELS_RPC_ID)
            {
                continue;
            }
            let data = e[2]
                .as_str()
                .and_then(|inner| serde_json::from_str::<Value>(inner).ok());
            if let Some(items) = data.as_ref().and_then(|d| d.get(15)).and_then(Value::as_array) {
                found = Some(parse_model_items(items));
            }
        }
    }
    found
}

/// Requested thinking level. Source: 645ddce2 `EFFORT_SPECS` (web bundle `HvRw6c.js`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Effort {
    /// Not specified: the web decides (default).
    #[default]
    Auto,
    Standard,
    Medium,
    Extended,
    DeepThink,
}

impl Effort {
    /// Parse an `effort` tool argument. Unknown values are an error (never silently promoted
    /// or dropped).
    pub fn parse(raw: &str) -> Result<Self, GeminiError> {
        let key = raw.trim().to_ascii_lowercase().replace(['_', ' '], "-");
        Ok(match key.as_str() {
            "" | "auto" | "default" | "unspecified" => Self::Auto,
            "low" | "minimal" | "standard" => Self::Standard,
            "medium" => Self::Medium,
            "high" | "extended" => Self::Extended,
            "max" | "xhigh" | "deep" | "deep-think" | "deepthink" => Self::DeepThink,
            _ => {
                return Err(GeminiError::InvalidRequest(format!(
                    "알 수 없는 effort 값입니다: 쓸 수 있는 값은 auto, low, medium, high, deep(=Deep Think)입니다 (받은 값 길이 {}).",
                    raw.chars().count()
                )))
            }
        })
    }

    /// Parse an explicit effort argument. Accepts the same canonical values and aliases as
    /// [`Effort::parse`], but rejects empty or whitespace-only input.
    pub fn parse_strict(raw: &str) -> Result<Self, GeminiError> {
        if raw.trim().is_empty() {
            return Err(GeminiError::InvalidRequest(
                "추론 강도(effort) 값이 비어 있습니다: 쓸 수 있는 값은 auto, low, medium, high, deep(=Deep Think)입니다."
                    .to_string(),
            ));
        }
        Self::parse(raw)
    }

    /// Web enum name and protobuf number (`None` for [`Effort::Auto`]).
    pub fn web_level(self) -> Option<(&'static str, u64)> {
        match self {
            Self::Auto => None,
            Self::Standard => Some(("THINKING_LEVEL_STANDARD", 1)),
            Self::Extended => Some(("THINKING_LEVEL_EXTENDED", 2)),
            Self::DeepThink => Some(("THINKING_LEVEL_DEEP_THINK", 3)),
            Self::Medium => Some(("THINKING_LEVEL_MEDIUM", 4)),
        }
    }

    /// Canonical argument value (what [`Effort::parse`] reads back).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Standard => "low",
            Self::Medium => "medium",
            Self::Extended => "high",
            Self::DeepThink => "deep",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "기본(자동)",
            Self::Standard => "low",
            Self::Medium => "medium",
            Self::Extended => "high",
            Self::DeepThink => "Deep Think",
        }
    }
}

fn varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn pb_varint(field: u64, value: u64, out: &mut Vec<u8>) {
    varint(field << 3, out);
    varint(value, out);
}

fn pb_bytes(field: u64, data: &[u8], out: &mut Vec<u8>) {
    varint((field << 3) | 2, out);
    varint(data.len() as u64, out);
    out.extend_from_slice(data);
}

/// Identifiers needed to continue an existing Gemini web conversation thread.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadContinuation {
    pub conversation_id: String,
    pub parent_request_id: String,
    pub parent_response_id: String,
}

impl ThreadContinuation {
    /// True when all three identifiers are trimmed, non-empty, at most 200 bytes, and contain no
    /// control characters or whitespace.
    pub fn is_valid(&self) -> bool {
        let ok = |s: &str| {
            let t = s.trim();
            !t.is_empty()
                && t.len() == s.len()
                && t.len() <= 200
                && !t.chars().any(|c| c.is_control() || c.is_whitespace())
        };
        ok(&self.conversation_id)
            && ok(&self.parent_request_id)
            && ok(&self.parent_response_id)
    }
}

/// An image uploaded to Gemini's blob store and ready to attach to a turn request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedAttachment {
    pub file_name: String,
    pub mime_type: String,
    pub blob_id: String,
}

/// Build the `multipart/related` body expected by [`UPLOAD_URL`].
pub fn build_multipart_upload(file_name: &str, mime_type: &str, bytes: &[u8], boundary: &str) -> String {
    let cleaned: String = file_name
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\r' | '\n'))
        .collect();
    let trimmed = cleaned.trim();
    let safe_name = if trimmed.is_empty() { "image" } else { trimmed };
    let encoded = STANDARD.encode(bytes);
    format!(
        "--{boundary}\r\nContent-Type: text/plain\r\n\r\nFile name: {safe_name}\r\n--{boundary}\r\nContent-Type: {mime_type}\r\nContent-Transfer-Encoding: base64\r\n\r\n{encoded}\r\n--{boundary}--\r\n"
    )
}

/// Validate and extract the uploaded blob id returned by [`UPLOAD_URL`].
pub fn parse_upload_blob_id(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty()
        || trimmed.len() > 512
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let has_valid_prefix = trimmed
        .strip_prefix("/contrib_service/")
        .or_else(|| trimmed.strip_prefix("/contrib_service_pd/"))
        .is_some_and(|rest| !rest.is_empty());
    has_valid_prefix.then(|| trimmed.to_string())
}

/// Everything one turn needs besides the prompt. `model: None` lets the web pick its
/// default model (no `requestedModeId` is sent).
#[derive(Debug, Clone)]
pub struct TurnSpec<'a> {
    pub mode: AccountMode,
    pub model: Option<&'a WebModel>,
    pub effort: Effort,
    pub locale: &'a str,
    pub timezone: &'a str,
    pub continuation: Option<&'a ThreadContinuation>,
    pub attachments: &'a [UploadedAttachment],
}

/// `x-goog-ext-525001261-bin` turn header (protobuf, standard base64). Field layout from
/// 645ddce2 `build_ext_525001261`.
pub fn turn_ext_header(page: &PageContext, spec: &TurnSpec<'_>, turn_uuid: &str) -> String {
    let mut raw = Vec::new();
    pb_varint(1, 1, &mut raw);
    if let Some(m) = spec.model {
        pb_bytes(5, m.id.as_bytes(), &mut raw);
    }
    pb_bytes(7, spec.locale.as_bytes(), &mut raw);
    let mut packed = Vec::new();
    for id in CLIENT_CAPABILITY_IDS {
        varint(*id, &mut packed);
    }
    pb_bytes(9, &packed, &mut raw);
    let cat = spec.model.and_then(|m| m.mode_category).map_or(0, mode_category_number);
    if cat > 0 {
        pb_varint(15, cat, &mut raw);
    }
    if let Some((_, n)) = spec.effort.web_level() {
        pb_varint(16, n, &mut raw);
    }
    pb_bytes(17, turn_uuid.as_bytes(), &mut raw);
    let mut bl = Vec::new();
    pb_bytes(1, page.bl.as_bytes(), &mut bl);
    pb_bytes(18, &bl, &mut raw);
    pb_bytes(28, spec.timezone.as_bytes(), &mut raw);
    STANDARD.encode(raw)
}

/// GraphQL subscription body for one text turn (agent or plain chat).
pub fn turn_body(query_signature: &str, prompt: &str, spec: &TurnSpec<'_>, turn_id: &str) -> Value {
    let is_agent = spec.mode == AccountMode::Agent;
    let mut query = json!({ "text": prompt, "isZeroStatePrompt": false });
    if !spec.attachments.is_empty() {
        let list: Vec<Value> = spec
            .attachments
            .iter()
            .map(|att| {
                json!({
                    "name": att.file_name,
                    "blob": {
                        "fileType": "FILE_TYPE_IMAGE",
                        "mimeType": att.mime_type,
                        "blobId": att.blob_id,
                    }
                })
            })
            .collect();
        query["attachments"] = Value::Array(list);
    }
    let identifiers = match spec.continuation {
        Some(c) => json!({
            "conversationId": c.conversation_id,
            "parentRequestId": c.parent_request_id,
            "parentResponseId": c.parent_response_id,
        }),
        None => json!({}),
    };
    let mut request = json!({
        "query": query,
        "enableTokenStreaming": true,
        "disableQuiz": false,
        "clientCapabilities": ["AST", "MULTI_MODE_PICKER"],
        "isAgentChat": is_agent,
        "clientTurnId": turn_id,
        "identifiers": identifiers,
    });
    if is_agent {
        request["userSelectedFeatureMode"] = json!(AGENT_FEATURE_MODE);
    }
    if let Some(m) = spec.model {
        request["requestedModeId"] = json!(m.id);
        if let Some(cat) = m.mode_category {
            request["requestedModeCategory"] = json!(cat);
        }
    }
    if let Some((name, _)) = spec.effort.web_level() {
        request["requestedThinkingLevel"] = json!(name);
    }
    json!({
        "querySignature": query_signature,
        "variables": {
            "input": { "request": request, "clientTurnId": turn_id },
            "turnConnections": [],
            "sidebarConnections": [],
            "isAgentDirectMessage": false,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> PageContext {
        PageContext {
            bl: "boq_test_1".into(),
            f_sid: "-123".into(),
            at: "AT:tok".into(),
            rpc_prefix: RPC_PREFIX.into(),
            locale: "ko".into(),
            query_signature: None,
            agent_disabled: false,
            masked_email: String::new(),
            email_sha256: String::new(),
            upload_url: UPLOAD_URL.into(),
            push_id: String::new(),
            client_pctx: String::new(),
            usage_query_signature: None,
            islands_bundle_url: None,
        }
    }

    fn model() -> WebModel {
        WebModel {
            id: "m-fast".into(),
            title: "Fast".into(),
            description: String::new(),
            mode_category: Some("MODE_CATEGORY_FAST"),
        }
    }

    #[test]
    fn page_context_measured_or_explicit_failure() {
        let html = r#"<html lang="ko"><script>window.WIZ_global_data = {"cfb2h":"boq_test_1","FdrFJe":"-123","SNlM0e":"AT:tok","x":[1,2]};</script>"#;
        assert_eq!(parse_page_context(html).unwrap(), page());
        let html2 = r#"window.WIZ_global_data = {"cfb2h":"b","SNlM0e":"a","eptZe":"/u/1/_/BardChatUi/","TuX5cc":"en-GB",
            "TSDtV":"{\"flags\":{\"45829880\":false}}"}; x={"graphqlSubscriptionChatTransportSubscription":"abcdefghijklmnopqrstuvwxyz0123=="}"#;
        let p = parse_page_context(html2).unwrap();
        assert_eq!(p.rpc_prefix, "/u/1/_/BardChatUi");
        assert_eq!(p.locale, "en-GB");
        assert_eq!(p.query_signature.as_deref(), Some("abcdefghijklmnopqrstuvwxyz0123=="));
        assert!(p.agent_disabled);
        assert_eq!(parse_page_context("<html>sign in</html>"), Err(PageError::NotSignedIn));
        assert_eq!(
            parse_page_context(r#"window.WIZ_global_data = {"cfb2h":"b"};"#),
            Err(PageError::NotSignedIn)
        );
        assert_eq!(
            parse_page_context(r#"window.WIZ_global_data = {"SNlM0e":"a"};"#),
            Err(PageError::UnknownFormat("cfb2h"))
        );
        assert!(!format!("{:?}", page()).contains("AT:tok"));

        // `oPEP7c` is masked and hashed at once; neither the raw email nor the hash appears in Debug.
        let html_email = r#"<html lang="ko"><script>window.WIZ_global_data = {"cfb2h":"b","SNlM0e":"AT:secret","oPEP7c":"Alpha.User@Example.COM"};</script>"#;
        let pe = parse_page_context(html_email).unwrap();
        assert_eq!(pe.masked_email, "al…@example.com");
        assert_eq!(pe.email_sha256, hash_email("alpha.user@example.com"));
        let dbg = format!("{pe:?}");
        assert!(dbg.contains("al…@example.com"), "{dbg}");
        assert!(!dbg.contains("Alpha.User"), "{dbg}");
        assert!(!dbg.contains("alpha.user"), "{dbg}");
        assert!(!dbg.contains(&pe.email_sha256), "{dbg}");
        assert!(!dbg.contains("AT:secret"), "{dbg}");

        // Upload fields (`qKIAYe`, `Ylro7b`, `h1eoVe`): `h1eoVe` normalizes to `UPLOAD_URL`, and
        // `push_id` / `client_pctx` are never printed in Debug.
        let html_upload = r#"<html lang="ko"><script>window.WIZ_global_data = {"cfb2h":"b","SNlM0e":"AT:s","h1eoVe":"https://push.clients6.google.com/upload/","qKIAYe":"feeds/secret-push-id","Ylro7b":"secret-pctx-val"};</script>"#;
        let pu = parse_page_context(html_upload).unwrap();
        assert_eq!(pu.upload_url, UPLOAD_URL);
        assert_eq!(pu.push_id, "feeds/secret-push-id");
        assert_eq!(pu.client_pctx, "secret-pctx-val");
        let udbg = format!("{pu:?}");
        assert!(udbg.contains(UPLOAD_URL), "{udbg}");
        assert!(!udbg.contains("secret-push-id"), "{udbg}");
        assert!(!udbg.contains("secret-pctx-val"), "{udbg}");

        let html_evil_upload = r#"window.WIZ_global_data = {"cfb2h":"b","SNlM0e":"AT:s","h1eoVe":"https://evil.example/upload/"};"#;
        assert_eq!(parse_page_context(html_evil_upload).unwrap().upload_url, UPLOAD_URL);

        // UsagePageQuery signature and islands bundle URL are measured from page HTML;
        // `usage_query_signature` is never printed in Debug.
        let usage_sig = "UsAgEsIgNaTuRe0123456789abcdefgh==";
        let bundle_url = "https://www.gstatic.com/bg3/boq-bard-web/islands/assets/islands-abc123.js";
        let html_usage = format!(
            r#"<html lang="ko"><script src="{bundle_url}"></script><script>window.WIZ_global_data = {{"cfb2h":"b","SNlM0e":"AT:s"}}; const p={{"id":"usage:0","querySignature":"{usage_sig}"}};</script>"#
        );
        let p_usage = parse_page_context(&html_usage).unwrap();
        assert_eq!(p_usage.usage_query_signature.as_deref(), Some(usage_sig));
        assert_eq!(p_usage.islands_bundle_url.as_deref(), Some(bundle_url));
        assert!(!format!("{p_usage:?}").contains(usage_sig));
    }

    #[test]
    fn models_parsed_from_batchexecute() {
        let mut data = vec![Value::Null; 15];
        let mut item = vec![json!("m-fast"), json!("Fast"), json!("Quick answers")];
        item.resize(17, Value::Null);
        item.push(json!(1));
        data.push(json!([item, ["m-pro", "Pro", "Best"], [null, "skip", ""]]));
        let inner = Value::Array(data).to_string();
        let line = json!([["wrb.fr", MODELS_RPC_ID, inner, null, null, null, "generic"]]).to_string();
        let body = format!(")]}}'\n\n{}\n{line}\n", line.len());
        let models = parse_models_response(&body).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "m-fast");
        assert_eq!(models[0].mode_category, Some("MODE_CATEGORY_FAST"));
        assert_eq!(models[1].title, "Pro");
        assert_eq!(models[1].mode_category, None);
        assert_eq!(parse_models_response(")]}'\n[[\"er\",null]]"), None);
    }

    #[test]
    fn models_request_carries_page_values() {
        let (q, body) = models_request(&page(), AGENT_PATH, "en-US", 123456);
        assert!(q.contains("rpcids=otAQ7b") && q.contains("bl=boq_test_1") && q.contains("f.sid=-123"));
        assert!(q.contains("source-path=%2Fagent"));
        assert!(body.starts_with("f.req=") && body.contains("at=AT%3Atok"));

        let (q_chat, _) = models_request(&page(), CHAT_PATH, "ko", 654321);
        assert!(q_chat.contains("source-path=%2Fapp"));

        let (qv, bodyv) = vxubxb_request(&page(), AGENT_PATH, "en-US", 222333);
        assert!(qv.contains("rpcids=VxUbXb") && qv.contains("bl=boq_test_1") && qv.contains("f.sid=-123"));
        assert!(qv.contains("source-path=%2Fagent") && qv.contains("_reqid=222333"));
        assert!(bodyv.starts_with("f.req=") && bodyv.contains("VxUbXb") && bodyv.contains("at=AT%3Atok"));

        assert_eq!(thinking_level_name(1), Some("THINKING_LEVEL_STANDARD"));
        assert_eq!(thinking_level_name(2), Some("THINKING_LEVEL_EXTENDED"));
        assert_eq!(thinking_level_name(3), Some("THINKING_LEVEL_DEEP_THINK"));
        assert_eq!(thinking_level_name(4), Some("THINKING_LEVEL_MEDIUM"));
        assert_eq!(thinking_level_name(0), None);
        assert_eq!(thinking_level_name(99), None);
    }

    #[test]
    fn effort_parsing_is_strict() {
        assert_eq!(Effort::parse("").unwrap(), Effort::Auto);
        assert_eq!(Effort::parse("Deep Think").unwrap(), Effort::DeepThink);
        assert_eq!(Effort::parse("xhigh").unwrap(), Effort::DeepThink);
        assert_eq!(Effort::parse("high").unwrap(), Effort::Extended);
        assert_eq!(Effort::parse("turbo").unwrap_err().kind(), "invalid_request");
        assert_eq!(Effort::parse_strict("").unwrap_err().kind(), "invalid_request");
        assert_eq!(Effort::parse_strict("   ").unwrap_err().kind(), "invalid_request");
        assert_eq!(Effort::parse_strict("max").unwrap(), Effort::DeepThink);
        assert_eq!(Effort::parse_strict("deep-think").unwrap(), Effort::DeepThink);
        assert_eq!(Effort::parse_strict("turbo").unwrap_err().kind(), "invalid_request");
        for e in [Effort::Auto, Effort::Standard, Effort::Medium, Effort::Extended, Effort::DeepThink] {
            assert_eq!(Effort::parse(e.as_str()).unwrap(), e);
            assert_eq!(Effort::parse_strict(e.as_str()).unwrap(), e);
        }
        assert_eq!(mode_category_slug("MODE_CATEGORY_FAST").as_deref(), Some("fast"));
        assert_eq!(mode_category_slug("MODE_CATEGORY_PRO").as_deref(), Some("pro"));
        assert_eq!(mode_category_slug("MODE_CATEGORY_ULTRA").as_deref(), Some("ultra"));
        assert_eq!(mode_category_slug("MODE_CATEGORY_FLASH_LITE").as_deref(), Some("auto"));
        assert_eq!(mode_category_slug("MODE_CATEGORY_AUTO").as_deref(), Some("auto"));
        assert_eq!(mode_category_slug("MODE_CATEGORY_NEW_TIER").as_deref(), Some("new-tier"));
        assert_eq!(mode_category_label("MODE_CATEGORY_ULTRA").as_deref(), Some("Ultra"));
        assert_eq!(mode_category_label("MODE_CATEGORY_FLASH_LITE").as_deref(), Some("Flash Lite"));
        assert_eq!(mode_category_label("MODE_CATEGORY_NEW_TIER").as_deref(), Some("New Tier"));
    }

    #[test]
    fn agent_turn_payload_and_header() {
        let m = model();
        let spec = TurnSpec {
            mode: AccountMode::Agent,
            model: Some(&m),
            effort: Effort::DeepThink,
            locale: "ko",
            timezone: "UTC",
            continuation: None,
            attachments: &[],
        };
        let raw = STANDARD.decode(turn_ext_header(&page(), &spec, "u-1")).unwrap();
        assert_eq!(&raw[..2], &[0x08, 0x01]);
        assert!(raw.windows(6).any(|w| w == b"m-fast"));
        assert!(raw.windows(10).any(|w| w == b"boq_test_1"));
        // Field 16, varint: tag 128 encodes as 0x80 0x01, then the level 3.
        assert!(raw.windows(3).any(|w| w == [0x80, 0x01, 0x03]), "thinking level field");
        let body = turn_body(QUERY_SIGNATURE, "hi", &spec, "t-1");
        let req = &body["variables"]["input"]["request"];
        assert_eq!(req["query"]["text"], "hi");
        assert!(req["query"].get("attachments").is_none());
        assert_eq!(req["identifiers"], json!({}));
        assert_eq!(req["requestedModeId"], "m-fast");
        assert_eq!(req["isAgentChat"], true);
        assert_eq!(req["userSelectedFeatureMode"], AGENT_FEATURE_MODE);
        assert_eq!(req["requestedThinkingLevel"], "THINKING_LEVEL_DEEP_THINK");
        // No model: the web's default model, still the agent.
        let default = TurnSpec {
            model: None,
            effort: Effort::Auto,
            ..spec
        };
        let body = turn_body(QUERY_SIGNATURE, "hi", &default, "t-1");
        let req = &body["variables"]["input"]["request"];
        assert_eq!(req["isAgentChat"], true);
        assert_eq!(req["userSelectedFeatureMode"], AGENT_FEATURE_MODE);
        assert!(req.get("requestedModeId").is_none());
        assert!(req.get("requestedModeCategory").is_none());
        assert!(req.get("requestedThinkingLevel").is_none());
        let raw = STANDARD.decode(turn_ext_header(&page(), &default, "u-1")).unwrap();
        assert!(!raw.windows(6).any(|w| w == b"m-fast"));

        // Plain chat mode: `isAgentChat: false` and no `userSelectedFeatureMode` key.
        let chat = TurnSpec {
            mode: AccountMode::Chat,
            model: Some(&m),
            effort: Effort::Extended,
            locale: "ko",
            timezone: "UTC",
            continuation: None,
            attachments: &[],
        };
        let chat_body = turn_body(QUERY_SIGNATURE, "hello chat", &chat, "t-2");
        let chat_req = &chat_body["variables"]["input"]["request"];
        assert_eq!(chat_req["isAgentChat"], false);
        assert!(chat_req.get("userSelectedFeatureMode").is_none());
        assert_eq!(chat_req["requestedModeId"], "m-fast");
        assert_eq!(chat_req["requestedThinkingLevel"], "THINKING_LEVEL_EXTENDED");
    }

    #[test]
    fn multipart_upload_and_blob_id_validation() {
        let body = build_multipart_upload("shot\r\nX-Evil: 1.png", "image/png", b"PNGDATA", "b123");
        let expected = format!(
            "--b123\r\nContent-Type: text/plain\r\n\r\nFile name: shotX-Evil: 1.png\r\n--b123\r\nContent-Type: image/png\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n--b123--\r\n",
            STANDARD.encode(b"PNGDATA")
        );
        assert_eq!(body, expected);
        assert!(!body.contains("shot\r\nX-Evil"));

        assert_eq!(
            parse_upload_blob_id("  /contrib_service/ttl_1d/abc123 \n").as_deref(),
            Some("/contrib_service/ttl_1d/abc123")
        );
        assert_eq!(
            parse_upload_blob_id("/contrib_service_pd/xyz").as_deref(),
            Some("/contrib_service_pd/xyz")
        );
        let too_long = format!("/contrib_service/{}", "a".repeat(500));
        for bad in [
            "",
            "   ",
            "not-a-blob",
            "/contrib_service/",
            "/contrib_service_pd/",
            "/contrib_service/has space",
            "/contrib_service/has\nnewline",
            too_long.as_str(),
        ] {
            assert_eq!(parse_upload_blob_id(bad), None, "{bad}");
        }
    }

    #[test]
    fn turn_body_carries_thread_continuation_and_image_attachments() {
        let cont = ThreadContinuation {
            conversation_id: "c_abc".into(),
            parent_request_id: "r_123".into(),
            parent_response_id: "rc_456".into(),
        };
        assert!(cont.is_valid());
        assert!(!ThreadContinuation {
            conversation_id: " ".into(),
            ..cont.clone()
        }
        .is_valid());
        assert!(!ThreadContinuation {
            parent_request_id: "r 1".into(),
            ..cont.clone()
        }
        .is_valid());
        assert!(!ThreadContinuation {
            parent_response_id: "a".repeat(201),
            ..cont.clone()
        }
        .is_valid());

        let attachments = [UploadedAttachment {
            file_name: "shot.png".into(),
            mime_type: "image/png".into(),
            blob_id: "/contrib_service/ttl_1d/blob1".into(),
        }];
        let spec = TurnSpec {
            mode: AccountMode::Agent,
            model: None,
            effort: Effort::Auto,
            locale: "ko",
            timezone: "UTC",
            continuation: Some(&cont),
            attachments: &attachments,
        };
        let body = turn_body(QUERY_SIGNATURE, "이 이미지 분석해 줘", &spec, "t-9");
        let req = &body["variables"]["input"]["request"];
        assert_eq!(
            req["identifiers"],
            json!({
                "conversationId": "c_abc",
                "parentRequestId": "r_123",
                "parentResponseId": "rc_456",
            })
        );
        assert_eq!(
            req["query"]["attachments"],
            json!([{
                "name": "shot.png",
                "blob": {
                    "fileType": "FILE_TYPE_IMAGE",
                    "mimeType": "image/png",
                    "blobId": "/contrib_service/ttl_1d/blob1",
                }
            }])
        );
    }
}
