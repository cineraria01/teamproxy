//! Runs the ChatGPT tools' tunnel poller inside the `teamcodex` server: starts it while the tools
//! are on and set up, stops it when they are not, and starts a new one when the setup changes.
//! The settings are files the CLI writes; nothing here can be changed over HTTP.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use serde_json::Value;
use teamproxy_core::chatgpt_tools::config::{self, resolve_state_dir};
use teamproxy_core::chatgpt_tools::mcp::ToolsMcpServer;
use teamproxy_core::chatgpt_tools::tunnel_poller::{
    run_tunnel, McpHandler, SharedStatus, TunnelConfig, TunnelStatus,
};
use teamproxy_core::config::TeamProxyConfig;

/// How often the settings are looked at. Calls are judged by the settings of their own moment;
/// this only decides when the connection itself opens and closes.
const SETTINGS_TICK: Duration = Duration::from_secs(1);

pub struct ChatgptTools {
    dir: PathBuf,
    /// Status of the poller running now.
    status: Mutex<SharedStatus>,
}

struct Poller {
    cfg: TunnelConfig,
    task: JoinHandle<()>,
}

impl Poller {
    /// End it, and every command it has at work, before anything else happens.
    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

impl ChatgptTools {
    pub fn new(pool_cfg: &TeamProxyConfig, config_path: Option<&Path>) -> Arc<Self> {
        Arc::new(Self {
            dir: resolve_state_dir(Some(pool_cfg), config_path),
            status: Mutex::default(),
        })
    }

    pub fn status(&self) -> TunnelStatus {
        let current = self.status.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let status = current.lock().unwrap_or_else(PoisonError::into_inner);
        status.clone()
    }

    fn new_status(&self) -> SharedStatus {
        let fresh = SharedStatus::default();
        *self.status.lock().unwrap_or_else(PoisonError::into_inner) = fresh.clone();
        fresh
    }

    /// The tunnel to run now; `None` while off, not set up, or when the settings cannot be read.
    fn wanted(&self) -> Option<TunnelConfig> {
        let cfg = config::load(&self.dir).ok().filter(|c| c.tools_enabled)?;
        Some(TunnelConfig {
            control_plane_url: cfg.control_plane_url().to_string(),
            tunnel_id: cfg.tunnel_id()?.to_string(),
            api_key: config::read_api_key(&self.dir)?,
            organization_id: cfg.organization_id().map(str::to_string),
        })
    }

    fn start(&self, cfg: TunnelConfig) -> Poller {
        let server = Arc::new(ToolsMcpServer::new(self.dir.clone()));
        let handler: McpHandler = Arc::new(move |rpc: Value, subjects: Vec<String>, deadline: Instant| {
            let server = server.clone();
            Box::pin(async move { server.handle(&rpc, &subjects, deadline).await })
        });
        let task = tokio::spawn(run_tunnel(cfg.clone(), handler, self.new_status()));
        Poller { cfg, task }
    }

    pub fn spawn_supervisor(self: &Arc<Self>, mut shut_rx: watch::Receiver<bool>) -> JoinHandle<()> {
        let me = self.clone();
        tokio::spawn(async move {
            let mut running: Option<Poller> = None;
            let mut tick = tokio::time::interval(SETTINGS_TICK);
            loop {
                tokio::select! {
                    _ = shut_rx.changed() => break,
                    _ = tick.tick() => {}
                }
                let wanted = me.wanted();
                // One that ended by itself (it could not start) is tried again.
                running.take_if(|p| p.task.is_finished());
                if running.as_ref().map(|p| &p.cfg) == wanted.as_ref() {
                    continue;
                }
                if let Some(old) = running.take() {
                    old.stop().await;
                    me.new_status();
                }
                running = wanted.map(|cfg| me.start(cfg));
            }
            if let Some(poller) = running {
                poller.stop().await;
                me.new_status();
            }
        })
    }
}
