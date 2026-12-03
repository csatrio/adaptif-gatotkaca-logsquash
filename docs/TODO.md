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
- **`Frame::len`, `is_empty` and `pending_rows` count a failed view as 0 rows** (decision 172): they return no
  `Result`, so a read-only store that cannot pick up a commit reads as empty, and `commit_if_full` sees nothing to
  commit. `Frame::rows` no longer ends silently for this reason. Open: `try_` variants, which add public methods.

## Platforms

Linux x86_64 ran `just verify`, `just miri` and `just loom` green on 2026-12-03 (the time of each Miri group and loom
binary is in `DESIGN.md` 16.14); macOS on Apple silicon ran them during the 0.4.0 work. Windows is type-checked only (`cargo xwin check`, decision 123).

- **Windows and the packed layout (0.5.0, `DESIGN.md` decision 182): not verified.** A packed folder is appended to and
  written above its committed length while another process may have a range of `indexes.bin` mapped (a plain index,
  `compress_indexes: false`, or the word table of a sealed folder). Whether Windows allows that write is not checked.
  The test to run there by hand: `cargo test search_matches_the_ground_truth_in_every_state_in_a_packed_folder` (its
  second scenario has plain indexes and a reader that follows the writer).
