//! H.264 video mode: frames go to ffmpeg (NVENC on the GPU, or x264 as a
//! fallback) and come back as FLV, whose tags say exactly where each frame
//! ends, so a frame is forwarded the moment it is encoded. The browser decodes
//! it with WebCodecs.
//!
//! Messages: [3] avcC (decoder config, starts a new stream)
//!           [4] [u8 keyframe] AVCC frame data

use std::{
    io::{Read, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::OnceLock,
    thread::JoinHandle,
};

use anyhow::{Context, Result, bail};
use axum::extract::ws::Message;
use tokio::sync::mpsc::Sender;

const MSG_VIDEO_CONFIG: u8 = 3;
const MSG_VIDEO_FRAME: u8 = 4;

/// Which encoder works on this machine (checked once).
fn codec() -> Result<&'static [&'static str]> {
    static CHOICE: OnceLock<Option<&'static [&'static str]>> = OnceLock::new();
    const NVENC: &[&str] = &[
        "-c:v", "h264_nvenc", "-preset", "p2", "-tune", "ull", "-zerolatency", "1", "-delay", "0", "-bf", "0",
        "-rc", "vbr", "-cq", "23", "-b:v", "12M", "-maxrate", "30M", "-bufsize", "4M", "-profile:v", "high",
    ];
    const X264: &[&str] = &[
        "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-crf", "23", "-maxrate", "30M",
        "-bufsize", "4M", "-pix_fmt", "yuv420p", "-profile:v", "high",
    ];
    let works = |args: &[&str]| {
        Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "color=black:s=256x256", "-frames:v", "1"])
            .args(args)
            .args(["-f", "null", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    let choice = *CHOICE.get_or_init(|| {
        let c = [NVENC, X264].into_iter().find(|a| works(a));
        eprintln!("video encoder: {}", c.map_or("none (is ffmpeg installed?)", |c| c[1]));
        c
    });
    choice.context("no H.264 encoder: install ffmpeg (with NVENC or libx264)")
}

pub struct Encoder {
    child: Child,
    stdin: Option<ChildStdin>,
    reader: Option<JoinHandle<()>>,
}

impl Encoder {
    /// `half`: encode at half width and height (data saver); the browser scales it back up.
    pub fn start(w: usize, h: usize, fps: u32, half: bool, out: Sender<Message>) -> Result<Self> {
        let codec = codec()?;
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-hide_banner", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "bgr0"])
            .args(["-s", &format!("{w}x{h}"), "-r", &fps.to_string(), "-i", "pipe:0", "-fps_mode", "passthrough"]);
        if half {
            cmd.args(["-vf", "scale=trunc(iw/4)*2:trunc(ih/4)*2:flags=area"]);
        } else if w % 2 == 1 || h % 2 == 1 {
            cmd.args(["-vf", "crop=trunc(iw/2)*2:trunc(ih/2)*2:0:0"]);
        }
        cmd.args(codec)
            // Frames are only sent when the screen changes: never force a keyframe by count.
            .args(["-g", "100000", "-flush_packets", "1", "-f", "flv", "pipe:1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = cmd.spawn().context("cannot start ffmpeg")?;
        let stdout = child.stdout.take().context("no ffmpeg stdout")?;
        let stdin = child.stdin.take();
        let reader = std::thread::Builder::new()
            .name("video-out".into())
            .spawn(move || {
                if let Err(e) = read_flv(stdout, &out) {
                    eprintln!("video: {e:#}");
                }
            })
            .context("spawn video reader")?;
        Ok(Self { child, stdin, reader: Some(reader) })
    }

    pub fn write(&mut self, frame: &[u8]) -> Result<()> {
        let stdin = self.stdin.as_mut().context("encoder closed")?;
        stdin.write_all(frame).context("ffmpeg exited")?;
        Ok(())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.stdin = None; // EOF
        let _ = self.child.kill();
        let _ = self.child.wait(); // reap, so no zombie is left
        // The reader sees EOF now and exits by itself. Not joined: it could be
        // waiting on a stalled client, and capture must never wait on that.
        drop(self.reader.take());
    }
}

fn read_exact_or_eof(r: &mut impl Read, buf: &mut [u8]) -> Result<bool> {
    match r.read_exact(buf) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Parse FLV tags from ffmpeg and forward H.264 config and frames.
fn read_flv(mut r: impl Read, out: &Sender<Message>) -> Result<()> {
    let mut header = [0u8; 13]; // FLV header (9) + first PreviousTagSize (4)
    if !read_exact_or_eof(&mut r, &mut header)? {
        return Ok(());
    }
    if &header[..3] != b"FLV" {
        bail!("ffmpeg did not produce FLV");
    }
    let mut data = Vec::new();
    loop {
        let mut tag = [0u8; 11];
        if !read_exact_or_eof(&mut r, &mut tag)? {
            return Ok(());
        }
        let size = u32::from_be_bytes([0, tag[1], tag[2], tag[3]]) as usize;
        if size > 64 << 20 {
            bail!("bad FLV tag size {size}");
        }
        data.resize(size + 4, 0); // + PreviousTagSize
        if !read_exact_or_eof(&mut r, &mut data)? {
            return Ok(());
        }
        // Video tag: [frame type << 4 | codec 7] [AVC packet type] [composition time x3] payload
        if tag[0] != 9 || size < 5 || data[0] & 0x0f != 7 {
            continue;
        }
        let payload = &data[5..size];
        let msg = match data[1] {
            0 => [&[MSG_VIDEO_CONFIG][..], payload].concat(),
            1 => [&[MSG_VIDEO_FRAME, (data[0] >> 4 == 1) as u8][..], payload].concat(),
            _ => continue,
        };
        if out.blocking_send(Message::Binary(msg.into())).is_err() {
            return Ok(()); // client gone
        }
    }
}
