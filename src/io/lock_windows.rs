//! The writer lock on Windows: an exclusive advisory file lock, one holder per file in the whole system (DESIGN.md
//! decision 226), with `std` alone. It is `lock` for the rest of the crate; Unix has its own `lock.rs`.
//!
//! - **The lock** is `LockFileEx` on the whole file, exclusive and without waiting (`File::try_lock`), released with
//!   `UnlockFile` before the handle is closed. It belongs to the handle, so a second lock in the same process conflicts
//!   like one of another process, and closing another handle releases nothing: none of the POSIX traps of `lock.rs`.
//! - **The file cannot be replaced under a lock.** It is opened without `FILE_SHARE_DELETE`, so while any handle of
//!   this kind is open, nobody can delete or rename it: the path goes on naming the file that was locked.

use crate::error::{Error, Result};
use std::fs::{File, OpenOptions, TryLockError};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_WRITE: u32 = 0x2;
/// The open met a handle that does not share what it asks for: here, one that is deleting the file.
const ERROR_SHARING_VIOLATION: i32 = 32;

/// An exclusive lock on a file, held until dropped.
pub(crate) struct FileLock {
    file: File,
    path: PathBuf,
}

impl FileLock {
    /// Locks `path` (created if missing) without waiting. Fails with [`Error::Locked`] if any process, this one
    /// included, holds it, or is deleting it at this moment.
    pub(crate) fn try_lock(path: &Path) -> Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
        let file = match options.open(path) {
            Ok(file) => file,
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => return Err(Error::Locked),
            Err(e) => return Err(e.into()),
        };
        match file.try_lock() {
            Ok(()) => Ok(Self { file, path: path.to_path_buf() }),
            Err(TryLockError::WouldBlock) => Err(Error::Locked),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }

    /// The handle the lock was taken through: the only one to read or write the file with.
    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    /// Releases the lock, then deletes the file; errors are ignored. Windows refuses the deletion while another
    /// process has the file open to lock it, so a lock file in use is never taken away.
    pub(crate) fn remove(self) {
        let path = self.path.clone();
        drop(self);
        let _ = std::fs::remove_file(path);
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // explicit: Windows releases the lock of a closed handle only after a while
        let _ = self.file.unlock();
    }
}
