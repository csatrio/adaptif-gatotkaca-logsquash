# AGENTS.md: using `adaptif-gatotkaca-logsquash`

Instructions for coding agents (and humans) writing code that stores or searches logs with this crate. The crate name
is `adaptif-gatotkaca-logsquash`; the Rust import is `adaptif_gatotkaca_logsquash`; the main types are `Store`, `Frame`,
`Schema`, `Query`, and for asynchronous code `AsyncStore` and `AsyncFrame`. It is a library: it has no server, CLI or
web UI. Run `cargo run --release --example quickstart` to see the whole flow (`async_quickstart` for the async one).
This guide describes 0.5.0 and the changes since (`CHANGELOG.md`, "Unreleased").

Changing this crate itself? Also read `CLAUDE.md` in the repository: it holds the rules for contributors.

## 1. Mental model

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

## 2. Golden rules

1. **One writer per folder.** A second `Store::create`/`open` for writing fails with `Error::Locked`. Share one
   `Arc<Store>`/`Arc<Frame>` between threads instead; `push_row` and `commit` are made safe for you, and searches and
   reads may run on other threads at the same time (use 0.1.1 or later: 0.1.0 could deadlock a search of uncommitted
   rows against a concurrent `push_row`). Keep the `Store` alive as long as its frames write: a frame whose store was
   dropped gets `Error::ReadOnly`. Upgrading from 0.2.1 or older: stop the old writers first (0.2.2 and later lock
   differently; a 0.2.2 writer and a 0.4.0 writer do exclude each other).
2. **`seal` at the end of the period, and `commit` before you stop when you can.** With the default
   `PendingMode::Mapped`, pending rows survive a process crash and are recovered by the next `Store::open`
   (`store.recovery()` tells how many), but not a power loss or kernel crash; with `PendingMode::Memory` they are lost on
   exit. `seal` finishes the indexes and the word table and closes the store for writing. **Stop pushing before you
   seal:** from the moment a seal starts, `push_row` fails with `Error::ReadOnly` (it does not wait, since 0.4.0). If
   the seal itself fails, the store is writable again and no row is lost.
3. **Call `commit_if_due()` regularly while writing**, best from a thread of its own (for example every second; see the
   recipe). It commits at `segment_rows` (100,000) rows in a frame, at `commit_policy.max_bytes` (256 MiB) of pending
   rows, or when the oldest pending row is `max_age` old. A commit takes seconds to compress, but `push_row` on other
   threads waits only for the moment it takes the rows over (0.2.2), so ingest never stalls; called inline from the push
   loop, the loop waits for the commit. Never commit after every row: each commit writes a segment and tiny segments
   compress badly; the mapped pending buffer is what keeps rows safe in between.
4. **Flag the columns you will search, at schema time.** `index_words()` for word/phrase, `case_insensitive()` for
   `word_ci`, `index_equality()` for `equals`. Without a flag the search still works but scans the column.
5. **Put separate log sources into separate columns**, one wide frame is fine; nulls cost almost nothing. Use real types
   (`TimestampMs`, `U16`, ...) for timestamps and numbers, not strings: they compress better and support range and sort.
6. **Search is by word, phrase, equality and range, not substring.** Words are runs of letters and digits; every other
   character is a separate symbol. A long id, hash or number made of letters and digits is one word, found by
   scanning (slower than an indexed word); find UUIDs and base64 values with `equals`, not `word`.
7. **Handle `Error::DictionaryFull` and `Error::HeapFull`:** the row was not stored; `commit`, `seal`, create a new folder
   (for example `<root>/2026-11-21-b`) and retry the row there.
8. **Do not mix `Value` types with the schema.** `push_row` takes one `Value` per column in column order and fails with
   `Error::TypeMismatch`, `ColumnCount`, `ValueOutOfRange` otherwise. It is atomic: a failed row stores nothing.
9. **Do not delete or edit files in the folder by hand.** Commit points are atomic renames of `manifest`. In a
   packed folder do not truncate or rewrite `segments.bin` and `indexes.bin` either, also not to "clean up" after a
   failed commit: readers may have parts of them mapped, and the next commit reuses the space. Do not open
   the `lock` file either: on Unix, closing any handle of it releases the writer lock of the whole process.
10. **Local file systems only** (or tmpfs) for the folder and the `pending_dir`: not NFS or other network file systems.
    A `FileSystem` of your own (recipe below) does not change this: the writer lock and the memory-mapped files are
    opened with `std` on the same paths.
11. **In async code, await a commit, a seal or a `create_frame` to its end.** Do not wrap `commit`, `commit_if_due`,
    `commit_if_full`, `seal` or `create_frame` of an `AsyncStore` in a timeout or a `select` that can drop it: a commit future dropped while it writes
    makes every later commit, seal and `create_frame` fail with `Error::Corrupt` until the store is opened again
    (rows stay readable, `push_row` goes on, and the reopen finishes the commit). Futures of reads may be dropped.
    A known limit: a file call that the dropped future had handed to the pool still runs, and a reopen at once can
    race it (an old rename of `manifest.tmp` landing on the reopen's own). Not dropping these futures avoids it.
12. **`push_row` is synchronous, also on an `AsyncFrame`.** It usually takes microseconds and can take milliseconds
    (a new chunk file of the pending buffer). With many producing tasks or threads, use the ingest writer (recipe
    below) instead of calling it from each.

## 3. Recipes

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

- Calls are blocking and CPU/IO bound: from an async server run them in `spawn_blocking`, or use `AsyncStore` (recipe
  below).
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

### Async: write and serve from an async program

`AsyncStore` and `AsyncFrame` have the methods of `Store` and `Frame`; those that read or write a file are `async`.
This is `examples/async_quickstart.rs` (run it with `cargo run --release --example async_quickstart`); `run` is
awaited as it is from any runtime.

```rust
use adaptif_gatotkaca_logsquash::{
    AsyncStore, Column, ColumnType, Error, OrderBy, OwnedValue, Page, PoolFs, PoolOptions, Query, Schema, StoreOptions, Value,
};
use std::path::Path;

async fn run(dir: &Path) -> Result<(), Error> {
    // Optional, once, before the first store is opened: size the pool that runs the file calls of every `AsyncStore`
    // made without a file system. `producers` is the number of threads that may await file calls: set it to at least
    // the number of threads of your async runtime (default 32). `threads` are the blocking threads (default 2).
    PoolFs::configure_default(PoolOptions { threads: 2, producers: 64 });

    let schema = Schema::new(vec![
        Column::new("ts", ColumnType::TimestampMs),
        Column::new("level", ColumnType::String).index_equality(),
        Column::new("message", ColumnType::String).index_words().case_insensitive(),
    ])?;

    // Write: one writer per folder, as with `Store`.
    let store = AsyncStore::create(dir, StoreOptions::default()).await?;
    let logs = store.create_frame("logs", schema).await?;
    for i in 0..1000u64 {
        let message = format!("request {i} failed: connection refused by upstream");
        // `push_row` is not async: it writes into the pending buffer and returns.
        logs.push_row(&[
            Value::TimestampMs(1_760_000_000_000 + i as i64 * 1000),
            Value::Str(if i % 10 == 0 { "ERROR" } else { "INFO" }),
            Value::Str(&message),
        ])?;
        // Await a commit to its end, not under a timeout or in a `select`: a commit dropped half way needs a reopen.
        store.commit_if_due().await?;
    }
    store.commit().await?;
    store.seal().await?;
    drop(store);

    // Read: any number of readers, no lock.
    let store = AsyncStore::open_read_only(dir, StoreOptions::default()).await?;
    let logs = store.frame("logs").await?;
    let query = Query::new().equals(1, Value::Str("ERROR")).word_ci(2, "REFUSED");
    println!("{} matches", logs.count(&query).await?);
    let order = OrderBy { column: 0, descending: true };
    let page = logs.search_page(&query, &Page { order_by: Some(order), offset: 0, limit: 5 }).await?;
    for row in page.rows {
        if let OwnedValue::Str(message) = &logs.row(row).await?[2] {
            println!("{row}: {message}");
        }
    }
    // A search is a cursor, not an `Iterator`: getting the next row number may read a file.
    let mut matches = logs.search(&query).await?;
    let mut first = Vec::new();
    while let Some(row) = matches.next().await {
        first.push(row?);
        if first.len() == 3 {
            break;
        }
    }
    println!("first matches: {first:?}");
    Ok(())
}
```

- No `spawn_blocking` is needed around `AsyncStore` calls: the file calls already run on the pool (`PoolFs`: 2 threads
  named `logsquash-io-<n>` for the whole process, started by the first call). But a call is CPU-bound between its
  awaits (compressing a commit, evaluating a query run on the task that awaits): give a commit a task of its own.
- **`producers`:** each thread that awaits a store call takes one of the pool's `producers` places and keeps it until
  the thread ends, with about 8 KiB for the calls it has in flight. A thread that finds none runs its file calls itself and so blocks. Raise it when the program has
  more than 32 threads that touch stores (`PoolFs::configure_default` returns `false` and changes nothing if the pool
  was already used). `threads` matters only when many file calls are slow at once (a cold disk).
- `AsyncFrame` is cheap to clone: keep the `AsyncStore` in your server state and clone the frame per request.
- A query that scans keeps the blocks it reads of one segment in memory while it evaluates that segment: `cache_bytes`
  does not bound it. A blocking `Store` in `spawn_blocking` is the alternative when that matters.
- The futures are `Send` with the default file system.

### Many producers: the ingest writer

`push_row` calls take turns. When many threads or tasks produce rows, start one ingest writer per frame and give each
producer a sender; one thread of the library (`logsquash-ingest`) pushes for them. `store` and `logs` are a `Store`
and its frame as in the first recipe (`AsyncFrame::ingest` is the same).

```rust
use adaptif_gatotkaca_logsquash::{Error, IngestOptions, OwnedValue};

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
assert_eq!(logs.len()?, 200);
```

- **The ingest writer does not commit.** Keep the `commit_if_due` thread (or task) of the first recipe.
- `send` takes owned values (`Vec<OwnedValue>`, one per column) and returns before the row is stored. **Rows on the
  way are in memory only: they are lost if the process ends**, whatever the pending mode. Call `flush()` where you
  need them safe (it returns when every row sent before it is in the pending buffer).
- Errors of a row (wrong type or column count, `DictionaryFull`) do not come back from `send`: the row is dropped,
  counted in `failed()`, and the first such error is returned by the next `flush()` or `close()`. Call one of them;
  dropping the writer discards the error. You are not told which row failed: a producer that must retry a row in the
  next folder on `DictionaryFull`/`HeapFull` (golden rule 7) calls `push_row` itself, which returns the error of its row.
- `flush` and `close` block the calling thread: from async code call them in `spawn_blocking`.
- `IngestOptions { bounded: true }` makes `send` wait while that sender has 4,096 rows on the way (backpressure);
  by default it never waits and a slow store shows as growing memory (`send` fails with `Error::Io` of kind
  `OutOfMemory` if that memory cannot grow).
- After `close`, a seal or the drop of the store, `send` fails with `Error::ReadOnly`. Close the writer before you
  seal.

### A file system of your own

`Store::create_in(fs, path, options)`, `open_in`, `open_read_only_in` and `build_indexes_in` (the same names on
`AsyncStore`) take the file system the store reads and writes through: a type that implements `FsBase` and
`FileSystem` (blocking) or `AsyncFileSystem` (futures). The documentation of `FileSystem` has a complete wrapper
around `StdFs`; it is used like this:

```rust
let fs = CountingFs::default();
let store = Store::create_in(fs.clone(), path, StoreOptions::default())?;
```

Use it to count, trace, throttle or inject faults in tests. It is not a way onto a remote or virtual file system:
the implementation gets local paths, and the writer lock and the memory-mapped files bypass it (golden rule 10).
Implement one of the two traits per type unless you need both.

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

## 4. Choosing options

| Goal | Setting |
|---|---|
| Smallest files | `row_heap_block_bytes: 4 << 20` (24.0% vs 25.5% of raw; random row read 1.9 ms vs 0.85 ms) |
| Fastest random row reads | `row_heap_block_bytes: 64 << 10` (28.3% of raw, 0.36 ms) |
| Fast ingest | `indexing: false`, `zstd_level: 3..9` (larger files), build indexes afterwards |
| Few files in the folder | `layout: StoreLayout::Packed` at `create`: `manifest`, `lock`, `heap.bin`, `segments.bin`, `indexes.bin` however many commits (same data, speed and results; needs 0.5.0 or later to open; no conversion from or to the other layout; pending files are apart, see `pending_dir`) |
| Less memory per reader | `cache: CacheOptions::small()` (index files loaded when a query needs them, 64 MiB of blocks and indexes for the whole store; a reader of 200 segments took 71 MiB in place of 517 MiB); or lower `cache_bytes` (32 MiB per segment by default) |
| A reader that opens fast | `cache: CacheOptions { indexes: IndexCache::OnDemand, ..CacheOptions::default() }` (the open reads no index file; a damaged one fails the query that needs it, not the open) |
| Index files read with mmap | `compress_indexes: false` (bigger index files, no decompress on open) |
| Pending rows off the disk | `pending_dir: Some("/dev/shm/logs".into())` (no disk writeback; pending rows lost on reboot; a copy of a folder does not take its original's pending rows) |
| 0.1 behaviour, fastest push | `pending: PendingMode::Memory` (pending rows lost on exit; readers see commits only) |
| Commit by age or size | `commit_policy: CommitPolicy { max_bytes, max_age: Some(Duration::from_secs(600)) }` |
| Searches that log text from other people cannot steer | `text_match: TextMatch::HashAndBytes` (an `equals` on a text and a `word_ci` check the text of what the index finds by hash; `word_ci` about 55 times and `equals` 6 times as slow) |
| Many producing threads or tasks | `frame.ingest(IngestOptions::default())`, one `sender()` per producer |
| An async runtime with more than 32 threads | `PoolFs::configure_default(PoolOptions { threads: 2, producers: <runtime threads> })` before the first store |

Leave `block_rows`, `segment_rows`, `zstd_level 19` and the tokenizer thresholds alone: sweeps on 775 MB of real logs
showed no useful gain. Details: DESIGN.md section 13.

## 5. Column types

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

## 6. Mapping common log shapes

- **JSON lines:** parse each line; one column per top-level key (nulls for absent keys); nested objects/arrays as `String`
  with `json_escapes()`. `examples/tune_corpus.rs` shows a loader with automatic schema inference.
- **nginx / Apache access:** `ts` as `TimestampTz` with `builtin:clf`, `status` `U16`, `bytes` `U64`, `method` and `path`
  `String`, `agent` `String`.
- **syslog / app text logs:** `ts` `TimestampMs`, `host` and `level` with `index_equality()`, `message` with
  `index_words().case_insensitive()`.
- **One wide frame** with a `kind` column is better than many frames when the sources are similar; separate frames are
  fine too (they still share the heap).

## 7. Errors

`Error` variants worth handling: `Locked` (another writer), `DictionaryFull`/`HeapFull` (rotate), `Corrupt`,
`UnsupportedVersion`, `TypeMismatch`, `ColumnCount`, `ValueOutOfRange`, `DateParse { column, reason }`,
`RowOutOfRange`, `InvalidQuery`, `ReadOnly`, `UnknownFrame`, `FrameExists`, `Io`.

- `Corrupt` has two kinds of cause, told apart by its message. **Damaged data** (a bad checksum, a truncated file, a
  `heap.bin` shorter than the manifest says or holding a word twice): report the folder, do not retry. **A store that
  must be opened again**: a call panicked inside the crate while it held a lock or was committing ("a call panicked
  while it held a lock of this store; open the store again"), or the future of an async commit or seal was dropped
  while it wrote (golden rule 11). Then commits, seals and `create_frame` fail, and after a panic in a push `push_row`
  too; reads still work. Drop the store and open it again: the data is intact, and with `PendingMode::Mapped` the
  pending rows are recovered. `IngestWriter::flush` returns `Corrupt` ("the ingest thread stopped") if its thread is
  gone: start a new writer.
- `ReadOnly`: writing to a read-only or sealed store, to a store that is being sealed, to a frame whose store was
  dropped, or sending to an ingest writer that was closed.
- `Io`: also what a `FileSystem` of your own returns.

## 8. Testing code that uses the crate

Use `tempfile::tempdir()` for the folder, `StoreOptions { zstd_level: 3, ..Default::default() }` to be fast, and compare a
search result against a plain filter over the rows you inserted. The crate's own tests do the same, including
`proptest` round trips, a reader process following a writer process, and a writer process killed mid-way. To test
async code without a runtime, poll the future on the test thread (the `block_on` at the end of
`examples/async_quickstart.rs` is enough). To test how your code handles I/O errors, give the store a `FileSystem`
that fails on demand.

**Local only, no CI.** This project is built and tested locally only. Do not add CI configuration (no `.github/workflows`,
no CI jobs) and do not plan any. Before a change to the crate is done, run `just verify` locally. It runs
`cargo fmt --check`, `cargo clippy --all-targets` and `cargo clippy --no-default-features --all-targets` with warnings
as errors, the shell lint, two source checks (`just locks`: no lock outside the places the design allows;
`just unsafe-modules`: `unsafe` only in `mapped.rs`, `filebytes.rs` and `pool.rs`; `just no-dyn`: no `dyn`), then `cargo test` and
`cargo test --no-default-features`. When a lock-free module changes (`pool.rs`, `gate.rs`, `snapshot.rs`, `words.rs`,
`ingest.rs`, the block cache and the file pool in `segment.rs`), also run `just miri` and `just loom`: each runs its
groups in a time box of 180 s, and a group that passes its box has failed (a deadlock or a lost wake-up).
A build with `--cfg gk_loom` has a store made of loom types (`Store`, `PoolFs`, `IngestWriter`), so a program that
sets that flag for loom models of its own must not use this crate's store in them.
Platform-specific behaviour (for example Windows file deletion) is covered by tests that run when someone runs
`cargo test` on that platform by hand.
