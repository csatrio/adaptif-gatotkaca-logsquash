# Completing the lock-free work of 0.4.0: checks, measurements, and four speed changes

Status: specified 2026-12-03; **built 2026-12-03** by an unattended relay on the branch `lock-free-completion` (not
merged): units `baseline`, `checks`, `speed` and `report` done, `checks` and `speed` judged, and the whole
branch judged by the node `final` the same day (two document corrections). All four speed changes were reverted
(DESIGN.md decisions 163 to 167). Last `just verify` (unit `report`, at `2d765d8`): green, 280 tests and 4 doctests,
247 and 4 without default features. Where the built work differs from the text below: "Plan changes" at the end.
The relay: `docs/run/lock-free-completion/` (`run.sh`, `prompt.md`, `decisions.md`; its result for the user,
`REPORT.md`).
Read at commit `425c74a` (master, `adaptif-gatotkaca-utils` 0.17.1). Symbols are the reference; line numbers are a
convenience.

Follows `.claude/plans/lock-free-io-0.4.0.md` (all eight phases built, released as 0.4.0) and `docs/TODO.md`.

## Where 0.4.0 stands (evaluated 2026-12-03)

| Part of the 0.4.0 plan | State |
|---|---|
| Phases 1 to 8 (lock, file systems, snapshots and gates, words, pool, async store, ingest writer, documents) | built and released |
| `just verify` on Linux x86_64 with utils 0.17.1 | **ran 2026-12-03 at `425c74a`: green**, 279 tests, 246 without default features, 4 doctests. The first run on Linux: the 0.4.0 work ran on macOS only |
| `just miri`, `just loom` on Linux and on the released tree | not run (`docs/TODO.md` items 2, 3) |
| Checker coverage gaps (`docs/TODO.md` items 1, 4 to 8) | open |
| The three measurements dropped from phase 8 (criterion against 0.2.2, peak commit memory, reader scaling) | not taken |
| Windows | type-checked only; stays so (decision 123) |

The design is complete; what is left is verification, measurement and the speed work below. In units of work: 8 of 8
phases built, 0 of 8 TODO items closed, 0 of 3 measurements taken.

## Decisions (user Q&A, 2026-12-03)

The request: "plan to complete the lock free plan execution, and find parts of the code that are too defensive that
can be improved for speed"; "plan a relay run using `/home/csatrio/rust-dev/gatotkaca-skills/unattended-workflow`
template, put in `docs/run/lock-free-completion/`"; "use minimum viable model to accomlish your plan an design";
"use @skills/general/principal-architect.md skills when designing"; "I have updated adaptif-gatotkaca-utils to
0.17.1, which remove waker related bug on the channel."

| # | Question | Answer (the option the user chose) |
|---|---|---|
| U1 | Permission mode of the unattended sessions | "bypassPermissions" |
| U2 | What may the relay do in git | "Branch, commits only": branch `lock-free-completion` from master in this folder; no merge, no push, no tag, no publish |
| U3 | How far may the speed work go | "Internal only": no public API change, no format change; each change kept only if a benchmark on this machine shows it faster and `just verify`, `just miri` and `just loom` pass, otherwise reverted |
| U4 | Models | "Sonnet builds, Opus judges"; the measurement node starts on Haiku. No supervisor node: this document is the brief |

## Decided here

Each is mine and can be overruled.

- **D1. Four units, in this order: `baseline`, `checks`, `speed`, `report`.** Each is one session's work. `checks`
  and `speed` are each followed by a judge; a last judge reads the whole branch.
- **D2. No version bump and no release.** `Cargo.toml` stays 0.4.0; user-visible changes go under a new
  `## Unreleased` heading at the top of `CHANGELOG.md`. Reason: U2 forbids publishing, and the user names the version.
- **D3. `gk_loom` stays the one cfg name** (`docs/TODO.md` item 8). Reason: `pool.rs` must use the switch of
  `adaptif-gatotkaca-utils`, so a second name for `gate.rs` and `ingest.rs` would still leave a dependent that sets
  `gk_loom` with a `PoolFs` of loom types. The trap is documented instead (unit `checks`, C8).
- **D4. Loom stays the only guard of two orderings** (`docs/TODO.md` item 4): the ingest close handshake (`sent`
  before `closed`) and the fence in `Sleepers::pick`. Reason: the window is a few instructions and x86 hardware does
  not show a missing fence, so a native test would pass with the mutation and guard nothing. Said so in `DESIGN.md`
  16.14.
- **D5. `mapped.rs` gets no loom model** (`docs/TODO.md` item 1). The one racy step of `Region::refresh` is the
  `rcu` that keeps the longer chunk list; it moves into `Snapshot` as a named operation and is tested there, where
  Miri runs it. Reason: a loom stand-in would model `arc-swap`, which loom cannot see, and would not notice a change
  of the shipped code.
- **D6. The speed candidates are four, each its own commit, each with a named measurement and one keep rule** (unit
  `speed`). A change that does not meet the rule is reverted with `git revert` and its numbers are kept in the
  report.
- **D7. Examined and left as they are** (each would be a guess without a measured gain, or it guards soundness):
  - `ingest.rs` `ORDER = SeqCst` on every counter: on x86 an atomic add is a locked instruction at any ordering and
    a load is a plain load; only a store differs, and only the close stores. No measurable gain.
  - `RegionWriter::check` (an `assert!` per append, publish and rollback) and `CounterFile::slot`'s bounds
    `assert!`: the `SAFETY` arguments of `mapped.rs` rest on them (rule of `CLAUDE.md`: keep them true).
  - The block checksum in `SegmentReader::unpack`: corrupt data must return `Error::Corrupt`.
  - The fence in `Sleepers::pick` and `announce`: it is the queue crate's handshake, not a precaution.
  - `catch_unwind` per row in `ingest::run` and per job in `pool::run_job`: free when nothing panics.
  - The second lock of a push (`Words::writer` under the writer token): public callers of `Words::writer` and
    `DataFrame` need it; an uncontended lock is about 20 ns of a push that takes microseconds.
  - `Gate`'s release locking the empty waiter list: once per commit.
- **D8. Not in this run** (larger than "too defensive", listed for the user in the report): packing short words into
  shared blocks (`words.rs`; the fix for the doubled cost of a new word), loading the missing blocks of an async
  read concurrently (`segment.rs` `Pinned::load`), waking a waiting `IngestWriter::flush` instead of its 1 ms sleeps,
  a chunk-wise `MappedSource::range`.
- **D9. Rust 1.85 is not installed on this machine** (`rustup toolchain list`: stable, nightly, 1.100.0). The relay
  does not install a toolchain; `cargo +1.85 check` is listed "for the user". Reason: installing is a change of the
  machine nobody was asked about. No change below uses syntax newer than 1.85 (`#[repr(align)]`, closures, generics).
- **D10. The relay's state is in `.relay/lock-free-completion/`** (added to `.gitignore`), not under `target/`.
  Reason: `just miri` and `just loom` delete only their own directories, but a `cargo clean` would delete the state
  and the criterion baselines; sessions are told never to run it.

## What the code shows

- `src/segment.rs`, trait `SegmentRows`: `column_data(at) -> Result<Arc<ColumnData>>` and
  `heap_block(index) -> Result<Arc<Vec<u8>>>` are called once **per cell** by `cell`, `value`, `write_string`,
  `with_entry` (through `heap_at`) and once per block by `range`. `impl SegmentRows for SegmentReader<F>` answers
  with `SnapshotOption::load`, which is `ArcSwapOption::load_full` (`src/snapshot.rs`): a guard, then an increment
  and later a decrement of the block's reference count. Every reading thread writes that one count, so readers of
  the same block share a cache line that each of them writes: a read "takes no lock" and still contends.
- `src/store.rs`, `Frame::view` (in `io_impl!`): `self.shared.get().and_then(Weak::upgrade)` on **every** `row`,
  `value`, `len`, `count` and search, also in a writable store, where `Shared::refresh` returns at once
  (`follows_writer` is false unless `read_only`) and `Shared::load_pending_words` returns at once (`!read_only`).
  `Weak::upgrade` is a compare-and-swap loop on the reference count of `Shared`, shared by all readers.
- `src/store.rs`, `Frame::snapshot`: loads `state` (one count), then clones `state.segments`, `state.pending` and
  `state.committing` (three more counts) into `View`.
- `src/ingest.rs`, `lane::Lane { sent: AtomicU64, done: AtomicU64 }`: `sent` is written by the sender's thread
  (`offer`), `done` by the ingest thread (`finish`), once per row each; they are adjacent, and inside an `Arc` they
  also share a line with its two counts, which `send` (clone) and the ingest thread (drop) write per row.
- `src/mapped.rs`, `Region::refresh`: ends with
  `self.chunks.rcu(|stored| if stored.len() >= mine.len() { Arc::clone(stored) } else { Arc::clone(&mine) })`.
  Its only test is `mapped::tests::concurrent_refreshes_keep_every_chunk`, which Miri cannot run (memory maps).
- `src/ingest.rs`, `tests::rows_arrive_in_send_order_per_sender`: asserts `writer.shared.lanes.load().len() == 1`
  right after `writer.sender()`. `IngestWriter::sender` prunes lanes whose `strong_count()` is 0; the ingest thread
  can still hold the last row's `Arc<Lane>` at that moment (`docs/TODO.md` item 6).
- `Justfile`, `test-rust`: `cargo test -q` with no time limit; a completion that is never woken hangs the recipe
  (`docs/TODO.md` item 5). `scripts/timebox.sh <seconds> <label> -- <command...>` exits 124 with a message.
- `Justfile`, `miri`: `group words 2`, `group ingest 4`, `group segment 6`, sized on a loaded macOS machine.
- `benches/store.rs`: criterion groups `tokenizer`, `dataframe`, `store`, `read`, `search`; none for the ingest
  writer. `criterion_group!(benches, tokenizing, inserting, writing, reading)`.
- `examples/contention.rs` (`[seconds] [rows per second] [readers,..] [both|row|search]`) and
  `examples/commit_memory.rs` (`commit|push-only [memory]`) use only calls that 0.2.2 has. Tag `v0.2.2` exists.
- `arc-swap` 1.9.5 (`Cargo.lock`): `ArcSwapAny::load` returns a `Guard` that derefs to the stored `Option<Arc<T>>`
  and does not touch the reference count on its fast path (a slot of the calling thread's own; the documentation of
  `ArcSwapAny::load`). **Unverified here:** that this is faster on this machine; the keep rule decides.
- `adaptif-gatotkaca-utils` 0.17.1 changes no signature this crate uses (the gate above is green with it);
  `src/` holds no workaround for the 0.17.0 waker bug (`rg -n '0\.17|work ?around' src tests` finds nothing).

## Design

The four units. Each has the six parts of `skills/general/principal-architect.md`; a part that does not apply says
so. Files a unit owns are named in its header; a unit touches no other source file.

### Unit `baseline`: the numbers before any change

Depends on: nothing. Owns: no file in git; its record is the baton `baseline.md` in the relay's state folder.

**1. Interfaces and data.** The baton holds one table per measurement below, each row with the exact command, and
ends with the line `criterion baseline: before` when M1's second step is done.

**2. Behaviour.** In order. Nothing else runs on the machine while a measurement runs (no build, no test).
- B1. `git worktree add ../worktrees/logsquash-0.2.2 v0.2.2`. Copy `examples/contention.rs` and
  `examples/commit_memory.rs` of this branch into that worktree's `examples/` (they build there by design). Do not
  commit in the worktree.
- B2. Build both: `cargo build --release --examples` here and in the worktree (each has its own `target`).
- B3. **M1, criterion, interleaved.** Round 1: in the worktree `cargo bench --bench store -- --save-baseline r1`,
  then here the same. Round 2: again both, `--save-baseline r2`. Then here once more:
  `cargo bench --bench store -- --save-baseline before` (what unit `speed` compares against). Record, per benchmark
  and version, the median of each round from `target/criterion/<group>/<name>/<baseline>/estimates.json`
  (`jq .median.point_estimate`, nanoseconds). A benchmark that only one version has is listed with a dash.
- B4. **M2, peak commit memory.** For each version, three times each:
  `/usr/bin/time -v target/release/examples/commit_memory commit` and `... push-only`; record "Maximum resident set
  size (kbytes)" of each run and the median of each triple.
- B5. **M3, reader scaling.** For each version, three times each, alternating the versions:
  `target/release/examples/contention 5 20000 1,2,4,8 row` and `... 5 20000 1,2,4,8 both`. Record reads per second
  in total per reader count, and the median of each triple.
- B6. Copy `target/release/examples/contention` to `<state>/bin/contention-before`.
- B7. `git worktree remove --force ../worktrees/logsquash-0.2.2`, `git worktree prune`. `df -h .` into the baton.

A command that fails on 0.2.2 (an example that does not build there after all): record the error, measure 0.4.0
alone, and say so in the table. That is not a failed unit.

**3. Invariants and failure analysis.** None kept by code. The risk is noise: every figure is a median of at least
two rounds, the two versions alternate, and the baton says what else ran on the machine if anything did.

**4. Integration.** None: nothing is committed.

**5. Verification.** The runner checks: the baton exists and holds `criterion baseline: before`;
`target/criterion` holds a `before` baseline; `git worktree list` has one line; the tree is clean.

**6. Gates.** None added.

### Unit `checks`: the open items of `docs/TODO.md`

Depends on: nothing. Owns: `src/snapshot.rs`, `src/mapped.rs` (`Region::refresh` only), `src/ingest.rs` (one test),
`Justfile`, `docs/TODO.md`, `DESIGN.md` (16.14, 16.15, the decision log), `AGENTS.md` and `README.md` (one sentence
each, C8), `docs/GOTCHAS.md` (C5).

**1. Interfaces and data.** One new method, in `src/snapshot.rs`:

```rust
impl<T> Snapshot<Vec<T>> {
    /// Replaces the list with `longer` unless the stored list is at least as long: for lists that only grow and
    /// that several threads may extend with the same elements at once. The longer list stays.
    pub(crate) fn keep_longer(&self, longer: Arc<Vec<T>>) {
        self.rcu(|stored| if stored.len() >= longer.len() { Arc::clone(stored) } else { Arc::clone(&longer) });
    }
}
```

**2. Behaviour.**
- C1 (TODO 1). `Region::refresh` ends with `self.chunks.keep_longer(Arc::new(chunks));` in place of its `rcu`
  call; its comment moves to the call. No other change of `mapped.rs`.
- C2 (TODO 2). Run `just miri` once on the idle machine and note each group's seconds. For the groups `segment`,
  `words` and `ingest` only: new seeds = the largest of 2, 4, 8, 16 for which `seconds / seeds_now * new <= 90`,
  and never fewer than now. Write the numbers into the `group` lines of the `miri` recipe, run `just miri` again,
  and record both runs' times. A group over 120 s in the second run goes back to its old seed count.
- C3 (TODO 3). `just loom`, then
  `CARGO_TARGET_DIR=target/loom RUSTFLAGS="--cfg gk_loom" cargo check --lib; rm -rf target/loom`. Record both.
- C4 (TODO 4, D4). No code. `DESIGN.md` 16.14 gains, after the mutation table: loom is the only guard of the two
  orderings, and why a native test cannot be one.
- C5 (TODO 5). `Justfile`, `test-rust` becomes (build outside the box, run inside it):
  ```
  test-rust:
      cargo test -q --no-run
      scripts/timebox.sh 300 "cargo test" -- cargo test -q
      cargo test -q --no-default-features --no-run
      scripts/timebox.sh 300 "cargo test (no default features)" -- cargo test -q --no-default-features
  ```
  300 s: the tests take under 10 s each way on this machine; doctests compile inside the box (about 1 s). Update the
  sentence of `CLAUDE.md` and `AGENTS.md` section 8 that describes `just test` only if it states that tests have no
  limit (it does not today: then leave both). Add a `docs/GOTCHAS.md` entry: a pool test that hangs is now a failed
  `just test` after 300 s.
- C6 (TODO 6). In `ingest::tests::rows_arrive_in_send_order_per_sender`, before `let mut late = writer.sender()`:
  wait, with the test module's existing wait helper (the one that panics with "timed out waiting until ..."), until
  `writer.shared.lanes()` is empty. The assertion stays as it is.
- C7 (TODO 7). No code. The caveat is already in `DESIGN.md` 16.14 ("a stand-in"); the item leaves `docs/TODO.md`.
- C8 (TODO 8, D3). No code. One sentence in `AGENTS.md` section 8 and in `README.md` where `just loom` or `gk_loom`
  is mentioned (if `README.md` does not mention it, only `AGENTS.md`): a build with `--cfg gk_loom` has a store made
  of loom types, so a program that sets that flag for its own models must not use this crate's store in them.
- C9. `docs/TODO.md`: remove items 1 to 8 and the table's stale state; keep "Measurements not taken" (unit `report`
  removes it) and rewrite "Platforms": Linux x86_64 ran `just verify`, `just miri` and `just loom` on the date of
  this unit; Windows is type-checked only. `DESIGN.md` 16.15, first bullet: the same. Decision log (section 8),
  next numbers after 159: D3, D4, D5 of this plan, each with its reason.

**3. Invariants and failure analysis.** `keep_longer` keeps what the closure kept: the stored list never gets
shorter, and of two lists the longer wins. Race matrix (two refreshers A and B that mapped the same chunks; lists
are prefixes of one another because chunk files are created in order):

| Interleaving | Result |
|---|---|
| A stores, then B's `rcu` runs | B sees a list as long as its own and keeps A's; B's maps are dropped |
| A and B swap at once | one compare-and-swap fails and its `rcu` runs again, as the row above |
| B is longer than A | whichever runs last, the stored list is B's |

No `unsafe` is touched. C5 changes when a hang fails, not what passes.

**4. Integration.** One call site (C1). Earlier documents that now disagree: `docs/TODO.md` (rewritten by C9),
`DESIGN.md` 16.15 "Linux was not run" (C9).

**5. Verification.**
- `snapshot::tests::the_longer_list_stays_when_several_threads_extend_it` (new; in the Miri group `snapshot`):
  4 threads, each 200 times (20 under `cfg!(miri)`): load the list, build a copy one element longer where element
  `i` is `i`, call `keep_longer`. Asserts after every load that element `i` is `i`, and at the end that the list has
  at least as many elements as the longest any thread built. Guards: an `rcu` replaced by load-then-store (a shorter
  list overwrites a longer one). The worker shows it fails with that mutation and takes the mutation out.
- `mapped::tests::concurrent_refreshes_keep_every_chunk`: unchanged, still passes (it now runs `keep_longer`).
- C5: with a hand mutation that removes the wake in `Completer::complete` (`src/pool.rs`), `just test` fails with
  "exceeded 300 s" instead of hanging; the output's last lines go into the baton; the mutation is taken out.
- C6: `cargo test -q rows_arrive_in_send_order_per_sender` passes 50 times in a loop.
- `just verify`, `just miri`, `just loom`.

**6. Gates.** The time box of C5 is the gate added: a `just test` that passes 300 s fails, which means a deadlock or
a lost wake-up in a test.

### Unit `speed`: four changes, each kept only if measured

Depends on: `baseline` (the criterion baseline `before`, `<state>/bin/contention-before`). Owns: `src/segment.rs`,
`src/snapshot.rs`, `src/store.rs` (`View`, `Frame`, `Frame::view`, `Frame::snapshot` and their callers),
`src/store/async_store.rs` (only where `View` fields are read), `src/ingest.rs` (`lane::Lane`), `benches/store.rs`.

**The keep rule (K).** A change is one commit. Around it:
- K1. Before the change, on the tree it will be applied to: for each criterion benchmark the change names,
  `cargo bench --bench store -- '<filter>' --save-baseline pre`; and copy the contention binary of that tree to
  `<state>/bin/contention-pre` (build with `cargo build --release --example contention`).
- K2. After the change: `cargo bench --bench store -- '<filter>' --baseline pre`, twice. For each named benchmark,
  ratio = median of `new/estimates.json` over median of `pre/estimates.json`; take the larger of the two runs.
  Contention figures: 5 runs of `pre` and 5 of the new binary, alternating, `5 20000 8 <mix>`; ratio = median reads
  per second after over before.
- K3. **Keep** if at least one named figure is 3% better (criterion ratio <= 0.97; contention ratio >= 1.03) and no
  named figure is 3% worse (>= 1.03; <= 0.97). Otherwise `git revert --no-edit <commit>`.
- K4. Either way the baton gets the change, its commit, every figure and the verdict.
- K5. After the last change: `cargo bench --bench store -- --baseline before` once (the whole suite against the
  baseline of unit `baseline`); every benchmark with a ratio >= 1.05 is listed in the baton as a regression to
  explain. The judge decides what to do with one.

Order: S1, S2, S3, S4 (independent first, the widest refactor last).

**S1. `Lane`: `sent` and `done` on lines of their own** (`src/ingest.rs`).

1. Interfaces and data. In `mod lane`:
   ```rust
   /// A counter on a cache line of its own. `sent` is written by the sender's thread and `done` by the ingest
   /// thread, once per row each; side by side (and beside the counts of the `Arc` that holds the lane) every row
   /// would move one line between two cores twice. 128: the line of x86_64 and aarch64 with its neighbour, which
   /// the prefetcher of both pulls in.
   #[repr(align(128))]
   #[derive(Default)]
   struct Line(model::AtomicU64);
   pub struct Lane { sent: Line, done: Line }
   ```
   Every use becomes `self.sent.0` / `self.done.0` (and `lane.sent.0` in `Flush::note`). `Lane` stays
   `#[derive(Default)]`. The alignment is the only layout this depends on; a lane is then 256 bytes plus the `Arc`
   header, one per sender.
2. Behaviour. Unchanged: same operations, same orderings.
3. Invariants. Unchanged; `tests/loom_ingest.rs` uses `LoomLane` through its methods and needs no edit.
4. Integration. `benches/store.rs` first, in a commit of its own before S1: a function `ingesting` added to
   `criterion_group!`, group `ingest`, one benchmark `4 senders x 25,000 rows, then close`: per iteration
   (`iter_batched`, `BatchSize::PerIteration`, the store made in the setup in a new temporary folder with
   `PendingMode::Memory` and `zstd_level: 3`) start a writer on a frame of the file's synthetic schema, spawn 4
   threads that each send 25,000 rows built before the timer starts, join them, `close()`. `sample_size(10)`.
5. Verification. Named figure: `ingest/4 senders x 25,000 rows, then close`. `just verify`; the Miri group `ingest`
   and `loom_ingest` pass (through `just miri`, `just loom`).
6. Gates. None added.

**S2. `Frame::view` upgrades the store only in a read-only store** (`src/store.rs`).

1. Interfaces and data. `Frame<F>` gains `/// The store only reads (`Shared::read_only`): the only kind that looks
   for news of a writer before a read.` `read_only: bool`, set at the three places that build a `Frame`
   (`Arc::new(Frame { .. })`) from the `read_only` of the `Shared` being built or held there (`false` in
   `create_frame`, which exists only on a writable store).
2. Behaviour. In `Frame::view`:
   `let shared = if self.read_only { self.shared.get().and_then(Weak::upgrade) } else { None };` The rest is
   unchanged. For a writable store both calls it skips return at their first line today (`follows_writer`,
   `load_pending_words`), so no result changes.
3. Invariants. A read-only store's reads are exactly as before.
4. Integration. Three construction sites; no caller changes.
5. Verification. Named figures: contention `row` at 8 readers; criterion `read/hydrate one random row`. The existing
   reader-follows-writer tests of `store::tests` guard the read-only path.
6. Gates. None.

**S3. A cell is read without touching the block's reference count** (`src/snapshot.rs`, `src/segment.rs`).

1. Interfaces and data.
   ```rust
   // src/snapshot.rs
   /// A look at the value of a [`SnapshotOption`] that takes no reference to it: for a read that ends at once.
   /// It keeps what it saw alive; hold it for a call, not in a struct.
   pub(crate) struct Peek<T>(arc_swap::Guard<Option<Arc<T>>>);
   impl<T> Peek<T> { pub(crate) fn get(&self) -> Option<&T> { self.0.as_deref() } }
   impl<T> SnapshotOption<T> { pub(crate) fn peek(&self) -> Peek<T> { Peek(self.0.load()) } }
   ```
   `SnapshotOption::is_some` stays. In `trait SegmentRows`, `column_data`, `heap_block` and `heap_at` are replaced:
   ```rust
   /// Runs `f` on the decoded column block at `at` (`block * columns + column`, in range).
   fn with_column<R>(&self, at: usize, f: impl FnOnce(&ColumnData) -> R) -> Result<R>;
   /// Runs `f` on the bytes of the row-heap block `index` (in range).
   fn with_heap<R>(&self, index: usize, f: impl FnOnce(&[u8]) -> R) -> Result<R>;
   /// Runs `f` on the row-heap bytes from `offset` to the end of its block.
   fn with_heap_at<R>(&self, offset: u64, f: impl FnOnce(&[u8]) -> R) -> Result<R> {
       let blocks = &self.index().heap_blocks;
       let i = blocks.partition_point(|(start, _)| *start <= offset).checked_sub(1).ok_or(Error::Corrupt("row heap offset"))?;
       let pos = usize::try_from(offset - blocks[i].0).map_err(|_| Error::Corrupt("row heap offset"))?;
       self.with_heap(i, |block| block.get(pos..).map(f).ok_or(Error::Corrupt("row heap offset")))?
   }
   ```
   (`block.get(pos..)` is `None` exactly when `pos > block.len()`: the check of today.)
2. Behaviour.
   - `impl SegmentRows for SegmentReader<F: FileSystem>`:
     ```rust
     fn with_column<R>(&self, at: usize, f: impl FnOnce(&ColumnData) -> R) -> Result<R> {
         let cached = self.columns[at].peek();
         match cached.get() {
             Some(data) => Ok(f(data)),
             None => {
                 drop(cached);
                 Ok(f(&*self.load_column(at)?))
             }
         }
     }
     ```
     `with_heap` likewise over `self.heap[index]` and `load_heap`. (If the borrow checker refuses the `drop` inside
     the arm, bind `let hit = cached.get().is_some();` first; any form with one `peek`, no `load`, and `f` called
     exactly once.)
   - `impl SegmentRows for Pinned<'_, F>`: `with_column`: `if let Some(data) = &self.columns[at] { return Ok(f(data)) }`
     (no clone), then `self.reader.columns[at].peek()` and `f` on a hit, else note the miss as today
     (`missing_column`, `self.miss()`). `with_heap` likewise with `missing_heap[index].set(true)`.
     `Pinned::with_entry` keeps its rule: read `misses` first; call
     `self.with_heap_at(offset, |tail| f(tail))`; `Ok(result) => result`; an `Err` with
     `self.prefetch != Prefetch::Block && self.misses.get() != misses` is `Ok(())`; any other `Err` is returned.
   - Provided methods, rewritten on the three: `cell` = `with_column(at, |data| (data.cells[i], data.is_null(i)))`;
     `with_entry` = `self.with_heap_at(offset, |tail| f(tail))?` (the inner `Result` is the closure's); `range`
     calls `with_column` once per block and pushes inside the closure; `value` and `write_string` decode inside
     `with_heap_at` and return its inner result. Bounds checks, error values and their order stay as they are.
   - Any other caller of the three removed methods (`rg -n 'column_data\(|heap_block\(|heap_at\(' src/segment.rs
     src/store.rs src/index.rs src/query.rs`; `SegmentInput::heap_block` is another trait and is not touched) is
     rewritten the same way; `Pinned::load` and the async loaders keep storing `Arc`s.
   - Cost: a hit is one guard (a slot of the reading thread) and no shared write. A guard is held while `f` runs;
     `f` never stores into a cell of the same reader (decoding does not read blocks), so at most two guards of one
     thread are alive (a column block around nothing, a heap block around a decode).
3. Invariants. (i) A block seen through a `Peek` stays alive until the `Peek` drops, whatever `remember` empties
   meanwhile: `arc-swap`'s guard guarantees it (its documentation: a guard "holds the value alive"). (ii) Results
   are those of today for every row and every corrupt input: the same checks in the same order.
   Race matrix: a reader peeks a block while another thread's `remember` takes every cell: the reader finishes on
   the block it saw; the next read loads it again (today's behaviour with an `Arc`).
4. Integration. `src/segment.rs` only, plus `src/snapshot.rs`. The type's documentation in `segment.rs` ("Decoded
   blocks are kept ... in one snapshot cell per block") gains one sentence: a hit takes no reference.
5. Verification. Named figures: criterion group `search` (every benchmark of it), `read/hydrate 100 consecutive
   rows`; contention `row` and `search` at 8 readers. Tests: all of `segment::tests` and `store::tests` unchanged
   (they are the characterization). New: `snapshot::tests::a_peek_keeps_its_value_while_the_cell_is_emptied`
   (peek, `take` on another thread, read through the peek, drop count 0 until the peek drops; in the Miri group
   `snapshot`) and `segment::tests::a_read_through_a_peek_survives_the_cache_being_emptied` (the in-memory file
   system of that module: two threads read cells of one block in a loop while a third reads other blocks with a
   `cache_limit` small enough that every insert empties the cache; every value read is right; sized for Miri under
   `cfg!(miri)`).
6. Gates. None added; `just miri` (groups `snapshot`, `segment`) is the check that the guard is used soundly.

**S4. A `View` holds the frame state once** (`src/store.rs`, `src/store/async_store.rs`).

1. Interfaces and data.
   ```rust
   struct View<F: FsBase> {
       /// The state the view was taken from: its segments and its buffers.
       state: Arc<FrameState<F>>,
       /// Readable rows of the committing buffer when the view was taken; 0 if there is none.
       committing_rows: u64,
       pending_rows: u64,
   }
   ```
   with `Clone` written by hand as today's types need (`Arc::clone` of `state`). Methods replace the fields:
   `segments(&self) -> &[Arc<Segment<F>>]`, `committed_rows(&self) -> u64`, `pending(&self) -> &Arc<Pending>`,
   `committing(&self) -> Option<(&Arc<Pending>, u64)>` (`state.committing.as_ref().map(|b| (b, self.committing_rows))`),
   and `committing_rows`, `buffered_rows`, `locate`, `buffer_row` keep their names and results.
2. Behaviour. `Frame::snapshot` loads the state once and reads the two row counts from it
   (`buffer.rows()?` for the committing buffer, `state.pending.rows()?`), in today's order. Every reader of a field
   of `View` uses the method. Nothing else changes: a view pins the same segments and buffers as before, plus the
   state's two integers.
3. Invariants. A view is as consistent as today: one load of `state`.
4. Integration. Every `view.segments`, `view.committed_rows`, `view.committing`, `view.pending`,
   `view.pending_rows` in `src/store.rs` and `src/store/async_store.rs` (find them with the compiler).
5. Verification. Named figures: contention `row` at 8 readers; criterion `read/hydrate one random row`. Tests: all
   of `store::tests` unchanged.
6. Gates. None.

For every kept change: one line under `## Unreleased` in `CHANGELOG.md` only if it is visible to a user (none of
the four changes an API; a measured speed-up is visible: one line with its figure). `DESIGN.md` is unit `report`'s.

### Unit `report`: the numbers after, and the documents

Depends on: all units above. Owns: `DESIGN.md` (16.13, 16.15, the decision log), `README.md` ("Benchmarks" labels),
`CHANGELOG.md`, `docs/TODO.md`, `docs/README.md`, this plan (`Status:` and a "Plan changes" section).

**1. Interfaces and data.** None.

**2. Behaviour.**
- P1. Measure the branch tip as unit `baseline` measured 0.4.0: M1 (two rounds, `--save-baseline after1`,
  `after2`), M2, M3. No 0.2.2 worktree: its figures are in `baseline.md`.
- P2. `DESIGN.md` 16.13: replace "Not yet measured" by a table per measurement with three columns of figures
  (0.2.2, 0.4.0 at `425c74a`, this branch), the commands, the machine (`uname -srm`, the CPU model from `lscpu`),
  the date, and that each figure is a median of how many runs. State what the numbers show about the two things the
  quick run of phase 4 suggested (searches 2 to 16% slower, a new word about twice as slow): confirmed or refuted,
  with the figures. No claim without its numbers.
- P3. Decision log: one entry per speed change, kept or reverted, with its figures; one for the keep rule.
- P4. `README.md`: if a speed table is labelled "measured on 0.2.x", leave the table and add the pointer to 16.13;
  do not replace README figures (they are macOS figures of another machine).
- P5. `docs/TODO.md`: remove "Measurements not taken"; add, under a heading "Speed work not done", the four items of
  D8 with one line each on where it would start. `docs/README.md`: the row of `TODO.md` says what it holds now.
- P6. This plan: `Status:` gets "built <date>" with the test counts of the last `just verify`; a section
  "Plan changes" lists every point where the built work differs from this text and everything "decided unattended".
- P7. A file `docs/run/lock-free-completion/REPORT.md`, for the user: what each node did, each speed change with its
  figures and verdict, what was decided unattended, and "for the user": `cargo +1.85 check --all-targets` (D9),
  `cargo xwin check --target x86_64-pc-windows-msvc`, the review and merge of the branch, the version and release.

**3. Invariants and failure analysis.** None in code.

**4. Integration.** Documents only.

**5. Verification.** `just verify` (documents can break doctests in `README.md`/`AGENTS.md` only if code blocks
change; none should). The final judge checks every figure in 16.13 against the batons.

**6. Gates.** None.

## Phases

Each phase is a node of the relay and ends with its gate, run by the runner, not taken from the node's word.

| # | Node | Model ladder | Proves it (the runner's check) |
|---|---|---|---|
| 1 | `baseline` | Haiku, then Sonnet, then Opus | baton with `criterion baseline: before`; `target/criterion/**/before`; one worktree; clean tree |
| 2 | `checks` | Sonnet, then Opus | clean tree; `just verify` |
| 3 | `checks_judge` | Opus | clean tree; `just verify`, `just miri`, `just loom` |
| 4 | `speed` | Sonnet, then Opus | clean tree; `just verify`; baton names S1 to S4, each with "kept" or "reverted" |
| 5 | `speed_judge` | Opus | as 3 |
| 6 | `report` | Sonnet, then Opus | clean tree; `just verify`; `REPORT.md` exists; `docs/TODO.md` has no "Measurements not taken" |
| 7 | `final` | Opus | as 3; one worktree |

Disk hygiene (U8 of the 0.4.0 plan) holds for every node: no worktree left behind, `target/miri` and `target/loom`
deleted by their recipes, `df -h .` in each baton. `cargo clean` is not run (D10).

## Risks

- **The speed changes may show nothing.** Each rests on reading the code, not on a profile; the keep rule exists
  for that. A run in which all four are reverted is a valid outcome, and the report then says the read path is not
  where the time goes.
- **Noise.** The machine has 8 cores and is the user's desktop. A 3% threshold over medians is near what a busy
  machine can produce by itself: the measurements should run while nobody uses the machine, and the judge repeats a
  figure that decides a keep.
- **S3 holds an `arc-swap` guard across a decode.** Sound by the crate's contract; if a thread ever held more guards
  than the crate's fast slots (8), later loads would take its slower path, still correct. Miri runs the scenario.
- **The 0.2.2 worktree** needs its own build (about 5 GB of the 47 GB free) and network access only if a dependency
  of 0.2.2 is not in the local registry cache.
- **The sign-in of the Claude CLI on this machine ends between 2026-12-06 and 2026-12-09.** A run that is still
  going then stops with infrastructure failures (the runner waits and retries, then gives up; nothing is lost).
- **Rust 1.85 and Windows are not checked by the run** (D9, decision 123).

## Plan changes

Where the built work differs from the text above, by unit, and what was decided unattended (rule D7 of
`docs/run/lock-free-completion/decisions.md`: the option that changes least). Recorded after the work from the
relay's batons (`.relay/lock-free-completion/*.md`, not in git); 2026-12-03.

- **`baseline`, B4 and B5:** the two versions alternate inside each of the three repeats, where the text says "three
  times each"; it spreads slow drift over both. **M3's `both` mix is not comparable across versions:** on 0.2.2 the
  writer reached 530 to 1,278 pushes per second instead of 20,000, so its readers searched far fewer pending rows.
- **`checks`, C1:** the test as written did not catch its mutation (load, then store: 0 failures in 300 native runs,
  8 of 8 Miri seeds passed). The test starts its threads on a barrier, thread `id` adds `id + 1` elements, and every
  load asserts the list is at least as long as the longest this thread built; then 199 of 200 native runs and Miri
  caught the mutation. `keep_longer` carries `cfg_attr(not(feature = "mmap"), allow(dead_code))`: its one caller is
  behind `mmap`.
- **`checks`, C2:** no seed count changed by the rule, but `words` takes 167 to 168 s of its 180 s box and `ingest`
  125 to 127 s, over the 120 s the text expects. **Decided unattended** (checks judge): both stay at their counts;
  fewer seeds or smaller scenarios would weaken a check. `just miri` takes about 9 minutes here, not the 5 of
  `CLAUDE.md`.
- **`checks`, C4:** D4 says loom is the only guard of two orderings; Miri also catches the missing fence in
  `Sleepers::pick`. DESIGN.md 16.14 says so. The judge added the row for `mapped.rs` and `pending.rs` (no checker
  scenario) that went with the TODO table.
- **`speed`, K1:** for S2 the change was stashed to take `pre`; the `pre` binary of S3 and S4 is S2's (no source
  changed between). **K5 cannot run as written:** `--baseline before` panics at the `ingest` group, which has no
  `before` baseline (criterion 0.7.0), and exits 101 after the other groups.
- **`speed`, S1's benchmark:** the store, the frame and the rows are made untimed; starting the writer, the four
  threads, the joins and `close()` are timed.
- **`speed`, S3:** the segment test treats `Error::Corrupt("block checksum")` (a bare reader has no block in its
  file) as a miss and puts the block back; `with_heap_at` computes `pos` before it asks for the block (a different
  first error only on 32-bit targets with a missing block). Moot: S3 is reverted.
- **`speed`, S2:** kept by the worker (contention 1.0809), **reverted by the judge** on a repeat with binaries built
  again (0.864). Not a decision: the keep rule on the repeated figure.
- **`speed`, reverts:** **decided unattended** (speed judge): the judge's revert messages were amended to one line
  that says why, as the relay's rule 8 asks; `git revert --no-edit` gives only "Revert ...".
- **`report`, P1:** the suite now holds the `ingest` group, so the branch has one benchmark more than the other two
  versions. The criterion folder of `search/single char scan ':'` is `single char scan '_'`.
- **`report`, P2:** 16.15's bullet on the cost of a new word now says the doubling was measured on macOS and that a
  push of new words is not slower on Linux.
- **`report`, P4:** the README's paragraph "Not measured yet" had become false; it is replaced by three lines of the
  Linux figures with the pointer to 16.13, and the quick-run bullet says the full run does not confirm the slower
  searches. The 0.1 table is untouched. `CHANGELOG.md` `## [Unreleased]` gains one documentation line.
- **`report`, P5:** `docs/TODO.md` lists a fifth item beside the four of D8 (S3 again, decision 166) and asks for a
  quieter measure first (decision 163).
- **`final`:** two corrections of documents (16.13 credited the judge's contention spread to unit `speed`;
  `REPORT.md` called `keep_longer` a fix). **Decided unattended** (final judge): the `report` deviations of P4, of
  `CHANGELOG.md` and of P5 above stay; each makes a document true or records work the run found, and none changes
  code. `REPORT.md` gains "For the user".
