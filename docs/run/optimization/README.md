# Optimization: specifications, 2026-12-03

**Status:** built 2026-12-03 on the branch `optimization`: `TASKS.md` has every task with its commit and figures and
every deviation from these documents, `REPORT.md` the outcome for the user. The text below and the unit documents
are the specifications as they were written before the work ("not built" in them is of that time). Seven units, one document each, written to `skills/general/principal-architect.md` for someone
else to build. Read at commit `718df0a` (branch `lock-free-completion`, `adaptif-gatotkaca-utils` 0.17.1).

The request (user, 2026-12-03): find code that is too defensive now that the utils crate is fixed, and make it
faster; reduce memory with selective caching the user can choose; improve algorithms for scalability or speed; a mode
with 4 to 5 files instead of many.

## The units

| Unit | What | Public surface or format | Needs the user | Depends on |
|---|---|---|---|---|
| [01](01-measure.md) | a measure quiet enough to decide: benchmarks, two examples, rule K | no | no | - |
| [02](02-read-path.md) | reads that write no shared count (R1 to R4): replaces S2, S3, S4 | no (one bug fix shows) | no | 01 |
| [03](03-scan.md) | query evaluation that does less work (E1 to E7) | no | no | 01, after 02 |
| [04](04-zstd.md) | zstd contexts that are kept (Z1, Z2) | no | no | 01 |
| [07](07-small.md) | `lookup_word` through the chains; a reload reads only the new words | no | no | 01 |
| [05](05-cache.md) | `StoreOptions::cache`: kinds, a limit for the store, indexes on demand | **yes, adds** | questions 1, 2, 5 | 02 |
| [06](06-packed.md) | `StoreLayout::Packed`: five files, manifest format 3 | **yes, adds; new format** | questions 3, 4, 5 | 05 |

Order of work: 01, 02, 03, 04, 07, 05, 06. Units 02, 03, 04 and 07 are independent of each other in what they do;
02 goes before 03 because both edit `SegmentRows`. Every speed change is one commit, kept or reverted by rule K of
unit 01, with its figures in the decision log (`DESIGN.md` section 8; numbers 168 to 184 are reserved in the units).

## What the audit of the defensive code found

The two modules that use `adaptif-gatotkaca-utils` (`src/pool.rs`, `src/ingest.rs`) hold **no workaround for a fault
of 0.17.0**: `rg -n -i '0\.17|work ?around|defensive' src tests benches examples` finds nothing, and neither module
does anything that the 0.17.1 changelog makes unnecessary. What they do carefully is the protocol the crate
documents, or costs less than 1% of a row. So nothing in them is removed. The costs that are worth removing are on
the read path, and the larger gains are in how queries and commits are computed.

| Looked at | Verdict | Reason |
|---|---|---|
| `SeqCst` on every ingest counter | leave (as the request says) | per row they are `fetch_add`s and loads; on x86-64 a `fetch_add` is a locked instruction under any ordering and a load is a plain move. Only a `SeqCst` *store* costs more, and none is on the per-row path |
| `catch_unwind` per row and per pool job | leave | no instruction on the path that does not panic |
| the pool's fences | leave | they are the handshake the queue's documentation prescribes ("Waking workers"; `AGENTS.md` of the utils: "Use `SeqCst` fences, not `SeqCst` accesses"); 0.17.1 changed no contract of `GkTreiberMpmc` |
| the asserts in `mapped.rs`, block checksums | leave | the `SAFETY` arguments and "corrupt data returns `Error::Corrupt`" rest on them; a checksum is paid per block load, not per cell |
| the second lock of a push (`Words::writer`) | leave | uncontended under the token: about 20 ns of a 3.2 to 4.1 us push |
| the `Arc<Lane>` cloned into every ingest message | leave | two count writes per row beside a 3.8 us push; decision 164 already found the ingest thread bound by the push |
| `IngestWriter::flush` polling (64 yields, then 1 ms sleeps) | not in this run | it costs latency of a flush, not throughput; see "Considered" |
| S1 (the two lane counters on one line) | closed | measured 0.9985 (decision 164); nothing new to try |
| S2 (`Weak::upgrade` per read) | **unit 02, R1** | a flag on the frame; also covers sealed read-only stores, where each read loads two more shared cells for nothing |
| S3 (a count per cell read) | **unit 02, R3** | a block kept in the read, no `arc-swap` guard; S3 measured 0.70 on two searches before it was reverted on a figure it does not reach |
| S4 (three more `Arc`s per view) | **unit 02, R2** | as designed then |
| a zstd context made and freed for every block | **unit 04** | new: every compress and decompress call in `src/` |
| a `Vec` of symbols allocated per row and filter; a case fold per word symbol | **unit 03** | new: the two slowest benchmarks (56.7 and 54.0 ms) are scans |

All of 02 to 04 could not be judged by the measure of decision 163 (15 to 40% spread). Unit 01 comes first for that
reason.

## Findings: failures that pass unnoticed

From reading with `skills/rust/silent-failure-hunter.md`. Only the first is fixed by a unit.

| Severity | Where | What is hidden | Destination to give it |
|---|---|---|---|
| Critical | `FrameRows::next_row` through `Frame::len` (`src/store.rs`) | a read-only store that fails to pick up a commit (`Error::Io`, `Error::Corrupt`) ends `frame.rows()` as if the dataframe were finished: the caller gets fewer rows and no error | **fixed by unit 02, R4**: the error is yielded once |
| Critical | `Frame::len`, `is_empty`, `pending_rows` (`map_or(0, ..)`) | the same failure reads as "0 rows"; `Store::commit_if_full` and `due` then see 0 pending rows and do not commit | they return no `Result`. Recommended, not specified: `Frame::try_len` and `try_pending_rows`, used by `commit_if_full` and `commit_if_due`; your call (it adds public methods) |
| High | `Store::lookup_word`, `words_with_prefix`, `frame_names` (`is_err() -> None`, `let _ =`) | a failed refresh reads as "word not found" or as the old list | the same: `try_` variants, or document that these three answer from what the store last saw |
| Medium | `StoreFs::sync_dir_quietly` | a failed directory sync after a rename | deliberately ignored, with its reason beside it; no change |

## Decided here, which the user may overrule

- Rule K (unit 01) replaces the measuring half of decision 163; 3% and one commit per change stay.
- R3 replaces S3 by a kept block, not a guard; R1 replaces S2 by a flag that also serves sealed readers.
- A thread-local zstd decompressor (unit 04): one context per thread that reads blocks, until the thread ends.
- Scan memo thresholds (unit 03): any value gives the same rows; starting points 16, 65,536, 4,096 and 1 in 8.
- The store limit of unit 05 empties whole segments, least recently filled first; a damaged index found on demand is
  an error of the query, never a silent scan.
- A packed folder is never truncated; a `Files` folder keeps manifest format 2 byte for byte (unit 06).
- **A rule bent on your request:** `CLAUDE.md` puts plans in `.claude/plans/<topic>.md`; you named
  `docs/run/optimization`, so the specifications are here and there is no plan file. `DESIGN.md` is not touched yet:
  each unit names the sections and decisions to write when it is built.

## Considered and not specified

| Idea | Why not now |
|---|---|
| Tokenizing on the sender's thread (known words looked up without a lock, only new words left to the ingest thread) | the one change that would let ingest scale with producers; it reshapes `RowEncoder` and the dedup of entries. Worth a design of its own after unit 01 gives a profile |
| A waiting `flush` woken by the ingest thread | latency only; needs a wake-up handshake and loom models of its own |
| Words in shared blocks (one allocation per batch, 20-byte slots) | about a third less memory per word, but only for words loaded at open (one batch per heap block); words interned while running stay one allocation per row. `DESIGN.md` section 15 replaces the structure anyway |
| A hash tag in each word slot to skip text compares | the slot grows from 32 to 40 bytes (the padding inside `OnceLock` cannot be used): more memory per word, against the goal |
| Posting lists with skip pointers; intersections that gallop | an index format change; a posting list is decoded whole today, so the merge is not the cost |
| Index files read through `AsyncFileSystem` | today they are read with `std` on the awaiting task; unit 05 moves that read from the open to the first query but does not make it asynchronous |
| The missing blocks of an asynchronous read loaded together; `MappedSource::range` by chunk | already in `docs/TODO.md`; unchanged |
| Merging segments at a seal | fewer segments, not only fewer files; it rewrites data and row-heap offsets |
| Converting a folder between layouts | question 4 |

## Unverified

- How much of a commit and of a cold read is zstd context set-up (unit 04): rule K decides.
- Whether zstd leaves a decompression context usable after a failed frame: the design drops it instead.
- Windows behaviour of appending to a file of which another process has mapped a range (unit 06): type-check only.
- Every expected gain. The only measurements are the baseline of this machine and the figures S3 had in decision
  166. No profile was taken: `perf` needs `kernel.perf_event_paranoid` at 2 or less, and it is 4 here (question 6).

## Questions for the user

Each stands alone; the recommended option is first. Units 01 to 04 and 07 depend on none of them.

1. **What should a store keep in memory by default (unit 05)?**
   - *Keep today's behaviour; the smaller settings are opt-in (`CacheOptions::small()`).* Nothing changes for
     existing code; memory falls only for callers who ask.
   - *Make the small settings the default (indexes on demand, 64 MiB per store).* Every reader gets smaller without
     a code change; the first query of each segment pays for loading its index, a damaged index file fails a query
     instead of the open, and a store with many hot segments decodes blocks again once it passes 64 MiB.

2. **Selective caching now, or the budget of `DESIGN.md` section 15?**
   - *Unit 05 now: additive options, `cache_bytes` stays.* Small, no break; when section 15 is built its
     `working_memory` takes over and these options are folded into it.
   - *Skip unit 05 and build section 15's budget (step 1 of 15.14).* One design instead of two, but it removes
     `cache_bytes`, is breaking, and is a larger piece of work that also wants the paged words.

3. **Do the "4-5 files" include the pending rows (unit 06)?**
   - *No: five files of committed data.* While a writer is open with `PendingMode::Mapped`, the files of the live
     epoch are in the folder too (a handful per dataframe) and go at the seal; `pending_dir` moves them elsewhere
     and `PendingMode::Memory` has none. A sealed packed folder is exactly five files.
   - *Yes: pack the pending buffer too.* The chunk files of a region become one file that grows; this changes the
     mapped-region design of section 14 and its recovery, and is a unit of its own.

4. **Do folders that exist need to become packed (unit 06)?**
   - *No converter now.* New folders choose their layout; old ones stay as they are and stay readable.
   - *An offline `Store::pack(path)`.* One more unit: it copies every segment and index into the pack files under the
     writer lock and writes a format 3 manifest; the folder is then unreadable for 0.4.0 and older.

5. **Under which version do units 05 and 06 ship?** They add fields to `StoreOptions` and a manifest format.
   - *0.5.0.* `StoreOptions` gains fields (code that writes every field out must add them), and 0.4.0 cannot open a
     packed folder.
   - *0.4.1.* Only if a new field of `StoreOptions` is not counted as breaking in this crate; I would not.

6. **May I profile?** `sudo sysctl -w kernel.perf_event_paranoid=1` lets `perf record` and `perf stat` run without
   root until the next reboot. With it, unit 01's optional counts become available and the unverified zstd share can
   be read off a profile before unit 04 is built. Without it, rule K still decides everything.

7. **Who builds this?**
   - *I build units 01 to 04 and 07 in a session, one kept-or-reverted commit per change, on a quiet machine.* They
     need no answer above.
   - *An unattended relay, as for `lock-free-completion`* (`docs/run/optimization/` then gets `prompt.md`, `run.sh`
     and `relay.sh`): say so and I set it up from these documents.
   - *Nothing yet:* the specifications stand as they are.
