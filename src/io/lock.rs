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
    match fs4::FileExt::try_lock(file) {
        Ok(()) => Ok(true),
        Err(fs4::TryLockError::WouldBlock) => Ok(false),
        Err(fs4::TryLockError::Error(e)) => Err(e),
    }
}

#[cfg(not(unix))]
fn unlock_file(file: &File) {
    // explicit: Windows releases the lock of a closed handle only after a while
    let _ = fs4::FileExt::unlock(file);
}

/// What a test does at a point of `try_lock`, to act as another process (or a person) would in that moment.
#[cfg(test)]
enum Hook {
    /// At `"before open"`: renames `from` to `to`.
    // its one test needs a symbolic link, made on Unix only
    #[cfg_attr(not(unix), allow(dead_code))]
    RenameBeforeOpen { from: PathBuf, to: PathBuf },
    /// At `"after open"`: deletes `victim`, once.
    DeleteAfterOpenOnce { victim: PathBuf, deleted: bool },
    /// At every `"after open"`: deletes `victim`.
    DeleteAfterOpenAlways { victim: PathBuf },
}

#[cfg(test)]
impl Hook {
    fn run(&mut self, point: &str) {
        match self {
            Hook::RenameBeforeOpen { from, to } if point == "before open" => {
                let _ = std::fs::rename(from, to);
            }
            Hook::DeleteAfterOpenOnce { victim, deleted } if point == "after open" && !*deleted => {
                std::fs::remove_file(victim).unwrap();
                *deleted = true;
            }
            Hook::DeleteAfterOpenAlways { victim } if point == "after open" => std::fs::remove_file(victim).unwrap(),
            _ => {}
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Called with `"before open"` and `"after open"` while a lock file is being locked.
    static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn hook(point: &str) {
    // taken out while it runs, so that it may lock files itself
    let taken = HOOK.with(|hook| hook.borrow_mut().take());
    if let Some(mut h) = taken {
        h.run(point);
        HOOK.with(|hook| {
            hook.borrow_mut().get_or_insert(h);
        });
    }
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
            #[cfg(test)]
            hook("before open");
            let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
            #[cfg(test)]
            hook("after open");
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write as _};
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

    #[test]
    fn a_second_lock_in_the_same_process_is_refused_and_a_drop_releases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let first = FileLock::try_lock(&path).unwrap();
        assert!(matches!(FileLock::try_lock(&path), Err(Error::Locked)));
        // the refused attempt did not open and close a handle: the lock is still held
        assert!(matches!(FileLock::try_lock(&path), Err(Error::Locked)));
        drop(first);
        let again = FileLock::try_lock(&path).unwrap();
        drop(again);
    }

    #[test]
    fn the_content_is_read_and_written_through_the_lock() {
        use std::io::{Read, Seek, SeekFrom, Write};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let lock = FileLock::try_lock(&path).unwrap();
        let mut file = lock.file();
        file.write_all(b"owner").unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "owner");
        assert!(matches!(FileLock::try_lock(&path), Err(Error::Locked)));
        lock.remove();
        assert!(!path.exists());
        FileLock::try_lock(&path).unwrap();
    }

    /// Not a test: the body of the child processes of the tests below. `probe` answers each line on its input with
    /// whether it could take the lock (`free`) or not (`held`); `old` holds a lock of the whole file, as versions up to
    /// 0.2.2 took it, until its input closes.
    #[test]
    fn child_process_entry() {
        let Ok(spec) = std::env::var("LSQ_LOCK_CHILD") else { return };
        let (role, path) = spec.split_once(':').unwrap();
        let path = Path::new(path);
        let mut out = std::io::stdout();
        match role {
            "probe" => {
                for line in std::io::stdin().lock().lines() {
                    line.unwrap();
                    let answer = match FileLock::try_lock(path) {
                        Ok(_) => "free",
                        Err(Error::Locked) => "held",
                        Err(e) => panic!("{e}"),
                    };
                    writeln!(out, "LSQ {answer}").unwrap();
                    out.flush().unwrap();
                }
            }
            #[cfg(unix)]
            "old" => {
                use nix::fcntl::{FcntlArg, fcntl};
                use nix::libc;
                let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).unwrap();
                #[allow(clippy::unnecessary_cast)]
                let whole = libc::flock {
                    l_type: libc::F_WRLCK as _,
                    l_whence: libc::SEEK_SET as _,
                    l_start: 0,
                    l_len: 0,
                    l_pid: 0,
                    #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
                    l_sysid: 0,
                };
                fcntl(&file, FcntlArg::F_SETLK(&whole)).unwrap();
                writeln!(out, "LSQ held").unwrap();
                out.flush().unwrap();
                for line in std::io::stdin().lock().lines() {
                    line.unwrap();
                }
            }
            other => panic!("unknown child role {other}"),
        }
    }

    struct ChildProcess {
        child: Child,
        input: Option<ChildStdin>,
        output: BufReader<ChildStdout>,
    }

    impl ChildProcess {
        fn spawn(role: &str, path: &Path) -> Self {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "io::lock::tests::child_process_entry", "--test-threads=1", "--nocapture"])
                .env("LSQ_LOCK_CHILD", format!("{role}:{}", path.display()))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let (input, output) = (child.stdin.take(), BufReader::new(child.stdout.take().unwrap()));
            Self { child, input, output }
        }

        /// The next answer of the child (lines of the test harness are skipped).
        fn answer(&mut self) -> String {
            loop {
                let mut line = String::new();
                assert!(self.output.read_line(&mut line).unwrap() > 0, "the child process ended");
                // the first answer follows the harness's "test <name> ... " on the same line
                if let Some((_, answer)) = line.trim().rsplit_once("LSQ ") {
                    return answer.to_owned();
                }
            }
        }

        fn ask(&mut self) -> String {
            let input = self.input.as_mut().unwrap();
            input.write_all(b"?\n").unwrap();
            input.flush().unwrap();
            self.answer()
        }
    }

    impl Drop for ChildProcess {
        fn drop(&mut self) {
            self.input = None; // the child ends when its input closes
            let _ = self.child.wait();
        }
    }

    /// A lock taken right after another one of the same file was dropped must not be released by the late close of the
    /// dropped lock's handle (closing any handle of a file releases the locks of the process on it).
    #[test]
    fn a_drop_racing_a_lock_never_leaves_two_holders() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let probe = Mutex::new(ChildProcess::spawn("probe", &path));
        let rounds = 2000;
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let mut taken = 0;
                    while taken < rounds {
                        let Ok(lock) = FileLock::try_lock(&path) else {
                            std::thread::yield_now();
                            continue;
                        };
                        taken += 1;
                        // one in 50: asking the other process takes long compared to the race
                        if taken % 50 == 0 {
                            assert_eq!(probe.lock().unwrap().ask(), "held", "another process could take a lock that is held");
                        }
                        drop(lock);
                    }
                });
            }
        });
        // and it is free once every holder is gone
        assert_eq!(probe.lock().unwrap().ask(), "free");
    }

    fn with_hook<R>(hook: Hook, f: impl FnOnce() -> R) -> R {
        HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
        let result = f();
        HOOK.with(|slot| *slot.borrow_mut() = None);
        result
    }

    /// A handle opened on a file this process has locked (the path named another file a moment before) is kept until
    /// the lock is released: closing it would release the lock.
    #[cfg(unix)]
    #[test]
    fn a_handle_opened_on_a_locked_file_is_kept_until_the_lock_is_released() {
        let dir = tempfile::tempdir().unwrap();
        let (path, link, other) = (dir.path().join("lock"), dir.path().join("link"), dir.path().join("other"));
        let lock = FileLock::try_lock(&path).unwrap();
        std::fs::hard_link(&path, &link).unwrap();
        std::fs::write(&other, b"").unwrap();
        // `other` becomes the locked file between the check of the table and the open
        let refused = with_hook(Hook::RenameBeforeOpen { from: link.clone(), to: other.clone() }, || FileLock::try_lock(&other));
        assert!(matches!(refused, Err(Error::Locked)));
        assert_eq!(table().as_ref().unwrap()[&lock.key].unused.len(), 1);
        let mut probe = ChildProcess::spawn("probe", &path);
        assert_eq!(probe.ask(), "held", "the refused attempt released the lock");
        let key = lock.key.clone();
        drop(lock);
        assert!(!table().as_ref().unwrap().contains_key(&key));
        assert_eq!(probe.ask(), "free");
    }

    /// A lock file deleted by its holder between another process's open and lock (`FileLock::remove`): that process
    /// must not come back with a lock on the deleted file while a third one locks a new file of the same name.
    #[test]
    fn a_lock_on_a_deleted_file_is_not_returned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        std::fs::write(&path, b"").unwrap();
        let lock = with_hook(Hook::DeleteAfterOpenOnce { victim: path.clone(), deleted: false }, || FileLock::try_lock(&path)).unwrap();
        assert_eq!(key_of_path(&path).unwrap(), lock.key, "the lock is on a file the path does not name");
        let mut probe = ChildProcess::spawn("probe", &path);
        assert_eq!(probe.ask(), "held");
    }

    /// A lock file that is replaced every time gives an error, not an endless loop.
    #[test]
    fn a_lock_file_that_keeps_being_replaced_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let result = with_hook(Hook::DeleteAfterOpenAlways { victim: path.clone() }, || FileLock::try_lock(&path));
        assert!(matches!(result, Err(Error::Io(_))));
    }

    /// Writers up to 0.2.2 lock the whole file; the byte lock must still see them, and they it.
    #[cfg(unix)]
    #[test]
    fn a_lock_of_the_whole_file_excludes_the_byte_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let mut old = ChildProcess::spawn("old", &path);
        assert_eq!(old.answer(), "held");
        assert!(matches!(FileLock::try_lock(&path), Err(Error::Locked)));
        drop(old);
        FileLock::try_lock(&path).unwrap();
    }
}
