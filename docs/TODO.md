# TODO

Work that was started and deliberately left for a later session. Each item says where it stopped, so nobody has to
find out again. Remove an item when it is done; design decisions go to `DESIGN.md` section 8, not here.

## Speed work not done

Larger than the defensive costs the plan `lock-free-completion` looked for (its D8), so not tried. Measure first with
something quieter than the 8-reader contention figure (decision 163).

- **Short words in shared blocks** (`words.rs`): each word is one allocation of its own, one of the two reasons 16.9
  gives for a new word costing about twice what it did in 0.2.2, and for the memory per word. Start at `Words` and its
  writer.
- **The missing blocks of an async read loaded together** (`segment.rs`, `Pinned::load`): it awaits `pin_column` and
  `pin_heap` one block after another.
- **A waiting `IngestWriter::flush` woken** (`ingest.rs`, `Shared::wait`): it yields `WAIT_YIELDS` times and then
  parks for `WAIT_SLEEP` (1 ms) between looks at the counters, and nobody unparks it; the ingest thread could wake it
  when the rows it waits for are through.
- **`MappedSource::range` chunk by chunk** (`pending.rs`, `impl RowSource for MappedSource`): a range query over
  pending rows calls `cell` once per row; reading the cells of a column a chunk at a time would leave out the
  per-row lookup.

## Memory not bounded yet

Found while the commit and the cache were bounded (`DESIGN.md` decisions 215 and 216, 2026-12-26). None is a leak; each
is held for a reason and has no limit of its own.

- **A commit holds one segment file whole** (`segment::encode_segment` returns a `Vec<u8>`, the file systems take
  whole files): at most the pending bytes. Writing it block by block needs an appending write in `FileSystem` and
  `AsyncFileSystem`.
- **Indexes loaded at open** (`IndexCache::AtOpen`, the default): every compressed index file of a store,
  decompressed, for as long as the store is open, outside `store_bytes` and `CacheBudget`. Making `OnDemand` the
  default would bound it; it changes when a damaged index file is reported (the query, not the open), so it is the
  user's decision.
- **An index on demand that is larger than `cache_bytes`** is used and not kept: every query loads it again.
- **The index of pending rows** (`Pending::index`): one raw index per frame, rebuilt by the first search after a
  push, kept until the commit, not counted in `cached_bytes`.
- **The words of a store** (section 15 of `DESIGN.md`, planned): about 50 bytes a word in every store that has the
  folder open.
- **The dedup map of a writer** (`dedup_entries`, 4,000,000 entries of about 40 bytes a frame at most), reset by a
  commit.
- **`build_indexes` reads a segment whole** before it builds its index, and an async query pins every block it reads
  of one segment.
- **A zstd context is sized by the largest block**: 18 MiB at level 19 for the default 1 MiB blocks, 85 MiB for
  blocks of 16 MiB and more (`row_heap_block_bytes`, `heap_block_bytes`). `Compressor::wide` caps it for index files
  only, because a capped table changes the bytes of a block.

## Platforms

Linux x86_64 ran `just verify`, `just miri` and `just loom` green on 2026-12-03 (the time of each Miri group and loom
binary is in `DESIGN.md` 16.14); macOS on Apple silicon ran them during the 0.4.0 work. Windows is type-checked only (`cargo xwin check`, decision 123).

- **Windows and the packed layout (0.5.0, `DESIGN.md` decision 182): not verified.** A packed folder is appended to and
  written above its committed length while another process may have a range of `indexes.bin` mapped (a plain index,
  `compress_indexes: false`, or the word table of a sealed folder). Whether Windows allows that write is not checked.
  The test to run there by hand: `cargo test search_matches_the_ground_truth_in_every_state_in_a_packed_folder` (its
  second scenario has plain indexes and a reader that follows the writer).
