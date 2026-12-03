# Unit 04: zstd contexts that are kept

**Status:** specified, not built. Nothing here was compiled or run.

**Scope.** Every call of `zstd::bulk::compress` and `zstd::bulk::decompress` in `src/` makes and frees a zstd context.
This unit keeps the context: one compressor per encoded file (Z1), one decompressor per thread (Z2). Two commits
under rule K of unit 01. The bytes written do not change. Out of scope: the zstd level, dictionaries, streaming,
the zero-filled read buffers of `FileHandle::read_exact_at` (a public trait).

**Decisions it rests on.**
- User, 2026-12-03: performance work beyond the four defensive costs is wanted.
- User (decision 163): no public API or format change. Kept.
- Mine: a thread-local decompressor (Z2). What the version without it costs is in "Rejected".

**Depends on:** unit 01 (figures). **Owns:** `src/codec.rs` (two functions added), the zstd calls of `src/segment.rs`,
`src/store.rs` and `src/index.rs`.

**Facts** (commit `718df0a`; `zstd` 0.14.4 in `Cargo.lock`):
- `zstd-0.14.4/src/bulk/mod.rs`: `compress(data, level)` is `Compressor::new(level)?.compress(data)` and
  `decompress(data, capacity)` is `Decompressor::new()?.decompress(data, capacity)`: a new context per call.
- `zstd-0.14.4/src/bulk/compressor.rs`, `Compressor::compress(&mut self, data)`: one frame per call through
  `compress2`; a failed frame resets the session. `Compressor<'static>` is what `Compressor::new` returns.
- Call sites: `BlockWriter::put` and the index of `encode_segment` (`src/segment.rs`), `encode_heap_blocks` and
  `decode_heap` (`src/store.rs`), `SegmentReader::unpack` and `SegmentReader::open` (`src/segment.rs`),
  `compress_index` and `SegmentIndex::open` (`src/index.rs`).
- `encode_segment` compresses one block per column per 4,096 rows plus the row-heap blocks: 20,000 rows of 5 columns
  are 25 column blocks and a few row-heap blocks, each with a context of its own.
- **Unverified:** how much of `store/commit 20k rows` (102 ms at level 3 on this machine) and of a cold block read is
  context set-up. zstd sizes a compression context by level and input size and zeroes its tables; at level 19 the
  tables are larger. Rule K decides; `perf record` would show it (unit 01, 2.2).
- **Unverified:** that zstd leaves a decompression context reusable after a failed frame. The design does not rely on
  it (D3).
- **Relied on, checked by a test of this unit:** zstd's output depends on the parameters and the input, not on what
  the context compressed before.

## 1. Interfaces and data

```rust
// src/codec.rs

/// A zstd compressor that is kept for the blocks of one file: the context is made once.
pub(crate) struct Compressor(zstd::bulk::Compressor<'static>);

impl Compressor {
    /// A compressor for `level` (0 is zstd's default, as for `zstd::bulk::compress`).
    pub(crate) fn new(level: i32) -> std::io::Result<Self>;
    /// One frame holding `raw`: the bytes `zstd::bulk::compress(raw, level)` gives.
    pub(crate) fn compress(&mut self, raw: &[u8]) -> std::io::Result<Vec<u8>>;
}

/// `raw_len` bytes from the zstd frame `comp`, with the decompressor of the calling thread. Fails as
/// `zstd::bulk::decompress(comp, raw_len)` fails (the frame is damaged, or holds more than `raw_len` bytes).
pub(crate) fn decompress(comp: &[u8], raw_len: usize) -> std::io::Result<Vec<u8>>;
```

```rust
// src/codec.rs, private
thread_local! {
    /// The decompressor of this thread, made by its first block read and kept until the thread ends. `None` before
    /// that and after a frame that failed.
    static DECOMPRESSOR: RefCell<Option<zstd::bulk::Decompressor<'static>>> = const { RefCell::new(None) };
}
```

Ownership: a `Compressor` is owned by the function that encodes one file and dropped with it. The thread-local is
owned by its thread; its destructor frees the context at thread exit. Neither is shared.

## 2. Behaviour

### 2.1 Z1: compression

- C1. `BlockWriter` gets a field `compressor: Compressor` in place of `level`. `encode_segment` builds it with
  `Compressor::new(options.zstd_level)?` and compresses the segment index with `writer.compressor.compress(&raw)?`
  too (the last block of the file).
- C2. `encode_heap_blocks` makes one `Compressor` before its loop and uses it for every heap block.
- C3. `compress_index` (`src/index.rs`) compresses one buffer: it makes a `Compressor` and uses it once. (Kept on
  the same type so that `zstd::bulk::compress` appears nowhere; see the gate.)
- C4. An error of `Compressor::new` or `compress` is an `io::Error`, which the callers already turn into `Error::Io`
  with `?`.

### 2.2 Z2: decompression

```rust
pub(crate) fn decompress(comp: &[u8], raw_len: usize) -> io::Result<Vec<u8>> {
    DECOMPRESSOR
        .try_with(|cell| {
            // D1: the cell is borrowed only inside this function, which calls nothing that comes back here, so it is
            // free. Should it not be, the frame is decompressed with a context of its own.
            let Ok(mut slot) = cell.try_borrow_mut() else { return zstd::bulk::decompress(comp, raw_len) };
            // D2: made at the first use on this thread
            let mut decompressor = match slot.take() {
                Some(decompressor) => decompressor,
                None => zstd::bulk::Decompressor::new()?,
            };
            let raw = decompressor.decompress(comp, raw_len)?;
            // D3: put back only after a frame that decoded. After a failure the context is dropped, so the next
            // frame gets a new one whatever zstd left in this one.
            *slot = Some(decompressor);
            Ok(raw)
        })
        // D4: the thread is ending and its thread-locals are gone
        .unwrap_or_else(|_| zstd::bulk::decompress(comp, raw_len))
}
```

- Call sites: `SegmentReader::unpack`, `SegmentReader::open`, `decode_heap`, `SegmentIndex::open` call
  `crate::codec::decompress` and keep their `map_err(|_| Error::Corrupt(..))` with today's messages.
- No `.await` lies inside `decompress` and the borrow ends before it returns, so an asynchronous read that moves
  between threads between two blocks uses the decompressor of whichever thread it is on.
- Memory: one zstd decompression context for every thread that has read a block, until that thread ends.
  `ZSTD_DCtx` is a fixed-size structure; **its size is to be measured when Z2 is built** (print
  `zstd::zstd_safe::DCtx::create().sizeof()` once in the test of part 5 and write the figure into `DESIGN.md`;
  expected about 100 KiB). A one-shot decompress writes into the destination and keeps no window in the context.
- Cost per block: no context allocation or initialisation.

### 2.3 Rejected

- **A decompressor per read call** (held by `Memoized` and `Pinned` of unit 02): no thread-local, but a read of one
  row makes a context whenever it has to decompress, which is the cold read this unit is for.
- **A pool of contexts in the store**: a shared structure on the read path, against "reads take no lock" and for no
  gain over one per thread.
- **Nothing**: costs what rule K measures; if neither Z1 nor Z2 reaches 3% on a named figure, both are reverted and
  that is the finding.

## 3. Invariants and failure analysis

- **I1.** A file encoded with a kept compressor is byte for byte the file encoded with one context per block.
  Guarded by `codec::tests::a_kept_compressor_writes_the_same_bytes` and by the existing tests that compare segments
  written from a memory buffer and from a mapped buffer.
- **I2.** `decompress` returns the bytes `zstd::bulk::decompress` returns, or an error where that returns one.
- **I3.** A decompression context that saw a failed frame is never used again (D3).

No `unsafe` (the zstd crate's own aside), no lock, no state shared between threads.

Input matrix for `decompress` (the bytes come from files that may be damaged; the checksum of the compressed bytes was
checked by the caller before, except for `SegmentIndex::open`, which has none over the compressed bytes):

| Input | Outcome |
|---|---|
| a frame that is cut off or altered | `Err`; the caller returns `Error::Corrupt`; the context is dropped (D3) |
| a frame that decodes to more than `raw_len` bytes | `Err` ("Destination buffer is too small"), as today |
| a frame that decodes to fewer than `raw_len` bytes | `Ok` with the shorter buffer, as today; the callers check lengths where they depend on them (`decode_column`, `Index::decode`, `decode_heap`) |
| `raw_len` huge from a damaged header | zstd allocates the size the frame records when it records one (`Decompressor::decompress`), else up to `raw_len`: as today, not changed here |
| an empty `comp` | `Err`, as today |

Failures and their destinations: every `io::Error` is returned; the two fallbacks (D1, D4) are not failures, they
decompress the same frame another way.

## 4. Integration

- `src/codec.rs`: `Compressor`, `decompress`, the thread-local. The module documentation gains a paragraph.
- `src/segment.rs`: `BlockWriter` (C1); `unpack` and `open` call `codec::decompress`.
- `src/store.rs`: `encode_heap_blocks` (C2), `decode_heap`.
- `src/index.rs`: `compress_index` (C3), `SegmentIndex::open`.
- `examples/` and `benches/` call no zstd function of their own that this unit must change (`rg -n 'zstd::' examples benches` to confirm; an example that measures zstd itself keeps its direct calls).
- No manifest, format or public change; no migration. `Cargo.toml` unchanged (`zstd::zstd_safe` is the re-export of
  the dependency already there).
- `DESIGN.md`: 16.8 gains "one compressor per encoded file"; 16.7 gains "one decompressor per reading thread" with
  the measured context size; 15.2's table gains the row "zstd decompression context, per reading thread". Decisions
  when built: **176** (Z1), **177** (Z2), each with its figures.
- `CHANGELOG.md`: a "Changed" line per kept change.

## 5. Verification

Named figures of rule K:

| Change | Figures |
|---|---|
| Z1 | `store/commit 20k rows with indexes (zstd 3)`, `store/commit 20k rows with indexes (zstd 19)`, `store/build_indexes (4 segments)` |
| Z2 | `read/hydrate one random row (cache_bytes 0)`, `read/open_read_only (100k rows)`, `store/build_indexes (4 segments)` |

Tests:

- `codec::tests::a_kept_compressor_writes_the_same_bytes` — I1: for levels 1, 3 and 19 and six inputs (empty, one
  byte, 4 KiB of one value, 64 KiB of a counter, 1 MiB of pseudo-random bytes, 1 MiB of text), compressing them in
  order with one `Compressor`, and again in reverse order with another, gives for each input the bytes
  `zstd::bulk::compress` gives. Fails if zstd's output ever depends on the history of a context.
- `codec::tests::decompress_matches_the_one_shot_call` — I2: the same inputs round-trip; a frame cut in half fails;
  **after that failure** the next good frame on the same thread decodes (guards D3); a `raw_len` one byte too small
  fails.
- `codec::tests::decompress_works_on_a_thread_that_is_ending` — D4: a thread-local with a destructor that calls
  `decompress` (registered before `DECOMPRESSOR` is first used on that thread, so it is destroyed after it):
  the call returns the right bytes. If the order of destruction cannot be forced on the platform, the test asserts
  only that the call does not panic, and says so.
- `codec::tests::two_threads_have_two_decompressors` — 8 threads decompress different frames 1,000 times each and
  compare: no cross-talk.
- Existing: `segment::tests::corruption_is_detected`, the round-trip tests and the byte-identical segment tests pass
  unchanged.

These tests call zstd, which Miri cannot run: each carries `#[cfg_attr(miri, ignore = "zstd is foreign code")]`.

Peak memory: `/usr/bin/time -v target/release/examples/commit_memory commit` before and after Z1 (three runs, the
median), reported with the figures; it must not rise by more than 1%.

## 6. Gates

- `just verify`.
- A new line in `scripts/check_locks.sh` is **not** the place. Add to `just check` a recipe `zstd-calls`:
  `! rg -n 'zstd::bulk::(compress|decompress)\(' src -g '!codec.rs'` with the message "zstd: a one-shot call outside
  `src/codec.rs` makes a context per block; use `codec::Compressor` or `codec::decompress`". A hit means a new call
  site went around the kept contexts. (`src/codec.rs` holds the two fallbacks.) The search covers the test modules
  too: a test that needs a frame makes it with `codec::Compressor`. Add the recipe to the table of commands in
  `CLAUDE.md`.
