# AGENTS.md: instructions for coding agents

Instructions for coding agents (and the rules this repository holds them to). Two cases:

- **Sections 1 to 3:** you write code that stores or searches logs with the `adaptif-gatotkaca-logsquash` crate.
- **Section 4:** you change this repository.

Facts for people (what the crate is, how to use it, its recipes, options, column types, benchmarks, the layout and the
commands) are in [README.md](README.md). This guide describes 0.11.0.

## 1. Golden rules

1. **One writer per folder.** A second `Store::create`/`open` for writing fails with `Error::Locked`. Share one
   `Arc<Store>`/`Arc<Frame>` between threads instead; `push_row` and `commit` are made safe for you, and searches and
   reads may run on other threads at the same time. Keep the `Store` alive as long as its frames write: a frame whose
   store was dropped gets `Error::ReadOnly`. Writers of 0.2.1 or older must be stopped before a newer writer opens their
   folder (see [Upgrading from 0.2.x](README.md#upgrading-from-02x)).
2. **`seal` at the end of the period, and `commit` before you stop when you can.** With the default
   `PendingMode::Mapped`, pending rows survive a process crash and are recovered by the next `Store::open`
   (`store.recovery()` tells how many), but not a power loss or kernel crash; with `PendingMode::Memory` they are lost on
   exit. `seal` finishes the indexes and the word table and closes the store for writing. **Stop pushing before you
   seal:** from the moment a seal starts, `push_row` fails with `Error::ReadOnly` (it does not wait, since 0.4.0). If
   the seal itself fails, the store is writable again and no row is lost.
3. **Call `commit_if_due()` regularly while writing**, best from a thread of its own (for example every second; see
   [Write logs, rotating daily](README.md#write-logs-rotating-daily)). It commits at `segment_rows` (100,000) rows in a
   frame, at `commit_policy.max_bytes` (256 MiB) of pending rows, or when the oldest pending row is `max_age` old. A
   commit takes seconds to compress, but `push_row` on other threads waits only for the moment it takes the rows over
   (0.2.2), so ingest never stalls; called inline from the push loop, the loop waits for the commit. Never commit after
   every row: each commit writes a segment and tiny segments compress badly; the mapped pending buffer is what keeps rows
   safe in between.
4. **Flag the columns you will search, at schema time.** `index_words()` for word/phrase, `case_insensitive()` for
   `word_ci`, `index_equality()` for `equals`. Without a flag the search still works but scans the column.
5. **Put separate log sources into separate columns**, one wide frame is fine; nulls cost almost nothing. Use real types
   (`TimestampMs`, `U16`, ...) for timestamps and numbers, not strings: they compress better and support range and sort.
6. **Search is by word, phrase, equality and range, not substring.** Words are runs of letters and digits; every other
   character is a separate symbol. A long id, hash or number made of letters and digits is one word, found by
   scanning (slower than an indexed word); find UUIDs and base64 values with `equals`, not `word`.
7. **Handle `Error::DictionaryFull` and `Error::HeapFull`:** the row was not stored; `commit`, `seal`, create a new folder
   (for example `<root>/2026-11-21-b`) and retry the row there.
8. **Do not mix `Value` types with the schema.** `push_row` takes one `Value` per column in column order and fails with
   `Error::TypeMismatch`, `ColumnCount`, `ValueOutOfRange` otherwise. It is atomic: a failed row stores nothing.
9. **Do not delete or edit files in the folder by hand.** Commit points are atomic renames of `manifest`. In a
   packed folder do not truncate or rewrite `segments.bin` and `indexes.bin` either, also not to "clean up" after a
   failed commit: readers may have parts of them mapped, and the next commit reuses the space. Do not open
   the `lock` file either: on Unix, closing any handle of it releases the writer lock of the whole process.
10. **Local file systems only** (or tmpfs) for the folder and the `pending_dir`: not NFS or other network file systems.
    A `FileSystem` of your own (see [File systems](README.md#file-systems)) does not change this: the writer lock and
    the memory-mapped files are opened with `std` on the same paths.
11. **In async code, await a commit, a seal or a `create_frame` to its end.** Do not wrap `commit`, `commit_if_due`,
    `commit_if_full`, `seal` or `create_frame` of an `AsyncStore` in a timeout or a `select` that can drop it: a commit
    future dropped while it writes makes every later commit, seal and `create_frame` fail with `Error::Corrupt` until the
    store is opened again (rows stay readable, `push_row` goes on, and the reopen finishes the commit). Futures of reads
    may be dropped. A known limit: a file call that the dropped future had handed to the pool still runs, and a reopen at
    once can race it (an old rename of `manifest.tmp` landing on the reopen's own). Not dropping these futures avoids it.
12. **`push_row` is synchronous, also on an `AsyncFrame`.** It usually takes microseconds and can take milliseconds
    (a new chunk file of the pending buffer). With many producing tasks or threads, use the ingest writer (see
    [The ingest writer](README.md#the-ingest-writer)) instead of calling it from each.
13. **The file calls of an `AsyncStore` run on a pool that you supply: a `StorePool`**, which is a `BlockingExecutor`
    of `adaptif-gatotkaca-threadpool-interface` that can be cloned (`Clone + Send + Sync + 'static`). The crate brings
    no executor of its own and depends on no concrete pool: add a crate that implements the trait (for example
    `adaptif-gatotkaca-threadpool`, whose handle is a `GkThreadPool`) or implement it for your runtime's blocking pool.
    Give the store a pool with `AsyncStoreBuilder::new().thread_pool(pool.clone()).create(..)` (`open`,
    `open_read_only`, `build_indexes` too) or `AsyncStore::create(pool.clone(), path, options)` (and `open`,
    `open_read_only`, `build_indexes`). The store keeps the handle it is given: give a **clone** and keep the owner to
    share the pool with the rest of the program; give the owner and the pool ends with the store. A frame or cursor
    whose store owned the pool and outlived it gets `Error::Io` ("task was cancelled", or "the store was dropped" for a
    reader that follows a writer) from its reads, as it gets `ReadOnly` from `push_row`: keep the store alive (or keep
    the owner of the pool) as long as you use its frames. `store.get_threadpool()` gives back the pool handle as its own
    type (`is_my_pool()` on it says whether it owns the pool). The file calls wait in the pool's queue behind your own
    work: do not put long blocking work on a pool with fewer threads than both need.

14. **Many stores in one process share one `CacheBudget`.** A store keeps decoded blocks for the next read: at most
    `cache_bytes` (32 MiB) a segment and `cache.store_bytes` (256 MiB since 0.10.0) a store. With a store per day or
    per tenant that is 256 MiB times the stores, so make one `CacheBudget::new(bytes)` and put a clone into every
    store's `StoreOptions::cache_budget`: together they keep at most its bytes, the segment read longest ago going
    first. Use `IndexCache::OnDemand` with it (indexes loaded at open are held outside every limit). Do not close and
    reopen stores to shrink their caches; close a store you no longer read for its words and its files. A limit
    smaller than what is read at random makes every miss a block decode (about 1 ms): size it for what is read.
15. **A commit holds the segment it writes in memory**, whole, beside one index: at most the pending bytes
    (`commit_policy.max_bytes`), usually a fraction of them. Lower `max_bytes` to make commits lighter.

## 2. Errors

`Error` variants worth handling: `Locked` (another writer), `DictionaryFull`/`HeapFull` (rotate), `Corrupt`,
`UnsupportedVersion`, `TypeMismatch`, `ColumnCount`, `ValueOutOfRange`, `DateParse { column, reason }`,
`RowOutOfRange`, `InvalidQuery`, `ReadOnly`, `UnknownFrame`, `FrameExists`, `Io`.

- `Corrupt` has two kinds of cause, told apart by its message. **Damaged data** (a bad checksum, a truncated file, a
  `heap.bin` shorter than the manifest says or holding a word twice): report the folder, do not retry. **A store that
  must be opened again**: a call panicked inside the crate while it held a lock or was committing ("a call panicked
  while it held a lock of this store; open the store again"), or the future of an async commit or seal was dropped
  while it wrote (golden rule 11). Then commits, seals and `create_frame` fail, and after a panic in a push `push_row`
  too; reads still work. Drop the store and open it again: the data is intact, and with `PendingMode::Mapped` the
  pending rows are recovered. `IngestWriter::flush` returns `Corrupt` ("the ingest thread stopped") if its thread is
  gone: start a new writer.
- `ReadOnly`: writing to a read-only or sealed store, to a store that is being sealed, to a frame whose store was
  dropped, or sending to an ingest writer that was closed.
- `Io`: also what a `FileSystem` of your own returns.

## 3. Testing code that uses the crate

Use `tempfile::tempdir()` for the folder, `StoreOptions { zstd_level: 3, ..Default::default() }` to be fast, and compare a
search result against a plain filter over the rows you inserted. The crate's own tests do the same, including
`proptest` round trips, a reader process following a writer process, and a writer process killed mid-way. The
crate's tests, benchmark and measuring programs all live in the separate, unpublished crate `logsquash-tests/` (decisions
220 and 223). To test async code without a runtime, poll the future on the test
thread (a small `block_on` such as the one in `logsquash-tests/tests/async_store.rs` is enough). To test how your code
handles I/O errors, give the store a `FileSystem` that fails on demand.

**Local only, no CI.** This project is built and tested locally only. Do not add CI configuration (no `.github/workflows`,
no CI jobs) and do not plan any. Before a change to the crate is done, run `just verify` locally. It runs
`cargo fmt --check`, `cargo clippy --all-targets` and `cargo clippy --no-default-features --all-targets` with warnings
as errors, the shell lint, two source checks (`just locks`: no lock outside the places the design allows;
`just unsafe-modules`: `unsafe` only in `mapped.rs`, `filebytes.rs`, `sys.rs` and the copied code of `src/helpers`; `just no-dyn`: no `dyn`; `just no-tests`: no test line in the main crate), then `cargo test` and
`cargo test --no-default-features`. When a lock-free module changes (`gate.rs`, `snapshot.rs`, `words.rs`,
`ingest.rs`, the block cache and the file pool in `segment.rs`), also run `just miri` and `just loom`: each runs its
groups in a time box of 180 s, and a group that passes its box has failed (a deadlock or a lost wake-up).
Platform-specific behaviour (for example Windows file deletion) is covered by tests that run when someone runs
`cargo test` on that platform by hand.

## 4. Changing this repository

**No test line in the main crate** (decision 223): no `#[test]`, `cfg(test)`, loom switch, compiled doc example or
dev-dependency. A unit test of `src/<path>` goes in `logsquash-tests/unit/<path>`, where it is that module's `mod tests`;
an item only tests use goes in `logsquash-tests/unit/support/<path>`; a hook inside a function or a loom type is a patch
in `logsquash-tests/build.rs`, which fails when its anchor line changes. Compile errors of unit tests point into the copy
under `target/`: fix the file in `src/`. A module with its first unit test needs no registration.

This repository is a Rust library (edition 2024, minimum Rust 1.88) that stores logs in compact binary dataframes with
search indexes. Its layout and its `just` recipes are in [README.md](README.md#contributing).

### Taking a request
For every request, identify:
- **Context:** What the user is working on.
- **Goal:** What needs to be achieved.
- **Constraints:** Scope, technical limitations, and preferences.
- **Acceptance Criteria:** How success will be verified.

Treat these components as an internal task specification, not a mandatory output format.
Do not invent requirements. Ask only when a decision is the user's and hard to reverse; for low-impact ambiguity take
the reversible option and name the reading you took in the report.

**How to ask:** write the question in plain text in the reply and wait for the answer. The clickable question card is
not working right now; this is temporary and will be amended when it is back (the "clickable question" in "Plans"
follows it).

### Docs
The index is `docs/README.md`. `DESIGN.md` holds the design, the measurements and the decision log (section 8). Read
the section that covers an area before an architectural change, and update it when the design changes. Keep documents
by these rules; the repository has one folder for the whole crate, so:

- **One decision log**: `DESIGN.md` section 8 (not a `QA.md` in `docs/`).
- **One gotchas file**: `docs/GOTCHAS.md`, for every module (no `docs/<module>/` folders).
- **Plans** all live in `temp_plans/<topic>.md` (untracked, listed in `.gitignore`), never in a module folder or a build
  order.
- **Commits**: on the user's request only.

- **When a decision is made**, add it to the decision log in `DESIGN.md` section 8 with its reason, under the next
  number. There is no `docs/QA.md`, so that there is one log. The root `QA.md` is the record of the options behind
  decisions 29 to 59.
- **A past Q&A answer is a previous design decision, not a command.** This covers the decision log, the root `QA.md`
  and the `## Decisions (user Q&A)` of a plan. Follow it by default. If the current design is better served by
  changing it, the agent may override it (for a decision that outlives the work; one that concerns only a plan's own
  work is changed in that plan's `## Plan changes`): add a newer entry to the decision log (next number) that names the
  entry it replaces, quotes what it changes, and gives the reason. Then **retire** the old one: mark it "replaced by N"
  where it stands (do not delete or rewrite it, so the log shows what was believed then) and update the text that still
  relies on it. An entry that no longer fits the design is retired this way too, not left standing. Say in your
  report which decisions you overrode.
- **When you fix a crash or a hang**, add an entry to `docs/GOTCHAS.md`.
- **User-visible changes** go in `CHANGELOG.md`; update `README.md` and `AGENTS.md` where they describe the behaviour.
- **Say what was run.** "Builds", "type-checks" and "passes its tests" are different claims: write the one that is
  true. A performance claim comes with its numbers.

### Plans
A plan is for work that changes the public surface or the on-disk format, has more than one phase, or needs a decision
from the user. A bug fix, an internal refactor or a one-file change gets none. Such work gets a plan before code:
`temp_plans/<topic>.md`, the record of what the user and the agent agreed. Its sections, in order: `Status:`,
`## Decisions (user Q&A, <date>)` in the user's own words, `## Decided here` (the agent's choices, each with its reason),
`## What the code shows`, `## Design`, `## Phases` (each verifiable, its tests named, ending with the gate), `## Risks`
and `## Plan changes` (a dated entry for every deviation, recorded before it is acted on). Put every decision that is the
user's to them as a question (plain text for now, see "Taking a request"), recommended option first, with what each option
costs. Keep the plan after the work. A design that belongs to the crate goes into `DESIGN.md`.

### Troubleshooting: where to look first
| Problem | Read |
|---|---|
| tokenizing, a string that does not round-trip | `DESIGN.md` section 4 |
| heap, dictionary, `DictionaryFull` / `HeapFull` | `DESIGN.md` section 5 |
| dataframes, segments, column types, search | `DESIGN.md` section 6 |
| folder layout, manifest, commits | `DESIGN.md` section 7 |
| pending rows, live readers, recovery | `DESIGN.md` section 14 |
| memory use, paged words (version 3, planned; manifest format 4) | `DESIGN.md` section 15 |
| locks and their order, gates, the writer lock, file systems, async, the pool, the ingest writer | `DESIGN.md` section 16 |
| size or speed numbers | `DESIGN.md` sections 12 and 13, `README.md` "Benchmarks" |
| a known crash or hang | `docs/GOTCHAS.md` |

### Running the checks
The recipes are listed by `just --list`, and the table of what each one checks is in
[README.md](README.md#commands). Run a tool through its recipe, so its flags and configuration are the ones the gate
uses. The recipes keep their output short on purpose (quiet flags, concise formats): read the failure, not the log. The
gate runs on the host only.

**The benchmarks are not part of the gate and are run by name**: `just bench-commit` and `just bench-cache` (the
measuring examples: instructions, CPU time, peak memory and bytes on disk for each phase, `logsquash-tests/examples/common/measure.rs`)
and `just bench` (criterion, the only recipe that builds it: it is behind the feature `bench-heavy`, decision 218). Do
not add a benchmark crate as a dependency that is always built. On a machine that runs other work,
compare two builds by instructions and memory, not by wall-clock time.

**Every Miri group and every loom binary runs in a time box of 180 s** (`scripts/timebox.sh`), and is sized to end well
inside it (`just miri` about 5 minutes in all, `just loom` under 1). A run that passes its box is killed and the
recipe **fails** with "exceeded 180 s: a deadlock, a lost wake-up, or a scenario that is not sized for this checker":
treat it as a failure to explain, never as slowness to wait out. A new concurrent test is one race per test, with its
counts cut down under `cfg!(miri)`; a test Miri cannot run (real files, memory maps, zstd, child processes, a
proptest) carries `#[cfg_attr(miri, ignore = "<the reason>")]`. Name a module's group by `<module>::tests::`: a bare
`<module>::` also matches tests of other modules whose names end in the word.

### Tools on this machine
These are installed on every machine an agent works on. Use them instead of a slower or noisier equivalent.

| Need | Use | Instead of |
|---|---|---|
| Search file contents | `rg -n 'pattern'`; `rg -l` for file names only; `rg -c` for counts | `grep -r` |
| Find files | `fd name`; `fd -e <ext>`; `fd -t d` for directories | `find` |
| Part of a file | the read tool with a line range, or `bat -pp -r 40:80 <file>` | printing the whole file |
| One field of JSON, YAML or TOML | `jq '.<field>' <file>.json`; `yq '.<key>' <file>` (YAML or TOML) | reading the file |
| The shape of a directory | `tree -L 2 --gitignore` | `ls -R` |
| What changed | `git --no-pager diff --stat`, then the diff of the file you need | the whole diff |
| A shell script | `just check-shell` (`shellcheck`, `shfmt`) | reading it for mistakes |
| Any workflow | `just <recipe>` (`just --list` shows them) | retyping its commands |

`rg` and `fd` skip what `.gitignore` excludes; pass `rg -uu` or `fd -u` only when you mean to search ignored and
hidden files. `fzf` and `delta` are for a person at a terminal: in a script, `fzf --filter=<text>` matches without
a prompt, and a diff is read with `git --no-pager`.

**Rust.** Build through `just`: it sets `RUSTC_WRAPPER=sccache` and, on unix other than macOS, links with `mold`.
Neither is written into `Cargo.toml` or `.cargo/config.toml`, where it would leak into cross builds. Another target
is checked, never assumed: `cargo xwin check --target x86_64-pc-windows-msvc` for Windows, and `zig` as the C
compiler and linker for other cross targets (through its cargo wrapper where the repository has one), with the
host's flags removed (`env -u RUSTFLAGS`). A target that was only checked "builds" or "type-checks"; only a target
whose tests ran "works".

### Formatting and lint
The formatting rules live in the `Justfile`. `just fmt` applies them and `just check` (part of `just verify`) fails on
code that does not match them. Nothing formats a file as you edit it, so after an edit run `just fmt`. Do not hand-format
and do not spend a turn on layout.

- **Rust**: `fmt-rust` runs `cargo fmt`, configured by `rustfmt.toml` (edition 2024, width 140,
  `use_small_heuristics = "Max"`). `check-rust` also runs `cargo clippy -- -D warnings`, with and without default
  features. `rust-toolchain.toml` pins the compiler. Lint preferences are crate-level attributes at the top of
  `src/lib.rs`, and `#[rustfmt::skip]` where a table reads better unformatted (DESIGN.md section 10).
- **Shell**: `fmt-shell` runs `shfmt` with the `shfmt_flags` variable in the `Justfile` (`-i 4 -ci`), and `check-shell`
  runs `shellcheck` and the same `shfmt` check.

A format or lint rule is changed in the `Justfile` or its configuration file, with the reason in the decision log. A rule
silenced on one line carries a comment saying why.

### Rules
- **An explicit user request wins over these rules.** If the user asks for something a rule forbids or skips (a commit,
  skipping the gate, an override of a decision), do it, and say in the report which rule you bent. Where the request
  puts data on disk or the soundness of `unsafe` at risk, say so once before you act, then follow the user's answer.
- **Always run `just verify` before saying work is done**, and report its real result. A change that touches only
  `.md` files needs `just fmt` instead; say in the report that `just verify` was not run.
- Commit, tag, push and publish only when the user asks.
- **Local only, no CI** (decision 123). Do not add CI configuration or plan any. Platform-specific behaviour is covered
  by tests that someone runs by hand on that platform.
- **Benchmarks come from various computers, so measure your own baseline** (and by instructions when the machine is
  in use, decision 218). The numbers in `DESIGN.md`, `README.md`
  and `docs/` were taken on different machines and are not comparable with this one. In a speed run, first measure
  the baseline (the code before your change) on the computer you are working on, then measure the change there, and
  compare those two. Never judge a change against an old figure from the documents. Say which machine the numbers
  came from when you record them. The method is `DESIGN.md` decision 163 (criterion `--save-baseline`, alternating
  runs, kept at 3% better and none 3% worse). Measure on a quiet machine: the 8-reader contention figure spreads 15 to
  40% from run to run when the machine is busy, so nothing else may run during a measurement.
- **No `dyn`** (decision 189): use a generic, an enum with a `match` or an enum of the cases. `just no-dyn` checks it; the one
  exception is a signature the standard library chooses (`Error::source`), marked `// dyn-allowed: <reason>`.
- **Both feature sets must work.** `mmap` is on by default and the crate must also pass without it; the gate runs both.
- **`unsafe` stays in `mapped.rs`, `filebytes.rs` and `sys.rs`** (decision 225), apart from third-party code copied into `src/helpers` (decision
  224: keep each copy's `VENDORED.md` and licences, and do not edit its logic) (`lib.rs` has `#![deny(unsafe_code)]`;
  `just unsafe-modules` checks it). The rules that make it sound are at the top of `mapped.rs`, of `filebytes.rs` and of `sys.rs`: keep
  them true, and update them with the code. The crate supplies no blocking executor and depends on
  `adaptif-gatotkaca-threadpool-interface` alone: the caller supplies the pool, and only the `logsquash-tests` crate may
  depend on a concrete one (`adaptif-gatotkaca-threadpool`) (decisions 199 and 220).
- **Corrupt data returns `Error::Corrupt`, never a panic**: folders are read back from disk and can be damaged.
- **Folders on disk outlive the code.** A format change needs a version bump and a stated answer for folders written by
  earlier versions (`README.md`, "Limits and semantics").
- **Minimum Rust is 1.88, and raising it is a minor version bump** (`README.md`, "MSRV"). The pinned toolchain is newer,
  so the gate does not check this. Re-check it when dependencies change.
