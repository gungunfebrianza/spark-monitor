//! Desktop audio: ffmpeg records what the default output device plays (its
//! PulseAudio/PipeWire "monitor") and encodes Opus, or sends raw PCM to
//! browsers without an Opus decoder.
//!
//! One shared `AudioHub` deduplicates `ffmpeg` across multiple listening viewers:
//! started on the first listener, stopped automatically when the last listener leaves.
//!
//! Messages: text {"t":"audio","codec":"opus"|"pcm","rate":48000,"ch":2}
//!           [6] packet (one Opus packet, or 20 ms of s16le stereo)

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use axum::extract::ws::Message;
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::{Notify, broadcast, mpsc::Sender},
};

const MSG_AUDIO: u8 = 6;
const RATE: u32 = 48_000;
/// 20 ms of 16-bit stereo.
const PCM_CHUNK: usize = (RATE as usize / 50) * 2 * 2;
const MAX_OGG_BUF: usize = 2 << 20;

#[derive(Clone)]
enum AudioItem {
    Packet(Message),
    Error(String),
}

struct Shared {
    tx: broadcast::Sender<AudioItem>,
    wake_check: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
}

struct WakeOnDrop(Arc<Notify>);

impl Drop for WakeOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

/// Owns the broadcast receiver and a trailing `WakeOnDrop`: Rust drops fields in declaration
/// order, so `rx` ALWAYS drops (decrementing `receiver_count`) before `_wake` notifies
/// `capture_loop` — even if the spawned task is aborted before its first poll.
struct Sub {
    rx: broadcast::Receiver<AudioItem>,
    _wake: WakeOnDrop,
}

impl Sub {
    /// Taking `&mut self` ensures Rust 2024 captures the entire `Sub` (both `rx` and `_wake`),
    /// never splitting off `_wake` via disjoint field capture.
    async fn recv(&mut self) -> Result<AudioItem, broadcast::error::RecvError> {
        self.rx.recv().await
    }
}

/// Shared audio broadcaster: at most one ffmpeg process per preset,
/// automatically stopped as soon as the last subscriber drops (even during silence).
#[derive(Default)]
pub struct AudioHub {
    monitor: Option<String>,
    slots: [Mutex<Option<Shared>>; PROFILES.len()],
}

// Zero selects PCM. Limit the number of encoders regardless of client input.
const PROFILES: [u16; 6] = [128, 48, 64, 192, 256, 0];

fn profile(opus: bool, kbps: u16) -> usize {
    if !opus {
        return PROFILES.len() - 1;
    }
    PROFILES.iter().position(|&rate| rate != 0 && rate == kbps).unwrap_or(0)
}

impl AudioHub {
    pub fn for_monitor(monitor: String) -> Self {
        Self { monitor: Some(monitor), ..Self::default() }
    }

    /// Subscribe a viewer to desktop audio. Returns a task handle that forwards packets
    /// to `out` (and errors to `misc`) until aborted or the viewer disconnects.
    pub fn subscribe(&self, opus: bool, kbps: u16, out: Sender<Message>, misc: Sender<Message>) -> tokio::task::JoinHandle<()> {
        let index = profile(opus, kbps);
        let kbps = PROFILES[index];
        let slot = &self.slots[index];
        let mut sub = {
            let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
            let alive = guard.as_ref().is_some_and(|s| !s.task.is_finished() && s.tx.receiver_count() > 0);
            let first = if !alive {
                let (tx, rx) = broadcast::channel::<AudioItem>(32);
                let wake_check = Arc::new(Notify::new());
                let (tx_run, wake_run) = (tx.clone(), wake_check.clone());
                let monitor = self.monitor.clone();
                let task = tokio::spawn(async move {
                    if let Err(e) = capture_loop(tx_run.clone(), wake_run, kbps, monitor.as_deref()).await {
                        eprintln!("audio: {e:#}");
                        let _ = tx_run.send(AudioItem::Error(format!("{e:#}")));
                    }
                });
                *guard = Some(Shared { tx, wake_check, task });
                Some(rx)
            } else { None };
            let s = guard.as_ref().expect("just created");
            Sub { rx: first.unwrap_or_else(|| s.tx.subscribe()), _wake: WakeOnDrop(s.wake_check.clone()) }
        };

        tokio::spawn(async move {
            let info = serde_json::json!({ "t": "audio", "codec": if opus { "opus" } else { "pcm" }, "kbps": if opus { kbps } else { 1536 }, "rate": RATE, "ch": 2 });
            if out.send(Message::Text(info.to_string().into())).await.is_err() {
                return;
            }
            loop {
                match sub.recv().await {
                    Ok(AudioItem::Packet(m)) => {
                        // Late audio is useless: drop rather than queue behind a slow link.
                        match out.try_send(m) {
                            Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
                            Err(_) => return,
                        }
                    }
                    Ok(AudioItem::Error(err)) => {
                        let _ = misc.try_send(Message::Text(serde_json::json!({ "t": "audio", "error": err }).to_string().into()));
                        return;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        })
    }
}

// Keep existing outputs (including auto_null) and only create a virtual
// sink when Pulse explicitly reports an empty list.
async fn ensure_output() -> Result<()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = LOCK.lock().await;
    let pactl = |args: &[&str]| {
        let mut cmd = Command::new("pactl");
        cmd.args(args).kill_on_drop(true);
        async move { tokio::time::timeout(std::time::Duration::from_secs(3), cmd.output()).await }
    };
    let Ok(Ok(list)) = pactl(&["list", "short", "sinks"]).await else {
        return Ok(()); // pactl is optional
    };
    if list.status.success() && list.stdout.iter().all(u8::is_ascii_whitespace) {
        let result = pactl(&["load-module", "module-null-sink", "sink_name=spark_monitor", "rate=48000", "channels=2"])
            .await.context("Virtual audio output timed out")??;
        if !result.status.success() {
            bail!("Cannot create virtual output. Check module-null-sink support.");
        }
    }
    Ok(())
}

/// Capture from PulseAudio/PipeWire until all subscribers disconnect or ffmpeg exits.
async fn capture_loop(tx: broadcast::Sender<AudioItem>, wake_check: Arc<Notify>, kbps: u16, monitor: Option<&str>) -> Result<()> {
    if monitor.is_none() { ensure_output().await?; }
    let opus = kbps != 0;
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"])
        // Small capture fragments keep latency low.
        .args(["-f", "pulse", "-fragment_size", &PCM_CHUNK.to_string(), "-i", monitor.unwrap_or("@DEFAULT_MONITOR@")])
        .args(["-ac", "2", "-ar", &RATE.to_string()]);
    if opus {
        cmd.args(["-c:a", "libopus", "-b:a", &format!("{kbps}k"), "-application", "lowdelay", "-frame_duration", "20"])
            .args(["-page_duration", "20000", "-flush_packets", "1", "-f", "ogg", "pipe:1"]);
    } else {
        cmd.args(["-f", "s16le", "pipe:1"]);
    }
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .context("cannot start ffmpeg for audio")?;
    let mut stdout = child.stdout.take().context("no ffmpeg stdout")?;

    let mut ogg = Ogg::default();
    let mut pcm = Vec::new();
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        if tx.receiver_count() == 0 {
            return Ok(()); // last listener left; kill_on_drop terminates ffmpeg
        }
        let n = tokio::select! {
            biased;
            _ = wake_check.notified() => {
                if tx.receiver_count() == 0 {
                    return Ok(());
                }
                continue;
            }
            r = stdout.read(&mut buf) => r?,
        };
        if n == 0 {
            let status = child.wait().await?;
            bail!("audio capture stopped ({status}); check the Spark audio session, pactl and ffmpeg Pulse support");
        }
        let packets = if opus {
            ogg.push(&buf[..n])
        } else {
            pcm.extend_from_slice(&buf[..n]);
            let whole = pcm.len() / PCM_CHUNK * PCM_CHUNK;
            pcm.drain(..whole).collect::<Vec<u8>>().chunks(PCM_CHUNK).map(<[u8]>::to_vec).collect()
        };
        for p in packets {
            if opus && (p.starts_with(b"OpusHead") || p.starts_with(b"OpusTags")) {
                continue;
            }
            let mut msg = Vec::with_capacity(p.len() + 1);
            msg.push(MSG_AUDIO);
            msg.extend_from_slice(&p);
            if tx.send(AudioItem::Packet(Message::Binary(msg.into()))).is_err() {
                return Ok(()); // no listeners left
            }
        }
    }
}

/// Minimal Ogg page parser that yields complete packets.
#[derive(Default)]
struct Ogg {
    buf: Vec<u8>,
    partial: Vec<u8>,
}

impl Ogg {
    fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        if self.buf.len() + data.len() > MAX_OGG_BUF {
            self.buf.clear();
            self.partial.clear();
        }
        self.buf.extend_from_slice(data);
        let mut packets = Vec::new();
        loop {
            if self.buf.len() < 27 {
                break;
            }
            if &self.buf[..4] != b"OggS" {
                // Lost sync: skip to the next page start.
                match self.buf.windows(4).skip(1).position(|w| w == b"OggS") {
                    Some(i) => drop(self.buf.drain(..i + 1)),
                    None => self.buf.clear(),
                }
                self.partial.clear();
                continue;
            }
            let nseg = self.buf[26] as usize;
            if self.buf.len() < 27 + nseg {
                break;
            }
            let body: usize = self.buf[27..27 + nseg].iter().map(|&l| l as usize).sum();
            let end = 27 + nseg + body;
            if self.buf.len() < end {
                break;
            }
            if self.buf[5] & 1 == 0 {
                self.partial.clear(); // not a continuation page
            }
            let mut off = 27 + nseg;
            for i in 0..nseg {
                let l = self.buf[27 + i] as usize;
                self.partial.extend_from_slice(&self.buf[off..off + l]);
                off += l;
                if l < 255 {
                    packets.push(std::mem::take(&mut self.partial));
                }
            }
            if self.partial.len() > 1 << 20 {
                self.partial.clear(); // runaway packet; drop it
            }
            self.buf.drain(..end);
        }
        packets
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_profiles() {
        for rate in [48, 64, 128, 192, 256] {
            assert_eq!(PROFILES[profile(true, rate)], rate);
        }
        assert_eq!(PROFILES[profile(true, 0)], 128);
        assert_eq!(PROFILES[profile(true, 999)], 128);
        assert_eq!(PROFILES[profile(false, 192)], 0);
    }

    fn page(flags: u8, segs: &[u8], body: &[u8]) -> Vec<u8> {
        let mut p = b"OggS".to_vec();
        p.push(0);
        p.push(flags);
        p.extend_from_slice(&[0; 20]);
        p.push(segs.len() as u8);
        p.extend_from_slice(segs);
        p.extend_from_slice(body);
        p
    }

    #[test]
    fn splits_packets_across_pages_and_reads() {
        let big = vec![7u8; 300];
        let mut stream = page(0, &[3, 255], &[[1, 2, 3].as_slice(), &big[..255]].concat());
        stream.extend(page(1, &[45], &big[255..]));
        let mut ogg = Ogg::default();
        let mut got = Vec::new();
        for chunk in stream.chunks(7) {
            got.extend(ogg.push(chunk));
        }
        assert_eq!(got, vec![vec![1, 2, 3], big]);
    }

    #[tokio::test]
    async fn sub_guard_notifies_after_receiver_drops() {
        let (tx, _) = broadcast::channel::<AudioItem>(4);
        let wake = Arc::new(Notify::new());
        let mut sub = Sub { rx: tx.subscribe(), _wake: WakeOnDrop(wake.clone()) };
        assert_eq!(tx.receiver_count(), 1);
        let h = tokio::spawn(async move {
            let _ = sub.recv().await;
        });
        let notified = wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        // Aborting even before the task's first poll must drop `rx` first and then fire `wake`.
        h.abort();
        tokio::time::timeout(std::time::Duration::from_secs(1), notified).await.expect("wake fired");
        assert_eq!(tx.receiver_count(), 0);
    }
}
