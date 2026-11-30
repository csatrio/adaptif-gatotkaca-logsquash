# TODO

Work that was started and deliberately left for a later session. Each item says where it stopped, so nobody has to
find out again. Remove an item when it is done; design decisions go to `DESIGN.md` section 8, not here.

## Checker coverage: how far Miri and loom got (0.4.0, 2026-11-30)

State at the release of 0.4.0. No checker reported undefined behaviour, a data race, a leak, a deadlock or a lost
wake-up in the shipped code. `just miri` ran in full twice and `just loom` in full twice during the work; the second
loom run on the final tree was cut short (item 3).

**Miri (`just miri`, every group inside its 180 s box, on a machine busy with other builds):**

| Module | Tests run under Miri | Seeds | Time (two runs) | Not run under Miri |
|---|---|---|---|---|
| `pool` | 20 of 20 | 16 | 40 s, 43 s | |
| `gate` | 14 of 14 | 16 | 25 s, 27 s | |
| `snapshot` | 9 of 9 | 8 | 42 s, 39 s | |
| `segment` | 6 of 13 | 6 | 50 s, 62 s | 7 tests that need real files and zstd |
| `words` | 18 of 20 | 2 | 84 s, 117 s | the proptest; the table-growth test (768 words: a minute under Miri) |
| `ingest` | 12 of 22 | 4 | 53 s, 72 s | 9 store-backed tests; the close-under-load test (4,096 rows) |
| `mapped`, `pending` | none | | | every test: Miri cannot run memory maps with isolation on |
| `store`, `lock`, `fs`, the rest | none | | | real files, child processes |

**Loom (`just loom`):** `loom_pool` 9 models (two bounded to 3 preemptions; stand-in queue), `loom_gate` 8 models (the
gate itself, unbounded), `loom_ingest` 5 models (the real `Lane` and `Flush`, stand-in channel; one bounded to 3
preemptions), `loom_words` 4 models (a stand-in of the chain protocol, not the shipped code).

**Mutations:** ten hand mutations of the concurrency code were each caught by at least one checker (table in
`DESIGN.md` section 16.14).

What is left:

1. **`mapped.rs` and `pending.rs` have no Miri or loom scenario.** The reader's `rcu` refresh of the chunk list is
   covered only by the native test `mapped::tests::concurrent_refreshes_keep_every_chunk`. Decide on a scenario (a
   stand-in loom model of the refresh, or an anonymous-memory variant Miri can run).
2. **`words` under Miri is tight:** 117 s of its 180 s box with only 2 seeds, on a loaded machine. Re-time
   `just miri` on an idle machine and reconsider the seed counts, `words` first.
3. **Run `just loom` once more on the released tree** (the final second run was interrupted), and
   `RUSTFLAGS="--cfg gk_loom" cargo check --lib` standalone.
4. **Single catchers.** The ingest close handshake (a sender adds to `sent`, then reads `closed`) is caught by loom
   only; neither a native test nor Miri catches that mutation. The pool's fence in `Sleepers::pick` is not caught by
   a native test. Add a native or Miri scenario for each, or accept loom as the only guard and say so in 16.14.
5. **Native pool tests hang instead of failing** when a completion is never woken (seen with a mutation). `just test`
   has no time box: give those tests a deadline, or box `just test`.
6. **Latent flake:** `ingest::tests::rows_arrive_in_send_order_per_sender` asserts the lane list has one entry right
   after a flush, while the ingest thread may still hold the last row's lane for a moment. Wait for it, as the newer
   scenario does.
7. **`loom_words` is a stand-in.** `Words` uses `OnceLock` and `arc-swap`, which loom cannot see. If the chain
   protocol changes, the stand-in must change with it by hand.
8. **A build with `--cfg gk_loom`** gives a `Store`, `PoolFs` and `IngestWriter` made of loom types, usable only in a
   loom model. A dependent that sets `gk_loom` for its own models gets them too. Decide whether to use a cfg name of
   this crate's own for everything outside `pool.rs`.

## Measurements not taken for 0.4.0

Listed in `DESIGN.md` section 16.13: the full criterion suite against 0.2.2, peak commit memory (a segment and its
index are now held whole in memory before the write), and reader scaling with 1 to 8 reader threads while one thread
pushes and one commits. The harnesses are `examples/contention.rs` and `examples/commit_memory.rs`. A noisy quick run
during the work suggested phrase and equals searches 2 to 16% slower and interning a new word about twice as slow,
with pushes and hydration faster: confirm or refute.

## Platforms

Tests ran on macOS (Apple silicon) only. Linux was not run; Windows is type-checked only (`cargo xwin check`). The
byte-range writer lock beyond the end of the file is verified on macOS; POSIX says the same for Linux.
