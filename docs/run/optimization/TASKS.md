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
- [ ] 01a `examples/readers.rs`
- [ ] 01b `scripts/ab.sh`, and the test of the measure (one binary against itself)
- [ ] 01c new benchmarks in `benches/store.rs` (`unindexed`, `segmented`, the table of 1.3)
- [ ] 01d `examples/reader_memory.rs`
- [ ] 01e decision 168, `DESIGN.md` 16.13, `CLAUDE.md` layout line; `just verify`
- [ ] 01f a `pre` criterion baseline of the whole suite and a `perf` profile of the hot benchmarks

### Unit 02: read path (`02-read-path.md`), order R2, R1, R3, R4
- [ ] 02-R2 `View` holds the frame state once
- [ ] 02-R1 the `follows` flag
- [ ] 02-R3 the block memo (`BlockMemo`, `Memoized`, `with_column`, `with_heap_at`); `just miri`
- [ ] 02-R4 `FrameRows` takes one view per step and yields a failed view
- [ ] 02 docs: decisions 169 to 172, `DESIGN.md` 16.2 and 16.7, `CHANGELOG.md`, `docs/TODO.md`

### Unit 03: scan (`03-scan.md`), order E3, E4, E5, E1, E2, E6, E7
- [ ] 03-E3 scratch buffers (`symbols_into`)
- [ ] 03-E4 verdict memo
- [ ] 03-E5 fold memo
- [ ] 03-E1 early returns, `may_match_range`
- [ ] 03-E2 range as a check
- [ ] 03-E6 top of the order in `search_page`
- [ ] 03-E7 `count_unit`
- [ ] 03 docs: decisions 173 to 175, `DESIGN.md` 6.5, `CHANGELOG.md`

### Unit 04: zstd (`04-zstd.md`)
- [ ] 04-Z1 one compressor per encoded file
- [ ] 04-Z2 one decompressor per thread
- [ ] 04 gate `zstd-calls`, decisions 176 and 177, docs

### Unit 07: small fixes (`07-small.md`)
- [ ] 07-F1 `lookup_word` through the chains
- [ ] 07-F2 a reload reads only the new words
- [ ] 07 docs: decisions 183 and 184

### Unit 05: cache options (`05-cache.md`)
- [ ] 05-C1 kinds
- [ ] 05-C2 the store limit (`StoreCache`, `Cells`); `just miri`
- [ ] 05-C3 indexes on demand
- [ ] 05 docs: decisions 178 to 180, `README.md`, `AGENTS.md`, `CHANGELOG.md`, `DESIGN.md`; memory figures

### Unit 06: packed layout (`06-packed.md`)
- [ ] 06a manifest format 3, `StoreLayout`, create and open
- [ ] 06b `SegmentReader::open_at`, `FileBytes::open_range`, the index and table ranges
- [ ] 06c the packed commit, reload, `build_indexes`, `disk_bytes`
- [ ] 06d tests of the matrices; both feature sets; `just miri`
- [ ] 06 docs: decisions 181 and 182, `README.md`, `AGENTS.md`, `CHANGELOG.md`, `DESIGN.md` 7 and 16.12

### End
- [ ] version 0.5.0 in `Cargo.toml`, `AGENTS.md` ("This guide describes"), `CHANGELOG.md`
- [ ] `just verify`, `just miri`, `just loom`; `REPORT.md` in this folder for the user

## Progress log

(newest last: date, task, commit, figures)

## Deviations

(dated; what the specification said, what was done, why)
