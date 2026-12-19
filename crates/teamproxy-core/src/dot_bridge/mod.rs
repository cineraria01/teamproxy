//! ChatGPT Dot bridge core for `teamcodex`:
//! - **Default (`DotTransportMode::Ego`)**: zero-setup in-browser bridge talking directly to the
//!   user's signed-in EGO browser ChatGPT Dot page (`https://chatgpt.com/dots/<id>`), requiring no
//!   Tunnel ID, API key, Connectors setup, bootstrap prompt, or `tunnel-client` binary.
//! - **Headless (`DotTransportMode::Tunnel`)**: pure-Rust built-in OpenAI Secure MCP Tunnel client
//!   (`tunnel_poller.rs`) + Standard Webhooks MCP Events (`gjc.message.created`), also requiring
//!   zero external `tunnel-client` installation.

pub mod config;
pub mod ego_dot;
pub mod events;
pub mod mcp;
pub mod redact;
pub mod spec;
pub mod spool;
pub mod tunnel_poller;

pub use config::{
    clear_runtime_api_key, default_dot_dir, dot_config_path, has_runtime_api_key,
    is_dot_enabled_in, load_dot_config, read_runtime_api_key, render_tunnel_yaml, resolve_dot_dir,
    runtime_api_key_path, save_dot_config, save_runtime_api_key, set_dot_enabled, spool_dir,
    tunnel_yaml_path, validate_identifier, DotBridgeConfig, DotTransportMode,
    DEFAULT_CONTROL_PLANE_URL, DEFAULT_TUNNEL_HEALTH_PORT, DEFAULT_TURN_TIMEOUT_SECS, DOT_DIR_ENV,
};
pub use ego_dot::{
    ego_status_path, execute_ego_dot_turn, execute_ego_dot_turn_with_bin, load_ego_dot_status,
    parse_ego_dot_reply, probe_ego_dot, probe_ego_dot_with_bin, save_ego_dot_status, EgoDotStatus,
    CHATGPT_HOME_URL, DOT_EGO_SPACE_NAME,
};
pub use events::{
    events_catalog_json, iso_utc_from_ms, sign_standard_webhook, DeliveryOutcome,
    SubscriptionPublicView, SubscriptionStore, EVENT_MESSAGE_CREATED,
};
pub use mcp::{serve_mcp_io, DotMcpServer};
pub use redact::redact_for_dot;
pub use spec::{
    allowed_efforts_for, clamp_dot_effort, models_list_json, normalize_dot_model,
    resolve_dot_spec, sanitize_task_name, ResolvedDotSpec, DEFAULT_DOT_EFFORT, DEFAULT_DOT_MODEL,
    DEFAULT_FORK_TURNS, DOT_MODELS, EXPOSED_MODEL_IDS,
};
pub use spool::{
    BridgeSpool, DotToolCall, DotToolSchema, DotTurnReply, SpoolHealthSummary, SubmittedTurn,
    TurnSubmission,
};
pub use tunnel_poller::{
    parse_response_timeout, run_embedded_tunnel, EmbeddedTunnelConfig, EmbeddedTunnelStatus,
};

pub const TUNNEL_CLIENT_RELEASES_URL: &str =
    "https://github.com/openai/tunnel-client/releases/latest";
pub const PLATFORM_TUNNELS_URL: &str = "https://platform.openai.com/settings/organization/tunnels";
pub const PLATFORM_API_KEYS_URL: &str =
    "https://platform.openai.com/settings/organization/api-keys";
pub const CHATGPT_CONNECTORS_URL: &str = "https://chatgpt.com/#settings/Connectors";

/// One-time Korean bootstrap prompt to paste into the user's personal ChatGPT Dot thread (renew every 7 days).
pub const BOOTSTRAP_PROMPT_KO: &str = "\
지금 연결된 TeamProxy-Dot MCP 서버의 `gjc.message.created` 이벤트를 구독해서 새 작업 턴을 감시해 줘.

운영 규칙:
1. 새 이벤트가 오면 `gjc_receive`로 턴을 읽고(필요 시 `gjc_context`로 시스템 프롬프트·도구 스키마 조회), 반드시 `gjc_send(reply_to=<seq>, ...)`로 해당 `seq`에 연결해서 답해 줘.
2. 호스트 도구 호출이 필요한 `mode: \"tools\"` 턴에서는 `gjc_send(reply_to=<seq>, tool_calls=[...])`로 도구 호출을 보낸 직후, 반환된 `seq`를 `after_seq`로 넣어 `gjc_receive(after_seq=<반환된 seq>, wait_seconds=20)`로 같은 실행 안에서 도구 결과를 이어받아 작업이 완료될 때까지 진행해 줘.
3. 요청에 명시된 네이티브 서브레인 파라미터(`model`, `reasoning_effort`, `task_name`, `fork_turns=\"none\"`)를 정확히 지켜 줘.
4. 호스트 밖으로 효과가 나가는 행동(git push, 배포, 메일, 결제, 계정 변경, 외부 서비스 쓰기)은 직접 실행하지 말고 제안으로만 적어 줘.
5. 비밀값(API 키, 토큰, 자격 증명, 개인정보)은 요청·읽기·출력하지 마.";
