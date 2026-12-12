//! The asynchronous face of a store: [`AsyncStore`], [`AsyncFrame`] and the cursors of its reads.
//!
//! Nothing is implemented here. Every function that touches a file is written once, in the parent module, and expanded
//! into a blocking and an `async` version (see [`crate::maybe`]); the methods below call the `async` versions and are
//! where their documentation lives. What an asynchronous store does differently is in two places: the gates are
//! awaited instead of parking the thread ([`crate::gate`]), and rows of segments are read from blocks that are loaded
//! first and then read without I/O ([`crate::segment::Pinned`]).

use super::{
    CommitTrigger, Frame, FrameAsync, FrameRows, FrameRowsAsync, IndexReport, RecoveryReport, RowIds, RowIdsAsync, Store, StoreAsync,
    StoreLayout, StoreOptions,
};
use crate::error::Result;
use crate::fs::{AsyncFileSystem, PoolFs, StorePool};
use crate::ingest::{IngestOptions, IngestWriter};
use crate::query::{Page, PageResult, Query};
use crate::schema::Schema;
use crate::types::{OwnedValue, Value};
use crate::words::Words;
use adaptif_gatotkaca_threadpool::{BlockingExecutor, GkThreadPool};
use bytes::BytesMut;
use std::path::Path;
use std::sync::Arc;

/// A [`Store`] for asynchronous code: the same folder, the same files and the same rules, with every call that reads
/// or writes a file returning a future. It needs no async runtime and works with any.
///
/// `F` is the [`AsyncFileSystem`] the files of the folder are read and written through: [`PoolFs`], which runs
/// `std::fs` calls on a small pool of threads, unless the store is made with [`AsyncStore::create_in`],
/// [`AsyncStore::open_in`] or [`AsyncStore::open_read_only_in`]. The writer lock and the memory-mapped files (the
/// pending buffer, uncompressed index files) use `std` directly in any case (see [`crate::fs`]).
///
/// What to know when coming from [`Store`]:
///
/// - **`push_row` is not async** ([`AsyncFrame::push_row`]). It writes into the pending buffer in memory and returns;
///   it may block for milliseconds when the mapped pending buffer needs a new chunk file.
/// - **A call is CPU-bound between its awaits.** Compressing a commit, decompressing blocks and evaluating a query run
///   on the task that awaits the call, not on the pool: only the file calls are handed to the file system. A commit of
///   many rows therefore keeps its task busy for as long as a blocking commit keeps its thread; give it a task of its
///   own on a multi-threaded runtime, as a blocking program gives it a thread.
/// - **The futures are `Send` when those of `F` are**, as those of [`PoolFs`] are.
/// - **Drive a commit or a seal to its end.** The future of a read may be dropped at any time. The future of
///   [`commit`](Self::commit), [`commit_if_due`](Self::commit_if_due), [`commit_if_full`](Self::commit_if_full),
///   [`seal`](Self::seal) or [`create_frame`](Self::create_frame) that is dropped while it writes (under a timeout, in a `select`) leaves files written in
///   part: the store then keeps its rows readable and takes new rows (not after a seal), but every later commit, seal
///   and `create_frame` fails with [`Error::Corrupt`](crate::Error::Corrupt) until the store is opened again, as after
///   a panic inside a commit. Opening it finishes the commit, and with
///   [`PendingMode::Mapped`](crate::PendingMode::Mapped) no row is lost.
/// - Waiting for a commit that runs elsewhere (`commit`, `seal`, `create_frame`) suspends the task; it does not block
///   the thread.
/// - A read of committed rows runs over the blocks the store has in memory. When it finds one missing, the missing
///   blocks are loaded and the read runs again from the start. A query usually goes over a segment whose blocks are not
///   cached three times: until it misses the cells of a filter column (at its first row), then over the cells to find
///   which row-heap blocks it needs, then with everything. The rounds before the last are cheap, but the blocks a
///   query reads of one segment are all in memory at once while it evaluates that segment.
pub struct AsyncStore<F: AsyncFileSystem = PoolFs, P = GkThreadPool> {
    /// Visible to the parent module for its tests.
    pub(super) store: Store<F>,
    /// The handle of the pool that runs the file calls. The file system (`PoolFs`) holds a clone, never the owner. When the
    /// store made the pool this is its owner (`GkThreadPool::is_my_pool`), and dropping the store shuts the pool down at
    /// once for every clone. Declared after `store` so that the store is dropped first, while its pool is still there.
    /// `None` for a file system of the caller's (`create_in` and the like), which brings whatever runs its calls.
    pub(super) pool: Option<P>,
}

/// How an [`AsyncStore`] gets the pool that runs its file calls: made by [`AsyncStore::builder`], then
/// [`thread_pool`](Self::thread_pool) to give one, and `create`, `open`, `open_read_only` or `build_indexes` to make the
/// store. With none given the store makes a pool for itself (2 threads named `logsquash-io-<n>`, which exit when the store is
/// dropped, after the calls already started): the store holds the owner of that pool. A pool that is given is the program's:
/// give a **clone** and keep the owner (`GkThreadPool::is_my_pool` is `true` only on the owner, and only the owner can shut a
/// pool down).
///
/// ```
/// use adaptif_gatotkaca_logsquash::{AsyncStore, GkThreadPool};
///
/// // a pool that the program shares with the store: keep a clone for its own blocking work
/// let pool = GkThreadPool::builder().core_threads(2).max_threads(8).build().unwrap();
/// let builder = AsyncStore::builder().thread_pool(pool.clone());
/// // `builder.create(path, options).await` makes a store whose `get_threadpool()` is a clone of `pool`: not its owner, so
/// // the store's drop leaves the pool running for the program
/// # drop(builder);
/// ```
#[derive(Clone, Debug)]
pub struct AsyncStoreBuilder<P = GkThreadPool> {
    pool: Option<P>,
    /// How the pool is made when none was given: only the builder of [`AsyncStore::builder`] can make one (a `GkThreadPool`).
    own: fn() -> std::io::Result<P>,
}

impl Default for AsyncStoreBuilder {
    fn default() -> Self {
        Self { pool: None, own: crate::fs::own_pool }
    }
}

impl<P> AsyncStoreBuilder<P> {
    /// Runs the file calls of the store on `pool`: a [`StorePool`], which is a [`BlockingExecutor`] that can be cloned and
    /// shared (a [`GkThreadPool`], or another engine's handle). Give a **clone** (`pool.clone()`) and keep the owner: the
    /// handle that the store holds is dropped with it, and an owner's drop shuts the pool down for everyone. The calls wait
    /// in the queue of the pool behind the program's own work. A pool given before replaces nothing: the last one counts.
    #[must_use]
    pub fn thread_pool<Q: StorePool>(self, pool: Q) -> AsyncStoreBuilder<Q> {
        AsyncStoreBuilder { pool: Some(pool), own: || Err(std::io::Error::other("no pool was given")) }
    }
}

impl<P: StorePool> AsyncStoreBuilder<P> {
    /// The file system on the pool, and the handle that the store keeps (the given one, or the owner of the pool that this
    /// crate makes). Fails with [`Error::Io`] if that pool cannot start its threads.
    fn file_system(self) -> Result<(PoolFs<P>, P)> {
        let pool = match self.pool {
            Some(pool) => pool,
            None => (self.own)()?,
        };
        Ok((PoolFs::new(&pool), pool))
    }

    /// Creates a new, empty store in `path` (the folder is created if needed and must not hold a store yet).
    pub async fn create(self, path: impl AsRef<Path>, options: StoreOptions) -> Result<AsyncStore<PoolFs<P>, P>> {
        let (fs, pool) = self.file_system()?;
        Ok(AsyncStore::create_in(fs, path, options).await?.holding_pool(pool))
    }

    /// Opens an existing store for reading and writing. See [`Store::open`]: the same errors, the same recovery of pending
    /// rows and of an interrupted commit.
    pub async fn open(self, path: impl AsRef<Path>, options: StoreOptions) -> Result<AsyncStore<PoolFs<P>, P>> {
        let (fs, pool) = self.file_system()?;
        Ok(AsyncStore::open_in(fs, path, options).await?.holding_pool(pool))
    }

    /// Opens an existing store for reading only. It takes no lock, and it follows a writer that keeps its pending rows
    /// mapped, as [`Store::open_read_only`] does.
    pub async fn open_read_only(self, path: impl AsRef<Path>, options: StoreOptions) -> Result<AsyncStore<PoolFs<P>, P>> {
        let (fs, pool) = self.file_system()?;
        Ok(AsyncStore::open_read_only_in(fs, path, options).await?.holding_pool(pool))
    }

    /// Builds the search indexes that are missing in the store at `path`. See [`Store::build_indexes`]. A segment is read
    /// whole before its index is built from it.
    pub async fn build_indexes(self, path: impl AsRef<Path>, options: StoreOptions) -> Result<IndexReport> {
        // the pool is the call's own: it is kept until the indexes are built
        let (fs, _pool) = self.file_system()?;
        AsyncStore::build_indexes_in(fs, path, options).await
    }
}

impl AsyncStore {
    /// How the store gets the pool that runs its file calls: see [`AsyncStoreBuilder`].
    pub fn builder() -> AsyncStoreBuilder {
        AsyncStoreBuilder::default()
    }

    /// Creates a new, empty store in `path` (the folder is created if needed and must not hold a store yet), on a pool
    /// that the store makes for itself: `AsyncStore::builder().create(path, options)`.
    pub async fn create(path: impl AsRef<Path>, options: StoreOptions) -> Result<Self> {
        Self::builder().create(path, options).await
    }

    /// Opens an existing store for reading and writing, on a pool that the store makes for itself. See [`Store::open`]: the
    /// same errors, the same recovery of pending rows and of an interrupted commit.
    pub async fn open(path: impl AsRef<Path>, options: StoreOptions) -> Result<Self> {
        Self::builder().open(path, options).await
    }

    /// Opens an existing store for reading only, on a pool that the store makes for itself. It takes no lock, and it
    /// follows a writer that keeps its pending rows mapped, as [`Store::open_read_only`] does.
    pub async fn open_read_only(path: impl AsRef<Path>, options: StoreOptions) -> Result<Self> {
        Self::builder().open_read_only(path, options).await
    }

    /// Builds the search indexes that are missing in the store at `path`, on a pool that is made for the call. See
    /// [`Store::build_indexes`]. A segment is read whole before its index is built from it.
    pub async fn build_indexes(path: impl AsRef<Path>, options: StoreOptions) -> Result<IndexReport> {
        Self::builder().build_indexes(path, options).await
    }
}

impl<F: AsyncFileSystem> AsyncStore<F> {
    /// A store over a file system of the caller's: it owns no pool (the builder adds one).
    fn over(store: Store<F>) -> Self {
        Self { store, pool: None }
    }

    /// Makes this store hold `pool`: the handle it was given, or the owner of the pool that it made.
    fn holding_pool<P: StorePool>(self, pool: P) -> AsyncStore<F, P> {
        AsyncStore { store: self.store, pool: Some(pool) }
    }

    /// [`AsyncStore::create`] through the file system `fs`.
    pub async fn create_in(fs: F, path: impl AsRef<Path>, options: StoreOptions) -> Result<Self> {
        Ok(Self::over(Store::<F>::create_in(fs, path, options).await?))
    }

    /// [`AsyncStore::open`] through the file system `fs`.
    pub async fn open_in(fs: F, path: impl AsRef<Path>, options: StoreOptions) -> Result<Self> {
        Ok(Self::over(Store::<F>::open_in(fs, path, options).await?))
    }

    /// [`AsyncStore::open_read_only`] through the file system `fs`.
    pub async fn open_read_only_in(fs: F, path: impl AsRef<Path>, options: StoreOptions) -> Result<Self> {
        Ok(Self::over(Store::<F>::open_read_only_in(fs, path, options).await?))
    }

    /// [`AsyncStore::build_indexes`] through the file system `fs`.
    pub async fn build_indexes_in(fs: F, path: impl AsRef<Path>, options: StoreOptions) -> Result<IndexReport> {
        Store::<F>::build_indexes_in(fs, path, options).await
    }
}

impl<F: AsyncFileSystem, P: StorePool> AsyncStore<F, P> {
    /// The pool that runs the file calls of this store: `Some` for a store made by [`AsyncStore::builder`] or the
    /// constructors without `_in`, `None` for one made with a file system of your own (`create_in` and the like). Clone it to
    /// share it with the rest of the program: a clone is not the owner and cannot shut the pool down.
    ///
    /// **Who owns the pool is the pool's own answer**: `store.get_threadpool().is_some_and(|pool| pool.is_my_pool())` is
    /// `true` for the pool that the store made (the builder was given none), and `false` for one that was given as a clone.
    /// The pool that the store made ends with the store: its drop shuts the pool down for every clone, and the file calls of
    /// a dataframe that outlived it are cancelled ("task was cancelled"). A given pool is the program's: it runs on while
    /// the program keeps its owner.
    pub fn get_threadpool(&self) -> Option<&(impl BlockingExecutor + Clone)> {
        self.pool.as_ref()
    }

    /// The pool of this store as its own type, for the crate's tests (which need what the interface does not show).
    #[cfg(test)]
    pub(crate) fn pool_handle(&self) -> Option<&P> {
        self.pool.as_ref()
    }

    /// The word store shared by all dataframes.
    pub fn words(&self) -> &Arc<Words> {
        self.store.words()
    }

    /// The folder.
    pub fn path(&self) -> &Path {
        self.store.path()
    }

    /// What opening the store found in its pending buffer: rows recovered from a process that ended without committing,
    /// and whether the pending files were missing.
    pub fn recovery(&self) -> RecoveryReport {
        self.store.recovery()
    }

    /// Bytes of decoded blocks, and of indexes loaded on demand, that the store holds now. See [`Store::cached_bytes`].
    pub fn cached_bytes(&self) -> usize {
        self.store.cached_bytes()
    }

    /// The layout of this folder. See [`Store::layout`].
    pub fn layout(&self) -> StoreLayout {
        self.store.layout()
    }

    /// The most segment files the store keeps open at once (default 64). See [`Store::max_open_segments`].
    pub fn max_open_segments(&self) -> usize {
        self.store.max_open_segments()
    }

    /// Changes the most segment files the store keeps open (at least 1). Lowering it closes the least recently used
    /// files at once. Read results do not depend on it, only how often a file is reopened.
    pub fn set_max_open_segments(&self, limit: usize) {
        self.store.set_max_open_segments(limit);
    }

    /// Segment files the store has open now.
    pub fn open_segment_files(&self) -> usize {
        self.store.open_segment_files()
    }

    /// Whether rows can still be added.
    pub fn is_writable(&self) -> bool {
        self.store.is_writable()
    }

    /// Bytes the pending rows take: the cells and row heaps of all dataframes and the words added since the last commit
    /// (including those of a commit under way). It reads no file.
    pub fn pending_bytes(&self) -> u64 {
        self.store.pending_bytes()
    }

    /// Adds a dataframe. It is recorded in the manifest at once, so read-only stores see it; its rows are pending until
    /// the next commit. It waits for a commit running elsewhere.
    pub async fn create_frame(&self, name: &str, schema: Schema) -> Result<AsyncFrame<F>> {
        Ok(AsyncFrame { frame: self.store.create_frame(name, schema).await? })
    }

    /// The dataframe with the given name. A read-only store that follows a writer looks for a dataframe the writer
    /// created since this store was opened.
    pub async fn frame(&self, name: &str) -> Result<AsyncFrame<F>> {
        Ok(AsyncFrame { frame: self.store.frame(name).await? })
    }

    /// Names of all dataframes. A read-only store that follows a writer reads the manifest again first, and fails if
    /// it cannot.
    pub async fn frame_names(&self) -> Result<Vec<String>> {
        self.store.frame_names().await
    }

    /// Rows not committed yet in all dataframes, including those of a commit under way. A read-only store that follows
    /// a writer first picks up the writer's commits, which is why this is `async`, and fails if it cannot.
    pub async fn pending_rows(&self) -> Result<u64> {
        self.store.pending_rows().await
    }

    /// Commits if any dataframe has at least `segment_rows` pending rows. Returns whether it committed.
    pub async fn commit_if_full(&self) -> Result<bool> {
        self.store.commit_if_full().await
    }

    /// Commits when it is due: a dataframe has `segment_rows` pending rows, the pending rows take
    /// `commit_policy.max_bytes`, or the oldest pending row is `commit_policy.max_age` old. Returns what triggered the
    /// commit, or `None`; also `None`, at once, while a commit runs elsewhere (its rows are being committed). Call it
    /// regularly while writing, best from a task of its own.
    pub async fn commit_if_due(&self) -> Result<Option<CommitTrigger>> {
        self.store.commit_if_due().await
    }

    /// Writes everything pending to disk: new words, one segment per dataframe with new rows, then the manifest. Rows
    /// pushed meanwhile go to the next commit; `push_row` waits only while the pending rows are taken over, not while
    /// they are compressed and written. The compression runs on the task that awaits this.
    pub async fn commit(&self) -> Result<()> {
        self.store.commit().await
    }

    /// Commits and closes the store for writing; it can only be opened read-only afterwards (log rotation). While it
    /// runs, `push_row` fails with [`Error::ReadOnly`](crate::Error::ReadOnly) instead of waiting; if the seal fails,
    /// the store is writable again and no row is lost. The writer lock is released at once. Do not drop the future
    /// before it is done (see the type's documentation).
    pub async fn seal(&self) -> Result<()> {
        self.store.seal().await
    }

    /// The ordinal of a word in the shared heap (including the words of pending rows); `Ok(None)` if the store does not
    /// have it. Fails when a read-only store that follows a writer cannot pick up the writer's words.
    pub async fn lookup_word(&self, word: &str) -> Result<Option<u32>> {
        self.store.lookup_word(word).await
    }

    /// Up to `limit` words that start with `prefix`, in byte order (for suggestions). A sealed store answers from its
    /// memory-mapped word table; otherwise the words in memory are scanned, on the task that awaits this.
    pub async fn words_with_prefix(&self, prefix: &str, limit: usize) -> Result<Vec<String>> {
        self.store.words_with_prefix(prefix, limit).await
    }

    /// Checks every stored checksum (all blocks of the heap and the segments, the segment indexes and the word table).
    /// Reads every file.
    pub async fn verify(&self) -> Result<()> {
        self.store.verify().await
    }

    /// Size in bytes of the files of the store (manifest, heap, segments and indexes). The pending buffer is not
    /// counted.
    pub async fn disk_bytes(&self) -> Result<u64> {
        self.store.disk_bytes().await
    }
}

/// One dataframe of an [`AsyncStore`]: a [`Frame`] whose reads return futures. It is a handle: cloning it is cheap,
/// and all clones are the same dataframe.
///
/// Writing is not async: [`AsyncFrame::push_row`] returns when the row is in the pending buffer. The reads are CPU-bound
/// between their awaits (decompression, decoding, query evaluation) and run on the task that awaits them.
pub struct AsyncFrame<F: AsyncFileSystem = PoolFs> {
    frame: Arc<Frame<F>>,
}

// not derived: a derive would ask for `F: Clone` on the impl, which says nothing about the handle
impl<F: AsyncFileSystem> Clone for AsyncFrame<F> {
    fn clone(&self) -> Self {
        Self { frame: Arc::clone(&self.frame) }
    }
}

impl<F: AsyncFileSystem> AsyncFrame<F> {
    /// The name given when the dataframe was created.
    pub fn name(&self) -> &str {
        self.frame.name()
    }

    /// The schema.
    pub fn schema(&self) -> &Schema {
        self.frame.schema()
    }

    /// Bytes the pending rows of this dataframe take (cells and row heap), including those of a commit under way.
    pub fn pending_bytes(&self) -> u64 {
        self.frame.pending_bytes()
    }

    /// Appends a row and returns its row number. **Synchronous**: the row goes into the pending buffer, in memory or in
    /// memory-mapped files, with no call of the file system of the store. It may block for milliseconds when the mapped
    /// buffer needs a new chunk file, and for the moment a commit takes the pending rows over. With
    /// [`PendingMode::Mapped`](crate::PendingMode::Mapped) the row survives a crash of the process once this returns; it
    /// is in a segment after [`AsyncStore::commit`]. Fails with [`Error::ReadOnly`](crate::Error::ReadOnly) if the
    /// store is read-only, sealed or being sealed, or was dropped.
    pub fn push_row(&self, row: &[Value<'_>]) -> Result<u64> {
        self.frame.push_row(row)
    }

    /// Starts an [`IngestWriter`] for this dataframe: a thread of the library that pushes the rows other threads or
    /// tasks send to it. See [`Frame::ingest`]. This is the way to add rows from asynchronous code without
    /// [`push_row`](Self::push_row) on a task: [`IngestSender::send`](crate::IngestSender::send) does not wait when the
    /// writer is not bounded. [`IngestWriter::flush`] and [`IngestWriter::close`] block the thread that calls them.
    /// The writer does not commit: keep calling [`AsyncStore::commit_if_due`].
    pub fn ingest(&self, options: IngestOptions) -> Result<IngestWriter> {
        self.frame.ingest(options)
    }

    /// Number of rows, committed and pending. A read-only store that follows a writer first picks up the writer's
    /// commits, which is why this is `async`, and fails if it cannot (a count of 0 would look like an empty dataframe).
    pub async fn len(&self) -> Result<u64> {
        self.frame.len().await
    }

    /// Whether there are no rows.
    pub async fn is_empty(&self) -> Result<bool> {
        self.frame.is_empty().await
    }

    /// Rows not committed yet: pushed since the last commit, including those of a commit under way. A read-only store
    /// counts the rows the writer has published. Fails as [`len`](Self::len) does.
    pub async fn pending_rows(&self) -> Result<u64> {
        self.frame.pending_rows().await
    }

    /// Reads one row.
    pub async fn row(&self, row: u64) -> Result<Vec<OwnedValue>> {
        self.frame.row(row).await
    }

    /// Reads one value.
    pub async fn value(&self, row: u64, column: usize) -> Result<OwnedValue> {
        self.frame.value(row, column).await
    }

    /// Writes the text of a string cell into `out` (after what `out` holds); `false` for null.
    pub async fn write_string(&self, row: u64, column: usize, out: &mut BytesMut) -> Result<bool> {
        self.frame.write_string(row, column, out).await
    }

    /// The row numbers that match `query`, in insertion order, evaluated one segment at a time and then over the pending
    /// rows: [`AsyncRowIds::next`] gives them one by one. The search works on a snapshot taken when it starts: rows
    /// pushed or committed later are not seen.
    pub async fn search(&self, query: &Query) -> Result<AsyncRowIds<'_, F>> {
        Ok(AsyncRowIds { ids: self.frame.search(query).await? })
    }

    /// The number of rows that match `query`.
    pub async fn count(&self, query: &Query) -> Result<u64> {
        self.frame.count(query).await
    }

    /// One page of the rows that match `query`, optionally sorted by a fixed-size column (nulls last). Without `order_by` only
    /// the rows of the page are kept in memory; with it every match is (about 50 bytes each): see
    /// [`Frame::search_page`](crate::Frame::search_page) for what a page costs.
    pub async fn search_page(&self, query: &Query, page: &Page) -> Result<PageResult> {
        self.frame.search_page(query, page).await
    }

    /// A cursor over all rows in insertion order: [`AsyncFrameRows::next`] gives them one by one. It ends at the rows
    /// the dataframe has when it gets there, as the iterator of [`Frame::rows`] does.
    pub fn rows(&self) -> AsyncFrameRows<'_, F> {
        AsyncFrameRows { rows: FrameRows::new(&self.frame) }
    }
}

/// The row numbers that match a query, one by one; see [`AsyncFrame::search`]. It is no `Iterator`, because getting
/// the next one may read a file.
pub struct AsyncRowIds<'a, F: AsyncFileSystem = PoolFs> {
    ids: RowIds<'a, F>,
}

impl<F: AsyncFileSystem> AsyncRowIds<'_, F> {
    /// The next matching row number; `None` after the last. After an error the cursor is at its end. One segment (or
    /// the pending rows) is evaluated when the matches of the one before are used up, on the task that awaits this.
    pub async fn next(&mut self) -> Option<Result<u64>> {
        self.ids.next_row().await
    }
}

/// The rows of an [`AsyncFrame`], one by one; see [`AsyncFrame::rows`].
pub struct AsyncFrameRows<'a, F: AsyncFileSystem = PoolFs> {
    rows: FrameRows<'a, F>,
}

impl<F: AsyncFileSystem> AsyncFrameRows<'_, F> {
    /// The next row; `None` after the last row the dataframe has now.
    pub async fn next(&mut self) -> Option<Result<Vec<OwnedValue>>> {
        self.rows.next_row().await
    }
}
