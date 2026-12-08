# adaptif-gatotkaca-logsquash

[![crates.io](https://img.shields.io/crates/v/adaptif-gatotkaca-logsquash.svg)](https://crates.io/crates/adaptif-gatotkaca-logsquash)
[![docs.rs](https://docs.rs/adaptif-gatotkaca-logsquash/badge.svg)](https://docs.rs/adaptif-gatotkaca-logsquash)
![MSRV 1.85](https://img.shields.io/badge/MSRV-1.85-blue)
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
  any; see [Async](#async).
- **Pluggable file I/O.** A store is generic over the file system it reads and writes through (`FileSystem`,
  `AsyncFileSystem`), dispatched statically. The defaults are `std::fs` and `std::fs` on a small thread pool; see
  [File systems](#file-systems).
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
- **Safe Rust.** `#![deny(unsafe_code)]`; `unsafe` is confined to three modules: memory mapping in `filebytes.rs`
  and `mapped.rs` (feature `mmap`) and the call queue of the thread pool in `pool.rs`, each with the rules that make it
  sound written at its top. The pool and the other lock-free parts are checked with Miri and with loom models.

## Quick start

```toml
[dependencies]
adaptif-gatotkaca-logsquash = "0.5"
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
let store = AsyncStore::create(dir, StoreOptions::default()).await?;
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
    let store = AsyncStore::open_read_only(dir, StoreOptions::default()).await?;
    let logs = store.frame("logs").await?;
    let query = Query::new().equals(1, Value::Str("ERROR")).word_ci(2, "REFUSED");
    println!("{} matches", logs.count(&query).await?);
```

These lines are from [`examples/async_quickstart.rs`](examples/async_quickstart.rs)
(`cargo run --release --example async_quickstart`), which also pages, reads rows and walks a search cursor.

- **No runtime is needed, and any works.** File calls run on a pool of blocking threads (`PoolFs`, 2 threads for the
  whole process, started by the first call); the futures are `Send`.
- **`push_row` is synchronous.** It touches no file of the store's file system. It can block for milliseconds when the
  mapped pending buffer needs a new chunk file; a program with many async producers uses
  [the ingest writer](#the-ingest-writer).
- **A call is CPU-bound between its awaits.** Compressing a commit and evaluating a query run on the task that awaits
  them; only the file calls go to the pool. Give a commit a task of its own, as a blocking program gives it a thread.
- **Size the pool for your runtime.** A thread that awaits a file call takes one of the pool's `producers` places
  (32 by default) and keeps it until the thread ends. A thread that finds none runs its file calls itself, which
  blocks that async thread. It also keeps about 8 KiB of memory for the calls it has in flight, until it ends. If more than 32 threads of your program await store calls, raise it once, before the first
  store is opened: `PoolFs::configure_default(PoolOptions { threads: 2, producers: 64 })`, or give a store a pool of
  its own with `AsyncStore::open_in(PoolFs::with_options(..), path, options)`.
- **Do not drop a commit half way.** The future of `commit`, `commit_if_due`, `commit_if_full`, `seal` or
  `create_frame` that is dropped while it writes (a timeout, a `select`) leaves the store unable to commit: later
  commits, seals and `create_frame` fail with `Error::Corrupt` until the store is opened again, which finishes the commit. Rows stay
  readable and `push_row` goes on meanwhile, and with `PendingMode::Mapped` no row is lost. A file call the dropped
  future had handed to the pool still runs, and a reopen at once can race it: a known limit. Futures of reads can be
  dropped at any time.
- **An async scan is not bounded by `cache_bytes`.** A query keeps every block it reads of one segment in memory
  while it evaluates that segment.
- A search is a cursor (`AsyncRowIds::next().await`), not an `Iterator`; so is `AsyncFrame::rows()`.

## File systems

`Store<F>` reads and writes the files of its folder through `F: FileSystem` (default `StdFs`, which is `std::fs`), and
`AsyncStore<F>` through `F: AsyncFileSystem` (default `PoolFs`). Both traits have the same eight methods (`open`,
`read`, `rename`, `remove_file`, `create_dir_all`, `read_dir`, `stat`, `sync_dir`), and their files five
(`read_exact_at`, `write_all_at`, `stat`, `set_len`, `sync_all`); the async ones return futures. Pass your own with
`Store::create_in(fs, path, options)`, `open_in`, `open_read_only_in` or `build_indexes_in` (the same names on
`AsyncStore`):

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
  the drop of the store, `send` fails with `Error::ReadOnly`.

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
| `cache` | as 0.4.0 | `CacheOptions`: which blocks are kept (`column_blocks`, `row_heap_blocks`), a limit for the whole store (`store_bytes`), and index files loaded at open or on demand (`indexes`). `CacheOptions::small()` is indexes on demand and 64 MiB for the store. Results never depend on it; `Store::cached_bytes()` tells what is held. |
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

## Feature flags

| Feature | Default | Effect |
|---|---|---|
| `mmap` | on | Memory-map uncompressed index files and the pending buffer (`memmap2`). Without it index files are read into memory and pending rows stay in memory (`PendingMode::Memory`). |
| (none) | | `AsyncStore`, the file system traits and the ingest writer are always built: they need no feature and no async runtime. |
| `json` | off | Optional `serde` and `serde_json` dependencies, reserved for JSON helpers; no effect on the API yet. |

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

Micro-benchmarks (`cargo bench --bench store`, synthetic rows, warm cache, Apple Silicon; relative numbers; measured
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
  row-heap blocks, and up to 1.28 times with 64 KiB blocks (`cargo run --release --example async_vs_sync`).
- One quick, noisy criterion run during development showed `push_row` 5 to 21% faster and two searches (phrase,
  equality) 2 to 16% slower than 0.2.2. The full run below does not confirm the slower searches.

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
  (medians of three).
- Reads beside a writer that pushes 20,000 rows per second (`examples/contention.rs`, one row per read): 1.37 times
  as many with 1 reader, 3.95 times as many with 8, where 0.2.2 reads fewer with 8 readers than with 4.

Tuning experiments that did not help (zstd level 22, a trained zstd dictionary, other block and segment sizes, other
entropy thresholds) are in [DESIGN.md](DESIGN.md), section 13. Reproduce with
`cargo run --release --example tune_corpus -- <dir of .jsonl> 1 <work folder> -` (see the example's header for settings).

## Limits and semantics

- One writer per folder. A second writer, in this process or another, fails with `Error::Locked`. On Unix the lock is
  a POSIX record lock on one byte of the `lock` file, taken the way SQLite locks a database for writing (0.4.0); on
  Windows it is `LockFileEx` on the whole file. Writers of 0.2.2 and of 0.4.0 exclude each other. Versions up to 0.2.1
  used `flock`, which does not see either: stop those writers before upgrading. A `Frame` whose `Store` was dropped
  can no longer write (`Error::ReadOnly`).
- `seal` does not make `push_row` wait (0.4.0): from the moment a seal starts, pushes fail with `Error::ReadOnly`. If
  the seal fails, the store is writable again and no row is lost. Stop your producers before you seal, or treat
  `ReadOnly` during a seal as "this row goes to the next folder".
- Local file systems only (or tmpfs): not NFS or other network file systems, for the folder and the `pending_dir`.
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
- Opening a store with another `pending` mode or `pending_dir` than it was written with commits its pending rows (one
  small segment) and switches. A copy of a folder (or a restored backup) that shares a `pending_dir` with its original
  does not take the original's pending rows: it opens with none (`recovery().pending_files_missing`).
- A panic inside the crate while it holds a lock or runs a commit (a bug) turns later calls into `Error::Corrupt`
  errors, not panics: open the store again. The same happens to commits after the future of an async commit or seal
  was dropped while it wrote (see [Async](#async)); reads and `push_row` go on.
- A `heap.bin` that is shorter than the manifest says, or that holds a word twice, fails to open with
  `Error::Corrupt` (0.4.0; the crate never wrote either).
- Threads: a blocking `Store` starts none. The pool of `PoolFs` (2 threads named `logsquash-io-<n>` by default)
  starts at the first async file call; each `IngestWriter` has one thread (`logsquash-ingest`). No thread commits:
  that stays with `commit_if_due`.
- Text types are validated: out-of-range numbers, bad dates and over-precise times are errors.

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

The minimum supported Rust version is **1.85** (edition 2024). Raising the MSRV counts as a minor version bump.
0.4.0 and 0.5.0 were type-checked on 1.85 with and without the default features (`cargo +1.85 check --all-targets`);
the tests run on the pinned toolchain (`rust-toolchain.toml`).

Dependencies added in 0.4.0: `arc-swap`, `adaptif-gatotkaca-utils` and, on Unix, `nix` (which replaces `rustix`).

## Design

[DESIGN.md](DESIGN.md) holds the full design, the decision log and the measurements. [AGENTS.md](AGENTS.md) is a
practical guide for coding agents using this crate.

## About

`adaptif-gatotkaca-logsquash` is developed and maintained by
[PT Adaptif Sinergi Dinamis](https://adaptif.co.id/). Source code, issues and
contributions: <https://github.com/csatrio/adaptif-gatotkaca-logsquash>.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <https://opensource.org/licenses/MIT>)

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this work by you, as defined in the Apache-2.0 license, shall
be dual licensed as above, without any additional terms or conditions.

Copyright © 2026 [PT Adaptif Sinergi Dinamis](https://adaptif.co.id/).
