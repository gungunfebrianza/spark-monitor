//! Watching the screen while you're away.
//!
//! - **Region watches:** "tell me when this stops changing" (a progress bar, a training log, a
//!   download) or "tell me when this changes" (a build status, a chat). Checked every 5 seconds;
//!   the alert goes to your phone and the watch ends.
//! - **Replay:** every 10 seconds, if the screen changed, a small JPEG is kept for a few hours,
//!   so you can scrub through what happened while nobody was looking. Not while it's locked.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{alerts::Alerts, grab::{Grabber, Rgb}, guard::Guard};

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
}

struct Seen {
    fp: Vec<u8>,
    baseline: Vec<u8>,
    last_change: Instant,
    changes: u32,
}

pub struct Watcher {
    list: Mutex<Vec<Region>>,
}

fn list_path() -> PathBuf {
    home().join(".config/spark-monitor/watches.json")
}

pub fn replay_dir() -> PathBuf {
    home().join(".cache/spark-monitor/replay")
}

impl Watcher {
    pub fn load() -> Self {
        let list = std::fs::read(list_path()).ok().and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default();
        Self { list: Mutex::new(list) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Region>> {
        self.list.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(list: &[Region]) {
        let p = list_path();
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if let Ok(t) = serde_json::to_vec_pretty(list) {
            let _ = std::fs::write(p, t);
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

    pub fn remove(&self, id: &str) {
        let mut l = self.lock();
        l.retain(|r| r.id != id);
        Self::save(&l);
    }

    /// The watching and recording thread. Alerts are sent on the tokio runtime.
    pub fn start(self: Arc<Self>, alerts: Arc<Alerts>, guard: Arc<Guard>, port: u16, rt: tokio::runtime::Handle) {
        std::thread::Builder::new()
            .name("watch".into())
            .spawn(move || {
                let mut seen: HashMap<String, Seen> = HashMap::new();
                let mut grabber: Option<Grabber> = None;
                let mut last_replay = Instant::now() - REPLAY_EVERY;
                let mut replay_fp: Vec<u8> = Vec::new();
                let mut prune = 0u32;
                loop {
                    std::thread::sleep(CHECK);
                    if grabber.is_none() {
                        grabber = Grabber::new().ok();
                    }
                    let Some(g) = &grabber else { continue };
                    let regions = self.list();
                    seen.retain(|id, _| regions.iter().any(|r| &r.id == id));
                    let mut failed = false;
                    for r in &regions {
                        let Ok(img) = g.grab(Some((r.x, r.y, r.w, r.h))) else {
                            failed = true;
                            break;
                        };
                        let fp = img.fingerprint();
                        let now = Instant::now();
                        let s = seen.entry(r.id.clone()).or_insert_with(|| Seen { fp: fp.clone(), baseline: fp.clone(), last_change: now, changes: 0 });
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
                            let (title, msg) = match r.mode {
                                Mode::Still => (format!("{label} has stopped changing"), format!("No change for {} min. It may be done.", r.minutes)),
                                Mode::Change => (format!("{label} changed"), "Something new appeared there.".to_string()),
                            };
                            let a = alerts.clone();
                            rt.spawn(async move {
                                if let Err(e) = a.send(&title, &msg, 4, &["eyes"], Some(port)).await {
                                    eprintln!("alert not sent: {e:#}");
                                }
                            });
                            self.remove(&r.id);
                        }
                    }

                    // Replay: a frame when the screen changed, never of the lock screen.
                    let st = guard.settings();
                    if st.replay && last_replay.elapsed() >= REPLAY_EVERY && !crate::guard::locked() {
                        last_replay = Instant::now();
                        match g.grab(None) {
                            Ok(img) => {
                                let small = img.shrink(REPLAY_WIDTH);
                                let fp = small.fingerprint();
                                if Rgb::difference(&replay_fp, &fp) > 0.001
                                    && let Ok(jpg) = small.jpeg(55)
                                {
                                    let dir = replay_dir();
                                    let _ = std::fs::create_dir_all(&dir);
                                    let _ = std::fs::write(dir.join(format!("{}.jpg", crate::alerts::now_ms())), jpg);
                                    replay_fp = fp;
                                }
                            }
                            Err(_) => failed = true,
                        }
                    }
                    prune += 1;
                    if prune % 60 == 1 {
                        prune_replay(if st.replay { st.replay_hours.max(1) } else { 0 });
                    }
                    if failed {
                        grabber = None; // the display went away (logout): connect again
                    }
                }
            })
            .expect("watch thread");
    }
}

/// Keep `hours` of replay (0 = none).
pub fn prune_replay(hours: u32) {
    let cutoff = crate::alerts::now_ms().saturating_sub(hours as u64 * 3600 * 1000);
    for t in replay_frames() {
        if hours == 0 || t < cutoff {
            let _ = std::fs::remove_file(replay_dir().join(format!("{t}.jpg")));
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
