//! Desktop audio: ffmpeg records what the default output device plays (its
//! PulseAudio/PipeWire "monitor") and encodes Opus, or sends raw PCM to
//! browsers without an Opus decoder.
//!
//! Messages: text {"t":"audio","codec":"opus"|"pcm","rate":48000,"ch":2}
//!           [6] packet (one Opus packet, or 20 ms of s16le stereo)

use anyhow::{Context, Result, bail};
use axum::extract::ws::Message;
use tokio::{io::AsyncReadExt, process::Command, sync::mpsc::Sender};

const MSG_AUDIO: u8 = 6;
const RATE: u32 = 48_000;
/// 20 ms of 16-bit stereo.
const PCM_CHUNK: usize = (RATE as usize / 50) * 2 * 2;

/// Stream until the client goes away (the future is dropped, which kills ffmpeg) or capture fails.
pub async fn stream(out: Sender<Message>, opus: bool) -> Result<()> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"])
        // Small capture fragments keep latency low.
        .args(["-f", "pulse", "-fragment_size", &PCM_CHUNK.to_string(), "-i", "@DEFAULT_MONITOR@"])
        .args(["-ac", "2", "-ar", &RATE.to_string()]);
    if opus {
        cmd.args(["-c:a", "libopus", "-b:a", "128k", "-application", "lowdelay", "-frame_duration", "20"])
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

    let info = serde_json::json!({ "t": "audio", "codec": if opus { "opus" } else { "pcm" }, "rate": RATE, "ch": 2 });
    out.send(Message::Text(info.to_string().into())).await?;

    let mut ogg = Ogg::default();
    let mut pcm = Vec::new();
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = stdout.read(&mut buf).await?;
        if n == 0 {
            let status = child.wait().await?;
            bail!("audio capture stopped ({status}); is there an audio output device?");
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
            // Late audio is useless: drop it rather than queue behind a slow link.
            match out.try_send(Message::Binary(msg.into())) {
                Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
                Err(_) => return Ok(()),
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
}
