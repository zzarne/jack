//! Interprocess locking for the rip lifecycle (WK).
//!
//! Two advisory `flock(2)` locks gate a rip:
//!
//! - the **namespace lock** ([`NAMESPACE_LOCK`], a dotfile in the workdir
//!   root): excludes other Jack instances working in the same workdir;
//! - the **drive lock** ([`drive_lock_name`], device-named, also in the
//!   workdir root): identifies the device a rip holds, so contention on the
//!   same drive is distinguishable from contention on the namespace.
//!
//! Both are acquired in [`crate::session::SessionManager::start`] and
//! *moved into the rip task*, so they are held until the workers and
//! cleanup finish — a close-then-start or retry never races a previous
//! run's locks.
//!
//! Design notes (SAFETY-RULES: no destructive surprises):
//! - `flock` is advisory and per-fd: the lock releases when the fd closes
//!   (task end / drop). The lock file is deliberately **not unlinked** on
//!   release — unlink/recreate would race a concurrent locker (the classic
//!   TOCTOU); a stale dotfile lock is harmless.
//! - The lock file is created without truncation: existing content (if
//!   any) is preserved.
//! - Limitation: the locks live in the workdir root, so exclusion is per
//!   workdir — two instances with *different* workdirs could still target
//!   the same device. The drive lock name still identifies the device for
//!   tooling and for a future shared-location lock.
//! - The per-device gap is covered separately: [`FileLock::lock_blocking`]
//!   on the device node itself, held for a read's duration in
//!   [`crate::pipeline::read_track_to_wav`] — advisory, per-fd, and
//!   device-scoped regardless of workdir.

use std::path::{Path, PathBuf};

/// Name of the namespace lock file (created in the workdir root).
pub const NAMESPACE_LOCK: &str = ".jack.lock";

/// A held advisory lock (`flock` `LOCK_EX | LOCK_NB`). Released when the
/// handle drops (the fd closes); the lock file itself is deliberately kept
/// (no unlink/recreate race).
#[derive(Debug)]
pub struct FileLock {
    path: PathBuf,
    // held open for the lock's lifetime: the flock lives as long as this fd,
    // and closing it (drop) is what releases the lock — never read directly.
    #[allow(dead_code)]
    file: std::fs::File,
}

impl FileLock {
    /// Acquire an exclusive lock on an *existing* file, blocking until it
    /// is free (small-sleep retry). Used for the device node itself: the
    /// lock then covers the read's lifetime and excludes any other holder
    /// of that device — including another workdir, which the workdir-rooted
    /// namespace/drive locks cannot. `Err` on IO failure (e.g. device gone).
    pub fn lock_blocking(path: &Path) -> std::io::Result<FileLock> {
        use std::os::unix::io::AsRawFd;
        let file = std::fs::OpenOptions::new().read(true).open(path)?;
        loop {
            // SAFETY: `file` is a valid open fd; flock(2) LOCK_EX|LOCK_NB
            // takes the exclusive advisory lock for this open file
            // description (released on drop/close).
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(FileLock {
                    path: path.to_path_buf(),
                    file,
                });
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EAGAIN) {
                return Err(err);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// Try to acquire an exclusive, non-blocking lock on `path` (creating
    /// the file if needed, without truncating it). Returns `Ok(None)` on
    /// contention (another holder — not an error); `Err` on IO failures
    /// (e.g. an unwritable directory).
    pub fn try_lock(path: &Path) -> std::io::Result<Option<FileLock>> {
        use std::os::unix::io::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            // no truncate: a lock file may hold content from a previous run;
            // flock(2) does not use the contents, but preserving them avoids
            // any surprise for tooling that inspects the lock file.
            .truncate(false)
            .open(path)?;
        // SAFETY: `file` is a valid open fd for the lifetime of the call;
        // flock(2) with LOCK_EX|LOCK_NB takes an exclusive, non-blocking
        // advisory lock associated with this open file description.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            Ok(Some(FileLock {
                path: path.to_path_buf(),
                file,
            }))
        } else {
            let err = std::io::Error::last_os_error();
            // EAGAIN/EWOULDBLOCK = contention: the lock is simply held by
            // someone else, which is not an IO error.
            if err.raw_os_error() == Some(libc::EAGAIN) {
                Ok(None)
            } else {
                Err(err)
            }
        }
    }

    /// The lock file path (for diagnostics / assertions).
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Lock file name for a drive: `device` sanitized to lowercase
/// alphanumeric with `-` separators (capped), plus a short deterministic
/// FNV-1a hash of the full device string — so distinct devices that
/// sanitize identically (e.g. `/dev/sda1` vs `/dev/sda-1`) never share a
/// lock name, and the name stays filesystem-safe for any device string.
pub fn drive_lock_name(device: &str) -> String {
    let mut safe = String::new();
    let mut dash = false;
    for ch in device.chars().flat_map(|c| c.to_lowercase()) {
        if ch.is_ascii_alphanumeric() {
            safe.push(ch);
            dash = false;
        } else if !dash && !safe.is_empty() {
            safe.push('-');
            dash = true;
        }
    }
    // cap the sanitized part, then trim any trailing dash the cap exposed
    safe.truncate(32);
    while safe.ends_with('-') {
        safe.pop();
    }
    // FNV-1a 32-bit hash of the full device string (deterministic, no deps)
    let mut hash: u32 = 2166136261;
    for b in device.as_bytes() {
        hash ^= *b as u32;
        hash = hash.wrapping_mul(16777619);
    }
    if safe.is_empty() {
        format!(".jack-device-{hash:08x}.lock")
    } else {
        format!(".jack-device-{safe}-{hash:08x}.lock")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_lock_contention_and_release() {
        let dir = crate::fsafety::test_temp_dir("lock-contention");
        let path = dir.join(NAMESPACE_LOCK);
        // first acquisition succeeds
        let a = FileLock::try_lock(&path).unwrap().expect("first lock free");
        assert_eq!(a.path(), path);
        // second acquisition contends (same process, separate fd: flock is
        // per-open-file-description, so this exercises real contention)
        assert!(
            FileLock::try_lock(&path).unwrap().is_none(),
            "a held lock contends"
        );
        // release → free again
        drop(a);
        let b = FileLock::try_lock(&path)
            .unwrap()
            .expect("free after release");
        drop(b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_file_not_truncated_or_unlinked() {
        // the lock file is created/kept without truncation and never
        // unlinked (no unlink/recreate race with a concurrent locker)
        let dir = crate::fsafety::test_temp_dir("lock-keep");
        let path = dir.join(NAMESPACE_LOCK);
        std::fs::write(&path, b"pre-existing").unwrap();
        let held = FileLock::try_lock(&path).unwrap().expect("free");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"pre-existing",
            "existing content preserved (no truncate)"
        );
        drop(held);
        assert!(path.exists(), "lock file kept after release (no unlink)");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drive_lock_names() {
        // deterministic: the same device always yields the same name
        assert_eq!(drive_lock_name("/dev/cdrom"), drive_lock_name("/dev/cdrom"));
        // distinct devices that sanitize identically never share a name
        assert_ne!(drive_lock_name("/dev/sda1"), drive_lock_name("/dev/sda-1"));
        // filesystem-safe shape
        let n = drive_lock_name("/dev/cdrom");
        assert!(
            n.starts_with(".jack-device-") && n.ends_with(".lock"),
            "{n}"
        );
        assert!(n.contains("dev-cdrom"), "{n}");
        // an empty device still yields a valid, unique name
        let e = drive_lock_name("");
        assert!(
            e.starts_with(".jack-device-") && e.ends_with(".lock"),
            "{e}"
        );
    }

    #[test]
    fn lock_blocking_serializes_holders() {
        // the device-node lock: a second holder contends until the first
        // drops (same process, distinct fds — flock is per open file
        // description)
        let dir = crate::fsafety::test_temp_dir("lock-blocking");
        let path = dir.join("devnode");
        std::fs::write(&path, b"x").unwrap();
        let held = FileLock::lock_blocking(&path).unwrap();
        assert!(FileLock::try_lock(&path).unwrap().is_none());
        drop(held);
        assert!(FileLock::try_lock(&path).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
