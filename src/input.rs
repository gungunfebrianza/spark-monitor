//! Mouse and keyboard injection through the XTEST extension.
//!
//! Every key and button that is pressed is remembered, so they can all be
//! released when the controlling client disconnects, control moves to another
//! client, or the server shuts down. Nothing is left stuck down.
//!
//! Phone keyboards give characters, not key positions, so text can also be typed by
//! character (`type_text`), the way xdotool does.

use std::{collections::BTreeSet, sync::Mutex, time::Duration};

use anyhow::{Context, Result};
use x11rb::{
    connection::Connection,
    protocol::{
        xproto::{self, ConnectionExt as _, Window},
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

    /// Type characters. A character on the keyboard layout is typed with its key (and Shift
    /// if needed); any other one (é, ü, emoji) through an unused keycode that is mapped to
    /// it for a moment and cleared afterwards.
    pub fn type_text(&self, text: &str) -> Result<()> {
        let setup = self.conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let map = self.conn.get_keyboard_mapping(min, max - min + 1)?.reply()?;
        let per = usize::from(map.keysyms_per_keycode).max(1);
        let rows: Vec<&[u32]> = map.keysyms.chunks(per).collect();
        // Plain level first, then Shift, so "a" never comes out of some other layout group.
        let find = |sym: u32| {
            (0..per.min(2)).find_map(|level| rows.iter().position(|r| r[level] == sym).map(|i| (min + i as u8, level)))
        };
        let shift = find(SHIFT_L).map(|(k, _)| k);
        let spare = rows.iter().rposition(|r| r.iter().all(|&s| s == 0)).map(|i| min + i as u8);
        let mut used_spare = false;
        let sync = || self.conn.get_input_focus().map(|c| c.reply().is_ok()).unwrap_or(false);

        for ch in text.chars() {
            let Some(sym) = keysym(ch) else { continue };
            let (code, level, temporary) = match find(sym) {
                Some((code, level)) => (code, level, false),
                None => {
                    let Some(code) = spare else { continue };
                    self.conn.change_keyboard_mapping(1, code, per as u8, &vec![sym; per])?;
                    sync();
                    // Let applications pick up the new mapping before the key arrives.
                    std::thread::sleep(Duration::from_millis(40));
                    used_spare = true;
                    (code, 0, true)
                }
            };
            let shifted = level == 1 && shift.is_some();
            if shifted {
                self.fake(xproto::KEY_PRESS_EVENT, shift.unwrap_or_default(), 0, 0);
            }
            self.fake(xproto::KEY_PRESS_EVENT, code, 0, 0);
            self.fake(xproto::KEY_RELEASE_EVENT, code, 0, 0);
            if shifted {
                self.fake(xproto::KEY_RELEASE_EVENT, shift.unwrap_or_default(), 0, 0);
            }
            if temporary {
                // The key must be read with this mapping before it changes again.
                sync();
                std::thread::sleep(Duration::from_millis(40));
            }
        }
        if let (true, Some(code)) = (used_spare, spare) {
            self.conn.change_keyboard_mapping(1, code, per as u8, &vec![0; per])?;
        }
        self.flush();
        Ok(())
    }
}

const SHIFT_L: u32 = 0xffe1;

/// The X keysym for a character: Latin-1 directly, others as Unicode keysyms.
fn keysym(c: char) -> Option<u32> {
    Some(match c {
        '\n' | '\r' => 0xff0d, // Return
        '\t' => 0xff09,        // Tab
        '\u{8}' => 0xff08,     // BackSpace
        ' '..='~' | '\u{a0}'..='\u{ff}' => c as u32,
        c if (c as u32) < 0x20 || c == '\u{7f}' => return None,
        c => 0x0100_0000 + c as u32,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn keysyms() {
        assert_eq!(super::keysym('a'), Some(0x61));
        assert_eq!(super::keysym('é'), Some(0xe9));
        assert_eq!(super::keysym('\n'), Some(0xff0d));
        assert_eq!(super::keysym('€'), Some(0x0100_20ac));
        assert_eq!(super::keysym('\u{1}'), None);
    }
}
