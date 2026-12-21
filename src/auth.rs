//! Who may use the desktop.
//!
//! - **Master token** (`~/.config/spark-monitor/token`): the key you start with. It is read again
//!   when the file changes, so `spark-monitor --rotate-token` takes effect at once.
//! - **Device keys**: the page trades the token (or a ticket) for a key of its own, and keeps only
//!   that. A key unused for 30 days stops working; any key can be revoked ("Forget this device").
//! - **Tickets**: single-use and short-lived. Spark Deck gets a login ticket instead of the
//!   master token; downloads opened outside the page and the buttons in phone alerts use them too.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const KEY_UNUSED_DAYS: u64 = 30;
/// Cap live tickets so alert/QR storms cannot grow memory unboundedly over long TTLs.
const MAX_TICKETS: usize = 512;

fn now_s() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub fn random_hex(bytes: usize) -> String {
    use std::io::Read;
    let mut raw = vec![0u8; bytes];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut raw)).is_err() {
        // Never expected; still not predictable across runs.
        let t = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_nanos();
        raw.iter_mut().enumerate().for_each(|(i, b)| *b = (t >> (i % 16 * 8)) as u8 ^ (std::process::id() as u8).wrapping_mul(i as u8));
    }
    raw.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DeviceKey {
    /// Short public id (for lists and revoking); the key itself never leaves this file.
    pub id: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    key: String,
    pub name: String,
    pub created: u64,
    pub last_seen: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct Store {
    keys: Vec<DeviceKey>,
    /// Devices that have opened the desktop before (for the new-device alert).
    known: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Ticket {
    /// Trade for a device key (Spark Deck's Desktop tab).
    Login,
    /// Download a file from the Downloads folder in another app (the phone's browser).
    Download(String),
    /// Reusable for range requests while playing one track.
    Music(String),
    /// A button in a phone alert.
    Action(String),
    /// A single-use link to a cropped area-watch snapshot JPEG.
    WatchSnap(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Who {
    Master,
    Device { id: String, name: String },
}

pub struct Auth {
    token_path: PathBuf,
    store_path: PathBuf,
    token: Mutex<(String, Option<crate::persist::FileId>)>,
    store: Mutex<Store>,
    tickets: Mutex<HashMap<String, (Instant, Ticket)>>,
    /// Fixed token from --token: never reloaded or rotated.
    fixed: bool,
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    crate::persist::atomic_write(path, data, 0o600)
}

impl Auth {
    pub fn new(token_path: PathBuf, token: String, fixed: bool) -> Self {
        let store_path = token_path.with_file_name("devices.json");
        let store = crate::persist::load_json_or_default(&store_path);
        let id = if fixed { None } else { crate::persist::file_id(&token_path) };
        Self {
            token_path,
            store_path,
            token: Mutex::new((token, id)),
            store: Mutex::new(store),
            tickets: Mutex::new(HashMap::new()),
            fixed,
        }
    }

    fn store(&self) -> std::sync::MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, s: &Store) {
        let _lock = crate::persist::FileLock::acquire(&self.store_path).ok();
        if let Ok(t) = serde_json::to_vec_pretty(s) {
            let _ = write_private(&self.store_path, &t);
        }
    }

    /// The master token, re-read if the file changed (rotation). A rotation also ends every
    /// device key: a fresh start.
    pub fn master(&self) -> String {
        let mut t = self.token.lock().unwrap_or_else(|e| e.into_inner());
        if !self.fixed {
            let id = crate::persist::file_id(&self.token_path);
            if id != t.1
                && let Ok(new) = std::fs::read_to_string(&self.token_path)
            {
                let new = new.trim().to_string();
                if !new.is_empty() && new != t.0 {
                    t.0 = new;
                    let mut s = self.store();
                    s.keys.clear();
                    self.save(&s);
                    eprintln!("access token changed: every device has to sign in again");
                }
                t.1 = id;
            }
        }
        t.0.clone()
    }

    /// Who this token or device key belongs to.
    pub fn check(&self, given: &str) -> Option<Who> {
        if given.is_empty() {
            return None;
        }
        if ct_eq(given, &self.master()) {
            return Some(Who::Master);
        }
        let mut s = self.store();
        let now = now_s();
        let cutoff = now.saturating_sub(KEY_UNUSED_DAYS * 86400);
        let i = s.keys.iter().position(|k| ct_eq(&k.key, given))?;
        if s.keys[i].last_seen < cutoff {
            s.keys.remove(i);
            self.save(&s);
            return None;
        }
        // Saving every request would be wasteful: once an hour is plenty for "last used".
        if now - s.keys[i].last_seen > 3600 {
            s.keys[i].last_seen = now;
            self.save(&s);
        }
        Some(Who::Device { id: s.keys[i].id.clone(), name: s.keys[i].name.clone() })
    }

    /// A new device key, returned once.
    pub fn new_key(&self, name: &str) -> (String, String) {
        let (key, id) = (random_hex(24), random_hex(4));
        let now = now_s();
        let mut s = self.store();
        s.keys.retain(|k| k.last_seen >= now.saturating_sub(KEY_UNUSED_DAYS * 86400));
        s.keys.push(DeviceKey { id: id.clone(), key: key.clone(), name: name.chars().take(60).collect(), created: now, last_seen: now });
        self.save(&s);
        (key, id)
    }

    pub fn revoke(&self, id: &str) -> bool {
        let mut s = self.store();
        let before = s.keys.len();
        s.keys.retain(|k| k.id != id);
        let gone = s.keys.len() != before;
        if gone {
            self.save(&s);
        }
        gone
    }

    /// A device key with this id is still good (not revoked, used in the last 30 days).
    pub fn has_key(&self, id: &str) -> bool {
        let cutoff = now_s().saturating_sub(KEY_UNUSED_DAYS * 86400);
        self.store().keys.iter().any(|k| k.id == id && k.last_seen >= cutoff)
    }

    /// Device keys without the secrets.
    pub fn keys(&self) -> Vec<DeviceKey> {
        self.store().keys.iter().map(|k| DeviceKey { key: String::new(), ..k.clone() }).collect()
    }

    /// True the first time this device is seen (the first device ever is taken as known).
    pub fn first_visit(&self, device: &str) -> bool {
        let mut s = self.store();
        if s.known.iter().any(|d| d == device) {
            return false;
        }
        let first_ever = s.known.is_empty();
        s.known.push(device.to_string());
        if s.known.len() > 200 {
            s.known.remove(0);
        }
        self.save(&s);
        !first_ever
    }

    pub fn ticket(&self, kind: Ticket, ttl: Duration) -> String {
        let t = random_hex(16);
        let mut m = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        m.retain(|_, (exp, _)| *exp > now);
        if m.len() >= MAX_TICKETS
            && let Some(oldest) = m.iter().min_by_key(|(_, (exp, _))| *exp).map(|(k, _)| k.clone())
        {
            m.remove(&oldest);
        }
        m.insert(t.clone(), (now + ttl, kind));
        t
    }

    /// Use a ticket (once).
    pub fn redeem(&self, t: &str) -> Option<Ticket> {
        let mut m = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        let (exp, kind) = m.remove(t)?;
        (exp > Instant::now()).then_some(kind)
    }

    pub fn music_name(&self, key: &str) -> Option<String> {
        let tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        match tickets.get(key) {
            Some((expires, Ticket::Music(name))) if *expires > Instant::now() => Some(name.clone()),
            _ => None,
        }
    }

    /// Read a non-expired ticket without consuming it (for read-only `WatchSnap` notification
    /// previews that mobile ntfy clients fetch multiple times: HEAD + preview + full view).
    pub fn peek_watch_snap(&self, t: &str) -> Option<String> {
        let mut m = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        m.retain(|_, (exp, _)| *exp > now);
        match m.get(t) {
            Some((_, Ticket::WatchSnap(name))) => Some(name.clone()),
            _ => None,
        }
    }
}

/// `spark-monitor --rotate-token`: a new master token; every device key ends with it.
pub fn rotate(path: &Path) -> Result<String> {
    let store = path.with_file_name("devices.json");
    let _lock = crate::persist::FileLock::acquire(&store)?;
    let token = random_hex(16);
    write_private(path, token.as_bytes()).context("cannot write the token file")?;
    if let Ok(t) = std::fs::read(&store)
        && let Ok(mut s) = serde_json::from_slice::<Store>(&t)
    {
        s.keys.clear();
        write_private(&store, &serde_json::to_vec_pretty(&s)?)?;
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_tickets_rotation() {
        let dir = std::env::temp_dir().join(format!("sm-auth-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tp = dir.join("token");
        std::fs::write(&tp, "master1").unwrap();
        let a = Auth::new(tp.clone(), "master1".into(), false);
        assert_eq!(a.check("master1"), Some(Who::Master));
        assert_eq!(a.check("nope"), None);
        let (key, id) = a.new_key("phone");
        assert!(matches!(a.check(&key), Some(Who::Device { ref name, .. }) if name == "phone"));
        assert!(a.keys().iter().all(|k| k.key.is_empty()), "secrets never listed");
        let t = a.ticket(Ticket::Login, Duration::from_secs(30));
        assert_eq!(a.redeem(&t), Some(Ticket::Login));
        assert_eq!(a.redeem(&t), None, "a ticket works once");
        assert!(!a.first_visit("mac"), "the first device ever is not news");
        assert!(a.first_visit("phone"));
        assert!(!a.first_visit("phone"));
        assert!(a.revoke(&id) && a.check(&key).is_none());
        let (key2, _) = a.new_key("pc");
        std::thread::sleep(Duration::from_millis(20));
        let new = rotate(&tp).unwrap();
        assert_eq!(a.check(&new), Some(Who::Master));
        assert!(a.check("master1").is_none() && a.check(&key2).is_none(), "rotation ends old token and keys");
        // WatchSnap tickets are read-only and reusable across preview + tap until TTL.
        let snap_t = a.ticket(Ticket::WatchSnap("watch-1.jpg".into()), Duration::from_secs(60));
        assert_eq!(a.peek_watch_snap(&snap_t).as_deref(), Some("watch-1.jpg"));
        assert_eq!(a.peek_watch_snap(&snap_t).as_deref(), Some("watch-1.jpg"));
        // Ticket cap keeps memory bounded even under bursts.
        for _ in 0..MAX_TICKETS + 20 {
            a.ticket(Ticket::Login, Duration::from_secs(60));
        }
        assert!(a.tickets.lock().unwrap().len() <= MAX_TICKETS);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
