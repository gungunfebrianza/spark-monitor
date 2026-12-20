//! Unified EventBus and HostProbe: the shared spine connecting stats, alerts,
//! replay (Time Machine), desktop doctor, screen lock, and Seedreel without
//! duplicating subprocess forks across loops.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde::Serialize;
use tokio::{process::Command, sync::broadcast, time};

const MAX_TIMELINE_EVENTS: usize = 256;
/// Coarse 10s samples for up to 24h of Replay Time Machine alignment (~8,640 tiny entries).
const MAX_COARSE_SAMPLES: usize = 8640;

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub enum SystemEvent {
    OomKill { at_ms: u64, pid: u32, name: String, rss_bytes: f64 },
    MemoryHigh { at_ms: u64, pct: f64, top: String },
    GpuHot { at_ms: u64, temp_c: f64 },
    ScreenLockChanged { at_ms: u64, locked: bool },
    DesktopCrashed { at_ms: u64, crashed: bool },
    WatchFired { at_ms: u64, label: String, mode: String },
}

#[derive(Clone, Debug, Serialize)]
pub struct TimelineEvent {
    pub at: u64,
    pub kind: String,
    pub title: String,
    /// Pinned events protect nearby Replay frames from age-based pruning.
    pub pinned: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoarseSample {
    pub at: u64,
    pub cpu: Option<f32>,
    pub mem_pct: Option<f32>,
    pub gpu: Option<f32>,
    pub gpu_temp: Option<f32>,
    pub gpu_power: Option<f32>,
    pub cpu_temp: Option<f32>,
}

#[derive(Clone, Debug, Default)]
pub struct GpuSample {
    pub util: Option<f64>,
    pub temp: Option<f64>,
    pub power: Option<f64>,
    pub clock: Option<f64>,
    /// Per-process GPU memory usage in bytes (from nvidia-smi compute apps), when reported.
    pub procs: HashMap<u32, u64>,
}

pub struct Hub {
    tx: broadcast::Sender<SystemEvent>,
    events: Mutex<VecDeque<TimelineEvent>>,
    coarse: Mutex<VecDeque<CoarseSample>>,
    last_coarse: Mutex<Option<Instant>>,
    /// Shared cached lock state so main.rs and screenwatch.rs don't each fork loginctl.
    lock_cache: Mutex<Option<(Instant, bool)>>,
    locked_hint: AtomicBool,
    /// Shared cached GPU sample so stats.rs and alerts.rs share one nvidia-smi call.
    gpu_cache: tokio::sync::Mutex<Option<(Instant, Option<GpuSample>)>>,
    /// Throttled cache for per-process GPU memory (queried at most every 10s, or 30s when GPU idle).
    gpu_procs_cache: tokio::sync::Mutex<Option<(Instant, HashMap<u32, u64>)>>,
    /// Last seen `oom_kill` count from `/proc/vmstat`, to avoid spawning `journalctl` when idle.
    oom_counter: AtomicU64,
}

impl Default for Hub {
    fn default() -> Self {
        let (tx, _) = broadcast::channel(64);
        let init_oom = read_vmstat_oom().unwrap_or(u64::MAX);
        Self {
            tx,
            events: Mutex::default(),
            coarse: Mutex::default(),
            last_coarse: Mutex::new(None),
            lock_cache: Mutex::new(None),
            locked_hint: AtomicBool::new(false),
            gpu_cache: tokio::sync::Mutex::new(None),
            gpu_procs_cache: tokio::sync::Mutex::new(None),
            oom_counter: AtomicU64::new(init_oom),
        }
    }
}

/// Fast pure-file read of the kernel's `oom_kill` counter in `/proc/vmstat`.
pub fn read_vmstat_oom() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/vmstat").ok()?;
    text.lines().find_map(|l| l.strip_prefix("oom_kill ")?.trim().parse().ok())
}

impl Hub {
    pub fn subscribe(&self) -> broadcast::Receiver<SystemEvent> {
        self.tx.subscribe()
    }

    pub fn emit(&self, ev: SystemEvent) {
        let entry = match &ev {
            SystemEvent::OomKill { at_ms, name, .. } => Some(TimelineEvent { at: *at_ms, kind: "oom".into(), title: format!("OOM killed {name}"), pinned: true }),
            SystemEvent::MemoryHigh { at_ms, pct, top } => Some(TimelineEvent { at: *at_ms, kind: "mem".into(), title: format!("Memory {pct:.0}% ({top})"), pinned: true }),
            SystemEvent::GpuHot { at_ms, temp_c } => Some(TimelineEvent { at: *at_ms, kind: "gpu".into(), title: format!("GPU {temp_c:.0}°C"), pinned: false }),
            SystemEvent::DesktopCrashed { at_ms, crashed: true } => Some(TimelineEvent { at: *at_ms, kind: "crash".into(), title: "GNOME crashed".into(), pinned: true }),
            SystemEvent::WatchFired { at_ms, label, mode } => Some(TimelineEvent { at: *at_ms, kind: "watch".into(), title: format!("{label} ({mode})"), pinned: true }),
            _ => None,
        };
        if let Some(e) = entry {
            let mut list = self.events.lock().unwrap_or_else(|e| e.into_inner());
            if list.len() >= MAX_TIMELINE_EVENTS {
                list.pop_front();
            }
            list.push_back(e);
        }
        let _ = self.tx.send(ev);
    }

    pub fn record_coarse(&self, s: CoarseSample) {
        let mut last = self.last_coarse.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(9)) {
            return;
        }
        *last = Some(Instant::now());
        drop(last);
        let mut q = self.coarse.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= MAX_COARSE_SAMPLES {
            q.pop_front();
        }
        q.push_back(s);
    }

    pub fn timeline_events(&self) -> Vec<TimelineEvent> {
        self.events.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
    }

    pub fn pinned_timestamps(&self) -> Vec<u64> {
        self.events.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|e| e.pinned).map(|e| e.at).collect()
    }

    pub fn coarse_samples(&self) -> Vec<CoarseSample> {
        self.coarse.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
    }

    /// Cached screen-lock query (TTL 3s) shared across main.rs and screenwatch.rs.
    pub fn is_locked(&self) -> bool {
        {
            let c = self.lock_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, val)) = *c
                && at.elapsed() < Duration::from_secs(3)
            {
                return val;
            }
        }
        let now = crate::guard::locked();
        self.set_locked(now);
        now
    }

    pub fn set_locked(&self, locked: bool) {
        let prev = self.locked_hint.swap(locked, Ordering::Relaxed);
        *self.lock_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), locked));
        if prev != locked {
            self.emit(SystemEvent::ScreenLockChanged { at_ms: crate::alerts::now_ms(), locked });
        }
    }

    /// Returns true if `/proc/vmstat`'s `oom_kill` counter increased (or couldn't be read),
    /// telling `alerts.rs` whether it needs to fork `journalctl -k`.
    pub fn oom_may_have_happened(&self) -> bool {
        let Some(cur) = read_vmstat_oom() else {
            return true;
        };
        let prev = self.oom_counter.swap(cur, Ordering::Relaxed);
        prev == u64::MAX || cur > prev
    }

    /// Shared cached GPU sample (TTL 1.8s) so stats.rs and alerts.rs never duplicate `nvidia-smi`.
    /// Per-process compute apps are throttled separately (10s when active, 30s when GPU util is 0%).
    pub async fn gpu(&self) -> Option<GpuSample> {
        let mut cache = self.gpu_cache.lock().await;
        if let Some((at, val)) = &*cache
            && at.elapsed() < Duration::from_millis(1800)
        {
            return val.clone();
        }
        let mut sample = query_gpu_metrics().await;
        if let Some(s) = sample.as_mut() {
            let mut pc = self.gpu_procs_cache.lock().await;
            let ttl = if s.util.unwrap_or(0.0) > 0.0 { Duration::from_secs(10) } else { Duration::from_secs(30) };
            let procs = match &*pc {
                Some((at, map)) if at.elapsed() < ttl => map.clone(),
                _ => {
                    let fresh = query_gpu_procs().await;
                    *pc = Some((Instant::now(), fresh.clone()));
                    fresh
                }
            };
            s.procs = procs;
        }
        *cache = Some((Instant::now(), sample.clone()));
        sample
    }
}

fn num(v: Option<&str>) -> Option<f64> {
    v?.trim().parse().ok()
}

async fn query_gpu_metrics() -> Option<GpuSample> {
    let out = time::timeout(
        Duration::from_secs(3),
        Command::new("nvidia-smi")
            .args([
                "--query-gpu=utilization.gpu,temperature.gpu,power.draw,clocks.gr",
                "--format=csv,noheader,nounits",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut f = text.lines().next()?.split(',');
    Some(GpuSample {
        util: num(f.next()),
        temp: num(f.next()),
        power: num(f.next()),
        clock: num(f.next()),
        procs: HashMap::new(),
    })
}

async fn query_gpu_procs() -> HashMap<u32, u64> {
    let mut procs = HashMap::new();
    if let Ok(Ok(pout)) = time::timeout(
        Duration::from_secs(2),
        Command::new("nvidia-smi")
            .args(["--query-compute-apps=pid,used_memory", "--format=csv,noheader,nounits"])
            .kill_on_drop(true)
            .output(),
    )
    .await
        && pout.status.success()
    {
        for line in String::from_utf8_lossy(&pout.stdout).lines() {
            let mut it = line.split(',');
            if let (Some(pid), Some(mb)) = (it.next().and_then(|s| s.trim().parse::<u32>().ok()), num(it.next())) {
                *procs.entry(pid).or_default() += (mb * 1024.0 * 1024.0) as u64;
            }
        }
    }
    procs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_tracks_events_and_coarse_samples() {
        let hub = Hub::default();
        let mut rx = hub.subscribe();
        hub.emit(SystemEvent::OomKill { at_ms: 1000, pid: 42, name: "python".into(), rss_bytes: 1e9 });
        assert!(matches!(rx.try_recv(), Ok(SystemEvent::OomKill { pid: 42, .. })));
        assert_eq!(hub.timeline_events().len(), 1);
        assert_eq!(hub.pinned_timestamps(), vec![1000]);

        hub.record_coarse(CoarseSample { at: 1000, cpu: Some(50.0), mem_pct: Some(70.0), gpu: None, gpu_temp: None, gpu_power: None, cpu_temp: None });
        assert_eq!(hub.coarse_samples().len(), 1);
    }
}
