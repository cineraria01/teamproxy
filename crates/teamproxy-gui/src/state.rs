//! Elm-architecture application state, messages, pure transitions, and unit tests for TeamProxy GUI.

use crate::backend::{
    self, AccountCardVm, ByokActionOutcome, DashboardSnapshot, InstallViewState, LoginStreamEvent,
    PoolDetailSnapshot, PoolOverview, SharedByokViewState,
};
use crate::theme::AppThemeMode;
use crate::tray::{self, SystemTrayHandle, TrayCommand};
use iced::task::Handle as TaskHandle;
use iced::{window, Task};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use teamproxy_core::config::{now_ms, PoolKind};
use teamproxy_core::providers::gateway::GatewayPreset;
use teamproxy_platform::open_browser;
use tokio::sync::oneshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavTab {
    Dashboard,
    Byok,
    Remote,
    Install,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddAccountTab {
    Browser,
    Import,
    ApiKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginFlowState {
    Idle,
    Waiting {
        auth_url: Option<String>,
        user_code: Option<String>,
        supports_manual_code: bool,
        status_text: String,
    },
    Error(String),
}

#[derive(Debug, Clone)]
pub struct AddAccountModalState {
    pub pool: PoolKind,
    pub tab: AddAccountTab,
    pub account_name: String,
    pub device_auth: bool,
    pub import_file: String,
    pub api_key: String,
    pub show_api_key: bool,
    pub manual_code_input: String,
    pub gateway_preset: GatewayPreset,
    pub gateway_url: String,
    pub gateway_model: String,
    pub flow: LoginFlowState,
    pub is_reauth: bool,
}

impl AddAccountModalState {
    pub fn new(pool: PoolKind, suggested_name: String) -> Self {
        let default_preset = GatewayPreset::OpenRouter;
        Self {
            pool,
            tab: AddAccountTab::Browser,
            account_name: if pool == PoolKind::Gateway {
                "openrouter-1".to_string()
            } else {
                suggested_name
            },
            device_auth: false,
            import_file: String::new(),
            api_key: String::new(),
            show_api_key: false,
            manual_code_input: String::new(),
            gateway_preset: default_preset,
            gateway_url: default_preset.default_base_url().to_string(),
            gateway_model: String::new(),
            flow: LoginFlowState::Idle,
            is_reauth: false,
        }
    }

    pub fn for_reauth(pool: PoolKind, existing_name: String) -> Self {
        let default_preset = GatewayPreset::OpenRouter;
        Self {
            pool,
            tab: AddAccountTab::Browser,
            account_name: existing_name,
            device_auth: false,
            import_file: String::new(),
            api_key: String::new(),
            show_api_key: false,
            manual_code_input: String::new(),
            gateway_preset: default_preset,
            gateway_url: default_preset.default_base_url().to_string(),
            gateway_model: String::new(),
            flow: LoginFlowState::Idle,
            is_reauth: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmAction {
    RemoveAccount {
        pool: PoolKind,
        n: usize,
        name: String,
    },
    RotateByokKey {
        pool: PoolKind,
    },
    RotateSharedByokKey,
    RotateRemoteToken {
        pool: PoolKind,
    },
    UninstallAll {
        purge: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub message: String,
    pub is_error: bool,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone)]
pub enum Message {
    // Lifecycle & polling & tray
    TickRefresh,
    SnapshotLoaded(Box<DashboardSnapshot>),
    SelectedPoolLoaded {
        seq: u64,
        overview: Box<PoolOverview>,
        detail: Box<PoolDetailSnapshot>,
    },
    InstallStatusLoaded(Box<InstallViewState>),
    FontLoaded(Result<(), iced::font::Error>),
    WindowOpened(window::Id),
    WindowCloseRequested(window::Id),
    TrayEvent(TrayCommand),
    QuitApp,
    ToggleAlwaysOn(bool),
    AlwaysOnFinished(bool, Result<String, String>),

    // Gateway add modal controls
    SelectGatewayPreset(GatewayPreset),
    GatewayUrlChanged(String),
    GatewayModelChanged(String),
    SubmitGatewayAccount,

    // Navigation & appearance
    SelectPool(PoolKind),
    SelectNav(NavTab),
    ToggleTheme,

    // Server lifecycle
    StartServer,
    StopServer,
    RestartServer,
    ReloadPool,

    // Account controls
    UseAccount(usize, String),
    UseAuto,
    ToggleAccountEnabled(usize, String, bool),
    MovePriorityUp(usize, String),
    MovePriorityDown(usize, String),
    ClearPriority(usize, String),
    RequestRemoveAccount(usize, String),
    OpenReauthModal(String),

    // Add account / login modal
    OpenAddAccountModal,
    CloseAddAccountModal,
    SetAddAccountTab(AddAccountTab),
    AddModalNameChanged(String),
    AddModalDeviceAuthToggled(bool),
    AddModalImportFileChanged(String),
    AddModalApiKeyChanged(String),
    AddModalToggleShowApiKey,
    AddModalManualCodeChanged(String),
    StartBrowserLogin,
    SubmitManualAuthCode,
    LoginEvent(LoginStreamEvent),
    SubmitImportAccount,
    SubmitApiKeyAccount,

    // BYOK controls
    ByokEnableAuto,
    ByokEnableFinished(Result<ByokActionOutcome, String>),
    ByokDisable,
    RequestByokRotate,
    ToggleShowByokKey,
    ToggleByokAllowLocal(bool),
    ToggleShowSharedByokKey,
    RequestSharedByokRotate,
    SharedByokUserChanged(String),
    SharedByokPasswordChanged(String),
    SubmitSharedByokAuth,
    ClearSharedByokAuth,
    SharedByokActionFinished(String, Result<SharedByokViewState, String>),

    // Remote controls
    ToggleRemoteEnabled(bool),
    RequestRemoteRotateToken,
    ToggleShowRemoteToken,
    RemoteClientUrlChanged(String),
    RemoteClientTokenChanged(String),
    SubmitRemoteClientConnect,
    DisconnectRemoteClient,

    // Install / CLI controls
    ToggleInstallWithService(bool),
    RunInstall,
    RequestUninstall(bool),

    // Modals, clipboard, browser, toasts
    ConfirmModalProceed,
    ConfirmModalCancel,
    CopyText(String, String),
    OpenUrl(String),
    ActionFinished(Result<String, String>),
    DismissToast,
}

pub struct AppState {
    pub theme_mode: AppThemeMode,
    pub selected_pool: PoolKind,
    pub nav_tab: NavTab,
    pub overviews: Vec<PoolOverview>,
    pub detail: PoolDetailSnapshot,
    pub detail_cache: HashMap<PoolKind, PoolDetailSnapshot>,
    pub selected_seq: u64,
    pub refresh_in_flight: bool,
    pub install: InstallViewState,
    pub busy_action: Option<String>,
    pub toast: Option<Toast>,
    pub show_byok_key: bool,
    pub shared_byok: SharedByokViewState,
    pub show_shared_byok_key: bool,
    pub shared_auth_user_input: String,
    pub shared_auth_pass_input: String,
    pub show_remote_token: bool,
    pub remote_client_url_input: String,
    pub remote_client_token_input: String,
    pub install_with_service: bool,
    pub always_on: bool,
    pub start_minimized: bool,
    pub window_id: Option<window::Id>,
    pub window_hidden: bool,
    pub tray: Option<SystemTrayHandle>,
    pub tray_initialized: bool,
    pub instance_guard: Option<Arc<teamproxy_platform::SingleInstanceGuard>>,
    pub add_modal: Option<AddAccountModalState>,
    pub confirm_modal: Option<ConfirmAction>,
    pub active_login_handle: Option<TaskHandle>,
    pub manual_code_tx: Option<Arc<Mutex<Option<oneshot::Sender<String>>>>>,
}

impl AppState {
    pub fn initial() -> Self {
        let selected_pool = PoolKind::Anthropic;
        let overviews = PoolKind::ALL
            .iter()
            .map(|&pool| PoolOverview {
                pool,
                port: pool.default_port(),
                running: false,
                usable: 0,
                total: 0,
                active_account: None,
                manual_account: None,
            })
            .collect();
        Self {
            theme_mode: AppThemeMode::Dark,
            selected_pool,
            nav_tab: NavTab::Dashboard,
            overviews,
            detail: PoolDetailSnapshot::empty(selected_pool),
            detail_cache: HashMap::new(),
            selected_seq: 0,
            refresh_in_flight: false,
            install: InstallViewState::default(),
            busy_action: None,
            toast: None,
            show_byok_key: false,
            shared_byok: SharedByokViewState::default(),
            show_shared_byok_key: false,
            shared_auth_user_input: String::new(),
            shared_auth_pass_input: String::new(),
            show_remote_token: false,
            remote_client_url_input: String::new(),
            remote_client_token_input: String::new(),
            install_with_service: true,
            always_on: false,
            start_minimized: false,
            window_id: None,
            window_hidden: false,
            tray: None,
            tray_initialized: false,
            instance_guard: None,
            add_modal: None,
            confirm_modal: None,
            active_login_handle: None,
            manual_code_tx: None,
        }
    }

    pub fn boot(
        cjk_font_bytes: Option<Vec<u8>>,
        start_minimized: bool,
        instance_guard: Option<Arc<teamproxy_platform::SingleInstanceGuard>>,
    ) -> (Self, Task<Message>) {
        let mut state = Self::initial();
        let prefs = backend::load_gui_preferences();
        state.always_on = prefs.always_on || start_minimized;
        state.start_minimized = start_minimized;
        state.instance_guard = instance_guard;
        let pool = state.selected_pool;
        state.detail = backend::build_instant_offline_detail(pool);
        state.shared_byok = backend::load_shared_byok_view_state();
        if state.shared_auth_user_input.is_empty() && !state.shared_byok.username.is_empty() {
            state.shared_auth_user_input = state.shared_byok.username.clone();
        }
        state.selected_seq = 1;
        state.refresh_in_flight = true;
        let seq = state.selected_seq;
        // Fast-path selected pool arrives in ~2–45ms; full 6-pool overview & OS install status
        // run independently in parallel without blocking the active dashboard view.
        let fast_task = Task::perform(backend::fetch_selected_pool_snapshot(pool), move |(ov, det)| {
            Message::SelectedPoolLoaded {
                seq,
                overview: Box::new(ov),
                detail: Box::new(det),
            }
        });
        let fetch_task = Task::perform(backend::fetch_dashboard_snapshot(pool), |s| {
            Message::SnapshotLoaded(Box::new(s))
        });
        let install_task = Task::perform(backend::fetch_install_status(), |inst| {
            Message::InstallStatusLoaded(Box::new(inst))
        });
        let mut tasks = vec![fast_task, fetch_task, install_task];
        if let Some(bytes) = cjk_font_bytes {
            tasks.push(iced::font::load(bytes).map(Message::FontLoaded));
        }
        if start_minimized {
            tasks.push(Task::perform(
                backend::autostart_active_pool_servers(),
                Message::ActionFinished,
            ));
        }
        (state, Task::batch(tasks))
    }

    pub fn push_toast(&mut self, message: impl Into<String>, is_error: bool) {
        self.toast = Some(Toast {
            message: message.into(),
            is_error,
            created_at_ms: now_ms(),
        });
    }

    pub fn apply_snapshot(&mut self, snap: DashboardSnapshot) {
        self.refresh_in_flight = false;
        self.overviews = snap.overviews;
        self.detail_cache
            .insert(snap.detail.pool, snap.detail.clone());
        if snap.detail.pool == self.selected_pool {
            self.detail = snap.detail;
        }
        self.shared_byok = snap.shared_byok;
        if self.shared_auth_user_input.is_empty() && !self.shared_byok.username.is_empty() {
            self.shared_auth_user_input = self.shared_byok.username.clone();
        }
        if let Some(install) = snap.install {
            self.install = install;
        }
        if let Some(ref t) = self.toast {
            if now_ms() - t.created_at_ms > 7_000 {
                self.toast = None;
            }
        }
    }

    pub fn apply_selected_pool_update(
        &mut self,
        seq: u64,
        overview: PoolOverview,
        detail: PoolDetailSnapshot,
    ) {
        if let Some(slot) = self.overviews.iter_mut().find(|o| o.pool == overview.pool) {
            *slot = overview;
        }
        self.detail_cache.insert(detail.pool, detail.clone());
        if seq == self.selected_seq && detail.pool == self.selected_pool {
            self.detail = detail;
        }
    }

    pub fn cancel_active_login(&mut self) {
        if let Some(handle) = self.active_login_handle.take() {
            handle.abort();
        }
        self.manual_code_tx = None;
    }

    pub fn submit_manual_code_now(&mut self) -> Result<(), String> {
        let raw = self
            .add_modal
            .as_ref()
            .map(|m| m.manual_code_input.trim().to_string())
            .unwrap_or_default();
        if raw.is_empty() {
            return Err("인증 코드를 붙여넣은 뒤 제출을 눌러주세요.".to_string());
        }
        let sender = self
            .manual_code_tx
            .as_ref()
            .and_then(|arc| arc.lock().ok().and_then(|mut g| g.take()));
        if let Some(tx) = sender {
            let _ = tx.send(raw);
            if let Some(ref mut modal) = self.add_modal {
                modal.manual_code_input.clear();
                if let LoginFlowState::Waiting {
                    ref mut status_text,
                    ..
                } = modal.flow
                {
                    *status_text = "입력한 인증 코드로 토큰을 교환하는 중...".to_string();
                }
            }
            Ok(())
        } else {
            Err("현재 수동 코드 입력을 대기 중인 로그인이 없습니다.".to_string())
        }
    }

    pub fn apply_login_event(&mut self, ev: LoginStreamEvent) -> bool {
        let mut need_refresh = false;
        match ev {
            LoginStreamEvent::AuthUrl {
                url,
                user_code,
                supports_manual_code,
            } => {
                if let Some(ref mut modal) = self.add_modal {
                    let status_text = if user_code.is_some() {
                        "브라우저에서 아래 인증 코드를 입력해 로그인을 완료하세요.".to_string()
                    } else {
                        "브라우저에서 로그인 완료를 기다리는 중...".to_string()
                    };
                    modal.flow = LoginFlowState::Waiting {
                        auth_url: Some(url),
                        user_code,
                        supports_manual_code,
                        status_text,
                    };
                }
            }
            LoginStreamEvent::Status(msg) => {
                if let Some(ref mut modal) = self.add_modal {
                    match modal.flow {
                        LoginFlowState::Waiting {
                            ref mut status_text,
                            ..
                        } => *status_text = msg,
                        _ => {
                            modal.flow = LoginFlowState::Waiting {
                                auth_url: None,
                                user_code: None,
                                supports_manual_code: modal.pool == PoolKind::Anthropic,
                                status_text: msg,
                            };
                        }
                    }
                }
            }
            LoginStreamEvent::Finished(Ok(ok_msg)) => {
                self.active_login_handle = None;
                self.manual_code_tx = None;
                self.add_modal = None;
                self.busy_action = None;
                self.push_toast(ok_msg, false);
                need_refresh = true;
            }
            LoginStreamEvent::Finished(Err(err_msg)) => {
                self.active_login_handle = None;
                self.manual_code_tx = None;
                self.busy_action = None;
                if let Some(ref mut modal) = self.add_modal {
                    modal.flow = LoginFlowState::Error(err_msg.clone());
                }
                self.push_toast(err_msg, true);
            }
        }
        need_refresh
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::FontLoaded(_) => Task::none(),
            Message::WindowOpened(id) => {
                self.window_id = Some(id);
                let mut tasks = Vec::new();
                if !self.tray_initialized {
                    self.tray_initialized = true;
                    let (handle, rx) =
                        tray::init_system_tray(self.always_on, self.instance_guard.as_deref());
                    self.tray = handle;
                    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                        rx.recv().await.map(|cmd| (cmd, rx))
                    });
                    tasks.push(Task::run(stream, Message::TrayEvent));
                }
                if self.start_minimized {
                    self.start_minimized = false;
                    self.window_hidden = true;
                    tasks.push(window::set_mode(id, window::Mode::Hidden));
                }
                Task::batch(tasks)
            }
            Message::WindowCloseRequested(id) => {
                self.window_id = Some(id);
                // Always stay resident in the system tray on close (like Suya Apps),
                // exiting only on explicit Quit or headless environments without a tray.
                let headless_no_tray = self.tray_initialized && self.tray.is_none();
                if headless_no_tray && !self.always_on {
                    iced::exit()
                } else {
                    self.window_hidden = true;
                    window::set_mode(id, window::Mode::Hidden)
                }
            }
            Message::TrayEvent(cmd) => match cmd {
                TrayCommand::OpenDashboard => {
                    self.window_hidden = false;
                    teamproxy_platform::activate_current_app();
                    let restore = |id: window::Id| {
                        window::set_mode(id, window::Mode::Windowed)
                            .chain(window::minimize(id, false))
                            .chain(window::gain_focus(id))
                    };
                    let win_task = if let Some(id) = self.window_id {
                        restore(id)
                    } else {
                        window::oldest().then(move |opt| match opt {
                            Some(id) => restore(id),
                            None => Task::none(),
                        })
                    };
                    let pool = self.selected_pool;
                    self.selected_seq = self.selected_seq.saturating_add(1);
                    let seq = self.selected_seq;
                    let fast_task = Task::perform(
                        backend::fetch_selected_pool_snapshot(pool),
                        move |(ov, det)| Message::SelectedPoolLoaded {
                            seq,
                            overview: Box::new(ov),
                            detail: Box::new(det),
                        },
                    );
                    let full_task = if !self.refresh_in_flight {
                        self.refresh_in_flight = true;
                        Task::perform(backend::fetch_dashboard_snapshot(pool), |s| {
                            Message::SnapshotLoaded(Box::new(s))
                        })
                    } else {
                        Task::none()
                    };
                    Task::batch([win_task, fast_task, full_task])
                }
                TrayCommand::QuitApp => iced::exit(),
            },
            Message::QuitApp => iced::exit(),
            Message::ToggleAlwaysOn(enable) => {
                self.busy_action = Some(if enable {
                    "항상 켜두기 설정 및 활성 풀 시작 중...".to_string()
                } else {
                    "항상 켜두기 해제 중...".to_string()
                });
                if enable {
                    Task::perform(backend::enable_always_on_mode(), move |res| {
                        Message::AlwaysOnFinished(true, res)
                    })
                } else {
                    Task::perform(backend::disable_always_on_mode(), move |res| {
                        Message::AlwaysOnFinished(false, res)
                    })
                }
            }
            Message::AlwaysOnFinished(target_enabled, res) => {
                self.busy_action = None;
                match res {
                    Ok(msg) => {
                        self.always_on = target_enabled;
                        if let Some(ref t) = self.tray {
                            t.set_always_on_status(target_enabled);
                        }
                        self.push_toast(msg, false);
                    }
                    Err(err) => {
                        self.push_toast(err, true);
                    }
                }
                let pool = self.selected_pool;
                Task::perform(backend::fetch_dashboard_snapshot(pool), |s| {
                    Message::SnapshotLoaded(Box::new(s))
                })
            }
            Message::SelectGatewayPreset(preset) => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.gateway_preset = preset;
                    modal.gateway_url = preset.default_base_url().to_string();
                    if modal.account_name.is_empty()
                        || modal.account_name.starts_with("openrouter-")
                        || modal.account_name.starts_with("opengateway-")
                        || modal.account_name.starts_with("custom-")
                        || modal.account_name.starts_with("gateway-")
                    {
                        modal.account_name = format!("{}-1", preset.id());
                    }
                }
                Task::none()
            }
            Message::GatewayUrlChanged(val) => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.gateway_url = val;
                }
                Task::none()
            }
            Message::GatewayModelChanged(val) => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.gateway_model = val;
                }
                Task::none()
            }
            Message::SubmitGatewayAccount => {
                let Some(ref modal) = self.add_modal else {
                    return Task::none();
                };
                let preset = modal.gateway_preset;
                let name = modal.account_name.clone();
                let api_key = modal.api_key.clone();
                let url = modal.gateway_url.clone();
                let model = modal.gateway_model.clone();
                self.busy_action = Some("게이트웨이 키 추가 중...".to_string());
                Task::perform(
                    backend::add_gateway_account(preset, name, api_key, url, model),
                    |res| Message::LoginEvent(LoginStreamEvent::Finished(res)),
                )
            }
            Message::TickRefresh => {
                if self.window_hidden || self.refresh_in_flight {
                    return Task::none();
                }
                self.refresh_in_flight = true;
                let pool = self.selected_pool;
                Task::perform(backend::fetch_dashboard_snapshot(pool), |s| {
                    Message::SnapshotLoaded(Box::new(s))
                })
            }
            Message::SnapshotLoaded(snap) => {
                self.apply_snapshot(*snap);
                Task::none()
            }
            Message::SelectedPoolLoaded {
                seq,
                overview,
                detail,
            } => {
                self.apply_selected_pool_update(seq, *overview, *detail);
                Task::none()
            }
            Message::InstallStatusLoaded(install) => {
                self.install = *install;
                Task::none()
            }
            Message::SelectPool(pool) => {
                if self.selected_pool != pool {
                    self.selected_pool = pool;
                    self.show_byok_key = false;
                    self.show_remote_token = false;
                    // Never wipe to an empty screen: show cached snapshot (0ms) or instant offline preview.
                    self.detail = self
                        .detail_cache
                        .get(&pool)
                        .cloned()
                        .unwrap_or_else(|| backend::build_instant_offline_detail(pool));
                }
                self.selected_seq = self.selected_seq.saturating_add(1);
                let seq = self.selected_seq;
                Task::perform(backend::fetch_selected_pool_snapshot(pool), move |(ov, det)| {
                    Message::SelectedPoolLoaded {
                        seq,
                        overview: Box::new(ov),
                        detail: Box::new(det),
                    }
                })
            }
            Message::SelectNav(tab) => {
                self.nav_tab = tab;
                if tab == NavTab::Install {
                    Task::perform(backend::fetch_install_status(), |inst| {
                        Message::InstallStatusLoaded(Box::new(inst))
                    })
                } else {
                    Task::none()
                }
            }
            Message::ToggleTheme => {
                self.theme_mode = self.theme_mode.toggle();
                Task::none()
            }
            Message::StartServer => {
                let pool = self.selected_pool;
                self.busy_action = Some("서버 시작 중...".to_string());
                Task::perform(backend::server_start(pool), Message::ActionFinished)
            }
            Message::StopServer => {
                let pool = self.selected_pool;
                self.busy_action = Some("서버 중지 중...".to_string());
                Task::perform(backend::server_stop(pool), Message::ActionFinished)
            }
            Message::RestartServer => {
                let pool = self.selected_pool;
                self.busy_action = Some("서버 재시작 중...".to_string());
                Task::perform(backend::server_restart(pool), Message::ActionFinished)
            }
            Message::ReloadPool => {
                let pool = self.selected_pool;
                self.busy_action = Some("사용량 새로고침 중...".to_string());
                Task::perform(backend::reload_pool(pool), Message::ActionFinished)
            }
            Message::UseAccount(n, name) => {
                let pool = self.selected_pool;
                self.busy_action = Some(format!("계정 \"{name}\" 전환 중..."));
                Task::perform(backend::account_use(pool, n, name), Message::ActionFinished)
            }
            Message::UseAuto => {
                let pool = self.selected_pool;
                self.busy_action = Some("자동 선택 복귀 중...".to_string());
                Task::perform(backend::account_use_auto(pool), Message::ActionFinished)
            }
            Message::ToggleAccountEnabled(n, name, enable) => {
                let pool = self.selected_pool;
                self.busy_action = Some(format!(
                    "계정 \"{name}\" {} 중...",
                    if enable { "켜기" } else { "끄기" }
                ));
                Task::perform(
                    backend::account_set_enabled(pool, n, name, enable),
                    Message::ActionFinished,
                )
            }
            Message::MovePriorityUp(n, name) => {
                let pool = self.selected_pool;
                let target = compute_move_priority(&self.detail.accounts, &name, true);
                self.busy_action = Some(format!("계정 \"{name}\" 우선순위 올리는 중..."));
                Task::perform(
                    backend::account_set_priority(pool, n, name, target),
                    Message::ActionFinished,
                )
            }
            Message::MovePriorityDown(n, name) => {
                let pool = self.selected_pool;
                let target = compute_move_priority(&self.detail.accounts, &name, false);
                self.busy_action = Some(format!("계정 \"{name}\" 우선순위 내리는 중..."));
                Task::perform(
                    backend::account_set_priority(pool, n, name, target),
                    Message::ActionFinished,
                )
            }
            Message::ClearPriority(n, name) => {
                let pool = self.selected_pool;
                self.busy_action = Some(format!("계정 \"{name}\" 우선순위 해제 중..."));
                Task::perform(
                    backend::account_set_priority(pool, n, name, None),
                    Message::ActionFinished,
                )
            }
            Message::RequestRemoveAccount(n, name) => {
                self.confirm_modal = Some(ConfirmAction::RemoveAccount {
                    pool: self.selected_pool,
                    n,
                    name,
                });
                Task::none()
            }
            Message::OpenReauthModal(name) => {
                self.cancel_active_login();
                self.add_modal = Some(AddAccountModalState::for_reauth(self.selected_pool, name));
                Task::none()
            }
            Message::OpenAddAccountModal => {
                self.cancel_active_login();
                let suggested =
                    backend::suggest_next_account_name(self.selected_pool, &self.detail.accounts);
                self.add_modal = Some(AddAccountModalState::new(self.selected_pool, suggested));
                Task::none()
            }
            Message::CloseAddAccountModal => {
                self.cancel_active_login();
                self.add_modal = None;
                self.busy_action = None;
                Task::none()
            }
            Message::SetAddAccountTab(tab) => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.tab = tab;
                    if matches!(modal.flow, LoginFlowState::Error(_)) {
                        modal.flow = LoginFlowState::Idle;
                    }
                }
                Task::none()
            }
            Message::AddModalNameChanged(val) => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.account_name = val;
                }
                Task::none()
            }
            Message::AddModalDeviceAuthToggled(val) => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.device_auth = val;
                }
                Task::none()
            }
            Message::AddModalImportFileChanged(val) => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.import_file = val;
                }
                Task::none()
            }
            Message::AddModalApiKeyChanged(val) => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.api_key = val;
                }
                Task::none()
            }
            Message::AddModalToggleShowApiKey => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.show_api_key = !modal.show_api_key;
                }
                Task::none()
            }
            Message::AddModalManualCodeChanged(val) => {
                if let Some(ref mut modal) = self.add_modal {
                    modal.manual_code_input = val;
                }
                Task::none()
            }
            Message::StartBrowserLogin => {
                self.cancel_active_login();
                let Some(ref mut modal) = self.add_modal else {
                    return Task::none();
                };
                let pool = modal.pool;
                let preferred_name = Some(modal.account_name.clone());
                let device_auth = modal.device_auth;
                modal.flow = LoginFlowState::Waiting {
                    auth_url: None,
                    user_code: None,
                    supports_manual_code: pool == PoolKind::Anthropic,
                    status_text: "브라우저 로그인을 시작하는 중...".to_string(),
                };
                let (tx, rx) = oneshot::channel::<String>();
                self.manual_code_tx = Some(Arc::new(Mutex::new(Some(tx))));
                let stream = backend::start_browser_login_stream(pool, preferred_name, device_auth, rx);
                let (task, handle) = Task::run(stream, Message::LoginEvent).abortable();
                self.active_login_handle = Some(handle);
                task
            }
            Message::SubmitManualAuthCode => {
                if let Err(err) = self.submit_manual_code_now() {
                    self.push_toast(err, true);
                }
                Task::none()
            }
            Message::LoginEvent(ev) => {
                if self.apply_login_event(ev) {
                    let pool = self.selected_pool;
                    Task::perform(backend::fetch_dashboard_snapshot(pool), |s| {
                Message::SnapshotLoaded(Box::new(s))
            })
                } else {
                    Task::none()
                }
            }
            Message::SubmitImportAccount => {
                let Some(ref modal) = self.add_modal else {
                    return Task::none();
                };
                let pool = modal.pool;
                let name = Some(modal.account_name.clone());
                let file = Some(modal.import_file.clone());
                self.busy_action = Some("기존 CLI 로그인 가져오는 중...".to_string());
                Task::perform(
                    backend::import_existing_cli_account(pool, name, file),
                    |res| Message::LoginEvent(LoginStreamEvent::Finished(res)),
                )
            }
            Message::SubmitApiKeyAccount => {
                let Some(ref modal) = self.add_modal else {
                    return Task::none();
                };
                let pool = modal.pool;
                let name = modal.account_name.clone();
                let api_key = modal.api_key.clone();
                self.busy_action = Some("API 키 계정 추가 중...".to_string());
                Task::perform(
                    backend::add_api_key_account(pool, name, api_key),
                    |res| Message::LoginEvent(LoginStreamEvent::Finished(res)),
                )
            }
            Message::ByokEnableAuto => {
                let pool = self.selected_pool;
                self.busy_action = Some("BYOK 켜고 고정키 준비 중...".to_string());
                Task::perform(backend::byok_enable_auto(pool), Message::ByokEnableFinished)
            }
            Message::ByokEnableFinished(res) => {
                self.busy_action = None;
                match res {
                    Ok(out) => {
                        self.detail.byok.enabled = out.enabled;
                        self.detail.byok.has_key = !out.api_key.is_empty();
                        self.detail.byok.api_key = out.api_key;
                        self.detail.byok.base_url = out.base_url;
                        if out.generated {
                            self.show_byok_key = true;
                        }
                        self.push_toast(out.message, false);
                    }
                    Err(err) => {
                        self.push_toast(err, true);
                    }
                }
                let pool = self.selected_pool;
                Task::perform(backend::fetch_dashboard_snapshot(pool), |s| {
                Message::SnapshotLoaded(Box::new(s))
            })
            }
            Message::ByokDisable => {
                let pool = self.selected_pool;
                self.busy_action = Some("BYOK 끄는 중...".to_string());
                Task::perform(backend::byok_disable_keep_key(pool), Message::ActionFinished)
            }
            Message::RequestByokRotate => {
                self.confirm_modal = Some(ConfirmAction::RotateByokKey {
                    pool: self.selected_pool,
                });
                Task::none()
            }
            Message::ToggleShowByokKey => {
                self.show_byok_key = !self.show_byok_key;
                Task::none()
            }
            Message::ToggleByokAllowLocal(allow) => {
                let pool = self.selected_pool;
                self.busy_action = Some("BYOK 로컬 설정 변경 중...".to_string());
                Task::perform(
                    backend::byok_set_allow_local(pool, allow),
                    Message::ActionFinished,
                )
            }
            Message::ToggleShowSharedByokKey => {
                self.show_shared_byok_key = !self.show_shared_byok_key;
                Task::none()
            }
            Message::RequestSharedByokRotate => {
                self.confirm_modal = Some(ConfirmAction::RotateSharedByokKey);
                Task::none()
            }
            Message::SharedByokUserChanged(val) => {
                self.shared_auth_user_input = val;
                Task::none()
            }
            Message::SharedByokPasswordChanged(val) => {
                self.shared_auth_pass_input = val;
                Task::none()
            }
            Message::SubmitSharedByokAuth => {
                let user = self.shared_auth_user_input.clone();
                let pass = self.shared_auth_pass_input.clone();
                self.busy_action = Some("전 풀 공통 Basic Auth 저장 중...".to_string());
                Task::perform(backend::shared_byok_set_auth(user, pass), |res| {
                    Message::SharedByokActionFinished(
                        "전 풀 공통 Basic Auth 인증을 저장했습니다 (6개 풀 즉시 반영).".to_string(),
                        res,
                    )
                })
            }
            Message::ClearSharedByokAuth => {
                self.busy_action = Some("전 풀 공통 Basic Auth 해제 중...".to_string());
                Task::perform(backend::shared_byok_clear_auth(), |res| {
                    Message::SharedByokActionFinished(
                        "전 풀 공통 Basic Auth 인증을 해제했습니다 (6개 풀 즉시 반영).".to_string(),
                        res,
                    )
                })
            }
            Message::SharedByokActionFinished(ok_msg, res) => {
                self.busy_action = None;
                match res {
                    Ok(shared) => {
                        self.shared_byok = shared;
                        self.shared_auth_pass_input.clear();
                        if self.shared_byok.basic_auth_enabled {
                            self.shared_auth_user_input = self.shared_byok.username.clone();
                        } else if !ok_msg.contains("재발급") {
                            self.shared_auth_user_input.clear();
                        }
                        self.push_toast(ok_msg, false);
                    }
                    Err(err) => {
                        self.push_toast(err, true);
                    }
                }
                let pool = self.selected_pool;
                Task::perform(backend::fetch_dashboard_snapshot(pool), |s| {
                    Message::SnapshotLoaded(Box::new(s))
                })
            }
            Message::ToggleRemoteEnabled(enable) => {
                let pool = self.selected_pool;
                self.busy_action = Some(if enable {
                    "Tailscale 원격 접속 켜는 중...".to_string()
                } else {
                    "Tailscale 원격 접속 끄는 중...".to_string()
                });
                Task::perform(
                    backend::remote_set_enabled(pool, enable),
                    Message::ActionFinished,
                )
            }
            Message::RequestRemoteRotateToken => {
                self.confirm_modal = Some(ConfirmAction::RotateRemoteToken {
                    pool: self.selected_pool,
                });
                Task::none()
            }
            Message::ToggleShowRemoteToken => {
                self.show_remote_token = !self.show_remote_token;
                Task::none()
            }
            Message::RemoteClientUrlChanged(val) => {
                self.remote_client_url_input = val;
                Task::none()
            }
            Message::RemoteClientTokenChanged(val) => {
                self.remote_client_token_input = val;
                Task::none()
            }
            Message::SubmitRemoteClientConnect => {
                let pool = self.selected_pool;
                let url = self.remote_client_url_input.clone();
                let token = self.remote_client_token_input.clone();
                self.busy_action = Some("원격 풀 연결 확인 중...".to_string());
                Task::perform(
                    backend::remote_connect_client(pool, url, token),
                    Message::ActionFinished,
                )
            }
            Message::DisconnectRemoteClient => {
                let pool = self.selected_pool;
                self.busy_action = Some("원격 풀 연결 해제 중...".to_string());
                Task::perform(
                    backend::remote_disconnect_client(pool),
                    Message::ActionFinished,
                )
            }
            Message::ToggleInstallWithService(val) => {
                self.install_with_service = val;
                Task::none()
            }
            Message::RunInstall => {
                let with_svc = self.install_with_service;
                self.busy_action = Some("CLI 명령 및 서비스 설치 중...".to_string());
                Task::perform(
                    backend::install_cli_and_services(with_svc),
                    Message::ActionFinished,
                )
            }
            Message::RequestUninstall(purge) => {
                self.confirm_modal = Some(ConfirmAction::UninstallAll { purge });
                Task::none()
            }
            Message::ConfirmModalCancel => {
                self.confirm_modal = None;
                Task::none()
            }
            Message::ConfirmModalProceed => {
                let Some(action) = self.confirm_modal.take() else {
                    return Task::none();
                };
                match action {
                    ConfirmAction::RemoveAccount { pool, n, name } => {
                        self.busy_action = Some(format!("계정 \"{name}\" 제거 중..."));
                        Task::perform(backend::account_remove(pool, n, name), Message::ActionFinished)
                    }
                    ConfirmAction::RotateByokKey { pool } => {
                        self.show_byok_key = true;
                        self.busy_action = Some("BYOK 고정키 재발급 중...".to_string());
                        Task::perform(backend::byok_rotate(pool), Message::ActionFinished)
                    }
                    ConfirmAction::RotateSharedByokKey => {
                        self.show_shared_byok_key = true;
                        self.busy_action = Some("전 풀 공통 BYOK 마스터 키 재발급 중...".to_string());
                        Task::perform(backend::shared_byok_rotate(), |res| {
                            Message::SharedByokActionFinished(
                                "전 풀 공통 BYOK 마스터 키를 재발급했습니다 (6개 풀 즉시 반영)."
                                    .to_string(),
                                res,
                            )
                        })
                    }
                    ConfirmAction::RotateRemoteToken { pool } => {
                        self.show_remote_token = true;
                        self.busy_action = Some("원격 토큰 재발급 중...".to_string());
                        Task::perform(backend::remote_rotate_token(pool), Message::ActionFinished)
                    }
                    ConfirmAction::UninstallAll { purge } => {
                        self.busy_action = Some("CLI 및 서비스 제거 중...".to_string());
                        Task::perform(
                            backend::uninstall_cli_and_services(purge),
                            Message::ActionFinished,
                        )
                    }
                }
            }
            Message::CopyText(value, label) => {
                self.push_toast(format!("{label} 클립보드에 복사했습니다."), false);
                iced::clipboard::write(value)
            }
            Message::OpenUrl(url) => {
                if let Err(e) = open_browser(&url) {
                    self.push_toast(format!("브라우저 열기 실패: {e}"), true);
                } else {
                    self.push_toast("브라우저에서 로그인 페이지를 열었습니다.", false);
                }
                Task::none()
            }
            Message::ActionFinished(res) => {
                self.busy_action = None;
                match res {
                    Ok(msg) => {
                        self.remote_client_token_input.clear();
                        self.push_toast(msg, false);
                    }
                    Err(err) => {
                        self.push_toast(err, true);
                    }
                }
                let pool = self.selected_pool;
                self.selected_seq = self.selected_seq.saturating_add(1);
                let seq = self.selected_seq;
                let fast_task = Task::perform(
                    backend::fetch_selected_pool_snapshot(pool),
                    move |(ov, det)| Message::SelectedPoolLoaded {
                        seq,
                        overview: Box::new(ov),
                        detail: Box::new(det),
                    },
                );
                let full_task = Task::perform(backend::fetch_dashboard_snapshot(pool), |s| {
                    Message::SnapshotLoaded(Box::new(s))
                });
                if self.nav_tab == NavTab::Install {
                    let install_task = Task::perform(backend::fetch_install_status(), |inst| {
                        Message::InstallStatusLoaded(Box::new(inst))
                    });
                    Task::batch([fast_task, full_task, install_task])
                } else {
                    Task::batch([fast_task, full_task])
                }
            }
            Message::DismissToast => {
                self.toast = None;
                Task::none()
            }
        }
    }
}

/// Compute target priority value when clicking ▲ (up) or ▼ (down) on an account card.
pub fn compute_move_priority(
    accounts: &[AccountCardVm],
    name: &str,
    move_up: bool,
) -> Option<i64> {
    let current = accounts.iter().find(|a| a.name == name)?;
    let max_prio = accounts
        .iter()
        .filter_map(|a| a.priority)
        .max()
        .unwrap_or(0);
    if move_up {
        match current.priority {
            Some(p) => Some((p - 1).max(1)),
            None => Some(1),
        }
    } else {
        match current.priority {
            Some(p) => Some(p + 1),
            None => Some((max_prio + 1).max(2)),
        }
    }
}

pub fn mask_secret(raw: &str) -> String {
    if raw.is_empty() {
        return "(없음)".to_string();
    }
    let chars: Vec<char> = raw.chars().collect();
    if chars.len() <= 10 {
        return "*".repeat(chars.len());
    }
    let head: String = chars[..8].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}••••••••••••••••{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{ByokViewState, GaugeVm, HostSummary, RemoteViewState};

    fn sample_account(n: usize, name: &str, priority: Option<i64>, order: Option<usize>) -> AccountCardVm {
        AccountCardVm {
            n,
            name: name.to_string(),
            plan: "max".to_string(),
            email_masked: "u***@example.com".to_string(),
            status_code: "active".to_string(),
            status_label: "활성".to_string(),
            order,
            priority,
            enabled: true,
            usable: true,
            is_active: order == Some(1),
            is_manual: false,
            active_requests: 0,
            error_message: None,
            gauges: vec![GaugeVm {
                label: "5시간(Ses)".to_string(),
                percent: Some(35.0),
                reset_text: "2시간 10분 후 초기화".to_string(),
                note: None,
            }],
            weekly_reset_ms: None,
            session_reset_ms: None,
            reset_credits: None,
            gateway_preset: None,
            base_url: None,
            default_model: None,
            can_reauth: true,
        }
    }

    fn sample_snapshot(pool: PoolKind) -> DashboardSnapshot {
        let accounts = vec![
            sample_account(1, "claude-1", Some(1), Some(1)),
            sample_account(2, "claude-2", Some(2), Some(2)),
            sample_account(3, "claude-3", None, Some(3)),
        ];
        DashboardSnapshot {
            overviews: PoolKind::ALL
                .iter()
                .map(|&p| PoolOverview {
                    pool: p,
                    port: p.default_port(),
                    running: p == pool,
                    usable: if p == pool { 3 } else { 0 },
                    total: if p == pool { 3 } else { 0 },
                    active_account: if p == pool { Some("claude-1".to_string()) } else { None },
                    manual_account: None,
                })
                .collect(),
            detail: PoolDetailSnapshot {
                pool,
                port: pool.default_port(),
                running: true,
                local_running: true,
                pid: Some(4242),
                config_path: "/tmp/teamclaude.json".to_string(),
                active_account: Some("claude-1".to_string()),
                manual_account: None,
                usable: 3,
                total: 3,
                total_active_requests: 1,
                accounts,
                byok: ByokViewState::default(),
                remote: RemoteViewState::default(),
                host: HostSummary {
                    cpu_percent: Some(18.5),
                    mem_used_pct: Some(52.0),
                    mem_text: "16.0 / 32.0 GB".to_string(),
                },
                last_updated_ms: now_ms(),
            },
            shared_byok: SharedByokViewState::default(),
            install: Some(InstallViewState::default()),
        }
    }

    #[test]
    fn instant_cached_pool_switch_stale_seq_rejection_and_inflight_guard() {
        let mut st = AppState::initial();
        let claude_snap = sample_snapshot(PoolKind::Anthropic);
        let agy_snap = sample_snapshot(PoolKind::Agy);

        // Seed cache for both Claude and AGY
        let _ = st.update(Message::SnapshotLoaded(Box::new(claude_snap)));
        let _ = st.update(Message::SelectPool(PoolKind::Agy));
        let agy_seq = st.selected_seq;
        let _ = st.update(Message::SelectedPoolLoaded {
            seq: agy_seq,
            overview: Box::new(agy_snap.overviews[2].clone()),
            detail: Box::new(agy_snap.detail.clone()),
        });
        assert_eq!(st.detail.pool, PoolKind::Agy);
        assert_eq!(st.detail.accounts.len(), 3);

        // Switching back to Claude immediately renders cached Claude data (0ms, no blank wipe!)
        let _ = st.update(Message::SelectPool(PoolKind::Anthropic));
        assert_eq!(st.detail.pool, PoolKind::Anthropic);
        assert_eq!(st.detail.accounts.len(), 3);
        assert!(st.detail.running);

        // Stale AGY response from earlier sequence cannot overwrite current Claude detail
        let _ = st.update(Message::SelectedPoolLoaded {
            seq: agy_seq,
            overview: Box::new(agy_snap.overviews[2].clone()),
            detail: Box::new(agy_snap.detail.clone()),
        });
        assert_eq!(st.detail.pool, PoolKind::Anthropic);

        // TickRefresh sets refresh_in_flight and skips overlapping ticks; hidden window skips ticks
        assert!(!st.refresh_in_flight);
        let _ = st.update(Message::TickRefresh);
        assert!(st.refresh_in_flight);
        let _ = st.update(Message::SnapshotLoaded(Box::new(sample_snapshot(
            PoolKind::Anthropic,
        ))));
        assert!(!st.refresh_in_flight);
        st.window_hidden = true;
        let _ = st.update(Message::TickRefresh);
        assert!(!st.refresh_in_flight);
    }

    #[test]
    fn pool_switching_nav_and_theme_toggle() {
        let mut st = AppState::initial();
        assert_eq!(st.selected_pool, PoolKind::Anthropic);
        assert_eq!(st.theme_mode, AppThemeMode::Dark);
        assert_eq!(st.nav_tab, NavTab::Dashboard);

        st.show_byok_key = true;
        st.show_remote_token = true;
        let _ = st.update(Message::SelectPool(PoolKind::Codex));
        assert_eq!(st.selected_pool, PoolKind::Codex);
        assert!(!st.show_byok_key);
        assert!(!st.show_remote_token);

        let _ = st.update(Message::SelectNav(NavTab::Byok));
        assert_eq!(st.nav_tab, NavTab::Byok);

        let _ = st.update(Message::ToggleTheme);
        assert_eq!(st.theme_mode, AppThemeMode::Light);
        let _ = st.update(Message::ToggleTheme);
        assert_eq!(st.theme_mode, AppThemeMode::Dark);
    }

    #[test]
    fn snapshot_sync_and_priority_moves() {
        let mut st = AppState::initial();
        let snap = sample_snapshot(PoolKind::Anthropic);
        let _ = st.update(Message::SnapshotLoaded(Box::new(snap)));

        assert!(st.detail.running);
        assert_eq!(st.detail.accounts.len(), 3);
        assert_eq!(st.detail.active_account.as_deref(), Some("claude-1"));

        // Priority calculations: #2 up -> #1, #1 up -> stays #1, auto up -> #1
        assert_eq!(compute_move_priority(&st.detail.accounts, "claude-2", true), Some(1));
        assert_eq!(compute_move_priority(&st.detail.accounts, "claude-1", true), Some(1));
        assert_eq!(compute_move_priority(&st.detail.accounts, "claude-3", true), Some(1));
        // #1 down -> #2, #2 down -> #3, auto down -> max(2)+1 = #3
        assert_eq!(compute_move_priority(&st.detail.accounts, "claude-1", false), Some(2));
        assert_eq!(compute_move_priority(&st.detail.accounts, "claude-2", false), Some(3));
        assert_eq!(compute_move_priority(&st.detail.accounts, "claude-3", false), Some(3));
    }

    #[test]
    fn delete_and_byok_rotate_confirmation_modals() {
        let mut st = AppState::initial();
        let _ = st.update(Message::RequestRemoveAccount(2, "claude-2".to_string()));
        assert_eq!(
            st.confirm_modal,
            Some(ConfirmAction::RemoveAccount {
                pool: PoolKind::Anthropic,
                n: 2,
                name: "claude-2".to_string(),
            })
        );
        let _ = st.update(Message::ConfirmModalCancel);
        assert!(st.confirm_modal.is_none());

        let _ = st.update(Message::RequestByokRotate);
        assert_eq!(
            st.confirm_modal,
            Some(ConfirmAction::RotateByokKey {
                pool: PoolKind::Anthropic,
            })
        );
    }

    #[test]
    fn byok_auto_key_enable_reveals_generated_key_and_updates_state() {
        let mut st = AppState::initial();
        assert!(!st.detail.byok.enabled);
        assert!(!st.show_byok_key);

        let key = "byok-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let _ = st.update(Message::ByokEnableFinished(Ok(ByokActionOutcome {
            enabled: true,
            generated: true,
            api_key: key.to_string(),
            base_url: "http://127.0.0.1:3456/byok/v1".to_string(),
            message: "새 고정 API 키를 자동 생성하고 BYOK를 켰습니다.".to_string(),
        })));

        assert!(st.detail.byok.enabled);
        assert!(st.detail.byok.has_key);
        assert_eq!(st.detail.byok.api_key, key);
        assert!(st.show_byok_key);
        assert!(st.toast.as_ref().is_some_and(|t| !t.is_error && t.message.contains("자동 생성")));
        assert!(mask_secret(key).starts_with("byok-012"));
        assert!(mask_secret(key).ends_with("cdef"));
    }

    #[test]
    fn login_modal_device_code_manual_submit_and_completion_flow() {
        let mut st = AppState::initial();
        st.apply_snapshot(sample_snapshot(PoolKind::Anthropic));

        let _ = st.update(Message::OpenAddAccountModal);
        let modal = st.add_modal.as_ref().expect("modal opened");
        assert_eq!(modal.account_name, "claude-4");
        assert_eq!(modal.flow, LoginFlowState::Idle);

        // Wire a test manual code oneshot channel and emit AuthUrl event.
        let (tx, mut rx) = oneshot::channel::<String>();
        st.manual_code_tx = Some(Arc::new(Mutex::new(Some(tx))));
        let _ = st.update(Message::LoginEvent(LoginStreamEvent::AuthUrl {
            url: "https://claude.ai/oauth/authorize?state=abc".to_string(),
            user_code: Some("ABCD-1234".to_string()),
            supports_manual_code: true,
        }));
        match &st.add_modal.as_ref().unwrap().flow {
            LoginFlowState::Waiting {
                auth_url,
                user_code,
                supports_manual_code,
                ..
            } => {
                assert_eq!(
                    auth_url.as_deref(),
                    Some("https://claude.ai/oauth/authorize?state=abc")
                );
                assert_eq!(user_code.as_deref(), Some("ABCD-1234"));
                assert!(*supports_manual_code);
            }
            other => panic!("expected Waiting, got {other:?}"),
        }

        // Submit manual auth code.
        let _ = st.update(Message::AddModalManualCodeChanged("code-xyz#abc".to_string()));
        let _ = st.update(Message::SubmitManualAuthCode);
        assert_eq!(rx.try_recv().ok().as_deref(), Some("code-xyz#abc"));

        // Login error keeps modal open for retry.
        let _ = st.update(Message::LoginEvent(LoginStreamEvent::Finished(Err(
            "토큰 교환 실패".to_string(),
        ))));
        assert!(st.add_modal.is_some());
        assert_eq!(
            st.add_modal.as_ref().unwrap().flow,
            LoginFlowState::Error("토큰 교환 실패".to_string())
        );

        // Login success closes modal and emits success toast.
        let _ = st.update(Message::LoginEvent(LoginStreamEvent::Finished(Ok(
            "계정 \"claude-4\" 저장 완료".to_string(),
        ))));
        assert!(st.add_modal.is_none());
        assert!(st.toast.as_ref().is_some_and(|t| !t.is_error && t.message.contains("claude-4")));
    }

    #[test]
    fn manual_switchover_reauth_modal_and_remote_install_state_transitions() {
        let mut st = AppState::initial();
        let snap = sample_snapshot(PoolKind::Codex);
        let _ = st.update(Message::SelectPool(PoolKind::Codex));
        let _ = st.update(Message::SnapshotLoaded(Box::new(snap)));

        // Manual switchover sets busy indicator
        let _ = st.update(Message::UseAccount(2, "claude-2".to_string()));
        assert!(st.busy_action.as_deref().is_some_and(|b| b.contains("claude-2")));
        let _ = st.update(Message::ActionFinished(Ok("수동 전환 완료".to_string())));
        assert!(st.busy_action.is_none());
        assert!(st.toast.as_ref().is_some_and(|t| !t.is_error && t.message.contains("수동 전환")));

        // Reauth modal pre-populates existing account name and marks is_reauth
        let _ = st.update(Message::OpenReauthModal("claude-2".to_string()));
        let m = st.add_modal.as_ref().unwrap();
        assert!(m.is_reauth);
        assert_eq!(m.account_name, "claude-2");
        let _ = st.update(Message::AddModalDeviceAuthToggled(true));
        assert!(st.add_modal.as_ref().unwrap().device_auth);
        let _ = st.update(Message::CloseAddAccountModal);
        assert!(st.add_modal.is_none());

        // Remote & Install toggles and confirmation modals
        let _ = st.update(Message::RemoteClientUrlChanged("https://host.ts.net:8444".to_string()));
        let _ = st.update(Message::RemoteClientTokenChanged("secret-tok".to_string()));
        assert_eq!(st.remote_client_url_input, "https://host.ts.net:8444");
        let _ = st.update(Message::ToggleInstallWithService(false));
        assert!(!st.install_with_service);
        let _ = st.update(Message::RequestUninstall(false));
        assert_eq!(st.confirm_modal, Some(ConfirmAction::UninstallAll { purge: false }));
        let _ = st.update(Message::DismissToast);
        assert!(st.toast.is_none());
    }

    #[test]
    fn gateway_presets_and_always_on_tray_close_behavior() {
        let mut st = AppState::initial();
        let _ = st.update(Message::SelectPool(PoolKind::Gateway));
        assert_eq!(st.selected_pool, PoolKind::Gateway);

        // Open add modal for Gateway -> OpenRouter default preset & URL
        let _ = st.update(Message::OpenAddAccountModal);
        let m = st.add_modal.as_ref().unwrap();
        assert_eq!(m.gateway_preset, GatewayPreset::OpenRouter);
        assert_eq!(m.gateway_url, "https://openrouter.ai/api");

        // Switch preset -> OpenGateway.ai auto-fills URL and name
        let _ = st.update(Message::SelectGatewayPreset(GatewayPreset::OpenGateway));
        let m = st.add_modal.as_ref().unwrap();
        assert_eq!(m.gateway_preset, GatewayPreset::OpenGateway);
        assert_eq!(m.gateway_url, "https://apis.opengateway.ai");
        assert_eq!(m.account_name, "opengateway-1");

        // Switch preset -> Custom clears URL for user entry
        let _ = st.update(Message::SelectGatewayPreset(GatewayPreset::Custom));
        assert_eq!(st.add_modal.as_ref().unwrap().gateway_url, "");

        // Even before toggling Always-On, closing the window stays resident in tray (like Suya Apps).
        assert!(!st.always_on);
        assert!(!st.window_hidden);
        let fake_id = window::Id::unique();
        let _ = st.update(Message::WindowCloseRequested(fake_id));
        assert!(st.window_hidden);

        // Tray "OpenDashboard" restores window visibility
        let _ = st.update(Message::TrayEvent(TrayCommand::OpenDashboard));
        assert!(!st.window_hidden);

        // Always-On activation sets login autostart flag and still hides on close
        let _ = st.update(Message::AlwaysOnFinished(
            true,
            Ok("항상 켜두기 활성화".to_string()),
        ));
        assert!(st.always_on);
        let _ = st.update(Message::WindowCloseRequested(fake_id));
        assert!(st.window_hidden);
        let _ = st.update(Message::TrayEvent(TrayCommand::OpenDashboard));
        assert!(!st.window_hidden);
    }

    #[test]
    fn shared_byok_toggle_rotate_modal_and_basic_auth_transitions() {
        let mut st = AppState::initial();
        assert!(!st.show_shared_byok_key);
        assert!(st.shared_byok.enabled);
        assert!(!st.shared_byok.basic_auth_enabled);

        // Toggle shared master key visibility
        let _ = st.update(Message::ToggleShowSharedByokKey);
        assert!(st.show_shared_byok_key);
        let _ = st.update(Message::ToggleShowSharedByokKey);
        assert!(!st.show_shared_byok_key);

        // Snapshot populates username input only when input is empty
        let mut snap = sample_snapshot(PoolKind::Anthropic);
        let master_key = "byok-abcdef0123456789abcdef0123456789abcdef0123456789abcdef01234567";
        snap.shared_byok = SharedByokViewState {
            enabled: true,
            has_key: true,
            api_key: master_key.to_string(),
            basic_auth_enabled: true,
            username: "team-admin".to_string(),
            prefix: "/byok".to_string(),
            min_usable_accounts: 1,
            max_concurrent: 2,
        };
        let _ = st.update(Message::SnapshotLoaded(Box::new(snap.clone())));
        assert_eq!(st.shared_byok.api_key, master_key);
        assert!(st.shared_byok.basic_auth_enabled);
        assert_eq!(st.shared_auth_user_input, "team-admin");

        // User editing input must not be overwritten by periodic SnapshotLoaded
        let _ = st.update(Message::SharedByokUserChanged("custom-user".to_string()));
        let _ = st.update(Message::SharedByokPasswordChanged("s3cr3t-pass!".to_string()));
        let _ = st.update(Message::SnapshotLoaded(Box::new(snap)));
        assert_eq!(st.shared_auth_user_input, "custom-user");
        assert_eq!(st.shared_auth_pass_input, "s3cr3t-pass!");

        // RequestSharedByokRotate opens RotateSharedByokKey confirm modal
        let _ = st.update(Message::RequestSharedByokRotate);
        assert_eq!(st.confirm_modal, Some(ConfirmAction::RotateSharedByokKey));
        let _ = st.update(Message::ConfirmModalCancel);
        assert!(st.confirm_modal.is_none());

        // ConfirmModalProceed on RotateSharedByokKey reveals key and sets busy_action
        let _ = st.update(Message::RequestSharedByokRotate);
        let _ = st.update(Message::ConfirmModalProceed);
        assert!(st.confirm_modal.is_none());
        assert!(st.show_shared_byok_key);
        assert!(st
            .busy_action
            .as_deref()
            .is_some_and(|b| b.contains("마스터 키")));

        // SharedByokActionFinished (Basic Auth saved) clears password input immediately and updates state
        let saved_view = SharedByokViewState {
            enabled: true,
            has_key: true,
            api_key: master_key.to_string(),
            basic_auth_enabled: true,
            username: "custom-user".to_string(),
            prefix: "/byok".to_string(),
            min_usable_accounts: 1,
            max_concurrent: 2,
        };
        let _ = st.update(Message::SharedByokActionFinished(
            "전 풀 공통 Basic Auth 인증을 저장했습니다 (6개 풀 즉시 반영).".to_string(),
            Ok(saved_view),
        ));
        assert!(st.busy_action.is_none());
        assert!(st.shared_auth_pass_input.is_empty());
        assert_eq!(st.shared_auth_user_input, "custom-user");
        assert!(st.shared_byok.basic_auth_enabled);
        assert!(st
            .toast
            .as_ref()
            .is_some_and(|t| !t.is_error && !t.message.contains("s3cr3t-pass!")));

        // ClearSharedByokAuth completion clears both username and password inputs
        st.shared_auth_pass_input = "temp-pass".to_string();
        let cleared_view = SharedByokViewState {
            enabled: true,
            has_key: true,
            api_key: master_key.to_string(),
            basic_auth_enabled: false,
            username: String::new(),
            prefix: "/byok".to_string(),
            min_usable_accounts: 1,
            max_concurrent: 2,
        };
        let _ = st.update(Message::SharedByokActionFinished(
            "전 풀 공통 Basic Auth 인증을 해제했습니다 (6개 풀 즉시 반영).".to_string(),
            Ok(cleared_view),
        ));
        assert!(!st.shared_byok.basic_auth_enabled);
        assert!(st.shared_byok.username.is_empty());
        assert!(st.shared_auth_user_input.is_empty());
        assert!(st.shared_auth_pass_input.is_empty());
        assert!(st
            .toast
            .as_ref()
            .is_some_and(|t| !t.is_error && t.message.contains("해제")));
    }
}
