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
use crate::pool::{Abandoned, BlockingPool, Completer, DEFAULT_PRODUCERS, PoolJob, completion, pool_job_lanes};
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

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
    fn read_exact_at(&self, offset: u64, buf: Vec<u8>) -> io::Result<Vec<u8>>;

    /// Writes all of `data` at `offset`, extending the file if needed. Returns `data`, so that the caller can use the
    /// buffer again.
    fn write_all_at(&self, offset: u64, data: Vec<u8>) -> io::Result<Vec<u8>>;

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
    fn read_exact_at(&self, offset: u64, buf: Vec<u8>) -> impl Future<Output = io::Result<Vec<u8>>>;

    /// Writes all of `data` at `offset`, extending the file if needed. Returns `data`, so that the caller can use the
    /// buffer again.
    fn write_all_at(&self, offset: u64, data: Vec<u8>) -> impl Future<Output = io::Result<Vec<u8>>>;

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
    fn read_exact_at(&self, offset: u64, mut buf: Vec<u8>) -> io::Result<Vec<u8>> {
        read_exact_at(&self.0, &mut buf, offset)?;
        Ok(buf)
    }

    fn write_all_at(&self, offset: u64, data: Vec<u8>) -> io::Result<Vec<u8>> {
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

/// Worker threads of the pool that [`PoolFs::default`] uses.
const DEFAULT_POOL_THREADS: usize = 2;

/// One call of [`StdFs`] or [`StdFile`], with its arguments and the completer of its result: what the pool of a
/// [`PoolFs`] runs.
enum FsJob {
    Open { path: PathBuf, mode: OpenMode, done: Completer<io::Result<StdFile>> },
    Read { path: PathBuf, done: Completer<io::Result<Vec<u8>>> },
    Rename { from: PathBuf, to: PathBuf, done: Completer<io::Result<()>> },
    RemoveFile { path: PathBuf, done: Completer<io::Result<()>> },
    CreateDirAll { path: PathBuf, done: Completer<io::Result<()>> },
    ReadDir { dir: PathBuf, done: Completer<io::Result<Vec<OsString>>> },
    Stat { path: PathBuf, done: Completer<io::Result<Option<FileStat>>> },
    SyncDir { dir: PathBuf, done: Completer<io::Result<()>> },
    ReadExactAt { file: Arc<StdFile>, offset: u64, buf: Vec<u8>, done: Completer<io::Result<Vec<u8>>> },
    WriteAllAt { file: Arc<StdFile>, offset: u64, data: Vec<u8>, done: Completer<io::Result<Vec<u8>>> },
    FileStat { file: Arc<StdFile>, done: Completer<io::Result<FileStat>> },
    SetLen { file: Arc<StdFile>, len: u64, done: Completer<io::Result<()>> },
    SyncAll { file: Arc<StdFile>, done: Completer<io::Result<()>> },
}

impl PoolJob for FsJob {
    fn run(self) {
        match self {
            FsJob::Open { path, mode, done } => done.complete(StdFs.open(&path, mode)),
            FsJob::Read { path, done } => done.complete(StdFs.read(&path)),
            FsJob::Rename { from, to, done } => done.complete(StdFs.rename(&from, &to)),
            FsJob::RemoveFile { path, done } => done.complete(StdFs.remove_file(&path)),
            FsJob::CreateDirAll { path, done } => done.complete(StdFs.create_dir_all(&path)),
            FsJob::ReadDir { dir, done } => done.complete(StdFs.read_dir(&dir)),
            FsJob::Stat { path, done } => done.complete(StdFs.stat(&path)),
            FsJob::SyncDir { dir, done } => done.complete(StdFs.sync_dir(&dir)),
            FsJob::ReadExactAt { file, offset, buf, done } => done.complete(file.read_exact_at(offset, buf)),
            FsJob::WriteAllAt { file, offset, data, done } => done.complete(file.write_all_at(offset, data)),
            FsJob::FileStat { file, done } => done.complete(file.stat()),
            FsJob::SetLen { file, len, done } => done.complete(file.set_len(len)),
            FsJob::SyncAll { file, done } => done.complete(file.sync_all()),
        }
    }

    pool_job_lanes!(FsJob);
}

/// Runs the job that `job` makes on `pool` and waits for its result. Nothing is submitted before the first poll.
async fn run_on<T: Send>(pool: &BlockingPool<FsJob>, job: impl FnOnce(Completer<io::Result<T>>) -> FsJob) -> io::Result<T> {
    let (done, result) = completion();
    pool.submit(job(done));
    match result.await {
        Ok(result) => result,
        // the job was dropped without completing: it panicked, which no call of `std::fs` is expected to do
        Err(Abandoned) => Err(io::Error::other("the I/O worker stopped")),
    }
}

/// The file system of the operating system for asynchronous code: each call runs the same `std::fs` call as [`StdFs`]
/// on a pool of blocking threads and returns a future of its result. It needs no async runtime and works with any.
///
/// - [`PoolFs::default`] uses one pool for the whole process, with 2 threads. [`PoolFs::with_threads`] makes a pool of
///   its own. A clone uses the pool of its original.
/// - No thread is started before the first call is awaited. The threads are named `logsquash-io-<n>`. They sleep
///   while there is nothing to do; those of a pool made by `with_threads` exit when the last `PoolFs` and the last
///   file of that pool are dropped, after the calls already started.
/// - The futures are `Send`. A call starts when its future is first polled. Dropping the future after that does not
///   stop the call: it still runs, and its result is dropped.
/// - A thread that awaits a call keeps a lane of the pool's queue until the thread ends, and a pool has lanes for
///   [`PoolOptions::producers`] threads (32 unless set). The calls of a thread that finds no lane free run on that
///   thread itself, blocking it, and so does every call if the operating system gives the pool no thread. A program
///   with more threads than that awaiting file calls sets `producers` with [`PoolFs::with_options`], or with
///   [`PoolFs::configure_default`] for the pool of the whole process.
#[derive(Clone, Debug)]
pub struct PoolFs {
    pool: BlockingPool<FsJob>,
}

/// An open file of [`PoolFs`]. The file closes when this is dropped and the calls already started on it are done.
#[derive(Debug)]
pub struct PoolFile {
    /// Shared with the jobs that run on the file.
    file: Arc<StdFile>,
    pool: BlockingPool<FsJob>,
}

/// The size of the pool of a [`PoolFs`].
///
/// ```
/// use adaptif_gatotkaca_logsquash::{PoolFs, PoolOptions};
///
/// // a server whose runtime has 96 threads that read logs
/// let fs = PoolFs::with_options(PoolOptions { threads: 8, producers: 128 });
/// # drop(fs);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolOptions {
    /// Blocking threads that run the file calls (clamped to 1 to 64). Default 2.
    pub threads: usize,
    /// Threads that can hand calls to the pool at once without running them themselves: every thread that awaits a
    /// file call counts, for as long as it lives (clamped to 1 to 4096). Default 32. Each costs one cache line of
    /// memory, allocated with the pool; set it to at least the number of threads of the async runtime.
    pub producers: usize,
}

impl Default for PoolOptions {
    fn default() -> Self {
        Self { threads: DEFAULT_POOL_THREADS, producers: DEFAULT_PRODUCERS }
    }
}

/// The pool that [`PoolFs::default`] uses, made by its first use or by [`PoolFs::configure_default`].
static DEFAULT_POOL: OnceLock<BlockingPool<FsJob>> = OnceLock::new();

impl PoolFs {
    /// A file system with a pool of its own of `threads` threads (clamped to 1 to 64), and the default number of
    /// producers.
    pub fn with_threads(threads: usize) -> Self {
        Self::with_options(PoolOptions { threads, ..PoolOptions::default() })
    }

    /// A file system with a pool of its own.
    pub fn with_options(options: PoolOptions) -> Self {
        Self { pool: BlockingPool::with_producers(options.threads, options.producers) }
    }

    /// Sets the size of the pool that [`PoolFs::default`] uses (and so every `AsyncStore` opened without a file
    /// system). Call it once, before anything uses that pool. Returns `false`, and changes nothing, if the pool exists
    /// already: its size is fixed when it is made.
    pub fn configure_default(options: PoolOptions) -> bool {
        let mut made = false;
        DEFAULT_POOL.get_or_init(|| {
            made = true;
            BlockingPool::with_producers(options.threads, options.producers)
        });
        made
    }
}

impl Default for PoolFs {
    /// The file system on the pool that the whole process shares: 2 threads and 32 producers unless
    /// [`PoolFs::configure_default`] set them first; started by the first call and never stopped.
    fn default() -> Self {
        let options = PoolOptions::default();
        Self { pool: DEFAULT_POOL.get_or_init(|| BlockingPool::with_producers(options.threads, options.producers)).clone() }
    }
}

impl FsBase for PoolFs {
    type File = PoolFile;
}

impl AsyncFileSystem for PoolFs {
    async fn open(&self, path: &Path, mode: OpenMode) -> io::Result<PoolFile> {
        let path = path.to_path_buf();
        let file = run_on(&self.pool, |done| FsJob::Open { path, mode, done }).await?;
        Ok(PoolFile { file: Arc::new(file), pool: self.pool.clone() })
    }

    async fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let path = path.to_path_buf();
        run_on(&self.pool, |done| FsJob::Read { path, done }).await
    }

    async fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        run_on(&self.pool, |done| FsJob::Rename { from, to, done }).await
    }

    async fn remove_file(&self, path: &Path) -> io::Result<()> {
        let path = path.to_path_buf();
        run_on(&self.pool, |done| FsJob::RemoveFile { path, done }).await
    }

    async fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        let path = path.to_path_buf();
        run_on(&self.pool, |done| FsJob::CreateDirAll { path, done }).await
    }

    async fn read_dir(&self, dir: &Path) -> io::Result<Vec<OsString>> {
        let dir = dir.to_path_buf();
        run_on(&self.pool, |done| FsJob::ReadDir { dir, done }).await
    }

    async fn stat(&self, path: &Path) -> io::Result<Option<FileStat>> {
        let path = path.to_path_buf();
        run_on(&self.pool, |done| FsJob::Stat { path, done }).await
    }

    async fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        let dir = dir.to_path_buf();
        run_on(&self.pool, |done| FsJob::SyncDir { dir, done }).await
    }
}

impl AsyncFileHandle for PoolFile {
    async fn read_exact_at(&self, offset: u64, buf: Vec<u8>) -> io::Result<Vec<u8>> {
        let file = self.file.clone();
        run_on(&self.pool, |done| FsJob::ReadExactAt { file, offset, buf, done }).await
    }

    async fn write_all_at(&self, offset: u64, data: Vec<u8>) -> io::Result<Vec<u8>> {
        let file = self.file.clone();
        run_on(&self.pool, |done| FsJob::WriteAllAt { file, offset, data, done }).await
    }

    async fn stat(&self) -> io::Result<FileStat> {
        let file = self.file.clone();
        run_on(&self.pool, |done| FsJob::FileStat { file, done }).await
    }

    async fn set_len(&self, len: u64) -> io::Result<()> {
        let file = self.file.clone();
        run_on(&self.pool, |done| FsJob::SetLen { file, len, done }).await
    }

    async fn sync_all(&self) -> io::Result<()> {
        let file = self.file.clone();
        run_on(&self.pool, |done| FsJob::SyncAll { file, done }).await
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
        aw!(file.write_all_at(0, bytes))?;
        aw!(file.sync_all())?;
        Ok(())
    }

    /// Writes `bytes` to `<path>.tmp`, syncs it and renames it to `path`, so a crash never leaves a half-written `path`.
    fn write_file_atomically(&self, path: &Path, bytes: Vec<u8>) -> Result<()> {
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        // left by a write that failed: a file that is not there is the usual case
        let _ = aw!(self.remove_file(&tmp));
        aw!(self.write_new_file(&tmp, bytes))?;
        aw!(self.rename(&tmp, path))?;
        Ok(())
    }
}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::tests::block_on;
    use std::task::{Context, Waker};

    #[test]
    fn std_fs_reads_and_writes_at_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        let file = StdFs.open(&path, OpenMode::CreateNew).unwrap();
        assert_eq!(file.write_all_at(0, b"hello world".to_vec()).unwrap(), b"hello world");
        file.write_all_at(6, b"there".to_vec()).unwrap();
        file.write_all_at(13, b"!".to_vec()).unwrap(); // past the end: the gap reads as zeros
        file.sync_all().unwrap();
        assert_eq!(file.read_exact_at(6, vec![0; 5]).unwrap(), b"there");
        assert_eq!(StdFs.read(&path).unwrap(), b"hello there\0\0!");
        assert_eq!(file.stat().unwrap().len, 14);
        assert_eq!(file.read_exact_at(14, Vec::new()).unwrap(), b"");
        let short = file.read_exact_at(10, vec![0; 5]).unwrap_err();
        assert_eq!(short.kind(), io::ErrorKind::UnexpectedEof);
        file.set_len(5).unwrap();
        assert_eq!(StdFs.read(&path).unwrap(), b"hello");
        // one handle, many threads: no cursor is shared
        let file = std::sync::Arc::new(file);
        let readers: Vec<_> = (0..4u64)
            .map(|i| {
                let file = file.clone();
                std::thread::spawn(move || (0..200).all(|_| file.read_exact_at(i, vec![0; 1]).unwrap() == [b"hello"[i as usize]]))
            })
            .collect();
        assert!(readers.into_iter().all(|t| t.join().unwrap()));
    }

    #[test]
    fn std_fs_open_modes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        assert_eq!(StdFs.open(&path, OpenMode::Read).unwrap_err().kind(), io::ErrorKind::NotFound);
        StdFs.open(&path, OpenMode::Write).unwrap().write_all_at(0, b"abc".to_vec()).unwrap();
        assert_eq!(StdFs.open(&path, OpenMode::CreateNew).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        StdFs.open(&path, OpenMode::Write).unwrap().write_all_at(1, b"X".to_vec()).unwrap();
        assert_eq!(StdFs.read(&path).unwrap(), b"aXc", "Write keeps the content");
        assert!(StdFs.open(&path, OpenMode::Read).unwrap().write_all_at(0, b"no".to_vec()).is_err());
        let created = StdFs.open(&path, OpenMode::Create).unwrap();
        assert_eq!(created.stat().unwrap().len, 0, "Create truncates");
        assert_eq!(created.write_all_at(0, b"new".to_vec()).and_then(|_| created.read_exact_at(0, vec![0; 3])).unwrap(), b"new");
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
            see("write returns its buffer", format!("{:?}", $call!(file.write_all_at(0, b"hello world".to_vec())).unwrap()));
            $call!(file.write_all_at(6, b"there".to_vec())).unwrap();
            $call!(file.write_all_at(13, b"!".to_vec())).unwrap();
            $call!(file.sync_all()).unwrap();
            see("read at 6", format!("{:?}", $call!(file.read_exact_at(6, vec![0; 5])).unwrap()));
            see("read nothing at the end", format!("{:?}", $call!(file.read_exact_at(14, Vec::new())).unwrap()));
            see("read past the end", kind($call!(file.read_exact_at(10, vec![0; 5])).unwrap_err()));
            see("whole file", format!("{:?}", $call!(fs.read(&a)).unwrap()));
            let stat = $call!(file.stat()).unwrap();
            see("length", stat.len.to_string());
            see("the path is the open file", (Some(stat) == $call!(fs.stat(&a)).unwrap()).to_string());
            $call!(file.set_len(5)).unwrap();
            see("length after set_len", $call!(file.stat()).unwrap().len.to_string());
            see("whole file after set_len", format!("{:?}", $call!(fs.read(&a)).unwrap()));

            let read_only = $call!(fs.open(&a, OpenMode::Read)).unwrap();
            see("write to a file opened for reading fails", $call!(read_only.write_all_at(0, b"no".to_vec())).is_err().to_string());
            drop(read_only);
            $call!($call!(fs.open(&a, OpenMode::Write)).unwrap().write_all_at(1, b"E".to_vec())).unwrap();
            see("Write keeps the content", format!("{:?}", $call!(fs.read(&a)).unwrap()));
            let created = $call!(fs.open(&b, OpenMode::Create)).unwrap();
            $call!(created.write_all_at(0, b"second file".to_vec())).unwrap();
            drop(created);
            let created = $call!(fs.open(&b, OpenMode::Create)).unwrap();
            see("Create truncates", $call!(created.stat()).unwrap().len.to_string());
            $call!(created.write_all_at(0, b"b".to_vec())).unwrap();
            see("another file, another identity", (cfg!(unix) && $call!(created.stat()).unwrap().id == stat.id).to_string());

            let mut names = $call!(fs.read_dir(&sub)).unwrap();
            names.sort();
            see("names", format!("{names:?}"));
            $call!(fs.rename(&a, &b)).unwrap();
            $call!(fs.sync_dir(&sub)).unwrap();
            see("names after the rename", format!("{:?}", $call!(fs.read_dir(&sub)).unwrap()));
            see("the renamed file", format!("{:?}", $call!(fs.read(&b)).unwrap()));
            see("the replaced file, still open", format!("{:?}", $call!(created.read_exact_at(0, vec![0; 1])).unwrap()));
            see("the renamed file, still open", format!("{:?}", $call!(file.read_exact_at(0, vec![0; 5])).unwrap()));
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

        // the pool of the process, and a pool of one thread that goes with its file system
        let shared = PoolFs::default();
        let (seen, waits) = block_on(async { transcript!(&shared, dir.path().join("shared"), awaited) });
        assert_eq!(seen, expected);
        assert!(waits > 0, "the calls ran on another thread");
        let owned = PoolFs::with_threads(1);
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
        let fs = PoolFs::with_threads(3);
        let tasks: Vec<_> = (0..8u8)
            .map(|task| {
                let (fs, path) = (fs.clone(), dir.path().join(format!("f{task}")));
                std::thread::spawn(move || {
                    block_on(async {
                        let file = fs.open(&path, OpenMode::CreateNew).await.unwrap();
                        for at in 0..50u64 {
                            file.write_all_at(at, vec![task; 1]).await.unwrap();
                        }
                        assert_eq!(file.read_exact_at(0, vec![0; 50]).await.unwrap(), vec![task; 50]);
                        // a call that was started and then dropped still runs; one never polled does not
                        let mut started = std::pin::pin!(file.write_all_at(50, vec![task; 1]));
                        let waker = Waker::noop();
                        let _ = started.as_mut().poll(&mut Context::from_waker(waker));
                        drop(file.write_all_at(51, vec![task; 1]));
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

    #[test]
    fn pool_fs_futures_are_send() {
        fn is_send<T: Send>(_: &T) {}
        fn is_send_and_sync<T: Send + Sync + 'static>() {}
        is_send_and_sync::<PoolFs>();
        is_send_and_sync::<PoolFile>();
        let dir = tempfile::tempdir().unwrap();
        let (fs, path) = (PoolFs::with_threads(1), dir.path().join("a"));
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
        is_send(&file.read_exact_at(0, Vec::new()));
        is_send(&file.write_all_at(0, Vec::new()));
        is_send(&file.stat());
        is_send(&file.set_len(0));
        is_send(&file.sync_all());
        // none of the futures above was polled: nothing but the open ran
        assert_eq!(StdFs.read_dir(dir.path()).unwrap(), ["a"]);
    }
}
