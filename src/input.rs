//! Mouse and keyboard injection through the XTEST extension.
//!
//! Every key and button that is pressed is remembered, so they can all be
//! released when the controlling client disconnects, control moves to another
//! client, or the server shuts down. Nothing is left stuck down.

use std::{collections::BTreeSet, sync::Mutex};

use anyhow::{Context, Result};
use x11rb::{
    connection::Connection,
    protocol::{
        xproto::{self, Window},
        xtest::{self, ConnectionExt as _},
    },
    rust_connection::RustConnection,
};

#[derive(Default)]
struct Held {
    keys: BTreeSet<u8>,
    buttons: BTreeSet<u8>,
}

pub struct Input {
    conn: RustConnection,
    root: Window,
    held: Mutex<Held>,
}

impl Input {
    pub fn new() -> Result<Self> {
        let (conn, screen) = x11rb::connect(None)?;
        conn.xtest_get_version(2, 2)?.reply().context("XTEST extension not available")?;
        let root = conn.setup().roots[screen].root;
        Ok(Self { conn, root, held: Mutex::default() })
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    // Input is best-effort: a failed write means the X server is gone, and the
    // capture side reports that to the client.
    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) {
        let _ = xtest::fake_input(&self.conn, kind, detail, x11rb::CURRENT_TIME, self.root, x, y, 0);
    }

    pub fn motion(&self, x: i32, y: i32) {
        let c = |v: i32| v.clamp(0, i16::MAX as i32) as i16;
        self.fake(xproto::MOTION_NOTIFY_EVENT, 0, c(x), c(y));
    }

    pub fn button(&self, button: u8, down: bool) {
        let mut held = self.held();
        if down { held.buttons.insert(button) } else { held.buttons.remove(&button) };
        let kind = if down { xproto::BUTTON_PRESS_EVENT } else { xproto::BUTTON_RELEASE_EVENT };
        self.fake(kind, button, 0, 0);
    }

    /// A wheel click: press and release, not tracked as held.
    pub fn click(&self, button: u8) {
        self.fake(xproto::BUTTON_PRESS_EVENT, button, 0, 0);
        self.fake(xproto::BUTTON_RELEASE_EVENT, button, 0, 0);
    }

    pub fn key(&self, keycode: u8, down: bool) {
        let mut held = self.held();
        if down { held.keys.insert(keycode) } else { held.keys.remove(&keycode) };
        let kind = if down { xproto::KEY_PRESS_EVENT } else { xproto::KEY_RELEASE_EVENT };
        self.fake(kind, keycode, 0, 0);
    }

    /// Release every key and button still held down.
    pub fn release_all(&self) {
        let held = std::mem::take(&mut *self.held());
        for k in held.keys {
            self.fake(xproto::KEY_RELEASE_EVENT, k, 0, 0);
        }
        for b in held.buttons {
            self.fake(xproto::BUTTON_RELEASE_EVENT, b, 0, 0);
        }
        self.flush();
    }

    pub fn flush(&self) {
        let _ = self.conn.flush();
    }
}
