//! Host CPU / RAM / loadavg metrics sampler for `/teamclaude/status` and `/teamproxy/status`.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CpuMetrics {
    pub used_pct: Option<f64>,
    pub cores: usize,
    pub loadavg: [f64; 3],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryMetrics {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub used_bytes: u64,
    pub used_pct: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostMetrics {
    pub cpu: CpuMetrics,
    pub memory: MemoryMetrics,
    pub sampled_at: String,
}

struct Inner {
    sys: System,
    last_refresh: Instant,
    last_cpu_pct: Option<f64>,
}

pub struct HostTracker {
    inner: Mutex<Inner>,
}

impl Default for HostTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl HostTracker {
    pub fn new() -> Self {
        let refresh = RefreshKind::nothing()
            .with_cpu(CpuRefreshKind::nothing().with_cpu_usage())
            .with_memory(MemoryRefreshKind::everything());
        let sys = System::new_with_specifics(refresh);
        Self {
            inner: Mutex::new(Inner {
                sys,
                last_refresh: Instant::now(),
                last_cpu_pct: None,
            }),
        }
    }

    pub fn sample(&self) -> HostMetrics {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if now.duration_since(guard.last_refresh) >= Duration::from_millis(100) {
            guard.sys.refresh_cpu_usage();
            let pct = guard.sys.global_cpu_usage() as f64;
            if pct.is_finite() {
                guard.last_cpu_pct = Some((pct.clamp(0.0, 100.0) * 10.0).round() / 10.0);
            }
            guard.last_refresh = now;
        }
        guard.sys.refresh_memory();

        let total = guard.sys.total_memory();
        let avail = guard.sys.available_memory();
        let used = total.saturating_sub(avail);
        let used_pct = if total > 0 {
            Some(((used as f64 / total as f64) * 1000.0).round() / 10.0)
        } else {
            None
        };
        let load = System::load_average();
        let cores = guard.sys.cpus().len().max(1);

        HostMetrics {
            cpu: CpuMetrics {
                used_pct: guard.last_cpu_pct,
                cores,
                loadavg: [
                    (load.one * 100.0).round() / 100.0,
                    (load.five * 100.0).round() / 100.0,
                    (load.fifteen * 100.0).round() / 100.0,
                ],
            },
            memory: MemoryMetrics {
                total_bytes: total,
                free_bytes: avail,
                used_bytes: used,
                used_pct,
            },
            sampled_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        }
    }
}
