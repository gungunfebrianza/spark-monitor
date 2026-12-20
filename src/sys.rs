//! Small OS helpers: waking a thread that sleeps in poll(2).

use std::{
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    time::Duration,
};

use anyhow::{Result, bail};

/// An eventfd another thread can poke to interrupt `wait`.
pub struct Waker(OwnedFd);

impl Waker {
    pub fn new() -> Result<Self> {
        // SAFETY: plain syscall; the result is checked before use.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            bail!("eventfd failed: {}", std::io::Error::last_os_error());
        }
        // SAFETY: fd is a fresh descriptor we own.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    pub fn wake(&self) {
        let one: u64 = 1;
        // SAFETY: writes 8 bytes from a valid u64 to our own eventfd.
        unsafe { libc::write(self.0.as_raw_fd(), (&raw const one).cast(), 8) };
    }

    pub fn drain(&self) {
        let mut v: u64 = 0;
        // SAFETY: reads 8 bytes into a valid u64; non-blocking.
        unsafe { libc::read(self.0.as_raw_fd(), (&raw mut v).cast(), 8) };
    }

    pub fn fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// Sleep until one of `fds` is readable or `timeout` passes (None = forever).
pub fn wait(fds: &[RawFd], timeout: Option<Duration>) {
    let mut pfds: Vec<libc::pollfd> = fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
    let ms = timeout.map_or(-1, |t| t.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32);
    // SAFETY: pfds is a valid array of pollfd for its length. EINTR just returns early.
    unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, ms) };
}

pub fn is_tty(fd: RawFd) -> bool {
    // SAFETY: isatty only inspects the descriptor.
    unsafe { libc::isatty(fd) == 1 }
}

pub fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into())
}

/// A kernel file descriptor referring to a specific process instance (Linux 5.3+),
/// immune to PID reuse races when sending signals.
pub struct PidFd(OwnedFd);

impl PidFd {
    pub fn open(pid: u32) -> Option<Self> {
        // SAFETY: pidfd_open takes a pid_t and flags (0 = non-nonblocking, CLOEXEC by default in kernel).
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) } as RawFd;
        if fd < 0 {
            return None;
        }
        // SAFETY: fd is a fresh descriptor returned by pidfd_open.
        Some(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    pub fn send_signal(&self, sig: libc::c_int) -> bool {
        // SAFETY: valid pidfd, null siginfo_t, flags = 0.
        unsafe { libc::syscall(libc::SYS_pidfd_send_signal, self.0.as_raw_fd(), sig, std::ptr::null::<libc::siginfo_t>(), 0u32) == 0 }
    }
}
