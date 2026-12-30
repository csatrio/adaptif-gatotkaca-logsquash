# adaptif-gatotkaca-logsquash

[![crates.io](https://img.shields.io/crates/v/adaptif-gatotkaca-logsquash.svg)](https://crates.io/crates/adaptif-gatotkaca-logsquash)
[![docs.rs](https://docs.rs/adaptif-gatotkaca-logsquash/badge.svg)](https://docs.rs/adaptif-gatotkaca-logsquash)
![MSRV 1.89](https://img.shields.io/badge/MSRV-1.89-blue)
[![license](https://img.shields.io/crates/l/adaptif-gatotkaca-logsquash.svg)](#license)

Developed and maintained by **[PT Adaptif Sinergi Dinamis](https://adaptif.co.id/)**.

**A log squasher: logs in compact binary dataframes that are still easy to search and read back.**

Logs repeat themselves. The same words, ids, paths and base64 blobs appear millions of times. This crate stores each
distinct word once, in a heap shared by every dataframe of a folder, and writes each log line as a short stream of
varint symbols. Columns are laid out in compressed blocks with zstd, and optional on-disk indexes make word, phrase,
equality and range searches fast without reading the logs.

Priorities, in order: **(1) small files**, **(2) easy rehydration and search**, for example from a web viewer. Insert
speed is not a goal. Real Claude Code transcripts (775.5 MB of JSON lines) end up at **25.5% of their raw size with every
search index included**; see [Benchmarks](#benchmarks).

This is a library. A server or web app calls it; neither is part of this crate.

## Features

- **Word-level string dedup.** Text is split into words (runs of letters and digits, every other character on its own).
  Each distinct word is stored once in a heap; cells hold ordinals. The split is lossless: every string, including
  invalid-looking JSON and any Unicode, comes back byte for byte.
- **Compact tagged varint symbols.** A word ordinal, a single character, or an inline run costs one or two bytes.
- **Inline runs.** Base64 (four variants), UUIDs (lower and upper), hex strings and long high-entropy ids are stored as
  decoded bytes instead of polluting the dictionary. This alone is worth about 10 points of size on real logs.
- **Typed columns.** `I8..I64`, `U8..U64`, `F32`, `F64`, `Bool`, `Char`, `String`, `Blob`, and date/time types:
  `TimestampSec/Ms/Us/Ns`, `Date`, `TimeOfDay`, `TimestampTz` (millis plus UTC offset). Fixed-size values use
  order-preserving `u64` encodings, so range search and sorting work on the encoded form.
- **Date and time text.** Text is accepted on insert and in filters. Formats: ISO-8601/RFC-3339 (default), RFC-2822,
  Common Log Format, or any `strftime:<pattern>`. Text with no offset is read as UTC. Invalid or over-precise input is an
  error, never silently rounded.
- **Column-major compressed segments.** Blocks of 4,096 rows, byte-plane transposition plus zstd (level 19 by default),
  per-block min/max and non-null counts, per-block xxh3 checksums.
- **A folder is a store.** One folder covers a day or any period. Its dataframes share one word heap and one
  dictionary (64 MiB limit; start a new folder when full). Sealing the folder at rotation drops the dictionary; it can
  be rebuilt from the heap. In memory the two are one structure, `Words`, which readers use without a lock.
- **Crash-safe commits.** Heap blocks, then segments, then the manifest, which is replaced by an atomic rename. A crash
  during a commit leaves the previous commit intact.
- **Pending rows in memory-mapped files** (`PendingMode::Mapped`, the default). Rows pushed since the last commit live in
  append-only mapped files, so they survive a crash or kill of the writer process without committing early (commits
  stay at the size that compresses best), and the next writer continues with them. A power loss or kernel crash can
  still lose them: nothing calls `msync` on the pending files. `pending_dir` can put them on a tmpfs such as `/dev/shm`.
  `PendingMode::Memory` keeps the 0.1 behaviour (pending rows in RAM, lost on exit).
- **Search.** Word, case-insensitive word (full Unicode case folding), phrase, equality and range filters, AND-combined.
  `search` (lazy row ids), `count`, and `search_page` (sort by a fixed-size column, offset, limit).
- **Persisted, optional indexes.** Word, case-folded word and equality indexes with delta-varint postings, compressed or
  memory-mapped. Switch indexing off while writing and build the indexes later from the stored data with
  `Store::build_indexes`. Scans and indexed paths return identical results.
- **Word table.** At seal, a sorted word table gives `lookup_word` and `words_with_prefix` for search suggestions.
- **Hydration.** `row`, `value`, `rows()` iterator, and `write_string` into a reusable `BytesMut` for few allocations.
- **Many readers, one writer.** One writer per folder: a lock file between processes, and inside the process one
  short lock that `push_row` calls take in turn. Reads take no lock at all (since 0.4.0): a `row` or a search never
  waits for a push, a commit or a seal, and a commit holds no lock while it compresses and writes.
- **Blocking and async.** `Store` blocks the calling thread on file I/O. `AsyncStore` is the same store, written by
  the same code, with every call that touches a file returning a future. It needs no async runtime and works with
  any; the program supplies the blocking executor that runs its file calls; see [Async](#async).
- **Pluggable file I/O.** A store is generic over the file system it reads and writes through (`FileSystem`,
  `AsyncFileSystem`), dispatched statically. The defaults are `std::fs` and `std::fs` on a blocking executor that the
  caller supplies; see [File systems](#file-systems).
- **An ingest thread, on request.** `Frame::ingest` starts one thread that pushes the rows any number of producers
  send it, so producers do not wait for each other; see [The ingest writer](#the-ingest-writer). Otherwise the
  library starts no thread for a blocking store.
- **Live readers.** A read-only store in another process sees and searches the writer's pending rows, and follows its
  commits by itself: every read and query first checks a few shared counters. Row numbers stay the same when rows move
  from the pending buffer into a segment, and a running search keeps the snapshot it started with.
- **Commit policy.** `commit_if_due` commits when a dataframe reaches `segment_rows` pending rows, when the pending rows
  take `commit_policy.max_bytes`, or when the oldest one is `commit_policy.max_age` old. A commit takes the pending rows
  over in a moment and writes them without holding up `push_row`: call `commit_if_due` from a thread of its own and
  inserts go on while it compresses.
- **Integrity.** `Store::verify` checks every checksum; corrupt data returns `Error::Corrupt`, never a panic.
- **Safe Rust.** `#![deny(unsafe_code)]`; the crate's own `unsafe` is confined to two modules: memory mapping in
  `filebytes.rs` and `mapped.rs` (feature `mmap`), each with the rules that make it sound written at its top. The copied
  [third-party code](#third-party-code) has `unsafe` of its own. The lock-free parts are checked with Miri and with loom
  models.

## Quick start

```toml
[dependencies]
adaptif-gatotkaca-logsquash = "0.12"
```

```rust
use adaptif_gatotkaca_logsquash::{Column, ColumnType, OrderBy, OwnedValue, Page, Query, Schema, Store, StoreOptions, Value};

fn main() -> Result<(), adaptif_gatotkaca_logsquash::Error> {
    let dir = std::env::temp_dir().join("logsquash-quickstart");

    let schema = Schema::new(vec![
        Column::new("ts", ColumnType::TimestampMs),
        Column::new("level", ColumnType::String).index_equality(),
        Column::new("message", ColumnType::String).index_words().case_insensitive(),
    ])?;

    // Write: one writer per folder.
    let store = Store::create(&dir, StoreOptions::default())?;
    let logs = store.create_frame("logs", schema)?;
    for i in 0..1000u64 {
        let message = format!("request {i} failed: connection refused by upstream");
        logs.push_row(&[
            Value::TimestampMs(1_760_000_000_000 + i as i64 * 1000),
            Value::Str(if i % 10 == 0 { "ERROR" } else { "INFO" }),
            Value::Str(&message),
        ])?;
        store.commit_if_due()?; // commits at `segment_rows` rows, `commit_policy.max_bytes` or `commit_policy.max_age`
    }
    store.commit()?;
    store.seal()?; // end of the period: dictionary dropped, indexes finished; `push_row` fails with `ReadOnly` from here
    drop(store);

    // Read: any number of readers, no lock.
    let store = Store::open_read_only(&dir, StoreOptions::default())?;
    let logs = store.frame("logs")?;
    let query = Query::new().equals(1, Value::Str("ERROR")).word_ci(2, "REFUSED");
    println!("{} matches", logs.count(&query)?);
    let order = OrderBy { column: 0, descending: true };
    let page = logs.search_page(&query, &Page { order_by: Some(order), offset: 0, limit: 5 })?;
    for row in page.rows {
        if let OwnedValue::Str(message) = &logs.row(row)?[2] {
            println!("{row}: {message}");
        }
    }
    Ok(())
}
```

This is [`examples/quickstart.rs`](examples/quickstart.rs); run it with `cargo run --release --example quickstart`.
The 1,000 rows above take about 25 KB on disk.

## Concepts

| Term | Meaning |
|---|---|
| **Store** | A folder: `manifest`, `heap.bin`, segment files `f<id>-<n>.seg`, index files `.idx`, `words.idx`, `lock`. With `layout: StoreLayout::Packed`: `manifest`, `heap.bin`, `segments.bin`, `indexes.bin`, `lock`, however many commits. |
| **Frame** | A named dataframe in a store (a table with a fixed schema). Many frames share the store's heap. |
| **Segment** | The rows of one frame written by one commit, stored column by column in compressed blocks. |
| **Heap** | Append-only list of the distinct multi-character words. A word's position is its ordinal. |
| **Dictionary** | In-memory map from a word to its ordinal, used by the writer. Limited to 64 MiB; rebuilt from the heap. |
| **Words** | The heap and the dictionary of an open store in memory (`Store::words()`): read without a lock, added to by one writer. |
| **Row** | A global number (0-based, across all segments of a frame, including uncommitted rows). |

Typical lifecycle of a folder: `create` → `create_frame` → many `push_row` and `commit_if_due` → `commit` → `seal`
at rotation. After that, open it read-only for as long as you keep the logs.

### How writing and reading work

- A **Store** is a folder for one day or period. It holds one or more **Frames** (tables with a fixed schema) that
  share one word heap, which is what makes it small.
- You **write** with one writer per folder: `push_row` into the frame, then `commit` (or `commit_if_due`). At rotation
  call `seal`. A sealed folder is immutable and is opened with `open_read_only`.
- Rows pushed since the last commit are **pending**. By default (`PendingMode::Mapped`) they live in memory-mapped files:
  they survive a crash or kill of the writer process (not a power loss), and the next `Store::open` continues with them.
- You **read** with any number of `open_read_only` stores at once, no lock. A read-only store of a folder that is still
  being written **follows the writer**: every read and query sees its pending rows and picks up its commits by itself
  (with `PendingMode::Mapped`; with `PendingMode::Memory` a reader sees only what was committed when it opened).
- Rows are numbered globally per frame, from 0. `search` gives row numbers; `row(n)` gives the values.
- **Reads take no lock** (0.4.0): a `row`, a `count` or a search never waits for a `push_row`, a commit or a seal, in
  the writer's process or another. `push_row` calls take turns among themselves.
- **Blocking or async, the same store.** `Store` blocks the thread on file I/O. `AsyncStore` returns futures for
  everything that touches a file; it needs no async runtime and works with any. The library starts no thread for a
  `Store`; an `AsyncStore` uses a small pool of blocking threads for its file calls.

## Schemas and columns

```rust
use adaptif_gatotkaca_logsquash::{Column, ColumnType, Schema};

let schema = Schema::new(vec![
    Column::new("ts", ColumnType::TimestampTz),             // text such as 2026-11-21T10:00:00+07:00
    Column::new("status", ColumnType::U16),
    Column::new("path", ColumnType::String).index_words(),
    Column::new("agent", ColumnType::String).index_equality(),
    Column::new("body", ColumnType::String).json_escapes(), // JSON text: splits escapes (\n, \", é) as units
])?;
```

| Option | Effect |
|---|---|
| `index_words()` | Word and phrase index on a string column. |
| `case_insensitive()` | Also a case-folded word index, for `word_ci`. |
| `index_equality()` | Equality index on the whole value. |
| `json_escapes()` | The column holds JSON text; escapes are split as units for better dedup. Still lossless. |
| `Column::text_format` | Text format of a date/time column: empty or `builtin:iso8601`, `builtin:rfc2822`, `builtin:clf`, `strftime:<pattern>`. |

Indexes are only written for flagged columns and only when `StoreOptions::indexing` is on. Range and sort work on every
fixed-size column without an index, using per-block min and max to skip blocks.

### Column types

| Rust `Value` | `ColumnType` | Notes |
|---|---|---|
| `I8/I16/I32/I64`, `U8/U16/U32/U64`, `F32/F64` | same names | Floats are stored bit-exact. |
| `Bool`, `Char` | `Bool`, `Char` | |
| `TimestampSec/Ms/Us/Ns(i64)` | same | UTC instants. |
| `Date`, `TimeOfDay` | `Date`, `TimeOfDay` | |
| `TimestampTz { millis, offset_minutes }` | `TimestampTz` | Keeps the original UTC offset. |
| `Str(&str)` | `String` | Deduplicated words. Add `json_escapes()` for JSON text. |
| `Blob(&[u8])` | `Blob` | Stored raw in the row heap; not word-indexed. |
| `Null` | any | Allowed in every column. |

`Str` is also accepted for date/time columns and parsed (see `Column::text_format`).

### Mapping common log shapes

- **JSON lines:** parse each line; one column per top-level key (nulls for absent keys); nested objects/arrays as `String`
  with `json_escapes()`. `logsquash-tests/examples/tune_corpus.rs` shows a loader with automatic schema inference.
- **nginx / Apache access:** `ts` as `TimestampTz` with `builtin:clf`, `status` `U16`, `bytes` `U64`, `method` and `path`
  `String`, `agent` `String`.
- **syslog / app text logs:** `ts` `TimestampMs`, `host` and `level` with `index_equality()`, `message` with
  `index_words().case_insensitive()`.
- **One wide frame** with a `kind` column is better than many frames when the sources are similar; separate frames are
  fine too (they still share the heap).

## Searching

```rust
let q = Query::new()
    .word(2, "timeout")                               // word in a string column
    .word_ci(2, "Upstream")                           // case-insensitive (needs case_insensitive())
    .phrase(2, "connection refused")                  // words next to each other, in order
    .equals(1, Value::Str("ERROR"))                   // equality, also on numbers, dates and null
    .range(0, Some(Value::Str("2026-11-21T00:00:00Z")), None); // text accepted for date/time columns

let n = frame.count(&q)?;                             // number of matches
for row in frame.search(&q)? { let row = row?; /* lazy row ids */ }
let page = frame.search_page(&q, &Page { order_by: None, offset: 100, limit: 50 })?; // page.total, page.rows
```

A page without `order_by` is a window of the matches in row order and costs memory for the page only. A page **with**
`order_by` reads the sort column of every segment that holds a match and keeps a row number and a key for every match in
memory (about 50 bytes each: 10 million matches take about 500 MB), whatever `offset` and `limit` are; only the rows up to the end
of the page are put in order. Ties come in row order and nulls last. For a long result, page without an order or narrow the
query first.

Filters are AND-combined; an empty query matches every row. Search works on symbols: a UUID or a long base64/hex run
is not a word. Find those with `equals`. Words are runs of letters and digits, so `connection_refused` is two words.
`Store::words_with_prefix(prefix, limit)` and `lookup_word` serve autocomplete from the sealed word table.

## Hydration

```rust
let row: Vec<OwnedValue> = frame.row(42)?;            // one row
let cell: OwnedValue = frame.value(42, 2)?;           // one cell
for r in frame.rows() { let r = r?; /* sequential scan, decodes block by block */ }

let mut buf = bytes::BytesMut::new();
frame.write_string(42, 2, &mut buf)?;                 // append the text to a reusable buffer; false if null
```

## Async

`AsyncStore` and `AsyncFrame` have the methods of `Store` and `Frame`; those that read or write a file are `async`.

```rust
// The blocking executor is the program's: the crate brings none and depends on no concrete pool. Give the store a
// handle of a `BlockingExecutor` (`adaptif-gatotkaca-threadpool-interface`); here `GkThreadPool` of
// `adaptif-gatotkaca-threadpool`, kept by the program and given as a clone.
let pool = GkThreadPool::builder().core_threads(2).max_threads(8).build()?;
let builder = AsyncStoreBuilder::new().thread_pool(pool.clone());
let store = builder.create(dir, StoreOptions::default()).await?;
let logs = store.create_frame("logs", schema).await?;
```
```rust
        // `push_row` is not async: it writes into the pending buffer and returns.
        logs.push_row(&[
            Value::TimestampMs(1_760_000_000_000 + i as i64 * 1000),
            Value::Str(if i % 10 == 0 { "ERROR" } else { "INFO" }),
            Value::Str(&message),
        ])?;
        // Await a commit to its end, not under a timeout or in a `select`: a commit dropped half way needs a reopen.
        store.commit_if_due().await?;
```
```rust
    let builder = AsyncStoreBuilder::new().thread_pool(pool);
    let store = builder.open_read_only(dir, StoreOptions::default()).await?;
    let logs = store.frame("logs").await?;
    let query = Query::new().equals(1, Value::Str("ERROR")).word_ci(2, "REFUSED");
    println!("{} matches", logs.count(&query).await?);
```

These lines are from [`examples/async_quickstart.rs`](examples/async_quickstart.rs)
(`cargo run --release --example async_quickstart`), which also pages, reads rows and walks a search cursor. A program
using `GkThreadPool` adds `adaptif-gatotkaca-threadpool = "0.5"` to its dependencies; an example without any extra crate
is `examples/common/executor.rs`.

- **No runtime is needed, and any works.** File calls run on the blocking executor the program supplies; the futures
  are `Send`. This crate depends on `adaptif-gatotkaca-threadpool-interface` alone and brings no executor of its own:
  a program adds a crate that implements its `BlockingExecutor` (for example `adaptif-gatotkaca-threadpool`) or
  implements the trait for its own runtime's blocking pool. A pool is a `StorePool`: a `BlockingExecutor` that is
  `Clone + Send + Sync + 'static` (nothing else to implement).
- **The pool belongs to the caller.** Give the store a **clone** of the handle and keep the owner: the pool then lives
  on for the rest of the program. Give the owner itself and the pool ends with the store (its drop shuts the pool down
  for every clone; a dataframe or cursor that outlived the store gets `Error::Io` ("task was cancelled") from its file
  calls, and a read-only reader that follows a writer gets "the store was dropped"). Keep the `AsyncStore` alive as
  long as you use its dataframes when the store owns the pool.
- **`push_row` is synchronous.** It touches no file of the store's file system. It can block for milliseconds when the
  mapped pending buffer needs a new chunk file; a program with many async producers uses
  [the ingest writer](#the-ingest-writer).
- **A call is CPU-bound between its awaits.** Compressing a commit and evaluating a query run on the task that awaits
  them; only the file calls go to the pool. Give a commit a task of its own, as a blocking program gives it a thread.
- **Share the pool with the rest of the program.** Give the store a handle through the builder
  (`AsyncStoreBuilder::new().thread_pool(pool.clone()).create(path, options)`, and `open`, `open_read_only`,
  `build_indexes`) or as the first argument of `AsyncStore::create(pool.clone(), path, options)` (and `open`,
  `open_read_only`, `build_indexes`). The store keeps the handle it is given; `store.get_threadpool()` returns it as
  the pool's own type (`&P`, so `is_my_pool()`, `stats()` and `shutdown_timeout()` are there when the pool has them).
  File calls wait in the pool's queue behind the program's own work, so size it for both. A thread that awaits a file
  call keeps a queue lane of the `GkThreadPool` until it ends (the pool's README says what that costs).
- **Do not drop a commit half way.** The future of `commit`, `commit_if_due`, `commit_if_full`, `seal` or
  `create_frame` that is dropped while it writes (a timeout, a `select`) leaves the store unable to commit: later
  commits, seals and `create_frame` fail with `Error::Corrupt` until the store is opened again, which finishes the commit. Rows stay
  readable and `push_row` goes on meanwhile, and with `PendingMode::Mapped` no row is lost. A file call the dropped
  future had handed to the pool still runs, and a reopen at once can race it: a known limit. Futures of reads can be
  dropped at any time.
- **An async scan is not bounded by `cache_bytes`**, nor by `store_bytes` or a `CacheBudget`. A query keeps every
  block it reads of one segment in memory while it evaluates that segment.
- A search is a cursor (`AsyncRowIds::next().await`), not an `Iterator`; so is `AsyncFrame::rows()`.
- No `spawn_blocking` is needed around `AsyncStore` calls: the file calls already run on the pool. A blocking `Store` in
  `spawn_blocking` is the alternative when the memory of an async scan matters.
- `AsyncFrame` is cheap to clone: keep the `AsyncStore` in your server state and clone the frame per request.

## File systems

`Store<F>` reads and writes the files of its folder through `F: FileSystem` (default `StdFs`, which is `std::fs`), and
`AsyncStore<F>` through `F: AsyncFileSystem` (`PoolFs<P>`, which runs the `std::fs` calls on the blocking executor `P`
that the caller supplies, when the store is made with a pool; `create_in` and the other `_in` constructors take any
`AsyncFileSystem`). Both traits have the same eight methods (`open`,
`read`, `rename`, `remove_file`, `create_dir_all`, `read_dir`, `stat`, `sync_dir`), and their files five
(`read_exact_at`, `write_all_at`, `stat`, `set_len`, `sync_all`); the async ones return futures. Pass your own with
`Store::create_in(fs, path, options)`, `open_in`, `open_read_only_in` or `build_indexes_in` (the same names on
`AsyncStore`, shown in [An async store over your own I/O](#an-async-store-over-your-own-io)):

```rust
let fs = CountingFs::default();
let store = Store::create_in(fs.clone(), path, StoreOptions::default())?;
```

The documentation of `FileSystem` has this example in full (a wrapper around `StdFs` that counts the files it opens).

- An implementation does I/O on **local paths**. It is not a virtual file system: the writer lock and everything
  memory-mapped (the pending buffer, uncompressed index files, the word table) are opened with `std` on the same
  paths, whatever is plugged in. Use it to count, trace, throttle or inject faults, or to do the I/O through another
  interface of the same machine.
- Reads and writes are positional, buffers are passed in and handed back owned, and a method may be called from any
  thread, also concurrently on one file. No method may panic.
- A type normally implements one of the two traits. One that implements both works with both stores, but its own
  callers have to name the trait in each call, because the method names are the same.

### An async store over your own I/O

`AsyncStore` needs no async runtime, and you choose how its file calls run:

- **Only the threads differ** (the calls stay `std::fs`, on your runtime's blocking pool): implement `BlockingExecutor`
  and give the store that pool, as in [Async](#async). You need no file system of your own.
- **The I/O itself differs** (a runtime's file API, `io_uring`, tracing, injected faults): implement `AsyncFileSystem`
  and `AsyncFileHandle`, and make the store with `AsyncStore::create_in`, `open_in` or `open_read_only_in`.

A complete implementation, which delegates to `std::fs`:

```rust
use adaptif_gatotkaca_logsquash::{
    AsyncFileHandle, AsyncFileSystem, AsyncStore, Column, ColumnType, Error, FileHandle, FileStat, FileSystem, FsBase, OpenMode,
    Query, Schema, StdFile, StdFs, StoreOptions, Value,
};
use std::ffi::OsString;
use std::io;
use std::path::Path;

/// Your file system. It is cloned freely, so a clone must be cheap and reach the same files: keep shared state (a
/// runtime handle, a ring, counters) behind an `Arc`.
#[derive(Clone)]
struct MyFs;

/// Its open files. Dropping one closes it.
struct MyFile(StdFile);

impl FsBase for MyFs {
    type File = MyFile;
}

// Each body hands the call to `std::fs` on the spot, which blocks the thread that polls the future. Put your own
// asynchronous I/O here.
impl AsyncFileSystem for MyFs {
    async fn open(&self, path: &Path, mode: OpenMode) -> io::Result<MyFile> {
        StdFs.open(path, mode).map(MyFile)
    }
    async fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        StdFs.read(path)
    }
    async fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        StdFs.rename(from, to)
    }
    async fn remove_file(&self, path: &Path) -> io::Result<()> {
        StdFs.remove_file(path)
    }
    async fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        StdFs.create_dir_all(path)
    }
    async fn read_dir(&self, dir: &Path) -> io::Result<Vec<OsString>> {
        StdFs.read_dir(dir)
    }
    async fn stat(&self, path: &Path) -> io::Result<Option<FileStat>> {
        StdFs.stat(path)
    }
    async fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        StdFs.sync_dir(dir)
    }
}

// Buffers come in owned and go back owned, so they can be moved to another thread or to the kernel.
impl AsyncFileHandle for MyFile {
    async fn read_exact_at(&self, buf: Vec<u8>, offset: u64) -> io::Result<Vec<u8>> {
        self.0.read_exact_at(buf, offset)
    }
    async fn write_all_at(&self, data: Vec<u8>, offset: u64) -> io::Result<Vec<u8>> {
        self.0.write_all_at(data, offset)
    }
    async fn stat(&self) -> io::Result<FileStat> {
        self.0.stat()
    }
    async fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }
    async fn sync_all(&self) -> io::Result<()> {
        self.0.sync_all()
    }
}

/// From here on it is an ordinary `AsyncStore`, of the type `AsyncStore<MyFs>`.
async fn run(path: &Path) -> Result<(), Error> {
    let store = AsyncStore::create_in(MyFs, path, StoreOptions::default()).await?;
    let schema = Schema::new(vec![Column::new("line", ColumnType::String).index_words()])?;
    let logs = store.create_frame("logs", schema).await?;
    logs.push_row(&[Value::Str("connection refused")])?;
    store.commit().await?;
    assert_eq!(logs.count(&Query::new().word(0, "refused")).await?, 1);
    Ok(())
}
```

Run `run(path)` on your runtime. What an implementation must do:

| Method | Required behaviour |
|---|---|
| `open` | `OpenMode::Read`: the file must exist. `Write`: create if missing, keep the content. `Create`: create or truncate. `CreateNew`: fail with `AlreadyExists` if it exists. All but `Read` are for reading and writing. |
| `read_exact_at` | Fill the whole buffer, or fail with `UnexpectedEof`. |
| `write_all_at` | Write all of the data, extending the file if needed, and return the buffer. |
| `rename` | Replace the target atomically. Commits depend on it. |
| `remove_file` | Fail with `NotFound` if there is no file. |
| `create_dir_all` | Succeed if the directory exists. |
| `read_dir` | The names of the entries, not their paths. |
| `stat` of a path | `Ok(None)` if nothing is there. |
| `FileStat::id` | `(device, inode)` on Unix, `(0, 0)` elsewhere: the store uses it to notice a replaced file. |
| `sync_all`, `sync_dir` | Return only when the data is durable. `sync_dir` does nothing where a directory cannot be synced. |

- A method may be called from any thread, also concurrently on one file, so there is no shared cursor. No method may
  panic.
- The futures of the store are `Send` when yours are. The traits do not require it, so a single-threaded runtime can be
  used.
- `push_row` does not go through your file system, and neither do the writer lock and the memory-mapped files: see
  below for local paths.

## The ingest writer

`push_row` runs on the calling thread, and callers take turns. When many threads or tasks produce rows,
`Frame::ingest` (or `AsyncFrame::ingest`) starts one thread of the library that pushes for them:

```rust
let writer = logs.ingest(IngestOptions::default())?;
let mut producers = Vec::new();
for producer in 0..2 {
    let mut sender = writer.sender()?; // one per producing thread
    producers.push(std::thread::spawn(move || {
        for n in 0..100 {
            sender.send(vec![OwnedValue::TimestampMs(n), OwnedValue::Str(format!("producer {producer} line {n}"))])?;
        }
        Ok::<(), Error>(())
    }));
}
store.commit_if_due()?; // commits stay yours: call this regularly while rows come in
for producer in producers {
    producer.join().unwrap()?;
}
assert_eq!(writer.close()?, 200); // every row is pushed; an error of a row would be returned here
store.commit()?;
```

- `send` returns before the row is stored. **A row on its way is in the memory of the process and is lost if the
  process ends**; it is as safe as a pushed row once `flush` has returned.
- `flush` waits until every row sent before it is pushed and returns the number of rows pushed so far, or the first
  error since the last flush (a row with the wrong type, a full dictionary); the failed row is dropped and counted in
  `failed()`. `close` flushes and stops the thread. Both block the calling thread.
- **It does not commit.** Keep calling `commit_if_due`, as with `push_row`.
- `IngestOptions { bounded: true }` makes a sender wait while it has 4,096 rows on the way; unbounded (the default) a
  sender never waits and the rows on the way take memory.
- The rows of one sender are stored in the order sent; rows of different senders interleave. After a seal, a close or
  the drop of the store, `send` fails with `Error::ReadOnly`. Close the writer before you seal.
- A row that fails (wrong type or column count, a full dictionary) does not come back from `send`. Call `flush` or
  `close` to learn of it: dropping the writer discards the error. You are not told which row failed; a producer that
  must retry a row in the next folder (on `DictionaryFull`/`HeapFull`) calls `push_row` itself, which returns the error
  of its row.
- From async code, call `flush` and `close` in `spawn_blocking`.

## Write options

```rust
let options = StoreOptions {
    row_heap_block_bytes: 4 << 20, // 24.0% instead of 25.5%, random row 1.9 ms instead of 0.85 ms
    indexing: false,               // write fast now, call Store::build_indexes(path, options) later
    ..StoreOptions::default()
};
```

| Option | Default | Meaning |
|---|---|---|
| `zstd_level` | 19 | Level of every block. 22 gains nothing measurable. |
| `segment_rows` | 100,000 | Rows at which `commit_if_full` and `commit_if_due` commit. |
| `block_rows` | 4,096 | Rows per column block. |
| `row_heap_block_bytes` | 1 MiB | Larger blocks are smaller on disk and slower for a random row. |
| `heap_block_bytes` | 1 MiB | Size of a heap block. |
| `dictionary_bytes` | 64 MiB | Dictionary limit; `Error::DictionaryFull` or `HeapFull` means: seal and start a new folder. |
| `dedup_entries` | 4,000,000 | Whole-string dedup map of the buffer, reset on commit. |
| `cache_bytes` | 32 MiB | Decoded blocks each segment reader keeps. |
| `cache` | all blocks, 256 MiB a store, indexes at open | `CacheOptions`: which blocks are kept (`column_blocks`, `row_heap_blocks`), a limit for the whole store (`store_bytes`, 256 MiB since 0.10.0; `None` for no limit), and index files loaded at open or on demand (`indexes`). `CacheOptions::small()` is indexes on demand and 64 MiB for the store. Past a limit, the segment read longest ago loses what it keeps. Results never depend on it; `Store::cached_bytes()` tells what is held. |
| `cache_budget` | `None` | A `CacheBudget` shared with other stores: clones of one budget, given to several stores, bound what they keep together (see [Many stores in one process](#many-stores-in-one-process)). |
| `layout` | `Files` | `StoreLayout::Packed` keeps all segments in `segments.bin` and all indexes and the word table in `indexes.bin`: five files in the folder in place of two per dataframe and commit. Chosen when the folder is created; an open reads it from the folder (`Store::layout()`). The same data, sizes, speed and results. |
| `indexing` | true | Write index files on commit. |
| `compress_indexes` | true | zstd-compress index files; off means memory-mapped. |
| `tokenizer` | see docs | Thresholds of inline-run detection. |
| `pending` | `Mapped` | Where pending rows live: mapped files (survive a process crash, visible to readers) or `Memory`. |
| `pending_dir` | the store folder | Directory of the mapped pending files, for example `/dev/shm` (lost on reboot). |
| `pending_chunk_min_bytes` | 1 MiB | First chunk file of each mapped region; later chunks double. |
| `pending_chunk_max_bytes` | 64 MiB | Largest chunk file (single larger entries get their own). |
| `commit_policy` | 256 MiB, no age | `max_bytes` and `max_age` for `commit_if_due`. |

A store keeps at most 64 segment files open (least recently used first out; a closed file is reopened on its next
read). Change it on an open store with `store.set_max_open_segments(n)`; `store.open_segment_files()` reports how many
are open. It is a `Store` method rather than a `StoreOptions` field so that 0.1.x stays compatible with code that
builds `StoreOptions` with every field listed.

### Choosing options

| Goal | Setting |
|---|---|
| Smallest files | `row_heap_block_bytes: 4 << 20` (24.0% vs 25.5% of raw; random row read 1.9 ms vs 0.85 ms) |
| Fastest random row reads | `row_heap_block_bytes: 64 << 10` (28.3% of raw, 0.36 ms) |
| Fast ingest | `indexing: false`, `zstd_level: 3..9` (larger files), build indexes afterwards |
| Few files in the folder | `layout: StoreLayout::Packed` at `create`: `manifest`, `lock`, `heap.bin`, `segments.bin`, `indexes.bin` however many commits (same data, speed and results; needs 0.5.0 or later to open; no conversion from or to the other layout; pending files are apart, see `pending_dir`) |
| Less memory per reader | `cache: CacheOptions::small()` (index files loaded when a query needs them, 64 MiB of blocks and indexes for the whole store; a reader of 200 segments took 71 MiB in place of 517 MiB); or lower `cache_bytes` (32 MiB per segment by default) |
| Many stores, one limit | `cache_budget: Some(budget.clone())` in each, from one `CacheBudget::new(bytes)` ([Many stores in one process](#many-stores-in-one-process)) |
| A reader that reads more than 256 MiB of blocks at random | `cache: CacheOptions { store_bytes: None, ..CacheOptions::default() }` (no limit for the store, as before 0.10.0), or a larger `store_bytes`: every read that misses costs a block decode, about 1 ms |
| A reader that opens fast | `cache: CacheOptions { indexes: IndexCache::OnDemand, ..CacheOptions::default() }` (the open reads no index file; a damaged one fails the query that needs it, not the open) |
| Index files read with mmap | `compress_indexes: false` (bigger index files, no decompress on open) |
| Pending rows off the disk | `pending_dir: Some("/dev/shm/logs".into())` (no disk writeback; pending rows lost on reboot; a copy of a folder does not take its original's pending rows) |
| 0.1 behaviour, fastest push | `pending: PendingMode::Memory` (pending rows lost on exit; readers see commits only) |
| Commit by age or size | `commit_policy: CommitPolicy { max_bytes, max_age: Some(Duration::from_secs(600)) }` |
| Searches that log text from other people cannot steer | `text_match: TextMatch::HashAndBytes` (an `equals` on a text and a `word_ci` check the text of what the index finds by hash; `word_ci` about 55 times and `equals` 6 times as slow) |
| Many producing threads or tasks | `frame.ingest(IngestOptions::default())`, one `sender()` per producer |
| The pool of file calls shared with the rest of the program, or sized by you | `AsyncStoreBuilder::new().thread_pool(pool.clone()).open(..)` or `AsyncStore::open(pool.clone(), ..)` (the pool is always supplied; keep the owner and give a clone to share it) |

Leave `block_rows`, `segment_rows`, `zstd_level 19` and the tokenizer thresholds alone: sweeps on 775 MB of real logs
showed no useful gain. Details: DESIGN.md section 13.

## Feature flags

| Feature | Default | Effect |
|---|---|---|
| `mmap` | on | Memory-map uncompressed index files and the pending buffer. Without it index files are read into memory and pending rows stay in memory (`PendingMode::Memory`). |
| (none) | | `AsyncStore`, the file system traits and the ingest writer are always built: they need no feature and no async runtime. |

## Recipes

The async program is in [Async](#async) (and `examples/async_quickstart.rs`), the ingest writer for many producers in
[The ingest writer](#the-ingest-writer), and the file system wrapper in [File systems](#file-systems).

### Write logs, rotating daily

```rust
use adaptif_gatotkaca_logsquash::{Column, ColumnType, Error, Schema, Store, StoreOptions, Value};

let schema = Schema::new(vec![
    Column::new("ts", ColumnType::TimestampMs),
    Column::new("level", ColumnType::String).index_equality(),
    Column::new("line", ColumnType::String).index_words().case_insensitive(),
])?;
let store = Store::create(root.join("2026-11-21"), StoreOptions::default())?;
let logs = store.create_frame("logs", schema.clone())?;

let store = std::sync::Arc::new(store);
let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
// Commits run here, so the push loop never waits for one.
let committer = {
    let (store, stop) = (store.clone(), stop.clone());
    std::thread::spawn(move || -> Result<(), Error> {
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            store.commit_if_due()?;
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        Ok(())
    })
};
for (ts, level, line) in incoming {
    match logs.push_row(&[Value::TimestampMs(ts), Value::Str(&level), Value::Str(&line)]) {
        Ok(_) => {}
        Err(Error::DictionaryFull | Error::HeapFull) => { /* seal, open the next folder, retry the row */ }
        Err(e) => return Err(e.into()),
    }
}
stop.store(true, std::sync::atomic::Ordering::Relaxed);
committer.join().unwrap()?;
store.commit()?;
store.seal()?; // at midnight
```

Single-threaded code can call `store.commit_if_due()?` in the loop instead; the loop then waits while a commit writes.

To reopen a folder for more writing (same day, after a restart or a crash): `Store::open(path, options)`, then
`store.frame("logs")`. The dictionary is rebuilt from the heap, and pending rows left by the previous process are
recovered (`store.recovery().pending_rows`). Open with the same `pending` mode and `pending_dir`: different ones
commit the pending rows and switch.

### Serve a viewer (read-only)

Open once, keep the `Arc<Store>` in your server state, clone the `Arc<Frame>` per request.

```rust
let store = Store::open_read_only(path, StoreOptions::default())?;
let logs = store.frame("logs")?;

// Search page: newest first, 50 per page, with the total for a pager.
let q = Query::new().equals(1, Value::Str("ERROR")).word_ci(2, "timeout");
let page = logs.search_page(&q, &Page { order_by: Some(OrderBy { column: 0, descending: true }), offset: 0, limit: 50 })?;
for n in &page.rows { let row = logs.row(*n)?; /* render */ }
// page.total is the number of matches in all.
```

- Calls are blocking and CPU/IO bound: from an async server run them in `spawn_blocking`, or use `AsyncStore`
  ([Async](#async)).
- Live view while the writer runs: keep the read-only store open. Each `search`, `count`, `search_page`, `row` and `len`
  sees the writer's latest pending rows and commits; a running search and a page keep the snapshot they started with,
  and row numbers never change. Call `store.frame(name)` again to find dataframes created after you opened the store.
- `Frame::row` costs about 1 ms cold (one 1 MiB row-heap block decompress), much less when the block is cached.
  Fetch only the rows of the page you show.
- `Frame::count(&q)` is cheaper than iterating `search`.
- Autocomplete: `store.words_with_prefix("tim", 10)?` (needs a sealed store).
- Stream a long text without allocating each time: reuse a `bytes::BytesMut` with `frame.write_string(row, col, &mut buf)`.
- Time ranges: `Query::range(col, Some(Value::Str("2026-11-21T00:00:00Z")), Some(Value::Str("2026-11-21T01:00:00Z")))`.
  Text is parsed with the column's `text_format`; set `column.text_format = "builtin:clf".into()` for nginx time stamps or
  `"strftime:%d/%b/%Y:%H:%M:%S %z"` for a custom pattern.

### Many stores in one process

A process that keeps a store per day (or per tenant) gives all of them one budget for their caches. Each store keeps
what it reads, and when the budget is full the segment that was read longest ago, of whichever store, loses what it
keeps. However many stores are open, their caches take at most the budget.

```rust
use adaptif_gatotkaca_logsquash::{CacheBudget, CacheOptions, IndexCache, Store, StoreOptions};

let budget = CacheBudget::new(128 << 20); // 128 MiB for every store together
let options = StoreOptions {
    cache: CacheOptions { indexes: IndexCache::OnDemand, ..CacheOptions::default() },
    cache_budget: Some(budget.clone()),
    ..StoreOptions::default()
};
let today = Store::open(root.join("2026-12-26"), options.clone())?;
let yesterday = Store::open_read_only(root.join("2026-12-25"), options.clone())?;
// budget.cached_bytes() is what the two keep now; store.cached_bytes() what one of them keeps.
```

- The budget counts decoded blocks and indexes loaded on demand (`IndexCache::OnDemand`). With the default
  `IndexCache::AtOpen` a store holds every compressed index file decompressed from its open on, outside every limit:
  use `OnDemand` where memory matters.
- Not counted, and held for as long as a store is open: its words (about 50 bytes a word), its open files (at most
  `max_open_segments`, 64) and, while it is written, its pending rows. Close stores you no longer read to give those
  back; the budget makes closing them for their caches unnecessary.
- Each store still obeys `cache_bytes` (a segment) and `cache.store_bytes` (the store); a segment keeps at most the
  budget.
- A budget smaller than what is read at random makes reads slow, as any cache that is too small: each miss
  decompresses a block (`logsquash-tests/examples/cache_budget.rs` measures it).
- The same budget works for `AsyncStore` (it is part of `StoreOptions`). The cache has no lock: readers of one store
  never wait for readers or a commit of another.

### Indexes later

Write fast with `indexing: false`, then build indexes in the background:

```rust
let options = StoreOptions { indexing: false, ..StoreOptions::default() };
// ... write, commit, seal ...
let report = Store::build_indexes(path, StoreOptions::default())?; // needs the writer lock: not while a writer is open
```

Stores that were already open do not see the new indexes: reopen them.

### Check a folder

`Store::open_read_only(path, opts)?.verify()?` re-reads every block and checks the checksums. `disk_bytes()` is the
folder size.

## Benchmarks

All figures in this section were measured on 0.2.x and earlier. 0.4.0 does not change what is written to disk, so the
sizes hold; its speed was not measured again for the release, beyond what is listed at the end of this section.

Real data: 831,523 rows from 775.5 MB of Claude Code transcripts (JSON lines), all indexes on, zstd level 19.
Every row was read back and compared with the original: 0 mismatches.

| Configuration | Size of raw | Random row read | Sequential read |
|---|---|---|---|
| 64 KiB row-heap blocks (old default) | 28.28% | 0.36 ms | 162,000 rows/s |
| **1 MiB row-heap blocks (default)** | **25.48%** | 0.85 ms | 170,000 rows/s |
| 4 MiB row-heap blocks | 24.00% | 1.9 ms | 172,000 rows/s |

On disk at the default: segments 172.2 MB, indexes 24.1 MB, heap 0.7 MB. Without inline-run detection the same corpus is
38.0% (base64 decoding alone brings it from 38.0% to 34.9%).

Queries on the whole corpus, indexed versus a scan of the same data without indexes:

| Query | Indexed | Scan |
|---|---|---|
| word `error` in `text` | 0.1 ms | 733 ms |
| case-insensitive word | 0.1 ms | 1.6 s |
| word in `data` matching 654,821 rows | 3.3 ms | 1.1 s |
| `type = assistant` | 0.3 ms | 91 ms |
| `type` + `subtype` + word `error` | 0.6 ms | 684 ms |
| phrase `let me` | 75 ms | 730 ms |
| page of 50 sorted rows out of 77,406 matches | 14 ms | |
| time range, 1,247 matches | 0.1 ms | 0.1 ms |
| prefix suggestions | 0.6 ms | |

Opening a store read-only takes 80–90 ms on the whole corpus. A single-character word such as `:` cannot use an
index usefully and takes about 0.7 s.

Micro-benchmarks (`just bench`, which is `cargo bench -p logsquash-tests --features bench-heavy --bench store`, synthetic rows, warm cache, Apple Silicon; relative numbers; measured
on 0.1 and unchanged in this table since; the same suite on 0.2.2 and 0.4.0 on Linux is in [DESIGN.md](DESIGN.md),
section 16.13):

| Operation | Time |
|---|---|
| tokenize 1,000 JSON strings | 0.98 ms (116 MiB/s) |
| `push_row` × 1,000 in memory | 2.0 ms |
| commit 20,000 rows with indexes | 73 ms |
| `build_indexes`, 4 segments of 5,000 rows | 75 ms |
| `open_read_only` (100,000 rows) | 3.6 ms |
| indexed word search | about 70 µs |
| indexed equality | about 160 µs |
| page of 50 sorted by id | 0.78 ms |

What was measured for 0.4.0 (each once, on Apple Silicon; details in [DESIGN.md](DESIGN.md), section 16.13):

- The words in memory take 50 bytes per word instead of 65 at 1,000,000 words, and 58 instead of 52 at 1,500,000
  (just after the structure doubled). Adding a new word takes about twice as long (100 to 140 ns instead of 49 ns).
- A cold read through `AsyncStore` takes 0.96 to 1.13 times as long as through `Store` with the default 1 MiB
  row-heap blocks, and up to 1.28 times with 64 KiB blocks (`cargo run --release -p logsquash-tests --example async_vs_sync`).
- One quick, noisy criterion run during development showed `push_row` 5 to 21% faster and two searches (phrase,
  equality) 2 to 16% slower than 0.2.2. The full run below does not confirm the slower searches.

**0.10.0 against 0.9.0** (Linux x86_64, AMD Ryzen 5 7520U, 2026-12-26; the machine ran other work, so the figures
are instructions, CPU time and memory, not wall-clock time; `DESIGN.md` decisions 215, 216 and 218). A commit of
50,000 rows of 3 KB (`just bench-commit`):

| `zstd_level` | | instructions | CPU time | peak of the Rust allocator | peak of anonymous memory | bytes on disk |
|---|---|---|---|---|---|---|
| 3 | 0.9.0 | 11.38 x 10^9 | 3.91 s | +342.5 MiB | +308 MiB | 59,675,210 |
| 3 | 0.10.0 | 11.12 x 10^9 | 2.64 s | +53.2 MiB | +40 MiB | 59,675,210 |
| 19 | 0.9.0 | 153.5 x 10^9 | 39.7 s | +333.5 MiB | +304 MiB | 51,591,257 |
| 19 | 0.10.0 | 148.1 x 10^9 | 35.3 s | +44.2 MiB | +80 MiB | 50,425,149 |

What is left is the segment file, which a commit holds whole while it writes it (48 MB here: the text is random
words). The first search of pending rows, which builds their index: +291.4 MiB to +41.8 MiB. The peak resident set of
`logsquash-tests/examples/commit_memory.rs`: 190.6 MB to 62.5 MB. A row read is 12,812 instructions before and 12,846 after; a sorted
page and the scans have fewer.

A row read of eight stores of 200,000 rows, opened together (`just bench-cache`; 278 MiB when every block is kept;
nine reads of ten in the last tenth of each store; the third pass):

| Limit | instructions a read | CPU time a read | blocks kept | anonymous memory |
|---|---|---|---|---|
| none (`store_bytes: None`, the default of 0.9.0) | 13,234 | 2.51 us | 278 MiB | 414 MiB |
| the default (256 MiB a store) | 13,201 | 2.52 us | 278 MiB | 414 MiB |
| one `CacheBudget` of 320 MiB | 12,662 | 2.38 us | 278 MiB | 414 MiB |
| one `CacheBudget` of 128 MiB | 558,139 | 52.2 us | 127 MiB | 278 MiB |

A limit that holds what is read costs nothing; one that does not costs a block decode for each read that misses, as any
cache that is too small. Of the 278 MiB under the budget of 128 MiB, 133 MiB are the index files held from the open on
(`IndexCache::AtOpen`, the default) and the words: `IndexCache::OnDemand` puts the indexes under the limit.

**0.5.0 against 0.4.0** (Linux x86_64, AMD Ryzen 5 7520U, 2026-12-03; the full table and the method are in
[DESIGN.md](DESIGN.md), section 16.13), time of 0.5.0 over 0.4.0: indexed word and equality searches 0.10 to 0.14
(a word in 100,000 rows: 97 to 10.5 us), phrase and single-character scans 0.19 to 0.24 (59 to 12 ms), a sorted page
of 50 results 0.32 to 0.40, a single row read 0.76 (2.4 to 1.8 us), a commit at `zstd_level: 3` 0.87; writing rows is
unchanged. The files are the same, so the sizes below hold. With `cache: CacheOptions::small()` a reader of 2,000,000
rows in 200 segments took 71 MiB of memory in place of 517 MiB.

Measured on Linux x86_64 (AMD Ryzen 5 7520U, 2026-12-03), 0.4.0 against 0.2.2, the two versions interleaved (two
rounds of the criterion suite, three runs of the others; every figure is in [DESIGN.md](DESIGN.md), section 16.13):

- The criterion suite: 16 of 19 benchmarks faster in both rounds. Slower: `open_read_only` by 6%, `push_row` into a
  store with the memory pending buffer by 2 to 4%, and the search that combines a word, an equality and a range by 2
  to 3%. The other searches are 1 to 49% faster (equality 25 to 26%), hydration 17 to 18%.
- The peak memory of a commit of 100,000 rows is the same: a peak resident set of 192,348 KiB against 194,856 KiB
  (medians of three). *0.10.0 brought it to 62.5 MB on another machine, where 0.9.0 took 190 MB (below).*
- Reads beside a writer that pushes 20,000 rows per second (`logsquash-tests/examples/contention.rs`, one row per read): 1.37 times
  as many with 1 reader, 3.95 times as many with 8, where 0.2.2 reads fewer with 8 readers than with 4.

Tuning experiments that did not help (zstd level 22, a trained zstd dictionary, other block and segment sizes, other
entropy thresholds) are in [DESIGN.md](DESIGN.md), section 13. Reproduce with
`cargo run --release -p logsquash-tests --example tune_corpus -- <dir of .jsonl> 1 <work folder> -` (see the example's header for settings).

## Limits and semantics

- One writer per folder. A second writer, in this process or another, fails with `Error::Locked`. On Unix the lock is
  a POSIX record lock on one byte of the `lock` file, taken the way SQLite locks a database for writing (0.4.0); on
  Windows it is `LockFileEx` on the whole file. Writers of 0.2.2 and of 0.4.0 exclude each other. Versions up to 0.2.1
  used `flock`, which does not see either: stop those writers before upgrading. A `Frame` whose `Store` was dropped
  can no longer write (`Error::ReadOnly`), and a `Frame` of a read-only store that follows a writer, or of an `AsyncStore`,
  can no longer read (`Error::Io`, "the store was dropped"): keep the store as long as you use its dataframes.
- `seal` does not make `push_row` wait (0.4.0): from the moment a seal starts, pushes fail with `Error::ReadOnly`. If
  the seal fails, the store is writable again and no row is lost. Stop your producers before you seal, or treat
  `ReadOnly` during a seal as "this row goes to the next folder".
- Local file systems only (or tmpfs): not NFS or other network file systems, for the folder and the `pending_dir`.
- **A value takes at most 64 MiB** (a string as it is stored, or a blob): `push_row` fails with `Error::ValueOutOfRange` for a
  bigger one and stores nothing, and a block target size (`row_heap_block_bytes`, the heap block size) above 64 MiB is cut
  to it. A reader refuses (`Error::Corrupt`) a row-heap block of more than 128 MiB or whose size disagrees with the
  segment's block table, and an index of more than 1 GiB, before it allocates anything: a damaged or crafted file cannot
  make it reserve 4 GiB. Folders written before this with a value or a block target above the limit cannot be read; none of
  the defaults comes near it.
- The dictionary is bounded (64 MiB, about 2 million words). When full, `push_row` fails with `Error::DictionaryFull`
  and no row is half-written: seal this folder and create a new one.
- A range on a `TimestampTz` column is by instant: a row at an end of the range is in it whatever its offset. `equals`
  on such a column compares the instant and the offset; `range(c, Some(t), Some(t))` finds an instant at any offset.
- A range on a float column follows IEEE 754 total order (`f64::total_cmp`), the order floats are stored and sorted
  in, not IEEE `<=`: `-0.0` is below `0.0` (a `min` of `0.0` leaves it out; give `-0.0`), and NaNs lie beyond the
  infinities (a range from `-inf` to `+inf` holds none; an unbounded side holds them).
- Search is on symbols, not substrings. Use `word`, `phrase` and `equals`; there is no substring or regex search.
- A long id, hash or number that the tokenizer stores inline (a high-entropy run of letters and digits, a hex run of 16
  or more digits) is one word, whole: `word`, `word_ci` and `phrase` find it by scanning the rows, as it is in no
  index; a part of it is not a word. UUIDs and base64 with `+`, `/`, `-`, `_` or `=` are not words: use `equals`.
  Open readers with the writer's `tokenizer` options (`DESIGN.md` 6.5).
- Index files are not noticed by stores that are already open; reopen after `build_indexes`.
- Open segment files are bounded per store (64 by default, see `Store::set_max_open_segments`), so a long-lived store
  that commits often does not run out of file descriptors. Segment files must stay in place while a store uses them:
  a reader whose file was closed and then deleted or replaced gets `Error::Io` on its next read.
- The format is versioned; a folder written with another format or splitter version fails with
  `Error::UnsupportedVersion`. 0.2 reads 0.1 folders and upgrades them at the first writable open; 0.1 cannot read
  a folder written by 0.2. 0.4.0 writes the same formats as 0.2: folders of 0.2.x open as they are. There is no 0.3.0.
- A packed folder (`StoreLayout::Packed`, 0.5.0) has manifest format 3: it needs 0.5.0 or later, and 0.4.0 and older
  refuse it with `Error::UnsupportedVersion`. A folder of separate files is written as before and stays readable by
  0.2 to 0.4. There is no conversion between the two layouts: to change, write the rows into a new folder. A commit
  that fails in a packed folder can leave bytes at the end of `segments.bin` and `indexes.bin`; they are not part of
  the store, the next commit writes over them, and the files are never truncated (`disk_bytes` counts them). The
  files of pending rows are apart from the five: give a `pending_dir`, or use `PendingMode::Memory`, to keep them
  out of the folder while it is written (a sealed folder has none).
- Pending rows (`PendingMode::Mapped`) survive a crash of the writer process, not a power loss or kernel crash. A read-only
  store follows a writer only in that mode; with `PendingMode::Memory` it sees what was committed when it was opened.
  After a power loss the next `Store::open` checks the pending files against checksums kept beside their lengths:
  rows whose bytes did not reach the disk are given up and reported (`recovery().pending_files_missing`), not read as
  something else, and the rows that are kept are the first ones of each dataframe, under their own numbers. The report
  is set for every loss the open can see; rows whose counters came back older, with nothing after them in the files
  that tells (the one last row, a row of zeros, rows in a file that never reached the directory), are lost without it; a store that only reads returns `Error::Corrupt` for them. Pending files written by 0.8.1 or older
  have no checksums and are taken as they are until their next commit.
- The pending files of this version (those with checksums) are refused by 0.8.1 and older with
  `Error::UnsupportedVersion`: an older writer would add rows without the checksums. So a folder that is not sealed
  and was opened for writing by this version is opened by this version or a later one (writers and readers that follow
  it). A sealed folder, and one written with `PendingMode::Memory`, has no pending files and opens with any version.
- Opening a store with another `pending` mode or `pending_dir` than it was written with commits its pending rows (one
  small segment) and switches. A copy of a folder (or a restored backup) that shares a `pending_dir` with its original
  does not take the original's pending rows: it opens with none (`recovery().pending_files_missing`). A read-only
  store of such a copy shows the committed rows of the copy, and follows the copy once it has a writer of its own (the
  pending files of this version say whose they are; those of 0.8.1 and older do not, and a reader of a copy shows the
  original's pending rows until the original commits with this version).
- A panic inside the crate while it holds a lock or runs a commit (a bug) turns later calls into `Error::Corrupt`
  errors, not panics: open the store again. The same happens to commits after the future of an async commit or seal
  was dropped while it wrote (see [Async](#async)); reads and `push_row` go on.
- A `heap.bin` that is shorter than the manifest says, or that holds a word twice, fails to open with
  `Error::Corrupt` (0.4.0; the crate never wrote either).
- Threads: a blocking `Store` starts none. An `AsyncStore` runs its file calls on the blocking executor that you
  supply, whose threads are its own; each `IngestWriter` has one thread (`logsquash-ingest`). No thread commits: that
  stays with `commit_if_due`.
- Text types are validated: out-of-range numbers, bad dates and over-precise times are errors.

## Compatibility of stores

What a version does with a folder that another version wrote. A folder is *sealed* after `seal`; one that is not has
pending files when it was written with `PendingMode::Mapped`, the default.

| Folder written by | Opened by | Result |
|---|---|---|
| 0.11.0 | 0.12.0 | Reads and writes it, sealed or not, pending rows included. |
| 0.12.0 | 0.11.0 | The same: rolling back from 0.12.0 needs nothing. |
| 0.10.0 | 0.11.0 | Reads and writes it, sealed or not, pending rows included. |
| 0.11.0 | 0.10.0 | The same: rolling back from 0.11.0 needs nothing. |
| 0.9.0 | 0.10.0 | Reads and writes it, sealed or not, pending rows included. |
| 0.10.0 | 0.9.0 | The same: rolling back from 0.10.0 needs nothing. |
| 0.9.0 to 0.12.0 | 0.8.1 or older | Sealed, or written with `PendingMode::Memory`: opens, as far as its layout allows (below). Otherwise `Error::UnsupportedVersion`, for readers and writers. |
| 0.5.0 or later, `StoreLayout::Packed` | 0.4.0 or older | `Error::UnsupportedVersion`. |
| 0.2 or later, separate files | 0.2 or later | Opens, apart from the pending files of 0.9.0 and later (above). |
| 0.1 | 0.2 or later | Opens; upgraded at the first writable open, after which 0.1 cannot read it. |

The two rows between 0.9.0 and 0.10.0 are checked by `just compat-09`, in both layouts, with a sealed folder and with
one that has pending rows, which the other version resumes, commits and hands back. 0.11.0 changed only the API and
dependencies, nothing on disk (`DESIGN.md` decision 220), so its two rows follow from those: a folder of 0.10.0 opens
and continues in 0.11.0 as it did in 0.10.0. 0.12.0 changed no format either (decision 229). `just compat-09` was last
run on Linux x86_64 on 2026-12-31; no other platform was run. A compressed index file of more than 1 MiB written at `zstd_level` 10 or
higher has other bytes in 0.10.0, and 0.9.0 reads it (the check writes such files). The other rows are what each
release states in [CHANGELOG.md](CHANGELOG.md); `just compat-09` does not check them. Details are in
[Limits and semantics](#limits-and-semantics).

To check a folder of your own with this version, run `just compat-check <dir>` on a copy of it: it opens the copy
read-only, verifies it and reads every row.

## Upgrading from 0.11.0

Nothing changes on disk. Two things can stop a build: the minimum Rust is 1.89, and the feature `json` is gone (it had no
effect on the API: remove it from your `features` list).

## Upgrading from 0.10.0

Folders need nothing: nothing on disk changed ([Compatibility of stores](#compatibility-of-stores)). The change is the
blocking executor of `AsyncStore` (`DESIGN.md` decision 220):

- **`adaptif-gatotkaca-threadpool` is no longer a dependency of this crate.** The crate depends on
  `adaptif-gatotkaca-threadpool-interface` 0.1.0 alone and re-exports its `BlockingExecutor`. Add a crate that
  implements it (for example `adaptif-gatotkaca-threadpool` 0.5.0) or an adapter over your runtime's blocking pool, and
  give the store a pool handle ([Async](#async)).
- **A pool is always supplied.** `AsyncStoreBuilder::new().thread_pool(pool)` replaces
  `AsyncStore::builder().thread_pool(pool)`; `AsyncStore::create(pool, path, options)` (and `open`, `open_read_only`,
  `build_indexes`) take the pool first. A store can no longer make a pool of its own.
- **Type names:** `AsyncStore<F>` has no pool type parameter (`AsyncStore<PoolFs<P>>` carries it), and `AsyncStore`,
  `AsyncFrame`, `AsyncRowIds`, `AsyncFrameRows`, `PoolFs` and `PoolFile` have no default type parameter.
  `AsyncStore::get_threadpool()` is on `AsyncStore<PoolFs<P>>` and returns `&P`.
- **Ownership:** give a **clone** and keep the owner to share the pool with the rest of the program; give the owner
  and the pool ends with the store.

## Upgrading from 0.9.0

Folders need nothing ([Compatibility of stores](#compatibility-of-stores)). Two things differ in behaviour:

- **A store's cache has a limit by default**: `CacheOptions::default().store_bytes` is `Some(256 MiB)`, it was `None`.
  A reader that reads more than 256 MiB of decoded blocks at random, and relied on all of them staying in memory, sets
  `store_bytes: None` (or a larger limit).
- Code that builds `StoreOptions` with every field written out needs the new field `cache_budget` (or
  `..StoreOptions::default()`).

New, and opt-in: one `CacheBudget` for several stores ([Many stores in one process](#many-stores-in-one-process)).
A commit takes far less memory with no change of yours; a compressed index file of more than 1 MiB written at
`zstd_level` 10 or higher has other bytes than 0.9.0 wrote (every version reads them).

## Upgrading from 0.4.0

Folders need nothing, and the defaults behave as before. Code that builds `StoreOptions` with every field written
out needs the two new fields, `cache` and `layout` (or `..StoreOptions::default()`). New, and opt-in: `cache:
CacheOptions::small()` for a reader that should stay small, and `layout: StoreLayout::Packed` for a new folder of
five files (such a folder cannot be opened by 0.4.0 or older).

## Upgrading from 0.2.x

Folders need nothing: the formats are the same. Code that only uses `Store`, `Frame`, `Query` and the options compiles
as before. What can need a change:

- **The word store types are gone**: `WordStore`, `SharedWords`, `Checkpoint`, `Dictionary`, `Heap`, `MemHeap` and the
  `heap` module. `Store::words()` now returns `&Arc<Words>`, and `Tokenizer::new` and `DataFrame::new` take an
  `Arc<Words>` (`Tokenizer` and `DataFrame` have no type parameter any more). `Words` is read without a lock and
  written through one writer:

  ```rust
  let words = Words::new(64 << 20); // the dictionary limit in bytes, as `StoreOptions::dictionary_bytes`
  let mut writer = words.writer()?;
  let ordinal = writer.intern("timeout")?; // staged: only this writer sees it
  writer.publish(); // now every reader does
  drop(writer);
  assert_eq!(words.lookup("timeout"), Some(ordinal));
  assert_eq!(words.get(ordinal), Some("timeout"));
  ```

  Where 0.2 code wrote `words.read().unwrap().get(n)`, write `words.get(n)`; where it built
  `WordStore::new(MemHeap::new(), Dictionary::new(limit)).into_shared()`, write `Words::new(limit)`. There is no
  checkpoint and rollback: words that are not published are forgotten when the writer is dropped. Do not call
  `Tokenizer::encode` or `DataFrame::push_row` on the same words while you hold a `WordsWriter`: they take it too.
- **`push_row` during a seal** returns `Error::ReadOnly` instead of waiting (see "Limits and semantics").
- **Code that names `Store` or `Frame` with explicit generics**, or implements a trait for them, sees one more type
  parameter (the file system, `StdFs` by default).
- **Writers of 0.2.1 or older** must be stopped before a 0.4.0 writer opens their folder, as for 0.2.2. A 0.2.2 writer
  and a 0.4.0 writer exclude each other.

The full list is in [CHANGELOG.md](CHANGELOG.md).

## MSRV

The minimum supported Rust version is **1.89** (edition 2024). Raising the MSRV counts as a minor version bump.
It was 1.88 until the Windows writer lock became `std`'s `File::try_lock` (1.89).
It was 1.85 until the blocking-pool interface (`adaptif-gatotkaca-threadpool-interface`, 1.88) became a dependency
(`DESIGN.md` decisions 199 and 220). The tests run on the pinned toolchain (`rust-toolchain.toml`).

Dependencies added in 0.4.0: `arc-swap`, `adaptif-gatotkaca-utils` and, on Unix, `nix` (which replaces `rustix`).

## Contributing

Built and tested locally only: the project has no CI, so the checks below are run by hand (`DESIGN.md` decision 123).
The instructions for agents that change this repository are in [AGENTS.md](AGENTS.md), section 4; they hold for people
too. The crate is a Rust library (edition 2024, minimum Rust 1.89). Priorities, in order: small files, then easy
rehydration and search (`DESIGN.md` section 11).

### Commands

Run them with [`just`](https://github.com/casey/just); `just --list` shows the recipes.

| Task | Command |
|---|---|
| Format everything | `just fmt` |
| Format check, clippy (with and without default features), shell lint, `just locks`, `just unsafe-modules`, `just zstd-calls`, `just no-dyn`, `just no-tests` | `just check` |
| No lock outside the places `DESIGN.md` section 16.1 lists | `just locks` |
| `unsafe` allowed in exactly the two modules | `just unsafe-modules` |
| No one-shot `zstd::bulk::compress` outside `src/encoding/codec.rs` (it makes a context per block) | `just zstd-calls` |
| No test line in the main crate (decision 223) | `just no-tests` |
| No `dyn` in the code, `README.md` or `AGENTS.md` (decision 189) | `just no-dyn` |
| Tests (with and without default features) | `just test` |
| **Done gate: run before a change is called finished** | `just verify` |
| What a commit costs, by phase: instructions, CPU time, peak memory, bytes on disk (not part of the gate) | `just bench-commit [rows] [text bytes] [zstd level] [mapped\|memory]` |
| What a limit on the cache costs in reads and saves in memory, by phase (not part of the gate) | `just bench-cache [days] [rows per day] [reads] [recent\|uniform] ["limits"]` |
| The criterion suite; the only recipe that builds criterion (feature `bench-heavy`) | `just bench` (`just bench --quick` for a fast pass, `just bench 'read/'` for a group) |
| Release the version in `Cargo.toml`: tags, pushes and publishes it (`just release --dry-run` changes nothing) | `just release` |
| Type-check on the minimum Rust version (not part of the gate) | `cargo +1.89 check` |
| The concurrent modules under Miri (nightly; not part of the gate): `gate`, `snapshot`, `segment`, `words`, `ingest` | `just miri` |
| The loom models (not part of the gate): `gate`, `ingest` and the chain protocol of `words` | `just loom` |
| 0.9.0 (from crates.io) and this tree read and continue each other's folders (not part of the gate) | `just compat-09` |
| Any folder, opened read-only with this tree: `verify` and every row read; give it a copy, never a live folder | `just compat-check <dir>` |

### Layout

- `src/`: the library. `lib.rs` declares the modules and the crate-level lint attributes. It holds no test line.
- `src/concurrency/`, `src/data/`, `src/encoding/`, `src/frame/`, `src/io/`, `src/store/`, `src/text/`: the modules,
  grouped by what they do. `lib.rs` also names each at the crate root (`crate::words`), so the folders are not part of
  any path.
- `src/io/mapped.rs`, `src/io/filebytes.rs`, `src/io/sys.rs`: the only modules of the crate's own with `unsafe`.
- `src/io/sys.rs`: the Unix system calls that `std` lacks (the byte lock, reserving file space), through `libc`.
- `src/helpers/`: third-party code copied into the crate (see [Third-party code](#third-party-code)).
- `src/io/lock.rs`, `src/io/lock_windows.rs`: the writer lock on Unix and on Windows.
- `src/io/fs.rs`: the file system traits (`FileSystem`, `AsyncFileSystem`) and their defaults, `StdFs` and `PoolFs`.
- `src/concurrency/snapshot.rs`: `Snapshot` and `SnapshotOption`, values read without a lock and replaced whole.
- `src/concurrency/gate.rs`: `Gate`, what serializes commits and reloads without a lock.
- `src/io/maybe.rs`: `io_impl!`, which makes the blocking and the async version of a function from one body.
- `src/text/utf8.rs`: the UTF-8 check of text read from a file (`simdutf8` for long inputs, `std` for short ones).
- `src/text/words.rs`: `Words`, the word store that is read without a lock, and its one writer.
- `src/ingest.rs`: `IngestWriter`, a thread that pushes the rows other threads send it.
- `src/store/async_store.rs`: `AsyncStore` and `AsyncFrame`, the async face of `store/mod.rs`.
- `logsquash-tests/`: every test, benchmark and measuring program, in a crate of its own that is not published
  (`publish = false`). `tests/` has the integration tests, the loom models (`loom_*.rs`, built only with `--cfg logsquash_loom`)
  and the documentation's examples; `unit/` has the unit tests, at the paths of the modules they test, which `build.rs`
  attaches to a copy of `src/`.
- `logsquash-tests/examples/`: the harnesses that measure size and speed on a corpus. `commit_spike.rs` and
  `cache_budget.rs` measure a commit and the cache phase by phase (`just bench-commit`, `just bench-cache`), with
  `common/measure.rs`: instructions, CPU time and peak memory, without a benchmark crate.
- `logsquash-tests/benches/store.rs`: criterion benchmarks on synthetic logs, built only with the feature `bench-heavy`
  (`just bench`).
- `examples/`: the quick starts, `quickstart.rs` and `async_quickstart.rs` with its small executor
  (`common/executor.rs`), so that they need no crate beyond the main one.
- `scratch/`: the local sample corpus, ignored by git. It is never committed.
- `scripts/`: the source checks of `just check`, the time box of `just miri` and `just loom`,
  `ab.sh`, which runs two builds of an example alternately to compare a figure, and `compat.sh` (`just compat-09`).
- `compat/v09/`: `logsquash-tests/examples/compat_folder.rs` built against 0.9.0, a crate of its own; not published.
- `docs/`: the document index and gotchas.
- `Cargo.toml` `include`: what is published. Check a change to it, or a new top-level file, with `cargo package --list`.

## Design

[DESIGN.md](DESIGN.md) holds the full design, the decision log and the measurements. [AGENTS.md](AGENTS.md) holds the
rules for coding agents that write code with this crate.

## About

`adaptif-gatotkaca-logsquash` is developed and maintained by
[PT Adaptif Sinergi Dinamis](https://adaptif.co.id/). Source code, issues and
contributions: <https://github.com/csatrio/adaptif-gatotkaca-logsquash>.

## Third-party code

`src/helpers/arc_swap/` is the part of [arc-swap](https://github.com/vorner/arc-swap) 1.9.5 that the crate uses,
Copyright (c) 2017 arc-swap developers, `MIT OR Apache-2.0`; its licences and the changes made are in that folder.

`src/helpers/base64/` is the part of [rust-base64](https://github.com/marshallpierce/rust-base64) 0.23.1 that the crate
uses, Copyright (c) 2025 Alice Maz, Marshall Pierce, `MIT OR Apache-2.0`, in the same way.

`src/helpers/chrono/` is the part of [chrono](https://github.com/chronotope/chrono) 0.4.46 that the crate uses,
Copyright (c) 2014--2026 Kang Seonghoon and contributors, `MIT OR Apache-2.0`.

`src/helpers/simdutf8/` is the part of [simdutf8](https://github.com/rusticstuff/simdutf8) 0.1.5 that the crate uses,
by Hans Kratz, under the MIT license.

`src/helpers/xxhash/` is the part of [xxhash-rust](https://github.com/DoumanAsh/xxhash-rust) 0.8.21 that the crate uses,
by Douman, under the Boost Software License 1.0.

`src/helpers/mapped_windows/` is a reduced form of the Windows maps of
[memmap2](https://github.com/RazrFalcon/memmap2-rs) 0.9.12, `MIT OR Apache-2.0`.

`src/helpers/windows_fs/` is the part of [fs4](https://github.com/al8n/fs4) 1.1.1 that the crate uses, Copyright (c) 2015 The
Rust Project Developers, authors Dan Burkert and Al Liu, `MIT OR Apache-2.0`. Its Windows declarations are from
[windows-sys](https://github.com/microsoft/windows-rs) 0.61.2, Copyright (c) Microsoft Corporation, under the same terms.

`src/helpers/caseless/` is the default case folding of [rust-caseless](https://github.com/unicode-rs/rust-caseless) 0.2.2,
Copyright (c) 2017 Simon Sapin, `MIT`, with a table generated from the Unicode Character Database, Copyright (c) Unicode,
Inc.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <https://opensource.org/licenses/MIT>)

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this work by you, as defined in the Apache-2.0 license, shall
be dual licensed as above, without any additional terms or conditions.

Copyright © 2026 [PT Adaptif Sinergi Dinamis](https://adaptif.co.id/).
