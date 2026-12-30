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
/// ```rust,ignore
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
