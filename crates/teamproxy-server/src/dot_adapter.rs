//! Runtime controller for `teamcodex`'s ChatGPT Dot mode:
//! - hot-reloads `<dot_dir>/config.json` without restarting the proxy server,
//! - **Default (`DotTransportMode::Ego`)**: zero-setup one-checkbox routing directly through the
//!   user's signed-in EGO browser ChatGPT Dot page (`https://chatgpt.com/dots/<id>`),
//! - **Headless (`DotTransportMode::Tunnel`)**: supervises the 100% pure-Rust built-in OpenAI
//!   Secure MCP Tunnel poller (`run_embedded_tunnel`, zero external `tunnel-client` install),
//! - answers `/codex/responses`, `/v1/responses`, `/v1/chat/completions`, and `/v1/models`
//!   exclusively through ChatGPT Dot (zero Codex upstream traffic, fail-closed on errors),
//! - exposes `/teamproxy/dot/{status,toggle,config,ego/probe,tunnel/restart,reset-owner}`.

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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Notify};

use crate::dot_protocol::{
    build_chat_completions_reply, build_responses_reply, classify_dot_route,
    parse_chat_completions_request, parse_responses_request, DotRoute, ParsedDotRequest,
};
use teamproxy_core::config::{redact_log_line, TeamProxyConfig};
use teamproxy_core::dot_bridge::{
    clear_runtime_api_key, dot_config_path, execute_ego_dot_turn_with_bin, has_runtime_api_key,
    load_dot_config, load_ego_dot_status, models_list_json, probe_ego_dot_with_bin,
    read_runtime_api_key, resolve_dot_dir, runtime_api_key_path, save_dot_config,
    save_runtime_api_key, set_dot_enabled, spool_dir, BridgeSpool, DotBridgeConfig,
    DotTransportMode, DotTurnReply, EgoDotStatus, EmbeddedTunnelConfig, EmbeddedTunnelStatus,
    SubscriptionPublicView, SubscriptionStore, BOOTSTRAP_PROMPT_KO, CHATGPT_CONNECTORS_URL,
    CHATGPT_HOME_URL, PLATFORM_API_KEYS_URL, PLATFORM_TUNNELS_URL,
};
use teamproxy_core::gemini_mcp::EGO_INSTALL_URL;
use teamproxy_platform::FileFingerprint;

type BoxBody = http_body_util::combinators::BoxBody<Bytes, io::Error>;

const POLL_REPLY_INTERVAL: Duration = Duration::from_millis(150);
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
const REWAKE_GAPS_SECS: &[u64] = &[45, 90, 180, 300];
const SUPERVISOR_TICK: Duration = Duration::from_secs(3);
const BUILTIN_RUST_TUNNEL_LABEL: &str = "built-in:rust";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DotStatusSnapshot {
    pub enabled: bool,
    #[serde(default)]
    pub transport: DotTransportMode,
    pub ready: bool,
    pub not_ready_reason_ko: Option<String>,
    pub dot_dir: String,
    #[serde(default)]
    pub ego_installed: bool,
    #[serde(default)]
    pub ego_path: Option<String>,
    #[serde(default)]
    pub ego_profile_id: Option<String>,
    #[serde(default)]
    pub ego_status: EgoDotStatus,
    pub tunnel_id: Option<String>,
    pub organization_id: Option<String>,
    pub has_api_key: bool,
    pub auto_start_tunnel: bool,
    pub tunnel_health_port: u16,
    pub default_dot_model: String,
    pub default_effort: String,
    pub turn_timeout_secs: u64,
    #[serde(default = "default_true")]
    pub embedded_tunnel: bool,
    pub tunnel_client_installed: bool,
    pub tunnel_client_path: Option<String>,
    pub tunnel_running: bool,
    #[serde(default)]
    pub tunnel_connected: bool,
    #[serde(default)]
    pub tunnel_handled_commands: u64,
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

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DotConfigPatch {
    pub enabled: Option<bool>,
    pub transport: Option<DotTransportMode>,
    pub ego_profile_id: Option<String>,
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
struct TunnelSupervisorControl {
    force_restart: bool,
}

pub struct DotController {
    dot_dir: PathBuf,
    ego_bin_override: Option<PathBuf>,
    spool: BridgeSpool,
    cache: Mutex<CachedDotConfig>,
    tunnel_status: Arc<Mutex<EmbeddedTunnelStatus>>,
    tunnel_ctrl: Mutex<TunnelSupervisorControl>,
    supervisor_wake: Notify,
    ego_turn_counter: AtomicU64,
}

impl DotController {
    pub fn new(pool_cfg: &TeamProxyConfig, config_path: Option<&Path>) -> Arc<Self> {
        let dot_dir = resolve_dot_dir(Some(pool_cfg), config_path);
        let ego_override = pool_cfg
            .extra
            .get("dotEgoBin")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(teamproxy_platform::expand_tilde);
        Self::with_options(dot_dir, ego_override)
    }

    pub fn for_dot_dir(dot_dir: PathBuf) -> Arc<Self> {
        Self::with_options(dot_dir, None)
    }

    pub fn with_options(dot_dir: PathBuf, ego_bin_override: Option<PathBuf>) -> Arc<Self> {
        let cfg_path = dot_config_path(&dot_dir);
        let fp = teamproxy_platform::file_fingerprint(&cfg_path);
        let initial = load_dot_config(&dot_dir).unwrap_or_default();
        let spool = BridgeSpool::new(spool_dir(&dot_dir));
        Arc::new(Self {
            dot_dir,
            ego_bin_override,
            spool,
            cache: Mutex::new(CachedDotConfig {
                fingerprint: fp,
                config: initial,
            }),
            tunnel_status: Arc::new(Mutex::new(EmbeddedTunnelStatus::default())),
            tunnel_ctrl: Mutex::new(TunnelSupervisorControl::default()),
            supervisor_wake: Notify::new(),
            ego_turn_counter: AtomicU64::new(0),
        })
    }

    pub fn dot_dir(&self) -> &Path {
        &self.dot_dir
    }

    fn resolve_ego_binary(&self) -> Option<PathBuf> {
        if let Some(ref ov) = self.ego_bin_override {
            return ov.is_file().then(|| ov.clone());
        }
        teamproxy_platform::find_ego_browser()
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
        let ego_bin = self.resolve_ego_binary();
        let ego_status = load_ego_dot_status(&self.dot_dir);

        let store =
            SubscriptionStore::new(self.spool.dir().to_path_buf(), cfg.allow_loopback_webhooks);
        let active_subs = store.active_subscriptions();
        let earliest_ms = active_subs.iter().filter_map(|s| s.refresh_before_ms).min();
        let sub_views = store.public_views();
        let spool_health = self.spool.health_summary();
        let tun_st = self.tunnel_status.lock().unwrap().clone();

        let not_ready = compute_not_ready_reason(
            &cfg,
            ego_bin.is_some(),
            &ego_status,
            has_key,
            active_subs.len(),
            spool_health.waiter_active,
        );
        let ready = cfg.enabled && not_ready.is_none();

        DotStatusSnapshot {
            enabled: cfg.enabled,
            transport: cfg.transport,
            ready,
            not_ready_reason_ko: not_ready,
            dot_dir: self.dot_dir.to_string_lossy().to_string(),
            ego_installed: ego_bin.is_some(),
            ego_path: ego_bin.map(|p| p.to_string_lossy().to_string()),
            ego_profile_id: cfg.ego_profile_id,
            ego_status,
            tunnel_id: cfg.tunnel_id,
            organization_id: cfg.organization_id,
            has_api_key: has_key,
            auto_start_tunnel: cfg.auto_start_tunnel,
            tunnel_health_port: cfg.tunnel_health_port,
            default_dot_model: cfg.default_dot_model,
            default_effort: cfg.default_effort,
            turn_timeout_secs: cfg.turn_timeout_secs,
            embedded_tunnel: true,
            tunnel_client_installed: true,
            tunnel_client_path: Some(BUILTIN_RUST_TUNNEL_LABEL.to_string()),
            tunnel_running: tun_st.running,
            tunnel_connected: tun_st.connected,
            tunnel_handled_commands: tun_st.handled_commands,
            tunnel_pid: tun_st.running.then(std::process::id),
            tunnel_last_error: tun_st.last_error,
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
        if let Some(tr) = patch.transport {
            cfg.transport = tr;
        }
        if let Some(pid) = patch.ego_profile_id {
            cfg.ego_profile_id = (!pid.trim().is_empty()).then(|| pid.trim().to_string());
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

    pub async fn probe_ego(&self) -> anyhow::Result<DotStatusSnapshot> {
        let cfg = self.current_config();
        let Some(ego_bin) = self.resolve_ego_binary() else {
            anyhow::bail!(
                "EGO 브라우저(ego-browser)가 설치되어 있지 않습니다. EGO를 설치하고 ChatGPT에 로그인하세요."
            );
        };
        probe_ego_dot_with_bin(&ego_bin, &self.dot_dir, cfg.ego_profile_id.as_deref()).await?;
        Ok(self.status_snapshot())
    }

    pub fn request_tunnel_restart(&self) {
        self.tunnel_ctrl.lock().unwrap().force_restart = true;
        self.supervisor_wake.notify_one();
    }

    pub fn reset_owner_pin(&self) -> anyhow::Result<DotStatusSnapshot> {
        self.spool.reset_owner_pin()?;
        Ok(self.status_snapshot())
    }

    /// Background supervisor keeping the pure-Rust embedded tunnel poller running when
    /// `transport == DotTransportMode::Tunnel` and Dot mode is enabled.
    pub fn spawn_supervisor(
        self: &Arc<Self>,
        mut shut_rx: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let me = self.clone();
        tokio::spawn(async move {
            let mut active_poller: Option<ActiveEmbeddedPoller> = None;
            let mut ticker = tokio::time::interval(SUPERVISOR_TICK);
            loop {
                reconcile_embedded_poller(&me, &mut active_poller).await;
                tokio::select! {
                    _ = shut_rx.changed() => {
                        stop_embedded_poller(&me, &mut active_poller).await;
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

        let turn_timeout = Duration::from_secs(cfg.turn_timeout_secs);
        match cfg.transport {
            DotTransportMode::Ego => {
                self.handle_ego_inference(route, parsed, cfg, turn_timeout)
                    .await
            }
            DotTransportMode::Tunnel => {
                self.handle_tunnel_inference(route, parsed, cfg, turn_timeout)
                    .await
            }
        }
    }

    async fn handle_ego_inference(
        self: &Arc<Self>,
        route: DotRoute,
        parsed: ParsedDotRequest,
        cfg: DotBridgeConfig,
        turn_timeout: Duration,
    ) -> Response<BoxBody> {
        let Some(ego_bin) = self.resolve_ego_binary() else {
            return dot_json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({
                    "error": {
                        "type": "dot_bridge_not_ready",
                        "code": "dot_bridge_not_ready",
                        "message": "[ChatGPT Dot 연동 대기] EGO 브라우저(ego-browser)가 설치되어 있지 않습니다. EGO를 설치하고 ChatGPT에 로그인하세요. (일반 Codex로의 자동 우회는 차단되어 있습니다.)"
                    }
                }),
            );
        };

        let seq = self.ego_turn_counter.fetch_add(1, Ordering::Relaxed) + 1;
        if parsed.stream {
            self.stream_ego_reply(route, parsed, cfg, ego_bin, turn_timeout, seq)
        } else {
            match execute_ego_dot_turn_with_bin(
                &ego_bin,
                &self.dot_dir,
                cfg.ego_profile_id.as_deref(),
                &parsed.submission.prompt_text,
                &parsed.submission.tools,
                turn_timeout,
                seq,
            )
            .await
            {
                Ok(reply) => {
                    let body = render_json_reply(route, &parsed, &reply);
                    dot_json_response(StatusCode::OK, body)
                }
                Err(e) => dot_json_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({
                        "error": {
                            "type": "dot_bridge_not_ready",
                            "code": "dot_bridge_not_ready",
                            "message": format!(
                                "[ChatGPT Dot 연동 오류] {} (일반 Codex로의 자동 우회는 차단되어 있습니다.)",
                                redact_log_line(&e.to_string())
                            )
                        }
                    }),
                ),
            }
        }
    }

    fn stream_ego_reply(
        self: &Arc<Self>,
        route: DotRoute,
        parsed: ParsedDotRequest,
        cfg: DotBridgeConfig,
        ego_bin: PathBuf,
        turn_timeout: Duration,
        seq: u64,
    ) -> Response<BoxBody> {
        let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(32);
        let dot_dir = self.dot_dir.clone();
        tokio::spawn(async move {
            let _ = tx
                .send(Ok(Frame::data(Bytes::from_static(
                    b": dot-ego-turn-started\n\n",
                ))))
                .await;

            let turn_fut = execute_ego_dot_turn_with_bin(
                &ego_bin,
                &dot_dir,
                cfg.ego_profile_id.as_deref(),
                &parsed.submission.prompt_text,
                &parsed.submission.tools,
                turn_timeout,
                seq,
            );
            tokio::pin!(turn_fut);
            let mut keepalive = tokio::time::interval(SSE_KEEPALIVE_INTERVAL);
            keepalive.tick().await;

            let outcome = loop {
                tokio::select! {
                    res = &mut turn_fut => break Some(res),
                    _ = keepalive.tick() => {
                        if tx
                            .send(Ok(Frame::data(Bytes::from_static(b": keep-alive\n\n"))))
                            .await
                            .is_err()
                        {
                            break None;
                        }
                    }
                }
            };

            let Some(res) = outcome else {
                return;
            };
            match res {
                Ok(reply) => {
                    for frame in render_sse_frames(route, &parsed, &reply) {
                        if tx.send(Ok(Frame::data(Bytes::from(frame)))).await.is_err() {
                            break;
                        }
                    }
                }
                Err(e) => {
                    let err_frame = format!(
                        "event: response.failed\ndata: {}\n\n",
                        json!({
                            "type": "response.failed",
                            "response": {
                                "status": "failed",
                                "error": {
                                    "code": "dot_bridge_not_ready",
                                    "message": redact_log_line(&e.to_string()),
                                }
                            }
                        })
                    );
                    let _ = tx.send(Ok(Frame::data(Bytes::from(err_frame)))).await;
                }
            }
        });

        sse_stream_response(rx)
    }

    async fn handle_tunnel_inference(
        self: &Arc<Self>,
        route: DotRoute,
        parsed: ParsedDotRequest,
        cfg: DotBridgeConfig,
        turn_timeout: Duration,
    ) -> Response<BoxBody> {
        let store =
            SubscriptionStore::new(self.spool.dir().to_path_buf(), cfg.allow_loopback_webhooks);
        let active_subs = store.active_subscriptions();
        let spool_health = self.spool.health_summary();

        if active_subs.is_empty() && !spool_health.waiter_active {
            let has_key = has_runtime_api_key(&self.dot_dir);
            let ego_status = EgoDotStatus::default();
            let reason = compute_not_ready_reason(&cfg, true, &ego_status, has_key, 0, false)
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

        if !submitted.waiter_active && !active_subs.is_empty() {
            let ev_val = submitted.message.to_event_source_value();
            let _ = store.deliver_turn_event(&ev_val, 0).await;
        }

        if parsed.stream {
            self.stream_tunnel_reply(
                route,
                parsed,
                submitted.seq,
                submitted.message.to_event_source_value(),
                store,
                turn_timeout,
            )
        } else {
            self.await_buffered_tunnel_reply(
                route,
                parsed,
                submitted.seq,
                submitted.message.to_event_source_value(),
                store,
                turn_timeout,
            )
            .await
        }
    }

    async fn await_buffered_tunnel_reply(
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
                let body = render_json_reply(route, &parsed, &reply);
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

    fn stream_tunnel_reply(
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
            let _ = tx
                .send(Ok(Frame::data(Bytes::from_static(
                    b": dot-turn-queued\n\n",
                ))))
                .await;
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
                    for frame in render_sse_frames(route, &parsed, &reply) {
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

        sse_stream_response(rx)
    }
}

fn render_json_reply(route: DotRoute, parsed: &ParsedDotRequest, reply: &DotTurnReply) -> Value {
    match route {
        DotRoute::Responses => {
            build_responses_reply(
                &parsed.spec.requested_model,
                reply,
                &parsed.tool_kinds,
                parsed.estimated_input_tokens,
            )
            .0
        }
        DotRoute::ChatCompletions => {
            build_chat_completions_reply(
                &parsed.spec.requested_model,
                reply,
                parsed.estimated_input_tokens,
            )
            .0
        }
        _ => json!({}),
    }
}

fn render_sse_frames(
    route: DotRoute,
    parsed: &ParsedDotRequest,
    reply: &DotTurnReply,
) -> Vec<String> {
    match route {
        DotRoute::Responses => {
            build_responses_reply(
                &parsed.spec.requested_model,
                reply,
                &parsed.tool_kinds,
                parsed.estimated_input_tokens,
            )
            .1
        }
        DotRoute::ChatCompletions => {
            build_chat_completions_reply(
                &parsed.spec.requested_model,
                reply,
                parsed.estimated_input_tokens,
            )
            .1
        }
        _ => Vec::new(),
    }
}

fn sse_stream_response(rx: mpsc::Receiver<Result<Frame<Bytes>, io::Error>>) -> Response<BoxBody> {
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
    ego_installed: bool,
    ego_status: &EgoDotStatus,
    has_key: bool,
    active_subscriptions: usize,
    waiter_active: bool,
) -> Option<String> {
    if !cfg.enabled {
        return Some("ChatGPT Dot 연동이 꺼져 있습니다.".to_string());
    }
    match cfg.transport {
        DotTransportMode::Ego => {
            if !ego_installed {
                return Some(
                    "EGO 브라우저(ego-browser)가 설치되어 있지 않습니다. EGO를 설치하고 ChatGPT에 로그인하세요."
                        .to_string(),
                );
            }
            if let Some(ref err) = ego_status.last_error {
                if !ego_status.ready && !err.trim().is_empty() {
                    return Some(err.clone());
                }
            }
            None
        }
        DotTransportMode::Tunnel => {
            if active_subscriptions > 0 || waiter_active {
                return None;
            }
            if cfg.tunnel_id.as_deref().unwrap_or("").trim().is_empty() {
                return Some("OpenAI Tunnel ID(tunnel_...)를 먼저 입력하고 저장하세요.".to_string());
            }
            if !has_key {
                return Some(
                    "OpenAI 런타임 API 키(Tunnels Read + Use)를 입력하고 저장하세요.".to_string(),
                );
            }
            Some(
                "순수 Rust 내장 터널 대기 중 — ChatGPT Connectors에서 터널을 Refresh한 뒤 개인 Dot 대화에 부트스트랩 프롬프트를 1회 보내 구독을 활성화하세요."
                    .to_string(),
            )
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct EmbeddedPollerSpecKey {
    tunnel_id: String,
    organization_id: Option<String>,
    control_plane: String,
    key_fp: Option<FileFingerprint>,
}

struct ActiveEmbeddedPoller {
    spec: EmbeddedPollerSpecKey,
    stop_tx: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
}

async fn reconcile_embedded_poller(
    ctrl: &Arc<DotController>,
    active: &mut Option<ActiveEmbeddedPoller>,
) {
    if let Some(ref p) = active {
        if p.handle.is_finished() {
            *active = None;
        }
    }

    let force_restart = {
        let mut st = ctrl.tunnel_ctrl.lock().unwrap();
        std::mem::take(&mut st.force_restart)
    };
    if force_restart && active.is_some() {
        stop_embedded_poller(ctrl, active).await;
    }

    let cfg = ctrl.current_config();
    let api_key = read_runtime_api_key(&ctrl.dot_dir);
    let should_run = cfg.enabled
        && cfg.transport == DotTransportMode::Tunnel
        && cfg.auto_start_tunnel
        && cfg
            .tunnel_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        && api_key.is_some();

    if !should_run {
        if active.is_some() {
            stop_embedded_poller(ctrl, active).await;
        }
        return;
    }

    let spec = EmbeddedPollerSpecKey {
        tunnel_id: cfg.tunnel_id.clone().unwrap_or_default(),
        organization_id: cfg.organization_id.clone(),
        control_plane: cfg.effective_control_plane_url().to_string(),
        key_fp: teamproxy_platform::file_fingerprint(&runtime_api_key_path(&ctrl.dot_dir)),
    };

    if let Some(ref running) = active {
        if running.spec == spec {
            return;
        }
        stop_embedded_poller(ctrl, active).await;
    }

    let (stop_tx, stop_rx) = watch::channel(false);
    let tun_cfg = EmbeddedTunnelConfig {
        control_plane_url: spec.control_plane.clone(),
        tunnel_id: spec.tunnel_id.clone(),
        api_key: api_key.unwrap_or_default(),
        organization_id: spec.organization_id.clone(),
        dot_dir: ctrl.dot_dir.clone(),
    };
    let status_arc = ctrl.tunnel_status.clone();
    let handle = tokio::spawn(teamproxy_core::dot_bridge::run_embedded_tunnel(
        tun_cfg, status_arc, stop_rx,
    ));
    *active = Some(ActiveEmbeddedPoller {
        spec,
        stop_tx,
        handle,
    });
}

async fn stop_embedded_poller(
    ctrl: &Arc<DotController>,
    active: &mut Option<ActiveEmbeddedPoller>,
) {
    if let Some(poller) = active.take() {
        let _ = poller.stop_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), poller.handle).await;
    }
    let mut st = ctrl.tunnel_status.lock().unwrap();
    st.running = false;
    st.connected = false;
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
                    "egoInstall": EGO_INSTALL_URL,
                    "chatgptHome": CHATGPT_HOME_URL,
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
                Ok(snap) => {
                    dot_json_response(StatusCode::OK, json!({ "ok": true, "status": snap }))
                }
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
                Ok(snap) => {
                    dot_json_response(StatusCode::OK, json!({ "ok": true, "status": snap }))
                }
                Err(e) => dot_json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": { "type": "dot_config_error", "message": redact_log_line(&e.to_string()) } }),
                ),
            }
        }
        "/teamproxy/dot/ego/probe" => match ctrl.probe_ego().await {
            Ok(snap) => dot_json_response(StatusCode::OK, json!({ "ok": true, "status": snap })),
            Err(e) => dot_json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({
                    "error": {
                        "type": "dot_ego_not_ready",
                        "message": redact_log_line(&e.to_string()),
                    },
                    "status": ctrl.status_snapshot(),
                }),
            ),
        },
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
