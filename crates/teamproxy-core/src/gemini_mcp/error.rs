//! One Korean, secret-free message per failure of the Gemini web MCP, plus a stable `kind()`
//! the MCP tools and the GUI branch on. Upstream text is never carried (it could echo request
//! data or account details); only status numbers and numeric web error codes are.

use std::fmt;

use super::usage::{format_reset_time_ko, QuotaScope};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeminiError {
    /// `ego-browser` is not installed (or not where it can be found).
    EgoUnavailable,
    /// The user has to do something in the EGO window themselves (sign in to Gemini, take
    /// back or rename a TaskSpace, ...). The message says what.
    NeedsUser(String),
    /// The Gemini web sign-in expired or was signed out.
    SessionExpired,
    /// The account has no Gemini web agent (the agent page turned it off or sent the page to
    /// the plain chat). Never switched to the plain chat on its own.
    AgentUnavailable,
    /// Google asked for an extra check (captcha, unusual traffic, verification).
    Blocked,
    /// The web stopped to ask the user (confirmation, permission, sign-in, payment) or handed
    /// the turn off. Never answered on the user's behalf.
    ActionRequired,
    /// The requested model is not on the account's live model list (no substitution).
    ModelNotFound { requested: String, available: Vec<String> },
    InvalidRequest(String),
    /// Another Gemini web job holds the EGO browser right now.
    Busy,
    /// The caller's ON/OFF check (the Antigravity MCP registration) said OFF right before a
    /// browser run; nothing was sent. The message says why.
    Disabled(String),
    RateLimited,
    Unreachable,
    TimedOut,
    /// A response did not have the expected shape (a web release changed it).
    UnknownFormat(&'static str),
    /// The web answered with an error (HTTP status and/or numeric web error codes).
    Upstream { status: Option<u16>, codes: Vec<i64> },
    /// The signed-in Google account in the EGO profile changed since it was registered.
    AccountChanged,
    /// The EGO TaskSpace belongs to a different profile than requested.
    ProfileMismatch,
    /// The requested account selector was not found in the registered Gemini web accounts.
    AccountNotFound(String),
    /// The requested Gemini web account is disabled in the registry.
    AccountDisabled(String),
    /// No enabled Gemini web account could be used before sending the turn.
    NoUsableAccount(String),
    /// The account reached a Gemini web usage/quota limit (query or Remy agent).
    QuotaExhausted {
        scope: QuotaScope,
        reset_at_ms: Option<i64>,
        codes: Vec<i64>,
    },
    /// Gemini web is temporarily overloaded (transient capacity error).
    Overloaded { codes: Vec<i64> },
}

impl GeminiError {
    /// Stable machine-readable kind.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::EgoUnavailable => "ego_unavailable",
            Self::NeedsUser(_) | Self::SessionExpired | Self::AgentUnavailable | Self::Blocked => "needs_user",
            Self::ActionRequired => "action_required",
            Self::ModelNotFound { .. } => "model_not_found",
            Self::InvalidRequest(_) => "invalid_request",
            Self::Busy => "busy",
            Self::Disabled(_) => "disabled",
            Self::RateLimited => "rate_limited",
            Self::Unreachable => "unreachable",
            Self::TimedOut => "timed_out",
            Self::UnknownFormat(_) => "unknown_format",
            Self::Upstream { .. } => "upstream",
            Self::AccountChanged => "account_changed",
            Self::ProfileMismatch => "profile_mismatch",
            Self::AccountNotFound(_) => "account_not_found",
            Self::AccountDisabled(_) => "account_disabled",
            Self::NoUsableAccount(_) => "no_usable_account",
            Self::QuotaExhausted {
                scope: QuotaScope::Query,
                ..
            } => "quota_exhausted",
            Self::QuotaExhausted {
                scope: QuotaScope::Agent,
                ..
            } => "agent_quota_exhausted",
            Self::Overloaded { .. } => "overloaded",
        }
    }
}

impl fmt::Display for GeminiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EgoUnavailable => write!(
                f,
                "EGO 브라우저(ego-browser)를 찾지 못했습니다. {} 에서 설치한 뒤 EGO에서 Gemini에 로그인하세요.",
                super::EGO_INSTALL_URL
            ),
            Self::NeedsUser(m) => write!(f, "{m}"),
            Self::SessionExpired => write!(
                f,
                "EGO 브라우저의 Gemini 로그인이 만료됐거나 로그아웃됐습니다. EGO에서 Gemini에 다시 로그인한 뒤 TeamProxy 앱의 「EGO 연결 확인」을 누르세요."
            ),
            Self::AgentUnavailable => write!(
                f,
                "이 계정은 Gemini 웹 에이전트를 쓸 수 없습니다. 일반 웹 채팅으로 자동 전환하지 않았습니다."
            ),
            Self::Blocked => write!(
                f,
                "Google이 추가 확인(보안 확인·자동화 차단 등)을 요구했습니다. 우회하지 않고 멈췄습니다 — EGO 창에서 직접 확인하세요."
            ),
            Self::ActionRequired => write!(
                f,
                "Gemini 웹이 사용자 확인(권한·결제·로그인·작업 승인 등)을 요구해 멈췄습니다. 자동으로 승인하거나 다시 보내지 않았습니다 — Gemini 웹에서 직접 확인하세요."
            ),
            Self::ModelNotFound { requested, available } => write!(
                f,
                "계정에서 쓸 수 있는 웹 모델이 아닙니다: \"{}\". 다른 모델로 바꾸지 않았습니다. 쓸 수 있는 모델: {}",
                requested.chars().take(100).collect::<String>(),
                if available.is_empty() { "(없음)".to_string() } else { available.join(", ") }
            ),
            Self::InvalidRequest(m) => write!(f, "잘못된 요청: {m}"),
            Self::Disabled(m) => write!(f, "{m}"),
            Self::Busy => write!(
                f,
                "EGO 브라우저가 다른 Gemini 작업을 처리하는 중입니다. 그 작업이 끝난 뒤 다시 시도하세요."
            ),
            Self::RateLimited => write!(f, "Gemini 웹이 요청 한도(429)에 걸렸습니다. 잠시 뒤 다시 시도하세요."),
            Self::Unreachable => write!(f, "Gemini 웹에 연결할 수 없습니다(네트워크)."),
            Self::TimedOut => write!(f, "Gemini 웹 응답 시간이 초과됐습니다."),
            Self::UnknownFormat(what) => write!(
                f,
                "Gemini 웹 응답 형식을 알 수 없습니다({what}). 웹이 바뀌었을 수 있어 추측하지 않고 멈췄습니다."
            ),
            Self::Upstream { status, codes } => {
                write!(f, "Gemini 웹이 오류로 답했습니다")?;
                if let Some(s) = status {
                    write!(f, " (HTTP {s})")?;
                }
                if !codes.is_empty() {
                    let list: Vec<String> = codes.iter().map(i64::to_string).collect();
                    write!(f, " (오류 코드 {})", list.join(", "))?;
                }
                write!(f, ".")
            }
            Self::AccountChanged => write!(
                f,
                "EGO 프로필의 로그인 계정이 등록 때와 달라져 요청하지 않았습니다. TeamProxy에서 「EGO에서 계정 찾기」로 다시 확인하세요."
            ),
            Self::ProfileMismatch => write!(
                f,
                "EGO 작업 공간의 프로필이 요청한 프로필과 달라 중단했습니다. EGO에서 작업 공간을 정리한 뒤 「EGO에서 계정 찾기」로 다시 확인하세요."
            ),
            Self::AccountNotFound(m) => write!(f, "{m}"),
            Self::AccountDisabled(m) => write!(f, "{m}"),
            Self::NoUsableAccount(m) => write!(f, "{m}"),
            Self::QuotaExhausted {
                scope,
                reset_at_ms,
                codes,
            } => {
                match scope {
                    QuotaScope::Query => write!(f, "Gemini 웹 한도 도달")?,
                    QuotaScope::Agent => write!(f, "Gemini 웹 에이전트(Remy) 한도 도달")?,
                }
                if let Some(ts) = reset_at_ms {
                    let when = format_reset_time_ko(*ts, crate::config::now_ms());
                    write!(f, " · {when}")?;
                }
                if !codes.is_empty() {
                    let list: Vec<String> = codes.iter().map(i64::to_string).collect();
                    write!(f, " (오류 코드 {})", list.join(", "))?;
                }
                Ok(())
            }
            Self::Overloaded { codes } => {
                write!(f, "Gemini 웹이 일시 과부하 상태입니다")?;
                if !codes.is_empty() {
                    let list: Vec<String> = codes.iter().map(i64::to_string).collect();
                    write!(f, " (오류 코드 {})", list.join(", "))?;
                }
                write!(f, ". 잠시 뒤 다시 시도하세요.")
            }
        }
    }
}

impl std::error::Error for GeminiError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_are_stable_and_messages_korean() {
        let all = [
            (GeminiError::EgoUnavailable, "ego_unavailable"),
            (GeminiError::NeedsUser("x".into()), "needs_user"),
            (GeminiError::SessionExpired, "needs_user"),
            (GeminiError::AgentUnavailable, "needs_user"),
            (GeminiError::Blocked, "needs_user"),
            (GeminiError::ActionRequired, "action_required"),
            (
                GeminiError::ModelNotFound {
                    requested: "z".into(),
                    available: vec!["a".into()],
                },
                "model_not_found",
            ),
            (GeminiError::InvalidRequest("x".into()), "invalid_request"),
            (GeminiError::Busy, "busy"),
            (GeminiError::Disabled("꺼짐".into()), "disabled"),
            (GeminiError::RateLimited, "rate_limited"),
            (GeminiError::Unreachable, "unreachable"),
            (GeminiError::TimedOut, "timed_out"),
            (GeminiError::UnknownFormat("x"), "unknown_format"),
            (
                GeminiError::Upstream {
                    status: Some(500),
                    codes: vec![7],
                },
                "upstream",
            ),
            (GeminiError::AccountChanged, "account_changed"),
            (GeminiError::ProfileMismatch, "profile_mismatch"),
            (GeminiError::AccountNotFound("등록된 계정이 없습니다.".into()), "account_not_found"),
            (GeminiError::AccountDisabled("꺼진 계정입니다.".into()), "account_disabled"),
            (GeminiError::NoUsableAccount("쓸 수 있는 계정이 없습니다.".into()), "no_usable_account"),
            (
                GeminiError::QuotaExhausted {
                    scope: QuotaScope::Query,
                    reset_at_ms: Some(crate::config::now_ms() + 3_600_000),
                    codes: vec![1037],
                },
                "quota_exhausted",
            ),
            (
                GeminiError::QuotaExhausted {
                    scope: QuotaScope::Agent,
                    reset_at_ms: None,
                    codes: vec![1173],
                },
                "agent_quota_exhausted",
            ),
            (GeminiError::Overloaded { codes: vec![1088] }, "overloaded"),
        ];
        for (e, kind) in all {
            assert_eq!(e.kind(), kind);
            assert!(!e.to_string().is_empty());
        }
        assert!(GeminiError::EgoUnavailable.to_string().contains(crate::gemini_mcp::EGO_INSTALL_URL));
        let up = GeminiError::Upstream {
            status: Some(500),
            codes: vec![1, 2],
        };
        assert_eq!(up.to_string(), "Gemini 웹이 오류로 답했습니다 (HTTP 500) (오류 코드 1, 2).");

        let query_quota = GeminiError::QuotaExhausted {
            scope: QuotaScope::Query,
            reset_at_ms: Some(crate::config::now_ms() + 90 * 60_000),
            codes: vec![1037, 8],
        }
        .to_string();
        assert!(query_quota.starts_with("Gemini 웹 한도 도달 · "), "{query_quota}");
        assert!(query_quota.contains("(오류 코드 1037, 8)"), "{query_quota}");

        let agent_quota = GeminiError::QuotaExhausted {
            scope: QuotaScope::Agent,
            reset_at_ms: None,
            codes: vec![],
        }
        .to_string();
        assert_eq!(agent_quota, "Gemini 웹 에이전트(Remy) 한도 도달");

        let overloaded = GeminiError::Overloaded { codes: vec![1088, 1095] }.to_string();
        assert_eq!(
            overloaded,
            "Gemini 웹이 일시 과부하 상태입니다 (오류 코드 1088, 1095). 잠시 뒤 다시 시도하세요."
        );
        assert_eq!(
            GeminiError::Overloaded { codes: vec![] }.to_string(),
            "Gemini 웹이 일시 과부하 상태입니다. 잠시 뒤 다시 시도하세요."
        );
    }
}
