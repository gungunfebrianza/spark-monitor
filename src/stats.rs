//! System stats broadcast to connected clients every 2s, with a short history
//! so a newly opened monitor panel has graphs straight away. Nothing is
//! sampled while no client is connected.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::{process::Command, sync::watch, time};

pub const INTERVAL: Duration = Duration::from_secs(2);
/// 5 minutes of samples.
const HISTORY: usize = 150;

#[derive(Clone, Default)]
pub struct History(Arc<Mutex<VecDeque<Value>>>);

impl History {
    pub fn snapshot(&self) -> Vec<Value> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
    }
    fn push(&self, v: Value) {
        let mut h = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if h.len() == HISTORY {
            h.pop_front();
        }
        h.push_back(v);
    }
}

fn read(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn cpu_times() -> Option<(u64, u64)> {
    let stat = read("/proc/stat")?;
    let nums: Vec<u64> = stat.lines().next()?.split_whitespace().skip(1).filter_map(|v| v.parse().ok()).collect();
    let idle = nums.get(3)? + nums.get(4).unwrap_or(&0); // idle + iowait
    Some((nums.iter().sum(), idle))
}

fn memory_kb() -> Option<(u64, u64)> {
    let info = read("/proc/meminfo")?;
    let get = |key: &str| -> Option<u64> { info.lines().find(|l| l.starts_with(key))?.split_whitespace().nth(1)?.parse().ok() };
    let total = get("MemTotal:")?;
    Some((total - get("MemAvailable:")?, total))
}

/// Total received/sent bytes over real interfaces.
fn net_bytes() -> Option<(u64, u64)> {
    let text = read("/proc/net/dev")?;
    let (mut rx, mut tx) = (0, 0);
    for line in text.lines().skip(2) {
        let (name, rest) = line.split_once(':')?;
        let name = name.trim();
        if name == "lo" || name.starts_with("docker") || name.starts_with("veth") || name.starts_with("br-") {
            continue;
        }
        let f: Vec<u64> = rest.split_whitespace().filter_map(|v| v.parse().ok()).collect();
        rx += f.first().copied().unwrap_or(0);
        tx += f.get(8).copied().unwrap_or(0);
    }
    Some((rx, tx))
}

/// Total bytes read/written on whole disks (not partitions).
fn disk_bytes() -> Option<(u64, u64)> {
    let text = read("/proc/diskstats")?;
    let disks: Vec<String> = std::fs::read_dir("/sys/block")
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with("loop") && !n.starts_with("ram") && !n.starts_with("zram") && !n.starts_with("dm-"))
        .collect();
    let (mut r, mut w) = (0, 0);
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() > 9 && disks.iter().any(|d| d == f[2]) {
            r += f[5].parse::<u64>().unwrap_or(0) * 512;
            w += f[9].parse::<u64>().unwrap_or(0) * 512;
        }
    }
    Some((r, w))
}

/// (used, total) bytes of the root filesystem.
fn root_fs() -> Option<(u64, u64)> {
    // SAFETY: statvfs fills the zeroed struct; the path is a valid C string.
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c"/".as_ptr(), &mut s) != 0 {
            return None;
        }
        let total = s.f_blocks as u64 * s.f_frsize as u64;
        let free = s.f_bavail as u64 * s.f_frsize as u64;
        Some((total - free, total))
    }
}

/// Hottest thermal zone, in °C.
fn cpu_temp() -> Option<f64> {
    std::fs::read_dir("/sys/class/thermal")
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("thermal_zone"))
        .filter_map(|e| std::fs::read_to_string(e.path().join("temp")).ok()?.trim().parse::<f64>().ok())
        .map(|m| m / 1000.0)
        .filter(|t| *t > 0.0 && *t < 150.0)
        .reduce(f64::max)
}

fn load_uptime() -> (Option<f64>, Option<f64>) {
    let load = read("/proc/loadavg").and_then(|s| s.split_whitespace().next()?.parse().ok());
    let up = read("/proc/uptime").and_then(|s| s.split_whitespace().next()?.parse().ok());
    (load, up)
}

/// CPU ticks per process, to compute usage between samples.
#[derive(Default)]
struct Procs {
    prev: HashMap<u32, u64>,
}

impl Procs {
    /// Top processes by CPU since the last call: (pid, name, cpu %, rss bytes).
    fn top(&mut self, total_delta: u64, ncpu: f64, n: usize) -> Vec<Value> {
        let page = 4096u64.max(unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64);
        let mut now = HashMap::new();
        let mut rows: Vec<(f64, u32, String, u64)> = Vec::new();
        let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
        for e in dir.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
            // "pid (comm) state ..." - comm may contain spaces and parens.
            let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else { continue };
            let name = stat[open + 1..close].to_string();
            let f: Vec<&str> = stat[close + 2..].split_whitespace().collect();
            if f.len() < 22 {
                continue;
            }
            let ticks = f[11].parse::<u64>().unwrap_or(0) + f[12].parse::<u64>().unwrap_or(0);
            let rss = f[21].parse::<u64>().unwrap_or(0) * page;
            now.insert(pid, ticks);
            if let Some(&p) = self.prev.get(&pid)
                && total_delta > 0
            {
                let cpu = (ticks.saturating_sub(p)) as f64 / total_delta as f64 * ncpu * 100.0;
                rows.push((cpu, pid, name, rss));
            }
        }
        self.prev = now;
        rows.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.3.cmp(&a.3)));
        rows.into_iter()
            .take(n)
            .map(|(cpu, pid, name, rss)| json!({ "pid": pid, "name": name, "cpu": (cpu * 10.0).round() / 10.0, "rss": rss }))
            .collect()
    }
}

fn num(v: Option<&str>) -> Option<f64> {
    v?.trim().parse().ok() // "[N/A]" and friends become None
}

async fn gpu() -> Option<[Option<f64>; 4]> {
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
    let text = String::from_utf8_lossy(&out.stdout);
    let mut f = text.lines().next()?.split(',');
    Some([num(f.next()), num(f.next()), num(f.next()), num(f.next())])
}

fn rate(prev: Option<(u64, u64)>, now: Option<(u64, u64)>, secs: f64) -> (Option<f64>, Option<f64>) {
    match (prev, now) {
        (Some(a), Some(b)) if secs > 0.0 => {
            (Some((b.0.saturating_sub(a.0)) as f64 / secs), Some((b.1.saturating_sub(a.1)) as f64 / secs))
        }
        _ => (None, None),
    }
}

pub async fn run(tx: watch::Sender<String>, history: History, seedreel: Arc<crate::seedreel::Engine>) {
    let ncpu = std::thread::available_parallelism().map_or(1.0, |n| n.get() as f64);
    let mut prev_cpu = cpu_times();
    let mut prev_net = net_bytes();
    let mut prev_disk = disk_bytes();
    let mut prev_at = Instant::now();
    let mut procs = Procs::default();
    let mut tick = time::interval(INTERVAL);
    tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        if tx.receiver_count() == 0 {
            prev_cpu = cpu_times();
            prev_net = net_bytes();
            prev_disk = disk_bytes();
            prev_at = Instant::now();
            procs.prev.clear();
            continue;
        }
        let secs = prev_at.elapsed().as_secs_f64();
        prev_at = Instant::now();
        let now_cpu = cpu_times();
        let (cpu, total_delta) = match (prev_cpu, now_cpu) {
            (Some((t0, i0)), Some((t1, i1))) if t1 > t0 => {
                (Some(100.0 * (1.0 - (i1 - i0) as f64 / (t1 - t0) as f64)), t1 - t0)
            }
            _ => (None, 0),
        };
        prev_cpu = now_cpu;
        let (net, disk) = (net_bytes(), disk_bytes());
        let (rx, txb) = rate(prev_net, net, secs);
        let (rd, wr) = rate(prev_disk, disk, secs);
        (prev_net, prev_disk) = (net, disk);
        let mem = memory_kb();
        let fs = root_fs();
        let (load, uptime) = load_uptime();
        // Seedreel's jobs (asked at most every 10 s), so its node, Chromium and ffmpeg say whose they are.
        seedreel.refresh().await;
        let top = tokio::task::block_in_place(|| {
            let mut top = procs.top(total_delta, ncpu, 8);
            for p in &mut top {
                if let Some(label) = p["pid"].as_u64().and_then(|pid| seedreel.label(pid as u32)) {
                    p["label"] = json!(label);
                }
            }
            top
        });
        let [gpu_util, gpu_temp, gpu_power, gpu_clock] = gpu().await.unwrap_or_default();
        let round = |v: Option<f64>| v.map(f64::round);
        let msg = json!({
            "t": "stats",
            "time": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64),
            "cpu": round(cpu),
            "cpuTemp": round(cpu_temp()),
            "load": load,
            "ncpu": ncpu,
            "uptime": uptime,
            "memUsed": mem.map(|m| m.0 * 1024),
            "memTotal": mem.map(|m| m.1 * 1024),
            "gpu": gpu_util,
            "gpuTemp": gpu_temp,
            "gpuPower": gpu_power,
            "gpuClock": gpu_clock,
            "netRx": round(rx),
            "netTx": round(txb),
            "diskRead": round(rd),
            "diskWrite": round(wr),
            "fsUsed": fs.map(|f| f.0),
            "fsTotal": fs.map(|f| f.1),
            "procs": top,
        });
        // History keeps the numbers only; process lists are for "now".
        let mut slim = msg.clone();
        if let Some(o) = slim.as_object_mut() {
            o.remove("procs");
            o.remove("t");
        }
        history.push(slim);
        tx.send_replace(msg.to_string());
    }
}
