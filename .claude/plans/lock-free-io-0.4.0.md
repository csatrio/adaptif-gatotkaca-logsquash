# Lock-free state, SQLite-style writer lock, pluggable sync and async file I/O (0.4.0)

Status: specified 2026-11-30. Phase 1 built 2026-11-30 (`just verify` green: 143 tests, 117 without default
features). Phase 2 built 2026-11-30 (149 tests, 123 without default features). Phase 3 built 2026-11-30 (166 tests, 136 without default features). Phase 4 built 2026-11-30 (173 tests, 143 without default features). Phase 5 built 2026-11-30 (195 tests, 165 without default features; `just miri` and `just loom` clean). Phase 6 built 2026-11-30 (229 tests, 196 without default features). Phase 7 built 2026-11-30 (242 tests, 209 without default features). Phase 8 built 2026-11-30 (242 tests, 209 without default features, 4 doctests; `just miri` and `just loom` clean; the measurements of phase 8 are deferred, see "Plan changes"). **All phases are built.** Phases were built in order; each ended with `just verify`.
Read at commit `0ed2187`. Symbols are the reference; line numbers are a convenience.

## Decisions (user Q&A, 2026-11-30)

The request: "reduce locks as much as possible, and use minimum number of threads and resources"; "traits abstraction
is zero cost, use inline macro if not possible, avoid dyn"; "mpsc channels and other necessary channels implemented
using adaptif-gatotkaca-utils crate" (0.17.0); "the necessary file locking is implemented as per sqlite
specification"; "have both async file and non async file paths using traits ... the non async uses std file
underneath, and async implementation uses a simple std lib based blocking thread pool. user can swap these
implementation"; "eliminate potential deadlock condition"; "correctness and bug fixes for the locking".

| # | Question | Answer (user's words) |
|---|---|---|
| U1 | Write path: library writer thread fed by MPSC, or caller thread? | "Both, selectable" |
| U2 | How deep does async go? | "True async I/O": `FileSystem` and `AsyncFileSystem` traits, `Store` generic over them, I/O-bearing calls get async twins generated from one body by an internal macro, `push_row` stays sync |
| U3 | Which part of SQLite's locking? | "Writer only, SQLite VFS mechanics": byte-range locks at SQLite's offsets, per-process inode table with deferred close, EINTR retry; the writer holds RESERVED; readers still take no lock |
| U4 | Default async pool and the unsafe rule? | "Allow a third unsafe module" (`src/pool.rs`, `GkTreiberMpmc`) |
| U5 | Byte-range locks on Unix? | "Add `nix`"; Windows keeps a whole-file `LockFileEx` through `fs4` |
| U6 | Atomically swappable `Arc`? | "Add `arc-swap`" behind one internal type |
| U7 | Release? | "fold into the planned, and we do 0.4.0 now." |
| U8 | Unattended work | "on each phase, you look for the unused worktree, or any temporary files left behind by loom or miri to be deleted, so that you didn't ran out of disk space" |

Reading of U7 (mine, to be corrected if wrong): this work is released as **0.4.0** and is recorded in `DESIGN.md`
next to the planned version 3 (section 15), which stays planned and is **not** built here; section 15 is edited where
this work changes what it builds on (the word store, the caches).

These reverse or amend earlier decisions: 23/27/64 (one `RwLock` around heap and dictionary), 49 (one store-wide
mutex for everything), 103/130 ("the library starts no thread": now only on request, D11), 122 (whole-file lock,
`rustix`).

## Decided here

Each is mine and can be overruled.

- **D1. Lock offsets.** Unix: one exclusive byte at `RESERVED_BYTE = 0x4000_0001` (SQLite `os.h`: `PENDING_BYTE`
  `0x4000_0000`, `RESERVED_BYTE` +1, `SHARED_FIRST` +2, `SHARED_SIZE` 510). SHARED and PENDING are not taken: no
  reader takes SHARED (U3), so they would exclude nobody; the constants are defined for a later reader protocol. A
  0.2.2 writer locks the whole file, which covers this byte, so old and new writers still exclude each other.
- **D2. The process-wide lock table stays a `Mutex`.** SQLite guards its inode table with one mutex for the same
  reason: open, lock, unlock and close of a locked file must be atomic against each other in one process. It is a
  leaf (nothing is acquired under it), taken only at open, seal and drop.
- **D3. A file system implementation does I/O on local paths; it is not a virtual file system.** Writer locks
  (`lock.rs`) and memory-mapped files (`mapped.rs`, `filebytes.rs`, the pending epoch files) keep using `std` on the
  same paths, whatever implementation is plugged in. Reason: locks and maps are properties of the local OS (golden
  rule 10), and a trait that abstracts them needs `dyn` or a second set of associated types for no present user.
- **D4. Both traits take and return owned buffers** (`Vec<u8>` in, `Vec<u8>` back). Reason: a blocking pool and
  completion-based I/O (io_uring) cannot borrow from the caller's stack, and one call shape lets one macro body
  serve both.
- **D5. Async futures are not required to be `Send` by the trait.** The default `PoolFs` futures are `Send`, so
  `AsyncStore<PoolFs>` futures are `Send` (asserted by a compile test); a thread-per-core implementation may return
  `!Send` futures. Auto traits flow through the generic code.
- **D6. Async reads are "pure evaluation over pinned blocks, load what is missing, retry".** The row, value and
  query code stays one synchronous, pure implementation over `RowSource`. Reason: `RowSource` is used through
  callbacks and iterators; making it async would need boxed futures (`dyn`) or a second query engine. Cost: a miss
  re-runs the evaluation of one unit; bounded by the number of blocks of the unit (D6 in Design, "Reads").
- **D7. Write-side I/O is "encode in memory, then write".** Segment, index, heap, word-table and manifest bytes are
  produced by pure functions; only short driver functions touch the file system and only those are under the macro.
- **D8. Words: per-word `OnceLock<Box<str>>` slots in geometric buckets, chained hash by ordinal.** All safe `std`;
  readers are wait-free. Words are staged per row and published only when the row succeeds, so the shared structure
  never rolls back. Expected memory per word is about the same as today (slot 32 B + allocation + 4 to 8 B of table,
  against 32 B dictionary entry + 8 B key + heap bytes); it is measured in phase 4 and reported.
- **D9. Three small locks remain, all leaves or single-purpose**, because their safe lock-free replacement would need
  `unsafe` outside the three permitted modules: the writer token (multi-threaded `push_row` on the caller's thread
  needs mutual exclusion by definition), `Words::writer` (taken under the token, never by a reader), the waiter list
  of a `Gate` (touched only when a commit or reload is already running). `DataFrame`'s own `RwLock` stays for the
  public in-memory type and `PendingMode::Memory` ("0.1 behaviour").
- **D10. A seal no longer makes pushes wait.** The freeze of a seal clears the writable flag under the writer token;
  pushes get `Error::ReadOnly` at once. If the seal fails, the flag is set again. Reason: the old behaviour held the
  write mutex across file I/O, which cannot be done across an `.await`.
- **D11. Threads.** None for a sync `Store`. The blocking pool starts on the first async file operation: 2 workers
  by default (`PoolFs::with_threads(n)`, 1..=64), process-wide for `PoolFs::default()`. An `IngestWriter` starts one
  thread per store, only when asked for. It pushes only; commits stay the caller's (`commit_if_due`), so the ingest
  thread never stalls in a commit and needs no second thread.
- **D12. Windows** keeps `fs4` whole-file locks (U5) and is build-checked only (`cargo xwin check`) on this machine.
- **D13. `rustix` is removed** (its only use was the lock); `nix` (features `fs`) replaces it on Unix.
- **D14. Disk hygiene (U8)** is a step of every phase gate (see Phases).

## What the code shows

- `src/lock.rs`: `FileLock`, table `HELD: Mutex<Option<HashMap<Key, Arc<File>>>>`.
  - **Bug L1 (lost lock).** `Drop for FileLock` removes the key and unlocks under `HELD`, but the file handle closes
    after the guard is released (fields drop after `drop` returns). A second `try_lock` of the same file in this
    process can open, lock and insert in between; the first handle's close then releases the new lock (POSIX: closing
    any descriptor of a file drops all the process's locks on it). Two writers can follow.
  - **Bug L2 (descriptor leak).** `std::mem::forget(file)` on the "replaced since the check" path.
  - **Bug L3 (lock on an unlinked file).** `FileLock::remove` unlinks a held lock file. A process that opened the
    path before the unlink then locks the dead inode and believes it holds the name. Nothing re-checks the path.
  - `try_lock_file` does not retry `EINTR`.
- `src/store.rs`, `Shared`: `write_mutex`, `commit_lock`, `committed`, `frames`, `word_table`, `epochs`,
  `reload_lock`, `lock`, `pending_locks`; `Frame::state: RwLock<FrameState>`; `Pending::index: Mutex`.
  - `Shared::commit_locked` holds `write_mutex` across `finish` (file I/O, seconds) for a seal and a switch commit.
  - `commit_lock` is held across the whole commit; `reload_lock` across manifest and segment reads.
  - A switch commit (`needs_switch`) can only happen in `Store::open_from`: `Committed::{mapped, pending_dir,
    store_id}` are only ever set from the options afterwards.
- `src/words.rs`: `SharedWords = Arc<RwLock<WordStore>>`, public through `Store::words()`. `MappedFrame::push_row`
  holds it for writing for the whole row; `Frame::row`, `search_unit` hold it for reading across block reads.
- `src/mapped.rs`, `Region`: `chunks: RwLock<Vec<Arc<Chunk>>>`, `cursor: Mutex<u64>`; the `SAFETY` comment of
  `append` rests on "the writer is serialized by `cursor`".
- `src/pending.rs`: `Epoch::progress: Mutex<WordsProgress>`, `MappedFrame::writer: Option<Mutex<FrameWriter>>`.
- `src/segment.rs`: `Handle::file: Mutex<File>` (seek + read), `FilePool::state: Mutex<PoolState>` taken on every
  block read, `SegmentReader::cache: Mutex<Cache>`.
- `dyn`: `&dyn RowSource` (query, index, store), `&mut dyn FnMut` in `RowSource::with_entry`,
  `&'static dyn Splitter` in `query::splitter_for`.
- `adaptif-gatotkaca-utils` 0.17.0 (`AGENTS.md`, `src/treiber_channel/mpmc.rs` module docs): `GkTreiberChannel` is
  a safe MPSC API (`sender()`, `receiver()`, `send`, `recv`, `recv_timeout`, `try_recv`); `GkTreiberMpmc` needs
  `unsafe GkMpmcLane::push(NonNull<N>)`, intrusive `TreiberNode` jobs, at most 32 lanes, and the pool implements the
  park/wake handshake (`fence(SeqCst)` on both sides, `has_work`, timed park while `shared_chains() > 0`).
- `rustix::fs::fcntl_lock` (1.1.6, `src/backend/libc/fs/syscalls.rs`) always sets `l_start = 0, l_len = 0`.
- Tools: `cargo +nightly miri` is installed; `loom` comes with `--cfg gk_loom`.

## Design

### 1. Modules

| Module | New | Owns | `unsafe` |
|---|---|---|---|
| `lock.rs` | rewritten | writer lock, inode table | no |
| `fs.rs` | yes | `FileSystem`, `FileHandle`, `AsyncFileSystem`, `AsyncFileHandle`, `OpenMode`, `StdFs`, `PoolFs` | no |
| `pool.rs` | yes | `BlockingPool`, `Completion` | yes (U4) |
| `snapshot.rs` | yes | `Snapshot<T>`, `SnapshotOption<T>` over `arc-swap` | no |
| `gate.rs` | yes | `Gate` | no |
| `maybe.rs` | yes | the macro that expands one body to sync and async | no |
| `words.rs` | rewritten | `Words`, `WordsWriter` | no |
| `ingest.rs` | yes | `IngestWriter`, `IngestSender` | no |
| `sync.rs` | kept | poison helpers for the remaining locks | no |

### 2. Lock inventory after the work

| Lock | Kind | Held across | Acquired under | Acquires |
|---|---|---|---|---|
| `lock::TABLE` | `Mutex` | open, fstat, `fcntl`, close of one file | anything | nothing |
| `Shared::writer` (token) | `Mutex<WriterState>` | one row; one freeze; `create_frame` (one manifest write, sync only, see 6.4) | commit gate | `Words::writer`, `DataFrame::inner` |
| `Words::writer` | `Mutex<WordsWriter>` | one row's staging and publish | writer token, or reload gate | nothing |
| `Gate::waiters` | `Mutex<Vec<Waiter>>` | a push or drain of the list | gate users | nothing |
| `DataFrame::inner` | `RwLock` | one push; one pure read or encode | writer token (push) | nothing |

Gates (`commit`, `reload`) are not locks: they are atomic flags with a waiter list, never held by a thread that
waits for a lock above it. Order: **commit gate, then writer token, then `Words::writer`**. `reload` gate is only
used by read-only stores, which never take the commit gate or the token. No reader of a writable store takes any
lock except `DataFrame::inner` in memory mode. That is the whole graph; it has no cycle.

### 3. `lock.rs`

```rust
pub(crate) const PENDING_BYTE: u64 = 0x4000_0000;      // reserved for a reader protocol
pub(crate) const RESERVED_BYTE: u64 = PENDING_BYTE + 1; // the writer lock
pub(crate) const SHARED_FIRST: u64 = PENDING_BYTE + 2;  // reserved
pub(crate) const SHARED_SIZE: u64 = 510;                // reserved

struct Inode { file: Arc<File>, /// handles opened on this file while it was locked: closed when the lock goes
               unused: Vec<File> }
static TABLE: Mutex<Option<HashMap<Key, Inode>>>;
pub(crate) struct FileLock { key: Key, file: Arc<File>, path: PathBuf }
impl FileLock {
    pub(crate) fn try_lock(path: &Path) -> Result<Self>;
    pub(crate) fn file(&self) -> &File;
    pub(crate) fn remove(self);
}
```

`try_lock`, all under `TABLE`:
- T1. `key_of_path`; in the table: `Err(Locked)`. `NotFound`: go on. Other error: `Err(Io)`.
- T2. Open read+write, create, no truncate. `key_of_file`.
- T3. Key now in the table (replaced by hand since T1): push the handle on that inode's `unused`, `Err(Locked)`.
- T4. Take the lock (Unix: `F_SETLK`, `F_WRLCK`, `SEEK_SET`, `l_start = RESERVED_BYTE`, `l_len = 1`, retried while
  `EINTR`; `EAGAIN`/`EACCES` mean held elsewhere. Elsewhere: `fs4` whole file). Held elsewhere: close, `Err(Locked)`.
  Closing is safe here: this process holds no lock on that inode (T1, T3).
- T5. **Unlinked check (fixes L3).** `key_of_path` again. Differs from the handle's key, or `NotFound`: unlock,
  close, go to T1; after 3 rounds `Err(Io(other, "the lock file keeps being replaced"))`.
- T6. Insert `Inode { file, unused: [] }`; return.

`Drop` (fixes L1, L2), all under `TABLE`: remove the entry; unlock; drop `unused`; then drop the entry's `Arc<File>`
and `self.file` **before the guard**. `FileLock` therefore stores `file: Option<Arc<File>>` taken in `drop`. After the
guard is released no handle of the inode is open in this process.
`remove`: `remove_file(path)` (error ignored), then `Drop`.

Invariants: K1 a file in the table has exactly the table's handle plus `unused` open in this crate. K2 every close
of a handle of a table file happens under `TABLE` after its unlock. K3 a returned `FileLock` names the inode the
path names at T5.

Async: `try_lock` is called inline from async code (four non-blocking syscalls).

### 4. `fs.rs`

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode { Read, /// read+write, created if missing, not truncated
                    Write, /// created, truncated
                    Create, /// created, fails with AlreadyExists if present
                    CreateNew }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStat { pub len: u64, /// (device, inode) on Unix, (0, 0) elsewhere
                      pub id: (u64, u64) }

pub trait FileHandle: Send + Sync + 'static {
    /// Fills `buf` from `offset`; `UnexpectedEof` if the file is shorter. Returns `buf`.
    fn read_exact_at(&self, offset: u64, buf: Vec<u8>) -> io::Result<Vec<u8>>;
    /// Writes all of `data` at `offset`. Returns `data` for reuse.
    fn write_all_at(&self, offset: u64, data: Vec<u8>) -> io::Result<Vec<u8>>;
    fn stat(&self) -> io::Result<FileStat>;
    fn set_len(&self, len: u64) -> io::Result<()>;
    fn sync_all(&self) -> io::Result<()>;
}
pub trait FileSystem: Clone + Send + Sync + 'static {
    type File: FileHandle;
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Self::File>;
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;          // whole file
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;
    /// File names (not paths) in `dir`, any order.
    fn read_dir(&self, dir: &Path) -> io::Result<Vec<OsString>>;
    /// `Ok(None)` if nothing is there.
    fn stat(&self, path: &Path) -> io::Result<Option<FileStat>>;
    /// Makes renames and creations in `dir` durable. A no-op where the OS has no directory sync.
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;
}
```

`AsyncFileHandle` and `AsyncFileSystem` have the same methods with the same names and arguments, each returning
`impl Future<Output = io::Result<..>>` (no `Send` bound, D5), `type File: AsyncFileHandle`.

Contract for both: methods may be called from any thread and concurrently on one handle (positional I/O: no shared
cursor); a handle closes when dropped; errors are `io::Error` and become `Error::Io`; no method panics.

- `StdFs` (unit struct, `Default`): `std::fs`; `read_exact_at`/`write_all_at` through
  `std::os::unix::fs::FileExt` on Unix and a `seek_read`/`seek_write` loop on Windows; `sync_dir` opens the
  directory and calls `sync_all` on Unix, no-op elsewhere (what `store::sync_dir` does today).
- `PoolFs { pool: BlockingPool }`: every method builds an `FsJob` and awaits its `Completion`; the job runs the
  `StdFs` method. `PoolFs::default()` uses the process-wide pool; `PoolFs::with_threads(n)` owns one.

### 5. `pool.rs` (`#![allow(unsafe_code)]`)

```rust
pub(crate) trait PoolJob: Send + 'static { fn run(self); }
pub(crate) struct BlockingPool<J: PoolJob> { inner: Arc<PoolInner<J>> }   // Clone
impl<J: PoolJob> BlockingPool<J> {
    pub(crate) fn new(threads: usize) -> Self;      // spawns nothing
    pub(crate) fn submit(&self, job: J);            // never blocks, never fails
}
pub(crate) struct Completion<T> { .. }              // Future<Output = T>, Send if T: Send
pub(crate) fn completion<T: Send>() -> (Completer<T>, Completion<T>);
```

- Jobs are an enum (`FsJob`, one variant per `StdFs` method, each carrying its arguments and a `Completer`), run by
  `match`: static dispatch, no boxed closure.
- Node: `struct Node<J> { next: AtomicPtr<Node<J>>, job: ManuallyDrop<J> }`, `Box`-allocated, `TreiberNode` with the
  default `drop_node`. A worker takes the job out with `Box::from_raw` before running it.
- Queue: `GkTreiberMpmc<Node<J>>` with the default config. Lanes: a thread-local table `pool id -> GkMpmcLane`
  (one lane per producing thread per pool). `lane()` failing with `TOO_MANY_LANES` (more than 32 producing
  threads): the job runs on the submitting thread (correct, only slower; counted in `PoolInner::inline_runs`).
- Start: workers are spawned on the first `submit` (`OnceLock`), named `logsquash-io-<n>`. A spawn failure for
  worker 0 runs the job inline as above; for later workers it is ignored.
- Park/wake, exactly the crate's handshake. State word `sleepers: AtomicUsize`. Producer: `push`,
  `fence(SeqCst)`, `sleepers.load(Relaxed) > 0` then `unpark` one sleeper. Worker: `try_reap` until `None`;
  register itself (its `Thread` in a slot of `[OnceLock<Thread>; threads]`, `sleepers.fetch_add(1, SeqCst)`),
  `fence(SeqCst)`, `has_work()`; if false `park` (with timeout `rescue_after` while `shared_chains() > 0`, else no
  timeout); on wake `sleepers.fetch_sub(1, SeqCst)`. Which sleeper to unpark: round-robin over the slots; a spurious
  unpark of a running worker is harmless (the token makes its next park return).
- Shutdown: `PoolInner::drop` (last `BlockingPool` and no worker reference: workers hold a `Weak`) sets `closed`,
  unparks all; a worker exits when `closed` and `try_reap` is `None`. The process-wide pool is never dropped.
- `Completion<T>`: one allocation shared by both ends: `state: AtomicU8` (`EMPTY`, `WAITING`, `READY`, `TAKEN`,
  `ABANDONED`), `value: UnsafeCell<MaybeUninit<T>>`, `waker: UnsafeCell<Option<Waker>>`.
  - `Completer::complete(v)`: write the value, `swap(READY, AcqRel)`; if it was `WAITING`, take and wake the waker.
  - `poll`: if `READY` take the value (`TAKEN`). Else store the waker while `EMPTY` (CAS `EMPTY -> WAITING` after
    the write; when already `WAITING`, CAS `WAITING -> EMPTY` first so the completer cannot read the cell while it is
    rewritten); a failed CAS means `READY`: take the value.
  - A `Completer` dropped without completing (worker panic) stores `ABANDONED` and wakes; `poll` then returns the
    job's error value (`FsJob` results are `io::Result`, so `Err(io::Error::other("the I/O worker stopped"))`).
  - A `Completion` dropped early: the job still runs; its result is dropped by whichever side frees the cell.
- Soundness comments name which state grants access to each cell. Checked by Miri and by a loom model (Phases).

### 6. Store

#### 6.1 Types

```rust
pub struct Store<F: FileSystem = StdFs> { shared: Arc<Shared<F>> }
pub struct AsyncStore<F: AsyncFileSystem = PoolFs> { shared: Arc<Shared<F>> }
pub struct Frame<F = StdFs> { .. }           // push_row, pending_*, name, schema: no bound on F
struct Shared<F> {
    fs: F, dir: PathBuf, options: StoreOptions,
    words: Arc<Words>,
    writable: Arc<AtomicBool>,
    writer: Arc<Mutex<WriterState>>,          // the writer token
    commit: Gate, backlog: SnapshotOption<Frozen>,
    committed: Snapshot<Committed>,
    frames: Snapshot<Vec<Arc<Frame<F>>>>,
    word_table: OnceLock<WordTable>,
    segment_files: Arc<FilePool<F>>,
    epochs: Snapshot<Epochs>,
    reload: Gate,
    recovery: RecoveryReport,
    me: OnceLock<Weak<Shared<F>>>,
    lock: SnapshotOption<FileLock>,
    pending_locks: Snapshot<Vec<Arc<PendingLock>>>,
}
struct WriterState { frames: Vec<Option<FrameWriter>> /* by frame id, of the live buffers */ }
struct Frame<F> { id, name, schema, words: Arc<Words>, writable, writer: Arc<Mutex<WriterState>>,
                  state: Snapshot<FrameState>, shared: OnceLock<Weak<Shared<F>>> }
```

`FrameState`, `View`, `Committed`, `Epochs`, `Frozen` keep their fields; `FrameState` and `Epochs` are immutable
values replaced whole. `Pending::index` becomes `SnapshotOption<(u64, Arc<SegmentIndex>)>` (two threads may build
the same index; the last store wins; both are correct).

Frame methods exist on `Frame<F: FileSystem>` (sync reads) and `Frame<F: AsyncFileSystem>` (async reads, names
suffixed nothing: `frame.row(n).await`). A type implementing both traits would make the names ambiguous; `StdFs`
implements only the sync trait and `PoolFs` only the async one, and the trait docs say to implement one per type.

#### 6.2 `Snapshot` and `Gate`

```rust
pub(crate) struct Snapshot<T>(arc_swap::ArcSwap<T>);
impl<T> Snapshot<T> { fn new(T) -> Self; fn load(&self) -> Arc<T>; fn store(&self, T); }
pub(crate) struct SnapshotOption<T>(arc_swap::ArcSwapOption<T>);   // load -> Option<Arc<T>>, store, take
```

Rule S1: every `store` of one cell is made by the holder of one named exclusion (table in 6.3), so read-modify-store
is not racy and no compare-and-swap loop is needed.

```rust
pub(crate) struct Gate { busy: AtomicBool, waiters: Mutex<Vec<Waiter>> }
enum Waiter { Thread(std::thread::Thread), Task(std::task::Waker) }
impl Gate {
    fn try_enter(&self) -> Option<GateGuard<'_>>;          // one compare-and-swap
    fn enter(&self) -> GateGuard<'_>;                       // parks the thread
    fn enter_async(&self) -> impl Future<Output = GateGuard<'_>>;
}
```

- Enter (slow path): lock `waiters`; try the compare-and-swap again; if it fails push the waiter and unlock; park
  or return `Pending`; on wake start over.
- `Drop for GateGuard`: `busy.store(false, Release)`; lock `waiters`, take the whole list, unlock; wake each.
- No lost wake-up: a waiter that failed its compare-and-swap under the list lock is in the list before the releaser
  can lock it; a releaser that stored `false` first lets that compare-and-swap succeed.
- `GateGuard` holds no `MutexGuard`, so it is `Send` and may be held across `.await`.
- A panic while a gate is held releases it (the guard drops). State behind it is replaced whole (S1), so there is
  nothing half-changed and no poisoning.

#### 6.3 Who stores what

| Cell | Writable store | Read-only store |
|---|---|---|
| `Frame::state` | commit gate holder (`freeze` also holds the token) | reload gate holder |
| `frames`, `committed`, `epochs`, `backlog`, `pending_locks`, `lock` | commit gate holder | reload gate holder |
| `word_table` | `set` once (seal) | `set` once (reload) |
| `WriterState` | token holder | not used |
| `Words` publish | `Words::writer` holder | same (`load_words`) |

`push_row` reads `Frame::state` under the token. A `finish` may replace that state meanwhile; both snapshots give
the same row number (`committed_rows + committing rows` is unchanged by moving rows from `committing` to a segment)
and the same `pending` buffer.

#### 6.4 Operations

`push_row` (sync on both store kinds): check `writable`; lock the token; check `writable` again; load the state;
`pending.push_row(&mut writer_state.frames[id], row)`. Chunk-file creation inside it uses `std` (D3) and may block
for milliseconds: async programs with many producers use the ingest writer (8).

`commit`, `seal`, `commit_if_due`, `create_frame`, `Store::open` tail (macro body; `aw!` marks awaits):
- C1. `commit`/`seal`/`create_frame`: `aw!(commit.enter())`. `commit_if_due`: `try_enter`, `None` means `Ok(None)`.
- C2. `flush_backlog`: if `backlog` holds a `Frozen`, `finish` it, then `backlog.take()`.
- C3. `freeze(seal)` under the token (no I/O through `F`; epoch files are mapped files, D3). A seal also clears
  `writable` here (D10). Token released.
- C4. `finish(&frozen)` without the token: F1 encode new words, append to `heap.bin`; F2 per frame encode and write
  the segment and its index, open the segment; F3 seal: write `words.idx.tmp`, rename, open; F4 write the manifest
  (the commit point); F5 switch over (stores only, cannot fail).
- C5. `finish` failed: commit: `backlog.store(frozen)`; seal: lock the token, `unfreeze`, set `writable`, unlock.
  Return the error.
- A switch commit (mode, directory or id change) runs only inside `open_from`, before the store is shared, through
  the same C3 to C5 with `link = false` and the seal's failure path. `commit` on an open store that finds
  `needs_switch()` true returns `Error::Corrupt("the pending settings changed after open")` (cannot happen: 6.3).
- `create_frame`: C1, C2, then under the token: check the name, open the pending buffer, add its `FrameWriter`;
  release the token; write the manifest (`aw!`); store `frames`. The frame is returned only after the manifest is
  written. A push cannot reach the new frame before that (nobody has it), and a commit cannot interleave (gate).
  A failed manifest write removes the `FrameWriter` again under the token.
- `Drop for Shared`: lock the token, clear `writable` (decision 124, unchanged). Not async.

Read-only stores: `refresh`, `advance`, `reload` keep their logic; `reload_lock` becomes the `reload` gate;
`load_pending_words` takes `Words::writer`. On the sync store they block as today. On the async store, `view()` is
`async` and awaits the gate and the manifest and segment-footer reads.

#### 6.5 Reads

Segment cache: `SegmentReader` holds `columns: Box<[SnapshotOption<ColumnData>]>` (block × column) and
`heap: Box<[SnapshotOption<Vec<u8>>]>`, plus `cached_bytes: AtomicUsize`. Insert adds the size; when the sum passes
`cache_limit` every slot is cleared and the counter reset (today's policy, without the lock). Two threads may
decode the same block; both results are equal.

File pool: each `SegmentReader` has `file: SnapshotOption<F::File>` and `used: AtomicU64`; `FilePool<F>` holds
`limit: AtomicUsize`, `tick: AtomicU64`, `live: AtomicUsize` and `readers: Snapshot<Vec<Weak<ReaderSlot<F>>>>`
(stored at segment open and reader drop, under the commit or reload gate, or at store open). Opening a file when
`live >= limit` clears the slot with the smallest `used` (not its own). Two openers may evict two files: harmless.
A read clones the `Arc` of the handle first, so an evicted file closes when its reads end (as today).

Sync read: `read_block` = `handle.read_exact_at`, checksum, decompress, insert.

Async read (D6):
```
async fn with_blocks<R>(view, f: impl Fn(&Pinned) -> Result<R>) -> Result<R> {
    let mut pins = Pinned::new();                       // blocks this call holds, looked up before the cache
    loop {
        match f(&pins) {
            Err(e) => match pins.take_missing() { Some(need) => pins.load(need).await?, None => return Err(e) },
            ok => return ok,
        }
    }
}
```
- `Pinned` wraps the segment readers of the view as `RowSource`s that never do I/O: a block neither pinned nor
  cached records `Need { segment, kind, block }` in a `Cell` and returns `Error::Io(WouldBlock)`.
- `pins.load(need)`: for a column block during `query::evaluate`, every block of that column of that segment not
  yet pinned (a scan will want them); otherwise the one block. Loaded blocks go into the pins and the cache.
- Each round pins at least one more block, so the loop ends after at most (blocks of the unit) rounds.
- A genuine `WouldBlock` from the file system is not confused with a miss: `take_missing` is `None` then.
- `AsyncRowIds::next(&mut self) -> impl Future<Output = Option<Result<u64>>>` runs one unit per call as
  `RowIds::next` does; `count`, `search_page`, `row`, `value`, `write_string`, `rows` follow.

### 7. Words

```rust
pub struct Words { .. }                       // Send + Sync, shared as Arc<Words>
impl Words {
    pub fn new(max_bytes: usize) -> Arc<Self>;
    pub fn get(&self, ordinal: u32) -> Option<&str>;       // wait-free
    pub fn lookup(&self, word: &str) -> Option<u32>;       // lock-free
    pub fn word_count(&self) -> u32;
    pub fn byte_len(&self) -> u64;                         // sum of word lengths
    pub fn byte_len_of(&self, words: u32) -> u64;
    pub fn writer(&self) -> Result<WordsWriter<'_>>;       // the Mutex guard; Error::Corrupt if poisoned
}
impl WordsWriter<'_> {
    pub fn intern(&mut self, word: &str) -> Result<u32>;   // staged if new; DictionaryFull / HeapFull as today
    pub fn publish(&mut self);                             // staged words become visible, in ordinal order
    pub fn discard(&mut self);                             // staged words are forgotten
}
```

- Storage: bucket `k` holds `1024 << k` slots (`OnceLock<Box<[Slot]>>`, 22 buckets cover 2^32), allocated by the
  writer on first use. `Slot { text: OnceLock<Box<str>>, next: AtomicU32, cum_bytes: AtomicU64 }`.
- Table: `Snapshot<Box<[AtomicU32]>>` of chain heads (`ordinal + 1`, 0 = empty), a power of two, index = low bits of
  `xxh3(word, 0)`. Grows (doubles, rebuilt by the writer, stored whole) when words exceed 3/4 of its length; starts
  at 1024. A reader that loaded the old table still finds every word published before it loaded.
- Publish of ordinal `i`: set `text`, set `cum_bytes`, `next = head`, `head.store(i + 1, Release)`,
  `len.store(i + 1, Release)`. Readers load `len` or a head with `Acquire`.
- Staging: `WordsWriter` keeps `staged: Vec<Box<str>>` and a small `HashMap<u64, u32>` for words staged in this row;
  a staged word has ordinal `len + index`. `Drop for WordsWriter` discards what was not published.
- Limits: `DictionaryFull` when `(len + staged) * ENTRY_COST_BYTES > max_bytes`; `HeapFull` at `u32::MAX` words.
  Same thresholds as `Dictionary::is_full` and `MemHeap::push` today (the implementor confirms both by reading
  them and keeps the existing tests of the limits passing).
- Removed from the public API: `WordStore`, `SharedWords`, `Checkpoint`, `Dictionary`, `Heap`, `MemHeap`,
  `Store::words() -> &SharedWords` (now `-> &Arc<Words>`). `xxh3` and `ENTRY_COST_BYTES` stay.
- `Tokenizer`, `DataFrame`, `RowEncoder`, `query::prepare`, `index::build_index`, `WordTable` take `&Words` (reads)
  or `&mut WordsWriter` (interning). `index::WordSource` and its `RwLock` implementation go.

### 8. Pending buffer and `mapped.rs`

- `Region` splits into the shared reader part and a unique writer:
  `Region::open(.., writable) -> Result<(Region, Option<RegionWriter>)>`;
  `RegionWriter { cursor: u64 }` with `append(&mut self, &Region, bytes)`, `publish(&mut self, &Region)`,
  `rollback(&mut self, &Region)`, `written_eq(&self, &Region, ..)`, `written_len(&self)`.
  `Region::chunks` becomes `Snapshot<Vec<Arc<Chunk>>>`.
- The `SAFETY` comment of `append` changes to: "the writer is unique: `append` takes `&mut RegionWriter`, and one
  `RegionWriter` exists per writable region (created by `Region::open`, not `Clone`)". The module rules at the top
  of `mapped.rs` gain that sentence in place of the cursor one.
- Reader `refresh` maps missing chunks, then stores the list only if it is still shorter (`arc_swap` `rcu`); a
  loser drops its maps. In the writer process `refresh` never maps (the writer's list is always at least as long).
- `Epoch::progress` splits: the writer's `written`/`published` move into `EpochWriter` (in `WriterState`, used
  under the token); a reader's `published`/`loaded_bytes` become atomics written under `Words::writer`
  (`load_words` takes `&mut WordsWriter`); `has_new_words` is two atomic loads.
- `MappedFrame::writer: Option<Mutex<FrameWriter>>` goes: `FrameWriter` (with its three `RegionWriter`s) lives in
  `WriterState::frames[id]`. `segment_source` gets `block_starts` from the frozen `FrameWriter`, which `freeze`
  moves into the committing `Pending` as an immutable `Arc<[u64]>`.

### 9. `maybe.rs`

One macro, used by `store.rs`, `segment.rs` and `index.rs`:

```rust
io_impl! {
    impl[F] Shared<F> {
        fn finish(&self, frozen: &Frozen) -> Result<()> { ... aw!(self.fs.rename(&tmp, &path))?; ... }
    }
}
```

expands to `impl<F: FileSystem> Shared<F> { fn finish(..) { .. } }` with `aw!(e)` = `e`, and to
`impl<F: AsyncFileSystem> Shared<F> { async fn finish(..) { .. } }` with `aw!(e)` = `e.await`. Because method names
would collide for a type implementing both traits, the async expansion puts its methods in a private extension
trait per type (`SharedAsync`), and the public `AsyncStore` calls those. The implementor may choose the macro's
internal form (the `$d:tt` dollar-passing pattern is the expected one) as long as: one body per function; no
`#[cfg]` or copy of a body by hand; a body never holds a `MutexGuard` across `aw!` (clippy
`await_holding_lock` is denied crate-wide to enforce it).

### 10. Ingest writer (U1)

```rust
pub struct IngestWriter { .. }                // owns the thread; Drop = close and join
pub struct IngestSender { .. }                // one per producing thread; Send, not Sync
impl<F> Frame<F> { pub fn ingest(self: &Arc<Self>, options: IngestOptions) -> Result<IngestWriter>; }
pub struct IngestOptions { pub bounded: bool }             // false: senders never wait
impl IngestWriter {
    pub fn sender(&self) -> Result<IngestSender>;
    /// Waits until every row sent before the call is pushed; returns the first error since the last flush.
    pub fn flush(&self) -> Result<u64 /* rows pushed so far */>;
    pub fn close(self) -> Result<u64>;
}
impl IngestSender { pub fn send(&mut self, row: Vec<OwnedValue>) -> Result<()>; }
```

- `GkTreiberChannel<Vec<OwnedValue>>` (`with_bounded(options.bounded)`), one receiver on a thread named
  `logsquash-ingest`. The thread loops `recv`, converts to `Value`s, calls `Frame::push_row` (the same path as a
  caller's thread, so the two paths cannot differ), counts `pushed: AtomicU64`.
- A failed row: the first error is kept in a `OnceLock<Error>`-like slot (`Mutex`-free: `SnapshotOption<Error>`),
  `failed: AtomicU64` counts, the row is dropped, the thread goes on. `flush` and `close` return and clear it.
- `send` after `close`, or after the store was dropped or sealed: `Err(Error::ReadOnly)` (the channel returns the
  value; it is dropped).
- `flush`: reads `sent` (an `AtomicU64` the senders add to), then waits (park with a 1 ms timeout loop) until
  `pushed + failed >= sent`.
- Rows in the channel are not crash-safe until pushed. Documented on `IngestSender::send`.
- Commits: not done by the ingest thread (D11).

### 11. `dyn`

`&dyn RowSource` parameters become `&impl RowSource` / generic `S: RowSource`; `with_entry` takes
`impl FnMut(&[u8]) -> Result<()>`; `Pending::with_source` matches on the buffer and calls a generic closure
through a small two-variant enum source. `&'static dyn Splitter` in `query::splitter_for` stays: it selects between
two zero-sized splitters once per query, is part of the public `Splitter` trait surface, and replacing it changes
public API for no measurable cost. No new `dyn` is introduced; `rg -n '\bdyn\b' src` is recorded before and after.

## Invariants

1. Lock order: commit gate, writer token, `Words::writer`. `lock::TABLE`, `Gate::waiters`, `DataFrame::inner`
   are leaves. No `MutexGuard` lives across file I/O through `F` or across an `.await`.
2. S1 (6.2): each snapshot cell has one exclusion that stores to it.
3. A row's words are published before the row (`Words::publish`, then the row heap, then the cells length).
4. K1 to K3 (3).
5. Formats on disk are unchanged: manifest, `heap.bin`, segments, indexes, `words.idx`, epoch files. Folders from
   0.2.x open as they are. The lock file is now locked at one byte: 0.2.2 and 0.4.0 writers exclude each other.
6. `unsafe` only in `mapped.rs`, `filebytes.rs`, `pool.rs`.

## Phases

Every phase ends with this gate, in order:
1. `just verify` (report the real result).
2. Disk hygiene (U8): `git worktree prune`, then `git worktree list` and remove any worktree this work created that
   is no longer used (`git worktree remove`); delete Miri and loom build directories and temp files
   (`target/miri`, `target/loom`, any `CARGO_TARGET_DIR` this work set, `$TMPDIR/rustc*`, `$TMPDIR/miri*`,
   `$TMPDIR/loom*`, the scratchpad); `df -h .` and `du -sh target` recorded. `target` above 20 GB: `cargo clean`.
3. The lenses of `CLAUDE.md` for what the phase touched.

| # | Phase | Proves it |
|---|---|---|
| 1 | `lock.rs` (3), `nix` in, `rustix` out (**built**) | `lock::tests::a_drop_racing_a_lock_never_leaves_two_holders` (L1: 8 threads lock and drop one path 2,000 times each and ask a child process whether it could take the lock; with the old close order it failed in 1 of 3 runs, so it is a probabilistic guard); `..::a_handle_opened_on_a_locked_file_is_kept_until_the_lock_is_released` (L2); `..::a_lock_on_a_deleted_file_is_not_returned` (L3); `..::a_lock_file_that_keeps_being_replaced_is_an_error`; `..::a_lock_of_the_whole_file_excludes_the_byte_lock` (a child holds a 0.2.2-style lock); the two existing tests. A test-only hook (`lock::HOOK`) acts between the open and the lock |
| 2 | (**built**) `fs.rs` sync half; `Store<F>`, `SegmentReader`, `index`, heap and manifest I/O through `F: FileSystem`; positional reads; write side "encode then write" (D7) | all existing tests unchanged; `store::tests::a_counting_file_system_sees_every_read_and_write` (a test `FileSystem` wrapping `StdFs`: proves nothing bypasses the trait except lock and mapped files); `..::an_injected_write_error_leaves_the_commit_for_the_next_one` (fault injection at F1 to F4) |
| 3 | (**built**) `snapshot.rs`, `gate.rs`; store state (6.1 to 6.4), segment cache and file pool (6.5), `mapped.rs`/`pending.rs` (8), `dyn` (11) | `gate::tests::*` (no lost wake-up: 8 threads, 100,000 enters, a counter that must never see 2 inside); characterization: `store::tests::mapped_and_memory_buffers_write_identical_segments_even_after_recovery` and the writer-killed and reader-follows-writer process tests still pass; `store::tests::readers_never_block_on_a_push` (a reader completes 10,000 `row` calls while a thread holds the token); `..::a_failed_seal_leaves_the_store_writable` (D10); `rg -n 'RwLock|Mutex' src` lists only the locks of Design 2 |
| 4 | (**built**) `words.rs` (7) | `words::tests::*` incl. proptest `interning_matches_a_hash_map_model`; `..::readers_see_only_published_words` (a reader thread checks `get(i)` is `Some` for all `i < word_count()` while a writer publishes 1,000,000 words); `..::a_discarded_row_leaves_no_word`; limits tests; memory per word before/after printed by `examples/` harness and reported |
| 5 | (**built**) `pool.rs` (5), async half of `fs.rs`, `PoolFs` | `pool::tests::*`; `cargo +nightly miri test --lib pool::` with `MIRIFLAGS=-Zmiri-many-seeds=0..8` (no report permitted); loom model `tests/loom_pool.rs` of `Completion` (poll vs complete vs drop) and of park/wake (`RUSTFLAGS="--cfg gk_loom" cargo test --test loom_pool`, own `CARGO_TARGET_DIR=target/loom`); `fs::tests::pool_fs_matches_std_fs` (same operations, same bytes) |
| 6 | (**built**) `maybe.rs` (9), `AsyncStore`, async `Frame` reads (6.5) | every store integration test that does not need a second process runs for both stores through one generic test body (a tiny `block_on` in the tests, no runtime dependency); `store::tests::async_futures_are_send` (compile test); `..::a_miss_is_loaded_and_retried` (a counting async file system: rounds <= blocks) |
| 7 | (**built**) `ingest.rs` (10) | `ingest::tests::rows_arrive_in_send_order_per_sender`, `..::flush_returns_the_first_error`, `..::send_after_seal_is_read_only`, `..::eight_senders_lose_no_row` |
| 8 | `DESIGN.md` (new section 16, decisions 141 on, edits to 5.4, 7, 10, 14.5, 14.17, 15), `CHANGELOG.md`, `README.md`, `AGENTS.md`, `docs/GOTCHAS.md` (L1, L3), version 0.4.0, `cargo package --list`, `cargo +1.85 check`, `cargo xwin check --target x86_64-pc-windows-msvc`, `cargo bench -- --quick` before/after numbers for push, row and search | the commands' output |

Gates that stay after the work (added to `just check` in phase 8): `cargo clippy` with
`clippy::await_holding_lock` denied in `src/lib.rs`; a `just` recipe `locks` that fails if
`rg -n 'RwLock<|Mutex<' src` shows a lock outside `lock.rs`, `gate.rs`, `words.rs`, `dataframe.rs`, `store.rs`
(token only) and test modules; `just miri` and `just loom` recipes (not in `verify`: slow; run when `pool.rs`
changes; each deletes its target directory when it ends).

## Plan changes

- **2026-11-30, after phase 2.** Design 6.1 showed `Frame<F>` and `Shared<F>` without a bound on `F`; that cannot
  compile, because the file pool stores `F::File`. Corrected: phase 5 moves the handle type to a base trait,
  `pub trait FsBase: Clone + Send + Sync + 'static { type File: Send + Sync + 'static; }`, with
  `trait FileSystem: FsBase<File: FileHandle>` and `trait AsyncFileSystem: FsBase<File: AsyncFileHandle>`
  (associated type bounds on a supertrait are implied bounds, stable since Rust 1.79). The structs are bounded by
  `F: FsBase`; the sync and async `impl` blocks by the two traits.
- **2026-11-30, bugs found while building phase 2, fixed in phase 3** (both are the user's goal "correctness and bug
  fixes"):
  - B1 `Store::create_in`: `heap.bin` is written without `sync_all` before the manifest (which is synced) names
    its 8 bytes. Fix: sync it, then the manifest.
  - B2 `append_heap`: a `heap.bin` shorter than the committed length is zero-extended by `set_len` and appended to.
    Fix: `stat` first; shorter than `at` returns `Error::Corrupt("heap file is shorter than the manifest says")`.
- **2026-11-30, after phase 3.** Corrections to the Design text, as built:
  - Gates remember a panic (overrules "no poisoning" in 6.2): `finish` and `reload_from` switch several cells, so a
    panic between them leaves memory inconsistent. `Gate::panicked()` is set when a guard drops while unwinding;
    `commit`, `seal`, `create_frame`, `reload` and `advance` then return `Error::Corrupt(POISONED)`, as poisoned
    locks did (decision 131 kept).
  - Design 2 said the token is held across `create_frame`'s manifest write; 6.4 is right: it is released first.
  - `FrameWriter` has two `RegionWriter`s (cells, row heap); the words region's writer is per epoch (`EpochWriter`).
  - `RegionWriter` carries its region's id and asserts it in every method (the `SAFETY` argument of `append` needs
    the writer to be used on its own region only). Block starts of a frozen buffer are a `SnapshotOption<Vec<u64>>`
    (a failed seal hands the buffer back, so they must be replaceable).
  - `Shared::read_only: bool` added: with D10 `!writable` no longer means "a follower".
  - `pending_target` (the claim of a shared pending directory, which may read a manifest through `F`) runs before
    the token, not inside `freeze`.
  - `FilePool::readers` is updated by `rcu` (a reader can drop on any thread), not under a gate.
  - Known edge, accepted: on a store already sealed, two simultaneous `commit_if_due` calls can give one `Ok(None)`
    instead of `ReadOnly`.
  - Invariant 1 does not hold for the word-store read lock until phase 4 removes it.
- **2026-11-30, after phase 4.** Design 7 was wrong in these points; as built:
  - **One `next` link per slot is incorrect**: a table rebuild rewrites links that readers of the old table still
    walk (a mutation back to one link fails the growth and the reader tests). Each slot has two links; table sequence
    `s` uses `next[s & 1]`, and a `lookup` that misses looks again if the table was replaced. `lookup` is lock-free
    with a retry bounded by table replacements, not wait-free.
  - Limits follow the old code, not the formula in Design 7: `DictionaryFull` when
    `len >= max_bytes / ENTRY_COST_BYTES` (staged words counted); `HeapFull` also at the `u32` byte limit.
  - `byte_len` counts the varint prefixes (the manifest's `word_bytes` depends on it). Cumulative bytes are kept
    once per 64 words, so a slot is 32 bytes. 23 buckets, not 22.
  - `DataFrame::inner` is not a leaf: it acquires `Words::writer` (buffer, then words, as before). A read-only
    store's reading threads take `Words::writer` in `load_pending_words`.
  - A `heap.bin` holding the same word twice now fails to open with `Error::Corrupt` (the crate never wrote one).
  - **Measured (macOS arm64, 4 to 12 character words):** allocator-counted bytes per word 65.0 -> 50.0 at 1,000,000
    words and 51.7 -> 58.4 (+13%) at 1,500,000 (just after a bucket doubling); under the 25% limit of D8. Interning
    a new word is about twice as slow (49 ns -> 100 to 140 ns: chain walks compare texts, one allocation per word);
    `push_row` benchmarks are 5 to 21% faster overall, hydration 9 to 11% faster; `search phrase` and
    `search equals` are 2 to 16% slower in a noisy quick run (probable cause, not confirmed: cache footprint of a
    slot plus a separate text). Packing short words in shared blocks is the fix if it matters; not done.
  - **Open risk:** `Words::writer` is not re-entrant: a thread that holds a `WordsWriter` and calls
    `Tokenizer::encode` or `DataFrame::push_row` on the same words blocks on itself (documented on `writer()`; the
    old `RwLock` did the same). Only reachable through the public `Words` API, never inside the crate.
- **2026-11-30, after phase 5.** Design 5 as built:
  - `Completion<T>` resolves to `Result<T, Abandoned>` (a generic completion cannot invent a `T`); `PoolFs` maps
    `Abandoned` to `io::Error::other("the I/O worker stopped")`. A job that panics is caught; its worker survives.
  - Sleepers are a bitmask (one bit per worker, at most 64), not a count: a submitter clears the lowest set bit and
    unparks that worker, so two submitters wake two workers.
  - A worker that publishes the rest of its chain wakes another worker (otherwise jobs behind a blocking job could
    wait for it). `Node::job` is a plain `J`, so an unrun job dropped with the queue reports `Abandoned`.
  - Dropping the last handle of an owned pool closes it without joining (a drop on a worker could not join itself).
  - `PoolFs` futures are lazy (nothing is submitted before the first poll); dropping one after that does not cancel.
  - Loom cannot see inside `GkTreiberMpmc` (it uses `std` atomics): the handshake is modelled with the real sleeper
    word and a stand-in queue; two of three models are bounded to 3 preemptions. Five hand mutations were all caught.
  - **Open, accepted:** a thread keeps its lane until it exits and the queue has 32 lanes; on a runtime with more
    than 32 threads touching one pool, the later ones run file calls inline on the async thread (documented on
    `PoolFs`). A dependent that builds with `--cfg gk_loom` gets a `PoolFs` built from loom types.
- **2026-11-30, user request during phase 6:** the number of producer threads of a pool is configurable:
  `PoolOptions { threads, producers }`, `PoolFs::with_options`, `PoolFs::configure_default` (producers 1 to 4096,
  default 32). This closes the lane limit noted after phase 5 for installations that set it.
- **2026-11-30, after phase 6.** Design 6.1, 6.5 and 9 as built:
  - `AsyncStore<F>` wraps a `Store<F>` and `AsyncFrame<F>` an `Arc<Frame<F>>`: distinct public types whose methods
    delegate to private async traits generated by `io_impl!`. A type may implement both file system traits.
  - `io_impl!` binds `aw!`/`enter!` per emitted function by a `use` of the sync or async pair (no `$d:tt`). Trap: a
    path call inside a body must name the parameter (`Type::<F>::f` or `Self::f`).
  - **D6 as specified failed its own risk threshold** (cold scans 2.2 to 37 times slower than the sync store: one
    full re-evaluation per missing row-heap block). As built: in a query a missing row-heap block is noted and its
    entry skipped (`RowSource::skipped`), all noted blocks are loaded together, and the evaluation runs again: a
    scan takes three rounds. Measured after the fix (200,000 rows, 4 segments, median of 7 cold opens, async/sync):
    0.96 to 1.13 with 1 MiB row-heap blocks; 1.04 to 1.13 for queries and 1.28 for a cold row with 64 KiB blocks
    (block loads are awaited one at a time).
  - **Cancellation (not in the plan):** a commit or seal future dropped inside `finish` poisons the commit gate:
    later `commit`, `seal` and `create_frame` return `Error::Corrupt(POISONED)`, rows stay readable, and the next
    writable open finishes the commit as after a crash. Recovering in place is possible but not built.
  - An async query pins every block it reads of one segment while it evaluates that segment, so `cache_bytes` does
    not bound an async scan.
  - `count` and `search_page` work unit by unit on both stores (same results).
  - 27 store scenarios run for both stores from one body; 36 store tests stay blocking-only (second-process tests
    and tests that inspect internals).
  - Known, for phase 8: `cargo +1.85 check --all-targets` fails in test code (`segment.rs`, `filled()`, E0716); the
    library itself builds on 1.85.
- **2026-11-30, after phase 7.** Design 10 as built:
  - **The `flush` counter of Design 10 was incorrect**: one global `sent`/`pushed + failed` pair lets rows another
    sender sent after the flush began stand in for a row still in the channel (the channel is FIFO per sender only).
    Each sender has a lane with `sent` and `done`; `flush` notes every lane's `sent` and waits per lane.
  - The channel carries a private `Message { Row { lane, values }, Stop }`. The thread stops on an explicit close
    flag plus `Stop` (a channel with no sender disconnects at once, and the writer must hand out senders later).
    No accepted row is lost at close: a sender adds to `sent` and then reads `closed`; the close stores `closed`
    and then reads `sent`.
  - Added `IngestWriter::pushed()` and `failed()`. A panic in a push is caught, recorded as `Error::Corrupt` and
    counted; the thread goes on. `flush` returns `Error::Corrupt("the ingest thread stopped")` if the thread is gone.
  - A bounded writer blocks a sender at 4,096 queued rows per sender (the channel's default slab); not configurable.
  - `flush` and `close` block the calling thread, also from async code; there is no async flush.
  - `cargo +1.85 check --all-targets` passes again (test code in `segment.rs` fixed).
- **Accepted from phase 2:** `StdFile` is a public newtype; a segment and its index are held whole in memory before
  the write (peak commit memory rises by the compressed segment size; measured in phase 8); existence checks
  propagate I/O errors other than not-found; `sync_dir` errors after the commit point stay ignored, and are returned
  by `build_indexes`.
- **2026-11-30, phase 8.** As built:
  - `DESIGN.md`: section 16 (the design as it is), decisions 141 to 158, the superseded and amended marks on 23, 27,
    49, 64, 103, 122, 126, 130, 131, 139 and a note on 140; short corrections with pointers in sections 1, 2, 3, 4.4,
    5.1 to 5.4, 6.7, 7, 10, 13, 14 (a note at its top, 14.4, 14.5, 14.17) and 15. Besides the sections the phase
    named, 4.4 and 5.2/5.3 needed a correction: `Words` has no salt (words with the same hash bits share a chain).
  - `README.md`, `AGENTS.md`, `CHANGELOG.md` (0.4.0, with "Migrating from 0.2.x"), `docs/GOTCHAS.md` (six entries),
    `docs/README.md`, `CLAUDE.md` (the facts that changed), `Cargo.toml` 0.4.0.
  - Gates: `just locks` (`scripts/check_locks.sh`) and `just unsafe-modules` (`scripts/check_unsafe.sh`), both in
    `just check`. Each was shown to fail on an offending line added for the test (a `Mutex<` in `snapshot.rs`, a
    `Condvar` in `store.rs`, an `RwLock<` in `segment.rs`; an `allow(unsafe_code)` in `varint.rs`, and `pool.rs`
    without its own) and to pass again without it.
  - Code: the comment of `src/filebytes.rs`; doctests on `FileSystem` (a wrapper around `StdFs`) and on `Words`;
    `examples/async_quickstart.rs` (the async recipe of README and AGENTS.md).
  - Run: `just verify` green; `just miri` (rc 0) and `just loom` (9 models) once each; `cargo +1.85 check
    --all-targets` with and without default features; `cargo xwin check --target x86_64-pc-windows-msvc`
    (type-checks only); `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps`; `cargo package --list` (ships
    `src/store/async_store.rs`, not `tests/loom_pool.rs`).
  - **Measurements dropped from this phase by the user (2026-11-30); work for a later session:**
    - the full criterion suite (`cargo bench --bench store`, not `--quick`) on 0.2.2 (`0ed2187`) and on 0.4.0,
      interleaved on a quiet machine;
    - the peak memory of a commit of 100,000 rows, now that a segment and its index are held whole in memory before
      the write (`examples/commit_memory.rs` under `/usr/bin/time -l`, with and without the commit, both versions);
    - reader scaling with 1 to 8 reader threads while one thread pushes and one commits
      (`examples/contention.rs`, both versions). Both examples use only calls that 0.2.2 has, so the same files build
      in a 0.2.2 worktree. To know before that session: a search covers the pending rows and a reader builds an index
      of them again when they have grown, so with an unpaced writer the version that pushes faster gives its readers
      more to search; pace the writer (second argument) and use the `row` mix (fourth argument) to see the reads that
      depend on no pending row.
    The documents keep the figures of phases 4 and 6 (memory per word, async against blocking) and the quick, noisy
    criterion run of phase 4, each labelled as such; the README speed tables are labelled as measured on 0.2.x.
- **2026-11-30, before the release.** The user asked whether the correctness checks were sound. Found: Miri and
  loom covered only the pool, and the gate's stress test was not sized for Miri (it ran past 9 minutes, which nothing
  told apart from a deadlock). Built on the user's design ("many scenarios ... designed to run within a small window,
  1 to 3 minutes at most"): `scripts/timebox.sh`, every Miri and loom group under a 180 s box, 37 new one-race
  scenarios, loom models for the gate, the ingest handshake and (as a stand-in) the word chains, and ten hand
  mutations, all caught. No defect found in shipped code. The user then stopped the work to publish; where it
  stopped and what is left is in `docs/TODO.md`.

## Risks

- **Size.** Phases 3 and 6 rewrite most of `store.rs`. Each phase is independently shippable; the work can stop
  after any of them with the gate green.
- **Memory per word (D8)** may come out higher than today. Measured in phase 4; if it is more than 25% higher the
  result is reported with the option of packing short words in shared blocks.
- **Async retry (D6)** re-evaluates a unit per missing block group. If the phase 6 benchmark shows a search more
  than 2 times slower cold than the sync path, a prefetch of the filter columns before the first evaluation is the
  fix; reported with numbers.
- **`push_row` blocks briefly in async code** when a chunk file is created (D3). Documented; the ingest writer is
  the answer for async producers.
- **Windows** is build-checked only here (D12): positional I/O through `seek_read`, the whole-file lock, and
  deletion of mapped files are covered by tests someone runs there by hand (decision 123).
- **`GkTreiberMpmc` handshake** is the crate's documented protocol; a mistake is a lost wake-up (a hung async
  call). The loom model and a watchdog test (10,000 jobs from 4 threads must finish within 30 s) guard it.
- **Verified on macOS only** (phase 1 tests): a byte lock beyond the end of the file is accepted. Linux: POSIX says
  the same; not run here. `libc::flock` is built field by field (no `unsafe`), which compiles on Linux, Android,
  Apple, FreeBSD, DragonFly, NetBSD and OpenBSD; another Unix with extra fields fails to compile, loudly.
