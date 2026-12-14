//! Ensure only one desktop window runs for a user at a time.
//!
//! Uses `std::fs::File::try_lock` on `foundling.lock` in
//! [`crate::runlog::state_dir`] (`flock` on Unix, `LockFileEx` on Windows),
//! so the OS releases the lock automatically if the process crashes or is
//! killed. Fails open if the state folder isn't writable or locking isn't
//! supported on that filesystem.

use std::fs::{File, TryLockError};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

const LOCK_FILE: &str = "foundling.lock";

/// Keeps the exclusive lock file open until the window exits.
#[derive(Debug)]
pub struct InstanceGuard {
    _file: File,
}

/// Result of attempting to claim the single-instance lock.
#[derive(Debug)]
pub enum LockOutcome {
    Acquired(InstanceGuard),
    AlreadyRunning,
    Unavailable,
}

/// Try to lock the default user state directory's `foundling.lock`.
pub fn acquire() -> LockOutcome {
    let Some(dir) = crate::runlog::state_dir() else {
        return LockOutcome::Unavailable;
    };
    acquire_at(&dir.join(LOCK_FILE))
}

/// Try to lock `path`, creating its parent directory if needed.
pub fn acquire_at(path: &Path) -> LockOutcome {
    if let Some(dir) = path.parent() {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        if let Err(e) = b.create(dir) {
            log::warn!("couldn't create state folder {}: {e}", dir.display());
            return LockOutcome::Unavailable;
        }
    }
    let mut o = std::fs::OpenOptions::new();
    o.read(true).write(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut file = match o.open(path) {
        Ok(f) => f,
        Err(e) => {
            log::warn!("couldn't open instance lock {}: {e}", path.display());
            return LockOutcome::Unavailable;
        }
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.set_len(0);
            let _ = file.seek(SeekFrom::Start(0));
            let _ = writeln!(file, "{}", std::process::id());
            let _ = file.flush();
            LockOutcome::Acquired(InstanceGuard { _file: file })
        }
        Err(TryLockError::WouldBlock) => LockOutcome::AlreadyRunning,
        Err(TryLockError::Error(e)) => {
            log::warn!("couldn't lock {}: {e}", path.display());
            LockOutcome::Unavailable
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn second_lock_sees_already_running_until_first_drops() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("state").join(LOCK_FILE);

        let guard = match acquire_at(&lock) {
            LockOutcome::Acquired(g) => g,
            other => panic!("expected first lock to succeed, got {other:?}"),
        };
        assert!(matches!(acquire_at(&lock), LockOutcome::AlreadyRunning));

        drop(guard);
        assert!(matches!(acquire_at(&lock), LockOutcome::Acquired(_)));
    }
}
