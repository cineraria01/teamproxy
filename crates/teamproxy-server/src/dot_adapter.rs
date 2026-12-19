//! Runtime controller for `teamcodex`'s ChatGPT Dot mode:
//! - hot-reloads `<dot_dir>/config.json` without restarting the proxy server,
//! - supervises the official OpenAI `tunnel-client` daemon when enabled,
//! - answers `/codex/responses`, `/v1/responses`, `/v1/chat/completions`, and `/v1/models`
//!   exclusively through the Dot bridge (zero Codex upstream traffic, fail-closed on missing setup),
//! - exposes `/teamproxy/dot/{status,toggle,config,tunnel/restart,reset-owner}`.

use bytes::Bytes;
use futures_util::stream;
use http::{HeaderMap, Method, Response, StatusCode};
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::Frame;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch, Notify};
use tracing::{info, warn};

use crate::dot_protocol::{
    build_chat_completions_reply, build_responses_reply, classify_dot_route,
    parse_chat_completions_request, parse_responses_request, DotRoute, ParsedDotRequest,
};
use teamproxy_core::config::{redact_log_line, TeamProxyConfig};
use teamproxy_core::dot_bridge::config::write_tunnel_yaml;
use teamproxy_core::dot_bridge::{
    clear_runtime_api_key, dot_config_path, has_runtime_api_key, load_dot_config, models_list_json,
    resolve_dot_dir, runtime_api_key_path, save_dot_config, save_runtime_api_key, set_dot_enabled,
    spool_dir, BridgeSpool, DotBridgeConfig, DotTurnReply, SubscriptionPublicView,
    SubscriptionStore, BOOTSTRAP_PROMPT_KO, CHATGPT_CONNECTORS_URL, PLATFORM_API_KEYS_URL,
    PLATFORM_TUNNELS_URL, TUNNEL_CLIENT_RELEASES_URL,
};
use teamproxy_platform::FileFingerprint;

type BoxBody = http_body_util::combinators::BoxBody<Bytes, io::Error>;

const POLL_REPLY_INTERVAL: Duration = Duration::from_millis(150);
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
const REWAKE_GAPS_SECS: &[u64] = &[45, 90, 180, 300];
const SUPERVISOR_TICK: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DotStatusSnapshot {
    pub enabled: bool,
    pub ready: bool,
    pub not_ready_reason_ko: Option<String>,
    pub dot_dir: String,
    pub tunnel_id: Option<String>,
    pub organization_id: Option<String>,
    pub has_api_key: bool,
    pub auto_start_tunnel: bool,
    pub tunnel_health_port: u16,
    pub default_dot_model: String,
    pub default_effort: String,
    pub turn_timeout_secs: u64,
    pub tunnel_client_installed: bool,
    pub tunnel_client_path: Option<String>,
    pub tunnel_running: bool,
    pub tunnel_pid: Option<u32>,
    pub tunnel_last_error: Option<String>,
    pub active_subscriptions: usize,
    pub subscription_refresh_before: Option<String>,
    pub subscription_refresh_before_ms: Option<i64>,
    pub subscriptions: Vec<SubscriptionPublicView>,
    pub owner_pinned: bool,
    pub owner_subject_prefix: Option<String>,
    pub waiter_active: bool,
    pub outstanding_turns: Vec<u64>,
    pub last_seq: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DotConfigPatch {
    pub enabled: Option<bool>,
    pub tunnel_id: Option<String>,
    pub organization_id: Option<String>,
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: bool,
    pub default_dot_model: Option<String>,
    pub default_effort: Option<String>,
    pub auto_start_tunnel: Option<bool>,
    pub tunnel_health_port: Option<u16>,
    pub turn_timeout_secs: Option<u64>,
}

struct CachedDotConfig {
    fingerprint: Option<FileFingerprint>,
    config: DotBridgeConfig,
}

#[derive(Default)]
struct TunnelRuntimeState {
    running_pid: Option<u32>,
    last_error: Option<String>,
    force_restart: bool,
}

pub struct DotController {
    dot_dir: PathBuf,
    spool: BridgeSpool,
    cache: Mutex<CachedDotConfig>,
    tunnel_state: Mutex<TunnelRuntimeState>,
    supervisor_wake: Notify,
}

impl DotController {
    pub fn new(pool_cfg: &TeamProxyConfig, config_path: Option<&Path>) -> Arc<Self> {
        let dot_dir = resolve_dot_dir(Some(pool_cfg), config_path);
        Self::for_dot_dir(dot_dir)
    }

    pub fn for_dot_dir(dot_dir: PathBuf) -> Arc<Self> {
        let cfg_path = dot_config_path(&dot_dir);
        let fp = teamproxy_platform::file_fingerprint(&cfg_path);
        let initial = load_dot_config(&dot_dir).unwrap_or_default();
        let spool = BridgeSpool::new(spool_dir(&dot_dir));
        Arc::new(Self {
            dot_dir,
            spool,
            cache: Mutex::new(CachedDotConfig {
                fingerprint: fp,
                config: initial,
            }),
            tunnel_state: Mutex::new(TunnelRuntimeState::default()),
            supervisor_wake: Notify::new(),
        })
    }

    pub fn dot_dir(&self) -> &Path {
        &self.dot_dir
    }

    pub fn current_config(&self) -> DotBridgeConfig {
        let cfg_path = dot_config_path(&self.dot_dir);
        let fp = teamproxy_platform::file_fingerprint(&cfg_path);
        let mut guard = self.cache.lock().unwrap();
        if guard.fingerprint != fp {
            guard.config = load_dot_config(&self.dot_dir).unwrap_or_default();
            guard.fingerprint = fp;
        }
        guard.config.clone()
    }

    fn invalidate_cache(&self) {
        let cfg_path = dot_config_path(&self.dot_dir);
        let mut guard = self.cache.lock().unwrap();
        guard.fingerprint = teamproxy_platform::file_fingerprint(&cfg_path);
        guard.config = load_dot_config(&self.dot_dir).unwrap_or_default();
    }

    /// Hot-reloaded check: when `true`, `teamcodex` bypasses all Codex OAuth accounts/upstreams.
    pub fn is_enabled(&self) -> bool {
        self.current_config().enabled
    }

    pub fn status_snapshot(&self) -> DotStatusSnapshot {
        let cfg = self.current_config();
        let has_key = has_runtime_api_key(&self.dot_dir);
        let tc_bin = teamproxy_platform::find_tunnel_client();
        let store = SubscriptionStore::new(self.spool.dir().to_path_buf(), cfg.allow_loopback_webhooks);
        let active_subs = store.active_subscriptions();
        let earliest_ms = active_subs.iter().filter_map(|s| s.refresh_before_ms).min();
        let sub_views = store.public_views();
        let spool_health = self.spool.health_summary();
        let (tunnel_pid, tunnel_err) = {
            let st = self.tunnel_state.lock().unwrap();
            (st.running_pid, st.last_error.clone())
        };

        let not_ready = compute_not_ready_reason(
            &cfg,
            has_key,
            tc_bin.is_some(),
            active_subs.len(),
            spool_health.waiter_active,
        );
        let ready = cfg.enabled && not_ready.is_none();

        DotStatusSnapshot {
            enabled: cfg.enabled,
            ready,
            not_ready_reason_ko: not_ready,
            dot_dir: self.dot_dir.to_string_lossy().to_string(),
            tunnel_id: cfg.tunnel_id,
            organization_id: cfg.organization_id,
            has_api_key: has_key,
            auto_start_tunnel: cfg.auto_start_tunnel,
            tunnel_health_port: cfg.tunnel_health_port,
            default_dot_model: cfg.default_dot_model,
            default_effort: cfg.default_effort,
            turn_timeout_secs: cfg.turn_timeout_secs,
            tunnel_client_installed: tc_bin.is_some(),
            tunnel_client_path: tc_bin.map(|p| p.to_string_lossy().to_string()),
            tunnel_running: tunnel_pid.is_some(),
            tunnel_pid,
            tunnel_last_error: tunnel_err,
            active_subscriptions: active_subs.len(),
            subscription_refresh_before: earliest_ms
                .map(teamproxy_core::dot_bridge::iso_utc_from_ms),
            subscription_refresh_before_ms: earliest_ms,
            subscriptions: sub_views,
            owner_pinned: spool_health.owner_pinned,
            owner_subject_prefix: spool_health.owner_subject_prefix,
            waiter_active: spool_health.waiter_active,
            outstanding_turns: spool_health.outstanding_turns,
            last_seq: spool_health.last_seq,
        }
    }

    pub fn set_enabled(&self, enabled: bool) -> anyhow::Result<DotStatusSnapshot> {
        set_dot_enabled(&self.dot_dir, enabled)?;
        self.invalidate_cache();
        self.supervisor_wake.notify_one();
        Ok(self.status_snapshot())
    }

    pub fn apply_patch(&self, patch: DotConfigPatch) -> anyhow::Result<DotStatusSnapshot> {
        let mut cfg = load_dot_config(&self.dot_dir)?;
        if let Some(en) = patch.enabled {
            cfg.enabled = en;
        }
        if let Some(tid) = patch.tunnel_id {
            cfg.tunnel_id = (!tid.trim().is_empty()).then(|| tid.trim().to_string());
        }
        if let Some(oid) = patch.organization_id {
            cfg.organization_id = (!oid.trim().is_empty()).then(|| oid.trim().to_string());
        }
        if let Some(model) = patch.default_dot_model {
            cfg.default_dot_model = model;
        }
        if let Some(effort) = patch.default_effort {
            cfg.default_effort = effort;
        }
        if let Some(auto_start) = patch.auto_start_tunnel {
            cfg.auto_start_tunnel = auto_start;
        }
        if let Some(hport) = patch.tunnel_health_port {
            cfg.tunnel_health_port = hport;
        }
        if let Some(timeout_s) = patch.turn_timeout_secs {
            cfg.turn_timeout_secs = timeout_s;
        }
        save_dot_config(&self.dot_dir, &cfg)?;

        if patch.clear_api_key {
            clear_runtime_api_key(&self.dot_dir)?;
        } else if let Some(ref key) = patch.api_key {
            if !key.trim().is_empty() {
                save_runtime_api_key(&self.dot_dir, key)?;
            }
        }
        self.invalidate_cache();
        self.request_tunnel_restart();
        Ok(self.status_snapshot())
    }

    pub fn request_tunnel_restart(&self) {
        self.tunnel_state.lock().unwrap().force_restart = true;
        self.supervisor_wake.notify_one();
    }

    pub fn reset_owner_pin(&self) -> anyhow::Result<DotStatusSnapshot> {
        self.spool.reset_owner_pin()?;
        Ok(self.status_snapshot())
    }

    /// Background supervisor keeping `tunnel-client` running while Dot mode is enabled.
    pub fn spawn_supervisor(
        self: &Arc<Self>,
        mut shut_rx: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let me = self.clone();
        tokio::spawn(async move {
            let mut active_child: Option<(Child, TunnelSpecKey)> = None;
            let mut ticker = tokio::time::interval(SUPERVISOR_TICK);
            loop {
                reconcile_tunnel_child(&me, &mut active_child).await;
                tokio::select! {
                    _ = shut_rx.changed() => {
                        stop_tunnel_child(&me, &mut active_child).await;
                        break;
                    }
                    _ = me.supervisor_wake.notified() => {}
                    _ = ticker.tick() => {}
                }
            }
        })
    }

    /// Handle any inference / model HTTP request when Dot mode is ON (never touches Codex upstream).
    pub async fn handle_inference_http(
        self: &Arc<Self>,
        method: &Method,
        effective_target: &str,
        headers: &HeaderMap,
        body_bytes: &[u8],
    ) -> Response<BoxBody> {
        let pathname = effective_target.split('?').next().unwrap_or("/");
        let route = classify_dot_route(method, pathname);
        match route {
            DotRoute::Models => return dot_json_response(StatusCode::OK, models_list_json()),
            DotRoute::Unsupported => {
                return dot_json_response(
                    StatusCode::NOT_FOUND,
                    json!({
                        "error": {
                            "type": "not_found_error",
                            "code": "dot_unsupported_endpoint",
                            "message": format!(
                                "ChatGPT Dot 연동 모드가 켜져 있어 Codex 업스트림을 사용하지 않습니다(지원되지 않는 경로: {pathname})."
                            )
                        }
                    }),
                );
            }
            DotRoute::Responses | DotRoute::ChatCompletions => {}
        }

        let cfg = self.current_config();
        let store = SubscriptionStore::new(self.spool.dir().to_path_buf(), cfg.allow_loopback_webhooks);
        let active_subs = store.active_subscriptions();
        let spool_health = self.spool.health_summary();

        if active_subs.is_empty() && !spool_health.waiter_active {
            let has_key = has_runtime_api_key(&self.dot_dir);
            let tc_installed = teamproxy_platform::find_tunnel_client().is_some();
            let reason = compute_not_ready_reason(&cfg, has_key, tc_installed, 0, false)
                .unwrap_or_else(|| {
                    "활성화된 ChatGPT Dot 이벤트 구독이 없습니다. 개인 Dot 대화에 부트스트랩 프롬프트를 보내 구독을 켜세요.".to_string()
                });
            return dot_json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({
                    "error": {
                        "type": "dot_bridge_not_ready",
                        "code": "dot_bridge_not_ready",
                        "message": format!("[ChatGPT Dot 연동 대기] {reason} (일반 Codex로의 자동 우회는 차단되어 있습니다.)")
                    }
                }),
            );
        }

        let parsed = match route {
            DotRoute::Responses => parse_responses_request(body_bytes, headers, &cfg),
            DotRoute::ChatCompletions => parse_chat_completions_request(body_bytes, headers, &cfg),
            _ => unreachable!(),
        };
        let parsed = match parsed {
            Ok(p) => p,
            Err(e) => {
                return dot_json_response(
                    StatusCode::BAD_REQUEST,
                    json!({
                        "error": {
                            "type": "invalid_request_error",
                            "message": e.to_string(),
                        }
                    }),
                );
            }
        };

        let submitted = match self.spool.submit_turn(parsed.submission.clone()) {
            Ok(s) => s,
            Err(e) => {
                return dot_json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({
                        "error": {
                            "type": "dot_spool_error",
                            "message": format!("Dot 스풀 기록 실패: {e}"),
                        }
                    }),
                );
            }
        };

        // Wake subscribed Dot thread unless a live `gjc_receive` run is already waiting (`picked_up`).
        if !submitted.waiter_active && !active_subs.is_empty() {
            let ev_val = submitted.message.to_event_source_value();
            let _ = store.deliver_turn_event(&ev_val, 0).await;
        }

        let turn_timeout = Duration::from_secs(cfg.turn_timeout_secs);
        if parsed.stream {
            self.stream_dot_reply(route, parsed, submitted.seq, submitted.message.to_event_source_value(), store, turn_timeout)
        } else {
            self.await_buffered_dot_reply(route, parsed, submitted.seq, submitted.message.to_event_source_value(), store, turn_timeout)
                .await
        }
    }

    async fn await_buffered_dot_reply(
        &self,
        route: DotRoute,
        parsed: ParsedDotRequest,
        seq: u64,
        event_msg: Value,
        store: SubscriptionStore,
        turn_timeout: Duration,
    ) -> Response<BoxBody> {
        match wait_for_reply_with_rewakes(&self.spool, seq, &event_msg, &store, turn_timeout, None)
            .await
        {
            Some(reply) => {
                let body = match route {
                    DotRoute::Responses => {
                        let (obj, _) = build_responses_reply(
                            &parsed.spec.requested_model,
                            &reply,
                            &parsed.tool_kinds,
                            parsed.estimated_input_tokens,
                        );
                        obj
                    }
                    DotRoute::ChatCompletions => {
                        let (obj, _) = build_chat_completions_reply(
                            &parsed.spec.requested_model,
                            &reply,
                            parsed.estimated_input_tokens,
                        );
                        obj
                    }
                    _ => unreachable!(),
                };
                dot_json_response(StatusCode::OK, body)
            }
            None => dot_json_response(
                StatusCode::GATEWAY_TIMEOUT,
                json!({
                    "error": {
                        "type": "dot_turn_timeout",
                        "message": format!(
                            "ChatGPT Dot 응답 대기 시간({}초)이 초과되었습니다(turn seq={seq}). 터널 연결과 Dot 구독 상태를 확인하세요.",
                            turn_timeout.as_secs()
                        )
                    }
                }),
            ),
        }
    }

    fn stream_dot_reply(
        self: &Arc<Self>,
        route: DotRoute,
        parsed: ParsedDotRequest,
        seq: u64,
        event_msg: Value,
        store: SubscriptionStore,
        turn_timeout: Duration,
    ) -> Response<BoxBody> {
        let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(32);
        let spool = self.spool.clone();
        tokio::spawn(async move {
            let _ = tx.send(Ok(Frame::data(Bytes::from_static(b": dot-turn-queued\n\n")))).await;
            let got = wait_for_reply_with_rewakes(
                &spool,
                seq,
                &event_msg,
                &store,
                turn_timeout,
                Some(&tx),
            )
            .await;
            match got {
                Some(reply) => {
                    let frames = match route {
                        DotRoute::Responses => {
                            build_responses_reply(
                                &parsed.spec.requested_model,
                                &reply,
                                &parsed.tool_kinds,
                                parsed.estimated_input_tokens,
                            )
                            .1
                        }
                        DotRoute::ChatCompletions => {
                            build_chat_completions_reply(
                                &parsed.spec.requested_model,
                                &reply,
                                parsed.estimated_input_tokens,
                            )
                            .1
                        }
                        _ => Vec::new(),
                    };
                    for frame in frames {
                        if tx.send(Ok(Frame::data(Bytes::from(frame)))).await.is_err() {
                            break;
                        }
                    }
                }
                None => {
                    let err_frame = format!(
                        "event: response.failed\ndata: {}\n\n",
                        json!({
                            "type": "response.failed",
                            "response": {
                                "status": "failed",
                                "error": {
                                    "code": "dot_turn_timeout",
                                    "message": format!(
                                        "ChatGPT Dot 응답 대기 시간({}초)이 초과되었습니다(seq={seq}).",
                                        turn_timeout.as_secs()
                                    )
                                }
                            }
                        })
                    );
                    let _ = tx.send(Ok(Frame::data(Bytes::from(err_frame)))).await;
                }
            }
        });

        let stream = stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        let body: BoxBody = StreamBody::new(stream).boxed();
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream; charset=utf-8")
            .header("cache-control", "no-cache")
            .header("connection", "keep-alive")
            .body(body)
            .unwrap()
    }
}

async fn wait_for_reply_with_rewakes(
    spool: &BridgeSpool,
    seq: u64,
    event_msg: &Value,
    store: &SubscriptionStore,
    turn_timeout: Duration,
    sse_tx: Option<&mpsc::Sender<Result<Frame<Bytes>, io::Error>>>,
) -> Option<DotTurnReply> {
    let start = Instant::now();
    let mut last_keepalive = Instant::now();
    let mut wake_idx = 0usize;
    let mut next_wake_at = Duration::from_secs(REWAKE_GAPS_SECS[0]);

    loop {
        if let Some(reply) = spool.find_reply_for(seq) {
            return Some(reply);
        }
        if let Some(tx) = sse_tx {
            if tx.is_closed() {
                return None;
            }
            if last_keepalive.elapsed() >= SSE_KEEPALIVE_INTERVAL {
                if tx
                    .send(Ok(Frame::data(Bytes::from_static(b": keep-alive\n\n"))))
                    .await
                    .is_err()
                {
                    return None;
                }
                last_keepalive = Instant::now();
            }
        }
        let elapsed = start.elapsed();
        if elapsed >= turn_timeout {
            return None;
        }
        if elapsed >= next_wake_at {
            wake_idx += 1;
            if !store.active_subscriptions().is_empty() {
                let _ = store.deliver_turn_event(event_msg, wake_idx as u32).await;
            }
            let gap = REWAKE_GAPS_SECS
                .get(wake_idx)
                .copied()
                .unwrap_or(*REWAKE_GAPS_SECS.last().unwrap_or(&300));
            next_wake_at += Duration::from_secs(gap);
        }
        tokio::time::sleep(POLL_REPLY_INTERVAL).await;
    }
}

pub fn compute_not_ready_reason(
    cfg: &DotBridgeConfig,
    has_key: bool,
    tunnel_client_installed: bool,
    active_subscriptions: usize,
    waiter_active: bool,
) -> Option<String> {
    if !cfg.enabled {
        return Some("ChatGPT Dot 연동이 꺼져 있습니다.".to_string());
    }
    // When an in-process or custom MCP bridge already has an active waiter or subscription (e.g.
    // external tunnel management or offline tests), allow traffic immediately.
    if active_subscriptions > 0 || waiter_active {
        return None;
    }
    if cfg.tunnel_id.as_deref().unwrap_or("").trim().is_empty() {
        return Some("OpenAI Tunnel ID(tunnel_...)를 먼저 입력하고 저장하세요.".to_string());
    }
    if !has_key {
        return Some("OpenAI 런타임 API 키(Tunnels Read + Use)를 입력하고 저장하세요.".to_string());
    }
    if cfg.auto_start_tunnel && !tunnel_client_installed {
        return Some(
            "공식 tunnel-client 실행 파일을 찾지 못했습니다(설치 후 PATH 또는 ~/.local/bin에 두세요)."
                .to_string(),
        );
    }
    Some(
        "ChatGPT Connectors에서 터널을 Refresh한 뒤, 개인 Dot 대화에 부트스트랩 프롬프트를 1회 보내 구독을 활성화하세요."
            .to_string(),
    )
}

#[derive(Clone, PartialEq, Eq)]
struct TunnelSpecKey {
    bin: PathBuf,
    tunnel_id: String,
    organization_id: Option<String>,
    control_plane: String,
    health_port: u16,
    key_fp: Option<FileFingerprint>,
}

async fn reconcile_tunnel_child(
    ctrl: &Arc<DotController>,
    active_child: &mut Option<(Child, TunnelSpecKey)>,
) {
    // Check if an existing child exited on its own.
    if let Some((ref mut child, _)) = active_child {
        if let Ok(Some(status)) = child.try_wait() {
            let mut st = ctrl.tunnel_state.lock().unwrap();
            st.running_pid = None;
            st.last_error = Some(format!("tunnel-client 종료됨 ({status})"));
            *active_child = None;
        }
    }

    let force_restart = {
        let mut st = ctrl.tunnel_state.lock().unwrap();
        std::mem::take(&mut st.force_restart)
    };
    if force_restart && active_child.is_some() {
        stop_tunnel_child(ctrl, active_child).await;
    }

    let cfg = ctrl.current_config();
    let should_run = cfg.enabled
        && cfg.auto_start_tunnel
        && cfg.tunnel_id.as_deref().is_some_and(|s| !s.trim().is_empty())
        && has_runtime_api_key(&ctrl.dot_dir);

    if !should_run {
        if active_child.is_some() {
            stop_tunnel_child(ctrl, active_child).await;
        }
        return;
    }

    let Some(tc_bin) = teamproxy_platform::find_tunnel_client() else {
        let mut st = ctrl.tunnel_state.lock().unwrap();
        st.running_pid = None;
        st.last_error = Some("tunnel-client 바이너리 미설치".to_string());
        return;
    };

    let spec_key = TunnelSpecKey {
        bin: tc_bin.clone(),
        tunnel_id: cfg.tunnel_id.clone().unwrap_or_default(),
        organization_id: cfg.organization_id.clone(),
        control_plane: cfg.effective_control_plane_url().to_string(),
        health_port: cfg.tunnel_health_port,
        key_fp: teamproxy_platform::file_fingerprint(&runtime_api_key_path(&ctrl.dot_dir)),
    };

    if let Some((_, ref running_spec)) = active_child {
        if running_spec == &spec_key {
            return;
        }
        stop_tunnel_child(ctrl, active_child).await;
    }

    let self_bin = match teamproxy_platform::resolve_current_exe() {
        Ok(p) => p,
        Err(e) => {
            ctrl.tunnel_state.lock().unwrap().last_error =
                Some(format!("teamproxy 실행 경로 확인 실패: {}", redact_log_line(&e.to_string())));
            return;
        }
    };
    let yaml_path = match write_tunnel_yaml(&cfg, &ctrl.dot_dir, &self_bin) {
        Ok(p) => p,
        Err(e) => {
            ctrl.tunnel_state.lock().unwrap().last_error =
                Some(redact_log_line(&format!("tunnel.yaml 생성 실패: {e}")));
            return;
        }
    };

    let log_path = ctrl.dot_dir.join("tunnel-client.log");
    let stdout_stdio = teamproxy_platform::open_private_log_file(&log_path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());
    let stderr_stdio = teamproxy_platform::open_private_log_file(&log_path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());

    let mut cmd = Command::new(&tc_bin);
    cmd.arg("run")
        .arg("--config")
        .arg(&yaml_path)
        .stdin(Stdio::null())
        .stdout(stdout_stdio)
        .stderr(stderr_stdio)
        .kill_on_drop(true);
    teamproxy_platform::configure_hidden_tokio_command(&mut cmd);

    match cmd.spawn() {
        Ok(child) => {
            let pid = child.id();
            info!(
                "[Codex Dot] Started tunnel-client (pid={:?}, tunnel={})",
                pid, spec_key.tunnel_id
            );
            let mut st = ctrl.tunnel_state.lock().unwrap();
            st.running_pid = pid;
            st.last_error = None;
            *active_child = Some((child, spec_key));
        }
        Err(e) => {
            let err_msg = redact_log_line(&format!("tunnel-client 실행 실패: {e}"));
            warn!("[Codex Dot] {err_msg}");
            let mut st = ctrl.tunnel_state.lock().unwrap();
            st.running_pid = None;
            st.last_error = Some(err_msg);
        }
    }
}

async fn stop_tunnel_child(
    ctrl: &Arc<DotController>,
    active_child: &mut Option<(Child, TunnelSpecKey)>,
) {
    if let Some((mut child, _)) = active_child.take() {
        if let Some(pid) = child.id() {
            teamproxy_platform::kill_process_tree(pid);
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    ctrl.tunnel_state.lock().unwrap().running_pid = None;
}

fn dot_json_response(status: StatusCode, body: Value) -> Response<BoxBody> {
    let bytes = Bytes::from(serde_json::to_vec(&body).unwrap_or_default());
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(
            Full::new(bytes)
                .map_err(|never: Infallible| match never {})
                .boxed(),
        )
        .unwrap()
}

/// Handle local `/teamproxy/dot/*` control endpoints on the Codex pool server.
pub async fn handle_dot_control_endpoint(
    method: &Method,
    path: &str,
    body_bytes: &[u8],
    is_remote_serve: bool,
    dot: Option<&Arc<DotController>>,
) -> Response<BoxBody> {
    if is_remote_serve {
        return dot_json_response(
            StatusCode::FORBIDDEN,
            json!({ "error": { "type": "permission_error", "message": "ChatGPT Dot bridge settings are local-only." } }),
        );
    }
    let Some(ctrl) = dot else {
        return dot_json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": { "type": "pool_mismatch", "message": "ChatGPT Dot 연동은 Codex(teamcodex) 풀 전용입니다." } }),
        );
    };

    if *method == Method::GET && path == "/teamproxy/dot/status" {
        let snap = ctrl.status_snapshot();
        return dot_json_response(
            StatusCode::OK,
            json!({
                "ok": true,
                "status": snap,
                "urls": {
                    "tunnelClientReleases": TUNNEL_CLIENT_RELEASES_URL,
                    "platformTunnels": PLATFORM_TUNNELS_URL,
                    "platformApiKeys": PLATFORM_API_KEYS_URL,
                    "chatgptConnectors": CHATGPT_CONNECTORS_URL,
                },
                "bootstrapPromptKo": BOOTSTRAP_PROMPT_KO,
            }),
        );
    }

    if *method != Method::POST {
        return dot_json_response(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({ "error": { "type": "method_not_allowed", "message": "Method not allowed." } }),
        );
    }

    match path {
        "/teamproxy/dot/toggle" => {
            let parsed: Value = serde_json::from_slice(body_bytes).unwrap_or_else(|_| json!({}));
            let target = parsed
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| !ctrl.is_enabled());
            match ctrl.set_enabled(target) {
                Ok(snap) => dot_json_response(StatusCode::OK, json!({ "ok": true, "status": snap })),
                Err(e) => dot_json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": { "type": "dot_config_error", "message": redact_log_line(&e.to_string()) } }),
                ),
            }
        }
        "/teamproxy/dot/config" => {
            let patch: DotConfigPatch = match serde_json::from_slice(body_bytes) {
                Ok(p) => p,
                Err(e) => {
                    return dot_json_response(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": { "type": "invalid_request_error", "message": format!("Invalid JSON: {e}") } }),
                    )
                }
            };
            match ctrl.apply_patch(patch) {
                Ok(snap) => dot_json_response(StatusCode::OK, json!({ "ok": true, "status": snap })),
                Err(e) => dot_json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": { "type": "dot_config_error", "message": redact_log_line(&e.to_string()) } }),
                ),
            }
        }
        "/teamproxy/dot/tunnel/restart" => {
            ctrl.request_tunnel_restart();
            dot_json_response(
                StatusCode::OK,
                json!({ "ok": true, "status": ctrl.status_snapshot() }),
            )
        }
        "/teamproxy/dot/reset-owner" => match ctrl.reset_owner_pin() {
            Ok(snap) => dot_json_response(StatusCode::OK, json!({ "ok": true, "status": snap })),
            Err(e) => dot_json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": { "type": "dot_spool_error", "message": redact_log_line(&e.to_string()) } }),
            ),
        },
        _ => dot_json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": { "type": "not_found_error", "message": "Unknown /teamproxy/dot resource." } }),
        ),
    }
}
