//! Desktop Doctor: notices when the desktop is broken, and puts it right.
//!
//! Used from afar, the Spark's desktop breaks in two ways that nobody at the Spark would fix:
//!
//! * **GNOME crashed**: the "Oh no! Something has gone wrong" screen (gnome-session-failed).
//!   spark-monitor still runs then, so the page shows a *Restart desktop* button and the phone
//!   gets an alert with the same button. Unless that is turned off, the desktop is restarted
//!   by itself after [`AUTO_FIX_AFTER`].
//! * **Stuck at the login screen** although automatic login is on (someone pressed "Log out" on
//!   the crash screen, or the login failed). spark-monitor is not running then: it starts with
//!   the desktop. A small always-on helper, `spark-monitor --doctor` (spark-monitor-doctor.service),
//!   restarts the login screen, which logs in again: at most [`MAX_RESTARTS`] times an hour.
//!
//! Either way the fix is `systemctl restart gdm`. A polkit rule, installed once by `./doctor.sh on`,
//! lets this user run that one command without a password.

use std::{
    os::unix::fs::MetadataExt,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use anyhow::{Result, bail};

/// A crashed desktop is restarted by itself after this long, unless someone did it already.
pub const AUTO_FIX_AFTER: Duration = Duration::from_secs(180);
/// The helper waits this long at a login screen before restarting it.
const STUCK_FOR: Duration = Duration::from_secs(60);
/// After a boot, give automatic login this long before calling it stuck.
const BOOT_GRACE_SECS: f64 = 120.0;
const MAX_RESTARTS: usize = 2;
const CHECK_EVERY: Duration = Duration::from_secs(15);

fn uid() -> u32 {
    // SAFETY: getuid has no failure modes.
    unsafe { libc::getuid() }
}

/// Tests only: SPARK_MONITOR_TEST_DOCTOR=DIR stands in for the real state (DIR/crashed, DIR/helper).
fn test_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("SPARK_MONITOR_TEST_DOCTOR").map(Into::into)
}

/// Is this user's desktop showing GNOME's "Oh no! Something has gone wrong" screen?
pub fn crashed() -> bool {
    if let Some(d) = test_dir() {
        return d.join("crashed").exists();
    }
    let me = uid();
    let Ok(dir) = std::fs::read_dir("/proc") else { return false };
    dir.flatten().any(|e| {
        let name = e.file_name();
        name.to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
            && e.metadata().is_ok_and(|m| m.uid() == me)
            && std::fs::read(e.path().join("cmdline")).is_ok_and(|c| c.starts_with(b"/usr/libexec/gnome-session-failed"))
    })
}

/// One logind session, from /run/systemd/sessions (readable by everyone, no D-Bus needed).
#[derive(Debug, Default, PartialEq)]
struct Session {
    uid: u32,
    class: String,
    kind: String,
    state: String,
}

fn parse_session(text: &str) -> Session {
    let mut s = Session::default();
    for line in text.lines() {
        match line.split_once('=') {
            Some(("UID", v)) => s.uid = v.parse().unwrap_or(u32::MAX),
            Some(("CLASS", v)) => s.class = v.into(),
            Some(("TYPE", v)) => s.kind = v.into(),
            Some(("STATE", v)) => s.state = v.into(),
            _ => {}
        }
    }
    s
}

fn sessions_in(dir: &Path) -> Vec<Session> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    rd.flatten()
        .filter(|e| e.path().extension().is_none())
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .map(|t| parse_session(&t))
        .collect()
}

/// (this user has a graphical session, the login screen is up)
fn desktop_state(sessions: &[Session], me: u32) -> (bool, bool) {
    let desktop = sessions
        .iter()
        .any(|s| s.uid == me && s.class == "user" && matches!(s.kind.as_str(), "x11" | "wayland") && s.state != "closing");
    let greeter = sessions.iter().any(|s| s.class == "greeter" && s.state != "closing");
    (desktop, greeter)
}

/// Is automatic login turned on (./autologin.sh)?
pub fn autologin() -> bool {
    std::fs::read_to_string("/etc/gdm3/custom.conf").is_ok_and(|t| {
        t.lines().any(|l| l.trim().replace(' ', "").eq_ignore_ascii_case("automaticloginenable=true"))
    })
}

/// Can this user restart the login screen without a password (./doctor.sh on)?
pub fn helper_installed() -> bool {
    if let Some(d) = test_dir() {
        return d.join("helper").exists();
    }
    // The rule file is only readable by root and polkitd; doctor.sh leaves a marker for us.
    Path::new("/etc/spark-monitor-doctor").exists()
}

/// Restart the desktop: the login screen and, with automatic login, the session after it.
/// Everything running in the desktop is closed; SSH, tmux and services are not.
pub fn restart_desktop() -> Result<()> {
    let out = Command::new("systemctl").args(["--no-ask-password", "restart", "gdm.service"]).output()?;
    if out.status.success() {
        return Ok(());
    }
    let msg = String::from_utf8_lossy(&out.stderr);
    if msg.contains("authentication") || msg.contains("Access denied") {
        bail!("restarting the desktop needs a one-time setup: run ./doctor.sh on in the spark-monitor folder on the Spark");
    }
    bail!("could not restart the desktop: {}", msg.trim());
}

/// What the page shows in the Spark tab.
pub fn view(auto_fix: bool) -> serde_json::Value {
    serde_json::json!({
        "crashed": crashed(),
        "helper": helper_installed(),
        "autologin": autologin(),
        "autoFix": auto_fix,
    })
}

/// `spark-monitor --doctor`: runs all the time (spark-monitor-doctor.service), also while no
/// desktop is logged in, and restarts the login screen when automatic login did not happen.
pub async fn daemon() -> Result<()> {
    let alerts = crate::alerts::Alerts::load();
    let me = uid();
    let mut stuck_since: Option<Instant> = None;
    let mut restarts: Vec<Instant> = Vec::new();
    let mut told_giving_up = false;
    eprintln!("desktop doctor: watching for a desktop stuck at the login screen");
    loop {
        tokio::time::sleep(CHECK_EVERY).await;
        let up: f64 = std::fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|t| t.split_whitespace().next()?.parse().ok())
            .unwrap_or(0.0);
        let enabled = crate::guard::Guard::load().settings().doctor;
        let (desktop, greeter) = desktop_state(&sessions_in(Path::new("/run/systemd/sessions")), me);
        if desktop || !greeter || !enabled || up < BOOT_GRACE_SECS || !autologin() {
            stuck_since = None;
            told_giving_up = false;
            continue;
        }
        let since = *stuck_since.get_or_insert_with(Instant::now);
        if since.elapsed() < STUCK_FOR {
            continue;
        }
        restarts.retain(|t| t.elapsed() < Duration::from_secs(3600));
        if !helper_installed() {
            if !told_giving_up {
                told_giving_up = true;
                let msg = "Automatic login didn't happen. To let spark-monitor fix this by itself, run ./doctor.sh on once in the spark-monitor folder (over SSH).";
                report(alerts.send("The Spark is stuck at the login screen", msg, 4, &["warning"], None).await);
            }
            continue;
        }
        if restarts.len() >= MAX_RESTARTS {
            if !told_giving_up {
                told_giving_up = true;
                eprintln!("desktop doctor: still at the login screen after {MAX_RESTARTS} restarts this hour; leaving it");
                let msg = "Restarting the login screen did not help twice this hour, so it is left alone. SSH in to look (journalctl -b -u gdm).";
                report(alerts.send("The Spark's desktop won't start", msg, 4, &["warning"], None).await);
            }
            continue;
        }
        stuck_since = None;
        restarts.push(Instant::now());
        eprintln!("desktop doctor: stuck at the login screen for a minute; restarting it");
        let r = tokio::task::spawn_blocking(restart_desktop).await?;
        let (title, msg) = match &r {
            Ok(()) => ("Desktop restarted", "The Spark was stuck at the login screen, so the login screen was restarted. The desktop is back in a few seconds.".to_string()),
            Err(e) => ("The Spark is stuck at the login screen", format!("{e:#}")),
        };
        report(alerts.send(title, &msg, 3, &["wrench"], None).await);
    }
}

fn report(r: Result<()>) {
    if let Err(e) = r {
        eprintln!("desktop doctor: alert not sent: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_sessions() {
        let desktop = parse_session("UID=1000\nUSER=me\nACTIVE=1\nSTATE=active\nTYPE=x11\nCLASS=user\nSEAT=seat0\n");
        let ssh = parse_session("UID=1000\nSTATE=active\nTYPE=tty\nCLASS=user\n");
        let greeter = parse_session("UID=126\nSTATE=online\nTYPE=x11\nCLASS=greeter\nSEAT=seat0\n");
        assert_eq!(desktop_state(&[desktop, ssh], 1000), (true, false));
        let ssh = parse_session("UID=1000\nSTATE=active\nTYPE=tty\nCLASS=user\n");
        assert_eq!(desktop_state(&[ssh, greeter], 1000), (false, true));
        let closing = parse_session("UID=1000\nSTATE=closing\nTYPE=x11\nCLASS=user\n");
        assert_eq!(desktop_state(&[closing], 1000), (false, false));
    }

    #[test]
    fn reads_this_machine() {
        // Whatever the state, it must not panic and the real directory parses.
        let _ = desktop_state(&sessions_in(Path::new("/run/systemd/sessions")), uid());
        let _ = crashed();
    }
}
