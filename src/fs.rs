//! The file system a store reads and writes through. There are two sets of traits with the same methods: the blocking
//! [`FileSystem`] and [`FileHandle`], implemented by [`StdFs`] over `std::fs`, and [`AsyncFileSystem`] and
//! [`AsyncFileHandle`], whose methods return futures, implemented by [`PoolFs`], which runs the `std::fs` calls on a
//! small pool of threads. Both build on [`FsBase`], which names the type of an open file.
//!
//! A store is generic over its file system, so the calls are dispatched statically: a [`Store`](crate::Store) takes a
//! blocking one (`Store<F: FileSystem = StdFs>`) and an [`AsyncStore`](crate::AsyncStore) an asynchronous one
//! (`AsyncStore<F: AsyncFileSystem = PoolFs>`).
//! Everything the store keeps in its folder goes through it: the manifest, `heap.bin`, the segment files and the
//! writing of the index files, and the listing, renaming and removal of files.
//!
//! **Implement one of the two sets for a type, not both.** Nothing needs a type that is both: a `Store` uses only the
//! blocking methods of its file system and an `AsyncStore` only the asynchronous ones. On a type that is both, the two
//! sets have the same method names, so every call of one of them has to name its trait.
//!
//! An implementation does I/O on **local paths**; it is not a virtual file system. The writer lock, the memory-mapped
//! pending buffer and the memory-mapped reads of index files use `std` on the same paths, whatever implementation is
//! plugged in: locks and maps are properties of the local operating system.
//!
//! Contract of all four traits: a method may be called from any thread, and concurrently on one handle (the I/O is
//! positional, there is no shared cursor); a handle closes its file when it is dropped; errors are `io::Error` (the
//! store returns them as [`Error::Io`](crate::Error::Io)); no method panics. Buffers are passed in and handed back
//! owned, so that an implementation can move them to another thread or to the kernel.

use crate::error::Result;
use crate::maybe::io_impl;
use adaptif_gatotkaca_threadpool_interface::BlockingExecutor;
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// How [`FileSystem::open`] opens a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// For reading. The file must exist.
    Read,
    /// For reading and writing. The file is created if it is missing and is not truncated.
    Write,
    /// For reading and writing. The file is created if it is missing and truncated if it exists.
    Create,
    /// For reading and writing. The file is created; fails with [`io::ErrorKind::AlreadyExists`] if it exists.
    CreateNew,
}

/// What a file system tells about a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStat {
    /// Length in bytes.
    pub len: u64,
    /// What identifies the file among the files of the machine: `(device, inode)` on Unix, `(0, 0)` elsewhere. The
    /// store compares it to notice that a file was replaced by another one at the same path.
    pub id: (u64, u64),
}

/// An open file. See the [module documentation](self) for the contract.
pub trait FileHandle: Send + Sync + 'static {
    /// Fills `buf` with the bytes at `offset` and returns it. Fails with [`io::ErrorKind::UnexpectedEof`] if the file
    /// ends before `buf` is full.
    fn read_exact_at(&self, buf: Vec<u8>, offset: u64) -> io::Result<Vec<u8>>;

    /// Writes all of `data` at `offset`, extending the file if needed. Returns `data`, so that the caller can use the
    /// buffer again.
    fn write_all_at(&self, data: Vec<u8>, offset: u64) -> io::Result<Vec<u8>>;

    /// The length and identity of the file.
    fn stat(&self) -> io::Result<FileStat>;

    /// Truncates or extends the file to `len` bytes.
    fn set_len(&self, len: u64) -> io::Result<()>;

    /// Makes the content and the length of the file durable.
    fn sync_all(&self) -> io::Result<()>;
}

/// What a blocking and an asynchronous file system have in common: the type of their open files. A type implements
/// this and then either [`FileSystem`] or [`AsyncFileSystem`] (see the [module documentation](self)).
///
/// A file system is cloned freely (every segment reader keeps one), so a clone must be cheap and must reach the same
/// files.
pub trait FsBase: Clone + Send + Sync + 'static {
    /// The open files of this file system: a [`FileHandle`] or an [`AsyncFileHandle`].
    type File: Send + Sync + 'static;
}

/// A blocking file system: opens files and changes directories. See the [module documentation](self) for the contract;
/// a type that implements this should not implement [`AsyncFileSystem`] too.
///
/// A file system of your own, here [`StdFs`] with a count of the files it opens, is handed to a store with
/// [`Store::create_in`](crate::Store::create_in), [`Store::open_in`](crate::Store::open_in) or
/// [`Store::open_read_only_in`](crate::Store::open_read_only_in):
///
/// ```
/// use adaptif_gatotkaca_logsquash::{FileStat, FileSystem, FsBase, OpenMode, StdFile, StdFs, Store, StoreOptions};
/// use std::ffi::OsString;
/// use std::io;
/// use std::path::Path;
/// use std::sync::Arc;
/// use std::sync::atomic::{AtomicU64, Ordering};
///
/// #[derive(Clone, Default)]
/// struct CountingFs {
///     opened: Arc<AtomicU64>, // a clone must reach the same files and, here, the same counter
/// }
///
/// impl FsBase for CountingFs {
///     type File = StdFile; // or a type of your own that implements `FileHandle`
/// }
///
/// impl FileSystem for CountingFs {
///     fn open(&self, path: &Path, mode: OpenMode) -> io::Result<StdFile> {
///         self.opened.fetch_add(1, Ordering::Relaxed);
///         StdFs.open(path, mode)
///     }
///     fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
///         StdFs.read(path)
///     }
///     fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
///         StdFs.rename(from, to)
///     }
///     fn remove_file(&self, path: &Path) -> io::Result<()> {
///         StdFs.remove_file(path)
///     }
///     fn create_dir_all(&self, path: &Path) -> io::Result<()> {
///         StdFs.create_dir_all(path)
///     }
///     fn read_dir(&self, dir: &Path) -> io::Result<Vec<OsString>> {
///         StdFs.read_dir(dir)
///     }
///     fn stat(&self, path: &Path) -> io::Result<Option<FileStat>> {
///         StdFs.stat(path)
///     }
///     fn sync_dir(&self, dir: &Path) -> io::Result<()> {
///         StdFs.sync_dir(dir)
///     }
/// }
///
/// # fn main() -> Result<(), adaptif_gatotkaca_logsquash::Error> {
/// # let dir = tempfile::tempdir()?;
/// # let path = dir.path().join("2026-11-21");
/// let fs = CountingFs::default();
/// let store = Store::create_in(fs.clone(), path, StoreOptions::default())?;
/// store.commit()?;
/// assert!(fs.opened.load(Ordering::Relaxed) > 0);
/// # Ok(())
/// # }
/// ```
pub trait FileSystem: FsBase<File: FileHandle> {
    /// Opens the file at `path`.
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Self::File>;

    /// Reads the whole file at `path`.
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;

    /// Renames `from` to `to`, replacing `to` atomically if it exists.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;

    /// Removes the file at `path`. Fails with [`io::ErrorKind::NotFound`] if there is none.
    fn remove_file(&self, path: &Path) -> io::Result<()>;

    /// Creates the directory `path` and its missing parents. Succeeds if it exists already.
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;

    /// The names (not the paths) of the entries of `dir`, in any order.
    fn read_dir(&self, dir: &Path) -> io::Result<Vec<OsString>>;

    /// The length and identity of what is at `path`; `Ok(None)` if nothing is there.
    fn stat(&self, path: &Path) -> io::Result<Option<FileStat>>;

    /// Makes the renames and creations in `dir` durable. Does nothing where the operating system cannot sync a
    /// directory.
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;
}

/// An open file of an [`AsyncFileSystem`]: the methods of [`FileHandle`], each returning a future. See the
/// [module documentation](self) for the contract.
///
/// The futures are not required to be `Send`: those of [`PoolFile`] are, and an implementation for a runtime that
/// keeps a task on one thread may return futures that are not.
pub trait AsyncFileHandle: Send + Sync + 'static {
    /// Fills `buf` with the bytes at `offset` and returns it. Fails with [`io::ErrorKind::UnexpectedEof`] if the file
    /// ends before `buf` is full.
    fn read_exact_at(&self, buf: Vec<u8>, offset: u64) -> impl Future<Output = io::Result<Vec<u8>>>;

    /// Writes all of `data` at `offset`, extending the file if needed. Returns `data`, so that the caller can use the
    /// buffer again.
    fn write_all_at(&self, data: Vec<u8>, offset: u64) -> impl Future<Output = io::Result<Vec<u8>>>;

    /// The length and identity of the file.
    fn stat(&self) -> impl Future<Output = io::Result<FileStat>>;

    /// Truncates or extends the file to `len` bytes.
    fn set_len(&self, len: u64) -> impl Future<Output = io::Result<()>>;

    /// Makes the content and the length of the file durable.
    fn sync_all(&self) -> impl Future<Output = io::Result<()>>;
}

/// An asynchronous file system: the methods of [`FileSystem`], each returning a future. See the
/// [module documentation](self) for the contract; a type that implements this should not implement [`FileSystem`] too.
///
/// The futures are not required to be `Send`: those of [`PoolFs`] are, and an implementation for a runtime that keeps
/// a task on one thread may return futures that are not.
pub trait AsyncFileSystem: FsBase<File: AsyncFileHandle> {
    /// Opens the file at `path`.
    fn open(&self, path: &Path, mode: OpenMode) -> impl Future<Output = io::Result<Self::File>>;

    /// Reads the whole file at `path`.
    fn read(&self, path: &Path) -> impl Future<Output = io::Result<Vec<u8>>>;

    /// Renames `from` to `to`, replacing `to` atomically if it exists.
    fn rename(&self, from: &Path, to: &Path) -> impl Future<Output = io::Result<()>>;

    /// Removes the file at `path`. Fails with [`io::ErrorKind::NotFound`] if there is none.
    fn remove_file(&self, path: &Path) -> impl Future<Output = io::Result<()>>;

    /// Creates the directory `path` and its missing parents. Succeeds if it exists already.
    fn create_dir_all(&self, path: &Path) -> impl Future<Output = io::Result<()>>;

    /// The names (not the paths) of the entries of `dir`, in any order.
    fn read_dir(&self, dir: &Path) -> impl Future<Output = io::Result<Vec<OsString>>>;

    /// The length and identity of what is at `path`; `Ok(None)` if nothing is there.
    fn stat(&self, path: &Path) -> impl Future<Output = io::Result<Option<FileStat>>>;

    /// Makes the renames and creations in `dir` durable. Does nothing where the operating system cannot sync a
    /// directory.
    fn sync_dir(&self, dir: &Path) -> impl Future<Output = io::Result<()>>;
}

/// The file system of the operating system, through `std::fs`. The default of a [`Store`](crate::Store).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StdFs;

/// An open file of [`StdFs`].
#[derive(Debug)]
pub struct StdFile(std::fs::File);

fn stat_of(meta: &std::fs::Metadata) -> FileStat {
    #[cfg(unix)]
    let id = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let id = (0, 0);
    FileStat { len: meta.len(), id }
}

#[cfg(unix)]
fn read_exact_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(unix)]
fn write_all_at(file: &std::fs::File, data: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, data, offset)
}

// `seek_read` and `seek_write` take the offset with the call (they do move the cursor of the handle, which nothing here
// uses), and may transfer fewer bytes than asked for.
#[cfg(windows)]
fn read_exact_at(file: &std::fs::File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "failed to fill whole buffer")),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn write_all_at(file: &std::fs::File, mut data: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !data.is_empty() {
        match file.seek_write(data, offset) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "failed to write whole buffer")),
            Ok(n) => {
                data = &data[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl FileHandle for StdFile {
    fn read_exact_at(&self, mut buf: Vec<u8>, offset: u64) -> io::Result<Vec<u8>> {
        read_exact_at(&self.0, &mut buf, offset)?;
        Ok(buf)
    }

    fn write_all_at(&self, data: Vec<u8>, offset: u64) -> io::Result<Vec<u8>> {
        write_all_at(&self.0, &data, offset)?;
        Ok(data)
    }

    fn stat(&self) -> io::Result<FileStat> {
        Ok(stat_of(&self.0.metadata()?))
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }

    fn sync_all(&self) -> io::Result<()> {
        self.0.sync_all()
    }
}

impl FsBase for StdFs {
    type File = StdFile;
}

impl FileSystem for StdFs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<StdFile> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        match mode {
            OpenMode::Read => &mut options,
            OpenMode::Write => options.write(true).create(true),
            OpenMode::Create => options.write(true).create(true).truncate(true),
            OpenMode::CreateNew => options.write(true).create_new(true),
        };
        options.open(path).map(StdFile)
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        std::fs::read(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_file(path)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn read_dir(&self, dir: &Path) -> io::Result<Vec<OsString>> {
        std::fs::read_dir(dir)?.map(|entry| entry.map(|e| e.file_name())).collect()
    }

    fn stat(&self, path: &Path) -> io::Result<Option<FileStat>> {
        match std::fs::metadata(path) {
            Ok(meta) => Ok(Some(stat_of(&meta))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        #[cfg(unix)]
        std::fs::File::open(dir)?.sync_all()?;
        #[cfg(not(unix))]
        let _ = dir;
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// PoolFs

/// What a pool must be to run the file calls of an [`AsyncStore`](crate::AsyncStore): a [`BlockingExecutor`] (the interface
/// of `adaptif-gatotkaca-threadpool-interface`) whose handle can be cloned and shared between threads. It is implemented
/// for every such type, so nothing has to be implemented to give a store a pool: a pool of
/// `adaptif-gatotkaca-threadpool`, an adapter over another engine, or a type of your own that implements
/// [`BlockingExecutor`] all qualify. The caller supplies the pool; the crate has none of its own.
pub trait StorePool: BlockingExecutor + Clone + Send + Sync + 'static {}

impl<T: BlockingExecutor + Clone + Send + Sync + 'static> StorePool for T {}

/// Runs `job` on `pool` and returns its result. A job that got no answer (it panicked, which no call of `std::fs` is
/// expected to do, or the pool was cancelled) is an I/O error that carries the reason, like any other.
///
/// The job is **mandatory** on the pool: a call that was started and whose future was then dropped still runs, also if the
/// pool is shut down before a worker takes it (a write or a sync must not be lost to that). A call made after the shutdown
/// began (the store that owned the pool was dropped) is cancelled: "task was cancelled". Nothing is submitted before the
/// first poll, since this is an `async fn`.
async fn run<P: BlockingExecutor, T: Send + 'static>(pool: &P, job: impl FnOnce() -> io::Result<T> + Send + 'static) -> io::Result<T> {
    pool.spawn_mandatory(job).await.map_err(io::Error::other)?
}

/// The error of a read whose store was dropped: a frame of a store that follows a writer cannot pick up its commits any
/// more (the file calls of a frame whose store owned the pool say "task was cancelled" instead).
pub(crate) const STORE_GONE: &str = "the store was dropped";

/// The file system of the operating system for asynchronous code: each call runs the same `std::fs` call as [`StdFs`]
/// on a [`StorePool`] of blocking threads (the one the caller supplies) and returns a future of its result. It needs no
/// async runtime and works with any.
///
/// - A `PoolFs` holds the handle that the caller supplied to [`AsyncStore`](crate::AsyncStore) (or a clone of it). It is
///   made by the store, so a `PoolFs` can be named in `AsyncStore<PoolFs<P>>` but not constructed.
/// - **The pool belongs to the caller.** Give the store a **clone** of the handle and keep the owner: the store's drop
///   then leaves the pool running for the program. Give the owner itself and the pool ends with the store (its drop
///   shuts the pool down at once for every clone); a dataframe, a cursor or a file that outlived the store then gets
///   "task was cancelled" from its file calls (a call that was already started still runs).
/// - The futures are `Send`. A call starts when its future is first polled. Dropping the future after that does not
///   stop the call: it still runs (also at the shutdown of the pool), and its result is dropped.
/// - The calls wait in the queue of the pool with the rest of its work, so a pool that is shared with long-running
///   blocking work delays them.
#[derive(Clone, Debug)]
pub struct PoolFs<P> {
    /// The handle of the pool that runs the file calls (a clone or the owner, as the caller gave it).
    pool: P,
}

/// An open file of [`PoolFs`]. The file closes when this is dropped and the calls already started on it are done.
#[derive(Debug)]
pub struct PoolFile<P> {
    /// Shared with the jobs that run on the file.
    file: Arc<StdFile>,
    pool: P,
}

impl<P: StorePool> PoolFs<P> {
    /// A file system that runs its calls on `pool`. It keeps the handle itself: give a clone and keep the owner, or give
    /// the owner and the pool ends with whatever holds this file system.
    pub(crate) fn new(pool: P) -> Self {
        Self { pool }
    }

    /// The pool that runs the calls of this file system.
    pub(crate) fn pool(&self) -> &P {
        &self.pool
    }
}

impl<P: StorePool> FsBase for PoolFs<P> {
    type File = PoolFile<P>;
}

impl<P: StorePool> AsyncFileSystem for PoolFs<P> {
    async fn open(&self, path: &Path, mode: OpenMode) -> io::Result<PoolFile<P>> {
        let path = path.to_path_buf();
        let file = run(&self.pool, move || StdFs.open(&path, mode)).await?;
        Ok(PoolFile { file: Arc::new(file), pool: self.pool.clone() })
    }

    async fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let path = path.to_path_buf();
        run(&self.pool, move || StdFs.read(&path)).await
    }

    async fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        run(&self.pool, move || StdFs.rename(&from, &to)).await
    }

    async fn remove_file(&self, path: &Path) -> io::Result<()> {
        let path = path.to_path_buf();
        run(&self.pool, move || StdFs.remove_file(&path)).await
    }

    async fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        let path = path.to_path_buf();
        run(&self.pool, move || StdFs.create_dir_all(&path)).await
    }

    async fn read_dir(&self, dir: &Path) -> io::Result<Vec<OsString>> {
        let dir = dir.to_path_buf();
        run(&self.pool, move || StdFs.read_dir(&dir)).await
    }

    async fn stat(&self, path: &Path) -> io::Result<Option<FileStat>> {
        let path = path.to_path_buf();
        run(&self.pool, move || StdFs.stat(&path)).await
    }

    async fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        let dir = dir.to_path_buf();
        run(&self.pool, move || StdFs.sync_dir(&dir)).await
    }
}

impl<P: StorePool> AsyncFileHandle for PoolFile<P> {
    async fn read_exact_at(&self, buf: Vec<u8>, offset: u64) -> io::Result<Vec<u8>> {
        let file = self.file.clone();
        run(&self.pool, move || file.read_exact_at(buf, offset)).await
    }

    async fn write_all_at(&self, data: Vec<u8>, offset: u64) -> io::Result<Vec<u8>> {
        let file = self.file.clone();
        run(&self.pool, move || file.write_all_at(data, offset)).await
    }

    async fn stat(&self) -> io::Result<FileStat> {
        let file = self.file.clone();
        run(&self.pool, move || file.stat()).await
    }

    async fn set_len(&self, len: u64) -> io::Result<()> {
        let file = self.file.clone();
        run(&self.pool, move || file.set_len(len)).await
    }

    async fn sync_all(&self) -> io::Result<()> {
        let file = self.file.clone();
        run(&self.pool, move || file.sync_all()).await
    }
}

io_impl! {
impl<F> F, pub(crate) trait FsExt, async trait AsyncFsExt {
    /// Whether something is at `path`.
    fn exists(&self, path: &Path) -> Result<bool> {
        Ok(aw!(self.stat(path))?.is_some())
    }

    /// Writes `bytes` to a new file and syncs it.
    fn write_new_file(&self, path: &Path, bytes: Vec<u8>) -> Result<()> {
        let file = aw!(self.open(path, OpenMode::CreateNew))?;
        aw!(file.write_all_at(bytes, 0))?;
        aw!(file.sync_all())?;
        Ok(())
    }

    /// Writes `bytes` to the file `path`, created or truncated, and syncs it. For a file that no manifest names yet, whose
    /// leftover from a failed attempt is to be written over.
    fn write_whole_file(&self, path: &Path, bytes: Vec<u8>) -> Result<()> {
        let file = aw!(self.open(path, OpenMode::Create))?;
        aw!(file.write_all_at(bytes, 0))?;
        aw!(file.sync_all())?;
        Ok(())
    }

    /// Writes `bytes` to `<path>.tmp`, syncs it and renames it to `path`, so a crash never leaves a half-written `path`.
    fn write_file_atomically(&self, path: &Path, bytes: Vec<u8>) -> Result<()> {
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        // left by a write that failed: a file that is not there is the usual case. Any other failure is returned, since
        // the create below would fail with a misleading `AlreadyExists`.
        match aw!(self.remove_file(&tmp)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        aw!(self.write_new_file(&tmp, bytes))?;
        aw!(self.rename(&tmp, path))?;
        Ok(())
    }
}
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::gate::tests::block_on;
    use std::fmt;
    use std::future::Future;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Condvar, Mutex};
    use std::task::{Context, Poll, Waker};
    use std::time::{Duration, Instant};

    /// What a blocking executor returns when a job produced no answer.
    #[derive(Debug)]
    pub(crate) struct TestPoolError(&'static str);

    impl fmt::Display for TestPoolError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for TestPoolError {}

    struct JobState<R> {
        result: Option<std::result::Result<R, TestPoolError>>,
        waker: Option<Waker>,
    }

    /// The future of a job of [`TestPool`].
    pub(crate) struct TestHandle<R> {
        state: Arc<Mutex<JobState<R>>>,
    }

    impl<R> Unpin for TestHandle<R> {}

    impl<R> Future for TestHandle<R> {
        type Output = std::result::Result<R, TestPoolError>;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let mut state = self.state.lock().unwrap();
            if let Some(result) = state.result.take() {
                return Poll::Ready(result);
            }
            state.waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }

    #[derive(Debug, Clone, Copy, Default)]
    pub(crate) struct TestPoolStats {
        pub threads: usize,
        pub queued: usize,
        pub idle_threads: usize,
    }

    struct PoolInner {
        threads: usize,
        shutdown: AtomicBool,
        state: Mutex<PoolState>,
        cv: Condvar,
    }

    #[derive(Default)]
    struct PoolState {
        active: usize,
        queued: usize,
    }

    /// The blocking executor of the crate's unit tests: the interface (`BlockingExecutor`) implemented over `std`
    /// threads with the ownership rules the tests check: a clone is not the owner, only the owner shuts the pool down
    /// (`is_my_pool`, `shutdown_timeout`), and the owner's drop starts the shutdown for every handle. At most `threads`
    /// jobs run at once; the rest wait in its queue. A job that was submitted before the shutdown still runs.
    pub(crate) struct TestPool {
        inner: Arc<PoolInner>,
        owner: bool,
    }

    // not derived: a clone shares the pool and is never its owner
    impl Clone for TestPool {
        fn clone(&self) -> Self {
            Self { inner: Arc::clone(&self.inner), owner: false }
        }
    }

    impl TestPool {
        pub(crate) fn new(threads: usize) -> Self {
            assert!(threads > 0);
            Self {
                inner: Arc::new(PoolInner {
                    threads,
                    shutdown: AtomicBool::new(false),
                    state: Mutex::new(PoolState::default()),
                    cv: Condvar::new(),
                }),
                owner: true,
            }
        }

        pub(crate) fn stats(&self) -> TestPoolStats {
            let state = self.inner.state.lock().unwrap();
            if self.is_shutdown() {
                return TestPoolStats { threads: 0, queued: state.queued, idle_threads: 0 };
            }
            TestPoolStats {
                threads: self.inner.threads,
                queued: state.queued,
                idle_threads: self.inner.threads.saturating_sub(state.active),
            }
        }

        pub(crate) fn shutdown_timeout(&self, timeout: Duration) -> bool {
            if !self.owner {
                return false;
            }
            self.begin_shutdown();
            let deadline = Instant::now() + timeout;
            let mut state = self.inner.state.lock().unwrap();
            while state.active != 0 || state.queued != 0 {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let (next, _) = self.inner.cv.wait_timeout(state, left).unwrap();
                state = next;
            }
            true
        }

        fn begin_shutdown(&self) {
            if !self.inner.shutdown.swap(true, Ordering::AcqRel) {
                self.inner.cv.notify_all();
            }
        }
    }

    impl Drop for TestPool {
        fn drop(&mut self) {
            if self.owner {
                self.begin_shutdown();
            }
        }
    }

    impl BlockingExecutor for TestPool {
        type Error = TestPoolError;
        type Handle<R: Send + 'static> = TestHandle<R>;

        fn spawn<F, R>(&self, func: F) -> TestHandle<R>
        where
            F: FnOnce() -> R + Send + 'static,
            R: Send + 'static,
        {
            let state = Arc::new(Mutex::new(JobState { result: None, waker: None }));
            if self.is_shutdown() {
                state.lock().unwrap().result = Some(Err(TestPoolError("task was cancelled")));
                return TestHandle { state };
            }
            let inner = Arc::clone(&self.inner);
            let job = Arc::clone(&state);
            {
                let mut pool = inner.state.lock().unwrap();
                pool.queued += 1;
            }
            std::thread::spawn(move || {
                {
                    let mut pool = inner.state.lock().unwrap();
                    while pool.active >= inner.threads {
                        pool = inner.cv.wait(pool).unwrap();
                    }
                    pool.queued -= 1;
                    pool.active += 1;
                }
                let result = catch_unwind(AssertUnwindSafe(func)).map_err(|_| TestPoolError("task panicked"));
                {
                    let mut pool = inner.state.lock().unwrap();
                    pool.active -= 1;
                    inner.cv.notify_all();
                }
                let waker = {
                    let mut job = job.lock().unwrap();
                    job.result = Some(result);
                    job.waker.take()
                };
                if let Some(waker) = waker {
                    waker.wake();
                }
            });
            TestHandle { state }
        }

        fn is_my_pool(&self) -> bool {
            self.owner
        }

        fn is_shutdown(&self) -> bool {
            self.inner.shutdown.load(Ordering::Acquire)
        }
    }

    #[test]
    fn std_fs_reads_and_writes_at_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        let file = StdFs.open(&path, OpenMode::CreateNew).unwrap();
        assert_eq!(file.write_all_at(b"hello world".to_vec(), 0).unwrap(), b"hello world");
        file.write_all_at(b"there".to_vec(), 6).unwrap();
        file.write_all_at(b"!".to_vec(), 13).unwrap(); // past the end: the gap reads as zeros
        file.sync_all().unwrap();
        assert_eq!(file.read_exact_at(vec![0; 5], 6).unwrap(), b"there");
        assert_eq!(StdFs.read(&path).unwrap(), b"hello there\0\0!");
        assert_eq!(file.stat().unwrap().len, 14);
        assert_eq!(file.read_exact_at(Vec::new(), 14).unwrap(), b"");
        let short = file.read_exact_at(vec![0; 5], 10).unwrap_err();
        assert_eq!(short.kind(), io::ErrorKind::UnexpectedEof);
        file.set_len(5).unwrap();
        assert_eq!(StdFs.read(&path).unwrap(), b"hello");
        // one handle, many threads: no cursor is shared
        let file = std::sync::Arc::new(file);
        let readers: Vec<_> = (0..4u64)
            .map(|i| {
                let file = file.clone();
                std::thread::spawn(move || (0..200).all(|_| file.read_exact_at(vec![0; 1], i).unwrap() == [b"hello"[i as usize]]))
            })
            .collect();
        assert!(readers.into_iter().all(|t| t.join().unwrap()));
    }

    #[test]
    fn std_fs_open_modes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        assert_eq!(StdFs.open(&path, OpenMode::Read).unwrap_err().kind(), io::ErrorKind::NotFound);
        StdFs.open(&path, OpenMode::Write).unwrap().write_all_at(b"abc".to_vec(), 0).unwrap();
        assert_eq!(StdFs.open(&path, OpenMode::CreateNew).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        StdFs.open(&path, OpenMode::Write).unwrap().write_all_at(b"X".to_vec(), 1).unwrap();
        assert_eq!(StdFs.read(&path).unwrap(), b"aXc", "Write keeps the content");
        assert!(StdFs.open(&path, OpenMode::Read).unwrap().write_all_at(b"no".to_vec(), 0).is_err());
        let created = StdFs.open(&path, OpenMode::Create).unwrap();
        assert_eq!(created.stat().unwrap().len, 0, "Create truncates");
        assert_eq!(created.write_all_at(b"new".to_vec(), 0).and_then(|_| created.read_exact_at(vec![0; 3], 0)).unwrap(), b"new");
    }

    #[test]
    fn std_fs_directories_and_names() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("x").join("y");
        StdFs.create_dir_all(&sub).unwrap();
        StdFs.create_dir_all(&sub).unwrap();
        assert_eq!(StdFs.stat(&sub.join("a")).unwrap(), None);
        assert!(!StdFs.exists(&sub.join("a")).unwrap());
        StdFs.write_new_file(&sub.join("a"), b"one".to_vec()).unwrap();
        assert!(matches!(StdFs.write_new_file(&sub.join("a"), b"two".to_vec()), Err(crate::Error::Io(_))));
        StdFs.write_file_atomically(&sub.join("b"), b"first".to_vec()).unwrap();
        // a temporary file left behind does not stop the next write, and the old content is replaced whole
        std::fs::write(sub.join("b.tmp"), b"junk").unwrap();
        StdFs.write_file_atomically(&sub.join("b"), b"second".to_vec()).unwrap();
        assert_eq!(StdFs.read(&sub.join("b")).unwrap(), b"second");
        let stat = StdFs.stat(&sub.join("a")).unwrap().unwrap();
        assert_eq!(stat, StdFs.open(&sub.join("a"), OpenMode::Read).unwrap().stat().unwrap());
        assert_eq!(stat.len, 3);
        #[cfg(unix)]
        assert_ne!(stat.id, StdFs.stat(&sub.join("b")).unwrap().unwrap().id);
        let mut names = StdFs.read_dir(&sub).unwrap();
        names.sort();
        assert_eq!(names, ["a", "b"]);
        StdFs.rename(&sub.join("a"), &sub.join("b")).unwrap();
        assert_eq!(StdFs.read(&sub.join("b")).unwrap(), b"one");
        StdFs.sync_dir(&sub).unwrap();
        StdFs.remove_file(&sub.join("b")).unwrap();
        assert_eq!(StdFs.remove_file(&sub.join("b")).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(StdFs.read_dir(&sub).unwrap().is_empty());
        assert!(StdFs.read_dir(&sub.join("missing")).is_err());
    }

    /// One sequence of calls, written once for both sets of traits: `$call!` is `now!` for a blocking file system and
    /// `awaited!` for an asynchronous one. It gives what the calls returned, as text: bytes, lengths, sorted listings
    /// and the kinds of the errors.
    macro_rules! transcript {
        ($fs:expr, $dir:expr, $call:ident) => {{
            let (fs, dir) = ($fs, $dir);
            let mut seen: Vec<String> = Vec::new();
            let mut see = |what: &str, value: String| seen.push(format!("{what}: {value}"));
            let kind = |e: io::Error| format!("{:?}", e.kind());
            let (sub, a, b) = (dir.join("x").join("y"), dir.join("x").join("y").join("a"), dir.join("x").join("y").join("b"));

            see("stat of a missing directory", format!("{:?}", $call!(fs.stat(&sub)).unwrap()));
            see("read_dir of a missing directory", kind($call!(fs.read_dir(&sub)).unwrap_err()));
            $call!(fs.create_dir_all(&sub)).unwrap();
            $call!(fs.create_dir_all(&sub)).unwrap();
            see("open a missing file", kind($call!(fs.open(&a, OpenMode::Read)).map(drop).unwrap_err()));
            see("read a missing file", kind($call!(fs.read(&a)).unwrap_err()));
            see("remove a missing file", kind($call!(fs.remove_file(&a)).unwrap_err()));
            see("rename a missing file", kind($call!(fs.rename(&a, &b)).unwrap_err()));

            let file = $call!(fs.open(&a, OpenMode::CreateNew)).unwrap();
            see("create again", kind($call!(fs.open(&a, OpenMode::CreateNew)).map(drop).unwrap_err()));
            see("write returns its buffer", format!("{:?}", $call!(file.write_all_at(b"hello world".to_vec(), 0)).unwrap()));
            $call!(file.write_all_at(b"there".to_vec(), 6)).unwrap();
            $call!(file.write_all_at(b"!".to_vec(), 13)).unwrap();
            $call!(file.sync_all()).unwrap();
            see("read at 6", format!("{:?}", $call!(file.read_exact_at(vec![0; 5], 6)).unwrap()));
            see("read nothing at the end", format!("{:?}", $call!(file.read_exact_at(Vec::new(), 14)).unwrap()));
            see("read past the end", kind($call!(file.read_exact_at(vec![0; 5], 10)).unwrap_err()));
            see("whole file", format!("{:?}", $call!(fs.read(&a)).unwrap()));
            let stat = $call!(file.stat()).unwrap();
            see("length", stat.len.to_string());
            see("the path is the open file", (Some(stat) == $call!(fs.stat(&a)).unwrap()).to_string());
            $call!(file.set_len(5)).unwrap();
            see("length after set_len", $call!(file.stat()).unwrap().len.to_string());
            see("whole file after set_len", format!("{:?}", $call!(fs.read(&a)).unwrap()));

            let read_only = $call!(fs.open(&a, OpenMode::Read)).unwrap();
            see("write to a file opened for reading fails", $call!(read_only.write_all_at(b"no".to_vec(), 0)).is_err().to_string());
            drop(read_only);
            $call!($call!(fs.open(&a, OpenMode::Write)).unwrap().write_all_at(b"E".to_vec(), 1)).unwrap();
            see("Write keeps the content", format!("{:?}", $call!(fs.read(&a)).unwrap()));
            let created = $call!(fs.open(&b, OpenMode::Create)).unwrap();
            $call!(created.write_all_at(b"second file".to_vec(), 0)).unwrap();
            drop(created);
            let created = $call!(fs.open(&b, OpenMode::Create)).unwrap();
            see("Create truncates", $call!(created.stat()).unwrap().len.to_string());
            $call!(created.write_all_at(b"b".to_vec(), 0)).unwrap();
            see("another file, another identity", (cfg!(unix) && $call!(created.stat()).unwrap().id == stat.id).to_string());

            let mut names = $call!(fs.read_dir(&sub)).unwrap();
            names.sort();
            see("names", format!("{names:?}"));
            $call!(fs.rename(&a, &b)).unwrap();
            $call!(fs.sync_dir(&sub)).unwrap();
            see("names after the rename", format!("{:?}", $call!(fs.read_dir(&sub)).unwrap()));
            see("the renamed file", format!("{:?}", $call!(fs.read(&b)).unwrap()));
            see("the replaced file, still open", format!("{:?}", $call!(created.read_exact_at(vec![0; 1], 0)).unwrap()));
            see("the renamed file, still open", format!("{:?}", $call!(file.read_exact_at(vec![0; 5], 0)).unwrap()));
            $call!(fs.remove_file(&b)).unwrap();
            see("names after the removal", format!("{:?}", $call!(fs.read_dir(&sub)).unwrap()));
            see("stat of a removed file", format!("{:?}", $call!(fs.stat(&b)).unwrap()));
            see("sync of a missing directory", $call!(fs.sync_dir(&sub.join("missing"))).is_err().to_string());
            seen
        }};
    }

    macro_rules! now {
        ($call:expr) => {
            $call
        };
    }

    macro_rules! awaited {
        ($call:expr) => {
            $call.await
        };
    }

    #[test]
    fn pool_fs_matches_std_fs() {
        let dir = tempfile::tempdir().unwrap();
        let expected: Vec<String> = transcript!(&StdFs, dir.path().join("std"), now);
        assert!(expected.contains(&"read past the end: UnexpectedEof".to_owned()), "{expected:#?}");
        assert!(expected.contains(&"create again: AlreadyExists".to_owned()), "{expected:#?}");
        assert!(expected.contains(&"whole file: [104, 101, 108, 108, 111, 32, 116, 104, 101, 114, 101, 0, 0, 33]".to_owned()));
        assert_eq!(expected.len(), 28, "{expected:#?}");

        // a pool of two threads, and a pool of one thread: each file system works while its owner lives
        let shared_owner = TestPool::new(2);
        let shared = PoolFs::new(shared_owner.clone());
        let (seen, waits) = block_on(async { transcript!(&shared, dir.path().join("shared"), awaited) });
        assert_eq!(seen, expected);
        assert!(waits > 0, "the calls ran on another thread");
        let owned_owner = TestPool::new(1);
        let owned = PoolFs::new(owned_owner.clone());
        let (seen, _) = block_on(async { transcript!(&owned, dir.path().join("owned"), awaited) });
        assert_eq!(seen, expected);
        // a clone uses the same pool, from any thread
        let clone = owned.clone();
        let other = dir.path().join("clone");
        let seen = std::thread::spawn(move || block_on(async { transcript!(&clone, other, awaited) }).0).join().unwrap();
        assert_eq!(seen, expected);
    }

    #[test]
    fn pool_fs_runs_many_calls_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let pool = TestPool::new(3);
        let fs = PoolFs::new(pool.clone());
        let tasks: Vec<_> = (0..8u8)
            .map(|task| {
                let (fs, path) = (fs.clone(), dir.path().join(format!("f{task}")));
                std::thread::spawn(move || {
                    block_on(async {
                        let file = fs.open(&path, OpenMode::CreateNew).await.unwrap();
                        for at in 0..50u64 {
                            file.write_all_at(vec![task; 1], at).await.unwrap();
                        }
                        assert_eq!(file.read_exact_at(vec![0; 50], 0).await.unwrap(), vec![task; 50]);
                        // a call that was started and then dropped still runs; one never polled does not
                        let mut started = std::pin::pin!(file.write_all_at(vec![task; 1], 50));
                        let waker = Waker::noop();
                        let _ = started.as_mut().poll(&mut Context::from_waker(waker));
                        drop(file.write_all_at(vec![task; 1], 51));
                    });
                })
            })
            .collect();
        tasks.into_iter().for_each(|t| t.join().unwrap());
        for task in 0..8u8 {
            let path = dir.path().join(format!("f{task}"));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            // the dropped call ends by itself
            while StdFs.read(&path).unwrap().len() < 51 {
                assert!(std::time::Instant::now() < deadline, "a started call was not run");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert_eq!(StdFs.read(&path).unwrap(), vec![task; 51]);
        }
    }

    /// Keeps the one thread of `pool` busy until the returned sender is used (or dropped), so that whatever else is
    /// submitted to the pool waits in its queue: a call that a test polls once is then still pending, whatever the
    /// speed of the worker. Returns once the thread is running the blocker. `pool` must have one thread.
    pub(crate) fn block(pool: &TestPool) -> std::sync::mpsc::Sender<()> {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (started, running) = std::sync::mpsc::channel::<()>();
        drop(pool.spawn(move || {
            started.send(()).unwrap();
            let _ = wait.recv();
        }));
        running.recv_timeout(std::time::Duration::from_secs(30)).expect("the blocker did not start");
        release
    }

    /// Releases the blocker of [`block`] and waits until the pool has run everything that was queued behind it.
    pub(crate) fn drain(pool: &TestPool, release: std::sync::mpsc::Sender<()>) {
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let stats = pool.stats();
            if stats.queued == 0 && stats.idle_threads == stats.threads {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "the pool did not run what was queued: {stats:?}");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn pool_fs_runs_its_calls_on_the_pool_of_its_owner() {
        let dir = tempfile::tempdir().unwrap();
        let pool = TestPool::new(1);
        let release = block(&pool);
        let fs = PoolFs::new(pool.clone());
        let path = dir.path().join("a");
        std::fs::write(&path, b"x").unwrap();
        let mut read = std::pin::pin!(fs.read(&path));
        assert!(read.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        // the call waits behind the work of the program that shares the pool
        assert_eq!(pool.stats().queued, 1);
        release.send(()).unwrap();
        assert_eq!(block_on(read).0.unwrap(), b"x");
        // and a clone of the file system uses the same pool
        assert_eq!(block_on(fs.clone().read(&path)).0.unwrap(), b"x");
    }

    /// A `PoolFs` and its files hold clones, which are not the owner: the pool ends with its owner, whatever is left of them.
    /// A call made after that is cancelled, and nothing of it runs.
    #[test]
    fn pool_fs_ends_with_the_owner_of_its_pool() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        let owner = TestPool::new(1);
        let fs = PoolFs::new(owner.clone());
        assert!(owner.is_my_pool() && !fs.pool.is_my_pool(), "the file system holds a clone");
        let file = block_on(fs.open(&path, OpenMode::CreateNew)).0.unwrap();
        block_on(file.write_all_at(b"abc".to_vec(), 0)).0.unwrap();
        // a clone cannot shut the pool down: it does nothing and says so
        assert!(!fs.pool.shutdown_timeout(std::time::Duration::from_millis(10)));
        assert_eq!(block_on(fs.read(&path)).0.unwrap(), b"abc");
        let fs_clone = fs.clone();
        drop(owner);
        // the owner's drop begins the shutdown for every handle; a call is cancelled once the last worker is gone
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while fs.pool.stats().threads != 0 {
            assert!(std::time::Instant::now() < deadline, "the pool kept its threads after its owner went");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let gone = block_on(fs_clone.read(&path)).0.unwrap_err();
        assert!(gone.to_string().contains("cancelled"), "{gone}");
        assert!(block_on(file.read_exact_at(vec![0; 3], 0)).0.unwrap_err().to_string().contains("cancelled"));
        assert!(block_on(file.sync_all()).0.unwrap_err().to_string().contains("cancelled"));
        assert_eq!(StdFs.read(&path).unwrap(), b"abc");
    }

    #[test]
    fn a_call_that_got_no_answer_is_an_io_error_with_its_reason() {
        let pool = TestPool::new(1);
        let panicked = block_on(run::<TestPool, ()>(&pool, || panic!("a call that panics (expected in this test)"))).0.unwrap_err();
        assert_eq!(panicked.kind(), io::ErrorKind::Other);
        assert!(panicked.to_string().contains("panicked"), "{panicked}");
        // the worker goes on
        assert_eq!(block_on(run(&pool, || Ok(7))).0.unwrap(), 7);
        // a pool that was shut down cancels what it is given afterwards: the error says so
        assert!(pool.shutdown_timeout(std::time::Duration::from_secs(30)));
        let cancelled = block_on(run(&pool, || Ok(8))).0.unwrap_err();
        assert!(cancelled.to_string().contains("cancelled"), "{cancelled}");
    }

    #[test]
    fn a_started_call_runs_when_the_owner_of_the_pool_goes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        let pool = TestPool::new(1);
        let fs = PoolFs::new(pool.clone());
        let file = block_on(fs.open(&path, OpenMode::CreateNew)).0.unwrap();
        let release = block(&pool);
        let mut write = Box::pin(file.write_all_at(b"kept".to_vec(), 0));
        assert!(write.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        // the future, the file, the file system and the owner of the pool (its drop begins the shutdown): nothing is left
        // that could wait for the call, and the call, queued as mandatory, still runs
        drop(write);
        drop(file);
        drop(fs);
        drop(pool);
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while StdFs.read(&path).unwrap().len() < 4 {
            assert!(std::time::Instant::now() < deadline, "a started call was lost with its pool");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(StdFs.read(&path).unwrap(), b"kept");
    }

    #[test]
    fn pool_fs_futures_are_send() {
        fn is_send<T: Send>(_: &T) {}
        fn is_send_and_sync<T: Send + Sync + 'static>() {}
        is_send_and_sync::<PoolFs<TestPool>>();
        is_send_and_sync::<PoolFile<TestPool>>();
        let dir = tempfile::tempdir().unwrap();
        let (owner, path) = (TestPool::new(1), dir.path().join("a"));
        let fs = PoolFs::new(owner.clone());
        is_send(&fs.read(&path));
        is_send(&fs.rename(&path, &path));
        is_send(&fs.remove_file(&path));
        is_send(&fs.create_dir_all(&path));
        is_send(&fs.read_dir(&path));
        is_send(&AsyncFileSystem::stat(&fs, &path));
        is_send(&fs.sync_dir(&path));
        let open = fs.open(&path, OpenMode::CreateNew);
        is_send(&open);
        let file = block_on(open).0.unwrap();
        is_send(&file.read_exact_at(Vec::new(), 0));
        is_send(&file.write_all_at(Vec::new(), 0));
        is_send(&file.stat());
        is_send(&file.set_len(0));
        is_send(&file.sync_all());
        // none of the futures above was polled: nothing but the open ran
        assert_eq!(StdFs.read_dir(dir.path()).unwrap(), ["a"]);
    }
}
