//! The desktop's windows, for "Follow a window" (the phone frames one window and keeps it
//! framed as it moves) and for picking up on the phone where the computer left off.
//!
//! Each call opens its own short X connection: these are asked for a few times a second at
//! most, and a fresh connection never goes stale when the desktop restarts.

use anyhow::{Context, Result};
use serde::Serialize;
use x11rb::{
    connection::Connection,
    protocol::xproto::{AtomEnum, ConnectionExt as _, MapState, Window},
    rust_connection::RustConnection,
};

/// A window's frame on the screen (title bar included, client-side shadows left out).
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Win {
    pub id: u32,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub title: String,
}

struct X {
    conn: RustConnection,
    root: Window,
    sw: u32,
    sh: u32,
}

impl X {
    fn open() -> Result<Self> {
        let (conn, n) = x11rb::connect(None).context("cannot connect to X display")?;
        let s = &conn.setup().roots[n];
        let (root, sw, sh) = (s.root, s.width_in_pixels as u32, s.height_in_pixels as u32);
        Ok(Self { conn, root, sw, sh })
    }

    fn atom(&self, name: &str) -> Result<u32> {
        Ok(self.conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
    }

    /// A CARDINAL/WINDOW/ATOM list property.
    fn u32s(&self, w: Window, name: &str) -> Vec<u32> {
        let Ok(atom) = self.atom(name) else { return Vec::new() };
        self.conn
            .get_property(false, w, atom, AtomEnum::ANY, 0, 1024)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    fn title(&self, w: Window) -> String {
        let text = |name: &str| -> Option<String> {
            let atom = self.atom(name).ok()?;
            let r = self.conn.get_property(false, w, atom, AtomEnum::ANY, 0, 256).ok()?.reply().ok()?;
            (!r.value.is_empty()).then(|| String::from_utf8_lossy(&r.value).into_owned())
        };
        text("_NET_WM_NAME").or_else(|| text("WM_NAME")).unwrap_or_default().chars().take(120).collect()
    }

    /// Top-level windows, bottom to top. With a window manager: its client list. Without one
    /// (a bare X server): the root's mapped children.
    fn stack(&self) -> Vec<Window> {
        let managed = self.u32s(self.root, "_NET_CLIENT_LIST_STACKING");
        if !managed.is_empty() {
            return managed;
        }
        let Ok(tree) = self.conn.query_tree(self.root).map_err(anyhow::Error::from).and_then(|c| Ok(c.reply()?)) else {
            return Vec::new();
        };
        tree.children
            .into_iter()
            .filter(|&w| {
                self.conn
                    .get_window_attributes(w)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .is_some_and(|a| a.map_state == MapState::VIEWABLE && !a.override_redirect)
            })
            .collect()
    }

    /// Shown to the user now: not minimized, not on another workspace, not the desktop or a panel.
    fn showing(&self, w: Window) -> bool {
        let Ok(attrs) = self.conn.get_window_attributes(w).map_err(anyhow::Error::from).and_then(|c| Ok(c.reply()?)) else {
            return false;
        };
        if attrs.map_state != MapState::VIEWABLE {
            // Managed windows are reparented: the client may be mapped inside a mapped frame.
            let hidden = self.atom("_NET_WM_STATE_HIDDEN").ok();
            if self.u32s(w, "_NET_WM_STATE").iter().any(|a| Some(*a) == hidden) {
                return false;
            }
        }
        let current = self.u32s(self.root, "_NET_CURRENT_DESKTOP").first().copied();
        if let (Some(cur), Some(&d)) = (current, self.u32s(w, "_NET_WM_DESKTOP").first())
            && d != cur
            && d != u32::MAX
        {
            return false;
        }
        let skip = ["_NET_WM_WINDOW_TYPE_DESKTOP", "_NET_WM_WINDOW_TYPE_DOCK"].map(|n| self.atom(n).ok());
        !self.u32s(w, "_NET_WM_WINDOW_TYPE").iter().any(|t| skip.contains(&Some(*t)))
    }

    fn geometry(&self, w: Window) -> Option<Win> {
        let g = self.conn.get_geometry(w).ok()?.reply().ok()?;
        let t = self.conn.translate_coordinates(w, self.root, 0, 0).ok()?.reply().ok()?;
        let (mut x, mut y, mut ww, mut hh) = (t.dst_x as i32, t.dst_y as i32, g.width as i32, g.height as i32);
        // The window manager's title bar and borders.
        if let [l, r, top, b] = self.u32s(w, "_NET_FRAME_EXTENTS")[..] {
            x -= l as i32;
            y -= top as i32;
            ww += (l + r) as i32;
            hh += (top + b) as i32;
        }
        // GTK draws its own shadows inside the window: leave them out.
        if let [l, r, top, b] = self.u32s(w, "_GTK_FRAME_EXTENTS")[..] {
            x += l as i32;
            y += top as i32;
            ww -= (l + r) as i32;
            hh -= (top + b) as i32;
        }
        // Only the part on the screen.
        let (x0, y0) = (x.max(0), y.max(0));
        let x1 = (x + ww).min(self.sw as i32);
        let y1 = (y + hh).min(self.sh as i32);
        (x1 > x0 && y1 > y0).then(|| Win { id: w, x: x0, y: y0, w: (x1 - x0) as u32, h: (y1 - y0) as u32, title: self.title(w) })
    }
}

/// All currently visible top-level windows, top to bottom (for command palette search).
pub fn list() -> Result<Vec<Win>> {
    let xc = X::open()?;
    Ok(xc
        .stack()
        .into_iter()
        .rev()
        .filter(|&w| xc.showing(w))
        .filter_map(|w| xc.geometry(w))
        .filter(|g| !g.title.is_empty())
        .collect())
}

/// The topmost window under the screen point (x, y).
pub fn at(x: i32, y: i32) -> Result<Option<Win>> {
    let xc = X::open()?;
    Ok(xc
        .stack()
        .into_iter()
        .rev()
        .filter(|&w| xc.showing(w))
        .filter_map(|w| xc.geometry(w))
        .find(|g| x >= g.x && y >= g.y && x < g.x + g.w as i32 && y < g.y + g.h as i32))
}

/// Where a window is now; None once it is closed, minimized or on another workspace.
pub fn get(id: u32) -> Result<Option<Win>> {
    let xc = X::open()?;
    if !xc.stack().contains(&id) || !xc.showing(id) {
        return Ok(None);
    }
    Ok(xc.geometry(id))
}

/// The window with the keyboard focus, and where the pointer is.
pub type Active = (Option<Win>, Option<(i32, i32)>);

pub fn active() -> Result<Active> {
    let xc = X::open()?;
    let win = xc.u32s(xc.root, "_NET_ACTIVE_WINDOW").first().copied().filter(|&w| w != 0 && xc.showing(w)).and_then(|w| xc.geometry(w));
    let p = xc.conn.query_pointer(xc.root)?.reply()?;
    Ok((win, p.same_screen.then_some((p.root_x as i32, p.root_y as i32))))
}
