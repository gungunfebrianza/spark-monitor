//! Two-way clipboard sync with the X CLIPBOARD selection.
//!
//! * Remote -> browser: XFixes says when another app takes the clipboard; we
//!   ask for its text (handling INCR for large copies) and broadcast it.
//! * Browser -> remote: we become the clipboard owner and serve the text to
//!   any app that pastes.

use std::{
    os::fd::AsRawFd,
    sync::{
        Arc,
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
/// The history keeps this many recent copies, each up to HISTORY_TEXT bytes. Memory only:
/// never written to disk, gone when spark-monitor stops.
const HISTORY_LEN: usize = 12;
const HISTORY_TEXT: usize = 64 * 1024;

/// A recent copy, on either side.
#[derive(Clone, serde::Serialize)]
pub struct Copied {
    pub text: String,
    /// Unix ms.
    pub at: u64,
    /// "Spark", or the device that sent it.
    pub from: String,
}

static HISTORY: std::sync::Mutex<std::collections::VecDeque<Copied>> = std::sync::Mutex::new(std::collections::VecDeque::new());

/// Remember a copy; the same text again moves to the top.
fn remember(text: &Arc<str>, from: &str) {
    if text.trim().is_empty() || text.len() > HISTORY_TEXT {
        return;
    }
    let mut h = HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    h.retain(|c| *c.text != **text);
    h.push_front(Copied { text: text.to_string(), at: crate::alerts::now_ms(), from: from.to_string() });
    h.truncate(HISTORY_LEN);
}

/// Recent copies, newest first.
pub fn history() -> Vec<Copied> {
    HISTORY.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
}

pub fn clear_history() {
    HISTORY.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

enum Req {
    Set(String, oneshot::Sender<()>),
}

#[derive(Clone)]
pub struct Clipboard {
    tx: mpsc::Sender<Req>,
    waker: Arc<sys::Waker>,
    updates: broadcast::Sender<Arc<str>>,
    /// The newest clipboard text, from either side.
    latest: Latest,
}

type Latest = Arc<std::sync::Mutex<Option<Arc<str>>>>;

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
        if self.tx.send(Req::Set(text, done)).is_ok() {
            self.waker.wake();
            let _ = tokio::time::timeout(Duration::from_millis(500), wait).await;
        }
    }
}

struct Atoms {
    clipboard: Atom,
    utf8: Atom,
    targets: Atom,
    text: Atom,
    incr: Atom,
    prop: Atom,
}

/// An in-progress read of another app's clipboard.
struct Fetch {
    target: Atom,
    incr: Option<Vec<u8>>,
    started: Instant,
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

    let mut ours: Option<Vec<u8>> = None;
    let mut fetch: Option<Fetch> = None;
    let mut last_sent: Option<Vec<u8>> = None;

    loop {
        loop {
            match rx.try_recv() {
                Ok(Req::Set(text, done)) => {
                    let mut bytes = text.into_bytes();
                    bytes.truncate(MAX_CLIP);
                    *latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(String::from_utf8_lossy(&bytes).into());
                    last_sent = Some(bytes.clone());
                    ours = Some(bytes);
                    conn.set_selection_owner(win, a.clipboard, x11rb::CURRENT_TIME)?;
                    conn.get_selection_owner(a.clipboard)?.reply()?; // round trip: it is in effect now
                    let _ = done.send(());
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
                        conn.convert_selection(win, a.clipboard, a.utf8, a.prop, e.selection_timestamp)?;
                        fetch = Some(Fetch { target: a.utf8, incr: None, started: Instant::now() });
                    }
                }
                Event::SelectionNotify(e) if e.requestor == win => {
                    let Some(f) = fetch.as_mut() else { continue };
                    if e.property == x11rb::NONE {
                        // No UTF-8 version: try plain STRING once.
                        if f.target == a.utf8 {
                            f.target = AtomEnum::STRING.into();
                            conn.convert_selection(win, a.clipboard, f.target, a.prop, e.time)?;
                        } else {
                            fetch = None;
                        }
                        continue;
                    }
                    let reply = conn.get_property(true, win, a.prop, AtomEnum::ANY, 0, (MAX_CLIP / 4) as u32 + 1)?.reply()?;
                    if reply.type_ == a.incr {
                        f.incr = Some(Vec::new()); // deleting the property started the transfer
                    } else {
                        let data = reply.value;
                        fetch = None;
                        deliver(data, &mut last_sent, updates, latest);
                    }
                }
                Event::PropertyNotify(e) if e.window == win && e.atom == a.prop && e.state == Property::NEW_VALUE => {
                    let Some(Fetch { incr: Some(buf), .. }) = fetch.as_mut() else { continue };
                    let reply = conn.get_property(true, win, a.prop, AtomEnum::ANY, 0, (MAX_CLIP / 4) as u32 + 1)?.reply()?;
                    if reply.value.is_empty() {
                        let data = std::mem::take(buf);
                        fetch = None;
                        deliver(data, &mut last_sent, updates, latest);
                    } else if buf.len() + reply.value.len() > MAX_CLIP {
                        fetch = None; // too big; give up (the sender stops when we stop reading)
                    } else {
                        buf.extend_from_slice(&reply.value);
                    }
                }
                Event::SelectionRequest(e) if e.owner == win => {
                    let prop = if e.property == x11rb::NONE { e.target } else { e.property };
                    let ok = match &ours {
                        Some(_) if e.target == a.targets => {
                            let list = [a.targets, a.utf8, a.text, AtomEnum::STRING.into()];
                            conn.change_property32(PropMode::REPLACE, e.requestor, prop, AtomEnum::ATOM, &list)?;
                            true
                        }
                        Some(data) if e.target == a.utf8 || e.target == a.text || e.target == u32::from(AtomEnum::STRING) => {
                            let ty = if e.target == a.text { a.utf8 } else { e.target };
                            conn.change_property8(PropMode::REPLACE, e.requestor, prop, ty, data)?;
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
        if fetch.as_ref().is_some_and(|f| f.started.elapsed() > Duration::from_secs(5)) {
            fetch = None; // the owner never answered
        }
        conn.flush()?;
        let timeout = fetch.as_ref().map(|_| Duration::from_millis(500));
        sys::wait(&[xfd, waker.fd()], timeout);
        waker.drain();
    }
}

fn deliver(data: Vec<u8>, last_sent: &mut Option<Vec<u8>>, updates: &broadcast::Sender<Arc<str>>, latest: &Latest) {
    if data.is_empty() || data.len() > MAX_CLIP || last_sent.as_ref() == Some(&data) {
        return;
    }
    let text: Arc<str> = String::from_utf8_lossy(&data).into();
    remember(&text, "Spark");
    *latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(text.clone());
    *last_sent = Some(data);
    let _ = updates.send(text);
}
