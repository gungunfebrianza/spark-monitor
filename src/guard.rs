//! Looking after the Spark itself: screen lock and memory.
//!
//! **Lock when I leave.** While someone is viewing, an idle inhibitor keeps GNOME from locking or
//! blanking under them (a lock mid-session froze the view). When the last viewer has been gone
//! for a few minutes, the session is locked, so the shared monitor isn't left open. Locked, any
//! signed-in viewer can unlock it with one tap (logind's unlock: no password to type on a phone).
//!
//! **Memory guard.** Every terminal, app, Claude and Spark Deck session lives in systemd's
//! `app.slice`. A memory cap on it means a runaway process is stopped by the kernel as soon as
//! the slice is full, instead of the whole machine swapping for half an hour until the desktop
//! dies. GNOME Shell (session.slice) and Xorg (the login session) are outside the cap.

use std::{path::PathBuf, process::Command, sync::Mutex};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub lock_on_leave: bool,
    pub lock_after_min: u32,
    pub memory_guard: bool,
    /// Cap for app.slice in GB; 0 = total RAM minus 17 GB.
    pub guard_gb: u32,
    pub replay: bool,
    pub replay_hours: u32,
    /// Desktop Doctor: restart a crashed or stuck desktop by itself (doctor.rs).
    pub doctor: bool,
    /// Rescue shell: a terminal in the page (shell.rs).
    pub shell: bool,
    /// Seedreel's engine port (seedreel.rs); 0 = `SEEDREEL_ENGINE_PORT`, else 7870.
    pub seedreel_port: u16,
    /// Optional privacy automation: sleep physical monitor via DDC/CI while remote viewers are active.
    pub auto_standby_monitor: bool,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub struct SettingsPatch {
    pub lock_on_leave: Option<bool>,
    pub lock_after_min: Option<u32>,
    pub memory_guard: Option<bool>,
    pub guard_gb: Option<u32>,
    pub replay: Option<bool>,
    pub replay_hours: Option<u32>,
    pub doctor: Option<bool>,
    pub shell: Option<bool>,
    pub seedreel_port: Option<u16>,
    /// Optional privacy automation: put the physical monitor into standby over DDC/CI while a remote viewer is active.
    pub auto_standby_monitor: Option<bool>,
}

impl Settings {
    pub fn apply_patch(&mut self, p: SettingsPatch) {
        if let Some(v) = p.lock_on_leave { self.lock_on_leave = v; }
        if let Some(v) = p.lock_after_min { self.lock_after_min = v; }
        if let Some(v) = p.memory_guard { self.memory_guard = v; }
        if let Some(v) = p.guard_gb { self.guard_gb = v; }
        if let Some(v) = p.replay { self.replay = v; }
        if let Some(v) = p.replay_hours { self.replay_hours = v; }
        if let Some(v) = p.doctor { self.doctor = v; }
        if let Some(v) = p.shell { self.shell = v; }
        if let Some(v) = p.seedreel_port { self.seedreel_port = v; }
        if let Some(v) = p.auto_standby_monitor { self.auto_standby_monitor = v; }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            lock_on_leave: true,
            lock_after_min: 3,
            memory_guard: true,
            guard_gb: 0,
            replay: true,
            replay_hours: 6,
            doctor: true,
            shell: true,
            seedreel_port: 0,
            auto_standby_monitor: false,
        }
    }
}

fn path() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/tmp".into());
    home.join(".config/spark-monitor/settings.json")
}

pub struct Guard {
    settings: Mutex<Settings>,
    inhibitor: Mutex<Option<std::process::Child>>,
}

impl Guard {
    pub fn load() -> Self {
        let s = crate::persist::load_json_or_default(&path());
        Self { settings: Mutex::new(s), inhibitor: Mutex::new(None) }
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn save(&self, s: Settings) {
        *self.settings.lock().unwrap_or_else(|e| e.into_inner()) = s.clone();
        if let Ok(t) = serde_json::to_vec_pretty(&s) {
            let _ = crate::persist::atomic_write(&path(), &t, 0o644);
        }
    }

    /// Someone is viewing (true) or nobody is (false).
    pub fn viewing(&self, on: bool) {
        let mut inh = self.inhibitor.lock().unwrap_or_else(|e| e.into_inner());
        if on {
            if inh.as_mut().is_some_and(|c| c.try_wait().ok().flatten().is_none()) {
                return; // still running
            }
            *inh = Command::new("gnome-session-inhibit")
                .args(["--inhibit", "idle", "--inhibit-only", "--app-id", "spark-monitor", "--reason", "Someone is viewing it with spark-monitor"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok();
        } else if let Some(mut c) = inh.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.viewing(false);
    }
}

// ---------- the login session ----------

fn loginctl(args: &[&str]) -> Result<String> {
    let out = Command::new("loginctl").args(args).output().context("cannot run loginctl")?;
    if !out.status.success() {
        bail!("loginctl: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

static SESSION_CACHE: Mutex<Option<(std::time::Instant, String)>> = Mutex::new(None);
const SESSION_TTL: std::time::Duration = std::time::Duration::from_secs(60);

fn invalidate_session() {
    *SESSION_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The graphical session this desktop belongs to (cached for 60s and invalidated on error
/// so GDM restarts creating a new session ID self-heal immediately).
fn session() -> Result<String> {
    {
        let g = SESSION_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, s)) = g.as_ref()
            && at.elapsed() < SESSION_TTL
        {
            return Ok(s.clone());
        }
    }
    let uid = unsafe { libc::getuid() };
    let s = loginctl(&["show-user", &uid.to_string(), "-p", "Display", "--value"])?;
    if s.is_empty() {
        bail!("no graphical session");
    }
    *SESSION_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((std::time::Instant::now(), s.clone()));
    Ok(s)
}

fn loginctl_session(args_before: &[&str], args_after: &[&str]) -> Result<String> {
    let run_once = || -> Result<String> {
        let s = session()?;
        let mut args: Vec<&str> = Vec::with_capacity(args_before.len() + 1 + args_after.len());
        args.extend_from_slice(args_before);
        args.push(&s);
        args.extend_from_slice(args_after);
        loginctl(&args)
    };
    match run_once() {
        Ok(v) => Ok(v),
        Err(_) => {
            invalidate_session();
            run_once()
        }
    }
}

pub fn locked() -> bool {
    loginctl_session(&["show-session"], &["-p", "LockedHint", "--value"]).is_ok_and(|v| v == "yes")
}

pub fn lock() -> Result<()> {
    loginctl_session(&["lock-session"], &[]).map(|_| ())
}

pub fn unlock() -> Result<()> {
    loginctl_session(&["unlock-session"], &[]).map(|_| ())
}

// ---------- memory ----------

fn total_gb() -> u32 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|t| t.lines().next()?.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map_or(0, |kb| (kb / 1024 / 1024) as u32)
}

/// The cap to use, in GB.
pub fn cap_gb(s: &Settings) -> u32 {
    if s.guard_gb > 0 { s.guard_gb } else { total_gb().saturating_sub(17).max(8) }
}

/// Put the cap on app.slice (or take it off). Persistent: systemd keeps it in a drop-in.
pub fn apply_memory_guard(s: &Settings) -> Result<()> {
    let (max, swap) = if s.memory_guard { (format!("{}G", cap_gb(s)), "2G".to_string()) } else { ("infinity".into(), "infinity".into()) };
    let out = Command::new("systemctl")
        .args(["--user", "set-property", "app.slice", &format!("MemoryMax={max}"), &format!("MemorySwapMax={swap}")])
        .output()
        .context("cannot run systemctl")?;
    if !out.status.success() {
        bail!("systemctl: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// What the guard looks like now: (cap bytes or None, used bytes).
pub fn memory_guard_state() -> (Option<u64>, u64) {
    let out = Command::new("systemctl").args(["--user", "show", "app.slice", "-p", "MemoryMax", "-p", "MemoryCurrent"]).output();
    let text = out.map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
    let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)).map(str::to_owned);
    (get("MemoryMax=").and_then(|v| v.parse().ok()), get("MemoryCurrent=").and_then(|v| v.parse().ok()).unwrap_or(0))
}

/// Processes "Stop it" must never touch.
pub fn protected(name: &str) -> bool {
    const KEEP: &[&str] = &[
        "systemd", "Xorg", "Xwayland", "gnome-shell", "gnome-session-b", "gdm-x-session", "gdm-session-wor",
        "dbus-daemon", "dbus-broker", "pipewire", "wireplumber", "pulseaudio", "tailscaled", "sshd", "spark-monitor",
        "gsd-xsettings", "at-spi-bus-laun", "ibus-daemon", "mutter-x11-fram",
    ];
    KEEP.contains(&name)
}

/// Stop a process (only one of ours, and not part of the desktop): SIGTERM, then SIGKILL.
/// Uses pidfd_open + pidfd_send_signal when available to eliminate PID-reuse races.
pub fn stop_process(pid: u32, start: u64) -> Result<String> {
    let pfd = crate::sys::PidFd::open(pid);
    let (name, s) = crate::alerts::proc_info(pid).context("it has already ended")?;
    if s != start {
        bail!("it has already ended");
    }
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    let uid: u32 = status.lines().find_map(|l| l.strip_prefix("Uid:")?.split_whitespace().next()?.parse().ok()).unwrap_or(0);
    if uid != unsafe { libc::getuid() } || protected(&name) || pid == std::process::id() {
        bail!("{name} is part of the desktop or another user's: not stopped");
    }
    let sent = match &pfd {
        Some(fd) => fd.send_signal(libc::SIGTERM),
        None => unsafe { libc::kill(pid as i32, libc::SIGTERM) == 0 },
    };
    if !sent {
        bail!("could not signal {name}");
    }
    let escalate = move || {
        if let Some(fd) = pfd {
            let _ = fd.send_signal(libc::SIGKILL);
        } else if crate::alerts::proc_info(pid).is_some_and(|(_, cur)| cur == start) {
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
    };
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(8)).await;
            escalate();
        });
    } else {
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(8));
            escalate();
        });
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    #[test]
    fn stops_only_what_it_should() {
        let mut child = std::process::Command::new("sleep").arg("300").spawn().unwrap();
        let pid = child.id();
        let (_, start) = crate::alerts::proc_info(pid).unwrap();
        assert!(super::stop_process(pid, start + 1).is_err(), "a different start time is a different process");
        assert_eq!(super::stop_process(pid, start).unwrap(), "sleep");
        let status = child.wait().unwrap();
        assert!(!status.success(), "stopped by a signal");
        assert!(super::stop_process(1, crate::alerts::proc_info(1).map_or(0, |p| p.1)).is_err(), "never init or other users' processes");
        assert!(super::protected("gnome-shell") && super::protected("Xorg") && !super::protected("node"));
        let mut s = super::Settings::default();
        let patch: super::SettingsPatch = serde_json::from_str(r#"{"replayHours":12,"autoStandbyMonitor":true}"#).unwrap();
        s.apply_patch(patch);
        assert_eq!(s.replay_hours, 12);
        assert!(s.auto_standby_monitor);
        assert!(s.memory_guard, "unspecified fields must remain untouched");
    }
}
