//! Byte-level SSE resilience helpers (`SseFramer` and synthetic `overloaded_error` event).
//!
//! Splits strictly on raw byte `\n\n` / `\r\n\r\n` boundaries so chunks ending in the middle
//! of multi-byte UTF-8 sequences (e.g., Korean characters) never corrupt text or desync buffers.

use regex::Regex;
use serde_json::json;
use std::sync::OnceLock;

/// Maximum buffered bytes before degrading to raw passthrough (4 MiB).
pub const SSE_MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
const MAX_TERMINAL_DATA_PARSE: usize = 2048;

const TERMINAL_EVENTS: &[&str] = &[
    "message_stop",
    "error",
    "response.completed",
    "response.failed",
    "response.incomplete",
];

pub fn is_event_stream(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"))
}

/// Build a well-formed, client-retryable Anthropic SSE error frame (`overloaded_error`).
pub fn sse_error_event(message: &str) -> String {
    let payload = json!({
        "type": "error",
        "error": {
            "type": "overloaded_error",
            "message": message,
        }
    });
    format!("event: error\ndata: {payload}\n\n")
}

/// Find the byte index immediately AFTER the last `\n\n` or `\r\n\r\n` in `buf[search_from..]`.
fn find_last_boundary(buf: &[u8], search_from: usize) -> Option<usize> {
    let slice = &buf[search_from..];
    let mut best: Option<usize> = None;

    if slice.len() >= 2 {
        for i in (0..=slice.len() - 2).rev() {
            if slice[i] == b'\n' && slice[i + 1] == b'\n' {
                best = Some(search_from + i + 2);
                break;
            }
        }
    }
    if slice.len() >= 4 {
        for i in (0..=slice.len() - 4).rev() {
            if &slice[i..i + 4] == b"\r\n\r\n" {
                let candidate = search_from + i + 4;
                best = Some(best.map_or(candidate, |b| b.max(candidate)));
                break;
            }
        }
    }
    best
}

/// Incremental byte-level SSE frame buffer.
#[derive(Debug)]
pub struct SseFramer {
    max_buffered_bytes: usize,
    pending: Vec<u8>,
    pub saw_terminal: bool,
    pub saw_response_completed: bool,
    pub passthrough: bool,
    raw_tail: Vec<u8>,
}

impl Default for SseFramer {
    fn default() -> Self {
        Self::new(SSE_MAX_FRAME_BYTES)
    }
}

impl SseFramer {
    pub fn new(max_buffered_bytes: usize) -> Self {
        Self {
            max_buffered_bytes,
            pending: Vec::new(),
            saw_terminal: false,
            saw_response_completed: false,
            passthrough: false,
            raw_tail: Vec::new(),
        }
    }

    /// Feed raw upstream bytes. Returns contiguous whole SSE frames safe to forward,
    /// or `None` while a partial frame is still accumulating.
    pub fn push(&mut self, chunk: &[u8]) -> Option<Vec<u8>> {
        if chunk.is_empty() {
            return None;
        }
        if self.passthrough {
            self.scan_raw(chunk);
            return Some(chunk.to_vec());
        }

        let search_from = self.pending.len().saturating_sub(3);
        self.pending.extend_from_slice(chunk);

        let end = find_last_boundary(&self.pending, search_from);
        let Some(end) = end else {
            if self.pending.len() > self.max_buffered_bytes {
                self.passthrough = true;
                let out = std::mem::take(&mut self.pending);
                self.scan_raw(&out);
                return Some(out);
            }
            return None;
        };

        let remainder = self.pending.split_off(end);
        let out = std::mem::replace(&mut self.pending, remainder);
        // Boundaries are ASCII `\n\n` / `\r\n\r\n`, so `out` never splits a UTF-8 codepoint.
        let text = String::from_utf8_lossy(&out);
        self.scan_frames(&text);
        Some(out)
    }

    /// Take any buffered partial trailing bytes at stream end.
    pub fn take_pending(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    fn scan_frames(&mut self, text: &str) {
        if self.saw_terminal {
            return;
        }
        let normalized = text.replace("\r\n", "\n");
        for block in normalized.split("\n\n") {
            if block.is_empty() {
                continue;
            }
            let mut last_event: Option<&str> = None;
            let mut data_lines: Vec<&str> = Vec::new();
            for line in block.split('\n') {
                if let Some(rest) = line.strip_prefix("event:") {
                    let v = rest.strip_prefix(' ').or_else(|| rest.strip_prefix('\t')).unwrap_or(rest);
                    last_event = Some(v.trim());
                } else if let Some(rest) = line.strip_prefix("data:") {
                    let v = rest.strip_prefix(' ').or_else(|| rest.strip_prefix('\t')).unwrap_or(rest);
                    data_lines.push(v);
                }
            }
            if let Some(event_name) = last_event {
                if event_name == "response.completed" {
                    self.saw_response_completed = true;
                }
                if TERMINAL_EVENTS.contains(&event_name) {
                    self.saw_terminal = true;
                    return;
                }
                continue;
            }
            if data_lines.is_empty() {
                continue;
            }
            let joined = data_lines.join("\n");
            let data = joined.trim();
            if data == "[DONE]" {
                self.saw_terminal = true;
                return;
            }
            if data.len() > MAX_TERMINAL_DATA_PARSE || !data.starts_with('{') {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(data) {
                if let Some(kind) = val.get("type").and_then(|v| v.as_str()) {
                    if kind == "response.completed" {
                        self.saw_response_completed = true;
                    }
                    if TERMINAL_EVENTS.contains(&kind) {
                        self.saw_terminal = true;
                        return;
                    }
                }
            }
        }
    }

    fn scan_raw(&mut self, chunk: &[u8]) {
        if self.saw_terminal {
            return;
        }
        let mut combined = Vec::with_capacity(self.raw_tail.len() + chunk.len());
        combined.extend_from_slice(&self.raw_tail);
        combined.extend_from_slice(chunk);
        // Same patterns as `_scanRaw` in `src/sse.js`: one optional space or tab after the colon,
        // trailing spaces/tabs before the line end, and `\n` or `\r\n` line endings.
        static RAW_PATTERNS: OnceLock<(Regex, Regex, Regex)> = OnceLock::new();
        let (completed_re, terminal_re, done_re) = RAW_PATTERNS.get_or_init(|| {
            (
                Regex::new(r"\r?\n\r?\nevent:[ \t]?response\.completed[ \t]*\r?\n").unwrap(),
                Regex::new(
                    r"\r?\n\r?\nevent:[ \t]?(?:message_stop|error|response\.(?:completed|failed|incomplete))[ \t]*\r?\n",
                )
                .unwrap(),
                Regex::new(r"\r?\ndata:[ \t]?\[DONE\]").unwrap(),
            )
        });
        let hay = String::from_utf8_lossy(&combined);
        if completed_re.is_match(&hay) {
            self.saw_response_completed = true;
        }
        if terminal_re.is_match(&hay) || done_re.is_match(&hay) {
            self.saw_terminal = true;
        }
        let keep = combined.len().min(64);
        self.raw_tail = combined[combined.len() - keep..].to_vec();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_korean_utf8_split_across_chunks_without_corruption() {
        let mut framer = SseFramer::default();
        let full = "event: content_block_delta\ndata: {\"text\":\"안녕하세요 수야랩스 한글 테스트\"}\n\nevent: message_stop\ndata: {}\n\n";
        let bytes = full.as_bytes();
        // Split right inside a 3-byte UTF-8 Korean character!
        let mut collected = Vec::new();
        for chunk in bytes.chunks(5) {
            if let Some(out) = framer.push(chunk) {
                collected.extend_from_slice(&out);
            }
        }
        assert_eq!(collected, bytes);
        assert_eq!(String::from_utf8(collected).unwrap(), full);
        assert!(framer.saw_terminal);
        assert_eq!(framer.pending_len(), 0);
    }

    #[test]
    fn buffers_partial_frame_and_generates_synthetic_overloaded_error() {
        let mut framer = SseFramer::default();
        let part1 = b"event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: content_block_delta\ndata: {\"partial\":";
        let out = framer.push(part1).unwrap();
        assert_eq!(out, b"event: message_start\ndata: {\"type\":\"message_start\"}\n\n");
        assert!(!framer.saw_terminal);
        assert!(framer.pending_len() > 0);

        let err_frame = sse_error_event("Upstream connection closed mid-stream");
        assert!(err_frame.starts_with("event: error\ndata: "));
        assert!(err_frame.contains("\"overloaded_error\""));
        assert!(err_frame.ends_with("\n\n"));
    }

    #[test]
    fn tracks_openai_response_completed_and_done() {
        let mut f1 = SseFramer::default();
        let _ = f1.push(b"data: {\"type\":\"response.completed\"}\n\n");
        assert!(f1.saw_terminal);
        assert!(f1.saw_response_completed);

        let mut f2 = SseFramer::default();
        let _ = f2.push(b"data: [DONE]\r\n\r\n");
        assert!(f2.saw_terminal);
    }

    /// A framer already degraded to raw passthrough (frame larger than its buffer).
    fn passthrough_framer() -> SseFramer {
        let mut f = SseFramer::new(8);
        let out = f.push(b"data: {\"partial\":\"0123456789\"}").unwrap();
        assert!(!out.is_empty());
        assert!(f.passthrough);
        assert!(!f.saw_terminal);
        f
    }

    #[test]
    fn passthrough_scan_accepts_tab_and_trailing_whitespace_like_js() {
        for chunk in [
            &b"\n\nevent:\tmessage_stop\ndata: {}\n\n"[..],
            b"\n\nevent: message_stop \t\r\ndata: {}\r\n\r\n",
            b"\r\n\r\nevent:error\r\ndata: {}\r\n\r\n",
            b"\n\nevent:\tresponse.failed  \ndata: {}\n\n",
            b"\ndata:\t[DONE]\n\n",
        ] {
            let mut f = passthrough_framer();
            let _ = f.push(chunk);
            assert!(f.saw_terminal, "{:?}", String::from_utf8_lossy(chunk));
        }

        let mut f = passthrough_framer();
        let _ = f.push(b"\n\nevent:\tresponse.completed \n");
        assert!(f.saw_terminal);
        assert!(f.saw_response_completed);

        // A marker split across chunks is still seen through the carried tail.
        let mut f = passthrough_framer();
        let _ = f.push(b"\n\nevent:\tmessage_");
        assert!(!f.saw_terminal);
        let _ = f.push(b"stop\t\n");
        assert!(f.saw_terminal);

        // Not terminal: two spaces after the colon, a longer event name, or text inside data.
        for chunk in [
            &b"\n\nevent:  message_stop\n"[..],
            b"\n\nevent: message_stopped\n",
            b"\ndata: {\"text\":\"event: message_stop\"}\n\n",
        ] {
            let mut f = passthrough_framer();
            let _ = f.push(chunk);
            assert!(!f.saw_terminal, "{:?}", String::from_utf8_lossy(chunk));
        }
    }
}
