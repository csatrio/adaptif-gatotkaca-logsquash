# Task list: optimization (read this first after a context reset)

## Goal (user, 2026-12-03)

1. Make the crate faster by removing code that is too defensive for its cost (the utils crate 0.17.1 is trusted).
2. Reduce memory with selective caching that the user of the crate can choose.
3. Improve algorithms for scalability or speed; fix bugs found on the way.
4. A mode with about 5 files in a folder instead of many.

The design is in this folder: `README.md` (index, audit, questions) and one specification per unit, `01-measure.md`
to `07-small.md`. **Build from those documents; do not redesign.** A deviation is written under "Deviations" below
before it is acted on.

## The user's answers (2026-12-03: "Use all as recommended. and you build this.")

1. Cache default: today's behaviour; `CacheOptions::small()` is opt-in.
2. Unit 05 now (additive, `cache_bytes` stays), not section 15's budget.
3. "5 files" means committed data; pending files are apart.
4. No converter between layouts.
5. Units 05 and 06 ship as 0.5.0.
6. Profiling: `kernel.perf_event_paranoid` is 1 since the answer, so `perf` works.
7. I build it, all seven units, in the order below.

## Rules of the work

- Branch `optimization` (from `lock-free-completion` at `718df0a`). Never push, tag or publish.
- One commit per change (the user approved the specifications, which ask for it). Commit message: `<unit><change>: what`.
- A speed change is kept or reverted by rule K of `01-measure.md` (3% better on a named figure, none 3% worse);
  a reverted one is `git revert`, with its figures in `DESIGN.md` section 8.
- `just verify` before a task is marked done; `just miri` when `segment.rs`, `pool.rs`, `gate.rs`, `snapshot.rs`,
  `words.rs` or `ingest.rs` changed; `just loom` when a modelled module changed.
- No subagents. Questions go to the user in plain text.
- Decisions go to `DESIGN.md` section 8 (numbers 168 to 184 are reserved in the units); user-visible changes to
  `CHANGELOG.md`; `README.md` and `AGENTS.md` where they describe the behaviour.
- Update this file after every task: tick it, write the commit and the figures.

## Tasks

Status: `[ ]` open, `[x]` done, `[r]` reverted by rule K, `[-]` dropped (reason beside it).

### Unit 01: measure (`01-measure.md`)
- [x] 01a `examples/readers.rs`
- [x] 01b `scripts/ab.sh`, and the test of the measure (one binary against itself)
- [x] 01c new benchmarks in `benches/store.rs` (`unindexed`, `segmented`, the table of 1.3)
- [x] 01d `examples/reader_memory.rs`
- [x] 01e decision 168, `DESIGN.md` 16.13, `CLAUDE.md` layout line; `just verify`
- [x] 01f a `pre` criterion baseline of the whole suite and a `perf` profile of the hot benchmarks

### Unit 02: read path (`02-read-path.md`), order R2, R1, R3, R4
- [x] 02-R2 `View` holds the frame state once
- [x] 02-R1 the `follows` flag
- [x] 02-R3 the block memo (`BlockMemo`, `Memoized`, `with_column`, `with_heap_at`); `just miri`
- [x] 02-R4 `FrameRows` takes one view per step and yields a failed view
- [x] 02 docs: decisions 169 to 172, `DESIGN.md` 16.2 and 16.7, `CHANGELOG.md`, `docs/TODO.md`

### Unit 03: scan (`03-scan.md`), order E3, E4, E5, E1, E2, E6, E7
- [x] 03-E0 errors built only when they are returned (`ok_or_else` on the decode paths; found by the profile)
- [x] 03-E3 scratch buffers (`symbols_into`)
- [x] 03-E4 verdict memo
- [x] 03-E5 fold memo
- [x] 03-E1 early returns, `may_match_range`
- [x] 03-E2 range as a check
- [x] 03-E6 top of the order in `search_page`
- [x] 03-E7 `count_unit`
- [x] 03 docs: decisions 173 to 175, `DESIGN.md` 6.5, `CHANGELOG.md`

### Unit 04: zstd (`04-zstd.md`)
- [x] 04-Z1 one compressor per encoded file
- [r] 04-Z2 one decompressor per thread
- [x] 04 gate `zstd-calls`, decisions 176 and 177, docs

### Unit 07: small fixes (`07-small.md`)
- [x] 07-F1 `lookup_word` through the chains
- [x] 07-F2 a reload reads only the new words
- [x] 07 docs: decisions 183 and 184
- [x] 07-F3 `varint::get` is always inlined (found while unit 05 was built; decision 187)

### Unit 05: cache options (`05-cache.md`)
- [x] 05-C1 kinds
- [x] 05-C2 the store limit (`StoreCache`, `Cells`); `just miri`
- [x] 05-C3 indexes on demand
- [x] 05 docs: decisions 178 to 180, `README.md`, `AGENTS.md`, `CHANGELOG.md`, `DESIGN.md`; memory figures

### Unit 06: packed layout (`06-packed.md`)
- [x] 06a manifest format 3, `StoreLayout`, create and open
- [x] 06b `SegmentReader::open_at`, `FileBytes::open_range`, the index and table ranges
- [x] 06c the packed commit, reload, `build_indexes`, `disk_bytes`
- [x] 06d tests of the matrices; both feature sets; `just miri`
- [x] 06 docs: decisions 181 and 182, `README.md`, `AGENTS.md`, `CHANGELOG.md`, `DESIGN.md` 7 and 16.12

### End
- [x] version 0.5.0 in `Cargo.toml`, `AGENTS.md` ("This guide describes"), `CHANGELOG.md`
- [x] `just verify`, `just miri`, `just loom`; `REPORT.md` in this folder for the user

## Progress log

(newest last: date, task, commit, figures)

- 2026-12-03 01a to 01d: commit "01: examples readers and reader_memory, scripts/ab.sh, and the benchmarks".
  The measure against itself (`scripts/ab.sh 7 /tmp/readers-pre /tmp/readers-pre -- 5 4 row sealed`): ratio 1.0032,
  not separated; values 1.28 to 1.34 M reads/s. `page` spreads about 10% (2,780 to 3,160): use it with care.
- 2026-12-03 01f: `perf` works. Profiles taken with `perf record <bench binary> --bench --profile-time 3 <filter>`
  include the building of the store, so they only confirm: `phrase` spends its time in `tokenizer::symbols`,
  `varint::get` and malloc.
- 2026-12-03 02-R2: KEPT. `readers 5 4 row sealed` 1.0402, separated (medians 1,295,733 and 1,347,778); `read/hydrate one random row` 0.9541 and 0.9508; `hydrate 100 consecutive rows` 0.9531 and 1.0145. `just verify` green.
- 2026-12-03 02-R1: KEPT. `readers 5 4 row sealed` 1.0555 separated (medians 1,488,841 and 1,571,486); `row writable` 1.0429 separated; `read/hydrate one random row` 0.9937, 0.9973 (one thread: no gain, as expected). `just verify` green.
- 2026-12-03 02-R3: KEPT, with a deviation (below). `search/page of 50` 0.6329 and 0.6283; `search/time range` 0.6420 and 0.6417; `readers 5 4 page sealed` 1.4979 separated (medians 3,489 and 5,226). Not better: `phrase` 1.03/1.01, `single char scan` 1.03/1.03, `word + equals + range` 1.02/1.02. Row reads: `hydrate one random row` 1.03/1.05, `hydrate 100 consecutive rows` 1.04/1.11, `readers 4 1 row sealed` 0.96. `just verify` green.
- 2026-12-03 02-R4: KEPT (a bug fix, and faster). `read/iterate 10,000 rows` 0.9558 and 0.9594. Tests `rows_yields_the_error_of_a_failed_look_at_the_writer`, `rows_sees_rows_pushed_while_it_iterates`.
- 2026-12-03 02 docs: decisions 168 to 172, DESIGN 16.2 and 16.7, CHANGELOG, docs/TODO.md, CLAUDE.md. `just miri` after R3: pool, gate, snapshot, segment green (segment 80 s); `words` passed its 180 s box while tests were being compiled beside it (untouched code, known to take about 170 s): to be run again alone.
- 2026-12-03 01e: decision 168 and the CLAUDE.md line; the paragraph of DESIGN 16.13 comes with the final figures.
- 2026-12-03 03-E0: KEPT. 34 `.ok_or(Error::..)` became `.ok_or_else(|| ..)` in tokenizer, varint, codec, segment, dataframe, query, index, pending; `clippy::unnecessary_lazy_evaluations` allowed in lib.rs with the reason. `read/hydrate one random row` 0.6334 and 0.6346 (2,925 -> 1,853 ns); `hydrate 100 consecutive rows` 0.6622, 0.6741; `search/phrase` 0.6529, 0.6719; `single char scan` 0.6316, 0.6391; `readers 4 1 row sealed` 1.2754 separated. `tokenizer/encode 1000 JSON strings` 1.04 in both rounds: its code is not touched (K5).
- 2026-12-03 03-E3: KEPT. `search/phrase` 0.4785, 0.4803 (35.7 -> 17.1 ms); `single char scan` 0.4955, 0.4996; `scan/word (no index)` 0.4715, 0.4730; `scan/equals level (no index)` 0.6372, 0.6393; `scan/word ci (no index)` 0.8629, 0.8591. (The commit also makes the 15 eager errors of mapped.rs and store.rs lazy.)
- 2026-12-03 03-E4: KEPT. `scan/equals level = ERROR (no index)` 0.4051, 0.4112 (4.19 -> 1.70 ms). Not worse: `scan/word (no index)` 1.0020, 0.9941; `phrase` 0.9589, 0.9564; `single char scan` 0.9219, 0.9355. First try (trial of 4,096 lookups, the off test inside `get`) cost the distinct-string scans 3 to 5%; the trial is 1,024 and a memo that is off costs one branch. Tests: `scans_agree_with_a_filter_over_the_decoded_rows` (a plain test over 12 queries, not a proptest), `a_memo_keeps_repeated_cells_and_gives_up_on_distinct_ones`, `a_verdict_is_not_remembered_for_a_skipped_entry`.
- 2026-12-03 03-E5: KEPT. `scan/word, case-insensitive (no index)` 0.2052, 0.2005 (90.3 -> 18.1 ms); `scan/word (no index)` 1.0061, 0.9998. Deviation: the fold memo is per filter (in `Verdicts`), not one per evaluation: two case-insensitive filters fold against different words.
- 2026-12-03 03-E1: KEPT. Fixed alignment: `search/word + one hour (10 segments)` 0.6999 (28.3 -> 19.8 us); `word 'rejected' in msg` 0.9966; `word, case-insensitive` 0.9993. Normal build: one hour 0.8341, 0.8806; whole-day 0.92; word + equals + range 0.97, 0.95.
- 2026-12-03 03-E2: KEPT (fixed alignment). `search/word 'user7' + whole-day range` 0.0214, 0.0215 (197.9 -> 4.2 us); `word + equals + range` 0.9425, 0.9446; `time range` 1.01, 1.01; `word + one hour (10 segments)` 1.0774, 1.0233 (its word is in 1 row of 8, so the range stays a list).
- 2026-12-03 03-E6: KEPT (fixed alignment). New benchmark `search/page of 50, sorted by a key in no order` 0.3006, 0.3188 (1.51 -> 0.45 ms); `page of 50, sorted by id` 0.9345, 0.9625. Deviation: before selecting, one pass tells whether the rows are already in the order or in its reverse (then they are truncated, or reversed and truncated); without it the page by id was 7 to 13% slower, since the full sort recognised that run.
- 2026-12-03 03-E7: KEPT (fixed alignment). `search/equals level = ERROR` 0.5905, 0.5782 (35.2 -> 20.3 us); `word 'rejected' in msg` 0.6268, 0.6290; `word in JSON 'line'` 0.6148, 0.6205. Shape: `evaluate_unit` gives the base and the rows of the unit; `search_unit` maps them, `count` takes the length.
- 2026-12-03 03 docs: decisions 173 to 175 in DESIGN section 8, 6.5, the utils row of section 10, CHANGELOG. Decisions 185 (E0) and 186 (fixed alignment) are written with the final documents.
- 2026-12-03 04-Z1: KEPT (fixed alignment). `store/commit 20k rows with indexes (zstd 3)` 0.6707, 0.6717 (136.2 -> 91.4 ms); `(zstd 19)` 0.9845, 0.9910 (1.21 -> 1.19 s: the compression itself); `build_indexes (4 segments)` 1.0176, 1.0061. Test `codec::tests::a_kept_compressor_writes_the_same_bytes`.
- 2026-12-03 04-Z2: NOT KEPT (never committed; fixed alignment): `read/hydrate one random row (cache_bytes 0)` 0.9987, 1.0093; `open_read_only (10 segments)` 0.9974, 0.9893; `open_read_only (100k rows)` 0.9835, 1.0291; `build_indexes` 0.9896, 0.9848. A decompression context costs nothing that shows. Also: zstd gives no bytes and no error for an empty input, where the specification's input matrix said an error.
- 2026-12-03 04 gate: `just zstd-calls` (compress only, since Z2 is not kept) in `just check`; decisions 176 and 177; DESIGN 16.8; CHANGELOG; CLAUDE.md commands.
- 2026-12-03 07-F1: KEPT (fixed alignment). New benchmark `search/lookup_word (sealed)` 0.5103, 0.5082 (130 -> 66 ns). `WordTable::lookup` is test-only now.
- 2026-12-03 07-F2: DONE (no benchmark: its test counts bytes). `a_reader_that_missed_commits_reads_only_the_new_words`: the reload reads exactly `heap_bytes(now) - heap_bytes(at open)` from heap.bin; `heap_records_decode_from_a_committed_length`.
- 2026-12-03 07 docs: decisions 183 and 184, DESIGN 14.7, CHANGELOG.
- 2026-12-03 07-F3: KEPT (fixed alignment). Cause of a 2.6 times slower indexed search in the tree of unit 05: the compiler no longer inlined `varint::get` into `SegmentIndex::postings` (perf: 37% `postings`, 20% `varint::get`). `#[inline]` did not help (1.000, 0.998); `#[inline(always)]` did: with unit 05 `word 'rejected' in msg` 0.3955 (27.7 -> 10.9 us), `equals level = ERROR` 0.3823, `word in JSON 'line'` 0.3838. Without unit 05: `hydrate one random row` 0.8873, 0.9007; `hydrate 100 consecutive rows` 0.8792, 0.8909; `phrase 'in 5'` 0.7969, 0.8113; `word 'rejected'` 1.0025, 1.0001; not on its path: `tokenizer/encode` 1.04, 1.04, `push_row x1000 (in memory)` 1.02, 1.03. `just verify` green. Helper `/tmp/lsq/inl.sh` (the tree without and with `/tmp/lsq/varint.patch`).
- 2026-12-03 05 (C1 to C3, one commit): DONE. Default not slower (fixed alignment, two rounds): `read/hydrate one random row` 0.9820, 0.9672; `(cache_bytes 0)` 1.0033, 0.9992; `open_read_only (10 segments)` 1.0047, 1.0004; `search/page of 50, sorted by id` 1.0066, 0.9757; `word 'rejected' in msg` 0.9990, 1.0078; `equals level = ERROR` 0.9927, 1.0071; `readers 5 4 row sealed` 1.0033 not separated. New `read/open_read_only (10 segments, indexes on demand)`: 0.769 ms against 8.93 ms at open. Memory (`reader_memory`, 2,000,000 rows, 200 segments, max resident, 3 runs, medians): default 529,572 KiB, small 73,060 KiB, tiny (4 MiB) 11,796 KiB; on 100,000 rows default 30,180 and small 30,248 (the store never reaches 64 MiB), tiny 10,208. `just verify` green (306 and 270 tests), `just miri` green (segment group about 80 s).
- 2026-12-03 06 (a to d, one commit): DONE. Default layout not slower (fixed alignment, two rounds): `store/commit 20k rows with indexes (zstd 3)` 0.9704, 0.9927; `read/open_read_only (10 segments)` 0.9963, 0.9906; `read/hydrate one random row` 0.9197, 0.9395; `(cache_bytes 0)` 1.0013, 0.9990. Packed, recorded: commit 87.1 and 87.5 ms (files 86.4, 88.4); open of 10 segments 8.78, 8.77 ms (files 8.65, 8.60); a row 1,735 and 1,835 ns (files 1,711, 1,748). Tests: 14 new (321 with `mmap`, 284 without). `just verify` green; `just miri` green; `rg set_len src/store.rs`: `heap.bin` and the pending lock file only.
- 2026-12-03 End: version 0.5.0 (`Cargo.toml`, `Cargo.lock`, `AGENTS.md`, `README.md`, `CHANGELOG.md`). `just loom` green (67 s). `cargo +1.85 check --all-targets` type-checks with and without default features; `cargo xwin check` type-checks with `/usr/lib/llvm-18/bin` on the PATH. Whole suite, `718df0a` against the end (fixed alignment, the quiet run): indexed searches 0.10 to 0.11, phrase 0.20, single char scan 0.22, page by id 0.40, word + equals + range 0.52, time range 0.68, one row 0.76, 100 rows 0.67, commit zstd 3 0.87, build_indexes 0.87, push_row 1.01 to 1.02, ingest 1.00, tokenizer encode 1.04. Default build, `search` group, two rounds: indexed 0.12 to 0.14, phrase 0.23 and 0.21, single char 0.19, page by id 0.33 and 0.32. Two of five runs were disturbed and not used. `DESIGN.md` 16.13, `REPORT.md`.

## Deviations

(dated; what the specification said, what was done, why)

- 2026-12-03, 01d: `examples/reader_memory.rs` builds its store in a run of its own (`build <folder>`), and reads in
  another (`default <folder>`): in one process the peak memory would be the writer's.
- 2026-12-03, 01b: one binary against itself came out "separated" once with 5 runs of 2 s (ratio 1.0144). With the
  real settings (7 runs of 5 s) it is not. Rule K needs the ratio *and* the separation, so 1.4% never decides.
- 2026-12-03: criterion baselines are taken per change with a filter (the named figures), not of the whole suite.
- 2026-12-03, 02-R3: (a) the specification gave every read a memo. A memo costs the read of one row (one cell per
  block) and gains it nothing, so `with_blocks(Prefetch::Block, ..)` has none (`BlockMemo::for_read`). (b) `heap_index`
  and `heap` are one call, `BlockMemo::heap(pick, fetch, f)`. (c) **Kept although two row figures are 3% worse in
  criterion**, on this evidence that the loss is where the compiler placed unrelated hot code (`decode_with`,
  `varint::get`), not work added: per row read 18,430 instructions before and 18,507 after (+0.4%), the same branch
  and L1 misses, but 9,540 and 9,948 cycles (`perf stat`, readers 12 s minus 2 s, 1 thread); and with both versions
  built with `-C llvm-args=-align-all-functions=6 -C llvm-args=-align-all-nofallthru-blocks=5` the changed code is
  1.5% *faster* on the same figure (`ab.sh 7`, medians 425,573 and 431,850, separated). Rule K's "3% worse" cannot
  tell this from a real loss; from here on a row figure that is worse is checked with instructions per read first.
- 2026-12-03, found by the profile: `core::ptr::drop_glue::<Error>` is 6 to 8% of a row read and 4% of a phrase scan.
  `x.ok_or(Error::Corrupt(..))?` builds the error for every word and drops it (the eager form the Rust simplifier
  page warns of). New task 03-E0: the lazy form on the decode paths.
- 2026-12-03, from 03-E1 on: **criterion figures are taken from builds with fixed alignment**
  (`RUSTFLAGS="... -C llvm-args=-align-all-functions=6 -C llvm-args=-align-all-nofallthru-blocks=5"`, target
  directory `target/aligned`; helper `/tmp/lsq/al.sh "<filter>"`: stash, save baseline, pop, compare twice). Reason:
  `search/word 'rejected' in msg` measured 1.35 worse for E1 in the normal build (16.3 -> 22.0 us) and 0.9966 with
  fixed alignment; the same benchmark had flipped between 16 and 22 us for code that did not change. The default
  build's figure moves with where the linker puts the code, which a 3% rule cannot live with.
- 2026-12-03, 07-F3: not in any specification. While C1 to C3 were measured, every indexed search was 2.6 times
  slower with the default options; the unit 05 code is not on that path. Fixed where the cause is (`varint.rs`),
  as a commit of its own before unit 05, whose work waited in `git stash` meanwhile.
- 2026-12-03, 05: (a) C1, C2 and C3 are one commit, not three: the previous session built them in one tree, and they
  are settings with one rule ("the default is not slower"), measured together. (b) `SegmentReader::open` did not
  gain a parameter: a reader starts with a cache of its own and `with_cache` puts it under the store's, so the
  many callers in tests stay as they are; `open_read_only` is not slower for it. (c) The specification asked that
  `small` use less memory than the default on the store of `reader_memory`. On its 100,000 rows it does not (the
  blocks never reach 64 MiB), so `build` takes a row count and the figure is taken on 2,000,000 rows; a mode `tiny`
  (4 MiB) shows the limit on the small store. (d) The list of API changes of 0.5.0 in `DESIGN.md` (as 16.11) is
  written once, with unit 06, at the end.
- 2026-12-03, 06: (a) one commit for 06a to 06d: the manifest, the reader and the commit do not compile apart.
  (b) `PackFile` is in `segment.rs` (it uses the pool's slots, which stay private there), and a packed reader holds
  an `Arc<PackFile>` in place of the flag `owns_slot`: the pack file is then closed when its last reader goes, not
  when the store goes while frames still read. (c) No `PackWriter` type: two functions of the file system
  (`open_pack_writer`, `append_part`), since `io_impl!` makes methods, not types. (d) Tests: the specification's
  `results_do_not_depend_on_the_layout` and `a_reader_follows_a_packed_writer` are
  `search_matches_the_ground_truth_in_every_state_in_a_packed_folder` (the existing scenario of writer, following
  reader, seal and reopen, run packed with compressed, plain and on-demand indexes and in memory mode);
  `an_old_version_refuses_a_packed_folder` is the version assertions inside `format_2_is_written_unchanged`; the
  three fault tests are one, `a_failed_packed_commit_leaves_stale_bytes_that_the_next_overwrites`, which fails every
  write and rename of a commit and of a seal in turn (the heap, both pack files, the table, the manifest), plus
  `stale_bytes_of_a_pack_file_are_not_part_of_the_store`. **Not tested: a failing `sync_all`** (the test file system
  injects failures into writes and renames only). `a_block_outside_its_part_is_corrupt` runs on a reader made by hand
  (no zstd), so Miri runs it. (e) Opening a packed folder with the published 0.4.0 was not done by hand; the test
  asserts the version field that 0.4.0 compares.
