//! Runs the ChatGPT tools' tunnel poller inside the `teamcodex` server: starts it while the tools
//! are on and set up, stops it when they are not, and starts a new one when the setup changes.
//! The work ChatGPT hands over runs here too, and ends with this server.
//! The settings are files the CLI writes; nothing here can be changed over HTTP.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use serde_json::Value;
use teamproxy_core::chatgpt_tools::config::{self, resolve_state_dir};
use teamproxy_core::chatgpt_tools::mcp::{Origin, ToolsMcpServer};
use teamproxy_core::chatgpt_tools::tasks::{Runtime, Tasks};
use teamproxy_core::chatgpt_tools::tunnel_poller::{
    run_tunnel, McpHandler, SharedStatus, TunnelConfig, TunnelStatus,
};
use teamproxy_core::config::TeamProxyConfig;

/// How often the settings are looked at. Calls are judged by the settings of their own moment;
/// this only decides when the connection itself opens and closes.
const SETTINGS_TICK: Duration = Duration::from_secs(1);

pub struct ChatgptTools {
    dir: PathBuf,
    /// They outlive the poller: a new tunnel setting does not end a task.
    tasks: Arc<Tasks>,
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
    /// `port` is the one this server listens on, `draining` its flag for "going away".
    pub fn new(
        pool_cfg: &TeamProxyConfig,
        config_path: Option<&Path>,
        port: u16,
        draining: Arc<AtomicBool>,
    ) -> Arc<Self> {
        let dir = resolve_state_dir(Some(pool_cfg), config_path);
        Arc::new(Self {
            tasks: Tasks::new(dir.clone(), Runtime::new(port), draining),
            dir,
            status: Mutex::default(),
        })
    }

    /// Handed-over tasks at work. This process must not hand over to a new version meanwhile.
    pub fn tasks_at_work(&self) -> usize {
        self.tasks.count()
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
        let server = Arc::new(ToolsMcpServer::new(self.tasks.clone()));
        let handler: McpHandler = Arc::new(move |rpc: Value, origin: Origin, deadline: Instant| {
            let server = server.clone();
            Box::pin(async move { server.handle(&rpc, &origin, deadline).await })
        });
        let task = tokio::spawn(run_tunnel(cfg.clone(), handler, self.new_status()));
        Poller { cfg, task }
    }

    pub fn spawn_supervisor(self: &Arc<Self>, mut shut_rx: watch::Receiver<bool>) -> JoinHandle<()> {
        let me = self.clone();
        tokio::spawn(async move {
            let tasks = me.tasks.clone();
            // Before the first call can start one.
            let _ = tokio::task::spawn_blocking(move || tasks.recover()).await;
            let mut running: Option<Poller> = None;
            let mut tick = tokio::time::interval(SETTINGS_TICK);
            loop {
                tokio::select! {
                    _ = shut_rx.changed() => break,
                    _ = tick.tick() => {}
                }
                me.tasks.check();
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
            me.tasks.shutdown().await;
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use teamproxy_core::config::PoolKind;
    use teamproxy_testkit::{wait_until, within};

    /// The settings stay the same (an address the poller refuses to start with); every new status
    /// is a new attempt.
    #[tokio::test]
    async fn a_tunnel_that_could_not_start_is_tried_again() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("state");
        config::set_tunnel_id(&dir, "tunnel_x").unwrap();
        config::set_api_key(&dir, "sk-x").unwrap();
        config::update(&dir, |cfg| {
            cfg.control_plane_base_url = Some("http://tunnel.invalid".into());
            cfg.tools_enabled = true;
            Ok(())
        })
        .unwrap();
        let mut pool = TeamProxyConfig::create_default(PoolKind::Codex);
        pool.extra.insert("dotDir".into(), Value::String(dir.to_string_lossy().into_owned()));
        let tools = ChatgptTools::new(&pool, None, 0, Arc::default());
        let (stop, stopped) = watch::channel(false);
        let supervisor = tools.spawn_supervisor(stopped);

        wait_until("the first failure", || tools.status().last_error.is_some()).await;
        let first = tools.status.lock().unwrap().clone();
        wait_until("another attempt", || {
            !Arc::ptr_eq(&first, &tools.status.lock().unwrap()) && tools.status().last_error.is_some()
        })
        .await;

        stop.send(true).unwrap();
        within("the supervisor's end", supervisor).await.unwrap();
    }
}
