//! Two-way clipboard sync with the X CLIPBOARD selection (text + PNG images).
//!
//! * Remote -> browser: XFixes says when another app takes the clipboard; we
//!   ask for its text (handling INCR for large copies) and broadcast it.
//! * Browser -> remote: we become the clipboard owner and serve text or PNG images
//!   to any app that pastes.
//! * History (in-memory only): recent copies, pinnable, with an optional temporary
//!   pause window for sensitive copies.

use std::{
    os::fd::AsRawFd,
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, TryRecvError},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use tokio::sync::{broadcast, oneshot};
use x11rb::{
    connection::Connection,
    protocol::{
        Event,
        xfixes::{self, ConnectionExt as _},
        xproto::{
            Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, Property, SelectionNotifyEvent,
            WindowClass,
        },
    },
    wrapper::ConnectionExt as _,
};

use crate::sys;

/// Largest clipboard text synced in either direction.
pub const MAX_CLIP: usize = 1 << 20;
/// Largest PNG image synced over clipboard (8 MB).
pub const MAX_CLIP_IMG: usize = 8 << 20;
/// The history keeps this many recent unpinned copies, each up to HISTORY_TEXT bytes.
/// Memory only: never written to disk, gone when spark-monitor stops.
const HISTORY_LEN: usize = 16;
const HISTORY_TEXT: usize = 64 * 1024;

/// A recent copy, on either side.
#[derive(Clone, serde::Serialize)]
pub struct Copied {
    pub text: String,
    /// Unix ms.
    pub at: u64,
    /// "Spark", or the device that sent it.
    pub from: String,
    pub pinned: bool,
}

static HISTORY: Mutex<std::collections::VecDeque<Copied>> = Mutex::new(std::collections::VecDeque::new());
static PAUSED_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

pub fn pause_for(d: Duration) {
    let mut g = PAUSED_UNTIL.lock().unwrap_or_else(|e| e.into_inner());
    *g = if d.is_zero() { None } else { Some(Instant::now() + d) };
}

pub fn paused_secs_left() -> u64 {
    let g = PAUSED_UNTIL.lock().unwrap_or_else(|e| e.into_inner());
    g.and_then(|t| t.checked_duration_since(Instant::now())).map_or(0, |d| d.as_secs())
}

pub fn is_paused() -> bool {
    paused_secs_left() > 0
}

/// Remember a copy; the same text again moves to the top (preserving pin state).
fn remember(text: &Arc<str>, from: &str) {
    if is_paused() || text.trim().is_empty() || text.len() > HISTORY_TEXT {
        return;
    }
    let mut h = HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    let was_pinned = h.iter().find(|c| *c.text == **text).is_some_and(|c| c.pinned);
    h.retain(|c| *c.text != **text);
    h.push_front(Copied { text: text.to_string(), at: crate::alerts::now_ms(), from: from.to_string(), pinned: was_pinned });
    // Evict oldest unpinned entries first so pinned items stay.
    while h.len() > HISTORY_LEN {
        if let Some(i) = h.iter().rposition(|c| !c.pinned) {
            h.remove(i);
        } else {
            h.pop_back();
        }
    }
}

/// Recent copies: pinned first, then newest first.
pub fn history() -> Vec<Copied> {
    let h = HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<Copied> = h.iter().cloned().collect();
    out.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(b.at.cmp(&a.at)));
    out
}

pub fn toggle_pin(at: u64) -> bool {
    let mut h = HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(item) = h.iter_mut().find(|c| c.at == at) {
        item.pinned = !item.pinned;
        return item.pinned;
    }
    false
}

pub fn clear_history() {
    HISTORY.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

enum Req {
    SetText(String, oneshot::Sender<()>),
    SetImage(Vec<u8>, oneshot::Sender<()>),
    GetImage(oneshot::Sender<Option<Vec<u8>>>),
}

enum Ours {
    Text(Vec<u8>),
    Png(Vec<u8>),
}

#[derive(Clone)]
pub struct Clipboard {
    tx: mpsc::Sender<Req>,
    waker: Arc<sys::Waker>,
    updates: broadcast::Sender<Arc<str>>,
    /// The newest clipboard text, from either side.
    latest: Latest,
}

type Latest = Arc<Mutex<Option<Arc<str>>>>;

impl Clipboard {
    pub fn start() -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let waker = Arc::new(sys::Waker::new()?);
        let (updates, _) = broadcast::channel(4);
        let latest = Latest::default();
        let (w, u, l) = (waker.clone(), updates.clone(), latest.clone());
        std::thread::Builder::new().name("clipboard".into()).spawn(move || {
            loop {
                match run(&rx, &w, &u, &l) {
                    Ok(()) => return,
                    Err(e) => eprintln!("clipboard: {e:#} (retrying in 5s)"),
                }
                std::thread::sleep(Duration::from_secs(5));
            }
        })?;
        Ok(Self { tx, waker, updates, latest })
    }

    /// Text copied on the remote desktop.
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<str>> {
        self.updates.subscribe()
    }

    /// The current clipboard text, if known.
    pub fn current(&self) -> Option<Arc<str>> {
        self.latest.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Put text on the remote clipboard; resolves once it is there (or after a timeout).
    /// `from`: the device it came from, for the history.
    pub async fn set(&self, text: String, from: &str) {
        remember(&Arc::from(text.as_str()), from);
        let (done, wait) = oneshot::channel();
        if self.tx.send(Req::SetText(text, done)).is_ok() {
            self.waker.wake();
            let _ = tokio::time::timeout(Duration::from_millis(500), wait).await;
        }
    }

    /// Put a PNG image on the remote X11 clipboard so desktop apps can paste it directly.
    pub async fn set_image(&self, png: Vec<u8>) {
        if png.is_empty() || png.len() > MAX_CLIP_IMG {
            return;
        }
        let (done, wait) = oneshot::channel();
        if self.tx.send(Req::SetImage(png, done)).is_ok() {
            self.waker.wake();
            let _ = tokio::time::timeout(Duration::from_millis(500), wait).await;
        }
    }

    /// Fetch a PNG image from the remote X11 clipboard if the current owner offers `image/png`.
    pub async fn get_image(&self) -> Option<Vec<u8>> {
        let (done, wait) = oneshot::channel();
        if self.tx.send(Req::GetImage(done)).is_ok() {
            self.waker.wake();
            return tokio::time::timeout(Duration::from_secs(3), wait).await.ok()?.ok()?;
        }
        None
    }
}

struct Atoms {
    clipboard: Atom,
    utf8: Atom,
    targets: Atom,
    text: Atom,
    png: Atom,
    incr: Atom,
    prop: Atom,
}

/// An in-progress read of another app's clipboard.
struct Fetch {
    target: Atom,
    incr: Option<Vec<u8>>,
    started: Instant,
    max_len: usize,
    image_reply: Option<oneshot::Sender<Option<Vec<u8>>>>,
}

fn run(rx: &Receiver<Req>, waker: &sys::Waker, updates: &broadcast::Sender<Arc<str>>, latest: &Latest) -> Result<()> {
    let (conn, screen) = x11rb::connect(None).context("cannot connect to X display")?;
    let root = conn.setup().roots[screen].root;
    let intern = |name: &str| -> Result<Atom> { Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom) };
    let a = Atoms {
        clipboard: intern("CLIPBOARD")?,
        utf8: intern("UTF8_STRING")?,
        targets: intern("TARGETS")?,
        text: intern("TEXT")?,
        png: intern("image/png")?,
        incr: intern("INCR")?,
        prop: intern("SPARK_MONITOR_CLIP")?,
    };
    let win = conn.generate_id()?;
    conn.create_window(
        0,
        win,
        root,
        -10,
        -10,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )?;
    conn.xfixes_query_version(4, 0)?.reply().context("XFIXES extension not available")?;
    conn.xfixes_select_selection_input(win, a.clipboard, xfixes::SelectionEventMask::SET_SELECTION_OWNER)?;
    conn.flush()?;
    let xfd = conn.stream().as_raw_fd();

    let mut ours: Option<Ours> = None;
    let mut fetch: Option<Fetch> = None;
    let mut last_sent: Option<Vec<u8>> = None;

    loop {
        loop {
            match rx.try_recv() {
                Ok(Req::SetText(text, done)) => {
                    // Truncate on a valid UTF-8 char boundary so multi-byte characters are never split.
                    let end = text.floor_char_boundary(MAX_CLIP.min(text.len()));
                    let bytes = text.as_bytes()[..end].to_vec();
                    *latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::from(&text[..end]));
                    last_sent = Some(bytes.clone());
                    ours = Some(Ours::Text(bytes));
                    conn.set_selection_owner(win, a.clipboard, x11rb::CURRENT_TIME)?;
                    conn.get_selection_owner(a.clipboard)?.reply()?; // round trip: it is in effect now
                    let _ = done.send(());
                }
                Ok(Req::SetImage(png, done)) => {
                    ours = Some(Ours::Png(png));
                    conn.set_selection_owner(win, a.clipboard, x11rb::CURRENT_TIME)?;
                    conn.get_selection_owner(a.clipboard)?.reply()?;
                    let _ = done.send(());
                }
                Ok(Req::GetImage(reply)) => {
                    if let Some(Ours::Png(png)) = &ours {
                        let _ = reply.send(Some(png.clone()));
                    } else {
                        conn.convert_selection(win, a.clipboard, a.png, a.prop, x11rb::CURRENT_TIME)?;
                        fetch = Some(Fetch {
                            target: a.png,
                            incr: None,
                            started: Instant::now(),
                            max_len: MAX_CLIP_IMG,
                            image_reply: Some(reply),
                        });
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        while let Some(ev) = conn.poll_for_event()? {
            match ev {
                Event::XfixesSelectionNotify(e) if e.selection == a.clipboard => {
                    if e.owner != win && e.owner != x11rb::NONE {
                        ours = None;
                        if !is_paused() && fetch.as_ref().is_none_or(|f| f.image_reply.is_none()) {
                            conn.convert_selection(win, a.clipboard, a.utf8, a.prop, e.selection_timestamp)?;
                            fetch = Some(Fetch {
                                target: a.utf8,
                                incr: None,
                                started: Instant::now(),
                                max_len: MAX_CLIP,
                                image_reply: None,
                            });
                        }
                    }
                }
                Event::SelectionNotify(e) if e.requestor == win => {
                    let Some(mut f) = fetch.take() else { continue };
                    if e.property == x11rb::NONE {
                        // No UTF-8 version: try plain STRING once (not for image fetches).
                        if f.target == a.utf8 && f.image_reply.is_none() {
                            f.target = AtomEnum::STRING.into();
                            conn.convert_selection(win, a.clipboard, f.target, a.prop, e.time)?;
                            fetch = Some(f);
                        } else if let Some(tx) = f.image_reply {
                            let _ = tx.send(None);
                        }
                        continue;
                    }
                    let reply = conn.get_property(true, win, a.prop, AtomEnum::ANY, 0, (f.max_len / 4) as u32 + 1)?.reply()?;
                    if reply.type_ == a.incr {
                        f.incr = Some(Vec::new()); // deleting the property started the transfer
                        fetch = Some(f);
                    } else if reply.bytes_after == 0 {
                        if let Some(tx) = f.image_reply {
                            let _ = tx.send((!reply.value.is_empty()).then_some(reply.value));
                        } else {
                            deliver(reply.value, &mut last_sent, updates, latest);
                        }
                    } else if let Some(tx) = f.image_reply {
                        let _ = tx.send(None);
                    }
                }
                Event::PropertyNotify(e) if e.window == win && e.atom == a.prop && e.state == Property::NEW_VALUE => {
                    let Some(f) = fetch.as_mut() else { continue };
                    let Some(buf) = f.incr.as_mut() else { continue };
                    let max_len = f.max_len;
                    let reply = conn.get_property(true, win, a.prop, AtomEnum::ANY, 0, (max_len / 4) as u32 + 1)?.reply()?;
                    if reply.value.is_empty() {
                        let data = std::mem::take(buf);
                        let done = fetch.take();
                        if let Some(tx) = done.and_then(|d| d.image_reply) {
                            let _ = tx.send((!data.is_empty()).then_some(data));
                        } else {
                            deliver(data, &mut last_sent, updates, latest);
                        }
                    } else if buf.len() + reply.value.len() > max_len {
                        if let Some(tx) = fetch.take().and_then(|d| d.image_reply) {
                            let _ = tx.send(None);
                        }
                    } else {
                        buf.extend_from_slice(&reply.value);
                    }
                }
                Event::SelectionRequest(e) if e.owner == win => {
                    let prop = if e.property == x11rb::NONE { e.target } else { e.property };
                    let ok = match &ours {
                        Some(Ours::Text(_)) if e.target == a.targets => {
                            let list = [a.targets, a.utf8, a.text, AtomEnum::STRING.into()];
                            conn.change_property32(PropMode::REPLACE, e.requestor, prop, AtomEnum::ATOM, &list)?;
                            true
                        }
                        Some(Ours::Png(_)) if e.target == a.targets => {
                            let list = [a.targets, a.png];
                            conn.change_property32(PropMode::REPLACE, e.requestor, prop, AtomEnum::ATOM, &list)?;
                            true
                        }
                        Some(Ours::Text(data)) if e.target == a.utf8 || e.target == a.text || e.target == u32::from(AtomEnum::STRING) => {
                            let ty = if e.target == a.text { a.utf8 } else { e.target };
                            conn.change_property8(PropMode::REPLACE, e.requestor, prop, ty, data)?;
                            true
                        }
                        Some(Ours::Png(data)) if e.target == a.png => {
                            conn.change_property8(PropMode::REPLACE, e.requestor, prop, a.png, data)?;
                            true
                        }
                        _ => false,
                    };
                    let notify = SelectionNotifyEvent {
                        response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
                        sequence: 0,
                        time: e.time,
                        requestor: e.requestor,
                        selection: e.selection,
                        target: e.target,
                        property: if ok { prop } else { x11rb::NONE },
                    };
                    conn.send_event(false, e.requestor, EventMask::NO_EVENT, notify)?;
                }
                Event::SelectionClear(e) if e.selection == a.clipboard => ours = None,
                _ => {}
            }
        }
        if fetch.as_ref().is_some_and(|f| f.started.elapsed() > Duration::from_secs(5))
            && let Some(tx) = fetch.take().and_then(|f| f.image_reply)
        {
            let _ = tx.send(None);
        }
        conn.flush()?;
        let timeout = fetch.as_ref().map(|_| Duration::from_millis(500));
        sys::wait(&[xfd, waker.fd()], timeout);
        waker.drain();
    }
}

fn deliver(data: Vec<u8>, last_sent: &mut Option<Vec<u8>>, updates: &broadcast::Sender<Arc<str>>, latest: &Latest) {
    if is_paused() || data.is_empty() || data.len() > MAX_CLIP || last_sent.as_ref() == Some(&data) {
        return;
    }
    let text: Arc<str> = String::from_utf8_lossy(&data).into();
    remember(&text, "Spark");
    *latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(text.clone());
    *last_sent = Some(data);
    let _ = updates.send(text);
}
