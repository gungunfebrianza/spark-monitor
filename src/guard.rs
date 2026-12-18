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
}

impl Default for Settings {
    fn default() -> Self {
        Self { lock_on_leave: true, lock_after_min: 3, memory_guard: true, guard_gb: 0, replay: true, replay_hours: 6, doctor: true, shell: true, seedreel_port: 0 }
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
        let s = std::fs::read(path()).ok().and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default();
        Self { settings: Mutex::new(s), inhibitor: Mutex::new(None) }
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn save(&self, s: Settings) {
        *self.settings.lock().unwrap_or_else(|e| e.into_inner()) = s.clone();
        if let Ok(t) = serde_json::to_vec_pretty(&s) {
            let p = path();
            if let Some(d) = p.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let _ = std::fs::write(p, t);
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

/// The graphical session this desktop belongs to.
fn session() -> Result<String> {
    let uid = unsafe { libc::getuid() };
    let s = loginctl(&["show-user", &uid.to_string(), "-p", "Display", "--value"])?;
    if s.is_empty() {
        bail!("no graphical session");
    }
    Ok(s)
}

pub fn locked() -> bool {
    session().and_then(|s| loginctl(&["show-session", &s, "-p", "LockedHint", "--value"])).is_ok_and(|v| v == "yes")
}

pub fn lock() -> Result<()> {
    loginctl(&["lock-session", &session()?]).map(|_| ())
}

pub fn unlock() -> Result<()> {
    loginctl(&["unlock-session", &session()?]).map(|_| ())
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
pub fn stop_process(pid: u32, start: u64) -> Result<String> {
    let (name, s) = crate::alerts::proc_info(pid).context("it has already ended")?;
    if s != start {
        bail!("it has already ended");
    }
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    let uid: u32 = status.lines().find_map(|l| l.strip_prefix("Uid:")?.split_whitespace().next()?.parse().ok()).unwrap_or(0);
    if uid != unsafe { libc::getuid() } || protected(&name) || pid == std::process::id() {
        bail!("{name} is part of the desktop or another user's: not stopped");
    }
    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(8));
        if crate::alerts::proc_info(pid).is_some_and(|(_, s)| s == start) {
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
    });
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
    }
}
