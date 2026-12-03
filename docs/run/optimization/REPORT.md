# Report: the branch `optimization`, 2026-12-03

## The outcome

All seven units are built, on the branch `optimization` (26 commits from `718df0a`). Nothing was merged, pushed,
tagged or published. `Cargo.toml` says 0.5.0.

1. **Faster.** Indexed searches take about an eighth of their time, scans a fifth, a sorted page a third, a row read
   three quarters, a commit at zstd level 3 seven eighths. Writing rows is unchanged. The table is below.
2. **Less memory, chosen by the caller.** `StoreOptions::cache` (`CacheOptions`): which kinds of block are kept, a
   limit for the whole store, index files loaded at open or on demand. The default keeps what 0.4.0 kept. A reader of
   2,000,000 rows in 200 segments: 517 MiB with the default, 71 MiB with `CacheOptions::small()`, 11.5 MiB with a
   limit of 4 MiB. A store of 10 segments opens in 0.77 ms with indexes on demand, 8.9 ms without.
3. **Algorithms and bugs.** A range is checked on the rows an index left, a sorted page orders only what it returns,
   a count builds no row numbers, a scan remembers its verdict per distinct string. One bug fixed: `Frame::rows`
   ended silently when a read-only store failed to pick up a commit of its writer (it now yields the error).
4. **Five files.** `StoreOptions::layout: StoreLayout::Packed`: `manifest`, `lock`, `heap.bin`, `segments.bin`,
   `indexes.bin`, however many commits. Same bytes, same speed, same results as separate files. It is a new manifest
   format (3): 0.4.0 and older refuse such a folder. The default layout is unchanged and written as before.

The audit of "too defensive" code found nothing to remove in the modules that use the utils crate (`README.md` of
this folder says why); the time was in the read path and in how queries are computed.

## The figures

Start of the branch against its end, the whole suite, Linux x86_64 (AMD Ryzen 5 7520U). A ratio is end over start:
lower is faster. `DESIGN.md` section 16.13 has the same table with the benchmarks that are new, and each change has
its own before and after in decisions 169 to 187.

| Benchmark | start of the branch | end | ratio (fixed alignment) | ratio (default build, two rounds) |
|---|---|---|---|---|
| `dataframe/push_row x1000 (in memory)` | 2.88 ms | 2.95 ms | 1.02 | - |
| `dataframe/push_row x1000 into a store (mapped pending buffer)` | 3.74 ms | 3.77 ms | 1.01 | - |
| `dataframe/push_row x1000 into a store (memory pending buffer)` | 2.99 ms | 3.03 ms | 1.01 | - |
| `ingest/4 senders x 25,000 rows, then close` | 367 ms | 366 ms | 1.00 | - |
| `read/hydrate 100 consecutive rows` | 195 us | 130 us | 0.67 | - |
| `read/hydrate one random row` | 2.37 us | 1.80 us | 0.76 | - |
| `read/open_read_only (100k rows)` | 4.81 ms | 4.74 ms | 0.98 | - |
| `search/equals level = ERROR` | 192 us | 20.0 us | 0.10 | 0.13, 0.13 |
| `search/page of 50, sorted by id` | 828 us | 328 us | 0.40 | 0.33, 0.32 |
| `search/phrase 'in 5'` | 58.6 ms | 11.9 ms | 0.20 | 0.23, 0.21 |
| `search/prefix suggestions 'rej'` | 160 ns | 162 ns | 1.01 | 1.01, 1.00 |
| `search/single char scan '_'` | 54.0 ms | 11.8 ms | 0.22 | 0.19, 0.19 |
| `search/time range (text bounds)` | 13.5 us | 9.14 us | 0.68 | 0.65, 0.62 |
| `search/word 'rejected' in msg` | 96.5 us | 10.5 us | 0.11 | 0.14, 0.13 |
| `search/word + equals + range` | 502 us | 263 us | 0.52 | 0.53, 0.50 |
| `search/word in JSON 'line'` | 767 us | 81.0 us | 0.11 | 0.12, 0.12 |
| `search/word, case-insensitive` | 97.1 us | 10.5 us | 0.11 | 0.14, 0.13 |
| `store/build_indexes (4 segments)` | 90.9 ms | 78.7 ms | 0.87 | - |
| `store/commit 20k rows with indexes (zstd 3)` | 101 ms | 87.4 ms | 0.87 | - |
| `tokenizer/encode 1000 JSON strings` | 1.19 ms | 1.24 ms | 1.04 | - |

## What was done in this session, and what was found

The session started with units 01 to 04 and 07 committed, unit 05 parked in `git stash`, and one uncommitted line
in `src/varint.rs` with a comment that claimed it fixed a 2.6 times slower indexed search.

- **That claim was wrong, and the comment is corrected.** With unit 05 in the tree, indexed searches were 2.6 times
  slower with the default options (27.7 against 10.6 us). `#[inline]` on `varint::get` changed nothing (ratios 1.000
  and 0.998). A `perf` profile showed the time in `SegmentIndex::postings` (37%) and in `varint::get` as a function
  of its own (20%): the compiler had stopped inlining it there. `#[inline(always)]` gives the time back (0.40) and
  also speeds up the tree without unit 05 (row read 0.89, phrase 0.80). Commit `4585591`, decision 187.
- **Unit 05** was finished: the test that results do not depend on the cache now runs on both stores, the benchmark
  of an open with indexes on demand was added, the figures were taken. Commit `8064e8e`, decisions 178 to 180.
- **Unit 06** was built from its specification. Commit `0d80139`, decisions 181 and 182. 14 tests.
- **End:** version 0.5.0, `DESIGN.md` 16.13, this report.

## Checks that ran

| Check | Result |
|---|---|
| `just verify` (format, clippy with and without `mmap`, shell lint, `locks`, `unsafe-modules`, `zstd-calls`, tests) | green: 321 tests with `mmap`, 284 without, 4 documentation tests each |
| `just miri` | green after unit 05 and again after unit 06 (the group `segment` about 85 s of its 180 s) |
| `just loom` | green, 67 s in all |
| `cargo +1.85 check --all-targets`, with and without default features | type-checks (rustup installed the 1.85 toolchain for it: it was not there before) |
| `cargo xwin check --target x86_64-pc-windows-msvc --all-targets` | type-checks, with `/usr/lib/llvm-18/bin` on the `PATH` (without it the build of zstd finds no `llvm-ar`) |

## What is not verified, and what differs from the specifications

- **A failing `sync_all` in a packed commit is not tested.** The test file system injects failures into writes and
  renames only; every write and rename of a packed commit and seal is failed in turn.
- **A packed folder was not opened with the published 0.4.0.** A test asserts the version field that 0.4.0 compares.
- **Windows and the packed layout:** type-checked only. Whether Windows lets a writer append to `indexes.bin` while a
  reader has a range of it mapped is not known; the test to run there is in `docs/TODO.md`.
- **`small` does not lower memory on a small store.** The specification asked for that on the 100,000-row store of
  `examples/reader_memory.rs`; its blocks never reach 64 MiB, so default and `small` are equal there (30.2 MiB).
  The example now takes a row count, and the figures above are from 2,000,000 rows.
- **Two figures I could not explain:** the commit at zstd level 3 is 0.87 for the branch but measured 0.67 for its
  change alone; and `tokenizer/encode 1000 JSON strings` reads 1.04 although its code did not change. Both are in
  `DESIGN.md` 16.13 as open.
- **The machine was not quiet:** an editor ran beside every measurement, and two of five whole-suite runs were
  disturbed and thrown away (benchmarks that nothing touched read 1.33 and 1.45 times their earlier value).
- **Units 05 and 06 are one commit each,** not three and four as the specifications asked: unit 05 came out of the
  stash as one tree, and the parts of unit 06 do not compile apart. The other deviations are in `TASKS.md`.
- **Decisions not in any specification:** 185 (errors built only when returned), 186 (criterion figures from builds
  with fixed alignment), 187 (`varint::get` always inlined). No earlier decision was overridden; 163 ("internal
  only") has two exceptions, units 05 and 06, on the user's request.

## For you

- **Review order:** `src/varint.rs` (one attribute); `src/segment.rs` (`StoreCache`, `Cells`, `PackFile`,
  `open_at`, the bounds check in `read_block`); `src/filebytes.rs` (the one new `unsafe` call, `open_range`, and the
  rule at the top of the module); `src/store.rs` (the manifest, `open_segment`, `write_parts`, `build_indexes_in`);
  then `DESIGN.md` decisions 178 to 182 and 187, section 7 and 16.13.
- **Breaking:** code that writes out every field of `StoreOptions` needs `cache` and `layout`. Nothing else.
- **Release:** `CHANGELOG.md` has `## [0.5.0] - 2026-12-03`; change the date if you release on another day.
  `just release` was not run.
- **`/tmp/lsq`** holds the helper scripts and logs of the work; nothing in the repository depends on it.
