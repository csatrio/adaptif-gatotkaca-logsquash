# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.12.0] - 2026-12-31

A release about dependencies. Nothing changes on disk. **The feature `json` is removed and the minimum Rust is 1.89.**

- `adaptif-gatotkaca-utils` is 0.20 (was 0.19).
- `arc-swap` is no longer a dependency: the part the crate uses is copied into `src/helpers/arc_swap`, with its
  authors' licences (`DESIGN.md` decision 224).
- `base64` is no longer a dependency, in the same way (`src/helpers/base64`).
- `chrono` and `caseless` are no longer dependencies either (`src/helpers/chrono`, `src/helpers/caseless`), and with them
  `num-traits`, `unicode-normalization` and `tinyvec` leave the tree. The package now holds MIT-only and Unicode data
  in `src/helpers/caseless` beside its own `MIT OR Apache-2.0`.
- `fs4` is no longer a dependency either (`src/helpers/windows_fs`, from 1.1.1, Windows only), and `rustix` leaves the tree. The few
  Windows declarations it needs are copied too, so `windows-sys` is not a dependency.
- Unix system calls go through `libc` (`src/io/sys.rs`); `nix` is no longer a dependency.
- `memmap2` is no longer a dependency: files are mapped through `libc` on Unix (`src/io/sys.rs`) and by a reduced copy
  of its Windows code (`src/helpers/mapped_windows`). The feature `mmap` stays.
- `simdutf8` is no longer a dependency: the UTF-8 check is copied into `src/helpers/simdutf8`.
- **Breaking:** the feature `json` is removed, with its dependencies `serde` and `serde_json`. It had no effect on the
  API; drop it from your `features` list.
- `xxhash-rust` is no longer a dependency: the 64-bit XXH3 is copied into `src/helpers/xxhash`. The hashes, which are
  stored on disk, are unchanged. The copy is under the Boost Software License 1.0.
- The Windows writer lock is `std`'s `File::try_lock`, and `winapi-util` is no longer a dependency. **The minimum Rust
  is 1.89** (was 1.88).
- The crate holds no test code: tests, the benchmark and the measuring examples are in the unpublished `logsquash-tests`
  crate. The published package has only the two quick start examples, and the feature `bench-heavy` is gone.

## [0.11.0] - 2026-12-29

The crate depends on `adaptif-gatotkaca-threadpool-interface` alone; the caller supplies the blocking executor of an
`AsyncStore` (`DESIGN.md` decision 220). Breaking for code that relied on the store making a pool or on the concrete
`GkThreadPool`; the on-disk format is unchanged.

### Added

- `AsyncStoreBuilder::new()`: a builder that holds no pool until `thread_pool(pool)` gives one. `BlockingExecutor` (of
  `adaptif-gatotkaca-threadpool-interface`) is re-exported at the crate root instead of `GkThreadPool`.
- A separate, unpublished workspace crate `logsquash-tests/` (`publish = false`) holds the integration tests and the
  loom models. Only it depends on `adaptif-gatotkaca-threadpool` (0.5.0); `logsquash-tests/tests/async_store.rs` runs an
  `AsyncStore` on a `GkThreadPool`. The main crate's unit tests use a test-only `TestPool` (in `src/fs.rs`'s tests),
  and the asynchronous examples implement a small executor in `examples/common/executor.rs`, so the main crate has no
  `adaptif-gatotkaca-threadpool` in its dependencies or dev-dependencies.

### Changed (breaking)

- **`adaptif-gatotkaca-threadpool` is removed as a dependency:** the crate depends on
  `adaptif-gatotkaca-threadpool-interface` 0.1.0 only and makes no pool of its own. There is no default executor, no
  `own_pool`, no `logsquash-io-<n>` threads, and `GkThreadPool` is no longer re-exported.
- **A pool is mandatory:** `AsyncStoreBuilder::new().thread_pool(pool)` (was `AsyncStore::builder().thread_pool(pool)`),
  and the constructors without a builder take the pool first: `AsyncStore::create(pool, path, options)`, `open(pool,
  path, options)`, `open_read_only(pool, path, options)` and `build_indexes(pool, path, options)`. `create`, `open`,
  `open_read_only` and `build_indexes` of `AsyncStoreBuilder` exist only after `thread_pool` was called.
- **Types:** `AsyncStore<F>` no longer has the pool type parameter (`AsyncStore<PoolFs<P>>` carries the pool in the file
  system), and `AsyncStore`, `AsyncFrame`, `AsyncRowIds`, `AsyncFrameRows`, `PoolFs` and `PoolFile` have no default type
  parameter any more. `get_threadpool()` is on `AsyncStore<PoolFs<P>>` and returns `&P` (was `Option<&(impl
  BlockingExecutor + Clone)>` on any store; a store made with a file system of your own has no such method).
- **Ownership is the handle's:** the store keeps the handle it is given. Give a **clone** and keep the owner to share
  the pool and let it outlive the store; give the owner and the pool ends with the store (a dataframe or cursor that
  outlived it gets `Error::Io` ("task was cancelled") from its file calls). `Store::open_in` and `open_read_only_in`
  move their file system into the store rather than rebuilding it from a clone, so an owner handle is dropped with the
  store and not before.

## [0.10.0] - 2026-12-28

A commit takes a fraction of the memory it took, a store's cache has a limit by default, and several stores can share
one limit (`DESIGN.md` decisions 215 to 217). Nothing on disk changed its format; every version reads what this one
writes.

### Added

- A check that 0.9.0 and this version read and continue each other's folders, in both layouts
  (`examples/compat_folder.rs`, `just compat-09`), and `just compat-check <dir>`, which opens any folder read-only,
  verifies it and reads every row (`DESIGN.md` decision 219).
- `CacheBudget`: a limit on what the caches of several stores keep together. Make one (`CacheBudget::new(bytes)`), give
  a clone to each store (`StoreOptions::cache_budget`), and the stores keep at most its bytes of decoded blocks and of
  indexes loaded on demand in sum; when it is full, the segment that was read longest ago, of whichever store, loses
  what it keeps. `CacheBudget::cached_bytes()` and `limit_bytes()` report it. A process with a store per day no longer
  has to close stores to bound their caches.
- `CacheOptions::DEFAULT_STORE_BYTES` (256 MiB).
- Two benchmarks that need no benchmark crate and print, for each phase, the instructions and the CPU time of the
  thread, the peak of the Rust allocator and of the process's anonymous memory, and the bytes on disk
  (`examples/common/measure.rs`): `examples/commit_spike.rs` (`just bench-commit`: push, first search of pending rows,
  commit) and `examples/cache_budget.rs` (`just bench-cache`: reads of a store per day with no limit, the default and
  a shared budget). Neither runs in `cargo test` or `just verify`.

### Changed

- **`CacheOptions::store_bytes` is `Some(256 MiB)` by default; it was `None`.** A store kept up to `cache_bytes`
  (32 MiB) for every segment it had ever read, so a long-lived reader ended with the store decompressed in memory.
  Reads of a store whose kept blocks stay under 256 MiB cost what they cost (measured: 13,201 instructions and 2.52 us
  of CPU a row read with the default, 13,234 and 2.51 us without a limit). A reader that reads more than that at
  random pays a block decode for each read that misses; give it `store_bytes: None`, or a larger limit, for the old
  behaviour.
- **`StoreOptions` has a new field, `cache_budget`** (default `None`): code that writes every field out needs it, or
  `..StoreOptions::default()`.
- When a limit of the cache is passed, the segment that was **read** longest ago is emptied; it was the one **filled**
  longest ago, so a segment that was read all the time looked old. Reads that find their blocks kept still write
  nothing that other threads read (a row read: 12,812 instructions before, 12,846 after).
- An index loaded on demand (`IndexCache::OnDemand`) stays when the blocks of its segment are emptied at
  `cache_bytes`, while it fits beside a block; it was dropped with them, and the next query decompressed it again.
- A compressed index file of more than 1 MiB written at `zstd_level` 10 or higher is compressed with search tables of
  a fixed size and the whole file as the window: 17 MiB of memory in place of 85 MiB at level 19, in less time, and a
  file that is smaller when the index is larger than the window of its level (an index of 17 MiB: 6.8 MB in place of
  8.0 MB) and at most 0.2% larger below. It is an ordinary zstd frame.
- **The criterion benchmarks need the feature `bench-heavy`**: `just bench`, or `cargo bench --features bench-heavy`.
  criterion was a dev-dependency, built by every `cargo test`; it is an optional dependency now, and the feature is
  for this repository's benchmarks only.

### Fixed

- **A commit of rows with long texts took six times its index in memory**: 342 MiB more for 50,000 rows of 3 KB whose
  index file is 17 MiB, in steps as its vectors doubled; the same for the first search of pending rows after a push,
  which builds their index. The build of an index now keeps each list as the bytes the file holds, keeps the words
  only of texts that more than one row has, writes each column as it is done, and the commit writes the segment file
  before it builds the index: 53 MiB for the same rows, which is the segment file itself (it is held whole while it is
  written). The peak resident set of the commit of `examples/commit_memory.rs` (100,000 rows, the defaults) went from
  190 MB to 62.5 MB. A commit takes fewer instructions and less CPU time (11.38 to 11.12 billion instructions and 3.9
  to 2.6 s at level 3; 153.5 to 148.1 billion and 39.7 to 35.3 s at level 19), and segment files and the index files of
  levels below 10 are byte for byte the same.


## [0.9.0] - 2026-12-25

Pending files get checksums (`DESIGN.md` decision 211). **0.8.1 and older refuse a folder that is not sealed once this
version has opened it for writing** (`Error::UnsupportedVersion` on its pending files); sealed folders and
`PendingMode::Memory` are not affected. Folders of older versions open as they are.

### Added

- Checksums of the pending files (`PendingMode::Mapped`), kept in the page that holds their lengths. After a power
  loss the lengths can name bytes whose pages came back older or as zeros; those rows were read as empty strings, as
  other text or as zeros, committed that way, and passed `verify`. `Store::open` now gives such a buffer up and reports
  it (`RecoveryReport::pending_files_missing`); `Store::open_read_only` returns `Error::Corrupt`. A pending row-heap
  file with damaged bytes no longer makes every commit fail for good either: the buffer is given up at the open.
- `Store::open_read_only` of a copy of a folder (`cp -r`, a restored backup) that shares a `pending_dir` with its
  original showed the original's pending rows as rows of the copy, and went on following the original after the copy got
  a writer of its own. The pending files in a shared `pending_dir` now record the folder they belong to
  (`p-<id>-<epoch>.own`), and a reader takes only its own (`DESIGN.md` decision 213).
- A store with a shared `pending_dir` that was moved, with a link left at its old path, was taken for a copy of itself
  by the next writer, which gave up its pending rows (`pending_files_missing`) and took a new store id. The old path
  is now recognised as another name of the folder.
- After a power loss during or after a commit that failed (two pending epochs), a writable open no longer shows rows
  under other numbers: when the rows frozen by that commit are lost or fewer, the rows pushed after them are given up
  too (each pending buffer records the row it starts at, `DESIGN.md` decision 212). `pending_files_missing` is now
  also set when the counters of a dataframe came back older than its rows, and when the link to the epoch that took
  the rows of a commit under way was lost with them. A store that only reads returns `Error::Corrupt` where it would
  show such rows under other numbers.

### Changed

- `Store::path` returns the folder as an absolute path (it returned the path as it was given).

### Fixed

- **A reader opened while the writer commits could show rows with the words of other rows.**
  `Store::open_read_only` loaded the pending words of the epoch the manifest names and then looked whether a commit had
  frozen it; rows pushed between the two left it short of words, and it numbered the words of the next epoch from the
  wrong count. It failed with `Corrupt("the word store and the pending words disagree")`, or read rows with other
  rows' words and later failed for good with `Corrupt("heap word ordinal")` (about 1 open in 100 under 24 opening
  threads). It now loads the words of a frozen epoch again before it counts.
- A word interned through `Store::words` (a `WordsWriter`, a `Tokenizer` or a `DataFrame` on the store's words) and
  not by a `push_row`, before a commit: the commit counted it as a word of the pending epoch that ends, whose files did
  not hold it. A reader that opened during that commit, and a writer that opened after the commit failed or its process
  was killed, gave the words pushed after it ordinals one too low: rows read as other text, and the reader failed for
  good after the commit. The commit now writes such words into the epoch first (without the writer of the words: a
  thread that holds a `WordsWriter` of the store can still commit).
- A read-only store that follows a writer: `lookup_word`, `words_with_prefix`, `frame` and, rarely, a read of a
  dataframe failed once with `Io(NotFound)` when a commit ended between two of its steps and deleted the pending files
  it was about to map. It now picks up the commit.
- A read-only store that follows a writer and is used by several threads: while one thread took over a commit of the
  writer, a call on another thread could fail with `Io(NotFound)`, or answer without rows that were pushed (and partly
  committed) before the call began: a `len` too small, a count or search that missed rows, for that one call. The same
  when the writer committed again while the store reloaded. A read now waits for a reload under way, a reload onto an
  epoch that ended meanwhile starts over, and a refresh goes on until there is no news (64 rounds at most: a writer
  that commits faster than a reader can follow gets an answer of a moment ago).
- A store created or opened with a relative path broke when the process changed its current directory: `push_row`
  failed with `Io(NotFound)` as soon as it needed a new pending file (the row was not stored), and every commit and
  seal with "heap.bin is missing". The path is made absolute at the open, as a relative `pending_dir` already was.
- **Pending rows lost** when a store was opened for writing with a `pending_dir` that names, in another way, the
  directory its pending files are in already (the store folder as `<folder>/sub/..` or through a link, or leaving such
  a `pending_dir` for none). The commit that switches the directory compared the two paths as text, took the directory
  for another one and deleted the pending files it had just started: rows pushed after that open were not seen by
  readers and were gone when the process ended without a commit (`pending_files_missing`). The live files are kept now.
- **Pending rows read as other text after a power loss.** The count of an epoch's pending words and the rows of a
  dataframe are in two files that are not synced, so the words can come back older than the rows. Rows that named the
  lost words were kept: `Corrupt("unknown word ordinal")` at first, and once later rows had given those ordinals to new
  words, read and committed with those words in their text, which `verify` passed. Each pending buffer now records how
  many words its rows may name (a slot of its counter file that was unused, so no format change: `DESIGN.md` decision
  210), and a writable open gives up a buffer that names more words than were recovered and reports it
  (`pending_files_missing`). Buffers written before this release are not checked.
- A folder that no writer could open after a power loss: when pages of an epoch's pending words came back as zeros
  while the counter still named them, every `Store::open` failed with `Error::Corrupt` ("pending word ordinal") until
  the pending files were deleted by hand. A writable open now takes such an epoch as missing, as it does for a damaged
  header: the pending rows are lost and reported (`RecoveryReport::pending_files_missing`), and the committed rows
  stay. `Store::open_read_only` still returns `Corrupt`.
- A dataframe that outlived its store (`PendingMode::Mapped`) counted the rows that the next writer of the folder, opened
  in the same process, pushed into the same pending files, and failed reading them with `Corrupt("unknown word
  ordinal")`, though nothing was damaged. It now keeps the rows it had when its store was dropped.
- `phrase` did not find a run of more than 64 letters and digits that is in the heap, cut into words, when the
  tokenizer options say that it may be an inline run (a base64-looking run that does not decode). With the default
  thresholds every such run is an opaque inline run, so it needs `opaque_min_len` or `opaque_entropy_bits` set stricter
  than the base64 ones. A phrase now looks for both forms of the run.
- `WordsWriter::reserve` made a table for as many words as it was asked for, whatever the limit of the store:
  `reserve(u32::MAX)` took 32 GiB. It is bounded by the limit now.
- Date and time text (`Column::text_format`, `datetime::parse` and `format`):
  - The first 0.85 s of a `TimestampNs` column (counts from `i64::MIN` to `i64::MIN + 854,775,807`) formatted and did not
    parse ("outside the range of the column").
  - A strftime pattern with a literal point before fields of digits and an `f` anywhere (`%Y.%m%d%H%M%S%.3f`,
    `ref.%Y%m%d%H%M%S`) refused the text it wrote itself as "finer than a nanosecond".
  - `strftime:%s%.f` (and `%.3f`, `%.6f`, `%.9f`) before 1970: a millisecond before it was written `-1.999`, and no
    negative count was read. It is written `-0.001` now and reads back. Other patterns that hold `%s` still do not read a
    negative count (chrono does not).
  - `strftime:%+` took a fraction of more than nine digits and stored it cut to nanoseconds, where every other format
    refuses such text ("finer than a nanosecond").
  - `Column::format_value` of a `TimestampTz` whose instant is inside the range of chrono and whose local time is
    outside it panicked in chrono; it returns `Error::DateParse` now. No stored value reaches it (a `TimestampTz` holds
    48 bits of milliseconds).
- Options at the edge of their types, none of them a value a program would choose:
  - `pending_chunk_min_bytes` above `u64::MAX - 4096` made the length of a chunk file wrap: a panic in a debug build, and
    in a release build a file smaller than the capacity that pushes then wrote into (memory outside the map). `push_row`
    now returns `Error::Io` (invalid input).
  - `block_rows` above `u32::MAX` was written to the segment index cut to 32 bits, so every commit and seal failed with
    `Corrupt("segment index")`. It is now taken as `u32::MAX` (a segment holds at most 2^32 rows).
  - `TokenizerOptions::base64_entropy_bits` set to NaN stored base64-looking runs inline that `word` and `phrase` then
    did not look for. A NaN now means "never", as it did for `opaque_entropy_bits`.
  - `opaque_min_len` of 1 (or 2 with a two-byte character) with an entropy threshold the run met stored a word of one
    character as an inline run, where no search found it. One character is never stored as a run now. Folders written
    with such options keep the runs they have.

## [0.8.1] - 2026-12-15

### Changed

- `nix` 0.31 to 0.32 (Unix, feature `fs`), so a build that also has salvo-zc (`nix` 0.32) compiles one copy.

## [0.8.0] - 2026-12-13

The pool is an interface now (`DESIGN.md` decisions 207 and 208). Breaking for code that names a store's pool type or calls a
`GkThreadPool` method on `get_threadpool()`; the defaults keep the other names.

### Added

- `StorePool` (crate root): the bound on a pool that an `AsyncStore` takes, a `BlockingExecutor` of
  `adaptif-gatotkaca-threadpool` that is `Clone + Send + Sync + 'static`. It is implemented for every such type (decision
  208), so a pool of another engine needs nothing but its `BlockingExecutor` impl.

### Changed

- **Breaking:** `FileHandle` and `AsyncFileHandle` take the buffer first and the offset last, `read_exact_at(buf, offset)` and
  `write_all_at(data, offset)` (was `(offset, buf)`), the order of `std`'s `FileExt`, tokio and monoio, so that a file
  of those can implement them without reordering (`DESIGN.md` decision 209). Code that implements either trait or calls
  these methods swaps the two arguments; the results are unchanged.
- `adaptif-gatotkaca-threadpool` is 0.4.0 (was 0.3.1).
- `AsyncStoreBuilder::thread_pool` takes any `StorePool`, not only a `GkThreadPool`. The builder, `AsyncStore`, `PoolFs`
  and `PoolFile` take the pool type, with `GkThreadPool` as the default.
- **Breaking:** `AsyncStore::get_threadpool()` returns `Option<&(impl BlockingExecutor + Clone)>`, not
  `Option<&GkThreadPool>`. Its `is_my_pool()` and `is_shutdown()` are the interface's; `stats()` and `shutdown_timeout()`
  are the `GkThreadPool`'s and are not on it: keep your own clone to call them.

## [0.7.0] - 2026-12-11

The blocking pool of `PoolFs` is now `adaptif-gatotkaca-threadpool`, and you can give the store a pool of your own
(`DESIGN.md` decision 199). Breaking for code that sized the old pool; the on-disk format is unchanged.

### Added

- `AsyncStore::builder()` (`AsyncStoreBuilder`): `thread_pool(pool)` gives the store a `GkThreadPool` to run its file calls
  on, so that the pool can be shared with the rest of the program (keep a clone); `create`, `open`, `open_read_only` and
  `build_indexes` make the store. Given none (and in `AsyncStore::create`, `open` and `open_read_only` as before), the
  store makes a pool for itself, 2 threads named `logsquash-io-<n>`, and holds its owner: `get_threadpool()` gives a handle
  on which `GkThreadPool::is_my_pool()` is `true`; for a pool that was given (give a clone, keep the owner) it is `false`,
  and `None` for a file system of your own (`create_in` and the like). `GkThreadPool` is re-exported at the crate root.
- **The pool that a store made ends with the store**, by the thread pool's own ownership (0.3): `PoolFs`, its files and so the
  dataframes and cursors hold clones, which are not the owner, and the store's drop (the owner's) shuts the pool down at
  once for every clone. A dataframe that outlives its `AsyncStore` gets `Error::Io` ("task was cancelled") from its file
  calls, and a read-only one that follows a writer "the store was dropped". Keep the store as long as you use its frames.
  (`PoolFs` has no public constructor and no `get_threadpool`.)
- A failed file call reports why: a panic in a call is an `io::Error` ("task panicked"), a call cancelled by a pool that
  was shut down is "task was cancelled" (it was "the I/O worker stopped" for both).

### Changed

- **Breaking:** `PoolFs::configure_default` and the process-wide pool are removed, and so is `Default` for `PoolFs`: the store
  owns the pool decision (see Added). Every store made without a pool has its own 2 threads; share one pool with
  `AsyncStore::builder().thread_pool(pool)`.
- **Breaking:** `PoolOptions`, `PoolFs::with_threads` and `PoolFs::with_options` are removed: make the pool with
  `GkThreadPool::builder()` (or `GkThreadPool::new(n)`) and give it to `AsyncStore::builder().thread_pool(..)`. The `producers` limit is gone;
  the thread pool gives every spawning thread a queue lane of its own and a full ring doubles.
- The pool that a store makes for itself starts its threads when the store is made, not at the first file call. If the
  operating system gives it no thread the constructor returns `Error::Io` (the old pool then ran the calls on the calling
  thread). Its threads exit when the store is dropped (the pool belongs to the store: decision 200).
- `adaptif-gatotkaca-threadpool` 0.2.0 to **0.3.1**: only the owner of a pool can shut it down, and the owner's drop does.
  0.3.1 adds `GkThreadPool::is_shutdown()`, which this crate does not use.
  The crate's own `is_my_pool` flag and the weak handle of the pool that the first draft needed are gone: the pool answers
  `is_my_pool()` itself, and `PoolFs` holds a clone.
- The minimum Rust version is **1.88** (it was 1.85), the thread pool's; raising it is a minor version bump.
- Dependencies: `adaptif-gatotkaca-utils` 0.18.1 to 0.19.0 and the new `adaptif-gatotkaca-threadpool` 0.2.0. Utils 0.19
  removed `GkTreiberMpmc` and `FastU64Map`: the scan memos of `query.rs` use a `HashMap` with a hasher that takes the key as
  its hash (same behaviour). The examples run their futures with `gk_block_on` of utils 0.19.

### Fixed

- **Pending buffer, crash recovery:** a writer killed between the two stores of `publish`, when the row had opened a new
  chunk file that starts exactly at the published length, left a counted chunk that a reader mapped and the next writer
  kept; a bigger entry then made a second chunk with the same start, and no reader could open the buffer (`Corrupt`
  "chunk start offset"; a writable open then dropped every pending row of the epoch). A chunk that starts at or past the
  length is not mapped now.
- Files of one dataframe's pending buffer damaged or incomplete after a power loss (a zeroed `.ctr`, a counted chunk that
  is gone) no longer make the folder unopenable: a writable open starts that buffer again empty and reports
  `RecoveryReport::pending_files_missing`; an epoch whose words chunk is gone counts as missing, as a damaged header does.
  A store that only reads still reports the damage.
- Read-only counter maps are loaded `Relaxed` plus an acquire fence, not with an acquire load (the standard allows only
  relaxed loads on read-only memory).
- A sealed folder opened for writing marks its leftover epoch sealed before deleting it (it did not, `keep` being empty), so a
  reader still on it moves on.
- Date and time text with a fraction finer than a nanosecond (`...:30.0000000001`) is a `DateParse` error; chrono skipped
  the digits after the ninth and the column stored the value without them. `Column::format_value` names its column in a
  `DateParse` error.
- A read-only frame that follows a writer fails with `Error::Io` ("the store was dropped") when its store was dropped, instead
  of answering `len`, `count` and `rows` from its last snapshot; `Store::verify` picks up the writer's commits first;
  `commit_if_full` on a read-only store is `Error::ReadOnly` (as `commit_if_due`); `build_indexes` returns the error of its
  last directory sync (DESIGN 16.4). `Words::grow` builds its new head table once (it held two copies while the table doubled).
- A manifest with a correct checksum but impossible values is `Error::Corrupt`: version 0, a segment file name that is not a
  plain `.seg` name (it was joined to the folder), an epoch or segment number that cannot advance. A corrupt word table
  count cannot wrap on a 32-bit target.

- **Second pass (each reproduced by a failing test first):**
  - A damaged posting count in an index file (0, or one more) gave an empty list or the first row of the next key; a list must
    now end exactly where the next one starts (`Error::Corrupt`).
  - A read-only open took a published length past its chunks on trust (a torn counter page): it reported a huge count of rows
    that were never written, read as zeros. `Region::refresh` now checks it, for readers and writers.
  - A writable open: a leftover epoch header with a zero slot count panicked (`remove_other_epochs`); a missing frame counter
    file lost its pending rows without `pending_files_missing`; the live epoch of an interrupted commit, made again after its
    files were lost, was not reported either.
  - A commit that would write a manifest that `Manifest::decode` refuses (an epoch or segment number used up) fails before it
    writes anything (`Error::Corrupt`), instead of leaving a folder that no store opens.
  - Dates: `strftime:%s` reads a negative count (it formats one); ISO text with a signed year and `Z` (`-0001-01-01T00:00:00Z`,
    which formatting writes) is read; a literal `.` before a long field (`%Y.%s`) is not taken for a fraction. `%Z` skips the zone
    name and takes the text as UTC: documented.
  - `examples/contention` with zero readers no longer panics.
  - Known and not fixed: a kill between the row-heap and the cells publish keeps the absent row's row-heap entries as dead bytes
    (DESIGN 14.8); a hex run already in the dictionary is stored inline, not as an ordinal (a search must encode as the insert
    did, whatever the dictionary holds at the time); a text format is not checked to fit its column type.

### Changed (breaking: limits)

- A value takes at most **64 MiB** when stored: `push_row` returns `Error::ValueOutOfRange` for a bigger string or blob and
  stores nothing; a row-heap or word-heap block target above 64 MiB is cut to it. A reader refuses a row-heap block above 128 MiB,
  one whose size is not the distance to the next block start in the segment's table (the first starts at 0), a segment index
  or an index file above 1 GiB, with `Error::Corrupt` and before it allocates: a crafted frame that states 4 GiB made the reader
  reserve it. Folders that hold such a value or block (none is written by default) are no longer readable. A block whose
  length does not fit 32 bits is an error when written, not a wrapped length.

### Changed (performance)

- `Frame::search_page` without an order keeps only the rows of the page (memory of the page, not of the matches). With an
  order every match is held (about 50 bytes each): documented on `search_page`, `Page` and in the README.
- A writable open looks up the stray segment and index files in a hash set (it was quadratic in the number of segments);
  a row with no new word no longer rewrites the pending words counters.

### Removed

- `src/pool.rs` (the blocking pool, `pool_calls!`, the `unsafe` of its queue), `tests/loom_pool.rs` and the `pool` group of
  `just miri`. `unsafe` is now in `mapped.rs` and `filebytes.rs` only.

## [0.6.1] - 2026-12-09

A documentation release: the code and the on-disk format are those of 0.6.0.

### Changed

- `AGENTS.md` holds the instructions for coding agents only: the rules for writing code with the crate, and (merged from
  `CLAUDE.md`, which now imports it) the rules for changing this repository. Its recipes, the choice of options, the column
  types, the mapping of log shapes, the mental model, the layout and the commands for people moved to `README.md`
  (Concepts, Schemas and columns, Write options, Recipes, Contributing). Rule 1 no longer repeats the 0.1.x and 0.2.x
  upgrade notes; they are under "Upgrading from 0.2.x" in `README.md`. No code or file-format change.

## [0.6.0] - 2026-12-08

Correctness fixes found by review, search fixes for long ids and case folds, and a breaking change: the counts and the
word lookups of a read-only store return a `Result`, so a failed read is no longer reported as 0 rows or no word. Add
`?` at each call (`DESIGN.md` decision 192). Folders written by 0.5.0 open as they are: the on-disk formats are unchanged.

### Added

- `StoreOptions::text_match` (`TextMatch`): `HashAndBytes` makes a search check, byte for byte, the rows that the
  index of an `equals` on a text or of a `word_ci` finds by a 64-bit hash, so texts made to share a hash do not
  match each other. The default, `Hash`, answers from the index as before; the check made `word_ci` 55 times and
  `equals` on a text 6 times as slow on the benchmark corpus (`DESIGN.md` decision 193).

- `tokenizer::decode_string_with`: decodes a symbol stream into a `String` without checking the whole text again
  (only opaque runs, read from the file, are checked, with `simdutf8` when they are long). Reading a row of strings
  is 3 to 7% faster on the benchmark corpus (`DESIGN.md` decision 195).

### Changed

- `word`, `word_ci` and `phrase` find long ids, hashes and numbers that the tokenizer stores inline (a high-entropy
  run of letters and digits such as `AbstractSingletonProxyFactoryBean`, a git SHA, a number of 16 or more digits):
  such a run is one word, whole, found by scanning the rows. Before, it matched nothing, while a shorter or plainer
  word was found. Other queries do the same work as before. UUIDs and base64 with punctuation still need `equals`
  (`DESIGN.md` decision 196, which replaces 95).
- The tokenizer no longer stores a base64 run that a letter or digit outside ASCII goes on from as base64 (it was cut
  out of a longer word). Folders written before read as they did.

### Changed (breaking)

- `Frame::len`, `is_empty` and `pending_rows`, `Store::pending_rows`, `frame_names`, `lookup_word` and
  `words_with_prefix`, and the same methods of `AsyncFrame` and `AsyncStore`, return a `Result`. A read-only store
  that could not pick up the writer's state (an I/O error, damaged pending files) answered 0 rows, `None`, an empty
  list or the names it had; it now returns the error. `lookup_word` is `Result<Option<u32>>`. No extra work is done:
  the error is the one of the read that was already made (`DESIGN.md` decision 192). Add `?` at the call.

### Documented

- A range on a float column follows IEEE 754 total order, as floats are stored and sorted: `-0.0` is below `0.0`, and
  NaNs lie beyond the infinities (`Query::range`, README "Limits and semantics", `DESIGN.md` decision 191).

### Fixed

- A writer process killed between the two stores that publish its pending rows left a chunk that the next
  `Store::open` mis-handled: the next push panicked (debug build) or wrote outside its chunk and served stale bytes
  (release build). The reopened writer now drops that chunk, and readers never map it.
- A panic of an async runtime's waker, when a pool worker sent a reply, ended that worker for good; with every worker
  gone, every `AsyncStore` file call in the process waited forever. The worker now survives it.
- `Column::format_value` panicked on a `builtin:rfc2822` column whose value is outside the years 0 to 9999; it now
  returns `Error::DateParse`.
- A damaged index file (its checksum is checked only by `verify`) could make a query allocate gigabytes and abort,
  count a row twice, or return rows of the next segment. Such posting lists are now `Error::Corrupt`.
- A store with the same id as another one in a shared `pending_dir` (a copy) took over the other's pending rows when
  the other's manifest could not be read for a reason other than "not found" (permissions, I/O). It now leaves them.
- A relative `pending_dir` is resolved once, when the store is opened: a later change of the current directory no
  longer makes every commit fail with "the pending settings changed after open".
- `CommitPolicy::max_age` of more than 2^64 ms no longer wraps to a short age.
- A range on a `TimestampTz` column compared the offsets of the rows with that of the bounds: rows exactly at the
  lower end with a negative offset, or at the upper end with a positive one, were left out. A range is now by instant.
- `word_ci` missed matches where the case fold changes the length: `word_ci("ss")` did not find `ß`, `word_ci("fi")`
  did not find `ﬁ`, `word_ci("ß")` did not find "SS". Such queries now scan, and match.
- `AsyncFrameRows::next` dropped while it read a block (a timeout, a `select`) skipped that row; the cursor now moves
  only when the read is done.
- A segment index whose row count made the block count wrap passed its check: a debug build panicked, a release build
  panicked later on a read or a range query. It is now `Error::Corrupt`, as is a segment of more than 2^32 rows, a
  column block whose stated size does not follow from its rows (checked before anything is decompressed), and a heap
  or pending word longer than the splitter ever makes (256 bytes), which bounds how far a short damaged text expands.
- A damaged `heap_words` in the manifest made the open reserve memory for that many words (up to 32 GiB) before any
  word was checked.
- After a power loss, the pending files of an epoch can be damaged while the manifest that names them is intact: the
  folder could then not be opened. Such an epoch now counts as missing (`RecoveryReport::pending_files_missing`, its
  pending rows lost, as documented for a power loss).
- A seal killed after its manifest (or whose deletions failed on Windows) left the epoch of its last pending rows in
  the folder for good, and a reader on it never moved on. `Store::open` of the sealed folder still returns `ReadOnly`
  and now removes them.
- A reader that refreshed while a writer reopened after a cut publish could fail with `NotFound` for a chunk that held
  nothing published.
- A task that waits for a commit, a seal or a reload and is polled many times (a `select!`) put its waker on the list
  of the gate at every poll; it is now there once.
- The sum of the bytes a store's cache keeps could wrap below zero for a moment on ARM, and a reader then emptied every
  other segment.
- A leftover `.tmp` file that cannot be removed is reported as such, not as `AlreadyExists`.
- A compressed block, segment index or heap block whose stated length was damaged made zstd allocate up to 4 GiB
  before it failed (an abort where the allocation fails). The length is now checked against the frame first.
- A commit that failed after it had begun writing a segment file, and could not remove it, failed again with
  `AlreadyExists` at every retry until the store was reopened. The retry now writes over the file.
- `IngestSender::send` without `bounded` spun forever when the memory for rows on the way could not grow. It now
  returns `Error::Io` of kind `OutOfMemory`, and the row is dropped.
- Windows: a writer lock was keyed by the path, so a lock taken on a lock file that another process had just
  deleted and created again was returned as the lock of the path, and two writers could take the same pending files.
  Locks are now keyed by the file's identity (volume serial number and file index). Type-checked, not run.
- An `AsyncStore::create_frame` future dropped while it wrote the manifest could leave the dataframe on disk but not
  in memory; the next dataframe then took its id, and readers showed its rows under the first one's name. Such a drop
  now makes the store need a reopen, as a dropped commit does, and a reader refuses a manifest that lost a dataframe
  or has another one at an id (`Error::Corrupt`).
- A commit deleted the pending files of an old epoch whose header it could not open for the moment, so a reader on
  that epoch was not moved on. Those files now stay until the next commit.

## [0.5.0] - 2026-12-07

Faster reads, scans and commits, a choice of what a store keeps in memory, and a folder layout of five files. The
defaults write the same files as 0.4.0 and keep the same things in memory: folders need nothing.

### Summary of the speed (`DESIGN.md` section 16.13)

0.5.0 against 0.4.0 on Linux x86_64 (AMD Ryzen 5 7520U), time of the new version over the old: indexed word and
equality searches 0.10 to 0.14, phrase and single-character scans 0.19 to 0.24, a sorted page of 50 results 0.32 to
0.40, a single row read 0.76, 100 consecutive rows 0.67, a commit at `zstd_level: 3` 0.87. Writing rows is unchanged
(1.00 to 1.02).

### Added

- `StoreOptions::cache`, a `CacheOptions`: the caller chooses what a store keeps in memory (`DESIGN.md` decisions 178
  to 180). `column_blocks` and `row_heap_blocks` say which kinds of decoded block are kept; `store_bytes` is a limit
  for the whole store, beside `cache_bytes` per segment (whole segments are dropped, the one filled longest ago
  first); `indexes` is `IndexCache::AtOpen` or `IndexCache::OnDemand` (the open reads no index file; the first query
  that needs one loads it, and a damaged or missing index file fails that query, not the open). The default keeps
  what 0.4.0 kept. `CacheOptions::small()` is indexes on demand and 64 MiB for the store: a reader of 2,000,000 rows
  in 200 segments took 71 MiB in place of 517 MiB, and a store of 10 segments opens in 0.77 ms in place of 8.9 ms.
  Results do not depend on the setting.
- `Store::cached_bytes` and `AsyncStore::cached_bytes`: the bytes of blocks and of indexes loaded on demand that a
  store holds.
- `StoreOptions::layout`, a `StoreLayout`: `Packed` keeps every segment in `segments.bin` and every index and the word
  table in `indexes.bin`, so a folder holds five files (`manifest`, `lock`, `heap.bin` and those two) however many
  commits there were, in place of two files per dataframe and commit (`DESIGN.md` decisions 181 and 182). The layout
  is chosen at `Store::create` and read from the folder by every open (`Store::layout`, `AsyncStore::layout`). The
  data, the sizes, the speed and the results are the same: a part of a pack file is byte for byte the file the other
  layout writes. A packed folder has manifest format 3: 0.4.0 and older refuse it with `Error::UnsupportedVersion`.
  The default layout is unchanged and still written as format 2. There is no converter between the layouts.

### Fixed

- `Frame::rows` (and the row cursor of an `AsyncFrame`) ended without an error when a read-only store failed to pick
  up a commit of its writer: the caller got fewer rows and no sign of it. It now yields that error once and then
  ends (`DESIGN.md` decision 172).

### Changed

- The thread pool of `AsyncStore` (`PoolFs`) allocates nothing per file call once a thread is warm: a call is one node
  that is the queue's job, the request and the reply (the oneshot and the node pool of `adaptif-gatotkaca-utils`
  0.18), and its own `Completion` is gone (`DESIGN.md` decision 190). A thread that awaits file calls keeps about 8 KiB
  for the nodes of its calls until it ends. No speed figure is claimed. A call whose worker panicked still gives the
  I/O error "the I/O worker stopped".
- **Breaking for code that passes a `&dyn Splitter`:** the crate uses no `dyn` any more (`DESIGN.md` decision 189).
  `Tokenizer::encode`, `Tokenizer::encode_with` and `split_words` are generic in the splitter (`S: Splitter`), so
  `&DefaultSplitter` and `&JsonEscapeSplitter` work as before, and a trait object does not. `ColumnSplitter` is new: the
  splitter of a column, chosen at run time. The examples return a small error type of their own in place of
  `Box<dyn Error>`, and `just check` runs `just no-dyn`.
- **Breaking for code that writes out every field of `StoreOptions`:** it needs the new fields `cache` and `layout`
  (or `..StoreOptions::default()`).
- A block that the index of its segment puts outside the segment is refused with `Error::Corrupt` before it is read.
- Reads write fewer shared counters, which matters with several reading threads (`DESIGN.md` decisions 169 to 171,
  measured on Linux x86_64, AMD Ryzen 5 7520U): a page of 50 sorted results and a time-range count take 0.63 and
  0.64 of their time; 4 threads paging through a sealed store get 1.50 times as many pages; 4 threads reading single
  rows get 1.04 to 1.06 times as many, twice over (two changes).
- Decoding is faster everywhere: an error value was built and dropped for every decoded word. A single row is read in
  0.63 of the time, and scans take two thirds (`DESIGN.md` decision 185).
- The read of a variable-length integer is always inlined into the loops that decode with it: a row read takes 0.89
  and a phrase scan 0.80 of their time, and the speed of an indexed search no longer depends on what the compiler
  decides for unrelated code (`DESIGN.md` decision 187).
- Searches that scan are several times faster (`DESIGN.md` decisions 173 to 175): a phrase or single-character search
  takes about a third of its time (57 to 17 ms for 100,000 rows); without index files an equality scan takes 0.41, a
  word scan 0.47 and a case-insensitive word scan 0.20 of what remained after the decoding change.
- A rare word combined with a wide time range no longer reads the whole time column (198 to 4 us); a query for one
  hour skips the segments of the other hours before it reads an index (0.70).
- A sorted page orders only the rows it returns (a page of 50 by an unordered key: 0.31), and `count` builds no row
  numbers (indexed counts: 0.6).
- A commit keeps one zstd compressor for the blocks of a segment: at `zstd_level: 3` it took 0.67 of its time when
  the change was measured alone and 0.87 for the version as a whole (`DESIGN.md` 16.13 says why the two differ); at
  the default level 19, where the compression itself is the cost, 0.98 to 0.99 (`DESIGN.md` decision 176).
- A read-only store that fell behind its writer reads only the words added to `heap.bin` since it last looked, not
  the whole file (`DESIGN.md` decision 184). `Store::lookup_word` of a sealed store is a hash lookup (decision 183).
- Benchmarks and examples: `examples/readers.rs` (readers alone on a store), `examples/reader_memory.rs`, and new
  groups in `benches/store.rs` (`scan`, a store in 10 segments, the default zstd level).

- Dependency: `adaptif-gatotkaca-utils` updated from 0.17.0 to 0.18.1 (nothing in this crate had to change: the 0.18 additions, the oneshot, the node pool and `gk_dispatch!`, are not used here).
- Dependencies: `chrono` is built with `default-features = false, features = ["std"]`: the crate only parses and formats,
  and uses neither the clock nor the wasm bindings, so `iana-time-zone`, `js-sys`, `wasm-bindgen` and the packages
  behind them are no longer in its tree. `criterion` (a dev-dependency) is built without its `plotters` feature, so
  `cargo bench` writes no charts; the figures and `--save-baseline` are unchanged.
- Documentation: `README.md` ("Benchmarks") and `DESIGN.md` section 16.13 give the speed of 0.4.0 against 0.2.2 on
  Linux x86_64: the full criterion suite, the peak memory of a commit and reads beside a writer (3.95 times as many
  with 8 readers). Four internal speed changes were tried and measured, and none showed a gain that held, so none
  is in the code (`DESIGN.md` decisions 163 to 167).

## [0.4.0] - 2026-11-30

Fewer locks, the writer lock taken as SQLite takes it, and file I/O behind traits with an async store (DESIGN.md
section 16, decisions 141 to 158). **The on-disk formats are unchanged:** folders written by 0.2.x open as they are.
There is no 0.3.0 release: the work planned under that number (DESIGN.md section 15) is not part of this one.

### Added

- `AsyncStore` and `AsyncFrame` (with the cursors `AsyncRowIds` and `AsyncFrameRows`): the same store for asynchronous
  code. Every call that reads or writes a file returns a future; `push_row` stays synchronous. No async runtime is
  needed and any works. The futures are `Send` with the default file system.
- File systems as traits: `FsBase`, `FileSystem` and `FileHandle` (blocking), `AsyncFileSystem` and `AsyncFileHandle`
  (futures), with `OpenMode` and `FileStat`. `Store<F>` and `AsyncStore<F>` are generic over them, with static
  dispatch. The defaults are `StdFs` (`std::fs`) and `PoolFs` (`std::fs` on a pool of blocking threads). Pass another
  with `Store::create_in`, `open_in`, `open_read_only_in`, `build_indexes_in` and the same on `AsyncStore`. An
  implementation does I/O on local paths: the writer lock and the memory-mapped files keep using `std`.
- `PoolFs::with_threads`, `PoolFs::with_options` and `PoolFs::configure_default` with
  `PoolOptions { threads, producers }`: the pool has 2 threads for the whole process and room for 32 threads that
  await file calls, unless set otherwise. It starts at the first file call.
- `Frame::ingest` and `AsyncFrame::ingest`: an `IngestWriter`, one thread that pushes the rows any number of
  `IngestSender`s send it, so producers do not wait for each other. `flush` and `close` wait for the rows sent and
  return the first error; `IngestOptions { bounded: true }` gives backpressure. It does not commit, and rows on their
  way to it are not crash-safe until pushed.
- `Words` and `WordsWriter`: the word store of a folder, read without a lock and written through one writer that
  stages the words of a row and publishes them with the row.
- Examples `async_quickstart`, `async_vs_sync`, `words_memory`, `contention` and `commit_memory`.

### Changed

- **Reads take no lock.** `row`, `value`, `search`, `count` and the other reads no longer wait for a `push_row`, a
  commit or a seal, and a commit holds no lock while it compresses and writes. Inside the process, what remains is
  one short lock that `push_row` calls take in turn.
- **Breaking:** `Store::words()` returns `&Arc<Words>` (it returned `&SharedWords`). `Tokenizer` and `DataFrame` no
  longer have a heap type parameter, and `Tokenizer::new`, `DataFrame::new` and `DataFrame::with_options` take an
  `Arc<Words>`.
- **Breaking:** `Store`, `Frame`, `RowIds` and `FrameRows` have a type parameter for the file system. It defaults to
  `StdFs`, so code that writes `Store` or `Arc<Frame>` compiles as before; code that spells out their generics, or
  implements a trait for them, may need the parameter.
- **`seal` no longer makes `push_row` wait.** From the moment a seal starts, pushes fail with `Error::ReadOnly`. If
  the seal fails, the store is writable again and no row is lost.
- The writer lock on Unix is a POSIX record lock on one byte of the `lock` file, at the offset SQLite uses for its
  writer, where 0.2.2 locked the whole file. **A 0.2.2 writer and a 0.4.0 writer exclude each other.** Writers of 0.2.1
  or older still have to be stopped before upgrading, as for 0.2.2. Windows is unchanged (`LockFileEx` on the whole file).
- A commit or a seal that panics inside the crate, and (new) the future of an async commit or seal that is dropped
  while it writes, make later commits, seals and `create_frame` fail with `Error::Corrupt` until the store is opened
  again; rows stay readable. Opening the store finishes the commit.
- A commit builds a segment and its index in memory and then writes them; 0.2.2 wrote them piece by piece. The peak
  memory of a commit is higher by about the compressed size of the segment (not measured yet).
- Dependencies: `arc-swap` and `adaptif-gatotkaca-utils` are new; on Unix `nix` replaces `rustix`. The minimum Rust
  version is still 1.85.
- Speed was not measured again for this release beyond these figures, each taken once on one machine (Apple Silicon)
  while the version was built: the words in memory take 50 bytes per word instead of 65 at 1,000,000 words (58 instead
  of 52 at 1,500,000), adding a new word takes about twice as long, and a cold read through `AsyncStore` takes 0.96 to
  1.28 times as long as through `Store`. The full benchmark suite, the peak memory of a commit and the scaling of
  reads with the number of reader threads are still to be measured (DESIGN.md 16.13).

### Removed

- **Breaking:** `WordStore`, `SharedWords`, `Checkpoint`, `Dictionary`, `Heap`, `MemHeap` and the `heap` module.
  `Words` replaces them (see "Migrating").

### Fixed

- The writer lock could be lost inside one process: when a store was dropped while another thread opened the same
  folder, the late close of the old lock's file handle released the new lock, and a second writer could then open the
  folder.
- The writer lock could be returned for a lock file that had just been deleted (as the lock file of the pending files
  in a shared `pending_dir` is at a seal): the holder then excluded nobody. The path is now checked again after the
  lock is taken.
- A file descriptor leaked when a lock file was replaced while it was being locked.
- `Store::create` did not sync the new `heap.bin` before the manifest that names it, so a power loss right after a
  create could leave a manifest pointing at an empty heap file.
- A `heap.bin` shorter than the manifest says (a damaged or truncated folder) was extended with zeros and appended to
  at the next commit. It is now refused with `Error::Corrupt`. A `heap.bin` that holds a word twice is refused too.
- An interrupted system call (`EINTR`) while taking the writer lock is retried instead of failing the open.

### Migrating from 0.2.x

1. Folders: nothing to do. Stop writers of 0.2.1 or older before a 0.4.0 writer opens their folder; 0.2.2 and 0.4.0
   writers exclude each other.
2. Code that uses only `Store`, `Frame`, `Schema`, `Query` and the options: nothing to do, unless it pushes rows
   while it seals. Those pushes now get `Error::ReadOnly` instead of waiting: stop the producers first, or send such
   rows to the next folder.
3. `WordStore::new(MemHeap::new(), Dictionary::new(limit)).into_shared()` becomes `Words::new(limit)`.
4. Reading words: `words.read().unwrap().get(n)` becomes `words.get(n)`, and the same for `lookup` and `word_count`.
   There is no lock to take.
5. Adding words: `let mut writer = words.writer()?; let n = writer.intern(word)?; writer.publish();`. In place of
   `checkpoint` and `rollback`: words that were not published are forgotten by `discard` or when the writer is
   dropped. Do not call `Tokenizer::encode` or `DataFrame::push_row` on the same words while you hold the writer.
6. `Tokenizer<MemHeap>` and `DataFrame<MemHeap>` become `Tokenizer` and `DataFrame`.
7. Async programs that wrapped calls in `spawn_blocking` can keep doing so, or move to `AsyncStore`. With
   `AsyncStore`, never drop a commit or seal future before it is done, and set `PoolOptions::producers` if more than
   32 threads await store calls.

## [0.2.2] - 2026-11-27

Locking fixes (DESIGN.md decisions 122 and 124 to 133). The formats are unchanged.

### Changed

- The writer lock is a POSIX record lock on Unix (`fcntl`) and `LockFileEx` on Windows, with a table of the locks the
  process holds. A child process never holds it, and it goes when the process ends. **Stop writers of 0.2.1 or older
  before upgrading:** on Linux their `flock` lock and the new lock do not see each other.
- A commit no longer holds up `push_row`: it takes the pending rows over in a moment, then compresses and writes them
  while rows go on into the next buffer (a push waited 4.9 s behind a 100,000-row commit; now about 1.8 million rows go
  in meanwhile). Reads in the writer's process are not held up either. Call `commit_if_due` from a thread of its own to
  get this; it returns `None` while another thread commits.
- `Frame::pending_rows`, `Store::pending_rows` and the pending bytes count the rows of a commit under way.
- A panic inside the crate while it holds a lock now turns later calls into `Error::Corrupt`, not into more panics.

### Fixed

- A `Frame` kept after its `Store` was dropped could still push rows while another writer had opened the folder,
  corrupting the pending files. It now gets `Error::ReadOnly`.
- A copy of a store (or a restored backup) sharing a `pending_dir` with its original took the original's pending rows,
  and both wrote the same files. A writer now locks its pending files there; a copy opens with none
  (`pending_files_missing`) and gets an id of its own. A moved store keeps its pending rows.
- A read-only store that read the manifest just before a commit could stop following the writer until reopened.
- A commit that failed after the manifest was written could leave memory and disk out of step. Everything that can
  fail now happens before; a commit that fails after taking the rows over keeps them readable and is finished by the
  next commit (or the next writable open after a crash).
- `Store::create` could truncate the heap of a store created at the same moment by another process.
- `seal` now releases the writer lock, so `Store::build_indexes` runs on the folder while the sealed store is still open.

## [0.2.1] - 2026-11-27

### Fixed

- Dropping a writable store and reopening it at once could fail with `Error::Locked` while another thread of the
  process was spawning a child process: the child shared the lock file until it executed. The writer lock is now
  unlocked explicitly when the store is dropped (only by the process that took it), so the reopen always succeeds.

## [0.2.0] - 2026-11-27

Version 2: the pending buffer in memory-mapped files, live readers and a commit policy (DESIGN.md section 14).

### Added

- `PendingMode` (`StoreOptions::pending`). With `Mapped`, the default, the rows pushed since the last commit live in
  append-only memory-mapped files instead of the writer's memory. They survive a crash or kill of the writer process
  (not a power loss or kernel crash: there is no `msync`), and the next `Store::open` continues with them without
  committing. `Memory` is the 0.1 behaviour, and the only mode without the `mmap` feature.
- Live readers: a store opened with `Store::open_read_only` sees and searches the pending rows of a `Mapped` writer in
  another process, and picks up its commits, new dataframes and the seal by itself at the start of each read or query.
- `Store::commit_if_due` with `StoreOptions::commit_policy` (`CommitPolicy { max_bytes, max_age }`): commits when a
  dataframe has `segment_rows` pending rows, the pending rows take `max_bytes` (256 MiB by default) or the oldest one is
  `max_age` old (no limit by default; the age is kept across restarts). Returns the `CommitTrigger`.
- `Store::recovery` (`RecoveryReport`: pending rows found at open, pending files missing), `Store::pending_bytes`,
  `Frame::pending_bytes`.
- `StoreOptions::pending_dir` (for example `/dev/shm`), `pending_chunk_min_bytes`, `pending_chunk_max_bytes`.

### Changed

- **Breaking:** new public fields in `StoreOptions` (code that lists every field must add them or use
  `..StoreOptions::default()`).
- **Breaking (format):** the manifest is format 2 (it names the epoch of the pending buffer, a store id and the pending
  directory). 0.2 reads 0.1 folders and upgrades them at the first writable open; 0.1 rejects 0.2 folders with
  `Error::UnsupportedVersion`. Segments, indexes, `heap.bin` and `words.idx` are unchanged, and a `Mapped` commit writes
  them byte for byte as a `Memory` commit of the same rows.
- `Store::create_frame` writes the manifest at once, so readers see a new dataframe before its first commit.
- Reads and searches work on a snapshot taken when they start: a search no longer skips or repeats rows when a commit
  happens while its iterator is consumed. `Frame::len` and `Frame::pending_rows` of a read-only store include the
  writer's pending rows.
- Opening a store with another `pending` mode or `pending_dir` than it uses commits its pending rows, then switches.
- `push_row` into a store is about 25% slower with the mapped buffer (4.0 µs instead of 3.2 µs per row in the benchmark);
  `PendingMode::Memory` is as fast as before.

## [0.1.2] - 2026-11-24

### Fixed

- A store kept every committed segment file open for as long as it was open, so a long-lived writer that commits often
  (or a cache of read-only stores) held thousands of file descriptors, one more per commit. Each store now keeps at
  most 64 segment files open, closes the least recently used one when it needs another and opens it again on its next
  read. Read results, durability and the per-segment block caches are unchanged. The pool lock is never held while a
  file or cache lock is, so it adds no lock-order cycle. A reader whose file was closed and has since been deleted or
  replaced now fails with `Error::Io` on its next read (before, an open descriptor could keep a deleted file readable
  on Unix); the store itself never removes a segment it is reading. Regression tests:
  `store::tests::many_segments_read_the_same_with_few_open_files`,
  `store::tests::concurrent_reads_and_commits_with_few_open_files` and the `segment::tests` of the file pool.

### Added

- `Store::max_open_segments`, `Store::set_max_open_segments` and `Store::open_segment_files`. The limit is a method,
  not a `StoreOptions` field, so that code building `StoreOptions` with every field listed keeps compiling.

## [0.1.1] - 2026-11-23

### Fixed

- Deadlock between a search and a concurrent `push_row` on a writable store. A search over the buffered (not yet
  committed) rows held the word-store lock and then locked the buffer once per cell, while `push_row` holds the buffer
  lock and then takes the word store for writing. Each thread waited on the other, and a later `commit` blocked behind
  both, so every read and write of the store hung. The buffer lock is now always taken before the word store: queries
  and indexes over the buffer read a buffer guard their caller already holds (`BufferSource` wraps the locked buffer,
  not the dataframe). This also removes a recursive read lock of the buffer. Regression test:
  `store::tests::concurrent_push_search_and_commit_do_not_deadlock`.

## [0.1.0] - 2026-11-21

### Added

- README.md, AGENTS.md, licences (MIT OR Apache-2.0) and package metadata.
- Word-level dedup, tagged varint symbols, inline base64/UUID/hex/opaque runs, typed and date/time columns.
- On-disk store (manifest, heap, compressed column-major segments), persisted optional indexes, queries and paging.
- Date/time text parsing and formatting; criterion benchmarks and tuning examples.
