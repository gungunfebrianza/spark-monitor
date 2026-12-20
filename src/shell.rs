//! Rescue shell: a terminal in the page, for when the desktop itself is the problem (GNOME's
//! crash screen, a frozen picture) and there is no SSH app at hand.
//!
//! Runs fully asynchronously over a non-blocking PTY (`tokio::io::unix::AsyncFd`) — zero OS
//! threads spawned per shell, deterministic teardown with no leaked fds or PID-reuse races.
//! Supports an optional `persist` mode (attaching/creating a `tmux` session if available) so
//! flaky mobile links don't lose a running command.

use std::{
    collections::VecDeque,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::CommandExt as _,
    },
    path::Path,
    process::Stdio,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use anyhow::{Result, bail};
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::io::unix::AsyncFd;

const MAX_SHELLS: usize = 4;
const MAX_WRITE_QUEUE: usize = 1 << 20;
static OPEN: AtomicUsize = AtomicUsize::new(0);

/// Counts an open shell; gone when dropped.
struct Slot;
impl Slot {
    fn take() -> Option<Self> {
        (OPEN.fetch_add(1, Ordering::SeqCst) < MAX_SHELLS).then_some(Slot).or_else(|| {
            OPEN.fetch_sub(1, Ordering::SeqCst);
            None
        })
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        OPEN.fetch_sub(1, Ordering::SeqCst);
    }
}

fn login_shell() -> String {
    std::env::var("SHELL").ok().filter(|s| s.starts_with('/') && Path::new(s).exists()).unwrap_or_else(|| {
        if Path::new("/bin/bash").exists() { "/bin/bash" } else { "/bin/sh" }.to_string()
    })
}

fn has_tmux() -> bool {
    std::env::var_os("PATH")
        .and_then(|p| p.to_str().map(str::to_owned))
        .is_some_and(|p| p.split(':').any(|d| Path::new(d).join("tmux").exists()))
}

fn winsize(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize { ws_row: rows.clamp(2, 500), ws_col: cols.clamp(10, 1000), ws_xpixel: 0, ws_ypixel: 0 }
}

fn resize(master: &OwnedFd, cols: u16, rows: u16) {
    let ws = winsize(cols, rows);
    // SAFETY: TIOCSWINSZ reads one winsize from a valid pointer; the fd is a pty master we own.
    unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) };
}

fn set_nonblock(fd: &OwnedFd) -> Result<()> {
    // SAFETY: standard F_GETFL/F_SETFL on an owned descriptor.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            bail!("O_NONBLOCK failed: {}", std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Start the login shell (or persistent tmux session) on a non-blocking pseudo-terminal.
fn spawn(cols: u16, rows: u16, persist: bool) -> Result<(AsyncFd<OwnedFd>, tokio::process::Child, bool)> {
    let (mut m, mut s) = (-1, -1);
    let ws = winsize(cols, rows);
    // SAFETY: openpty writes two fds; name and termios are optional (null).
    if unsafe { libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null(), &ws) } != 0 {
        bail!("no pseudo-terminal: {}", std::io::Error::last_os_error());
    }
    // SAFETY: both fds were just opened and are owned here.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) };
    // The shell must not inherit the master side.
    // SAFETY: setting FD_CLOEXEC on an fd we own.
    unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    set_nonblock(&master)?;

    let home = std::env::var_os("HOME").unwrap_or_else(|| "/".into());
    let use_tmux = persist && has_tmux();
    let mut std_cmd = if use_tmux {
        let mut c = std::process::Command::new("tmux");
        c.args(["new-session", "-A", "-s", "spark-rescue"]);
        c
    } else {
        let mut c = std::process::Command::new(login_shell());
        c.arg("-l");
        c
    };
    std_cmd
        .current_dir(&home)
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    // SAFETY: only async-signal-safe calls between fork and exec: a new session, with the
    // terminal (now stdin) as its controlling terminal.
    unsafe {
        std_cmd.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = tokio::process::Command::from(std_cmd).spawn()?;
    // SAFETY: `master` is an `OwnedFd` moved into and owned by the `AsyncFd`, so it stays open for its full lifetime.
    let async_master = unsafe { AsyncFd::register(master) }?;
    Ok((async_master, child, use_tmux))
}

fn read_nonblock(fd: &OwnedFd, buf: &mut [u8]) -> std::io::Result<usize> {
    // SAFETY: valid owned fd and valid mutable slice.
    let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 { Err(std::io::Error::last_os_error()) } else { Ok(n as usize) }
}

fn write_nonblock(fd: &OwnedFd, buf: &[u8]) -> std::io::Result<usize> {
    // SAFETY: valid owned fd and valid slice.
    let n = unsafe { libc::write(fd.as_raw_fd(), buf.as_ptr().cast(), buf.len()) };
    if n < 0 { Err(std::io::Error::last_os_error()) } else { Ok(n as usize) }
}

#[derive(Deserialize)]
#[serde(tag = "t")]
enum Ctl {
    #[serde(rename = "size")]
    Size { cols: u16, rows: u16 },
}

/// One terminal over a WebSocket: binary messages carry the bytes both ways, {"t":"size"}
/// resizes, and {"t":"exit","code":N} says the shell ended.
pub async fn session(sock: WebSocket, who: String, cols: u16, rows: u16, persist: bool) {
    let (mut sink, mut stream) = sock.split();
    let say = |v: serde_json::Value| Message::Text(v.to_string().into());
    let Some(_slot) = Slot::take() else {
        let _ = sink.send(say(json!({ "t": "error", "msg": format!("{MAX_SHELLS} shells are open already: close one first.") }))).await;
        return;
    };
    let (master, mut child, using_tmux) = match spawn(cols, rows, persist) {
        Ok(p) => p,
        Err(e) => {
            let _ = sink.send(say(json!({ "t": "error", "msg": format!("{e:#}") }))).await;
            return;
        }
    };
    let pid = child.id().unwrap_or(0) as i32;
    let pfd = (pid > 0).then(|| crate::sys::PidFd::open(pid as u32)).flatten();
    eprintln!("shell opened from {who}{}", if using_tmux { " (tmux)" } else { "" });
    let _ = sink.send(say(json!({ "t": "meta", "tmux": using_tmux }))).await;

    let mut read_buf = vec![0u8; 16384];
    let mut write_q: VecDeque<Vec<u8>> = VecDeque::new();
    let mut write_q_bytes: usize = 0;
    let mut write_off: usize = 0;
    let mut exit_code: Option<Option<i32>> = None;

    loop {
        let has_pending_write = !write_q.is_empty();
        tokio::select! {
            biased;
            // Wait for child exit (only while not yet exited).
            res = child.wait(), if exit_code.is_none() => {
                exit_code = Some(res.ok().and_then(|s| s.code()));
                // Drain any remaining PTY output briefly before sending exit.
                for _ in 0..8 {
                    match read_nonblock(master.get_ref(), &mut read_buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if sink.send(Message::Binary(read_buf[..n].to_vec().into())).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                let code = exit_code.flatten();
                let _ = sink.send(say(json!({ "t": "exit", "code": code }))).await;
                let _ = sink.close().await;
                break;
            }
            // Write queued input bytes to PTY when writable.
            guard = master.writable(), if has_pending_write => {
                let Ok(mut g) = guard else { break };
                match g.try_io(|inner| {
                    while let Some(front) = write_q.front() {
                        match write_nonblock(inner.get_ref(), &front[write_off..]) {
                            Ok(0) => return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "pty closed")),
                            Ok(n) => {
                                write_off += n;
                                write_q_bytes = write_q_bytes.saturating_sub(n);
                                if write_off >= front.len() {
                                    write_q.pop_front();
                                    write_off = 0;
                                }
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    Ok(())
                }) {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => break,
                    Err(_would_block) => {}
                }
            }
            // Read PTY output when readable.
            guard = master.readable() => {
                let Ok(mut g) = guard else { break };
                match g.try_io(|inner| read_nonblock(inner.get_ref(), &mut read_buf)) {
                    Ok(Ok(0)) | Ok(Err(_)) => {
                        // PTY EOF: wait briefly for child exit status.
                        let code = if let Some(c) = exit_code {
                            c
                        } else {
                            tokio::time::timeout(Duration::from_secs(2), child.wait())
                                .await
                                .ok()
                                .and_then(Result::ok)
                                .and_then(|s| s.code())
                        };
                        exit_code = Some(code);
                        let _ = sink.send(say(json!({ "t": "exit", "code": code }))).await;
                        let _ = sink.close().await;
                        break;
                    }
                    Ok(Ok(n)) => {
                        if sink.send(Message::Binary(read_buf[..n].to_vec().into())).await.is_err() {
                            break;
                        }
                    }
                    Err(_would_block) => {}
                }
            }
            // Receive from browser WebSocket.
            m = stream.next() => match m {
                Some(Ok(Message::Binary(b))) => {
                    if write_q_bytes + b.len() <= MAX_WRITE_QUEUE {
                        write_q_bytes += b.len();
                        write_q.push_back(b.to_vec());
                    }
                }
                Some(Ok(Message::Text(t))) => {
                    if let Ok(Ctl::Size { cols, rows }) = serde_json::from_str(t.as_str()) {
                        resize(master.get_ref(), cols, rows);
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
        }
    }

    // Close the master fd immediately so any remaining child receives SIGHUP/EOF.
    drop(master);
    if exit_code.is_none() && pid > 0 {
        // Hang up the process group (for tmux client, this detaches cleanly without killing the session).
        // SAFETY: child has not been reaped yet so its PGID cannot have been reused.
        unsafe { libc::kill(-pid, libc::SIGHUP) };
        tokio::spawn(async move {
            if tokio::time::timeout(Duration::from_secs(3), child.wait()).await.is_err() {
                if !using_tmux {
                    // SAFETY: child still not reaped; PGID is still valid.
                    unsafe { libc::kill(-pid, libc::SIGKILL) };
                    if let Some(fd) = pfd {
                        let _ = fd.send_signal(libc::SIGKILL);
                    }
                } else {
                    let _ = child.kill().await;
                }
                let _ = child.wait().await;
            }
        });
    }
    eprintln!("shell from {who} closed");
}
