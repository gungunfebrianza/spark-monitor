//! Phone alerts while nobody is watching, sent through ntfy.
//!
//! By default they go to the same ntfy server and topic as Spark Deck (`~/.spark-deck/config.json`),
//! so they arrive where Spark Deck's notifications do. Spark Deck already reports a hot GPU and
//! finished GPU jobs; these add:
//! - memory almost full (the Spark's GPU shares it, so this is the "out of memory soon" warning),
//! - a process you chose ending, and whether the kernel killed it for memory,
//! - any program the kernel kills because memory ran out,
//! - the Spark back online after a reboot (`spark-monitor --notify-boot`, from a boot-time unit),
//! - a hot GPU, only when Spark Deck's own GPU alerts are off.
//!
//! A process that is part of a Seedreel job (seedreel.rs) is named with its job, e.g. "chrome in
//! Seedreel render puddle-club, job e1abc", and the job itself is watched while Seedreel sends no
//! notices of its own.
//!
//! Alerts carry buttons ("Stop it", "Open desktop", "Ignore 1 h"). Each button holds a
//! single-use ticket (auth.rs), so the notification never contains the access token, and only
//! the owner's tailnet devices can press them.

use std::{
    path::PathBuf,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{io::AsyncWriteExt, process::Command};

const CHECK_EVERY: Duration = Duration::from_secs(5);
const MEM_ALERT: f64 = 93.0;
const MEM_REARM: f64 = 85.0;
const GPU_ALERT: f64 = 85.0;
const GPU_REARM: f64 = 78.0;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Ntfy {
    pub server: String,
    pub topic: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Watch {
    pub pid: u32,
    pub name: String,
    /// Process start time (clock ticks after boot), so a reused PID is not mistaken for it.
    pub start: u64,
    /// When watching began (Unix ms).
    pub since: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    pub memory: bool,
    pub oom: bool,
    pub boot: bool,
    pub gpu_hot: bool,
    pub watch: Vec<Watch>,
    /// Own ntfy target; None = Spark Deck's.
    pub ntfy: Option<Ntfy>,
}

impl Default for Config {
    fn default() -> Self {
        Self { memory: true, oom: true, boot: true, gpu_hot: true, watch: Vec::new(), ntfy: None }
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/tmp".into())
}

fn config_path() -> PathBuf {
    home().join(".config/spark-monitor/alerts.json")
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Spark Deck's ntfy settings, and whether its own GPU alerts are on.
fn spark_deck() -> Option<(Ntfy, bool)> {
    let text = std::fs::read(home().join(".spark-deck/config.json")).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&text).ok()?;
    let n = &v["ntfy"];
    let ntfy = Ntfy { server: n["server"].as_str()?.trim_end_matches('/').into(), topic: n["topic"].as_str()?.into() };
    Some((ntfy, n["gpuAlerts"].as_bool() != Some(false)))
}

/// Where alerts go: (target, "spark-deck" | "own").
fn target(cfg: &Config) -> Option<(Ntfy, &'static str)> {
    match &cfg.ntfy {
        Some(n) => Some((n.clone(), "own")),
        None => spark_deck().map(|(n, _)| (n, "spark-deck")),
    }
}

/// Post one notification (ntfy's JSON publishing). curl handles https for us.
#[allow(clippy::too_many_arguments)]
async fn push(
    n: &Ntfy,
    title: &str,
    message: &str,
    priority: u8,
    tags: &[&str],
    click: Option<&str>,
    attach: Option<&str>,
    actions: Vec<serde_json::Value>,
) -> Result<()> {
    let mut body = json!({ "topic": n.topic, "title": title, "message": message, "priority": priority, "tags": tags });
    if let Some(c) = click {
        body["click"] = json!(c);
    }
    if let Some(a) = attach {
        body["attach"] = json!(a);
    }
    if !actions.is_empty() {
        body["actions"] = json!(actions);
    }
    let mut child = Command::new("curl")
        .args(["-fsS", "-m", "10", "-o", "/dev/null", "-H", "Content-Type: application/json", "--data-binary", "@-", &n.server])
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("cannot run curl")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(body.to_string().as_bytes()).await?;
    }
    let out = child.wait_with_output().await?;
    if !out.status.success() {
        bail!("ntfy: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// (name, start time) of a running process.
pub fn proc_info(pid: u32) -> Option<(String, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (l, r) = (stat.find('(')?, stat.rfind(')')?);
    let name = stat[l + 1..r].to_string();
    // Fields after the name start at field 3; starttime is field 22.
    let start = stat[r + 2..].split_whitespace().nth(19)?.parse().ok()?;
    Some((name, start))
}

fn mem_used_pct() -> Option<(f64, f64, f64)> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb = |key: &str| -> Option<f64> {
        text.lines().find(|l| l.starts_with(key))?.split_whitespace().nth(1)?.parse().ok()
    };
    let (total, avail) = (kb("MemTotal:")?, kb("MemAvailable:")?);
    let used = total - avail;
    Some((100.0 * used / total, used * 1024.0, total * 1024.0))
}

/// The process using the most memory: (name, bytes).
/// (name, bytes in memory, pid) of the biggest process.
fn biggest_process() -> Option<(String, f64, u32)> {
    let page = 4096.0_f64.max(unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as f64);
    std::fs::read_dir("/proc")
        .ok()?
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| {
            let rss: f64 = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?.split_whitespace().nth(1)?.parse().ok()?;
            Some((proc_info(pid)?.0, rss * page, pid))
        })
        .max_by(|a, b| a.1.total_cmp(&b.1))
}

fn gb(b: f64) -> String {
    format!("{:.1} GB", b / 1e9)
}

fn duration(ms: u64) -> String {
    if ms < 60_000 {
        return format!("{} s", ms / 1000);
    }
    let m = ms / 60_000;
    if m >= 60 { format!("{} h {} min", m / 60, m % 60) } else { format!("{m} min") }
}

/// Processes the kernel's OOM killer ended between two Unix times: (pid, name, memory bytes).
async fn oom_kills(from: u64, to: u64) -> Vec<(u32, String, f64)> {
    let (since, until) = (format!("@{from}"), format!("@{to}"));
    let out = Command::new("journalctl").args(["-k", "-o", "cat", "--no-pager", "--since", &since, "--until", &until]).output();
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(10), out).await else { return Vec::new() };
    String::from_utf8_lossy(&out.stdout).lines().filter_map(parse_oom).collect()
}

/// "Out of memory: Killed process 100446 (MainThread) total-vm:…kB, anon-rss:117661408kB, …"
fn parse_oom(line: &str) -> Option<(u32, String, f64)> {
    let rest = &line[line.find("Killed process ")? + 15..];
    let (pid, rest) = rest.split_once(" (")?;
    let (name, rest) = rest.split_once(") ")?;
    let rss = rest.split("anon-rss:").nth(1).and_then(|r| r.split("kB").next()?.parse::<f64>().ok()).unwrap_or(0.0);
    Some((pid.parse().ok()?, name.to_string(), rss * 1024.0))
}

/// Did the kernel's OOM killer end this PID in the last few minutes?
async fn killed_for_memory(pid: u32) -> bool {
    let Ok(out) = Command::new("journalctl").args(["-k", "-o", "cat", "--no-pager", "--since", "-10min"]).output().await else {
        return false;
    };
    let needle = format!("Killed process {pid} ");
    String::from_utf8_lossy(&out.stdout).contains(&needle)
}

/// Makes a ticket: (kind, what) → ticket. "login" tickets open the desktop; "act" ones run a
/// button's action (see web.rs `act`).
pub type Mint = std::sync::Arc<dyn Fn(&str, &str) -> String + Send + Sync>;

/// A button on an alert.
pub enum Button {
    /// Opens the desktop (signed in by a login ticket).
    Open,
    /// Runs an action on the Spark, e.g. "stop:PID:START" or "snooze:memory".
    Do(&'static str, String),
}

pub struct Alerts {
    cfg: Mutex<Config>,
    mint: std::sync::OnceLock<Mint>,
    snoozed: Mutex<std::collections::HashMap<String, std::time::Instant>>,
}

impl Alerts {
    pub fn load() -> Self {
        let cfg = crate::persist::load_json_or_default(&config_path());
        Self { cfg: Mutex::new(cfg), mint: Default::default(), snoozed: Default::default() }
    }

    /// Alerts get buttons once the server can make tickets.
    pub fn set_mint(&self, m: Mint) {
        let _ = self.mint.set(m);
    }

    /// "Ignore 1 h" for one kind of alert.
    pub fn snooze(&self, kind: &str, d: Duration) {
        self.snoozed.lock().unwrap_or_else(|e| e.into_inner()).insert(kind.to_string(), std::time::Instant::now() + d);
    }

    fn is_snoozed(&self, kind: &str) -> bool {
        self.snoozed.lock().unwrap_or_else(|e| e.into_inner()).get(kind).is_some_and(|t| *t > std::time::Instant::now())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Config> {
        self.cfg.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(cfg: &Config) {
        if let Ok(text) = serde_json::to_vec_pretty(cfg) {
            let _ = crate::persist::atomic_write(&config_path(), &text, 0o600);
        }
    }

    /// Settings and where alerts go, for the browser (the topic stays on the Spark).
    pub fn view(&self) -> serde_json::Value {
        let cfg = self.lock().clone();
        let deck = spark_deck();
        let to = target(&cfg);
        json!({
            "memory": cfg.memory, "oom": cfg.oom, "boot": cfg.boot, "gpuHot": cfg.gpu_hot,
            "watch": cfg.watch,
            "via": to.as_ref().map(|t| t.1),
            "server": to.as_ref().map(|t| t.0.server.clone()),
            "sparkDeckGpu": deck.as_ref().is_some_and(|d| d.1),
        })
    }

    pub fn update(&self, memory: Option<bool>, oom: Option<bool>, boot: Option<bool>, gpu_hot: Option<bool>) {
        let mut cfg = self.lock();
        if let Some(v) = memory {
            cfg.memory = v;
        }
        if let Some(v) = oom {
            cfg.oom = v;
        }
        if let Some(v) = boot {
            cfg.boot = v;
        }
        if let Some(v) = gpu_hot {
            cfg.gpu_hot = v;
        }
        Self::save(&cfg);
    }

    pub fn watch(&self, pid: u32) -> Result<Watch> {
        let (name, _) = proc_info(pid).context("no such process")?;
        self.watch_named(pid, name)
    }

    /// Watch a process under a name of our choosing (a Seedreel job's).
    pub fn watch_named(&self, pid: u32, name: String) -> Result<Watch> {
        let (_, start) = proc_info(pid).context("no such process")?;
        let w = Watch { pid, name, start, since: now_ms() };
        let mut cfg = self.lock();
        cfg.watch.retain(|x| x.pid != pid);
        cfg.watch.push(w.clone());
        Self::save(&cfg);
        Ok(w)
    }

    pub fn watching(&self, pid: u32) -> bool {
        self.lock().watch.iter().any(|w| w.pid == pid)
    }

    pub fn unwatch(&self, pid: u32) {
        let mut cfg = self.lock();
        cfg.watch.retain(|x| x.pid != pid);
        Self::save(&cfg);
    }

    /// Send one alert; tapping it opens spark-monitor (`port`) when it is on the tailnet.
    pub async fn send(&self, title: &str, message: &str, priority: u8, tags: &[&str], port: Option<u16>) -> Result<()> {
        let buttons = if port.is_some() { vec![Button::Open] } else { Vec::new() };
        self.send_with(title, message, priority, tags, port, buttons).await
    }

    /// Send one alert with buttons. Without a tailnet address (or a server to make tickets)
    /// it goes out plain.
    pub async fn send_with(&self, title: &str, message: &str, priority: u8, tags: &[&str], port: Option<u16>, buttons: Vec<Button>) -> Result<()> {
        self.send_full(title, message, priority, tags, port, buttons, None).await
    }

    /// Send one alert with optional buttons and optional ticketed image attachment (`watchsnap` id).
    #[allow(clippy::too_many_arguments)]
    pub async fn send_full(
        &self,
        title: &str,
        message: &str,
        priority: u8,
        tags: &[&str],
        port: Option<u16>,
        buttons: Vec<Button>,
        attach_snap: Option<&str>,
    ) -> Result<()> {
        let to = target(&self.lock().clone());
        let (n, _) = to.context("no ntfy server: turn on notifications in Spark Deck")?;
        let base = match port {
            Some(p) => crate::tailnet::url(p).await,
            None => None,
        };
        let mint = self.mint.get();
        // Tapping the alert opens the desktop, signed in for the next 12 hours (once).
        let click = match (&base, mint) {
            (Some(b), Some(m)) => Some(format!("{b}/#ticket={}", m("login", ""))),
            (Some(b), None) => Some(b.clone()),
            _ => None,
        };
        let attach = match (&base, mint, attach_snap) {
            (Some(b), Some(m), Some(id)) => Some(format!("{b}/api/watch-snap/{}", m("watchsnap", id))),
            _ => None,
        };
        let mut actions = Vec::new();
        if let (Some(b), Some(m)) = (&base, mint) {
            for btn in buttons {
                actions.push(match btn {
                    Button::Open => json!({ "action": "view", "label": "Open desktop", "url": format!("{b}/#ticket={}", m("login", "")), "clear": true }),
                    Button::Do(label, what) => json!({
                        "action": "http", "label": label, "method": "POST", "clear": true,
                        "url": format!("{b}/api/act/{}", m("act", &what)),
                    }),
                });
            }
        }
        push(&n, title, message, priority, tags, click.as_deref(), attach.as_deref(), actions).await
    }

    /// Check memory, watched processes and (if needed) GPU temperature, forever.
    pub async fn run(self: std::sync::Arc<Self>, port: u16, seedreel: std::sync::Arc<crate::seedreel::Engine>, hub: std::sync::Arc<crate::bus::Hub>) {
        let (mut mem_high, mut mem_alerted) = (0u32, false);
        let (mut gpu_high, mut gpu_alerted, mut gpu_check) = (0u32, false, 0u32);
        let mut oom_since = now_ms() / 1000;
        let mut told: std::collections::VecDeque<u32> = Default::default();   // already reported by "watch"
        let mut tick = tokio::time::interval(CHECK_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let cfg = self.lock().clone();
            if target(&cfg).is_none() {
                continue;
            }
            let click = Some(port);
            // Seedreel's jobs (asked at most every 10 s): names for what follows, and 🔔 on them.
            seedreel.refresh().await;
            seedreel.auto_watch(&self).await;

            if cfg.memory
                && let Some((pct, used, total)) = mem_used_pct()
            {
                mem_high = if pct >= MEM_ALERT { mem_high + 1 } else { 0 };
                if mem_high >= 3 && !mem_alerted && !self.is_snoozed("memory") {
                    mem_alerted = true;
                    let top = biggest_process();
                    let top_job = top.as_ref().and_then(|(_, _, pid)| seedreel.job_of(*pid));
                    let top_label = top.as_ref().map_or_else(|| "unknown".into(), |(n, _, _)| crate::seedreel::in_job(n, top_job.as_ref()));
                    hub.emit(crate::bus::SystemEvent::MemoryHigh { at_ms: now_ms(), pct, top: top_label.clone() });
                    let top_text = top.as_ref().map_or(String::new(), |(_, b, _)| format!(" Biggest: {top_label} ({}).", gb(*b)));
                    let msg = format!("{pct:.0}% used ({} of {}).{top_text} Programs may be killed soon.", gb(used), gb(total));
                    let mut buttons = Vec::new();
                    if let Some(job) = &top_job {
                        // Graceful Seedreel cancel instead of killing one child process that may respawn.
                        buttons.push(Button::Do("Cancel Seedreel job", format!("seedreel:cancel:{}", job.id)));
                    } else if let Some((name, _, pid)) = &top
                        && let Some((_, start)) = proc_info(*pid)
                        && !crate::guard::protected(name)
                    {
                        buttons.push(Button::Do("Stop it", format!("stop:{pid}:{start}")));
                    }
                    buttons.push(Button::Open);
                    buttons.push(Button::Do("Ignore 1 h", "snooze:memory".into()));
                    self.report(self.send_with("Spark memory almost full", &msg, 4, &["warning"], click, buttons).await);
                } else if pct < MEM_REARM {
                    mem_alerted = false;
                }
            }

            for w in &cfg.watch {
                if proc_info(w.pid).is_some_and(|(_, start)| start == w.start) {
                    continue;
                }
                self.unwatch(w.pid);
                told.push_back(w.pid);
                if told.len() > 32 {
                    told.pop_front();
                }
                let ran = duration(now_ms().saturating_sub(w.since));
                let job = seedreel.job_of(w.pid);
                let name = if w.name.starts_with("Seedreel ") { w.name.clone() } else { crate::seedreel::in_job(&w.name, job.as_ref()) };
                let outcome = match &job {
                    Some(j) => seedreel.outcome(&j.id).await.map(|s| format!(" The job {s}.")).unwrap_or_default(),
                    None => String::new(),
                };
                let oom = killed_for_memory(w.pid).await;
                if oom {
                    hub.emit(crate::bus::SystemEvent::OomKill { at_ms: now_ms(), pid: w.pid, name: name.clone(), rss_bytes: 0.0 });
                }
                let (title, msg, prio, tag) = if oom {
                    (format!("{name} was killed"), format!("Out of memory (PID {}, watched for {ran}).{outcome}", w.pid), 4, "skull")
                } else {
                    (format!("{name} ended"), format!("PID {} has exited (watched for {ran}).{outcome}", w.pid), 3, "checkered_flag")
                };
                self.report(self.send(&title, &msg, prio, &[tag], click).await);
            }

            // Anything else the kernel killed for memory: only fork `journalctl` when /proc/vmstat
            // says the kernel's oom_kill counter actually increased!
            if cfg.oom {
                let to = now_ms() / 1000;
                if to > oom_since {
                    if hub.oom_may_have_happened() {
                        for (pid, name, rss) in oom_kills(oom_since, to).await {
                            if told.contains(&pid) || cfg.watch.iter().any(|w| w.pid == pid) {
                                continue;
                            }
                            let job = seedreel.job_of(pid);
                            let who = job.as_ref().map_or(name.clone(), |j| j.alert_name());
                            let what = crate::seedreel::in_job(&name, job.as_ref());
                            hub.emit(crate::bus::SystemEvent::OomKill { at_ms: now_ms(), pid, name: what.clone(), rss_bytes: rss });
                            let msg = format!("The Spark ran out of memory and stopped {what} (PID {pid}, using {}).", gb(rss));
                            self.report(self.send(&format!("{who} was killed: out of memory"), &msg, 4, &["skull"], click).await);
                        }
                    }
                    oom_since = to;
                }
            }

            // Spark Deck already sends this one when its GPU alerts are on.
            let deck_gpu = spark_deck().is_some_and(|d| d.1);
            gpu_check += 1;
            if cfg.gpu_hot && !deck_gpu && gpu_check % 3 == 0
                && let Some(t) = hub.gpu().await.and_then(|g| g.temp)
            {
                gpu_high = if t >= GPU_ALERT { gpu_high + 1 } else { 0 };
                if gpu_high >= 2 && !gpu_alerted && !self.is_snoozed("gpu") {
                    gpu_alerted = true;
                    hub.emit(crate::bus::SystemEvent::GpuHot { at_ms: now_ms(), temp_c: t });
                    let buttons = vec![Button::Open, Button::Do("Ignore 1 h", "snooze:gpu".into())];
                    self.report(self.send_with(&format!("GPU is hot: {t:.0}°C"), "It has stayed above 85°C for 30 seconds.", 4, &["fire"], click, buttons).await);
                } else if t < GPU_REARM {
                    gpu_alerted = false;
                }
            }
        }
    }

    fn report(&self, r: Result<()>) {
        if let Err(e) = r {
            eprintln!("alert not sent: {e:#}");
        }
    }
}

/// `spark-monitor --notify-boot`: run once at boot (spark-monitor-boot.service). Tells the
/// phone the Spark is back, retrying until the network and the ntfy server are up.
pub async fn notify_boot(port: u16, force: bool) -> Result<()> {
    let alerts = Alerts::load();
    if !alerts.lock().boot && !force {
        return Ok(());
    }
    let up: f64 = std::fs::read_to_string("/proc/uptime")?.split_whitespace().next().context("uptime")?.parse()?;
    if up > 15.0 * 60.0 && !force {
        eprintln!("the Spark has been up {:.0} minutes: not a boot, nothing sent (--force sends it anyway)", up / 60.0);
        return Ok(()); // a restart of the unit, not a boot
    }
    let autologin = crate::doctor::autologin();
    let msg = if autologin {
        "The desktop logs in by itself; spark-monitor is ready in a minute."
    } else {
        "It is waiting at the login screen: log in at the Spark (automatic login is off) before spark-monitor can show the desktop. Spark Deck works already."
    };
    // Sent by hand (--force) on a Spark that has been up a while: say it's a test.
    let title = if up > 15.0 * 60.0 { "Test: Spark is back online" } else { "Spark is back online" };
    let mut last = None;
    for _ in 0..30 {
        match alerts.send(title, msg, 3, &["electric_plug"], autologin.then_some(port)).await {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("not sent")))
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_own_process() {
        let (name, start) = super::proc_info(std::process::id()).unwrap();
        assert!(!name.is_empty() && start > 0);
        assert_eq!(super::duration(125 * 60_000), "2 h 5 min");
        let l = "Out of memory: Killed process 100446 (MainThread) total-vm:151541944kB, anon-rss:117661408kB, file-rss:2712kB, UID:1000";
        assert_eq!(super::parse_oom(l), Some((100446, "MainThread".into(), 117661408.0 * 1024.0)));
    }
}
