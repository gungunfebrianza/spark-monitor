//! Watching the screen while you're away, powered by the shared MIT-SHM pixel hub.
//!
//! - **Region watches:** "tell me when this stops changing" (a progress bar, a training log, a
//!   download) or "tell me when this changes" (a build status, a chat). Supports optional
//!   window-anchoring (`win_id` + relative offset) so moving the window moves the watch, and
//!   attaches a ticketed cropped JPEG snapshot directly to the phone notification when it fires.
//! - **Replay Time Machine:** every 10 seconds, if the screen changed, a small JPEG is kept
//!   alongside its visual change-intensity delta (for the heatmap scrubber) and pinned around
//!   critical `EventBus` moments (OOM kills, crashes, watch triggers). Never of the lock screen.

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{
    alerts::{Alerts, Button},
    bus::{Hub, SystemEvent},
    capture::Capture,
    grab::Rgb,
    guard::Guard,
};

const CHECK: Duration = Duration::from_secs(5);
const REPLAY_EVERY: Duration = Duration::from_secs(10);
const REPLAY_WIDTH: usize = 960;

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/tmp".into())
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Alert when it has not changed for `minutes`.
    Still,
    /// Alert as soon as it looks different.
    Change,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Region {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub mode: Mode,
    #[serde(default)]
    pub minutes: u32,
    #[serde(default)]
    pub created: u64,
    /// Optional window anchor: track `(win.x + win_dx, win.y + win_dy)` as the window moves.
    #[serde(default)]
    pub win_id: Option<u32>,
    #[serde(default)]
    pub win_dx: Option<i32>,
    #[serde(default)]
    pub win_dy: Option<i32>,
    /// Keep watching with a fresh baseline after firing.
    #[serde(default)]
    pub repeat: bool,
}

struct Seen {
    fp: Vec<u8>,
    baseline: Vec<u8>,
    last_change: Instant,
    changes: u32,
}

pub struct Watcher {
    list: Mutex<Vec<Region>>,
    /// Per-replay-frame change intensity (0..=100) for the Replay activity heatmap.
    deltas: Mutex<BTreeMap<u64, u8>>,
    /// Most recent fired watches kept briefly so "Keep watching" alert buttons can re-arm them.
    recent_fired: Mutex<HashMap<String, Region>>,
}

fn list_path() -> PathBuf {
    home().join(".config/spark-monitor/watches.json")
}

pub fn replay_dir() -> PathBuf {
    home().join(".cache/spark-monitor/replay")
}

pub fn watch_snap_dir() -> PathBuf {
    home().join(".cache/spark-monitor/watch-snaps")
}

fn save_watch_snap(id: &str, img: &Rgb) -> Option<String> {
    let jpg = img.shrink(640).jpeg(78).ok()?;
    let dir = watch_snap_dir();
    let name = format!("watch-{id}-{}.jpg", crate::alerts::now_ms());
    crate::persist::atomic_write(&dir.join(&name), &jpg, 0o600).ok()?;
    // Keep only the last 20 watch snapshots.
    if let Ok(rd) = std::fs::read_dir(&dir) {
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        files.sort();
        for old in files.iter().rev().skip(20) {
            let _ = std::fs::remove_file(old);
        }
    }
    Some(name)
}

impl Watcher {
    pub fn load() -> Self {
        let list = crate::persist::load_json_or_default(&list_path());
        Self { list: Mutex::new(list), deltas: Mutex::default(), recent_fired: Mutex::default() }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Region>> {
        self.list.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(list: &[Region]) {
        if let Ok(t) = serde_json::to_vec_pretty(list) {
            let _ = crate::persist::atomic_write(&list_path(), &t, 0o644);
        }
    }

    pub fn list(&self) -> Vec<Region> {
        self.lock().clone()
    }

    pub fn add(&self, mut r: Region) -> Region {
        r.id = crate::auth::random_hex(4);
        r.created = crate::alerts::now_ms();
        r.minutes = r.minutes.clamp(1, 24 * 60);
        r.label = r.label.chars().take(60).collect();
        let mut l = self.lock();
        l.push(r.clone());
        if l.len() > 20 {
            l.remove(0);
        }
        Self::save(&l);
        r
    }

    pub fn rearm(&self, id: &str) -> Option<Region> {
        let prev = self.recent_fired.lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned()?;
        Some(self.add(prev))
    }

    pub fn remove(&self, id: &str) {
        let mut l = self.lock();
        l.retain(|r| r.id != id);
        Self::save(&l);
    }

    /// Replay frame timestamps alongside their visual change-intensity scores (0..=100).
    pub fn replay_with_deltas(&self) -> (Vec<u64>, Vec<u8>) {
        let frames = replay_frames();
        let map = self.deltas.lock().unwrap_or_else(|e| e.into_inner());
        let deltas = frames.iter().map(|t| map.get(t).copied().unwrap_or(15)).collect();
        (frames, deltas)
    }

    /// The watching and recording thread. Uses Capture's shared MIT-SHM pixel hub and Hub's
    /// cached lock state so no duplicate X11 sockets or loginctl forks happen.
    pub fn start(
        self: Arc<Self>,
        capture: Capture,
        hub: Arc<Hub>,
        alerts: Arc<Alerts>,
        guard: Arc<Guard>,
        port: u16,
        rt: tokio::runtime::Handle,
    ) {
        std::thread::Builder::new()
            .name("watch".into())
            .spawn(move || {
                let mut seen: HashMap<String, Seen> = HashMap::new();
                let mut last_replay = Instant::now() - REPLAY_EVERY;
                let mut replay_fp: Vec<u8> = Vec::new();
                let mut last_damage_gen: Option<u64> = None;
                let mut prune = 0u32;
                loop {
                    std::thread::sleep(CHECK);
                    let regions = self.list();
                    seen.retain(|id, _| regions.iter().any(|r| &r.id == id));
                    for r in &regions {
                        // Resolve optional window anchor so moving the window moves the watch box.
                        let (gx, gy) = match (r.win_id, r.win_dx, r.win_dy) {
                            (Some(wid), Some(dx), Some(dy)) => match crate::windows::get(wid) {
                                Ok(Some(w)) => (w.x + dx, w.y + dy),
                                _ => (r.x, r.y),
                            },
                            _ => (r.x, r.y),
                        };
                        let Ok(img) = capture.grab(Some((gx, gy, r.w, r.h))) else {
                            break;
                        };
                        let fp = img.fingerprint();
                        let now = Instant::now();
                        let s = seen.entry(r.id.clone()).or_insert_with(|| Seen {
                            fp: fp.clone(),
                            baseline: fp.clone(),
                            last_change: now,
                            changes: 0,
                        });
                        if Rgb::difference(&s.fp, &fp) > 0.002 {
                            s.last_change = now;
                            s.changes += 1;
                        }
                        s.fp = fp;
                        let label = if r.label.is_empty() { "The area you marked".to_string() } else { r.label.clone() };
                        let fire = match r.mode {
                            Mode::Still => s.last_change.elapsed() >= Duration::from_secs(r.minutes as u64 * 60),
                            Mode::Change => Rgb::difference(&s.baseline, &s.fp) > 0.01,
                        };
                        if fire {
                            let (title, msg, mode_str) = match r.mode {
                                Mode::Still => (format!("{label} has stopped changing"), format!("No change for {} min. It may be done.", r.minutes), "settled"),
                                Mode::Change => (format!("{label} changed"), "Something new appeared there.".to_string(), "changed"),
                            };
                            let snap = save_watch_snap(&r.id, &img);
                            hub.emit(SystemEvent::WatchFired { at_ms: crate::alerts::now_ms(), label: label.clone(), mode: mode_str.into() });
                            let rearm_id = r.id.clone();
                            {
                                let mut rf = self.recent_fired.lock().unwrap_or_else(|e| e.into_inner());
                                if rf.len() > 32 {
                                    rf.clear();
                                }
                                rf.insert(rearm_id.clone(), r.clone());
                            }
                            let a = alerts.clone();
                            let repeat = r.repeat;
                            rt.spawn(async move {
                                let mut btns = vec![Button::Open];
                                if !repeat {
                                    btns.push(Button::Do("Keep watching", format!("watch:rearm:{rearm_id}")));
                                }
                                if let Err(e) = a.send_full(&title, &msg, 4, &["eyes"], Some(port), btns, snap.as_deref()).await {
                                    eprintln!("alert not sent: {e:#}");
                                }
                            });
                            if r.repeat {
                                s.baseline = s.fp.clone();
                                s.last_change = now;
                            } else {
                                self.remove(&r.id);
                            }
                        }
                    }

                    // Replay: a frame when the screen changed, never of the lock screen.
                    let st = guard.settings();
                    if st.replay && last_replay.elapsed() >= REPLAY_EVERY && !hub.is_locked() {
                        last_replay = Instant::now();
                        let active = capture.damage_active();
                        let cur_gen = capture.damage_gen();
                        if !active {
                            last_damage_gen = None;
                        }
                        // Only trust damage_gen to skip grabbing while XDamage is actively attached!
                        let unchanged_live = active && cur_gen > 0 && last_damage_gen == Some(cur_gen) && !replay_fp.is_empty();
                        if !unchanged_live
                            && let Ok(img) = capture.grab(None)
                        {
                            last_damage_gen = active.then_some(cur_gen);
                            let small = img.shrink(REPLAY_WIDTH);
                            let fp = small.fingerprint();
                            let diff = Rgb::difference(&replay_fp, &fp);
                            if diff > 0.001
                                && let Ok(jpg) = small.jpeg(55)
                            {
                                let ts = crate::alerts::now_ms();
                                let dir = replay_dir();
                                if crate::persist::atomic_write(&dir.join(format!("{ts}.jpg")), &jpg, 0o644).is_ok() {
                                    let score = (diff * 400.0).clamp(1.0, 100.0) as u8;
                                    let mut d = self.deltas.lock().unwrap_or_else(|e| e.into_inner());
                                    d.insert(ts, score);
                                    while d.len() > 10_000 {
                                        d.pop_first();
                                    }
                                    replay_fp = fp;
                                    // Keep Time Machine stats populated even when no viewer is connected.
                                    hub.record_coarse(crate::stats::quick_coarse_sample());
                                }
                            }
                        }
                    }
                    prune += 1;
                    if prune % 60 == 1 {
                        let pinned = hub.pinned_timestamps();
                        prune_replay_with_pins(if st.replay { st.replay_hours.max(1) } else { 0 }, &pinned);
                        let oldest = replay_frames().first().copied().unwrap_or(u64::MAX);
                        self.deltas.lock().unwrap_or_else(|e| e.into_inner()).retain(|&t, _| t >= oldest);
                    }
                }
            })
            .expect("watch thread");
    }
}

/// Keep `hours` of replay (0 = none).
pub fn prune_replay(hours: u32) {
    prune_replay_with_pins(hours, &[]);
}

/// Keep `hours` of replay (0 = none), preserving frames within ±30s of pinned EventBus bookmarks
/// for up to 48 hours unless replay is turned off (`hours == 0`).
pub fn prune_replay_with_pins(hours: u32, pinned: &[u64]) {
    let now = crate::alerts::now_ms();
    let cutoff = now.saturating_sub(hours as u64 * 3600 * 1000);
    let max_pin_age = now.saturating_sub(48 * 3600 * 1000);
    for t in replay_frames() {
        if hours == 0 {
            let _ = std::fs::remove_file(replay_dir().join(format!("{t}.jpg")));
            continue;
        }
        if t < cutoff {
            let protected = t >= max_pin_age && pinned.iter().any(|&p| p.abs_diff(t) <= 30_000);
            if !protected {
                let _ = std::fs::remove_file(replay_dir().join(format!("{t}.jpg")));
            }
        }
    }
}

/// The recorded frames' times (Unix ms), oldest first.
pub fn replay_frames() -> Vec<u64> {
    let mut v: Vec<u64> = std::fs::read_dir(replay_dir())
        .map(|d| d.flatten().filter_map(|e| e.file_name().to_str()?.strip_suffix(".jpg")?.parse().ok()).collect())
        .unwrap_or_default();
    v.sort_unstable();
    v
}

#[cfg(test)]
mod tests {
    #[test]
    fn replay_idle_skip_requires_active_damage() {
        // Guard against the regression where idle capture leaves damage_gen > 0 while XDamage is detached.
        let unchanged = |active: bool, cur_gen: u64, last_gen: Option<u64>, has_fp: bool| {
            active && cur_gen > 0 && last_gen == Some(cur_gen) && has_fp
        };
        assert!(unchanged(true, 42, Some(42), true));
        assert!(!unchanged(false, 42, Some(42), true), "idle capture must never skip replay grabs");
        assert!(!unchanged(true, 43, Some(42), true));
    }
}
