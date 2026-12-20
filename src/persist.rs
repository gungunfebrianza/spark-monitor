//! Crash-safe atomic file persistence, corruption quarantine, and advisory file locking.

use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;

static SEQ: AtomicU64 = AtomicU64::new(0);

/// File identity robust against 1-second mtime granularity: (mtime, inode, len).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId {
    mtime: Option<SystemTime>,
    ino: u64,
    len: u64,
}

pub fn file_id(path: &Path) -> Option<FileId> {
    let m = fs::metadata(path).ok()?;
    Some(FileId { mtime: m.modified().ok(), ino: m.ino(), len: m.len() })
}

/// Atomically write `data` to `path` with POSIX `mode` (e.g. `0o600` or `0o644`):
/// unique sibling temp file -> write_all -> fsync -> rename -> best-effort parent dir fsync.
pub fn atomic_write(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        let dir_mode = if mode & 0o077 == 0 { 0o700 } else { 0o755 };
        fs::DirBuilder::new().recursive(true).mode(dir_mode).create(dir)?;
    }
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    let write_res = (|| -> Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        if let Some(dir) = path.parent()
            && let Ok(d) = File::open(dir)
        {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res.with_context(|| format!("atomic write failed for {}", path.display()))
}

/// Load JSON from `path`, returning `T::default()` if missing. If the file exists but is
/// unreadable/corrupt JSON, quarantine a copy as `.corrupt.<ms>` and log a warning instead of
/// letting a subsequent save silently wipe the evidence.
pub fn load_json_or_default<T: DeserializeOwned + Default>(path: &Path) -> T {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return T::default(),
        Err(e) => {
            eprintln!("persist: could not read {}: {e}", path.display());
            return T::default();
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
            let backup = path.with_file_name(format!("{name}.corrupt.{ms}"));
            let _ = fs::rename(path, &backup);
            eprintln!("persist: corrupt JSON in {} ({e}); moved aside to {}", path.display(), backup.display());
            T::default()
        }
    }
}

/// Exclusive advisory `flock` on a sibling lock file (e.g. CLI `--rotate-token` vs live server).
pub struct FileLock(File);

impl FileLock {
    pub fn acquire(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        let lock_path = path.with_extension("lock");
        let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(&lock_path)?;
        // SAFETY: `f` is a valid open file descriptor; LOCK_EX blocks until acquired.
        let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            anyhow::bail!("flock failed on {}: {}", lock_path.display(), std::io::Error::last_os_error());
        }
        Ok(Self(f))
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid open file descriptor held by this guard.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_and_corrupt_quarantine() {
        let dir = std::env::temp_dir().join(format!("sm-persist-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("cfg.json");

        atomic_write(&p, br#"{"a":1}"#, 0o600).unwrap();
        let m = fs::metadata(&p).unwrap();
        assert_eq!(m.mode() & 0o777, 0o600);
        let v: serde_json::Value = load_json_or_default(&p);
        assert_eq!(v["a"], 1);

        // Corrupt the file and verify it gets quarantined instead of silently lost.
        fs::write(&p, b"{not json").unwrap();
        let v2: serde_json::Map<String, serde_json::Value> = load_json_or_default(&p);
        assert!(v2.is_empty());
        assert!(!p.exists());
        let quarantined = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("cfg.json.corrupt."));
        assert!(quarantined, "corrupt file should be quarantined");

        let _lock = FileLock::acquire(&p).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
