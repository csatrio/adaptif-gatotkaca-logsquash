//! Exclusive advisory file locks, one holder per file in the whole system (DESIGN.md decisions 122 and 141), built
//! the way SQLite's Unix VFS (`os_unix.c`) builds its locks.
//!
//! - **Unix:** a POSIX record lock (`fcntl(F_SETLK)`) on one byte, SQLite's `RESERVED_BYTE`: the lock of the one
//!   process that writes. POSIX locks belong to the process, so a child process never holds a copy of one, and they
//!   are released when the process ends. The bytes SQLite uses for readers (`PENDING_BYTE`, `SHARED_FIRST`) are
//!   reserved and not locked: readers take no lock. A lock of the whole file (versions up to 0.2.2) covers the
//!   byte, so writers of both kinds exclude each other.
//! - **Windows (and other systems):** `LockFileEx` on the whole file, released with `UnlockFile` before the handle is
//!   closed.
//!
//! POSIX locks have two traps, both handled as SQLite does, by a process-wide table of the locked files keyed by
//! file identity (SQLite's `unixInodeInfo`), guarded by one mutex:
//!
//! - Two locks of one process never conflict: a second lock of a file this process holds would succeed. The table
//!   answers [`Error::Locked`] for it instead.
//! - Closing *any* handle of a file releases every lock of the process on it. So a handle of a locked file is never
//!   closed while the lock is held: one that was opened by mistake is kept in the table and closed with the lock
//!   (SQLite's list of unused descriptors), and the handle of a lock is closed inside the mutex, after its unlock, so
//!   that a new lock of the same file cannot be taken before the close and lost by it. Code outside the crate that
//!   opens and closes a lock file releases the lock (do not touch the files of a store by hand).
//!
//! A lock is only returned for the file that the path names: a file that was deleted or replaced between its open and
//! its lock (see [`FileLock::remove`]) is unlocked again and the path is tried again.
//!
//! The table mutex is a leaf: nothing else is locked while it is held, and it is held only for the open, lock, unlock
//! and close of one file.

use crate::error::{Error, Result};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// SQLite's lock bytes (`os.h`). A reader protocol would lock `PENDING_BYTE` and the `SHARED_SIZE` bytes from
/// `SHARED_FIRST`; today only the writer's byte is used.
#[cfg(unix)]
#[allow(dead_code)] // the reader bytes are reserved, see the module documentation
pub(crate) const PENDING_BYTE: u64 = 0x4000_0000;
/// The byte a writer locks.
#[cfg(unix)]
pub(crate) const RESERVED_BYTE: u64 = 0x4000_0001;
#[cfg(unix)]
#[allow(dead_code)]
pub(crate) const SHARED_FIRST: u64 = 0x4000_0002;
#[cfg(unix)]
#[allow(dead_code)]
pub(crate) const SHARED_SIZE: u64 = 510;

/// How many times a lock file that was deleted or replaced while it was being locked is tried again.
const REPLACED_RETRIES: usize = 3;

/// The identity of a file: device and inode on Unix, volume serial number and file index on Windows, the canonical
/// path elsewhere (where a file replaced under the same name is not told apart).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    #[cfg(unix)]
    Inode(u64, u64),
    #[cfg(windows)]
    FileId(u64, u64),
    #[cfg(not(any(unix, windows)))]
    Path(PathBuf),
}

/// A file this process holds the lock of.
struct Inode {
    /// The handle the lock was taken through. Kept here so that it is closed with the entry, inside the table mutex.
    _file: Arc<File>,
    /// Handles opened on the file while it was locked. Closing one would release the lock, so they wait here until
    /// the lock is released.
    unused: Vec<File>,
}

type Table = HashMap<Key, Inode>;

/// The locks held by this process.
static TABLE: Mutex<Option<Table>> = Mutex::new(None);

fn table() -> MutexGuard<'static, Option<Table>> {
    // the table stays consistent when a holder panics: every change to it is a single insert, push or remove
    TABLE.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(unix)]
fn key_of_path(path: &Path) -> std::io::Result<Key> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path)?;
    Ok(Key::Inode(meta.dev(), meta.ino()))
}

#[cfg(unix)]
fn key_of_file(file: &File, _path: &Path) -> std::io::Result<Key> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok(Key::Inode(meta.dev(), meta.ino()))
}

/// The file the path names now, through a handle of its own. On Windows a lock belongs to the handle it was taken
/// through, so opening and closing another handle releases nothing (unlike POSIX, see K2). The handle asks for no
/// access, so it conflicts with no other open.
#[cfg(windows)]
fn key_of_path(path: &Path) -> std::io::Result<Key> {
    use std::os::windows::fs::OpenOptionsExt;
    key_of_file(&OpenOptions::new().access_mode(0).open(path)?, path)
}

/// The file the handle is open on, whatever the path names now: a file deleted and created again under the same
/// name has another index (K3).
#[cfg(windows)]
fn key_of_file(file: &File, _path: &Path) -> std::io::Result<Key> {
    let info = winapi_util::file::information(file)?;
    Ok(Key::FileId(info.volume_serial_number(), info.file_index()))
}

#[cfg(not(any(unix, windows)))]
fn key_of_path(path: &Path) -> std::io::Result<Key> {
    Ok(Key::Path(std::fs::canonicalize(path)?))
}

#[cfg(not(any(unix, windows)))]
fn key_of_file(_file: &File, path: &Path) -> std::io::Result<Key> {
    key_of_path(path)
}

/// Sets (`F_WRLCK`) or clears (`F_UNLCK`) the writer's byte without waiting. `Ok(false)`: another process holds it.
#[cfg(unix)]
fn set_writer_byte(file: &File, lock: bool) -> std::io::Result<bool> {
    use nix::errno::Errno;
    use nix::fcntl::{FcntlArg, fcntl};
    use nix::libc;
    let kind = if lock { libc::F_WRLCK } else { libc::F_UNLCK };
    // the casts: the types of these constants and fields differ between systems
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::unnecessary_cast)]
    let region = libc::flock {
        l_type: kind as _,
        l_whence: libc::SEEK_SET as _,
        l_start: RESERVED_BYTE as libc::off_t,
        l_len: 1,
        l_pid: 0,
        #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
        l_sysid: 0,
    };
    loop {
        match fcntl(file, FcntlArg::F_SETLK(&region)) {
            Ok(_) => return Ok(true),
            // POSIX allows either for a lock held elsewhere
            Err(Errno::EAGAIN | Errno::EACCES) => return Ok(false),
            Err(Errno::EINTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(unix)]
fn try_lock_file(file: &File) -> std::io::Result<bool> {
    set_writer_byte(file, true)
}

#[cfg(unix)]
fn unlock_file(file: &File) {
    // nothing to do about a failure: the close that follows releases the lock too
    let _ = set_writer_byte(file, false);
}

#[cfg(not(unix))]
fn try_lock_file(file: &File) -> std::io::Result<bool> {
    use crate::helpers::fs4;
    match fs4::try_lock(file) {
        Ok(()) => Ok(true),
        Err(fs4::TryLockError::WouldBlock) => Ok(false),
        Err(fs4::TryLockError::Error(e)) => Err(e),
    }
}

#[cfg(not(unix))]
fn unlock_file(file: &File) {
    // explicit: Windows releases the lock of a closed handle only after a while
    let _ = crate::helpers::fs4::unlock(file);
}

/// An exclusive lock on a file, held until dropped.
pub(crate) struct FileLock {
    key: Key,
    /// `Some` until the drop, which closes it inside the table mutex.
    file: Option<Arc<File>>,
    path: PathBuf,
}

impl FileLock {
    /// Locks `path` (created if missing) without waiting. Fails with [`Error::Locked`] if any process, this one
    /// included, holds it.
    pub(crate) fn try_lock(path: &Path) -> Result<Self> {
        let mut guard = table();
        let table = guard.get_or_insert_with(HashMap::new);
        for _ in 0..REPLACED_RETRIES {
            // Never lock a file this process has locked: the second lock would succeed (see the module documentation).
            match key_of_path(path) {
                Ok(key) if table.contains_key(&key) => return Err(Error::Locked),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
            let key = key_of_file(&file, path)?;
            if let Some(held) = table.get_mut(&key) {
                // The path named another file a moment ago (replaced by hand): this handle must stay open as long as the
                // lock is held, closing it would release the lock.
                held.unused.push(file);
                return Err(Error::Locked);
            }
            // From here on closing `file` is safe: this process holds no lock on it, or only the one taken below.
            if !try_lock_file(&file)? {
                return Err(Error::Locked);
            }
            // The lock is only worth something on the file the path names: a holder may have deleted it between the
            // open and the lock (`FileLock::remove`), and the next process would lock a new file of the same name.
            match key_of_path(path) {
                Ok(now) if now == key => {
                    let file = Arc::new(file);
                    table.insert(key.clone(), Inode { _file: file.clone(), unused: Vec::new() });
                    return Ok(Self { key, file: Some(file), path: path.to_path_buf() });
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    unlock_file(&file);
                    return Err(e.into());
                }
            }
            unlock_file(&file);
            // `file` closes here, inside the mutex, and the path is tried again
        }
        Err(Error::Io(std::io::Error::other("the lock file keeps being replaced")))
    }

    /// The handle the lock was taken through: the only one to read or write the file with.
    pub(crate) fn file(&self) -> &File {
        self.file.as_ref().expect("the handle is only taken by the drop")
    }

    /// Deletes the file, then releases the lock; errors are ignored (Windows may refuse). A process that opened the
    /// file before the deletion finds it gone when it has the lock, and starts over with the path.
    pub(crate) fn remove(self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let mut guard = table();
        let held = guard.as_mut().and_then(|table| table.remove(&self.key));
        if let Some(file) = &self.file {
            unlock_file(file);
        }
        // Every handle of the file closes here, inside the mutex: a lock of the same file taken by this process after
        // the mutex is released cannot be released by a late close of one of them.
        drop(held);
        self.file = None;
        drop(guard);
    }
}
