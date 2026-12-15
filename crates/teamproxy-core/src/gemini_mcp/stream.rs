//! Incremental parser for the Gemini web turn stream and the per-frame snapshot.
//!
//! Third-party notice — a Rust port of `GraphQLArrayStreamParser`, `_extract_ast_text`,
//! `_pick_selected_model_response` and `extract_frame_snapshot` from `src/agx_cli.py` in
//! xsser/agx at commit 645ddce2e779b35cbb9891b8cc3527e7ec3777bc (MIT License; full notice in
//! `protocol.rs`).
//!
//! The web answers a turn with a JSON array of frames (`[{...},{...}, ...]`, optionally behind a
//! `)]}'` line). Each frame carries the whole answer so far (a cumulative snapshot), so the
//! caller turns snapshots into deltas.
//!
//! Only the answer text, the phase, conversation/turn identifiers and numeric error codes leave
//! this module: thoughts, tool calls, internal metadata and upstream error text (which could echo
//! request data) do not.

use serde_json::Value;

use super::protocol::TERMINAL_PHASES;
use super::usage::QuotaScope;

/// Web error code treated as a rotated/expired sign-in (645ddce2 `_has_auth_expiry_error`).
pub const SESSION_EXPIRED_CODE: i64 = 1061;
/// Numeric web error codes indicating Remy agent quota exhaustion.
pub const AGENT_QUOTA_CODES: &[i64] = &[1173, 1023];
/// Numeric web error codes indicating general query/rate quota exhaustion.
pub const QUERY_QUOTA_CODES: &[i64] = &[8, 429, 1008, 1030, 1037, 1055, 1069, 1087];
/// Numeric web error codes indicating transient server overload.
pub const OVERLOAD_CODES: &[i64] = &[1088, 1095, 1155, 1159];

/// Semantic classification of numeric Gemini web stream error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamErrorClass {
    SessionExpired,
    QuotaExhausted(QuotaScope),
    Overloaded,
    Upstream,
}

/// Classify numeric Gemini web error codes with explicit precedence:
/// `1061` (session expired) → agent quota → query quota → overload → generic upstream.
pub fn classify_error_codes(codes: &[i64]) -> StreamErrorClass {
    if codes.contains(&SESSION_EXPIRED_CODE) {
        return StreamErrorClass::SessionExpired;
    }
    if codes.iter().any(|c| AGENT_QUOTA_CODES.contains(c)) {
        return StreamErrorClass::QuotaExhausted(QuotaScope::Agent);
    }
    if codes.iter().any(|c| QUERY_QUOTA_CODES.contains(c)) {
        return StreamErrorClass::QuotaExhausted(QuotaScope::Query);
    }
    if codes.iter().any(|c| OVERLOAD_CODES.contains(c)) {
        return StreamErrorClass::Overloaded;
    }
    StreamErrorClass::Upstream
}

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_PREFIX_BYTES: usize = 4096;

/// Byte-level incremental frame splitter. JSON structure is ASCII, so splitting on bytes keeps
/// every multi-byte UTF-8 sequence inside one frame.
#[derive(Default)]
pub struct FrameParser {
    started: bool,
    done: bool,
    prefix: Vec<u8>,
    item: Vec<u8>,
    depth: usize,
    in_string: bool,
    escaped: bool,
    /// The stream broke the expected format (not a frame array, oversized frame, bad JSON).
    failed: bool,
}

enum Start {
    /// Index where frame scanning begins.
    At(usize),
    /// Only a (possibly split) prefix so far — wait for more bytes.
    NeedMore,
    /// The bytes cannot start a frame stream (e.g. an HTML login page).
    Invalid,
}

impl FrameParser {
    pub fn failed(&self) -> bool {
        self.failed
    }

    pub fn done(&self) -> bool {
        self.done
    }

    /// Feed bytes; returns every complete frame object.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Value> {
        let mut out = Vec::new();
        if self.done || self.failed {
            return out;
        }
        let owned;
        let mut data = chunk;
        if !self.started {
            self.prefix.extend_from_slice(chunk);
            match self.find_start() {
                Start::NeedMore => {
                    if self.prefix.len() > MAX_PREFIX_BYTES {
                        self.failed = true;
                    }
                    return out;
                }
                Start::Invalid => {
                    self.failed = true;
                    return out;
                }
                Start::At(start) => {
                    owned = self.prefix.split_off(start);
                    self.prefix.clear();
                    self.started = true;
                    data = &owned;
                }
            }
        }
        for &b in data {
            if self.done || self.failed {
                break;
            }
            if self.depth > 0 {
                self.scan_in_item(b, &mut out);
                continue;
            }
            match b {
                b' ' | b'\t' | b'\r' | b'\n' | b',' => {}
                b']' => self.done = true,
                b'{' => {
                    self.item.clear();
                    self.item.push(b);
                    self.depth = 1;
                    self.in_string = false;
                    self.escaped = false;
                }
                _ => self.failed = true,
            }
        }
        out
    }

    fn scan_in_item(&mut self, b: u8, out: &mut Vec<Value>) {
        self.item.push(b);
        if self.item.len() > MAX_FRAME_BYTES {
            self.failed = true;
            return;
        }
        if self.in_string {
            if self.escaped {
                self.escaped = false;
            } else if b == b'\\' {
                self.escaped = true;
            } else if b == b'"' {
                self.in_string = false;
            }
            return;
        }
        match b {
            b'"' => self.in_string = true,
            b'{' | b'[' => self.depth += 1,
            b'}' | b']' => {
                self.depth -= 1;
                if self.depth == 0 {
                    let raw = std::mem::take(&mut self.item);
                    match serde_json::from_slice::<Value>(&raw) {
                        Ok(v) if v.is_object() => out.push(v),
                        _ => self.failed = true,
                    }
                }
            }
            _ => {}
        }
    }

    /// Where frames start: after an optional `)]}'` line and optional length-prefix digits, at
    /// the opening `[` (scan from after it) or at a bare `{`. A split prefix waits; anything else
    /// is an unknown format.
    fn find_start(&self) -> Start {
        let p = &self.prefix;
        let mut i = 0;
        while i < p.len() && p[i].is_ascii_whitespace() {
            i += 1;
        }
        let xssi = b")]}'";
        let rest = &p[i..];
        if rest.len() < xssi.len() && xssi.starts_with(rest) && !rest.is_empty() {
            return Start::NeedMore;
        }
        if rest.starts_with(xssi) {
            match rest.iter().position(|&b| b == b'\n') {
                Some(nl) => i += nl + 1,
                None => return Start::NeedMore,
            }
        }
        while i < p.len() {
            match p[i] {
                b'[' => return Start::At(i + 1),
                b'{' => return Start::At(i),
                c if c.is_ascii_whitespace() || c.is_ascii_digit() => i += 1,
                _ => return Start::Invalid,
            }
        }
        Start::NeedMore
    }
}

/// What one frame says about the turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameSnapshot {
    pub phase: String,
    /// The frame carried an error (top-level `errors`/`error` or `generate.error`).
    pub has_error: bool,
    /// Numeric error codes only (no upstream text, which could echo request data).
    pub error_codes: Vec<i64>,
    /// Cumulative answer text so far (empty when the frame has none).
    pub text: String,
    /// Model the web says answered (`modelAttributionName`).
    pub model_attribution: String,
    /// Conversation id reported by the web on this frame, if any.
    pub conversation_id: String,
    /// Request id reported by the web on this frame, if any.
    pub request_id: String,
    /// Selected response id reported by the web on this frame, if any.
    pub response_id: String,
}

impl FrameSnapshot {
    pub fn is_terminal(&self) -> bool {
        TERMINAL_PHASES.contains(&self.phase.as_str())
    }

    /// The web stopped to ask the user for something (confirmation, permission, sign-in,
    /// payment) or handed the turn elsewhere. Never answered on the user's behalf.
    pub fn needs_user_action(&self) -> bool {
        matches!(self.phase.as_str(), "REQUIRES_CLIENT_ACTION" | "HANDED_OFF")
    }
}

fn note_error(snap: &mut FrameSnapshot, v: &Value) {
    match v {
        Value::Null => {}
        Value::String(s) if s.trim().is_empty() => {}
        Value::Array(list) => list.iter().for_each(|e| note_error(snap, e)),
        _ => {
            snap.has_error = true;
            if let Some(code) = v.get("code").and_then(Value::as_i64) {
                snap.error_codes.push(code);
            }
        }
    }
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

fn trimmed_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn pick_selected_response(resp: &Value) -> Option<&Value> {
    let list = resp.get("modelResponses")?.as_array()?;
    if let Some(sel) = str_of(resp, "selectedResponseId") {
        if let Some(found) = list
            .iter()
            .find(|i| i.get("responseId").and_then(Value::as_str) == Some(sel))
        {
            return Some(found);
        }
    }
    list.iter().find(|i| i.is_object())
}

const AST_SKIP_KEYS: &[&str] = &[
    "__typename",
    "id",
    "sourceItemId",
    "conversationId",
    "requestId",
    "responseId",
    "clientTurnId",
    "draftId",
    "resumeToken",
    "language",
    "mimeType",
    "url",
    "uri",
    "href",
];

/// Answer text out of `selectedParsedResponse.constrainedChildren` (structured answers that
/// carry no `markdownResponse`).
fn ast_text(node: &Value, parts: &mut Vec<String>, top_level: bool) {
    match node {
        Value::Object(o) => {
            for key in ["markdownResponse", "markdown", "displayText", "code"] {
                if let Some(s) = o.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    parts.push(s.to_string());
                    return;
                }
            }
            match o.get("text") {
                Some(Value::String(s)) if !s.is_empty() => {
                    parts.push(s.clone());
                    return;
                }
                Some(t @ (Value::Object(_) | Value::Array(_))) => {
                    ast_text(t, parts, false);
                    return;
                }
                _ => {}
            }
            for (k, v) in o {
                if !AST_SKIP_KEYS.contains(&k.as_str()) && (v.is_object() || v.is_array()) {
                    ast_text(v, parts, false);
                }
            }
        }
        Value::Array(list) => {
            for item in list {
                let before = parts.len();
                ast_text(item, parts, false);
                if top_level
                    && parts.len() > before
                    && parts.last().is_some_and(|p| !p.is_empty() && !p.ends_with('\n'))
                {
                    parts.push("\n".to_string());
                }
            }
        }
        _ => {}
    }
}

fn response_text(chosen: &Value) -> Option<String> {
    if let Some(md) = str_of(chosen, "markdownResponse") {
        return Some(md.to_string());
    }
    match chosen.get("textResponse") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(tr) => str_of(tr, "text").map(str::to_string),
        None => None,
    }
}

/// Read one frame (`{"data":{"generate":{...}}}` plus optional `errors`/`error`).
pub fn frame_snapshot(frame: &Value) -> FrameSnapshot {
    let mut snap = FrameSnapshot::default();
    if let Some(e) = frame.get("errors") {
        note_error(&mut snap, e);
    }
    if let Some(e) = frame.get("error") {
        note_error(&mut snap, e);
    }
    let Some(gen) = frame.get("data").and_then(|d| d.get("generate")) else {
        return snap;
    };
    if let Some(p) = str_of(gen, "phase") {
        snap.phase = p.to_string();
    }
    if let Some(e) = gen.get("error") {
        note_error(&mut snap, e);
    }
    if let Some(cid) = trimmed_str(gen.get("conversationId"))
        .or_else(|| trimmed_str(gen.pointer("/conversation/conversationId")))
    {
        snap.conversation_id = cid;
    }
    if let Some(rid) = trimmed_str(gen.get("requestId")) {
        snap.request_id = rid;
    }
    let Some(turn) = gen.get("turn").filter(|t| t.is_object()) else {
        return snap;
    };
    if snap.conversation_id.is_empty() {
        if let Some(cid) = trimmed_str(turn.pointer("/currentTurnIdentifiers/conversationId")) {
            snap.conversation_id = cid;
        }
    }
    if snap.request_id.is_empty() {
        if let Some(rid) = trimmed_str(turn.pointer("/currentTurnIdentifiers/requestId")) {
            snap.request_id = rid;
        }
    }
    let resp = turn.get("response").filter(|r| r.is_object()).unwrap_or(turn);
    if let Some(rcid) = trimmed_str(resp.get("selectedResponseId")) {
        snap.response_id = rcid;
    }
    if let Some(m) = str_of(resp, "modelAttributionName") {
        snap.model_attribution = m.trim().to_string();
    }
    if let Some(chosen) = pick_selected_response(resp) {
        if snap.response_id.is_empty() {
            if let Some(rcid) = trimmed_str(chosen.get("responseId")) {
                snap.response_id = rcid;
            }
        }
        if let Some(m) = str_of(chosen, "modelAttributionName") {
            snap.model_attribution = m.trim().to_string();
        }
        if let Some(t) = response_text(chosen) {
            snap.text = t;
        }
    }
    if snap.text.is_empty() {
        if let Some(children) = resp
            .get("selectedParsedResponse")
            .and_then(|s| s.get("constrainedChildren"))
            .filter(|c| c.is_array())
        {
            let mut parts = Vec::new();
            ast_text(children, &mut parts, true);
            snap.text = parts.concat().trim().to_string();
        }
    }
    snap
}

/// Turns cumulative snapshots into appended text. A snapshot that rewrites earlier text (not a
/// continuation of what was already sent) is reported, never silently mixed in.
#[derive(Default)]
pub struct DeltaTracker {
    sent: String,
    diverged: bool,
}

impl DeltaTracker {
    /// The new suffix to send for `snapshot`, if any.
    pub fn next(&mut self, snapshot: &str) -> Option<String> {
        if snapshot.is_empty() || snapshot.len() <= self.sent.len() {
            if !snapshot.is_empty() && !self.sent.starts_with(snapshot) {
                self.diverged = true;
            }
            return None;
        }
        if !snapshot.starts_with(&self.sent) {
            self.diverged = true;
            return None;
        }
        let delta = snapshot[self.sent.len()..].to_string();
        self.sent = snapshot.to_string();
        Some(delta)
    }

    pub fn sent(&self) -> &str {
        &self.sent
    }

    pub fn diverged(&self) -> bool {
        self.diverged
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame(phase: &str, text: &str) -> Value {
        json!({"data":{"generate":{"phase":phase,"turn":{"response":{
            "selectedResponseId":"r1",
            "modelResponses":[{"responseId":"r0","markdownResponse":"wrong"},
                              {"responseId":"r1","markdownResponse":text,"modelAttributionName":"Pro"}]}}}}})
    }

    #[test]
    fn frames_split_across_any_chunking() {
        let body = format!(
            ")]}}'\n[{},{}, {}]",
            frame("STREAMING", "안녕"),
            frame("STREAMING", "안녕하세요 {\"x\":\"]\"}"),
            frame("COMPLETED", "안녕하세요 {\"x\":\"]\"} 끝")
        );
        let bytes = body.as_bytes();
        for step in [1, 2, 3, 7, bytes.len()] {
            let mut p = FrameParser::default();
            let mut frames = Vec::new();
            for c in bytes.chunks(step) {
                frames.extend(p.push(c));
            }
            assert_eq!(frames.len(), 3, "step {step}");
            assert!(p.done() && !p.failed());
            let last = frame_snapshot(&frames[2]);
            assert_eq!(last.text, "안녕하세요 {\"x\":\"]\"} 끝");
            assert_eq!(last.model_attribution, "Pro");
            assert!(last.is_terminal());
        }
    }

    #[test]
    fn split_prefix_waits_but_wrong_first_byte_fails_at_once() {
        let mut p = FrameParser::default();
        assert!(p.push(b")]").is_empty());
        assert!(!p.failed(), "a split anti-XSSI prefix waits");
        assert!(p.push(b"}'\n").is_empty());
        assert!(!p.failed());
        assert_eq!(p.push(br#"[{"a":1}]"#).len(), 1);
        assert!(p.done());

        let mut p = FrameParser::default();
        p.push(b"<");
        assert!(p.failed(), "an HTML page is an unknown format at the first byte");
        let mut p = FrameParser::default();
        p.push(b"[{\"a\":1}, oops");
        assert!(p.failed());
    }

    #[test]
    fn ast_only_answer_is_recovered() {
        let f = json!({"data":{"generate":{"phase":"COMPLETED","turn":{"response":{
            "selectedParsedResponse":{"constrainedChildren":[
                {"__typename":"P","id":"x1","text":"첫 줄"},
                {"contents":[{"displayText":"둘째 줄"}], "url":"https://skip.example"}
            ]}}}}}});
        let s = frame_snapshot(&f);
        assert_eq!(s.text, "첫 줄\n둘째 줄");
        // A markdown answer still wins over the AST.
        let f2 = json!({"data":{"generate":{"turn":{"response":{
            "modelResponses":[{"markdownResponse":"md"}],
            "selectedParsedResponse":{"constrainedChildren":[{"text":"ast"}]}}}}}});
        assert_eq!(frame_snapshot(&f2).text, "md");
    }

    #[test]
    fn errors_keep_codes_not_text() {
        let f = json!({"errors":[{"message":"bad __Secure-1PSID=leak","code":1061}],
                       "data":{"generate":{"phase":"FAILED","error":{"message":"x"}}}});
        let s = frame_snapshot(&f);
        assert!(s.has_error);
        assert_eq!(s.error_codes, vec![1061]);
        assert!(!format!("{s:?}").contains("leak"));
        assert!(s.is_terminal());
        let ok = frame_snapshot(&json!({"data":{"generate":{"phase":"STREAMING","error":null}}}));
        assert!(!ok.has_error);
    }

    #[test]
    fn action_phases_need_the_user() {
        for p in ["REQUIRES_CLIENT_ACTION", "HANDED_OFF"] {
            let s = frame_snapshot(&frame(p, "partial"));
            assert!(s.needs_user_action() && s.is_terminal());
        }
        assert!(!frame_snapshot(&frame("COMPLETED", "x")).needs_user_action());
    }

    #[test]
    fn deltas() {
        let mut d = DeltaTracker::default();
        assert_eq!(d.next("ab").as_deref(), Some("ab"));
        assert_eq!(d.next("ab"), None);
        assert_eq!(d.next("abc").as_deref(), Some("c"));
        assert!(!d.diverged());
        assert_eq!(d.next("xyz1"), None);
        assert!(d.diverged());
        assert_eq!(d.sent(), "abc");
    }

    #[test]
    fn extracts_thread_identifiers_from_primary_and_fallback_locations() {
        // Primary locations: generate.conversationId, generate.requestId, response.selectedResponseId.
        let primary = json!({
            "data": {
                "generate": {
                    "phase": "COMPLETED",
                    "conversationId": " c_top_1 ",
                    "requestId": " r_top_1 ",
                    "turn": {
                        "currentTurnIdentifiers": {
                            "conversationId": "c_turn_ignored",
                            "requestId": "r_turn_ignored"
                        },
                        "response": {
                            "selectedResponseId": " rc_sel_1 ",
                            "modelResponses": [
                                {"responseId": "rc_other", "markdownResponse": "no"},
                                {"responseId": "rc_sel_1", "markdownResponse": "yes"}
                            ]
                        }
                    }
                }
            }
        });
        let s1 = frame_snapshot(&primary);
        assert_eq!(s1.conversation_id, "c_top_1");
        assert_eq!(s1.request_id, "r_top_1");
        assert_eq!(s1.response_id, "rc_sel_1");

        // Fallback 1: generate.conversation.conversationId, turn.currentTurnIdentifiers.requestId,
        // and selected modelResponse.responseId when selectedResponseId is blank.
        let fb1 = json!({
            "data": {
                "generate": {
                    "phase": "COMPLETED",
                    "conversationId": "   ",
                    "conversation": {"conversationId": "c_nested_2"},
                    "turn": {
                        "currentTurnIdentifiers": {
                            "conversationId": "c_turn_ignored",
                            "requestId": "r_turn_2"
                        },
                        "response": {
                            "selectedResponseId": " ",
                            "modelResponses": [
                                {"responseId": "rc_item_2", "markdownResponse": "ok"}
                            ]
                        }
                    }
                }
            }
        });
        let s2 = frame_snapshot(&fb1);
        assert_eq!(s2.conversation_id, "c_nested_2");
        assert_eq!(s2.request_id, "r_turn_2");
        assert_eq!(s2.response_id, "rc_item_2");

        // Fallback 2: turn.currentTurnIdentifiers.conversationId when generate has none.
        let fb2 = json!({
            "data": {
                "generate": {
                    "phase": "STREAMING",
                    "turn": {
                        "currentTurnIdentifiers": {
                            "conversationId": "c_turn_3",
                            "requestId": "r_turn_3"
                        },
                        "response": {
                            "modelResponses": [{"responseId": "rc_3", "markdownResponse": "hi"}]
                        }
                    }
                }
            }
        });
        let s3 = frame_snapshot(&fb2);
        assert_eq!(s3.conversation_id, "c_turn_3");
        assert_eq!(s3.request_id, "r_turn_3");
        assert_eq!(s3.response_id, "rc_3");

        // Error frame without `turn` still keeps generate-level conversationId and error codes.
        let failed = json!({
            "data": {
                "generate": {
                    "phase": "FAILED",
                    "conversationId": "c_old",
                    "error": {"code": 5}
                }
            }
        });
        let s4 = frame_snapshot(&failed);
        assert_eq!(s4.phase, "FAILED");
        assert_eq!(s4.conversation_id, "c_old");
        assert!(s4.has_error);
        assert_eq!(s4.error_codes, vec![5]);
    }

    #[test]
    fn classify_error_codes_maps_every_code_and_precedence() {
        assert_eq!(classify_error_codes(&[1061]), StreamErrorClass::SessionExpired);
        for code in [1173, 1023] {
            assert_eq!(
                classify_error_codes(&[code]),
                StreamErrorClass::QuotaExhausted(QuotaScope::Agent),
                "code {code}"
            );
        }
        for code in [8, 429, 1008, 1030, 1037, 1055, 1069, 1087] {
            assert_eq!(
                classify_error_codes(&[code]),
                StreamErrorClass::QuotaExhausted(QuotaScope::Query),
                "code {code}"
            );
        }
        for code in [1088, 1095, 1155, 1159] {
            assert_eq!(classify_error_codes(&[code]), StreamErrorClass::Overloaded, "code {code}");
        }
        for codes in [&[][..], &[13], &[500]] {
            assert_eq!(classify_error_codes(codes), StreamErrorClass::Upstream, "{codes:?}");
        }
        // Precedence: SessionExpired > Agent > Query > Overloaded.
        assert_eq!(
            classify_error_codes(&[8, 1173]),
            StreamErrorClass::QuotaExhausted(QuotaScope::Agent)
        );
        assert_eq!(classify_error_codes(&[1061, 1037]), StreamErrorClass::SessionExpired);
        assert_eq!(
            classify_error_codes(&[1088, 1037]),
            StreamErrorClass::QuotaExhausted(QuotaScope::Query)
        );
        assert_eq!(
            classify_error_codes(&[1088, 1023, 1037, 1061]),
            StreamErrorClass::SessionExpired
        );
    }
}
