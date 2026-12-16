//! spark-monitor: a tiny remote desktop + system monitor for an X11 Linux box.
//!
//! The server captures the X screen, streams changed regions as JPEG (or
//! H.264 video) over a WebSocket, and injects mouse/keyboard input with XTEST.
//! The client is a single web page embedded in the binary, so any browser
//! (macOS, Windows) can connect without installing anything.

mod alerts;
mod audio;
mod capture;
mod clipboard;
mod display;
mod input;
mod stats;
mod sys;
mod tailnet;
mod video;
mod web;

use std::{
    collections::{BTreeMap, HashMap},
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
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
  --notify-boot      Send the back-online phone alert, then exit (run at boot)
  -h, --help         Show this help
";

struct Args {
    listen: SocketAddr,
    cfg: capture::Config,
    token: Option<String>,
    print_url: bool,
    notify_boot: bool,
}

fn parse_args() -> Result<Args> {
    let mut args = Args {
        listen: "127.0.0.1:7070".parse()?,
        cfg: capture::Config { fps: 30, quality: 70, hq_quality: 90, poll: false, no_scroll: false },
        token: None,
        print_url: false,
        notify_boot: false,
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

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Default)]
struct Clients {
    /// Each client's channel for control messages.
    map: BTreeMap<u64, mpsc::Sender<Message>>,
    /// The client whose mouse and keyboard reach the desktop.
    controller: Option<u64>,
}

pub struct App {
    token: String,
    port: u16,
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
}

impl App {
    /// The token must match, and a request that came through `tailscale serve` must come
    /// from the owner's own Tailscale account.
    pub async fn check_access(&self, headers: &axum::http::HeaderMap, given: Option<&str>) -> bool {
        if given.is_some_and(|t| ct_eq(t, &self.token)) && self.tailnet.allowed(headers).await {
            return true;
        }
        let _guard = self.fail_lock.lock().await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        false
    }

    fn clients(&self) -> std::sync::MutexGuard<'_, Clients> {
        self.clients.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn notify_control(c: &Clients) {
        for (id, tx) in &c.map {
            let msg = json!({ "t": "ctl", "control": c.controller == Some(*id), "viewers": c.map.len() });
            let _ = tx.try_send(Message::Text(msg.to_string().into()));
        }
    }

    /// The newest client takes control: it is where the user just sat down.
    fn join(&self, id: u64, tx: mpsc::Sender<Message>) {
        let mut c = self.clients();
        c.map.insert(id, tx);
        let moved = c.controller.is_some();
        c.controller = Some(id);
        Self::notify_control(&c);
        drop(c);
        if moved {
            self.input.release_all();
        }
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
        c.map.is_empty()
    }

    fn take_control(&self, id: u64) {
        let mut c = self.clients();
        if c.controller != Some(id) {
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
        for tx in self.clients().map.values() {
            let _ = tx.try_send(Message::Text(text.clone()));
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
    if args.notify_boot {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        return rt.block_on(alerts::notify_boot(args.listen.port()));
    }
    detect_display();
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
        tokio::spawn(stats::run(stats_tx.clone(), history.clone()));
        let (shutdown, _) = watch::channel(false);
        let app = Arc::new(App {
            token: token.clone(),
            port: args.listen.port(),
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
        });
        // A crash or kill -9 may have left the screen rotated or scaled: put it back.
        {
            let a = app.clone();
            match tokio::task::spawn_blocking(move || a.display.recover()).await {
                Ok(Ok(true)) => eprintln!("restored the screen settings the previous run had changed"),
                Ok(Err(e)) => eprintln!("could not restore earlier screen settings: {e:#}"),
                _ => {}
            }
        }
        tokio::spawn(app.alerts.clone().run(args.listen.port()));

        let static_file = |ctype: &'static str, body: &'static [u8]| {
            get(move || async move { ([(header::CONTENT_TYPE, ctype), (header::CACHE_CONTROL, "no-cache")], body) })
        };
        let router = Router::new()
            .route("/", static_file("text/html; charset=utf-8", INDEX_HTML.as_bytes()))
            .route("/sw.js", static_file("text/javascript", web::SERVICE_WORKER.as_bytes()))
            .route("/icon.svg", static_file("image/svg+xml", web::ICON_SVG.as_bytes()))
            .route("/icon-192.png", get(|| async { ([(header::CONTENT_TYPE, "image/png")], web::icon_png(192)) }))
            .route("/icon-512.png", get(|| async { ([(header::CONTENT_TYPE, "image/png")], web::icon_png(512)) }))
            .route(
                "/manifest.webmanifest",
                get(|| async { ([(header::CONTENT_TYPE, "application/manifest+json")], web::manifest()) }),
            )
            .route("/ws", get(ws_handler))
            .route("/api/files", get(web::list_files))
            .route("/api/files/download", get(web::download))
            .route("/api/files/upload", post(web::upload).layer(DefaultBodyLimit::disable()))
            .route("/api/screenshot", get(web::screenshot))
            .route("/api/launcher/{os}", get(web::launcher))
            .route("/api/remote", get(web::remote))
            .route("/api/alerts", get(web::alerts_get).put(web::alerts_put))
            .route("/api/alerts/watch", post(web::alerts_watch).delete(web::alerts_unwatch))
            .route("/api/alerts/test", post(web::alerts_test))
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
        if sys::is_tty(2) {
            eprintln!("Open: http://localhost:{port}/#token={token}");
        } else {
            // Keep the token out of logs (journalctl).
            eprintln!("Token: {} (or run: spark-monitor --print-url)", token_path().map_or("?".into(), |p| p.display().to_string()));
        }
        if args.listen.ip().is_loopback() {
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
        let a = app.clone();
        let _ = tokio::task::spawn_blocking(move || a.display.restore()).await;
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
    if !app.check_access(&headers, q.get("token").map(String::as_str)).await {
        return (StatusCode::UNAUTHORIZED, "bad token").into_response();
    }
    let via = if tailnet::proxied(&headers) { " via Tailscale" } else { "" };
    // Input events are tiny; the biggest message is a pasted clipboard.
    let max = clipboard::MAX_CLIP * 2;
    ws.max_message_size(max).max_frame_size(max).on_upgrade(move |sock| session(sock, app, via))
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
    Audio { on: bool, opus: bool },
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

async fn session(sock: WebSocket, app: Arc<App>, via: &'static str) {
    let id = app.next_id.fetch_add(1, Ordering::Relaxed);
    eprintln!("client {id} connected{via}");
    let (mut sink, mut stream) = sock.split();
    // Frames (capture, video, pongs) / control messages / audio, so one kind cannot starve another.
    let (frame_tx, mut frame_rx) = mpsc::channel::<Message>(64);
    let (misc_tx, mut misc_rx) = mpsc::channel::<Message>(64);
    let (audio_tx, mut audio_rx) = mpsc::channel::<Message>(16);

    let _ = misc_tx.try_send(text(json!({ "t": "hist", "list": app.history.snapshot(), "interval": stats::INTERVAL.as_millis() as u64 })));
    let _ = misc_tx.try_send(text(json!({ "t": "features", "clipboard": app.clipboard.is_some() })));
    app.join(id, misc_tx.clone());
    app.control_moved(id);
    let _ = misc_tx.try_send(text(json!({ "t": "phone", "p": app.display.phone() })));
    app.capture.send(capture::Cmd::Join { id, out: frame_tx.clone() });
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
    let mut stop = app.shutdown.subscribe();
    let (closing_tx, mut closing_rx) = tokio::sync::oneshot::channel::<()>();
    let writer = tokio::spawn(async move {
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
            };
            if sink.send(msg).await.is_err() {
                break;
            }
        }
    });

    let mut audio: Option<tokio::task::JoinHandle<()>> = None;
    let input = &app.input;
    while let Some(Ok(msg)) = stream.next().await {
        let text_msg = match msg {
            Message::Text(t) => t,
            Message::Close(_) => break,
            _ => continue,
        };
        let Ok(msg) = serde_json::from_str::<ClientMsg>(text_msg.as_str()) else { continue };
        let cap = |cmd| app.capture.send(cmd);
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
            ClientMsg::Pause { on } => cap(capture::Cmd::Pause(id, on)),
            ClientMsg::Saver { on } => cap(capture::Cmd::Saver(id, on)),
            ClientMsg::ClipGet => {
                let t = app.clipboard.as_ref().and_then(|c| c.current());
                let _ = misc_tx.try_send(text(json!({ "t": "clipget", "text": t.as_deref() })));
            }
            ClientMsg::Audio { on, opus } => {
                if let Some(h) = audio.take() {
                    h.abort(); // drops ffmpeg, which kills it
                }
                if on {
                    let (atx, mtx) = (audio_tx.clone(), misc_tx.clone());
                    audio = Some(tokio::spawn(async move {
                        if let Err(e) = audio::stream(atx, opus).await {
                            eprintln!("audio: {e:#}");
                            let _ = mtx.try_send(text(json!({ "t": "audio", "error": format!("{e:#}") })));
                        }
                    }));
                }
            }
            // Everything below changes the desktop: controller only.
            _ if !app.is_controller(id) => {}
            ClientMsg::Move { x, y } => input.motion(x, y),
            ClientMsg::Button { b, d } if matches!(b, 1..=3 | 8 | 9) => input.button(b, d),
            ClientMsg::Wheel { b, n } if (4..=7).contains(&b) => {
                for _ in 0..n.min(20) {
                    input.click(b);
                }
            }
            ClientMsg::Key { c, d } if c > 0 && c <= 247 => input.key((c + 8) as u8, d), // X keycode = evdev + 8
            ClientMsg::ReleaseAll => input.release_all(),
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
                if let Ok(Err(e)) = tokio::task::spawn_blocking(move || a.input.type_text(&s)).await {
                    eprintln!("typing failed: {e:#}");
                }
            }
            ClientMsg::Clip { text } => {
                // Wait until the desktop has it, so a paste key that follows gets the new text.
                if let Some(cb) = &app.clipboard
                    && text.len() <= clipboard::MAX_CLIP
                {
                    cb.set(text).await;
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
    app.capture.send(capture::Cmd::Leave(id));
    let last = app.leave(id);
    app.phone_owner_left(id);
    drop(misc_tx);
    let _ = closing_tx.send(());
    let abort = writer.abort_handle();
    if tokio::time::timeout(Duration::from_secs(1), writer).await.is_err() {
        abort.abort();
    }
    eprintln!("client {id} disconnected");

    // Put the resolution back once nobody has been watching for a while
    // (not at once: a page reload reconnects within a second).
    if last {
        let a = app.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            if a.clients().map.is_empty() {
                let a2 = a.clone();
                let _ = tokio::task::spawn_blocking(move || a2.display.restore()).await;
            }
        });
    }
}
