//! The phone screen: a second, portrait desktop for the phone, so the real monitor (shared with
//! the Mac and the PC) is never rotated.
//!
//! It is a virtual 1080×1920 X screen (Xvfb) with its own D-Bus session and openbox, set up so
//! every app opens full screen without borders, like on a phone. A second spark-monitor process
//! (`--child`) shows it; this server starts everything on demand and relays the phone's
//! WebSocket to it, so the address and the sign-in stay the same. Apps get 2× scaling.
//!
//! The child side (apps and windows) lives here too: it lists installed apps, starts them on
//! the phone screen, and switches between or closes their windows (EWMH, which openbox speaks).

use std::{
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use tokio::{process::Child, sync::Mutex};

pub const WIDTH: u32 = 1080;
pub const HEIGHT: u32 = 1920;
const IDLE_STOP: Duration = Duration::from_secs(2 * 3600);

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/tmp".into())
}

fn state_dir() -> PathBuf {
    home().join(".cache/spark-monitor/phone")
}

struct Running {
    display: u32,
    port: u16,
    procs: Vec<Child>,
    last_viewer: Instant,
    viewers: usize,
}

pub struct PhoneScreen {
    run: Mutex<Option<Running>>,
    /// The child's token (it only listens on loopback; this server checks the real one).
    token: String,
}

/// A display number nobody uses. A lock file left by an X server that is gone doesn't count
/// (Xvfb takes such a number over by itself).
fn free_display() -> Option<u32> {
    (20..60).find(|n| match std::fs::read_to_string(format!("/tmp/.X{n}-lock")) {
        Ok(pid) => pid.trim().parse::<u32>().is_ok_and(|p| !PathBuf::from(format!("/proc/{p}")).exists()),
        Err(_) => !PathBuf::from(format!("/tmp/.X11-unix/X{n}")).exists(),
    })
}

const OPENBOX_RC: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<openbox_config xmlns="http://openbox.org/3.4/rc">
  <focus><focusNew>yes</focusNew><followMouse>no</followMouse></focus>
  <placement><policy>Smart</policy></placement>
  <desktops><number>1</number></desktops>
  <margins><top>0</top><bottom>0</bottom><left>0</left><right>0</right></margins>
  <keyboard><keybind key="A-F4"><action name="Close"/></keybind></keyboard>
  <mouse/>
  <applications>
    <!-- like a phone: every window full screen, no frame -->
    <application class="*" type="normal"><decor>no</decor><maximized>yes</maximized><focus>yes</focus></application>
  </applications>
</openbox_config>
"#;

impl PhoneScreen {
    pub fn new() -> Self {
        Self { run: Mutex::new(None), token: crate::auth::random_hex(16) }
    }

    pub async fn running(&self) -> bool {
        self.run.lock().await.is_some()
    }

    /// Start the phone screen if it isn't running; returns the child's port.
    async fn ensure(&self) -> Result<u16> {
        let mut run = self.run.lock().await;
        if let Some(r) = run.as_mut() {
            if r.procs.iter_mut().all(|p| p.try_wait().ok().flatten().is_none()) {
                return Ok(r.port);
            }
            eprintln!("phone screen: a part of it stopped; starting it again");
            *run = None;
        }
        for tool in ["Xvfb", "openbox", "dbus-daemon"] {
            if which(tool).is_none() {
                bail!("{tool} is not installed (sudo apt install xvfb openbox dbus)");
            }
        }
        let n = free_display().context("no free X display number")?;
        let display = format!(":{n}");
        let dir = state_dir();
        std::fs::create_dir_all(&dir)?;
        let mut procs = Vec::new();
        let cleanup_on_err = |procs: &mut Vec<Child>| {
            for p in procs.iter().rev() {
                if let Some(pid) = p.id() {
                    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                }
            }
        };

        let xvfb = tokio::process::Command::new("Xvfb")
            .args([&display, "-screen", "0", &format!("{WIDTH}x{HEIGHT}x24"), "-nolisten", "tcp", "-dpi", "96", "+extension", "RANDR"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("cannot start Xvfb")?;
        procs.push(xvfb);
        let sock = PathBuf::from(format!("/tmp/.X11-unix/X{n}"));
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !sock.exists() {
            cleanup_on_err(&mut procs);
            bail!("the virtual screen did not start");
        }

        // Its own D-Bus session, so apps (gnome-terminal, Files…) start a copy on this screen
        // instead of opening a window on the real one. Apps it starts inherit the scaling.
        let mut dbus = match tokio::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .envs(app_env(&display, None))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("cannot start dbus-daemon")
        {
            Ok(d) => d,
            Err(e) => {
                cleanup_on_err(&mut procs);
                return Err(e);
            }
        };
        let mut out = tokio::io::BufReader::new(dbus.stdout.take().context("dbus output")?);
        let mut addr = String::new();
        if let Err(e) = tokio::time::timeout(Duration::from_secs(5), tokio::io::AsyncBufReadExt::read_line(&mut out, &mut addr))
            .await
            .context("dbus-daemon did not answer")
            .and_then(|r| r.map_err(Into::into))
        {
            procs.push(dbus);
            cleanup_on_err(&mut procs);
            return Err(e);
        }
        let addr = addr.trim().to_string();
        procs.push(dbus);

        let rc = dir.join("openbox-rc.xml");
        if let Err(e) = crate::persist::atomic_write(&rc, OPENBOX_RC.as_bytes(), 0o644) {
            cleanup_on_err(&mut procs);
            return Err(e);
        }
        match tokio::process::Command::new("openbox")
            .args(["--config-file", &rc.to_string_lossy()])
            .envs(app_env(&display, Some(&addr)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("cannot start openbox")
        {
            Ok(ob) => procs.push(ob),
            Err(e) => {
                cleanup_on_err(&mut procs);
                return Err(e);
            }
        }

        // a free loopback port for the phone screen's own server
        let port = match std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()) {
            Ok(a) => a.port(),
            Err(e) => {
                cleanup_on_err(&mut procs);
                return Err(e.into());
            }
        };
        let exe = std::env::current_exe().context("own executable")?;
        match tokio::process::Command::new(exe)
            .args(["--child", "--listen", &format!("127.0.0.1:{port}"), "--token", &self.token])
            .envs(app_env(&display, Some(&addr)))
            .env("SPARK_MONITOR_PHONE_DISPLAY", &display)
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("cannot start the phone screen server")
        {
            Ok(ch) => procs.push(ch),
            Err(e) => {
                cleanup_on_err(&mut procs);
                return Err(e);
            }
        }
        for _ in 0..50 {
            if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        eprintln!("phone screen started on {display}");
        *run = Some(Running { display: n, port, procs, last_viewer: Instant::now(), viewers: 0 });
        Ok(port)
    }

    pub async fn stop(&self) {
        if let Some(mut r) = self.run.lock().await.take() {
            // Politely first (Xvfb then removes its socket and lock file), then for good.
            for p in r.procs.iter().rev() {
                if let Some(pid) = p.id() {
                    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                }
            }
            for p in r.procs.iter_mut().rev() {
                let _ = tokio::time::timeout(Duration::from_secs(2), p.wait()).await;
            }
            eprintln!("phone screen on :{} stopped", r.display);
            drop(r); // kill_on_drop ends anything still running
        }
    }

    /// Stop it after two hours with nobody watching.
    pub async fn idle_check(&self) {
        let stale = self.run.lock().await.as_ref().is_some_and(|r| r.viewers == 0 && r.last_viewer.elapsed() > IDLE_STOP);
        if stale {
            self.stop().await;
        }
    }

    async fn viewer(&self, delta: isize) {
        if let Some(r) = self.run.lock().await.as_mut() {
            r.viewers = r.viewers.saturating_add_signed(delta);
            r.last_viewer = Instant::now();
        }
    }

    /// Relay a phone's WebSocket to the phone screen's own server.
    pub async fn relay(self: Arc<Self>, sock: WebSocket) {
        let mut sock = sock;
        let port = match self.ensure().await {
            Ok(p) => p,
            Err(e) => {
                let msg = serde_json::json!({ "t": "bye", "msg": format!("The phone screen could not start: {e:#}") });
                let _ = sock.send(Message::Text(msg.to_string().into())).await;
                return;
            }
        };
        let url = format!("ws://127.0.0.1:{port}/ws?token={}", self.token);
        let mut upstream = None;
        for _ in 0..30 {
            if let Ok((ws, _)) = tokio_tungstenite::connect_async(&url).await {
                upstream = Some(ws);
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let Some(upstream) = upstream else {
            let _ = sock.send(Message::Text(r#"{"t":"bye","msg":"The phone screen did not answer."}"#.into())).await;
            return;
        };
        self.viewer(1).await;
        let (mut up_tx, mut up_rx) = upstream.split();
        let (mut down_tx, mut down_rx) = sock.split();
        use tokio_tungstenite::tungstenite::Message as T;
        let to_child = async {
            while let Some(Ok(m)) = down_rx.next().await {
                let m = match m {
                    Message::Text(t) => T::Text(t.as_str().into()),
                    Message::Binary(b) => T::Binary(b),
                    Message::Ping(b) => T::Ping(b),
                    Message::Pong(b) => T::Pong(b),
                    Message::Close(_) => break,
                };
                if up_tx.send(m).await.is_err() {
                    break;
                }
            }
            let _ = up_tx.close().await;
        };
        let to_phone = async {
            while let Some(Ok(m)) = up_rx.next().await {
                let m = match m {
                    T::Text(t) => Message::Text(t.as_str().into()),
                    T::Binary(b) => Message::Binary(b),
                    T::Ping(b) => Message::Ping(b),
                    T::Pong(b) => Message::Pong(b),
                    T::Close(_) => break,
                    T::Frame(_) => continue,
                };
                if down_tx.send(m).await.is_err() {
                    break;
                }
            }
            let _ = down_tx.close().await;
        };
        tokio::select! { _ = to_child => {}, _ = to_phone => {} }
        self.viewer(-1).await;
    }
}

fn which(tool: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?.to_str()?.split(':').map(|d| PathBuf::from(d).join(tool)).find(|p| p.exists())
}

/// Environment for anything running on the phone screen: 2× scaling for GTK and Qt.
fn app_env(display: &str, bus: Option<&str>) -> Vec<(String, String)> {
    let mut v = vec![
        ("DISPLAY".into(), display.to_string()),
        ("GDK_SCALE".into(), "2".into()),
        ("QT_SCALE_FACTOR".into(), "2".into()),
        ("XDG_CURRENT_DESKTOP".into(), "spark-monitor-phone".into()),
        ("WAYLAND_DISPLAY".into(), String::new()),
    ];
    if let Some(b) = bus {
        v.push(("DBUS_SESSION_BUS_ADDRESS".into(), b.to_string()));
    }
    v
}

// ---------- inside the phone screen (the --child server) ----------

#[derive(Serialize, Clone, Debug)]
pub struct App {
    pub id: String,
    pub name: String,
    #[serde(skip)]
    exec: String,
}

/// Installed apps that make sense on a phone screen (from their .desktop files).
pub fn apps() -> Vec<App> {
    let mut dirs = vec![PathBuf::from("/usr/share/applications"), home().join(".local/share/applications")];
    dirs.push(PathBuf::from("/var/lib/snapd/desktop/applications"));
    let mut list: Vec<App> = Vec::new();
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_none_or(|x| x != "desktop") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&p) else { continue };
            let mut in_entry = false;
            let (mut name, mut exec, mut hidden, mut app) = (None, None, false, false);
            for l in text.lines() {
                let l = l.trim();
                if l.starts_with('[') {
                    in_entry = l == "[Desktop Entry]";
                    continue;
                }
                if !in_entry {
                    continue;
                }
                if let Some(v) = l.strip_prefix("Name=") {
                    name.get_or_insert(v.to_string());
                } else if let Some(v) = l.strip_prefix("Exec=") {
                    exec.get_or_insert(v.to_string());
                } else if l == "NoDisplay=true" || l == "Hidden=true" {
                    hidden = true;
                } else if let Some(v) = l.strip_prefix("OnlyShowIn=") {
                    // The phone screen runs the GNOME apps of the real desktop.
                    hidden |= !v.split(';').any(|d| d == "GNOME");
                } else if let Some(v) = l.strip_prefix("NotShowIn=") {
                    hidden |= v.split(';').any(|d| d == "GNOME");
                } else if let Some(v) = l.strip_prefix("Categories=") {
                    // Settings panels and system tools that make no sense on a phone screen.
                    hidden |= v.split(';').any(|c| c == "Settings" || c == "X-GNOME-Settings-Panel" || c == "PackageManager");
                } else if l == "Type=Application" {
                    app = true;
                }
            }
            if let (Some(name), Some(exec), false, true) = (name, exec, hidden, app) {
                let id = p.file_stem().unwrap_or_default().to_string_lossy().to_string();
                if !list.iter().any(|a| a.id == id) {
                    list.push(App { id, name, exec });
                }
            }
        }
    }
    list.sort_by_key(|a| a.name.to_lowercase());
    list
}

/// The command for an app, ready to run on the phone screen. Browsers get a profile of their
/// own: the one on the real desktop is already open there, and would take the window.
fn command(exec: &str) -> Vec<String> {
    let mut words: Vec<String> = exec
        .split_whitespace()
        .filter(|w| !(w.starts_with('%') && w.len() == 2))
        .map(|w| w.trim_matches('"').to_string())
        .collect();
    let prog = words.first().map(|w| w.rsplit('/').next().unwrap_or(w).to_string()).unwrap_or_default();
    let profile = state_dir().join(format!("profile-{prog}"));
    if prog.contains("chrome") || prog.contains("chromium") || prog.contains("brave") || prog == "code" {
        words.insert(1, format!("--user-data-dir={}", profile.display()));
        words.insert(2, "--force-device-scale-factor=2".into());
    } else if prog.contains("firefox") {
        words.extend(["--no-remote".into(), "--profile".into(), profile.display().to_string()]);
        let _ = std::fs::create_dir_all(&profile);
    }
    words
}

pub fn launch(id: &str) -> Result<String> {
    let app = apps().into_iter().find(|a| a.id == id).context("no such app")?;
    let cmd = command(&app.exec);
    let (prog, args) = cmd.split_first().context("empty command")?;
    std::process::Command::new(prog)
        .args(args)
        .current_dir(home())
        .env("GDK_SCALE", "2")
        .env("QT_SCALE_FACTOR", "2")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("cannot start {}", app.name))?;
    Ok(app.name)
}

#[derive(Serialize, Clone, Debug)]
pub struct Win {
    pub id: u32,
    pub title: String,
    pub active: bool,
}

/// Windows on this screen (EWMH), the active one marked.
pub fn windows() -> Result<Vec<Win>> {
    use x11rb::{connection::Connection, protocol::xproto::{AtomEnum, ConnectionExt as _}};
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let atom = |n: &str| -> Result<u32> { Ok(conn.intern_atom(false, n.as_bytes())?.reply()?.atom) };
    let (list, active, name, utf8) = (atom("_NET_CLIENT_LIST")?, atom("_NET_ACTIVE_WINDOW")?, atom("_NET_WM_NAME")?, atom("UTF8_STRING")?);
    let ids: Vec<u32> = conn.get_property(false, root, list, AtomEnum::WINDOW, 0, 1024)?.reply()?.value32().map(|i| i.collect()).unwrap_or_default();
    let act = conn.get_property(false, root, active, AtomEnum::WINDOW, 0, 1)?.reply()?.value32().and_then(|mut i| i.next()).unwrap_or(0);
    let mut out = Vec::new();
    for id in ids {
        let mut title = conn.get_property(false, id, name, utf8, 0, 256)?.reply().map(|r| String::from_utf8_lossy(&r.value).to_string()).unwrap_or_default();
        if title.is_empty() {
            title = conn
                .get_property(false, id, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256)?
                .reply()
                .map(|r| String::from_utf8_lossy(&r.value).to_string())
                .unwrap_or_default();
        }
        out.push(Win { id, title, active: id == act });
    }
    Ok(out)
}

/// Bring a window to the front ("activate") or close it ("close").
pub fn window_action(id: u32, action: &str) -> Result<()> {
    use x11rb::{
        connection::Connection,
        protocol::xproto::{ClientMessageEvent, ConnectionExt as _, EventMask},
    };
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let name = match action {
        "activate" => "_NET_ACTIVE_WINDOW",
        "close" => "_NET_CLOSE_WINDOW",
        _ => bail!("unknown window action"),
    };
    let atom = conn.intern_atom(false, name.as_bytes())?.reply()?.atom;
    // source 2 = a pager/taskbar acting for the user
    let ev = ClientMessageEvent::new(32, id, atom, [2, 0, 0, 0, 0]);
    conn.send_event(false, root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, ev)?;
    conn.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn commands() {
        let c = super::command("/usr/bin/google-chrome-stable %U");
        assert_eq!(c[0], "/usr/bin/google-chrome-stable");
        assert!(c[1].starts_with("--user-data-dir=") && c[2] == "--force-device-scale-factor=2" && c.len() == 3);
        assert_eq!(super::command("gnome-terminal"), vec!["gnome-terminal".to_string()]);
    }
}
