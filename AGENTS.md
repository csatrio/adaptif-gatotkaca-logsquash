# AGENTS.md: using `adaptif-gatotkaca-logsquash`

Instructions for coding agents (and humans) writing code that stores or searches logs with this crate. The crate name
is `adaptif-gatotkaca-logsquash`; the Rust import is `adaptif_gatotkaca_logsquash`; the main types are `Store`, `Frame`,
`Schema`, `Query`. It is a library: it has no server, CLI or web UI. Run `cargo run --release --example quickstart` to
see the whole flow.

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

## 2. Golden rules

1. **One writer per folder.** A second `Store::create`/`open` for writing fails with `Error::Locked`. Share one
   `Arc<Store>`/`Arc<Frame>` between threads instead; `push_row` and `commit` are made safe for you, and searches and
   reads may run on other threads at the same time (use 0.1.1 or later: 0.1.0 could deadlock a search of uncommitted
   rows against a concurrent `push_row`). Keep the `Store` alive as long as its frames write: a frame whose store was
   dropped gets `Error::ReadOnly`. Upgrading from 0.2.1 or older: stop the old writers first (0.2.2 locks differently).
2. **`seal` at the end of the period, and `commit` before you stop when you can.** With the default
   `PendingMode::Mapped`, pending rows survive a process crash and are recovered by the next `Store::open`
   (`store.recovery()` tells how many), but not a power loss or kernel crash; with `PendingMode::Memory` they are lost on
   exit. `seal` finishes the indexes and the word table and closes the store for writing.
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
   character is a separate symbol. Find ids, UUIDs and long base64/hex values with `equals`, not `word`.
7. **Handle `Error::DictionaryFull` and `Error::HeapFull`:** the row was not stored; `commit`, `seal`, create a new folder
   (for example `<root>/2026-11-21-b`) and retry the row there.
8. **Do not mix `Value` types with the schema.** `push_row` takes one `Value` per column in column order and fails with
   `Error::TypeMismatch`, `ColumnCount`, `ValueOutOfRange` otherwise. It is atomic: a failed row stores nothing.
9. **Do not delete or edit files in the folder by hand.** Commit points are atomic renames of `manifest`. Do not open
   the `lock` file either: on Unix, closing any handle of it releases the writer lock of the whole process.
10. **Local file systems only** (or tmpfs) for the folder and the `pending_dir`: not NFS or other network file systems.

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

- Calls are blocking and CPU/IO bound: from an async server run them in `spawn_blocking`.
- Live view while the writer runs: keep the read-only store open. Each `search`, `count`, `search_page`, `row` and `len`
  sees the writer's latest pending rows and commits; a running search and a page keep the snapshot they started with,
  and row numbers never change. Call `store.frame(name)` again to find dataframes created after you opened the store.
- `Frame::row` costs about 1 ms cold (one 1 MiB row-heap block decompress), much less when the block is cached.
  Fetch only the rows of the page you show.
- `Frame::count(&q)` is cheaper than iterating `search`.
- Autocomplete: `store.words_with_prefix("tim", 10)` (needs a sealed store).
- Stream a long text without allocating each time: reuse a `bytes::BytesMut` with `frame.write_string(row, col, &mut buf)`.
- Time ranges: `Query::range(col, Some(Value::Str("2026-11-21T00:00:00Z")), Some(Value::Str("2026-11-21T01:00:00Z")))`.
  Text is parsed with the column's `text_format`; set `column.text_format = "builtin:clf".into()` for nginx time stamps or
  `"strftime:%d/%b/%Y:%H:%M:%S %z"` for a custom pattern.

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
| Less memory per reader | lower `cache_bytes` (32 MiB per segment by default) |
| Index files read with mmap | `compress_indexes: false` (bigger index files, no decompress on open) |
| Pending rows off the disk | `pending_dir: Some("/dev/shm/logs".into())` (no disk writeback; pending rows lost on reboot; a copy of a folder does not take its original's pending rows) |
| 0.1 behaviour, fastest push | `pending: PendingMode::Memory` (pending rows lost on exit; readers see commits only) |
| Commit by age or size | `commit_policy: CommitPolicy { max_bytes, max_age: Some(Duration::from_secs(600)) }` |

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

`Error` variants worth handling: `Locked` (another writer), `DictionaryFull`/`HeapFull` (rotate), `Corrupt`
(bad checksum or truncated file: report the folder, do not retry; also after a panic inside the crate poisoned a lock:
open the store again), `UnsupportedVersion`, `TypeMismatch`,
`ColumnCount`, `ValueOutOfRange`, `DateParse { column, reason }`, `RowOutOfRange`, `InvalidQuery`, `ReadOnly`
(writing to a read-only store), `UnknownFrame`, `FrameExists`, `Io`.

## 8. Testing code that uses the crate

Use `tempfile::tempdir()` for the folder, `StoreOptions { zstd_level: 3, ..Default::default() }` to be fast, and compare a
search result against a plain filter over the rows you inserted. The crate's own tests do the same, including
`proptest` round trips, a reader process following a writer process, and a writer process killed mid-way.

**Local only, no CI.** This project is built and tested locally only. Do not add CI configuration (no `.github/workflows`,
no CI jobs) and do not plan any. Before a change is done, run locally: `cargo fmt`, `cargo clippy --all-targets`,
`cargo clippy --no-default-features --all-targets`, `cargo test` and `cargo test --no-default-features`.
Platform-specific behaviour (for example Windows file deletion) is covered by tests that run when someone runs
`cargo test` on that platform by hand.
