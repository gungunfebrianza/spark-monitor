//! spark-monitor: a tiny remote desktop + system monitor for an X11 Linux box.
//!
//! The server captures the X screen, streams changed regions as JPEG (or
//! H.264 video) over a WebSocket, and injects mouse/keyboard input with XTEST.
//! The client is a single web page embedded in the binary, so any browser
//! (macOS, Windows) can connect without installing anything.

mod alerts;
mod audio;
mod auth;
mod bus;
mod capture;
mod clipboard;
mod codec;
mod display;
mod doctor;
mod grab;
mod guard;
mod input;
mod monitor;
mod persist;
mod phone;
mod stats;
mod sys;
mod tailnet;
mod video;
mod screenwatch;
mod seedreel;
mod shell;
mod music;
mod routing;
mod web;
mod windows;

use std::{
    collections::{BTreeMap, HashMap},
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use axum::{
    Router,
    extract::{
        DefaultBodyLimit, Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
    serve::ListenerExt,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{broadcast, mpsc, watch};

const INDEX_HTML: &str = include_str!("../web/index.html");

const USAGE: &str = "\
spark-monitor - tiny remote desktop for this machine

USAGE: spark-monitor [OPTIONS]

OPTIONS:
  --listen ADDR      Address to listen on        [default: 127.0.0.1:7070]
  --fps N            Max frames per second       [default: 30]
  --quality N        Starting JPEG quality       [default: 70]
  --hq-quality N     JPEG quality once settled   [default: 90]
  --poll             Capture every frame instead of relying on XDamage
  --token TOKEN      Access token (default: ~/.config/spark-monitor/token,
                     generated on first run)
  --print-url        Print the URL with the token (and the Tailscale one,
                     if published) and exit
  --notify-boot      Send the back-online phone alert, then exit (run at boot);
                     with --force, even when the Spark has been up a while
  --rotate-token     Make a new access token: every browser and phone has to
                     sign in again with the new link
  --doctor           Desktop Doctor's always-on helper: restart the login
                     screen when automatic login got stuck (run as a service)
  -h, --help         Show this help
";

struct Args {
    listen: SocketAddr,
    cfg: capture::Config,
    token: Option<String>,
    print_url: bool,
    notify_boot: bool,
    force: bool,
    rotate_token: bool,
    doctor: bool,
    /// Serving the phone screen for the main server (see phone.rs).
    child: bool,
}

fn parse_args() -> Result<Args> {
    let mut args = Args {
        listen: "127.0.0.1:7070".parse()?,
        cfg: capture::Config { fps: 30, quality: 70, hq_quality: 90, poll: false, no_scroll: false },
        token: None,
        print_url: false,
        notify_boot: false,
        force: false,
        rotate_token: false,
        doctor: false,
        child: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut val = |name: &str| it.next().with_context(|| format!("{name} needs a value"));
        match a.as_str() {
            "--listen" => args.listen = val("--listen")?.parse().context("bad --listen address")?,
            "--fps" => args.cfg.fps = val("--fps")?.parse::<u32>()?.clamp(1, 120),
            "--quality" => args.cfg.quality = val("--quality")?.parse::<u8>()?.clamp(10, 100),
            "--hq-quality" => args.cfg.hq_quality = val("--hq-quality")?.parse::<u8>()?.clamp(10, 100),
            "--poll" => args.cfg.poll = true,
            "--token" => args.token = Some(val("--token")?),
            "--print-url" => args.print_url = true,
            "--notify-boot" => args.notify_boot = true,
            "--force" => args.force = true,
            "--rotate-token" => args.rotate_token = true,
            "--doctor" => args.doctor = true,
            "--child" => args.child = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            other => bail!("unknown option {other}\n\n{USAGE}"),
        }
    }
    Ok(args)
}

/// When started outside the desktop session (SSH, systemd), find the user's X display.
fn detect_display() {
    let uid = unsafe { libc::getuid() };
    if std::env::var_os("DISPLAY").is_none() {
        use std::os::unix::fs::MetadataExt;
        if let Ok(dir) = std::fs::read_dir("/tmp/.X11-unix") {
            let mut found: Vec<u32> = dir
                .flatten()
                .filter(|e| e.metadata().is_ok_and(|m| m.uid() == uid))
                .filter_map(|e| e.file_name().to_str()?.strip_prefix('X')?.parse().ok())
                .collect();
            found.sort();
            if let Some(n) = found.first() {
                // SAFETY: called before any other threads exist.
                unsafe { std::env::set_var("DISPLAY", format!(":{n}")) };
            }
        }
    }
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        let bus = format!("/run/user/{uid}/bus");
        if std::path::Path::new(&bus).exists() {
            // SAFETY: called before any other threads exist. gsettings (phone mode) needs it.
            unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={bus}")) };
        }
    }
    if std::env::var_os("XAUTHORITY").is_none() {
        let gdm = PathBuf::from(format!("/run/user/{uid}/gdm/Xauthority"));
        if gdm.exists() {
            // SAFETY: called before any other threads exist.
            unsafe { std::env::set_var("XAUTHORITY", gdm) };
        }
    }
}

fn token_path() -> Result<PathBuf> {
    Ok(std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .context("cannot find config dir")?
        .join("spark-monitor")
        .join("token"))
}

fn load_token(explicit: Option<String>) -> Result<String> {
    if let Some(t) = explicit {
        return Ok(t);
    }
    let path = token_path()?;
    if let Ok(t) = std::fs::read_to_string(&path) {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return Ok(t);
        }
    }
    use std::io::{Read, Write};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let mut raw = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut raw)?;
    let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path.parent().context("bad token path")?)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)?
        .write_all(token.as_bytes())?;
    eprintln!("Generated a new access token in {}", path.display());
    Ok(token)
}

/// One connected browser or phone.
struct Client {
    tx: mpsc::Sender<Message>,
    name: String,
    since: u64,
    /// When it last sent input (ms since start), to keep control with whoever is busy.
    last_input: Arc<AtomicU64>,
    /// Disconnect it ("Disconnect" in the viewers list, or its device key was revoked).
    kick: Arc<tokio::sync::Notify>,
    key_id: Option<String>,
}

#[derive(Default)]
struct Clients {
    map: BTreeMap<u64, Client>,
    /// The client whose mouse and keyboard reach the desktop.
    controller: Option<u64>,
}

/// Someone who used the mouse or keyboard this recently keeps control when another device joins.
const BUSY_MS: u64 = 30_000;
/// Control moving from a device used this recently is a handoff: the new one is told what you
/// were working on (the active window), so a phone can open zoomed on it.
const HANDOFF_MS: u64 = 10 * 60_000;
/// No message (not even a WebSocket pong) for this long: the client is gone.
const DEAD_AFTER: Duration = Duration::from_secs(30);

static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
fn uptime_ms() -> u64 {
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// Changes whenever the page changes, so open pages know to reload after an update.
fn build_id() -> &'static str {
    static B: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    B.get_or_init(|| {
        let h = INDEX_HTML.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
        format!("{}-{:08x}", env!("CARGO_PKG_VERSION"), h as u32)
    })
}

fn index_html() -> &'static str {
    static P: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    P.get_or_init(|| INDEX_HTML.replace("__BUILD__", build_id()))
}

pub struct App {
    auth: auth::Auth,
    port: u16,
    /// This process shows the phone screen for the main server.
    child: bool,
    guard: Arc<guard::Guard>,
    watcher: Arc<screenwatch::Watcher>,
    phone_screen: Arc<phone::PhoneScreen>,
    /// Shared EventBus + HostProbe hub (stats, alerts, replay, lock, GPU).
    hub: Arc<bus::Hub>,
    /// Shared audio broadcaster (one ffmpeg per preset across all viewers).
    audio: audio::AudioHub,
    /// Bumped by every join and leave: unified presence counter for display restore, monitor wake, and auto-lock.
    presence_gen: AtomicU64,
    input: input::Input,
    capture: capture::Capture,
    clipboard: Option<clipboard::Clipboard>,
    display: display::Display,
    stats: watch::Sender<String>,
    history: stats::History,
    clients: Mutex<Clients>,
    next_id: AtomicU64,
    /// Serializes failed logins, each followed by a delay: at most ~2 guesses a second.
    fail_lock: tokio::sync::Mutex<()>,
    shutdown: watch::Sender<bool>,
    tailnet: tailnet::Tailnet,
    alerts: Arc<alerts::Alerts>,
    /// Who turned phone mode on, and a counter that cancels pending restores.
    phone: Mutex<(Option<u64>, u64)>,
    /// Desktop Doctor: GNOME's crash screen is up; and a counter per crash, for the automatic fix.
    crashed: AtomicBool,
    crash_gen: AtomicU64,
    /// The monitor's input, over DDC/CI.
    monitor: monitor::Monitor,
    /// Seedreel's engine on this machine: its tab, its jobs' names.
    seedreel: Arc<seedreel::Engine>,
}

impl App {
    /// The token must match, and a request that came through `tailscale serve` must come
    /// from the owner's own Tailscale account.
    pub async fn check_access(&self, headers: &axum::http::HeaderMap, given: Option<&str>) -> bool {
        self.who(headers, given).await.is_some()
    }

    /// The token or device key's owner, if it may come in.
    pub async fn who(&self, headers: &axum::http::HeaderMap, given: Option<&str>) -> Option<auth::Who> {
        if let Some(w) = given.and_then(|t| self.auth.check(t))
            && self.tailnet.allowed(headers).await
        {
            return Some(w);
        }
        let _guard = self.fail_lock.lock().await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        None
    }

    /// The tailnet device a request came from, if it came through `tailscale serve`.
    pub async fn peer(&self, headers: &axum::http::HeaderMap) -> Option<tailnet::Peer> {
        tailnet::peer(&tailnet::client_ip(headers)?).await
    }

    /// The viewers, for the page and Spark Deck.
    fn viewers(&self) -> Vec<serde_json::Value> {
        let c = self.clients();
        c.map
            .iter()
            .map(|(id, cl)| json!({ "id": id, "name": cl.name, "since": cl.since, "control": c.controller == Some(*id), "key": cl.key_id }))
            .collect()
    }

    /// Disconnect a viewer.
    fn kick(&self, id: u64) -> bool {
        let c = self.clients();
        match c.map.get(&id) {
            Some(cl) => {
                let _ = cl.tx.try_send(text(json!({ "t": "bye", "msg": "This device was disconnected." })));
                cl.kick.notify_one();
                true
            }
            None => false,
        }
    }

    /// A device key was revoked: its viewers go too.
    fn kick_key(&self, key: &str) {
        let ids: Vec<u64> = self.clients().map.iter().filter(|(_, c)| c.key_id.as_deref() == Some(key)).map(|(id, _)| *id).collect();
        for id in ids {
            self.kick(id);
        }
    }

    fn clients(&self) -> std::sync::MutexGuard<'_, Clients> {
        self.clients.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn notify_control(c: &Clients) {
        let list: Vec<serde_json::Value> = c
            .map
            .iter()
            .map(|(id, cl)| json!({ "id": id, "name": cl.name, "control": c.controller == Some(*id) }))
            .collect();
        let holder = c.controller.and_then(|i| c.map.get(&i)).map(|cl| cl.name.clone());
        for (id, cl) in &c.map {
            let msg = json!({ "t": "ctl", "control": c.controller == Some(*id), "viewers": c.map.len(), "you": id, "list": list, "holder": holder });
            let _ = cl.tx.try_send(Message::Text(msg.to_string().into()));
        }
    }

    /// The newest client takes control (it is where the user just sat down), unless the device
    /// in control is being used right now: then the newcomer watches and can take over.
    /// Returns the device it took over from, if that one was in use a little while ago (a handoff).
    fn join(&self, id: u64, client: Client) -> Option<String> {
        let mut c = self.clients();
        let busy = Self::controller_busy(&c);
        let name = client.name.clone();
        // The same device again (a reload) is not a handoff.
        let from = if busy { None } else { Self::recent_controller(&c).filter(|f| *f != name) };
        c.map.insert(id, client);
        let moved = c.controller.is_some() && !busy;
        if !busy {
            c.controller = Some(id);
        } else if let Some(cl) = c.map.get(&id) {
            let holder = c.controller.and_then(|i| c.map.get(&i)).map_or(String::new(), |h| h.name.clone());
            let _ = cl.tx.try_send(text(json!({ "t": "notice", "level": "info", "msg": format!("{holder} is using the desktop. You are watching: tap Take control to use it.") })));
        }
        Self::notify_control(&c);
        drop(c);
        if moved {
            self.input.release_all();
        }
        eprintln!("{name} joined{}", if busy { " (watching: another device is busy)" } else { "" });
        self.presence_gen.fetch_add(1, Ordering::Relaxed);
        if !self.child {
            self.guard.viewing(true);
        }
        from
    }

    /// Someone is using the device in control right now.
    fn controller_busy(c: &Clients) -> bool {
        c.controller.and_then(|i| c.map.get(&i)).is_some_and(|cl| {
            let last = cl.last_input.load(Ordering::Relaxed);
            last > 0 && uptime_ms().saturating_sub(last) < BUSY_MS
        })
    }

    /// The device in control, if it was used within HANDOFF_MS.
    fn recent_controller(c: &Clients) -> Option<String> {
        let cl = c.controller.and_then(|i| c.map.get(&i))?;
        let last = cl.last_input.load(Ordering::Relaxed);
        (last > 0 && uptime_ms().saturating_sub(last) < HANDOFF_MS).then(|| cl.name.clone())
    }

    /// An app came back to the foreground: like joining, it takes control unless the device in
    /// control is busy. Returns the device it took over from, for a handoff.
    fn resume(&self, id: u64) -> Option<Option<String>> {
        let mut c = self.clients();
        if c.controller == Some(id) || !c.map.contains_key(&id) || Self::controller_busy(&c) {
            return None;
        }
        let me = c.map.get(&id).map(|cl| cl.name.clone());
        let from = Self::recent_controller(&c).filter(|f| Some(f) != me.as_ref());
        c.controller = Some(id);
        Self::notify_control(&c);
        drop(c);
        self.input.release_all();
        Some(from)
    }

    /// Returns true if that was the last client.
    fn leave(&self, id: u64) -> bool {
        let mut c = self.clients();
        c.map.remove(&id);
        if c.controller == Some(id) {
            c.controller = c.map.keys().next_back().copied();
            self.input.release_all();
        }
        Self::notify_control(&c);
        let last = c.map.is_empty();
        drop(c);
        if last {
            self.guard.viewing(false);
        }
        last
    }

    /// The last viewer left: lock the Spark after a few minutes if nobody comes back.
    /// Desktop Doctor's fix: restart the login screen (and with it the desktop). It closes this
    /// server too, so it answers first and restarts a moment later.
    fn restart_desktop(self: &Arc<Self>, why: &str) -> Result<()> {
        if !doctor::helper_installed() {
            bail!("restarting the desktop needs a one-time setup: run ./doctor.sh on in the spark-monitor folder on the Spark");
        }
        eprintln!("desktop doctor: restarting the desktop ({why})");
        self.broadcast(json!({ "t": "doctor", "restarting": true }));
        tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(800)).await;
            if let Ok(Err(e)) = tokio::task::spawn_blocking(doctor::restart_desktop).await {
                eprintln!("desktop doctor: {e:#}");
            }
        });
        Ok(())
    }

    /// Desktop Doctor: watch for GNOME's crash screen; tell the page and the phone, and fix it
    /// by itself after a while unless that is turned off.
    async fn watch_desktop(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let now = tokio::task::spawn_blocking(doctor::crashed).await.unwrap_or(false);
            if now == self.crashed.swap(now, Ordering::Relaxed) {
                continue;
            }
            self.broadcast(json!({ "t": "doctor", "crashed": now }));
            if !now {
                continue;
            }
            eprintln!("desktop doctor: GNOME's crash screen is up");
            self.hub.emit(bus::SystemEvent::DesktopCrashed { at_ms: alerts::now_ms(), crashed: true });
            let auto = self.guard.settings().doctor && doctor::helper_installed();
            let mins = doctor::AUTO_FIX_AFTER.as_secs() / 60;
            let msg = if auto {
                format!("GNOME crashed (\"Oh no! Something has gone wrong\"). It restarts by itself in {mins} minutes, or tap Restart desktop now.")
            } else {
                "GNOME crashed (\"Oh no! Something has gone wrong\"). Tap Restart desktop to bring it back.".to_string()
            };
            let buttons = vec![alerts::Button::Do("Restart desktop", "doctor:restart".into()), alerts::Button::Open];
            if let Err(e) = self.alerts.send_with("The Spark's desktop crashed", &msg, 4, &["warning"], Some(self.port), buttons).await {
                eprintln!("alert not sent: {e:#}");
            }
            if auto {
                let generation = self.crash_gen.fetch_add(1, Ordering::Relaxed) + 1;
                let a = self.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(doctor::AUTO_FIX_AFTER).await;
                    if a.crashed.load(Ordering::Relaxed) && a.crash_gen.load(Ordering::Relaxed) == generation && a.guard.settings().doctor {
                        let _ = a.restart_desktop("nobody fixed the crash");
                    }
                });
            }
        }
    }

    /// Unified departure sequence when the last viewer leaves:
    /// 1) After 10s grace (so reloads don't flicker): restore display/phone mode and wake monitor if needed.
    /// 2) After `lock_after_min` (if enabled): lock the Spark.
    ///
    /// Single `presence_gen` counter guarantees zero racing timers.
    fn schedule_departure(self: &Arc<Self>) {
        if self.child {
            return;
        }
        let s = self.guard.settings();
        let generation = self.presence_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let a = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            if a.presence_gen.load(Ordering::Relaxed) != generation || !a.clients().map.is_empty() {
                return;
            }
            // Restore resolution & phone mode cleanly in one serialized call.
            let a2 = a.clone();
            let _ = tokio::task::spawn_blocking(move || a2.display.restore()).await;
            if a.guard.settings().auto_standby_monitor {
                let a3 = a.clone();
                let _ = tokio::task::spawn_blocking(move || a3.monitor.set_power(true)).await;
            }
            if !s.lock_on_leave {
                return;
            }
            let total_secs = s.lock_after_min.max(1) as u64 * 60;
            let rem = total_secs.saturating_sub(10);
            if rem > 0 {
                tokio::time::sleep(Duration::from_secs(rem)).await;
            }
            if a.presence_gen.load(Ordering::Relaxed) == generation && a.clients().map.is_empty() {
                match tokio::task::spawn_blocking(guard::lock).await {
                    Ok(Ok(())) => {
                        a.hub.set_locked(true);
                        eprintln!("nobody is viewing: the Spark is locked");
                    }
                    Ok(Err(e)) => eprintln!("could not lock: {e:#}"),
                    Err(_) => {}
                }
            }
        });
    }

    fn take_control(&self, id: u64) {
        let mut c = self.clients();
        if c.controller != Some(id) && c.map.contains_key(&id) {
            c.controller = Some(id);
            Self::notify_control(&c);
            drop(c);
            self.input.release_all();
        }
    }

    fn phone_state(&self) -> std::sync::MutexGuard<'_, (Option<u64>, u64)> {
        self.phone.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Apply a phone layout for client `id` and tell everyone.
    async fn set_phone(self: &Arc<Self>, id: u64, p: display::Phone) -> Result<()> {
        {
            let mut st = self.phone_state();
            st.0 = (p != display::Phone::Off).then_some(id);
            st.1 += 1;
        }
        let a = self.clone();
        let r = tokio::task::spawn_blocking(move || a.display.set_phone(p)).await.map_err(anyhow::Error::from).and_then(|r| r);
        self.capture.send(capture::Cmd::CheckGeometry);
        self.broadcast(json!({ "t": "phone", "p": self.display.phone() }));
        r.map(|_| ())
    }

    /// Control moved to `id`: phone mode belongs to the phone that asked for it, so another
    /// viewer taking over gets the normal desktop back.
    fn control_moved(self: &Arc<Self>, id: u64) {
        let owner = self.phone_state().0;
        if let Some(o) = owner
            && o != id
            && self.clients().map.contains_key(&o)
        {
            let a = self.clone();
            tokio::spawn(async move {
                if let Err(e) = a.set_phone(id, display::Phone::Off).await {
                    eprintln!("phone mode: {e:#}");
                }
            });
        }
    }

    /// The phone that turned phone mode on left: undo it unless it comes back within 10 s.
    fn phone_owner_left(self: &Arc<Self>, id: u64) {
        let generation = {
            let mut st = self.phone_state();
            if st.0 != Some(id) {
                return;
            }
            st.0 = None;
            st.1 += 1;
            st.1
        };
        let a = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            if a.phone_state().1 == generation && a.display.phone() != display::Phone::Off {
                let _ = a.set_phone(0, display::Phone::Off).await;
            }
        });
    }

    fn is_controller(&self, id: u64) -> bool {
        self.clients().controller == Some(id)
    }

    fn broadcast(&self, msg: serde_json::Value) {
        let text: axum::extract::ws::Utf8Bytes = msg.to_string().into();
        for cl in self.clients().map.values() {
            let _ = cl.tx.try_send(Message::Text(text.clone()));
        }
    }
}

fn modes_msg(app: &App) -> Option<serde_json::Value> {
    let m = app.display.modes().ok()?;
    let mut v = serde_json::to_value(m).ok()?;
    v["t"] = "modes".into();
    Some(v)
}

fn main() -> Result<()> {
    let args = parse_args()?;
    START.get_or_init(std::time::Instant::now);
    if args.notify_boot {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        return rt.block_on(alerts::notify_boot(args.listen.port(), args.force));
    }
    if args.doctor {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        return rt.block_on(doctor::daemon());
    }
    if args.rotate_token {
        let token = auth::rotate(&token_path()?)?;
        println!("New access token. Every browser and phone has to sign in again with:");
        println!("http://localhost:{}/#token={token}", args.listen.port());
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        if let Some(url) = rt.block_on(tailnet::url(args.listen.port())) {
            println!("{url}/#token={token}");
        }
        println!("Spark Deck's Desktop tab picks the new one up by itself.");
        return Ok(());
    }
    if !args.child {
        detect_display();
    }
    let fixed_token = args.token.is_some();
    let token = load_token(args.token.clone())?;
    if args.print_url {
        let port = args.listen.port();
        println!("http://localhost:{port}/#token={token}");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        if let Some(url) = rt.block_on(tailnet::url(port)) {
            println!("{url}/#token={token}");
        }
        return Ok(());
    }
    let input = input::Input::new().context("cannot open X display for input (is the desktop session running?)")?;
    let capture = capture::Capture::start(args.cfg.clone())?;
    let clipboard = clipboard::Clipboard::start().map_err(|e| eprintln!("clipboard sync off: {e:#}")).ok();

    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    rt.block_on(async move {
        let (stats_tx, _) = watch::channel(String::new());
        let history = stats::History::default();
        let guard = Arc::new(guard::Guard::load());
        let engine = Arc::new(seedreel::Engine::new(guard.clone()));
        let hub = Arc::new(bus::Hub::default());
        tokio::spawn(stats::run(stats_tx.clone(), history.clone(), engine.clone(), hub.clone()));
        let (shutdown, _) = watch::channel(false);
        let app = Arc::new(App {
            auth: auth::Auth::new(token_path()?, token.clone(), fixed_token),
            port: args.listen.port(),
            child: args.child,
            guard: guard.clone(),
            watcher: Arc::new(screenwatch::Watcher::load()),
            phone_screen: Arc::new(phone::PhoneScreen::new()),
            hub: hub.clone(),
            audio: audio::AudioHub::default(),
            presence_gen: AtomicU64::new(0),
            input,
            capture,
            clipboard,
            display: display::Display::default(),
            stats: stats_tx,
            history,
            clients: Mutex::default(),
            next_id: AtomicU64::new(1),
            fail_lock: tokio::sync::Mutex::new(()),
            shutdown,
            tailnet: tailnet::Tailnet::default(),
            alerts: Arc::new(alerts::Alerts::load()),
            phone: Mutex::new((None, 0)),
            crashed: AtomicBool::new(false),
            crash_gen: AtomicU64::new(0),
            monitor: monitor::Monitor::default(),
            seedreel: engine.clone(),
        });
        // A crash or kill -9 may have left the screen rotated or scaled: put it back.
        if !args.child {
            let a = app.clone();
            match tokio::task::spawn_blocking(move || a.display.recover()).await {
                Ok(Ok(true)) => eprintln!("restored the screen settings the previous run had changed"),
                Ok(Err(e)) => eprintln!("could not restore earlier screen settings: {e:#}"),
                _ => {}
            }
            let st = guard.settings();
            let g = st.clone();
            match tokio::task::spawn_blocking(move || guard::apply_memory_guard(&g)).await {
                Ok(Err(e)) => eprintln!("memory guard: {e:#}"),
                _ if st.memory_guard => eprintln!("memory guard: apps and terminals together may use up to {} GB", guard::cap_gb(&st)),
                _ => {}
            }
            // Alert buttons, attachments, and taps carry tickets, never the token.
            let a = app.clone();
            app.alerts.set_mint(Arc::new(move |kind: &str, what: &str| {
                let hours = |h: u64| Duration::from_secs(h * 3600);
                match kind {
                    "login" => a.auth.ticket(auth::Ticket::Login, hours(12)),
                    "watchsnap" => a.auth.ticket(auth::Ticket::WatchSnap(what.to_string()), Duration::from_secs(30 * 60)),
                    _ => a.auth.ticket(auth::Ticket::Action(what.to_string()), hours(12)),
                }
            }));
            tokio::spawn(app.alerts.clone().run(args.listen.port(), engine.clone(), hub.clone()));
            tokio::spawn(app.clone().watch_desktop());
            app.watcher.clone().start(
                app.capture.clone(),
                hub.clone(),
                app.alerts.clone(),
                guard.clone(),
                args.listen.port(),
                tokio::runtime::Handle::current(),
            );
            // Forward key EventBus notifications to connected viewers as live toasts/events.
            let a = app.clone();
            tokio::spawn(async move {
                let mut rx = a.hub.subscribe();
                while let Ok(ev) = rx.recv().await {
                    match ev {
                        bus::SystemEvent::OomKill { name, .. } => {
                            a.broadcast(json!({ "t": "notice", "level": "error", "msg": format!("Out of memory: {name} was killed (pinned in Replay).") }));
                        }
                        bus::SystemEvent::WatchFired { label, mode, .. } => {
                            a.broadcast(json!({ "t": "notice", "level": "good", "msg": format!("Watch triggered: {label} ({mode}).") }));
                        }
                        _ => {}
                    }
                }
            });
            // Lock state for the page's Unlock button (via Hub's cached check); idle phone screen is stopped.
            let a = app.clone();
            tokio::spawn(async move {
                let mut was = None;
                loop {
                    tokio::time::sleep(Duration::from_secs(4)).await;
                    a.phone_screen.idle_check().await;
                    if a.clients().map.is_empty() {
                        was = None;
                        continue;
                    }
                    let h = a.hub.clone();
                    let now = tokio::task::spawn_blocking(move || h.is_locked()).await.unwrap_or(false);
                    if was != Some(now) {
                        was = Some(now);
                        a.broadcast(json!({ "t": "lock", "locked": now }));
                    }
                }
            });
        }

        let static_file = |ctype: &'static str, body: &'static [u8]| {
            get(move || async move { ([(header::CONTENT_TYPE, ctype), (header::CACHE_CONTROL, "no-cache")], body) })
        };
        let router = Router::new()
            .route("/", get(|| async { ([(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")], index_html()) }))
            .route("/phone/", get(|| async { ([(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")], index_html()) }))
            .route("/phone/ws", get(phone_ws_handler))
            .route("/sw.js", static_file("text/javascript", web::SERVICE_WORKER.as_bytes()))
            .route("/icon.svg", static_file("image/svg+xml", web::ICON_SVG.as_bytes()))
            .route("/icon-192.png", get(|| async { ([(header::CONTENT_TYPE, "image/png")], web::icon_png(192)) }))
            .route("/icon-512.png", get(|| async { ([(header::CONTENT_TYPE, "image/png")], web::icon_png(512)) }))
            .route(
                "/manifest.webmanifest",
                get(|| async { ([(header::CONTENT_TYPE, "application/manifest+json")], web::manifest()) }),
            )
            .route("/ws", get(ws_handler))
            .route("/api/shell", get(web::shell_ws))
            .route("/api/windows", get(web::window_list))
            .route("/api/windows/at", get(web::window_at))
            .route("/api/windows/{id}", get(web::window_get))
            .route("/api/events", get(web::events_list))
            .route("/api/procs/stop", post(web::proc_stop))
            .route("/api/watch-snap/{ticket}", get(web::watch_snap))
            // The rescue shell's terminal (xterm.js, MIT): loaded only when a shell is opened.
            .route("/vendor/xterm.mjs", static_file("text/javascript", include_bytes!("../web/vendor/xterm.mjs")))
            .route("/vendor/addon-fit.mjs", static_file("text/javascript", include_bytes!("../web/vendor/addon-fit.mjs")))
            .route("/vendor/xterm.css", static_file("text/css", include_bytes!("../web/vendor/xterm.css")))
            .route("/api/files", get(web::list_files))
            .route("/api/files/music", get(music::stream))
            .route("/api/files/music-info", get(music::info))
            .route("/api/files/download", get(web::download))
            .route("/api/files/upload", post(web::upload).layer(DefaultBodyLimit::disable()))
            .route("/api/screenshot", get(web::screenshot))
            .route("/api/launcher/{os}", get(web::launcher))
            .route("/api/remote", get(web::remote))
            .route("/api/alerts", get(web::alerts_get).put(web::alerts_put))
            .route("/api/alerts/watch", post(web::alerts_watch).delete(web::alerts_unwatch))
            .route("/api/alerts/test", post(web::alerts_test))
            .route("/api/session", post(web::session_new).delete(web::session_end))
            .route("/api/devices", get(web::devices))
            .route("/api/devices/{id}", axum::routing::delete(web::device_revoke))
            .route("/api/viewers/{id}", axum::routing::delete(web::viewer_kick))
            .route("/api/ticket", post(web::ticket))
            .route("/api/act/{ticket}", post(web::act))
            .route("/api/settings", get(web::settings_get).put(web::settings_put).patch(web::settings_put))
            .route("/api/lock", post(web::lock_post))
            .route("/api/doctor/restart", post(web::doctor_restart))
            .route("/api/monitor", get(web::monitor_get).post(web::monitor_switch))
            .route("/api/monitor/brightness", post(web::monitor_brightness))
            .route("/api/monitor/power", post(web::monitor_power))
            .route("/api/open", post(web::open_url))
            .route("/api/clipboard", get(web::clip_history).delete(web::clip_history_clear))
            .route("/api/clipboard/pin", post(web::clip_pin))
            .route("/api/clipboard/pause", post(web::clip_pause))
            .route("/api/clipboard/image", get(web::clip_image_get).post(web::clip_image_set).layer(DefaultBodyLimit::max(clipboard::MAX_CLIP_IMG)))
            .route("/api/phone-status", get(web::phone_status))
            .route("/share", post(web::share_fallback))
            .route("/api/monitor/labels", axum::routing::put(web::monitor_labels))
            .route("/api/watch", get(web::watch_list).post(web::watch_add))
            .route("/api/watch/{id}", axum::routing::delete(web::watch_remove))
            .route("/api/replay", get(web::replay_list).delete(web::replay_clear))
            .route("/api/replay/{t}", get(web::replay_frame))
            .route("/api/snap", post(web::snap))
            .route("/api/thumb", get(web::thumb))
            .route("/api/phone-screen", get(web::phone_screen_get).delete(web::phone_screen_stop))
            // Seedreel's engine (seedreel.rs): its page and API, streamed; uploads up to 64 MB.
            .route("/api/seedreel", get(seedreel::tab))
            .route("/seedreel", get(seedreel::bare))
            .route("/seedreel/", axum::routing::any(seedreel::proxy).layer(DefaultBodyLimit::disable()))
            .route("/seedreel/{*rest}", axum::routing::any(seedreel::proxy).layer(DefaultBodyLimit::disable()))
            .with_state(app.clone());

        let listener = tokio::net::TcpListener::bind(args.listen)
            .await
            .with_context(|| format!("cannot listen on {}", args.listen))?
            // Small messages (cursor, acks, pongs) must not wait for Nagle's algorithm.
            .tap_io(|tcp| {
                let _ = tcp.set_nodelay(true);
            });
        let port = args.listen.port();
        eprintln!(
            "spark-monitor listening on {} (display {})",
            args.listen,
            std::env::var("DISPLAY").unwrap_or_default()
        );
        if args.child {
            // the phone screen's server: quiet
        } else if sys::is_tty(2) {
            eprintln!("Open: http://localhost:{port}/#token={token}");
        } else {
            // Keep the token out of logs (journalctl).
            eprintln!("Token: {} (or run: spark-monitor --print-url)", token_path().map_or("?".into(), |p| p.display().to_string()));
        }
        if args.listen.ip().is_loopback() && !args.child {
            eprintln!("From another computer, tunnel first:  ssh -N -L {port}:localhost:{port} <user>@<this-host>");
        }

        let mut stopping = app.shutdown.subscribe();
        let signal_app = app.clone();
        let serve = axum::serve(listener, router).with_graceful_shutdown(async move {
            wait_for_signal().await;
            eprintln!("shutting down");
            signal_app.shutdown.send_replace(true);
        });
        tokio::select! {
            r = serve => r?,
            // Do not wait forever for slow uploads or stuck connections.
            _ = async {
                let _ = stopping.wait_for(|s| *s).await;
                tokio::time::sleep(Duration::from_secs(3)).await;
            } => {}
        }
        // Give sessions a moment to say goodbye, then leave the desktop as we found it.
        tokio::time::sleep(Duration::from_millis(200)).await;
        app.input.release_all();
        app.phone_screen.stop().await;
        app.guard.viewing(false);
        if !args.child {
            let a = app.clone();
            let _ = tokio::task::spawn_blocking(move || a.display.restore()).await;
            if app.guard.settings().auto_standby_monitor {
                let a2 = app.clone();
                let _ = tokio::task::spawn_blocking(move || a2.monitor.set_power(true)).await;
            }
        }
        Ok(())
    })
}

async fn wait_for_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    headers: axum::http::HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    State(app): State<Arc<App>>,
) -> Response {
    let Some(who) = app.who(&headers, q.get("token").map(String::as_str)).await else {
        return (StatusCode::UNAUTHORIZED, "bad token").into_response();
    };
    let peer = app.peer(&headers).await;
    let ip = tailnet::client_ip(&headers);
    let (name, key_id) = match (&peer, &who) {
        (Some(p), auth::Who::Device { id, .. }) => (p.name.clone(), Some(id.clone())),
        (Some(p), auth::Who::Master) => (p.name.clone(), None),
        (None, auth::Who::Device { id, name }) => (name.clone(), Some(id.clone())),
        (None, auth::Who::Master) => (if app.child { "phone".into() } else { "this computer or an SSH tunnel".into() }, None),
    };
    // A device that has never opened the desktop: tell the phone with an immediate Disconnect & forget button.
    if let Some(p) = &peer
        && !app.child
        && app.auth.first_visit(&p.name)
    {
        let (a, n) = (app.alerts.clone(), p.name.clone());
        let port = app.port;
        tokio::spawn(async move {
            let buttons = vec![
                alerts::Button::Do("Disconnect & forget", format!("kick:{n}")),
                alerts::Button::Open,
            ];
            let _ = a
                .send_with(
                    "New device on the desktop",
                    &format!("{n} opened the Spark's desktop for the first time."),
                    4,
                    &["warning"],
                    Some(port),
                    buttons,
                )
                .await;
        });
    }
    // Input events are tiny; the biggest message is a pasted clipboard.
    let max = clipboard::MAX_CLIP * 2;
    let cache = q.get("cache").and_then(|v| v.parse().ok()).unwrap_or(0);
    let info = Info { cache, name, key_id, ip, relay: peer.and_then(|p| p.relay) };
    ws.max_message_size(max).max_frame_size(max).on_upgrade(move |sock| session(sock, app, info))
}

/// The phone screen (phone.rs): same sign-in, then relayed to its own server.
async fn phone_ws_handler(
    ws: WebSocketUpgrade,
    headers: axum::http::HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    State(app): State<Arc<App>>,
) -> Response {
    if app.who(&headers, q.get("token").map(String::as_str)).await.is_none() {
        return (StatusCode::UNAUTHORIZED, "bad token").into_response();
    }
    let max = clipboard::MAX_CLIP * 2;
    let screen = app.phone_screen.clone();
    ws.max_message_size(max).max_frame_size(max).on_upgrade(move |sock| screen.relay(sock))
}

struct Info {
    /// Tile cache slots the page keeps (`?cache=`).
    cache: usize,
    name: String,
    key_id: Option<String>,
    ip: Option<String>,
    relay: Option<String>,
}

/// Messages from the browser.
#[derive(Deserialize)]
#[serde(tag = "t")]
enum ClientMsg {
    /// Frame drawn; the server may send another.
    #[serde(rename = "ack")]
    Ack,
    /// Pointer moved to absolute screen coordinates.
    #[serde(rename = "m")]
    Move { x: i32, y: i32 },
    /// Mouse button (X numbering: 1 left, 2 middle, 3 right, 8/9 back/forward).
    #[serde(rename = "b")]
    Button { b: u8, d: bool },
    /// Wheel: `n` clicks of X button `b` (4 up, 5 down, 6 left, 7 right).
    #[serde(rename = "w")]
    Wheel { b: u8, n: u8 },
    /// Key by Linux evdev code (layout independent).
    #[serde(rename = "k")]
    Key { c: u16, d: bool },
    /// Release every held key and button (window lost focus).
    #[serde(rename = "ra")]
    ReleaseAll,
    /// Stop or resume the picture (app in the background, or another tab shown).
    #[serde(rename = "pause")]
    Pause { on: bool },
    /// Data saver: half resolution, at most 12 frames a second.
    #[serde(rename = "saver")]
    Saver { on: bool },
    /// Ask for the Spark's clipboard ("Copy from Spark").
    #[serde(rename = "clipget")]
    ClipGet,
    /// Phone mode: off, portrait, landscape or tablet.
    #[serde(rename = "phone")]
    Phone { p: display::Phone },
    /// Type text (phone keyboards, which give characters rather than keys).
    #[serde(rename = "txt")]
    Text { s: String },
    /// Resend the whole screen.
    #[serde(rename = "r")]
    Refresh,
    /// JPEG quality while moving (0 = adapt to the network).
    #[serde(rename = "q")]
    Quality { v: u8 },
    /// H.264 video mode on/off.
    #[serde(rename = "video")]
    Video { on: bool },
    /// Video decoder needs a keyframe.
    #[serde(rename = "kf")]
    KeyFrame,
    /// Latency probe; answered with {"t":"P","i":i} behind any queued frames.
    #[serde(rename = "p")]
    Ping { i: u64 },
    /// Browser clipboard text, to paste on the desktop.
    #[serde(rename = "clip")]
    Clip { text: String },
    /// Become the controlling client.
    #[serde(rename = "take")]
    Take,
    /// Resolution: "native", "auto" (fit w x h device pixels) or "WxH".
    #[serde(rename = "res")]
    Resolution { m: String, w: Option<f64>, h: Option<f64> },
    /// Desktop audio on/off; `opus` false means raw PCM.
    #[serde(rename = "audio")]
    Audio {
        on: bool,
        #[serde(default)]
        opus: bool,
        #[serde(default)]
        kbps: u16,
        source: Option<u32>,
        #[serde(default)]
        private: bool,
    },
    #[serde(rename = "sources")]
    Sources,
    #[serde(rename = "musicOffer")]
    MusicOffer { to: u64, tracks: Vec<String>, index: usize, position: f64, nonce: u64 },
    #[serde(rename = "musicAck")]
    MusicAck { to: u64, nonce: u64 },
    /// The page says what it is ("Android phone", "Mac"), for devices without a tailnet name.
    #[serde(rename = "hello")]
    Hello { name: Option<String> },
    /// Hand control to another viewer.
    #[serde(rename = "give")]
    Give { to: u64 },
    /// Disconnect another viewer.
    #[serde(rename = "kick")]
    Kick { id: u64 },
    /// Unlock the Spark's screen (logind; no password to type on a phone), or lock it.
    #[serde(rename = "unlock")]
    Unlock,
    #[serde(rename = "lock")]
    LockNow,
    /// Phone screen: installed apps, start one, its windows, switch to or close one.
    #[serde(rename = "apps")]
    Apps,
    #[serde(rename = "launch")]
    Launch { id: String },
    #[serde(rename = "wins")]
    Windows,
    #[serde(rename = "win")]
    Win { id: u32, a: String },
    /// The part of the screen the page shows (zoomed in), or no fields for all of it.
    #[serde(rename = "view")]
    View { x: Option<usize>, y: Option<usize>, w: Option<usize>, h: Option<usize> },
}

/// Tell a device that just took over from `from` what was being worked on there.
fn handoff(tx: mpsc::Sender<Message>, from: String) {
    tokio::spawn(async move {
        let (win, pointer) = tokio::task::spawn_blocking(windows::active).await.ok().and_then(Result::ok).unwrap_or((None, None));
        let _ = tx.try_send(text(json!({ "t": "handoff", "from": from, "win": win, "pointer": pointer })));
    });
}

async fn next_clip(rx: &mut Option<broadcast::Receiver<Arc<str>>>) -> Arc<str> {
    let Some(rx) = rx else { return std::future::pending().await };
    loop {
        match rx.recv().await {
            Ok(t) => return t,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return std::future::pending().await,
        }
    }
}

fn text(v: serde_json::Value) -> Message {
    Message::Text(v.to_string().into())
}

async fn session(sock: WebSocket, app: Arc<App>, info: Info) {
    let id = app.next_id.fetch_add(1, Ordering::Relaxed);
    let via = if info.ip.is_some() { " via Tailscale" } else { "" };
    eprintln!("client {id} connected{via}");
    let last_input = Arc::new(AtomicU64::new(0));
    let kick = Arc::new(tokio::sync::Notify::new());
    let (mut sink, mut stream) = sock.split();
    // Frames (capture, video, pongs) / control messages / audio, so one kind cannot starve another.
    let (frame_tx, mut frame_rx) = mpsc::channel::<Message>(64);
    let (misc_tx, mut misc_rx) = mpsc::channel::<Message>(64);
    let (audio_tx, mut audio_rx) = mpsc::channel::<Message>(16);

    let _ = misc_tx.try_send(text(json!({ "t": "hist", "list": app.history.snapshot(), "interval": stats::INTERVAL.as_millis() as u64 })));
    let _ = misc_tx.try_send(text(json!({ "t": "features", "clipboard": app.clipboard.is_some(), "phoneScreen": app.child, "build": build_id() })));
    if !app.child && app.crashed.load(Ordering::Relaxed) {
        let _ = misc_tx.try_send(text(json!({ "t": "doctor", "crashed": true })));
    }
    let _ = misc_tx.try_send(text(json!({ "t": "net", "relay": info.relay })));
    let client = Client {
        tx: misc_tx.clone(),
        name: info.name.clone(),
        since: alerts::now_ms(),
        last_input: last_input.clone(),
        kick: kick.clone(),
        key_id: info.key_id.clone(),
    };
    let handoff_from = app.join(id, client);
    if !app.child && app.guard.settings().auto_standby_monitor && app.clients().map.len() == 1 {
        let a = app.clone();
        tokio::spawn(async move {
            let _ = tokio::task::spawn_blocking(move || a.monitor.set_power(false)).await;
        });
    }
    if !app.child {
        let h = app.hub.clone();
        let locked = tokio::task::spawn_blocking(move || h.is_locked()).await.unwrap_or(false);
        let _ = misc_tx.try_send(text(json!({ "t": "lock", "locked": locked })));
    }
    // How the device reaches the Spark can change (a relay first, direct later): keep it posted.
    let net_task = info.ip.clone().map(|ip| {
        let tx = misc_tx.clone();
        let mut last = info.relay.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let Some(p) = tailnet::peer(&ip).await else { continue };
                if p.relay != last {
                    last = p.relay.clone();
                    if tx.try_send(text(json!({ "t": "net", "relay": p.relay }))).is_err() && tx.is_closed() {
                        break;
                    }
                }
            }
        })
    });
    app.control_moved(id);
    if let Some(from) = handoff_from {
        handoff(misc_tx.clone(), from);
    }
    let _ = misc_tx.try_send(text(json!({ "t": "phone", "p": app.display.phone() })));
    app.capture.send(capture::Cmd::Join { id, out: frame_tx.clone(), cache: info.cache });
    {
        let a = app.clone();
        let tx = misc_tx.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(m) = modes_msg(&a) {
                let _ = tx.try_send(text(m));
            }
        });
    }

    let mut stats_rx = app.stats.subscribe();
    let mut clip_rx = app.clipboard.as_ref().map(|c| c.subscribe());
    let mut route_stop = app.shutdown.subscribe();
    let mut stop = app.shutdown.subscribe();
    let (closing_tx, mut closing_rx) = tokio::sync::oneshot::channel::<()>();
    let writer = tokio::spawn(async move {
        // WebSocket pings: browsers answer them by themselves, even in a background tab, so a
        // missing answer means the connection is dead (see DEAD_AFTER).
        let mut ping = tokio::time::interval(Duration::from_secs(10));
        ping.tick().await;
        loop {
            let msg = tokio::select! {
                biased;
                _ = async { stop.wait_for(|s| *s).await.is_ok() } => {
                    let _ = sink.send(text(json!({ "t": "bye", "msg": "server stopped" }))).await;
                    let _ = sink.close().await;
                    break;
                }
                _ = &mut closing_rx => {
                    let _ = sink.close().await; // completes the close handshake
                    break;
                }
                m = misc_rx.recv() => match m { Some(m) => m, None => break },
                m = frame_rx.recv() => match m { Some(m) => m, None => break },
                m = audio_rx.recv() => match m { Some(m) => m, None => continue },
                r = stats_rx.changed() => {
                    if r.is_err() { break }
                    let s = stats_rx.borrow_and_update().clone();
                    if s.is_empty() { continue }
                    Message::Text(s.into())
                }
                t = next_clip(&mut clip_rx) => text(json!({ "t": "clip", "text": &*t })),
                _ = ping.tick() => Message::Ping(Default::default()),
            };
            if sink.send(msg).await.is_err() {
                break;
            }
        }
    });

    let mut source_request: Option<tokio::task::JoinHandle<()>> = None;
    let mut route: Option<routing::Route> = None;
    let mut audio: Option<tokio::task::JoinHandle<()>> = None;
    let input = &app.input;
    loop {
        let next = tokio::select! {
            r = tokio::time::timeout(DEAD_AFTER, stream.next()) => r,
            _ = route_stop.changed(), if route.is_some() => break,
            _ = kick.notified() => {
                // Let the writer deliver the "bye" first, or the page would just reconnect.
                tokio::time::sleep(Duration::from_millis(300)).await;
                break;
            }
        };
        let msg = match next {
            Ok(Some(Ok(m))) => m,
            Ok(_) => break,
            Err(_) => {
                eprintln!("client {id} stopped answering: dropped");
                break;
            }
        };
        let text_msg = match msg {
            Message::Text(t) => t,
            Message::Close(_) => break,
            _ => continue,
        };
        let Ok(msg) = serde_json::from_str::<ClientMsg>(text_msg.as_str()) else { continue };
        let cap = |cmd| app.capture.send(cmd);
        if matches!(msg, ClientMsg::Move { .. } | ClientMsg::Button { .. } | ClientMsg::Wheel { .. } | ClientMsg::Key { .. } | ClientMsg::Text { .. })
            && app.is_controller(id)
        {
            last_input.store(uptime_ms(), Ordering::Relaxed);
        }
        match msg {
            // Viewing works for everyone.
            ClientMsg::Ack => cap(capture::Cmd::Ack(id)),
            ClientMsg::Refresh => cap(capture::Cmd::Refresh(id)),
            ClientMsg::Quality { v } => cap(capture::Cmd::Quality(id, if v == 0 { 0 } else { v.clamp(10, 100) })),
            ClientMsg::Video { on } => cap(capture::Cmd::Video(id, on)),
            ClientMsg::KeyFrame => cap(capture::Cmd::KeyFrame(id)),
            ClientMsg::Ping { i } => {
                let _ = frame_tx.try_send(text(json!({ "t": "P", "i": i })));
            }
            ClientMsg::Take => {
                app.take_control(id);
                app.control_moved(id);
            }
            ClientMsg::Hello { name } => {
                // Only a better name than "this computer or an SSH tunnel" is taken.
                if let Some(n) = name.filter(|n| !n.is_empty())
                    && info.ip.is_none()
                    && info.key_id.is_none()
                {
                    let mut c = app.clients();
                    if let Some(cl) = c.map.get_mut(&id) {
                        cl.name = n.chars().take(40).collect();
                    }
                    App::notify_control(&c);
                }
            }
            ClientMsg::Apps => {
                let list = if app.child { tokio::task::spawn_blocking(phone::apps).await.unwrap_or_default() } else { Vec::new() };
                let _ = misc_tx.try_send(text(json!({ "t": "apps", "list": list })));
            }
            ClientMsg::Windows => {
                let list = if app.child { tokio::task::spawn_blocking(phone::windows).await.ok().and_then(Result::ok).unwrap_or_default() } else { Vec::new() };
                let _ = misc_tx.try_send(text(json!({ "t": "wins", "list": list })));
            }
            ClientMsg::Pause { on } => {
                cap(capture::Cmd::Pause(id, on));
                // Back from the background: pick up where the other device left off.
                if !on
                    && !app.child
                    && let Some(from) = app.resume(id)
                {
                    app.control_moved(id);
                    if let Some(from) = from {
                        handoff(misc_tx.clone(), from);
                    }
                }
            }
            ClientMsg::View { x, y, w, h } => {
                let v = match (x, y, w, h) {
                    (Some(x), Some(y), Some(w), Some(h)) if w > 0 && h > 0 => Some((x, y, w, h)),
                    _ => None,
                };
                cap(capture::Cmd::View(id, v));
            }
            ClientMsg::Saver { on } => cap(capture::Cmd::Saver(id, on)),
            ClientMsg::ClipGet => {
                let t = app.clipboard.as_ref().and_then(|c| c.current());
                let _ = misc_tx.try_send(text(json!({ "t": "clipget", "text": t.as_deref() })));
            }
            ClientMsg::MusicOffer { to, tracks, index, position, nonce } => {
                if to != id && tracks.len() <= 300 && index < tracks.len() && position.is_finite() && position >= 0.0
                    && tracks.iter().all(|n| web::safe_name(n).as_ref() == Some(n) && music::mime(n).is_some())
                {
                    let clients = app.clients();
                    if let Some(dest) = clients.map.get(&to) {
                        let _ = dest.tx.try_send(text(json!({"t":"musicOffer","from":id,"tracks":tracks,"index":index,"position":position,"nonce":nonce})));
                    }
                }
            }
            ClientMsg::MusicAck { to, nonce } => {
                if let Some(dest) = app.clients().map.get(&to) {
                    let _ = dest.tx.try_send(text(json!({"t":"musicAck","from":id,"nonce":nonce})));
                }
            }
            ClientMsg::Sources => {
                if source_request.as_ref().is_some_and(|h| !h.is_finished()) { continue; }
                let tx = misc_tx.clone();
                source_request = Some(tokio::spawn(async move {
                    let msg = match routing::sources().await {
                        Ok(list) => json!({"t":"sources","list":list}),
                        Err(_) => json!({"t":"sources","error":"Install pactl and check the Pulse audio session."}),
                    };
                    let _ = tx.try_send(text(msg));
                }));
            }
            ClientMsg::Audio { on, opus, kbps, source, private } => {
                if let Some(h) = audio.take() {
                    h.abort(); // drops subscriber; AudioHub stops ffmpeg when last listener leaves
                }
                if route.as_ref().is_some_and(|r| !on || Some(r.stream) != source || r.private != private)
                    && let Some(mut r) = route.take()
                {
                    r.restore().await;
                }
                if on {
                    if let Some(stream) = source && route.is_none() {
                        let result = if app.is_controller(id) {
                            routing::Route::create(stream, private).await
                        } else { Err(anyhow::anyhow!("Take desktop control to route an app")) };
                        match result {
                            Ok(r) => route = Some(r),
                            Err(e) => {
                                let _ = misc_tx.try_send(text(json!({"t":"audio","routeError":e.to_string()})));
                                continue;
                            }
                        }
                    }
                    let hub = route.as_ref().map_or(&app.audio, |r| &r.hub);
                    audio = Some(hub.subscribe(opus, kbps, audio_tx.clone(), misc_tx.clone()));
                }
            }
            // Everything below changes the desktop: controller only.
            // Any viewer may disconnect another one, or lock and unlock the Spark.
            ClientMsg::Kick { id: other } if other != id => {
                app.kick(other);
            }
            ClientMsg::Unlock | ClientMsg::LockNow => {
                let unlock = matches!(msg, ClientMsg::Unlock);
                let r = tokio::task::spawn_blocking(move || if unlock { guard::unlock() } else { guard::lock() }).await;
                if let Ok(Err(e)) = r {
                    let _ = misc_tx.try_send(text(json!({ "t": "notice", "level": "error", "msg": format!("{e:#}") })));
                }
                let locked = tokio::task::spawn_blocking(guard::locked).await.unwrap_or(false);
                app.hub.set_locked(locked);
                app.broadcast(json!({ "t": "lock", "locked": locked }));
                cap(capture::Cmd::Refresh(id));
            }
            _ if !app.is_controller(id) => {}
            ClientMsg::Move { x, y } => input.motion(x, y),
            ClientMsg::Button { b, d } if matches!(b, 1..=3 | 8 | 9) => input.button(b, d),
            ClientMsg::Wheel { b, n } if (4..=7).contains(&b) => {
                for _ in 0..n.min(20) {
                    input.click(b);
                }
            }
            ClientMsg::Key { c, d } if c > 0 && c <= 247 => {
                input.key((c + 8) as u8, d); // X keycode = evdev + 8
                if d {
                    cap(capture::Cmd::Typed(id));
                }
            }
            ClientMsg::ReleaseAll => input.release_all(),
            ClientMsg::Give { to } => {
                app.take_control(to);
                app.control_moved(to);
                let c = app.clients();
                let from = c.map.get(&id).map_or(String::new(), |cl| cl.name.clone());
                if let Some(cl) = c.map.get(&to) {
                    let _ = cl.tx.try_send(text(json!({ "t": "notice", "level": "good", "msg": format!("{from} handed you the desktop.") })));
                }
            }
            ClientMsg::Launch { id: app_id } if app.child => {
                let r = tokio::task::spawn_blocking(move || phone::launch(&app_id)).await;
                let msg = match r {
                    Ok(Ok(name)) => json!({ "t": "notice", "level": "good", "msg": format!("Starting {name}…") }),
                    Ok(Err(e)) => json!({ "t": "notice", "level": "error", "msg": format!("{e:#}") }),
                    Err(_) => json!({ "t": "notice", "level": "error", "msg": "could not start it" }),
                };
                let _ = misc_tx.try_send(text(msg));
            }
            ClientMsg::Win { id: w, a } if app.child => {
                let _ = tokio::task::spawn_blocking(move || phone::window_action(w, &a)).await;
                tokio::time::sleep(Duration::from_millis(150)).await;
                let list = tokio::task::spawn_blocking(phone::windows).await.ok().and_then(Result::ok).unwrap_or_default();
                let _ = misc_tx.try_send(text(json!({ "t": "wins", "list": list })));
            }
            ClientMsg::Phone { .. } | ClientMsg::Resolution { .. } if app.child => {}
            ClientMsg::Phone { p } => {
                if let Err(e) = app.set_phone(id, p).await {
                    let _ = misc_tx.try_send(text(json!({ "t": "notice", "level": "error", "msg": format!("Phone mode: {e:#}") })));
                }
            }
            ClientMsg::Text { s } => {
                // Typing may change the keyboard map briefly, so it runs off the async threads;
                // waiting for it keeps the order with the keys that follow.
                let a = app.clone();
                let s: String = s.chars().take(10_000).collect();
                cap(capture::Cmd::Typed(id));
                if let Ok(Err(e)) = tokio::task::spawn_blocking(move || a.input.type_text(&s)).await {
                    eprintln!("typing failed: {e:#}");
                }
            }
            ClientMsg::Clip { text } => {
                // Wait until the desktop has it, so a paste key that follows gets the new text.
                if let Some(cb) = &app.clipboard
                    && text.len() <= clipboard::MAX_CLIP
                {
                    let from = app.clients().map.get(&id).map_or_else(|| "a browser".to_string(), |c| c.name.clone());
                    cb.set(text, &from).await;
                }
            }
            ClientMsg::Resolution { m, w, h } => {
                let a = app.clone();
                let tx = misc_tx.clone();
                tokio::spawn(async move {
                    let a2 = a.clone();
                    let r = tokio::task::spawn_blocking(move || -> Result<bool> {
                        match m.as_str() {
                            "native" => a2.display.restore(),
                            "auto" => {
                                let modes = a2.display.modes()?;
                                let (w, h) = (w.unwrap_or(0.0), h.unwrap_or(0.0));
                                match display::best_fit(&modes.list, w, h) {
                                    Some(best) if modes.original.is_some() || best != modes.current => a2.display.set(&best),
                                    _ => Ok(false),
                                }
                            }
                            mode => a2.display.set(mode),
                        }
                    })
                    .await;
                    match r {
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => {
                            let _ = tx.try_send(text(json!({ "t": "notice", "level": "error", "msg": format!("{e:#}") })));
                        }
                        Err(_) => {}
                    }
                    a.capture.send(capture::Cmd::CheckGeometry);
                    let a3 = a.clone();
                    if let Ok(Some(m)) = tokio::task::spawn_blocking(move || modes_msg(&a3)).await {
                        a.broadcast(m);
                    }
                });
            }
            _ => {}
        }
        input.flush();
    }

    if let Some(h) = audio.take() {
        h.abort();
    }
    if let Some(mut r) = route { r.restore().await; }
    app.capture.send(capture::Cmd::Leave(id));
    if let Some(t) = net_task {
        t.abort();
    }
    let last = app.leave(id);
    if !last {
        app.phone_owner_left(id);
    } else {
        app.schedule_departure();
    }
    drop(misc_tx);
    let _ = closing_tx.send(());
    let abort = writer.abort_handle();
    if tokio::time::timeout(Duration::from_secs(1), writer).await.is_err() {
        abort.abort();
    }
    eprintln!("client {id} disconnected");
}
