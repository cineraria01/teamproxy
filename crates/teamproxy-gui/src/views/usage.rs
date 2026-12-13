//! "AI 사용량" screen: cumulative proxy usage across the six pools and per account.

use crate::backend::{PoolUsageSummary, UsageSource};
use crate::state::{AppState, Message};
use iced::widget::{column, text};
use iced::Element;

pub fn view(_state: &AppState) -> Element<'_, Message> {
    column![text("AI 사용량")].into()
}

// ── Shared formatting (also used by the dashboard) ─────────────────────────

/// `1234567` → `1,234,567`.
pub fn fmt_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Short Korean units for headline numbers: `9,999` / `1.2만` / `3.4억` / `5.6조`.
pub fn fmt_compact(n: u64) -> String {
    const UNITS: [(u64, &str); 3] = [
        (1_000_000_000_000, "조"),
        (100_000_000, "억"),
        (10_000, "만"),
    ];
    for (base, unit) in UNITS {
        if n >= base {
            let whole = n / base;
            let tenth = (n % base) / (base / 10);
            return if whole >= 100 || tenth == 0 {
                format!("{}{unit}", fmt_count(whole))
            } else {
                format!("{whole}.{tenth}{unit}")
            };
        }
    }
    fmt_count(n)
}

/// Server ISO-8601 → local `MM-DD HH:mm`; unparsable text is shown as-is.
pub fn fmt_last_used(iso: Option<&str>) -> String {
    match iso {
        None => "기록 없음".to_string(),
        Some(s) => chrono::DateTime::parse_from_rfc3339(s)
            .map(|t| {
                t.with_timezone(&chrono::Local)
                    .format("%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_else(|_| s.to_string()),
    }
}

/// One-line Korean label of where a pool's numbers came from (or why there are none).
pub fn source_label(u: &PoolUsageSummary) -> &'static str {
    match u.source {
        UsageSource::Live if u.is_partial() => "실시간 · 일부 계정만",
        UsageSource::Live => "실시간",
        UsageSource::Saved if u.is_partial() => "저장본(서버 꺼짐) · 일부 계정만",
        UsageSource::Saved => "저장본(서버 꺼짐)",
        UsageSource::OldServer => "미확인 · 서버가 사용량을 보내지 않음",
        UsageSource::NoSaved => "미확인 · 저장본 없음",
        UsageSource::RemoteOffline => "미확인 · 원격 연결 안 됨",
        UsageSource::Pending => "불러오는 중",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_counts_compact_units_and_extremes() {
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(1_000), "1,000");
        assert_eq!(fmt_count(u64::MAX), "18,446,744,073,709,551,615");
        assert_eq!(fmt_compact(9_999), "9,999");
        assert_eq!(fmt_compact(12_345), "1.2만");
        assert_eq!(fmt_compact(10_000), "1만");
        assert_eq!(fmt_compact(345_000_000), "3.4억");
        assert_eq!(fmt_compact(u64::MAX), "18,446,744조");
        assert_eq!(fmt_last_used(None), "기록 없음");
        assert_eq!(fmt_last_used(Some("nope")), "nope");
    }
}
