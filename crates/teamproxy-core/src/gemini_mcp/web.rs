//! The Gemini web agent flow over the user's EGO browser: one visit to the signed-in agent page
//! for the live context, the live model list, and one agent turn.
//!
//! Never retries a turn, never answers a confirmation on the user's behalf, never switches to
//! the plain chat and never goes around a Google check: each of those ends in an explicit
//! [`GeminiError`].

use std::time::Duration;

use super::ego::{EgoTransport, RunGate, WebMethod, WebRequest, WebResponse, TURN_TIMEOUT};
use super::error::GeminiError;
use super::protocol::{
    models_request, parse_models_response, parse_page_context, turn_body, turn_ext_header, Effort, PageContext,
    PageError, TurnSpec, WebModel, AGENT_PATH, QUERY_SIGNATURE,
};
use super::stream::{frame_snapshot, DeltaTracker, FrameParser};

/// Bound on each control request (page, model list, XSRF token).
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a model-list or connect check waits for a running job before saying "busy".
const QUICK_BUSY_WAIT: Duration = Duration::from_secs(20);
/// Bound on one whole task ([`GeminiWeb::ask`]): the one place callers take it from. Equal
/// to the turn bound, so a task bound never cuts a turn the turn bound still allows.
pub const TASK_TIMEOUT: Duration = TURN_TIMEOUT;
/// Largest prompt accepted (characters).
pub const MAX_PROMPT_CHARS: usize = 100_000;
/// Web error code treated as a rotated/expired sign-in (645ddce2 `_has_auth_expiry_error`).
const SESSION_EXPIRED_CODE: i64 = 1061;
const DEFAULT_LOCALE: &str = "en";
const DEFAULT_TIMEZONE: &str = "UTC";

/// A whole agent answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnAnswer {
    /// The model that was asked for (`None` = the web's default). Not a claim about who
    /// answered — see `answered_by`.
    pub model: Option<WebModel>,
    /// The model name the web itself reported for the answer (`modelAttributionName`), when it
    /// gave one. May differ from the requested model (the web can switch on its own); reported
    /// as is, never filled in from the request.
    pub answered_by: Option<String>,
    pub text: String,
}

/// The Gemini web agent of the user's EGO browser.
#[derive(Debug, Clone)]
pub struct GeminiWeb {
    transport: EgoTransport,
}

/// The page context of one operation.
struct Visit {
    page: PageContext,
}

fn judge_status(status: u16) -> GeminiError {
    match status {
        401 => GeminiError::SessionExpired,
        403 => GeminiError::Blocked,
        429 => GeminiError::RateLimited,
        s => GeminiError::Upstream {
            status: Some(s),
            codes: Vec::new(),
        },
    }
}

fn ok_body(resp: WebResponse) -> Result<String, GeminiError> {
    if resp.status == 200 {
        Ok(resp.body)
    } else {
        Err(judge_status(resp.status))
    }
}

/// `model` on the live list: an exact id, else one unambiguous title (no substitution).
pub fn resolve_model<'a>(models: &'a [WebModel], requested: &str) -> Result<&'a WebModel, GeminiError> {
    let req = requested.trim();
    if let Some(m) = models.iter().find(|m| m.id == req) {
        return Ok(m);
    }
    let by_title: Vec<&WebModel> = models
        .iter()
        .filter(|m| !m.title.is_empty() && m.title.eq_ignore_ascii_case(req))
        .collect();
    if by_title.len() == 1 {
        return Ok(by_title[0]);
    }
    Err(GeminiError::ModelNotFound {
        requested: req.to_string(),
        available: models
            .iter()
            .map(|m| if m.title.is_empty() { m.id.clone() } else { format!("{} ({})", m.id, m.title) })
            .collect(),
    })
}

/// IANA time zone from `TZ` when it looks like one, else UTC (sent as the web client does).
fn timezone() -> String {
    std::env::var("TZ")
        .ok()
        .map(|t| t.trim().trim_start_matches(':').to_string())
        .filter(|t| !t.is_empty() && t.len() <= 64 && t.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+')))
        .unwrap_or_else(|| DEFAULT_TIMEZONE.to_string())
}

impl GeminiWeb {
    /// The Gemini web over the installed `ego-browser` (found without any network or browser
    /// action; [`GeminiError::EgoUnavailable`] when missing).
    pub fn discover() -> Result<Self, GeminiError> {
        EgoTransport::discover().map(Self::with_transport)
    }

    pub fn with_transport(transport: EgoTransport) -> Self {
        Self { transport }
    }

    /// Ask `gate` (the ON/OFF switch) right before every browser run of every call — after any
    /// wait for another run — so turning the switch off stops even a call already under way
    /// before its next request is sent ([`GeminiError::Disabled`]).
    pub fn with_gate(self, gate: RunGate) -> Self {
        Self {
            transport: self.transport.gate(Some(gate)),
        }
    }

    async fn visit(&self, t: &EgoTransport) -> Result<Visit, GeminiError> {
        let resp = t
            .send(&WebRequest {
                method: WebMethod::Get,
                path: AGENT_PATH.to_string(),
                headers: vec![("accept", "text/html".to_string())],
                body: None,
                timeout: Some(CONTROL_TIMEOUT),
            })
            .await?;
        let html = ok_body(resp)?;
        let page = parse_page_context(&html).map_err(|e| match e {
            PageError::NotSignedIn => GeminiError::SessionExpired,
            PageError::UnknownFormat(what) => GeminiError::UnknownFormat(what),
        })?;
        if page.agent_disabled {
            return Err(GeminiError::AgentUnavailable);
        }
        Ok(Visit { page })
    }

    fn locale(page: &PageContext) -> &str {
        Some(page.locale.as_str()).filter(|s| !s.is_empty()).unwrap_or(DEFAULT_LOCALE)
    }

    async fn fetch_models(&self, t: &EgoTransport, visit: &Visit) -> Result<Vec<WebModel>, GeminiError> {
        let reqid = 100_000 + (crate::config::now_ms().rem_euclid(900_000)) as u32;
        let (query, body) = models_request(&visit.page, AGENT_PATH, Self::locale(&visit.page), reqid);
        let resp = t
            .send(&WebRequest {
                method: WebMethod::Post,
                path: format!("{}/data/batchexecute?{query}", visit.page.rpc_prefix),
                headers: vec![
                    ("x-same-domain", "1".to_string()),
                    ("content-type", "application/x-www-form-urlencoded;charset=UTF-8".to_string()),
                ],
                body: Some(body),
                timeout: Some(CONTROL_TIMEOUT),
            })
            .await?;
        let text = ok_body(resp)?;
        let models = parse_models_response(&text).ok_or(GeminiError::UnknownFormat("모델 목록"))?;
        if models.is_empty() {
            return Err(GeminiError::UnknownFormat("빈 모델 목록"));
        }
        Ok(models)
    }

    async fn xsrf_token(&self, t: &EgoTransport, visit: &Visit) -> Result<String, GeminiError> {
        let resp = t
            .send(&WebRequest {
                method: WebMethod::Get,
                path: format!("{}/graphql/xsrfToken", visit.page.rpc_prefix),
                headers: vec![("accept", "text/plain".to_string())],
                body: None,
                timeout: Some(CONTROL_TIMEOUT),
            })
            .await?;
        let token = ok_body(resp)?.trim().to_string();
        if token.is_empty() || token.len() > 512 || token.starts_with('<') || token.chars().any(char::is_control) {
            return Err(GeminiError::UnknownFormat("XSRF 토큰"));
        }
        Ok(token)
    }

    /// The account's live model list. Waits only briefly when a job holds the browser
    /// ([`GeminiError::Busy`]).
    pub async fn list_models(&self) -> Result<Vec<WebModel>, GeminiError> {
        let t = self.transport.clone().busy_wait(Some(QUICK_BUSY_WAIT));
        let visit = self.visit(&t).await?;
        self.fetch_models(&t, &visit).await
    }

    /// One agent turn: `model` (when given) is resolved on the live list with no substitution,
    /// the turn is sent once and read to its end. Dropping the future kills the browser run.
    pub async fn ask(&self, model: Option<&str>, prompt: &str, effort: Effort) -> Result<TurnAnswer, GeminiError> {
        if prompt.trim().is_empty() {
            return Err(GeminiError::InvalidRequest("작업 내용(prompt)이 비어 있습니다.".into()));
        }
        if prompt.chars().count() > MAX_PROMPT_CHARS {
            return Err(GeminiError::InvalidRequest(format!("작업 내용이 너무 깁니다(최대 {MAX_PROMPT_CHARS}자).")));
        }
        let t = &self.transport;
        let visit = self.visit(t).await?;
        let chosen = match model.map(str::trim).filter(|m| !m.is_empty()) {
            Some(m) => {
                let models = self.fetch_models(t, &visit).await?;
                Some(resolve_model(&models, m)?.clone())
            }
            None => None,
        };
        let token = self.xsrf_token(t, &visit).await?;
        let locale = Self::locale(&visit.page).to_string();
        let tz = timezone();
        let spec = TurnSpec {
            model: chosen.as_ref(),
            effort,
            locale: &locale,
            timezone: &tz,
        };
        let turn_id = uuid::Uuid::new_v4().to_string();
        let signature = visit.page.query_signature.as_deref().unwrap_or(QUERY_SIGNATURE);
        let body = turn_body(signature, prompt, &spec, &turn_id).to_string();
        let ext = turn_ext_header(&visit.page, &spec, &uuid::Uuid::new_v4().to_string());
        let resp = t
            .send(&WebRequest {
                method: WebMethod::Post,
                path: format!("{}/graphql/schemas/GEMINI_WEB_GRAPHQL/executeSubscription", visit.page.rpc_prefix),
                headers: vec![
                    ("content-type", "application/json".to_string()),
                    ("accept", "application/json".to_string()),
                    ("x-framework-xsrf-token", token),
                    ("x-goog-ext-525001261-bin", ext),
                ],
                body: Some(body),
                timeout: None,
            })
            .await?;
        let decoded = decode_turn(ok_body(resp)?.as_bytes())?;
        Ok(TurnAnswer {
            model: chosen,
            answered_by: decoded.attribution,
            text: decoded.text,
        })
    }
}

/// What a whole turn body said: the answer text and the model name the web itself reported
/// for it (`modelAttributionName`, last one given), if any.
#[derive(Debug, PartialEq, Eq)]
struct Decoded {
    text: String,
    attribution: Option<String>,
}

/// The answer of a whole turn body, stopping at the first frame that needs the user
/// (checked before that frame's text is used) or carries an error.
fn decode_turn(body: &[u8]) -> Result<Decoded, GeminiError> {
    let mut parser = FrameParser::default();
    let mut deltas = DeltaTracker::default();
    let mut attribution = None;
    for frame in parser.push(body) {
        let snap = frame_snapshot(&frame);
        if snap.needs_user_action() {
            return Err(GeminiError::ActionRequired);
        }
        if snap.has_error || snap.phase == "FAILED" || snap.phase == "STOPPED" {
            if snap.error_codes.contains(&SESSION_EXPIRED_CODE) {
                return Err(GeminiError::SessionExpired);
            }
            return Err(GeminiError::Upstream {
                status: None,
                codes: snap.error_codes,
            });
        }
        deltas.next(&snap.text);
        if deltas.diverged() {
            return Err(GeminiError::UnknownFormat("누적 응답 본문"));
        }
        if !snap.model_attribution.is_empty() {
            attribution = Some(snap.model_attribution.chars().take(200).collect());
        }
        if snap.phase == "COMPLETED" {
            return Ok(Decoded {
                text: deltas.sent().to_string(),
                attribution,
            });
        }
    }
    if parser.failed() {
        Err(GeminiError::UnknownFormat("응답 스트림"))
    } else {
        Err(GeminiError::UnknownFormat("완료 없이 끝난 응답"))
    }
}

/// 「EGO 연결 확인」 (the user's button only): open (or keep) the Gemini agent page in the
/// user's EGO browser and return the account's live model list. When Gemini is signed out the
/// space is handed to the user to sign in in the visible EGO window
/// ([`GeminiError::NeedsUser`]); a missing `ego-browser` is [`GeminiError::EgoUnavailable`].
/// Pressing the button is the user's approval to take back a space whose control they hold.
pub async fn connect_check() -> Result<Vec<WebModel>, GeminiError> {
    connect_with(EgoTransport::discover()?).await
}

async fn connect_with(transport: EgoTransport) -> Result<Vec<WebModel>, GeminiError> {
    GeminiWeb::with_transport(transport.interactive(true)).list_models().await
}

#[cfg(test)]
mod tests {
    use super::super::ego::fake::Fake;
    use super::*;
    use serde_json::json;
    use teamproxy_testkit::within;

    fn frame(phase: &str, text: &str) -> String {
        json!({"data":{"generate":{"phase":phase,"turn":{"response":{"modelResponses":[{"markdownResponse":text}]}}}}})
            .to_string()
    }

    #[test]
    fn decode_completes_or_fails_explicitly() {
        let body = format!("[{},{},{}]", frame("STREAMING", "He"), frame("STREAMING", "Hello"), frame("COMPLETED", "Hello!"));
        assert_eq!(
            decode_turn(body.as_bytes()).unwrap(),
            Decoded {
                text: "Hello!".into(),
                attribution: None
            },
            "no reported model stays unknown"
        );
        // The model the web reported is kept as reported (last one given).
        let named = |phase: &str, text: &str, by: &str| {
            json!({"data":{"generate":{"phase":phase,"turn":{"response":{"modelAttributionName":by,"modelResponses":[{"markdownResponse":text}]}}}}})
                .to_string()
        };
        let body = format!("[{},{}]", named("STREAMING", "a", "3 Flash"), named("COMPLETED", "ab", "3 Pro"));
        assert_eq!(decode_turn(body.as_bytes()).unwrap().attribution.as_deref(), Some("3 Pro"));
        let action = format!("[{},{}]", frame("STREAMING", "ok"), frame("REQUIRES_CLIENT_ACTION", "please approve"));
        assert_eq!(decode_turn(action.as_bytes()).unwrap_err(), GeminiError::ActionRequired);
        let expired = format!("[{}]", json!({"errors":[{"code":1061,"message":"x"}]}));
        assert_eq!(decode_turn(expired.as_bytes()).unwrap_err(), GeminiError::SessionExpired);
        assert_eq!(decode_turn(format!("[{}]", frame("FAILED", "")).as_bytes()).unwrap_err().kind(), "upstream");
        assert_eq!(decode_turn(b"<html>").unwrap_err().kind(), "unknown_format");
        assert_eq!(
            decode_turn(format!("[{}", frame("STREAMING", "a")).as_bytes()).unwrap_err(),
            GeminiError::UnknownFormat("완료 없이 끝난 응답")
        );
        let rewrite = format!("[{},{}]", frame("STREAMING", "abc"), frame("COMPLETED", "xyz"));
        assert_eq!(decode_turn(rewrite.as_bytes()).unwrap_err(), GeminiError::UnknownFormat("누적 응답 본문"));
    }

    #[test]
    fn models_resolve_by_id_or_unique_title_only() {
        let m = |id: &str, title: &str| WebModel {
            id: id.into(),
            title: title.into(),
            description: String::new(),
            mode_category: None,
        };
        let list = [m("a1", "Fast"), m("b2", "Pro"), m("c3", "pro")];
        assert_eq!(resolve_model(&list, " a1 ").unwrap().id, "a1");
        assert_eq!(resolve_model(&list, "fast").unwrap().id, "a1");
        let err = resolve_model(&list, "Pro").unwrap_err();
        assert_eq!(err.kind(), "model_not_found", "ambiguous title is not guessed");
        assert!(err.to_string().contains("b2 (Pro)"));
    }

    #[tokio::test]
    async fn list_models_reads_the_live_list_without_handing_off() {
        let fake = Fake::new("web");
        let web = GeminiWeb::with_transport(fake.transport.clone());
        let models = within("models", web.list_models()).await.unwrap();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["m-fast", "m-pro"]);
        assert_eq!(models[0].mode_category, Some("MODE_CATEGORY_FAST"));
        let records = fake.records();
        assert_eq!(records.len(), 2, "page, then the model list");
        assert!(records.iter().all(|r| r["intact"] == true && r["input"]["interactive"] == false));
        assert_eq!(records[0]["input"]["path"], "/agent");
    }

    #[tokio::test]
    async fn ask_sends_one_agent_turn_with_the_chosen_model_and_effort() {
        let fake = Fake::new("web");
        let web = GeminiWeb::with_transport(fake.transport.clone());
        let answer = within("ask", web.ask(Some("Pro"), "보고서 써 줘", Effort::DeepThink)).await.unwrap();
        assert_eq!(answer.model.as_ref().map(|m| m.id.as_str()), Some("m-pro"));
        assert_eq!(
            answer.answered_by.as_deref(),
            Some(super::super::ego::fake::FAKE_ATTRIBUTION),
            "who answered is what the web reported, not the requested model"
        );
        assert_eq!(answer.text, "답: 보고서 써 줘 / 모델 m-pro / 생각 THINKING_LEVEL_DEEP_THINK");
        let paths: Vec<String> = fake.records().iter().map(|r| r["input"]["path"].as_str().unwrap().to_string()).collect();
        assert_eq!(paths.len(), 4, "page, models, xsrf, turn: {paths:?}");
        assert!(paths[3].ends_with("/executeSubscription"));
        let turn = &fake.records()[3]["input"];
        assert_eq!(turn["headers"]["x-framework-xsrf-token"], "xsrf-tok");
        let body: serde_json::Value = serde_json::from_str(turn["body"].as_str().unwrap()).unwrap();
        assert_eq!(body["variables"]["input"]["request"]["isAgentChat"], true);

        // No model: no model-list request, the web's default model.
        let fake = Fake::new("web");
        let web = GeminiWeb::with_transport(fake.transport.clone());
        let answer = within("ask default", web.ask(None, "hi", Effort::Auto)).await.unwrap();
        assert_eq!(answer.model, None);
        assert_eq!(answer.text, "답: hi / 모델 - / 생각 -");
        assert_eq!(fake.records().len(), 3);
    }

    #[tokio::test]
    async fn ask_stops_explicitly() {
        let web = |s: &str| (Fake::new(s), s.to_string());
        for (scenario, kind) in [
            ("action", "action_required"),
            ("turnError", "upstream"),
            ("expired", "needs_user"),
            ("agentOff", "needs_user"),
            ("signedOut", "needs_user"),
        ] {
            let (fake, _) = web(scenario);
            let g = GeminiWeb::with_transport(fake.transport.clone());
            let err = within(scenario, g.ask(None, "x", Effort::Auto)).await.unwrap_err();
            assert_eq!(err.kind(), kind, "{scenario}");
            assert!(!err.to_string().contains("SECRET"), "{scenario}");
            assert!(!fake.ops().contains(&"handOff".to_string()), "{scenario}: background calls never hand off");
        }
        // An unknown model is refused before any turn is sent.
        let fake = Fake::new("web");
        let g = GeminiWeb::with_transport(fake.transport.clone());
        assert_eq!(within("unknown", g.ask(Some("nope"), "x", Effort::Auto)).await.unwrap_err().kind(), "model_not_found");
        assert_eq!(fake.records().len(), 2);
        // Empty prompt: no browser run at all.
        let fake = Fake::new("web");
        let g = GeminiWeb::with_transport(fake.transport.clone());
        assert_eq!(g.ask(None, "  ", Effort::Auto).await.unwrap_err().kind(), "invalid_request");
        assert!(fake.records().is_empty());
    }

    #[tokio::test]
    async fn connect_check_is_interactive_and_hands_a_signed_out_space_to_the_user() {
        let fake = Fake::new("web");
        let models = within("connect", connect_with(fake.transport.clone())).await.unwrap();
        assert_eq!(models.len(), 2);
        assert!(fake.records().iter().all(|r| r["input"]["interactive"] == true));

        let fake = Fake::new("signedOut");
        let err = within("connect signed out", connect_with(fake.transport.clone())).await.unwrap_err();
        assert_eq!(err.kind(), "needs_user");
        assert!(err.to_string().contains("직접 로그인"));
        assert_eq!(fake.ops(), ["fetch", "handOff"]);
    }

    #[tokio::test]
    async fn connect_without_ego_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let t = EgoTransport::with_binary(dir.path().join("ego-browser"));
        let err = connect_with(t).await.unwrap_err();
        assert_eq!(err, GeminiError::EgoUnavailable);
        assert!(err.to_string().contains(super::super::EGO_INSTALL_URL));
    }
}
