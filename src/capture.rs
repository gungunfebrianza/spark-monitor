//! Screen capture, shared by every connected client.
//!
//! One thread owns an X connection. XDamage reports which areas changed;
//! only those areas are copied out of the X server (MIT-SHM) into `frame`, a
//! full-screen copy of the desktop. Each client then gets what it is missing:
//!
//! * JPEG mode: the frame is diffed against what that client shows, in 64x64
//!   tiles. Scrolling is detected and sent as "copy these pixels" instead of
//!   new images. Changed tiles go out as JPEG at the client's quality (adapted
//!   to its network when on Auto); tiles that then stay still are re-sent once
//!   at high quality (4:4:4) so text ends up crisp.
//! * Video mode: the whole frame is fed to a hardware H.264 encoder.
//!
//! Flow control: each client has a few unacknowledged frames at most, so a
//! slow network gets fewer, larger updates instead of a growing queue. A
//! client that is behind does not hold up the others.
//!
//! The thread sleeps in poll(2) on the X socket and an eventfd, so it reacts
//! to damage and acks at once and uses no CPU while nothing happens. If it
//! fails or panics, it reports the error to the clients and starts again.

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        mpsc::{self, Receiver, RecvTimeoutError, TryRecvError},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use axum::extract::ws::Message;
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use rayon::prelude::*;
use tokio::sync::mpsc::{Sender, error::TrySendError};
use x11rb::{
    connection::Connection,
    protocol::{
        Event,
        damage::{self, ConnectionExt as _},
        shm::{self, ConnectionExt as _},
        xfixes::{self, ConnectionExt as _},
        xproto::{ConnectionExt as _, ImageFormat, ImageOrder, Window},
    },
    rust_connection::RustConnection,
};

use crate::{sys, video};

const TILE: usize = 64;
const MAX_IN_FLIGHT: usize = 2;
const MAX_IN_FLIGHT_VIDEO: usize = 3;
const REFINE_AFTER: Duration = Duration::from_millis(300);
/// Even with XDamage, grab everything now and then in case some drawing went unreported.
const SAFETY_GRAB: Duration = Duration::from_secs(2);
const GEOMETRY_CHECK: Duration = Duration::from_secs(2);
/// Above this share of damaged tiles, one full-screen grab is cheaper than many small ones.
const FULL_GRAB_SHARE: f64 = 0.4;
/// Try scroll detection only when at least this many tiles changed.
const SCROLL_MIN_TILES: usize = 12;
/// Diff in parallel only above this many tiles.
const PAR_TILES: usize = 64;
/// After motion stops in video mode, re-send the frame this many times so the encoder sharpens it.
const VIDEO_REPEATS: u8 = 3;
const VIDEO_REPEAT_GAP: Duration = Duration::from_millis(150);
/// Data saver: at most this many frames a second, at half resolution.
const SAVER_GAP: Duration = Duration::from_millis(1000 / 12);

const MSG_FRAME: u8 = 1;
const MSG_CURSOR: u8 = 2;

/// Quality value meaning "adapt to the network".
pub const AUTO_QUALITY: u8 = 0;

#[derive(Clone)]
pub struct Config {
    pub fps: u32,
    pub quality: u8,
    pub hq_quality: u8,
    pub poll: bool,
    /// Disable scroll detection (benchmarks).
    pub no_scroll: bool,
}

pub enum Cmd {
    Join { id: u64, out: Sender<Message> },
    Leave(u64),
    /// The client drew a frame.
    Ack(u64),
    /// Resend the whole screen.
    Refresh(u64),
    /// JPEG quality while moving, or AUTO_QUALITY.
    Quality(u64, u8),
    /// Switch H.264 video mode on or off.
    Video(u64, bool),
    /// The client's video decoder needs a fresh keyframe.
    KeyFrame(u64),
    /// The resolution may have just changed.
    CheckGeometry,
    /// Stop sending (app in the background, or another tab shown); resuming sends everything.
    Pause(u64, bool),
    /// Data saver: half resolution, at most 12 frames a second.
    Saver(u64, bool),
}

/// Handle to the capture thread.
#[derive(Clone)]
pub struct Capture {
    tx: mpsc::Sender<Cmd>,
    waker: Arc<sys::Waker>,
}

impl Capture {
    pub fn start(cfg: Config) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let waker = Arc::new(sys::Waker::new()?);
        let w = waker.clone();
        std::thread::Builder::new().name("capture".into()).spawn(move || service(cfg, rx, w))?;
        Ok(Self { tx, waker })
    }

    pub fn send(&self, cmd: Cmd) {
        if self.tx.send(cmd).is_ok() {
            self.waker.wake();
        }
    }
}

fn text(v: serde_json::Value) -> Message {
    Message::Text(v.to_string().into())
}

/// Runs capture, restarting it after errors and panics. Returns once every
/// `Capture` handle is gone.
fn service(cfg: Config, rx: Receiver<Cmd>, waker: Arc<sys::Waker>) {
    let mut clients: Vec<Client> = Vec::new();
    let mut last_error = String::new();
    loop {
        let result = catch_unwind(AssertUnwindSafe(|| run(&cfg, &rx, &waker, &mut clients)));
        let msg = match result {
            Ok(Ok(())) => return,
            Ok(Err(e)) => format!("{e:#}"),
            Err(p) => format!("capture crashed: {}", sys::panic_message(&*p)),
        };
        if msg != last_error {
            eprintln!("capture: {msg} (retrying every 2s)");
            last_error = msg.clone();
        }
        for c in &mut clients {
            c.reset();
            c.send(text(serde_json::json!({ "t": "error", "msg": msg })));
        }
        // Wait before retrying, but keep the client list up to date.
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(cmd) => {
                    handle_cmd(cmd, &mut clients, &cfg);
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        waker.drain();
    }
}

/// Returns true if the geometry should be re-checked now.
fn handle_cmd(cmd: Cmd, clients: &mut Vec<Client>, cfg: &Config) -> bool {
    let find = |clients: &mut Vec<Client>, id: u64| clients.iter_mut().position(|c| c.id == id);
    match cmd {
        Cmd::Join { id, out } => clients.push(Client::new(id, out, cfg)),
        Cmd::Leave(id) => clients.retain(|c| c.id != id),
        Cmd::CheckGeometry => return true,
        Cmd::Ack(id) => {
            if let Some(i) = find(clients, id) {
                clients[i].on_ack();
            }
        }
        Cmd::Refresh(id) => {
            if let Some(i) = find(clients, id) {
                let c = &mut clients[i];
                c.force = true;
                c.video = None; // a fresh encoder starts with a keyframe
            }
        }
        Cmd::Quality(id, q) => {
            if let Some(i) = find(clients, id) {
                let c = &mut clients[i];
                c.quality = q;
                if q == AUTO_QUALITY {
                    c.auto_q = cfg.quality;
                    c.send_quality();
                }
            }
        }
        Cmd::Video(id, on) => {
            if let Some(i) = find(clients, id) {
                let c = &mut clients[i];
                if c.video_wanted != on {
                    c.video_wanted = on;
                    c.rtt_ms = 0.0;
                    c.video = None;
                    c.in_flight = 0;
                    c.sent_at.clear();
                    c.force = true;
                }
            }
        }
        Cmd::KeyFrame(id) => {
            if let Some(i) = find(clients, id) {
                let c = &mut clients[i];
                c.video = None;
                c.in_flight = 0;
                c.sent_at.clear();
                c.force = true;
            }
        }
        Cmd::Pause(id, on) => {
            if let Some(i) = find(clients, id) {
                let c = &mut clients[i];
                if c.paused != on {
                    c.paused = on;
                    // Paused: drop the encoder and buffers. Resumed: start over with a full frame.
                    c.reset();
                }
            }
        }
        Cmd::Saver(id, on) => {
            if let Some(i) = find(clients, id) {
                let c = &mut clients[i];
                if c.saver != on {
                    c.saver = on;
                    c.video = None;
                    c.in_flight = 0;
                    c.sent_at.clear();
                    // Everything the client has is at the other resolution now.
                    c.lossy.iter_mut().for_each(|t| *t = None);
                    c.force = true;
                }
            }
        }
    }
    false
}

/// Screen size in pixels and tiles.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Geom {
    w: usize,
    h: usize,
    cols: usize,
    rows: usize,
}

impl Geom {
    fn new(w: usize, h: usize) -> Self {
        Self { w, h, cols: w.div_ceil(TILE), rows: h.div_ceil(TILE) }
    }
    fn stride(&self) -> usize {
        self.w * 4
    }
    fn bytes(&self) -> usize {
        self.stride() * self.h
    }
    fn tiles(&self) -> usize {
        self.cols * self.rows
    }
    /// Pixel rectangle (x, y, w, h) of tile `t`.
    fn tile(&self, t: usize) -> (usize, usize, usize, usize) {
        let (tx, ty) = (t % self.cols, t / self.cols);
        let (x, y) = (tx * TILE, ty * TILE);
        (x, y, TILE.min(self.w - x), TILE.min(self.h - y))
    }
}

/// Per-client state.
struct Client {
    id: u64,
    out: Sender<Message>,
    /// Fixed JPEG quality, or AUTO_QUALITY.
    quality: u8,
    /// Current quality chosen by the adaptive controller.
    auto_q: u8,
    video_wanted: bool,
    video: Option<video::Encoder>,
    in_flight: usize,
    sent_at: VecDeque<Instant>,
    rtt_ms: f64,
    last_adjust: Instant,
    /// Pixels the client currently shows (BGRX), same layout as `frame`.
    shown: Vec<u8>,
    /// Per tile: when it was last sent at low quality (None = sent sharp).
    lossy: Vec<Option<Instant>>,
    /// Per tile: may have changed since this client was last updated.
    pending: Vec<bool>,
    next_refine: Option<Instant>,
    video_repeat: Option<(Instant, u8)>,
    geom: Option<Geom>,
    force: bool,
    need_init: bool,
    need_cursor: bool,
    dead: bool,
    paused: bool,
    saver: bool,
    last_frame: Option<Instant>,
}

impl Client {
    fn new(id: u64, out: Sender<Message>, cfg: &Config) -> Self {
        let mut c = Self {
            id,
            out,
            quality: AUTO_QUALITY,
            auto_q: cfg.quality,
            video_wanted: false,
            video: None,
            in_flight: 0,
            sent_at: VecDeque::new(),
            rtt_ms: 0.0,
            last_adjust: Instant::now(),
            shown: Vec::new(),
            lossy: Vec::new(),
            pending: Vec::new(),
            next_refine: None,
            video_repeat: None,
            geom: None,
            force: true,
            need_init: true,
            need_cursor: true,
            dead: false,
            paused: false,
            saver: false,
            last_frame: None,
        };
        c.send_quality();
        c
    }

    /// Forget everything the client has; it gets a full update next.
    fn reset(&mut self) {
        self.video = None;
        self.in_flight = 0;
        self.sent_at.clear();
        self.geom = None;
        self.shown = Vec::new();
        self.lossy = Vec::new();
        self.pending = Vec::new();
        self.next_refine = None;
        self.video_repeat = None;
        self.force = true;
        self.need_init = true;
        self.need_cursor = true;
    }

    fn ensure_geom(&mut self, g: Geom) {
        if self.geom != Some(g) {
            self.reset();
            self.geom = Some(g);
            self.shown = vec![0; g.bytes()];
            self.lossy = vec![None; g.tiles()];
            self.pending = vec![true; g.tiles()];
        }
    }

    /// Queue a message without ever blocking the capture thread.
    fn send(&mut self, msg: Message) -> bool {
        match self.out.try_send(msg) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                // Way behind: what it has is unknown now, so start over.
                self.force = true;
                false
            }
            Err(TrySendError::Closed(_)) => {
                self.dead = true;
                false
            }
        }
    }

    fn send_quality(&mut self) {
        let msg = serde_json::json!({ "t": "q", "auto": self.quality == AUTO_QUALITY, "v": self.q() });
        self.send(text(msg));
    }

    fn ready(&self) -> bool {
        let max = if self.video_wanted { MAX_IN_FLIGHT_VIDEO } else { MAX_IN_FLIGHT };
        self.in_flight < max && !self.dead && !self.paused
    }

    /// Data saver: when the next frame may go out (None = now).
    fn next_allowed(&self) -> Option<Instant> {
        if !self.saver {
            return None;
        }
        self.last_frame.map(|t| t + SAVER_GAP)
    }

    fn can_send(&self, now: Instant) -> bool {
        self.ready() && self.next_allowed().is_none_or(|t| now >= t)
    }

    fn q(&self) -> u8 {
        if self.quality == AUTO_QUALITY { self.auto_q } else { self.quality }
    }

    fn on_ack(&mut self) {
        self.in_flight = self.in_flight.saturating_sub(1);
        let Some(t) = self.sent_at.pop_front() else { return };
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        self.rtt_ms = if self.rtt_ms == 0.0 { ms } else { 0.8 * self.rtt_ms + 0.2 * ms };
        if self.quality != AUTO_QUALITY || self.video_wanted || self.last_adjust.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last_adjust = Instant::now();
        // Time from sending a frame to the client having drawn it, smoothed.
        let q = self.auto_q;
        let new = match self.rtt_ms {
            r if r > 250.0 => q.saturating_sub(10).max(30),
            r if r > 120.0 => q.saturating_sub(5).max(40),
            r if r < 50.0 => (q + 5).min(80),
            _ => q,
        };
        if new != q {
            self.auto_q = new;
            self.send_quality();
        }
    }
}

/// A shared-memory segment the X server writes screenshots into.
struct Shm<'c> {
    conn: &'c RustConnection,
    ptr: *mut u8,
    len: usize,
    seg: shm::Seg,
}

impl<'c> Shm<'c> {
    fn new(conn: &'c RustConnection, len: usize) -> Result<Self> {
        // SAFETY: plain libc calls; every result is checked.
        unsafe {
            let fd = libc::memfd_create(c"spark-monitor".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                bail!("memfd_create failed: {}", std::io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            if libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) != 0 {
                bail!("ftruncate failed: {}", std::io::Error::last_os_error());
            }
            let ptr = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            );
            if ptr == libc::MAP_FAILED {
                bail!("mmap failed: {}", std::io::Error::last_os_error());
            }
            // From here on, Drop unmaps (and detaches once attached).
            let mut shm = Shm { conn, ptr: ptr.cast(), len, seg: x11rb::NONE };
            let seg = conn.generate_id()?;
            conn.shm_attach_fd(seg, fd, false)?.check().context("MIT-SHM attach failed")?;
            shm.seg = seg;
            Ok(shm)
        }
    }

    fn data(&self) -> &[u8] {
        // SAFETY: the mapping lives as long as self; the X server only writes
        // into it while we wait for a GetImage reply.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for Shm<'_> {
    fn drop(&mut self) {
        if self.seg != x11rb::NONE {
            // Tell the X server to let go of the segment too, or it keeps it
            // (and its memory) until our connection closes.
            let _ = self.conn.shm_detach(self.seg);
            let _ = self.conn.flush();
        }
        // SAFETY: ptr/len came from a successful mmap.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

/// A pixel rectangle to grab.
#[derive(Clone, Copy)]
struct PixBox {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

/// Grabs screen areas into `frame`.
struct Grabber<'c> {
    conn: &'c RustConnection,
    root: Window,
    region: xfixes::Region,
    damage: Option<damage::Damage>,
    geom: Option<Geom>,
    frame: Vec<u8>,
    shm: Option<Shm<'c>>,
}

impl<'c> Grabber<'c> {
    /// Returns true if the screen size changed (or buffers were just made).
    fn check_geometry(&mut self) -> Result<bool> {
        let g = self.conn.get_geometry(self.root)?.reply()?;
        let geom = Geom::new(g.width as usize, g.height as usize);
        if self.geom == Some(geom) && self.shm.is_some() {
            return Ok(false);
        }
        self.shm = None; // detach the old segment before making a new one
        self.frame = Vec::new();
        self.shm = Some(Shm::new(self.conn, geom.bytes())?);
        self.frame = vec![0; geom.bytes()];
        self.geom = Some(geom);
        Ok(true)
    }

    /// Nobody is watching: stop damage reports and free the buffers.
    fn idle(&mut self) -> Result<()> {
        if let Some(d) = self.damage.take() {
            self.conn.damage_destroy(d)?;
        }
        self.shm = None;
        self.frame = Vec::new();
        self.geom = None;
        Ok(())
    }

    fn start_damage(&mut self) -> Result<()> {
        if self.damage.is_none() {
            let id = self.conn.generate_id()?;
            self.conn.damage_create(id, self.root, damage::ReportLevel::NON_EMPTY)?;
            self.damage = Some(id);
        }
        Ok(())
    }

    fn grab_full(&mut self) -> Result<Vec<bool>> {
        let g = self.geom.context("no geometry")?;
        if let Some(d) = self.damage {
            // Reset before grabbing so changes during the grab are reported again.
            self.conn.damage_subtract(d, x11rb::NONE, x11rb::NONE)?;
        }
        self.grab_boxes(&[PixBox { x: 0, y: 0, w: g.w, h: g.h }])?;
        Ok(vec![true; g.tiles()])
    }

    /// Grab only what XDamage reported. Returns the tiles that were touched.
    fn grab_damaged(&mut self) -> Result<Vec<bool>> {
        let g = self.geom.context("no geometry")?;
        let d = self.damage.context("no damage object")?;
        self.conn.damage_subtract(d, x11rb::NONE, self.region)?;
        let region = self.conn.xfixes_fetch_region(self.region)?.reply()?;
        let mut mask = vec![false; g.tiles()];
        for r in &region.rectangles {
            let x0 = (r.x.max(0) as usize).min(g.w);
            let y0 = (r.y.max(0) as usize).min(g.h);
            let x1 = ((r.x as i64 + r.width as i64).max(0) as usize).min(g.w);
            let y1 = ((r.y as i64 + r.height as i64).max(0) as usize).min(g.h);
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            for ty in y0 / TILE..y1.div_ceil(TILE) {
                for tx in x0 / TILE..x1.div_ceil(TILE) {
                    mask[ty * g.cols + tx] = true;
                }
            }
        }
        let n = mask.iter().filter(|&&m| m).count();
        if n == 0 {
            return Ok(mask);
        }
        if n as f64 > FULL_GRAB_SHARE * g.tiles() as f64 {
            self.grab_boxes(&[PixBox { x: 0, y: 0, w: g.w, h: g.h }])?;
        } else {
            self.grab_boxes(&merge_tiles(&mask, g))?;
        }
        Ok(mask)
    }

    /// Ask for all boxes at once (one round trip), then copy them into `frame`.
    fn grab_boxes(&mut self, boxes: &[PixBox]) -> Result<()> {
        let g = self.geom.context("no geometry")?;
        let shm = self.shm.as_ref().context("no shm")?;
        let mut cookies = Vec::with_capacity(boxes.len());
        let mut off = 0usize;
        for b in boxes {
            let ck = self.conn.shm_get_image(
                self.root,
                b.x as i16,
                b.y as i16,
                b.w as u16,
                b.h as u16,
                !0,
                ImageFormat::Z_PIXMAP.into(),
                shm.seg,
                off as u32,
            )?;
            cookies.push((*b, off, ck));
            off += b.w * b.h * 4;
        }
        let data = shm.data();
        let stride = g.stride();
        for (b, off, ck) in cookies {
            let reply = ck.reply()?;
            if reply.depth != 24 && reply.depth != 32 {
                bail!("unsupported screen depth {}", reply.depth);
            }
            let row = b.w * 4;
            for r in 0..b.h {
                let dst = (b.y + r) * stride + b.x * 4;
                self.frame[dst..dst + row].copy_from_slice(&data[off + r * row..][..row]);
            }
        }
        Ok(())
    }
}

/// Turn a tile mask into few rectangles: runs along each row, merged down
/// while the next row has the exact same run.
fn merge_tiles(mask: &[bool], g: Geom) -> Vec<PixBox> {
    let mut done: Vec<(usize, usize, usize, usize)> = Vec::new(); // tx0, tx1, ty0, ty1
    let mut open: Vec<(usize, usize, usize, usize)> = Vec::new();
    for ty in 0..g.rows {
        let mut next = Vec::new();
        let mut tx = 0;
        while tx < g.cols {
            if !mask[ty * g.cols + tx] {
                tx += 1;
                continue;
            }
            let start = tx;
            while tx < g.cols && mask[ty * g.cols + tx] {
                tx += 1;
            }
            match open.iter().position(|o| o.0 == start && o.1 == tx) {
                Some(i) => {
                    let mut o = open.swap_remove(i);
                    o.3 = ty + 1;
                    next.push(o);
                }
                None => next.push((start, tx, ty, ty + 1)),
            }
        }
        done.append(&mut open);
        open = next;
    }
    done.append(&mut open);
    done.into_iter()
        .map(|(tx0, tx1, ty0, ty1)| {
            let (x, y) = (tx0 * TILE, ty0 * TILE);
            PixBox { x, y, w: (tx1 * TILE).min(g.w) - x, h: (ty1 * TILE).min(g.h) - y }
        })
        .collect()
}

/// Flags set by X events.
#[derive(Default)]
struct Events {
    damaged: bool,
    cursor: bool,
    n_damage: u32,
}

impl Events {
    fn on(&mut self, ev: Event) {
        match ev {
            Event::DamageNotify(_) => {
                self.damaged = true;
                self.n_damage += 1;
            }
            Event::XfixesCursorNotify(_) => self.cursor = true,
            _ => {}
        }
    }
}

fn run(cfg: &Config, rx: &Receiver<Cmd>, waker: &sys::Waker, clients: &mut Vec<Client>) -> Result<()> {
    let (conn, screen_num) = x11rb::connect(None).context("cannot connect to X display")?;
    if conn.setup().image_byte_order != ImageOrder::LSB_FIRST {
        bail!("unsupported X image byte order");
    }
    let root = conn.setup().roots[screen_num].root;
    conn.shm_query_version()?.reply().context("MIT-SHM extension not available")?;
    if !cfg.poll {
        conn.damage_query_version(1, 1)?.reply().context("DAMAGE extension not available")?;
    }
    // XFixes: cursor shape changes, and regions to read damage into.
    conn.xfixes_query_version(4, 0)?.reply().context("XFIXES extension not available")?;
    conn.xfixes_select_cursor_input(root, xfixes::CursorNotifyMask::DISPLAY_CURSOR)?;
    let region = conn.generate_id()?;
    conn.xfixes_create_region(region, &[])?;
    conn.flush()?;
    let xfd = conn.stream().as_raw_fd();

    let mut grabber = Grabber { conn: &conn, root, region, damage: None, geom: None, frame: Vec::new(), shm: None };
    let mut ev = Events { cursor: true, ..Default::default() };
    let mut cursor_msg: Option<Message> = None;
    let mut last_geometry = Instant::now();
    let mut check_geometry = true;
    let mut next_grab = Instant::now();
    let mut next_safety = Instant::now();
    let tick = Duration::from_secs(1) / cfg.fps;

    let debug = std::env::var_os("SPARK_MONITOR_DEBUG").is_some();
    let mut dbg = DebugStats::default();

    for c in clients.iter_mut() {
        c.reset();
    }

    loop {
        loop {
            match rx.try_recv() {
                Ok(Cmd::Join { id, out }) => {
                    clients.push(Client::new(id, out, cfg));
                    ev.cursor = true;
                }
                Ok(cmd) => check_geometry |= handle_cmd(cmd, clients, cfg),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        while let Some(e) = conn.poll_for_event()? {
            ev.on(e);
        }
        clients.retain(|c| !c.dead);

        if clients.iter().all(|c| c.paused) {
            if grabber.geom.is_some() {
                grabber.idle()?;
                // Hand the freed frame buffers back to the OS, not just to malloc.
                // SAFETY: malloc_trim only releases free memory.
                unsafe { libc::malloc_trim(0) };
            }
            conn.flush()?;
            sys::wait(&[xfd, waker.fd()], None);
            waker.drain();
            check_geometry = true;
            continue;
        }

        let now = Instant::now();
        if check_geometry || grabber.geom.is_none() || now - last_geometry >= GEOMETRY_CHECK {
            check_geometry = false;
            last_geometry = now;
            if grabber.check_geometry()? {
                next_safety = now; // grab everything at the new size
            }
        }
        let g = grabber.geom.context("no geometry")?;
        if !cfg.poll && grabber.damage.is_none() {
            grabber.start_damage()?;
            next_safety = now;
        }

        if ev.cursor {
            ev.cursor = false;
            cursor_msg = cursor_message(&conn)?;
            for c in clients.iter_mut() {
                c.need_cursor = true;
            }
        }
        for c in clients.iter_mut().filter(|c| !c.paused) {
            c.ensure_geom(g);
            if c.need_init && c.send(text(serde_json::json!({ "t": "init", "w": g.w, "h": g.h }))) {
                c.need_init = false;
            }
            if c.need_cursor {
                c.need_cursor = match &cursor_msg {
                    Some(m) => !c.send(m.clone()),
                    None => false,
                };
            }
        }

        // Grab once for everyone, when someone can take a frame.
        let any_ready = clients.iter().any(|c| c.can_send(now));
        let full_due = cfg.poll || now >= next_safety;
        if any_ready && now >= next_grab && (ev.damaged || full_due) {
            let mask = if full_due {
                next_safety = now + SAFETY_GRAB;
                grabber.grab_full()?
            } else {
                grabber.grab_damaged()?
            };
            ev.damaged = false;
            next_grab = now + tick;
            dbg.grabs += 1;
            for c in clients.iter_mut() {
                for (p, m) in c.pending.iter_mut().zip(&mask) {
                    *p |= *m;
                }
            }
        }

        for c in clients.iter_mut().filter(|c| c.can_send(now)) {
            let started = Instant::now();
            let before = dbg.frames;
            if c.video_wanted {
                video_update(c, &grabber.frame, g, cfg, now, &mut dbg);
            } else if let Some(msg) = jpeg_update(c, &grabber.frame, g, cfg, now) {
                let len = msg_len(&msg);
                if c.send(msg) {
                    c.in_flight += 1;
                    c.sent_at.push_back(now);
                    dbg.frames += 1;
                    dbg.bytes += len;
                }
            }
            if dbg.frames != before {
                c.last_frame = Some(now);
            }
            dbg.encode += started.elapsed();
        }
        clients.retain(|c| !c.dead);

        if debug && dbg.since.elapsed() >= Duration::from_secs(1) {
            eprintln!(
                "[debug] clients {}, damage events {}, grabs {}, frames {}, {} KB, encode {:.1} ms/frame",
                clients.len(),
                ev.n_damage,
                dbg.grabs,
                dbg.frames,
                dbg.bytes / 1024,
                dbg.encode.as_secs_f64() * 1000.0 / dbg.frames.max(1) as f64
            );
            dbg = DebugStats::default();
            ev.n_damage = 0;
        }

        // When to wake up without being poked.
        let mut deadline = last_geometry + GEOMETRY_CHECK;
        for c in clients.iter().filter(|c| c.ready()) {
            // A data-saver client that just got a frame waits for its next slot.
            let slot = c.next_allowed().unwrap_or(now);
            let grab_at = if ev.damaged || c.pending.iter().any(|&p| p) { next_grab } else { next_safety.max(next_grab) };
            deadline = deadline.min(grab_at.max(slot));
            let t = if c.video_wanted { c.video_repeat.map(|(t, _)| t) } else { c.next_refine };
            if let Some(t) = t {
                deadline = deadline.min(t.max(slot));
            }
        }
        conn.flush()?;
        // Events may have been queued while waiting for replies above.
        if let Some(e) = conn.poll_for_event()? {
            ev.on(e);
            continue;
        }
        sys::wait(&[xfd, waker.fd()], Some(deadline.saturating_duration_since(Instant::now())));
        waker.drain();
    }
}

struct DebugStats {
    since: Instant,
    grabs: u32,
    frames: u32,
    bytes: usize,
    encode: Duration,
}

impl Default for DebugStats {
    fn default() -> Self {
        Self { since: Instant::now(), grabs: 0, frames: 0, bytes: 0, encode: Duration::ZERO }
    }
}

fn msg_len(m: &Message) -> usize {
    match m {
        Message::Binary(b) => b.len(),
        Message::Text(t) => t.len(),
        _ => 0,
    }
}

fn video_update(c: &mut Client, frame: &[u8], g: Geom, cfg: &Config, now: Instant, dbg: &mut DebugStats) {
    let changed = c.force || c.pending.iter().any(|&p| p);
    let repeat = c.video_repeat.is_some_and(|(t, _)| now >= t);
    if !changed && !repeat {
        return;
    }
    if c.video.is_none() {
        match video::Encoder::start(g.w, g.h, cfg.fps, c.saver, c.out.clone()) {
            Ok(e) => c.video = Some(e),
            Err(e) => {
                video_failed(c, &format!("{e:#}"));
                return;
            }
        }
    }
    let enc = c.video.as_mut().expect("encoder just started");
    if let Err(e) = enc.write(frame) {
        video_failed(c, &format!("video encoder stopped: {e:#}"));
        return;
    }
    c.in_flight += 1;
    c.sent_at.push_back(now);
    c.force = false;
    c.pending.fill(false);
    dbg.frames += 1;
    c.video_repeat = if changed {
        Some((now + VIDEO_REPEAT_GAP, VIDEO_REPEATS))
    } else {
        match c.video_repeat {
            Some((_, n)) if n > 1 => Some((now + VIDEO_REPEAT_GAP, n - 1)),
            _ => None,
        }
    };
}

fn video_failed(c: &mut Client, msg: &str) {
    eprintln!("video: {msg}");
    c.video = None;
    c.video_wanted = false;
    c.in_flight = 0;
    c.sent_at.clear();
    c.force = true;
    c.video_repeat = None;
    c.send(text(serde_json::json!({ "t": "video", "on": false, "msg": msg })));
}

/// Encode what this client is missing as copy operations plus JPEG rectangles.
fn jpeg_update(c: &mut Client, frame: &[u8], g: Geom, cfg: &Config, now: Instant) -> Option<Message> {
    let force = std::mem::take(&mut c.force);
    let due_refine = c.next_refine.is_some_and(|t| now >= t);
    let any_pending = force || c.pending.iter().any(|&p| p);
    if !any_pending && !due_refine {
        return None;
    }
    let stride = g.stride();
    // Small updates (a blinking cursor, a clock) stay on this thread: waking
    // every core for a few tiles costs more than it saves.
    let n_pending = if force { g.tiles() } else { c.pending.iter().filter(|&&p| p).count() };
    let shown = &c.shown;
    let pending = &c.pending;
    let check = |t: usize| force || (pending[t] && tile_differs(frame, shown, stride, g.tile(t)));
    let mut changed: Vec<bool> = if n_pending > PAR_TILES {
        (0..g.tiles()).into_par_iter().map(check).collect()
    } else {
        (0..g.tiles()).map(check).collect()
    };
    c.pending.fill(false);

    let mut copies = Vec::new();
    let n_changed = changed.iter().filter(|&&b| b).count();
    if !force && n_changed >= SCROLL_MIN_TILES && !cfg.no_scroll {
        copies = scroll::detect(frame, &c.shown, g, &changed);
        if !copies.is_empty() {
            let touched = scroll::apply(&mut c.shown, &mut c.lossy, g, &copies, now);
            let shown = &c.shown;
            changed.par_iter_mut().enumerate().for_each(|(t, ch)| {
                if *ch || touched[t] {
                    *ch = tile_differs(frame, shown, stride, g.tile(t));
                }
            });
        }
    }
    let n_changed = changed.iter().filter(|&&b| b).count();
    if n_changed == 0 && !due_refine && copies.is_empty() {
        return None;
    }

    let (q, hq, half) = (c.q(), cfg.hq_quality, c.saver);
    let band = |(ty, ((band, tiles), changed)): (usize, ((&mut [u8], &mut [Option<Instant>]), &[bool]))| {
        encode_band(frame, g, ty, band, tiles, changed, now, q, hq, half)
    };
    let rects: Vec<Rect> = if n_changed > PAR_TILES / 4 || due_refine {
        c.shown
            .par_chunks_mut(stride * TILE)
            .zip(c.lossy.par_chunks_mut(g.cols))
            .zip(changed.par_chunks(g.cols))
            .enumerate()
            .flat_map_iter(band)
            .collect()
    } else {
        c.shown
            .chunks_mut(stride * TILE)
            .zip(c.lossy.chunks_mut(g.cols))
            .zip(changed.chunks(g.cols))
            .enumerate()
            .flat_map(band)
            .collect()
    };

    c.next_refine = c.lossy.iter().flatten().min().map(|t| *t + REFINE_AFTER);
    if copies.is_empty() && rects.is_empty() {
        return None;
    }
    Some(frame_message(&copies, &rects))
}

/// Update one row of tiles in `shown` and encode what the client needs from it.
#[allow(clippy::too_many_arguments)]
fn encode_band(
    frame: &[u8],
    g: Geom,
    ty: usize,
    band: &mut [u8],
    tiles: &mut [Option<Instant>],
    changed: &[bool],
    now: Instant,
    q: u8,
    hq: u8,
    half: bool,
) -> Vec<Rect> {
    let stride = g.stride();
    let y0 = ty * TILE;
    let th = TILE.min(g.h - y0);
    // 0 = nothing, 1 = changed (send fast), 2 = settled (send sharp)
    let mut action = vec![0u8; g.cols];
    for tx in 0..g.cols {
        if changed[tx] {
            let x0 = tx * TILE * 4;
            let tw = TILE.min(g.w - tx * TILE) * 4;
            for r in 0..th {
                let o = r * stride + x0;
                band[o..o + tw].copy_from_slice(&frame[y0 * stride + o..][..tw]);
            }
            tiles[tx] = Some(now);
            action[tx] = 1;
        } else if tiles[tx].is_some_and(|t| now - t >= REFINE_AFTER) {
            tiles[tx] = None;
            action[tx] = 2;
        }
    }
    // Merge runs of neighbouring tiles with the same action into one JPEG.
    let mut rects = Vec::new();
    let mut tx = 0;
    while tx < g.cols {
        let a = action[tx];
        let start = tx;
        while tx < g.cols && action[tx] == a {
            tx += 1;
        }
        if a == 0 {
            continue;
        }
        let px = start * TILE;
        let pw = (tx * TILE).min(g.w) - px;
        let quality = if a == 1 { q } else { hq };
        if let Some(jpeg) = encode_jpeg(band, stride, px, pw, th, quality, a == 2, half) {
            rects.push(Rect { x: px as u16, y: y0 as u16, w: pw as u16, h: th as u16, jpeg });
        }
    }
    rects
}

fn tile_differs(a: &[u8], b: &[u8], stride: usize, (x, y, w, h): (usize, usize, usize, usize)) -> bool {
    (0..h).any(|r| {
        let o = (y + r) * stride + x * 4;
        a[o..o + w * 4] != b[o..o + w * 4]
    })
}

/// One encoded rectangle of the screen.
struct Rect {
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    jpeg: Vec<u8>,
}

thread_local! {
    /// Per-thread scratch for the pixels of one rectangle, reused across frames.
    static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// JPEG of the `w`x`h` area at column `x` of `band`. `half`: at half width and height
/// (2×2 averages); the rectangle keeps its full size in the message and the browser scales it.
#[allow(clippy::too_many_arguments)]
fn encode_jpeg(band: &[u8], stride: usize, x: usize, w: usize, h: usize, quality: u8, sharp: bool, half: bool) -> Option<Vec<u8>> {
    SCRATCH.with(|s| {
        let mut px = s.borrow_mut();
        px.clear();
        let (w, h) = if half {
            let (hw, hh) = (w.div_ceil(2), h.div_ceil(2));
            for r in 0..hh {
                let (r0, r1) = (2 * r, (2 * r + 1).min(h - 1));
                for c in 0..hw {
                    let (c0, c1) = (2 * c, (2 * c + 1).min(w - 1));
                    let at = |rr: usize, cc: usize| r_px(band, stride, x, rr, cc);
                    let (a, b, d, e) = (at(r0, c0), at(r0, c1), at(r1, c0), at(r1, c1));
                    for k in 0..4 {
                        px.push(((a[k] as u16 + b[k] as u16 + d[k] as u16 + e[k] as u16 + 2) / 4) as u8);
                    }
                }
            }
            (hw, hh)
        } else {
            for r in 0..h {
                px.extend_from_slice(&band[r * stride + x * 4..][..w * 4]);
            }
            (w, h)
        };
        let mut out = Vec::with_capacity(w * h / 3);
        let mut enc = Encoder::new(&mut out, quality);
        enc.set_sampling_factor(if sharp { SamplingFactor::F_1_1 } else { SamplingFactor::F_2_2 });
        // Bgra ignores the 4th byte, which is padding in an X ZPixmap.
        match enc.encode(&px, w as u16, h as u16, ColorType::Bgra) {
            Ok(()) => Some(out),
            Err(e) => {
                eprintln!("jpeg encode failed ({w}x{h}): {e}");
                None
            }
        }
    })
}

fn r_px(band: &[u8], stride: usize, x: usize, r: usize, c: usize) -> [u8; 4] {
    let o = r * stride + (x + c) * 4;
    [band[o], band[o + 1], band[o + 2], band[o + 3]]
}

/// Frame message: [1] [u16 copies] {sx sy w h dx dy}* [u16 rects] {x y w h u32-len jpeg}*
fn frame_message(copies: &[scroll::Shift], rects: &[Rect]) -> Message {
    let size = 5 + copies.len() * 12 + rects.iter().map(|r| 12 + r.jpeg.len()).sum::<usize>();
    let mut buf = Vec::with_capacity(size);
    buf.push(MSG_FRAME);
    buf.extend_from_slice(&(copies.len() as u16).to_le_bytes());
    for c in copies {
        for v in [c.x, c.src_y, c.w, c.h, c.x, c.dst_y] {
            buf.extend_from_slice(&(v as u16).to_le_bytes());
        }
    }
    buf.extend_from_slice(&(rects.len() as u16).to_le_bytes());
    for r in rects {
        for v in [r.x, r.y, r.w, r.h] {
            buf.extend_from_slice(&v.to_le_bytes());
        }
        buf.extend_from_slice(&(r.jpeg.len() as u32).to_le_bytes());
        buf.extend_from_slice(&r.jpeg);
    }
    Message::Binary(buf.into())
}

/// Encode the current X cursor as a PNG message (or None if it is empty).
fn cursor_message(conn: &RustConnection) -> Result<Option<Message>> {
    let c = conn.xfixes_get_cursor_image()?.reply()?;
    if c.width == 0 || c.height == 0 {
        return Ok(None);
    }
    // XFixes gives premultiplied ARGB; PNG wants straight RGBA.
    let mut rgba = Vec::with_capacity(c.cursor_image.len() * 4);
    for &p in &c.cursor_image {
        let a = (p >> 24) as u8;
        let un = |v: u32| if a == 0 { 0 } else { (((v & 0xff) * 255 + a as u32 / 2) / a as u32).min(255) as u8 };
        rgba.extend_from_slice(&[un(p >> 16), un(p >> 8), un(p), a]);
    }
    let mut buf = vec![MSG_CURSOR];
    buf.extend_from_slice(&c.xhot.to_le_bytes());
    buf.extend_from_slice(&c.yhot.to_le_bytes());
    {
        let mut enc = png::Encoder::new(&mut buf, c.width as u32, c.height as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()?.write_image_data(&rgba)?;
    }
    Ok(Some(Message::Binary(buf.into())))
}

/// Scroll detection: find a vertical shift between what the client shows and
/// the new frame, so moved content is copied on the client instead of re-sent.
mod scroll {
    use super::*;

    /// Copy rows [src_y, src_y+h) to [dst_y, dst_y+h) within columns [x, x+w).
    #[derive(Clone, Copy, Debug)]
    pub struct Shift {
        pub x: usize,
        pub w: usize,
        pub src_y: usize,
        pub dst_y: usize,
        pub h: usize,
    }

    /// Fewer matching rows than this in a tile column is not worth a copy.
    const MIN_RUN: usize = 24;
    /// Votes needed to believe a shift.
    const MIN_VOTES: u32 = 8;
    /// Tile columns used to find the shift.
    const VOTE_COLUMNS: usize = 6;

    fn hash(row: &[u8]) -> u64 {
        let mut h: u64 = 0x243f_6a88_85a3_08d3;
        let mut chunks = row.chunks_exact(8);
        for c in &mut chunks {
            let v = u64::from_le_bytes(c.try_into().unwrap());
            h = (h ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            h ^= h >> 29;
        }
        for &b in chunks.remainder() {
            h = (h ^ b as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
        h
    }

    pub fn detect(frame: &[u8], shown: &[u8], g: Geom, changed: &[bool]) -> Vec<Shift> {
        // Bounding box of changed tiles.
        let (mut tx0, mut tx1, mut ty0, mut ty1) = (usize::MAX, 0, usize::MAX, 0);
        for (t, _) in changed.iter().enumerate().filter(|(_, c)| **c) {
            let (tx, ty) = (t % g.cols, t / g.cols);
            tx0 = tx0.min(tx);
            tx1 = tx1.max(tx + 1);
            ty0 = ty0.min(ty);
            ty1 = ty1.max(ty + 1);
        }
        if tx0 == usize::MAX || ty1 - ty0 < 3 {
            return Vec::new();
        }
        let (y0, y1) = (ty0 * TILE, (ty1 * TILE).min(g.h));
        let stride = g.stride();
        let row = |x: usize, w: usize, y: usize| -> std::ops::Range<usize> {
            let o = y * stride + x * 4;
            o..o + w * 4
        };
        let col = |tx: usize| (tx * TILE, TILE.min(g.w - tx * TILE));

        // Vote with a few columns only: those with the most changed tiles.
        let mut by_change: Vec<(usize, usize)> = (tx0..tx1)
            .map(|tx| (changed.iter().skip(tx).step_by(g.cols).filter(|&&c| c).count(), tx))
            .collect();
        by_change.sort_unstable_by(|a, b| b.cmp(a));
        let votes = by_change
            .iter()
            .take(VOTE_COLUMNS)
            .filter(|(n, _)| *n > 0)
            .collect::<Vec<_>>()
            .par_iter()
            .map(|&&(_, tx)| {
                let (x, w) = col(tx);
                let hash_at = |buf: &[u8], y: usize| hash(&buf[row(x, w, y)]);
                let mut where_old: HashMap<u64, i64> = HashMap::with_capacity(y1 - y0);
                for y in y0..y1 {
                    where_old.entry(hash_at(shown, y)).and_modify(|v| *v = -1).or_insert(y as i64);
                }
                let mut votes: HashMap<i64, u32> = HashMap::new();
                for y in (y0..y1).step_by(2) {
                    let r = row(x, w, y);
                    if frame[r.clone()] == shown[r] {
                        continue;
                    }
                    if let Some(&j) = where_old.get(&hash_at(frame, y))
                        && j >= 0
                    {
                        *votes.entry(y as i64 - j).or_default() += 1;
                    }
                }
                votes
            })
            .reduce(HashMap::new, |mut a, b| {
                for (k, v) in b {
                    *a.entry(k).or_default() += v;
                }
                a
            });
        let Some((dy, n)) = votes.into_iter().max_by_key(|&(dy, n)| (n, -dy.abs())) else {
            return Vec::new();
        };
        if n < MIN_VOTES || dy == 0 {
            return Vec::new();
        }

        // In each column, the longest run of rows that the shift explains
        // (and that actually changed). Plain row compares: fast, no hashing.
        let lo = (y0 as i64 + dy.max(0)) as usize;
        let hi = (y1 as i64 + dy.min(0)) as usize;
        let runs: Vec<(usize, usize, usize)> = (tx0..tx1)
            .into_par_iter()
            .map(|tx| {
                let (x, w) = col(tx);
                let (mut best, mut start, mut moved) = ((0usize, 0usize), None::<usize>, false);
                let mut close = |start: &mut Option<usize>, end: usize, moved: bool| {
                    if let Some(s) = start.take()
                        && moved
                        && end - s > best.1 - best.0
                    {
                        best = (s, end);
                    }
                };
                for y in lo..hi {
                    let src = (y as i64 - dy) as usize;
                    let cur = &frame[row(x, w, y)];
                    if *cur == shown[row(x, w, src)] {
                        if start.is_none() {
                            start = Some(y);
                            moved = false;
                        }
                        moved = moved || *cur != shown[row(x, w, y)];
                    } else {
                        close(&mut start, y, moved);
                    }
                }
                close(&mut start, hi, moved);
                (tx, best.0, best.1)
            })
            .collect();

        let mut copies: Vec<Shift> = Vec::new();
        for (tx, a, b) in runs {
            if b - a < MIN_RUN {
                continue;
            }
            let (x, w) = col(tx);
            let copy = Shift { x, w, src_y: (a as i64 - dy) as usize, dst_y: a, h: b - a };
            // Merge with the column to the left when the rows match.
            match copies.last_mut() {
                Some(p) if p.x + p.w == copy.x && p.src_y == copy.src_y && p.dst_y == copy.dst_y && p.h == copy.h => {
                    p.w += copy.w
                }
                _ => copies.push(copy),
            }
        }
        copies
    }

    /// Apply copies to the server's idea of the client screen. Copied tiles
    /// inherit "not sharp yet" from where they came from. Returns the tiles touched.
    pub fn apply(shown: &mut [u8], lossy: &mut [Option<Instant>], g: Geom, copies: &[Shift], now: Instant) -> Vec<bool> {
        let stride = g.stride();
        let before = lossy.to_vec();
        let mut touched = vec![false; g.tiles()];
        for c in copies {
            let rows: Box<dyn Iterator<Item = usize>> =
                if c.dst_y > c.src_y { Box::new((0..c.h).rev()) } else { Box::new(0..c.h) };
            for r in rows {
                let src = (c.src_y + r) * stride + c.x * 4;
                let dst = (c.dst_y + r) * stride + c.x * 4;
                shown.copy_within(src..src + c.w * 4, dst);
            }
            for tx in c.x / TILE..(c.x + c.w).div_ceil(TILE) {
                for ty in c.dst_y / TILE..(c.dst_y + c.h).div_ceil(TILE) {
                    // Source rows that land in this tile.
                    let top = (ty * TILE).max(c.dst_y);
                    let bot = ((ty + 1) * TILE).min(c.dst_y + c.h);
                    let (s0, s1) = (top - c.dst_y + c.src_y, bot - c.dst_y + c.src_y);
                    let src_lossy = (s0 / TILE..s1.div_ceil(TILE)).any(|sy| before[sy * g.cols + tx].is_some());
                    let t = ty * g.cols + tx;
                    if src_lossy || lossy[t].is_some() {
                        lossy[t] = Some(now);
                    }
                    touched[t] = true;
                }
            }
        }
        touched
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn paint(buf: &mut [u8], g: Geom, offset: usize) {
            for y in 0..g.h {
                for x in 0..g.w {
                    let v = ((y + offset) * 7 + x * 3) as u32;
                    let o = (y * g.w + x) * 4;
                    buf[o..o + 4].copy_from_slice(&(v.wrapping_mul(2654435761)).to_le_bytes());
                }
            }
        }

        #[test]
        fn detects_scroll_and_reconstructs() {
            let g = Geom::new(320, 640);
            let mut old = vec![0u8; g.bytes()];
            let mut new = vec![0u8; g.bytes()];
            paint(&mut old, g, 0);
            paint(&mut new, g, 90); // content moved up by 90 rows
            let changed = vec![true; g.tiles()];
            let copies = detect(&new, &old, g, &changed);
            assert!(!copies.is_empty(), "no scroll found");
            assert!(copies.iter().all(|c| c.src_y == c.dst_y + 90));
            let mut lossy = vec![None; g.tiles()];
            apply(&mut old, &mut lossy, g, &copies, Instant::now());
            // Everything except the newly exposed bottom must now match.
            let stride = g.stride();
            for y in 0..g.h - 90 {
                assert_eq!(old[y * stride..(y + 1) * stride], new[y * stride..(y + 1) * stride], "row {y}");
            }
        }
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    fn cpu_secs() -> f64 {
        let mut u: libc::rusage = unsafe { std::mem::zeroed() };
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
        let t = |v: libc::timeval| v.tv_sec as f64 + v.tv_usec as f64 / 1e6;
        t(u.ru_utime) + t(u.ru_stime)
    }

    /// Text-like content: lines of random "glyph" blocks on a background.
    fn page(g: Geom, offset: usize) -> Vec<u8> {
        let mut buf = vec![0x20u8; g.bytes()];
        for y in 0..g.h {
            let line = (y + offset) / 18;
            let in_glyph_row = (y + offset) % 18 < 13;
            for x in 0..g.w {
                let cell = x / 9;
                let glyph = (line as u64 * 7919 + cell as u64 * 104729).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58;
                let bit = (glyph * 31 + ((y + offset) % 18) as u64 * 7 + (x % 9) as u64).wrapping_mul(0x2545_f491_4f6c_dd1d) >> 62;
                let on = in_glyph_row && glyph > 8 && bit == 0;
                let o = (y * g.w + x) * 4;
                if on {
                    buf[o..o + 3].copy_from_slice(&[0xd0, 0xd0, 0xd0]);
                }
            }
        }
        buf
    }

    fn run(no_scroll: bool) -> (f64, usize) {
        let g = Geom::new(1920, 1080);
        let cfg = Config { fps: 30, quality: 70, hq_quality: 90, poll: false, no_scroll };
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let mut c = Client::new(1, tx, &cfg);
        c.ensure_geom(g);
        let frames: Vec<Vec<u8>> = (0..31).map(|i| page(g, i * 36)).collect();
        let now = Instant::now();
        jpeg_update(&mut c, &frames[0], g, &cfg, now);
        let (t0, mut bytes) = (cpu_secs(), 0);
        for f in &frames[1..] {
            c.pending.fill(true);
            if let Some(Message::Binary(b)) = jpeg_update(&mut c, f, g, &cfg, now) {
                bytes += b.len();
            }
        }
        (cpu_secs() - t0, bytes)
    }

    #[test]
    #[ignore]
    fn scroll_vs_jpeg() {
        let (t1, b1) = run(true);
        let (t2, b2) = run(false);
        eprintln!("30 scrolled frames: JPEG only {:.0} ms CPU, {} KB;  with scroll detection {:.0} ms CPU, {} KB", t1 * 1e3, b1 / 1024, t2 * 1e3, b2 / 1024);
    }
}
