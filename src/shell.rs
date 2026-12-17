//! Rescue shell: a terminal in the page, for when the desktop itself is the problem (GNOME's
//! crash screen, a frozen picture) and there is no SSH app at hand.
//!
//! It is your login shell on a pseudo-terminal, as your user, the same reach the remote desktop
//! already gives a signed-in device. Closing the page hangs it up. A switch in the Spark tab
//! turns it off.

use std::{
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Result, bail};
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;

const MAX_SHELLS: usize = 4;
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

fn winsize(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize { ws_row: rows.clamp(2, 500), ws_col: cols.clamp(10, 1000), ws_xpixel: 0, ws_ypixel: 0 }
}

fn resize(master: &OwnedFd, cols: u16, rows: u16) {
    let ws = winsize(cols, rows);
    // SAFETY: TIOCSWINSZ reads one winsize from a valid pointer; the fd is a pty master we own.
    unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) };
}

/// Start the login shell on a new pseudo-terminal: (master side, child).
fn spawn(cols: u16, rows: u16) -> Result<(OwnedFd, std::process::Child)> {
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
    let home = std::env::var_os("HOME").unwrap_or_else(|| "/".into());
    let mut cmd = Command::new(login_shell());
    cmd.arg("-l")
        .current_dir(&home)
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    // SAFETY: only async-signal-safe calls between fork and exec: a new session, with the
    // terminal (now stdin) as its controlling terminal.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn()?;
    Ok((master, child))
}

#[derive(Deserialize)]
#[serde(tag = "t")]
enum Ctl {
    #[serde(rename = "size")]
    Size { cols: u16, rows: u16 },
}

/// One terminal over a WebSocket: binary messages carry the bytes both ways, {"t":"size"}
/// resizes, and {"t":"exit","code":N} says the shell ended.
pub async fn session(sock: WebSocket, who: String, cols: u16, rows: u16) {
    let (mut sink, mut stream) = sock.split();
    let say = |v: serde_json::Value| Message::Text(v.to_string().into());
    let Some(_slot) = Slot::take() else {
        let _ = sink.send(say(json!({ "t": "error", "msg": format!("{MAX_SHELLS} shells are open already: close one first.") }))).await;
        return;
    };
    let (master, mut child) = match spawn(cols, rows) {
        Ok(p) => p,
        Err(e) => {
            let _ = sink.send(say(json!({ "t": "error", "msg": format!("{e:#}") }))).await;
            return;
        }
    };
    let pid = child.id() as i32;
    eprintln!("shell opened from {who}");
    let (Ok(rfd), Ok(wfd)) = (master.try_clone(), master.try_clone()) else {
        // SAFETY: signalling the process group we just created.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
        let _ = child.wait();
        return;
    };
    let stop = Arc::new(AtomicBool::new(false));

    // Output: read the terminal, polling so the thread also ends when we stop (a background job
    // may keep the terminal open after the shell is gone).
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
    let st = stop.clone();
    std::thread::spawn(move || {
        let mut f = File::from(rfd);
        let mut buf = vec![0u8; 16384];
        while !st.load(Ordering::Relaxed) {
            let mut p = libc::pollfd { fd: f.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            let n = unsafe { libc::poll(&mut p, 1, 200) };
            if n == 0 || (n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted) {
                continue;
            }
            match f.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if out_tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    // Input: written on its own thread, as a busy program may not read for a while.
    let (in_tx, in_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut f = File::from(wfd);
        for b in in_rx {
            if f.write_all(&b).is_err() {
                break;
            }
        }
    });
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<Option<i32>>();
    let exited = Arc::new(AtomicBool::new(false));
    let ex = exited.clone();
    std::thread::spawn(move || {
        let code = child.wait().ok().and_then(|s| s.code());
        ex.store(true, Ordering::SeqCst);
        let _ = exit_tx.send(code);
    });

    let mut exit_rx = Some(exit_rx);
    loop {
        tokio::select! {
            out = out_rx.recv() => match out {
                Some(b) => {
                    if sink.send(Message::Binary(b.into())).await.is_err() {
                        break;
                    }
                }
                None => {
                    // The terminal closed: the shell has ended.
                    let code = match exit_rx.take() {
                        Some(rx) => tokio::time::timeout(Duration::from_secs(2), rx).await.ok().and_then(Result::ok).flatten(),
                        None => None,
                    };
                    let _ = sink.send(say(json!({ "t": "exit", "code": code }))).await;
                    let _ = sink.close().await;
                    break;
                }
            },
            m = stream.next() => match m {
                Some(Ok(Message::Binary(b))) => {
                    let _ = in_tx.send(b.to_vec());
                }
                Some(Ok(Message::Text(t))) => {
                    if let Ok(Ctl::Size { cols, rows }) = serde_json::from_str(t.as_str()) {
                        resize(&master, cols, rows);
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
        }
    }

    stop.store(true, Ordering::Relaxed);
    drop(in_tx);
    if !exited.load(Ordering::SeqCst) {
        // Hang up, as closing a terminal window does; whatever ignores that is ended in 3 s.
        // SAFETY: signalling the shell's own process group.
        unsafe { libc::kill(-pid, libc::SIGHUP) };
        let ex = exited.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            if !ex.load(Ordering::SeqCst) {
                // SAFETY: as above.
                unsafe { libc::kill(-pid, libc::SIGKILL) };
            }
        });
    }
    drop(master);
    eprintln!("shell from {who} closed");
}
