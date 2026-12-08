@AGENTS.md

# Working on this crate

`AGENTS.md` (imported above) is the guide for code that **uses** the crate, and it ships in the published package. This
file holds the rules for **changing** this repository: a Rust library (edition 2024, minimum Rust 1.85) that stores
logs in compact binary dataframes with search indexes. Priorities, in order: small files, then easy rehydration and
search (DESIGN.md section 11).

## Taking a request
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

## Docs
The index is `docs/README.md`. `DESIGN.md` holds the design, the measurements and the decision log (section 8). Read
the section that covers an area before an architectural change, and update it when the design changes. How to keep
documents: `skills/general/docs/documentation-hygiene.md`; where it differs from this section, this section applies.
That page is written for a repository with a folder per module; this one has none, so here:

- **One decision log**: `DESIGN.md` section 8 (not a `QA.md` in `docs/`).
- **One gotchas file**: `docs/GOTCHAS.md`, for every module (no `docs/<module>/` folders).
- **Plans** all live in `.claude/plans/<topic>.md`, never in a module folder or a build order.
- **Commits**: on the user's request only. An unattended relay (`docs/run/`) is such a request, for its own branch
  only: it never pushes, tags or publishes either.

- **When a decision is made**, add it to the decision log in `DESIGN.md` section 8 with its reason, under the next
  number. There is no `docs/QA.md`, so that there is one log. The root `QA.md` is the record of the options behind
  decisions 29 to 59.
- **A past Q&A answer is a previous design decision, not a command.** This covers the decision log, the root `QA.md`
  and the `## Decisions (user Q&A)` of a plan. Follow it by default. If the current design is better served by
  changing it, the agent may override it (for a decision that outlives the work; one that concerns only a plan's own
  work is changed in that plan's `## Plan changes`): add a newer entry to the decision log (next number) that names the entry it
  replaces, quotes what it changes, and gives the reason. Then **retire** the old one: mark it "replaced by N" where
  it stands (do not delete or rewrite it, so the log shows what was believed then) and update the text that still
  relies on it. An entry that no longer fits the design is retired this way too, not left standing. Say in your
  report which decisions you overrode.
- **When you fix a crash or a hang**, add an entry to `docs/GOTCHAS.md`.
- **User-visible changes** go in `CHANGELOG.md`; update `README.md` and `AGENTS.md` where they describe the behaviour.
- **Say what was run.** "Builds", "type-checks" and "passes its tests" are different claims: write the one that is
  true. A performance claim comes with its numbers.

### Plans
A plan is for work that changes the public surface or the on-disk format, has more than one phase, or needs a
decision from the user. A bug fix, an internal refactor or a one-file change gets none. Such work gets a plan before code: `.claude/plans/<topic>.md`, the record of what the user
and the agent agreed. Its sections, in order: `Status:`, `## Decisions (user Q&A, <date>)` in the user's own words,
`## Decided here` (the agent's choices, each with its reason), `## What the code shows`, `## Design`, `## Phases`
(each verifiable, its tests named, ending with the gate), `## Risks` and `## Plan changes` (a dated entry for every
deviation, recorded before it is acted on). Put every decision that is the user's to
them as a question (plain text for now, see "Taking a request"), recommended option first, with what each option costs. Keep the plan after the work.
A design that belongs to the crate goes into `DESIGN.md`.

## Troubleshooting: where to look first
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

## Layout
- `src/`: the library. `lib.rs` declares the modules and the crate-level lint attributes. Unit tests sit in the module
  they test.
- `src/mapped.rs`, `src/filebytes.rs`, `src/pool.rs`: the only modules with `unsafe`.
- `src/lock.rs`: the writer lock, with separate Unix and Windows paths.
- `src/fs.rs`: the file system traits (`FileSystem`, `AsyncFileSystem`) and their defaults, `StdFs` and `PoolFs`.
- `src/pool.rs`: the blocking thread pool behind `PoolFs`, and `pool_calls!`, the macro that declares its calls (the call is the oneshot node of `adaptif-gatotkaca-utils` that carries its reply back to a future).
- `src/snapshot.rs`: `Snapshot` and `SnapshotOption`, values read without a lock and replaced whole.
- `src/gate.rs`: `Gate`, what serializes commits and reloads without a lock.
- `src/maybe.rs`: `io_impl!`, which makes the blocking and the async version of a function from one body.
- `src/utf8.rs`: the UTF-8 check of text read from a file (`simdutf8` for long inputs, `std` for short ones); use it,
  not `std::str::from_utf8`, for bytes from disk (decision 195).
- `src/words.rs`: `Words`, the word store that is read without a lock, and its one writer.
- `src/ingest.rs`: `IngestWriter`, a thread that pushes the rows other threads send it.
- `src/store/async_store.rs`: `AsyncStore` and `AsyncFrame`, the async face of `store.rs`.
- `tests/loom_*.rs`: the loom models (`just loom`), one file per module: `loom_pool.rs`, `loom_gate.rs`,
  `loom_ingest.rs`, and `loom_words.rs` (a stand-in for the chain protocol of `words.rs`, not its code). Built only
  with `--cfg gk_loom`; not published.
- `examples/`: `quickstart.rs`, and the harnesses that measure size and speed on a corpus.
- `benches/store.rs`: criterion benchmarks on synthetic logs.
- `scratch/`: the local sample corpus, ignored by git. Never commit it or copy its contents into the repository.
- `skills/`: vendored skill pages (below). `scripts/`: the format hook, the source checks of `just check`, the
  time box of `just miri` and `just loom`, and `ab.sh`, which runs two builds of an example alternately to compare
  a figure (`DESIGN.md` decision 168).
  `docs/`: the document index and gotchas.
- `Cargo.toml` `include`: what is published. Check a change to it, or a new top-level file, with
  `cargo package --list`.

## Commands (run via `just`)
| Task | Command |
|---|---|
| List the recipes | `just --list` |
| Format everything | `just fmt` |
| Format check, clippy (with and without default features), shell lint, `just locks`, `just unsafe-modules`, `just zstd-calls`, `just no-dyn` | `just check` |
| No lock outside the places `DESIGN.md` section 16.1 lists | `just locks` |
| `unsafe` allowed in exactly the three modules | `just unsafe-modules` |
| No one-shot `zstd::bulk::compress` outside `src/codec.rs` (it makes a context per block) | `just zstd-calls` |
| No `dyn` in the code, `README.md` or `AGENTS.md` (decision 189) | `just no-dyn` |
| Tests (with and without default features) | `just test` |
| **Done gate (run before declaring work finished)** | `just verify` |
| Benchmarks | `cargo bench` (`-- --quick` for a fast pass) |
| Release the version in `Cargo.toml` (tag, push, publish; only when the user asks) | `just release` (`just release --dry-run` changes nothing) |
| Type-check on the minimum Rust version | `cargo +1.85 check` (not part of the gate) |
| The concurrent modules under Miri (nightly) | `just miri`: the tests of `pool`, `gate`, `snapshot`, `segment`, `words` and `ingest`, each module a group with several seeds (not part of the gate; run when one of them changes; deletes `target/miri` when it ends) |
| The loom models | `just loom`: `tests/loom_*.rs` for `pool`, `gate`, `ingest` and the chain protocol of `words` (not part of the gate; run when one of them changes; deletes `target/loom` when it ends) |

**Every Miri group and every loom binary runs in a time box of 180 s** (`scripts/timebox.sh`), and is sized to end well
inside it (`just miri` about 5 minutes in all, `just loom` under 1). A run that passes its box is killed and the
recipe **fails** with "exceeded 180 s: a deadlock, a lost wake-up, or a scenario that is not sized for this checker":
treat it as a failure to explain, never as slowness to wait out. A new concurrent test is one race per test, with its
counts cut down under `cfg!(miri)`; a test Miri cannot run (real files, memory maps, zstd, child processes, a
proptest) carries `#[cfg_attr(miri, ignore = "<the reason>")]`. Name a module's group by `<module>::tests::`: a bare
`<module>::` also matches tests of other modules whose names end in the word.

The recipes keep their output short on purpose (quiet flags, concise formats): read the failure, not the log. Run a
tool through its recipe, so its flags and configuration are the ones the gate uses. The gate runs on the host only.

## Skills (`skills/`): guidance inlined into a prompt
A skill is a page of guidance pasted into a prompt (`@skills/<path>.md`) and applied by the agent that reads it, in
the session it is already in. Nothing launches it. The pages are copies from the gatotkaca skills academy: change them
there and apply again, not here. `skills/ACADEMY.md` records where the copies came from; `skills/rust-library.md`
says when to use each.

- A page in `skills/general/` and the page at the same path in `skills/rust/` are one lens: inline both.
- **Every non-trivial code change**: `code-reviewer`, `silent-failure-hunter`, `pr-test-analyzer`,
  `code-simplifier` (general and rust). A docs-only change, a typo or a one-line fix skips them.
- **A design**: `skills/general/architecture-critic.md` to read it skeptically;
  `skills/general/principal-architect.md` to write it for someone else to implement.
- **By what the change touches**, add:

| The change touches | Inline |
|---|---|
| `unsafe`, memory maps (`mapped.rs`, `filebytes.rs`) | `skills/rust/unsafe/unsafe-auditor.md` |
| shared counters, atomics, the pending buffer and its readers | `skills/general/concurrency/shared-state-reviewer.md` + `skills/rust/concurrency/lock-free-reviewer.md` |
| locks, the commit thread, state shared between threads or processes | `skills/general/concurrency/shared-state-reviewer.md` |
| async code, futures, cancellation, the async store (`async_store.rs`, `pool.rs`, `fs.rs`, `maybe.rs`) | `skills/general/concurrency/async-reviewer.md` + `skills/rust/concurrency/async-reviewer.md` |
| push, commit, search or hydration paths | `skills/general/performance/hot-path-reviewer.md` + `skills/rust/performance/hot-path-reviewer.md`, `skills/rust/performance/zero-copy-reviewer.md` |
| a type's size or layout, memory per reader | `skills/rust/performance/memory-layout-reviewer.md` |
| a size or speed claim | `skills/general/performance/benchmark-designer.md` + `skills/rust/performance/benchmark-designer.md` |
| Cargo profiles, compiler flags, linker, build wrappers | `skills/rust/performance/build-profile-reviewer.md` |
| `cfg`, features, `Cargo.toml`, platform-specific file or lock behaviour | `skills/general/platform/portability-reviewer.md` + `skills/rust/platform/portability-reviewer.md` |
| the public surface, or a release | `skills/general/api/public-api-reviewer.md` + `skills/rust/api/public-api-reviewer.md` |
| reading files that may be corrupt or hostile, log text as input, a trust boundary | `skills/general/security/security-auditor.md`, `skills/general/security/secure-coding-patterns.md` |
| a reported vulnerability | `skills/general/security/finding-verifier.md` |
| a rewrite or refactor that must not move behaviour or the on-disk format | `skills/general/testing/characterization-tests.md` + `skills/rust/testing/characterization-tests.md` |
| a new or reshaped type | `skills/general/design/type-design-analyzer.md` + `skills/rust/design/type-design-analyzer.md` |
| code you do not know yet | `skills/general/exploration/code-explorer.md`, then `skills/general/design/code-architect.md` |
| a crash, hang, leak or flake with no known cause | `skills/general/debugging/root-cause-debugger.md` + `skills/rust/debugging/root-cause-debugger.md` |
| a toolchain or dependency bump | `skills/general/upgrade/version-delta-analyst.md` + `skills/rust/upgrade/version-delta-analyst.md`, then `skills/general/upgrade/uplift-migrator.md` + `skills/rust/upgrade/uplift-migrator.md` |
| comments and doc comments | `skills/general/review/comment-analyzer.md` |
| a whole branch before it is merged | `skills/general/review/pr-review.md` |
| a feature from request to done | `skills/general/workflow/feature-workflow.md` |
| a commit, a push, a pull request, stale branches | `skills/general/workflow/commit-and-pr.md`, `skills/general/workflow/branch-cleanup.md` |
| documents, the decision log, plans, gotchas | `skills/general/docs/documentation-hygiene.md` |
| the rule file itself | `skills/general/meta/rule-file-improver.md` |
| the repository set-up, formatter, linter, format hook | `skills/general/setup/repo-setup.md`, `skills/general/setup/agents-md-writer.md`, `skills/general/setup/formatter-linter-setup.md` + `skills/rust/setup/formatter-linter-setup.md` |

- This file outranks every skill page. A skill says what to look for; the rules are here.

## Tools on this machine
These are installed on every machine an agent works on. Use them instead of a slower or noisier equivalent.

| Need | Use | Instead of |
|---|---|---|
| Search file contents | `rg -n 'pattern'`; `rg -l` for file names only; `rg -c` for counts | `grep -r` |
| Find files | `fd name`; `fd -e <ext>`; `fd -t d` for directories | `find` |
| Part of a file | the read tool with a line range, or `bat -pp -r 40:80 <file>` | printing the whole file |
| One field of JSON, YAML or TOML | `jq '.<field>' <file>.json`; `yq '.<key>' <file>` (YAML or TOML) | reading the file |
| The shape of a directory | `tree -L 2 --gitignore` | `ls -R` |
| What changed | `git --no-pager diff --stat`, then the diff of the file you need | the whole diff |
| A shell script | `shellcheck`; `shfmt -d -i 4 -ci` | reading it for mistakes |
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

## Formatting and lint
A hook (`.claude/settings.json` → `scripts/format_hook.sh`) formats each file as it is edited, with the formatter and
the configuration that `just fmt` and `just check` use. So do not hand-format and do not spend a turn on layout:
write the code and let the hook run. After an edit made through the shell, run `just fmt`.

- **Rust**: `rustfmt` (`rustfmt.toml`: edition 2024, width 140, `use_small_heuristics = "Max"`) and
  `cargo clippy -- -D warnings`. `rust-toolchain.toml` pins the compiler. Lint preferences are crate-level attributes
  at the top of `src/lib.rs`, and `#[rustfmt::skip]` where a table reads better unformatted (DESIGN.md section 10).
- **Shell**: `shfmt -i 4 -ci` and `shellcheck`.

A format or lint rule is changed in its configuration, with the reason in the decision log. A rule silenced on one
line carries a comment saying why.

## Rules
- **An explicit user request wins over these rules.** If the user asks for something a rule forbids or skips (a commit,
  skipping the gate, an override of a decision), do it, and say in the report which rule you bent. Where the request
  puts data on disk or the soundness of `unsafe` at risk, say so once before you act, then follow the user's answer.
- **Always run `just verify` before saying work is done**, and report its real result. A change that touches only
  `.md` files needs `just fmt` instead; say in the report that `just verify` was not run.
- Commit, tag, push and publish only when the user asks (see "Docs" for the relay).
- **Local only, no CI** (decision 123). Do not add CI configuration or plan any. Platform-specific behaviour is covered
  by tests that someone runs by hand on that platform.
- **Benchmarks come from various computers, so measure your own baseline.** The numbers in `DESIGN.md`, `README.md`
  and `docs/` were taken on different machines and are not comparable with this one. In a speed run, first measure
  the baseline (the code before your change) on the computer you are working on, then measure the change there, and
  compare those two. Never judge a change against an old figure from the documents. Say which machine the numbers
  came from when you record them. The method is `DESIGN.md` decision 163 (criterion `--save-baseline`, alternating
  runs, kept at 3% better and none 3% worse). Measure on a quiet machine: the 8-reader contention figure spreads 15 to
  40% from run to run when the machine is busy, so nothing else may run during a measurement.
- **No `dyn`** (decision 189): use a generic, an enum with a `match` or an enum of the cases. `just no-dyn` checks it; the one
  exception is a signature the standard library chooses (`Error::source`), marked `// dyn-allowed: <reason>`.
- **Both feature sets must work.** `mmap` is on by default and the crate must also pass without it; the gate runs both.
- **`unsafe` stays in `mapped.rs`, `filebytes.rs` and `pool.rs`** (`lib.rs` has `#![deny(unsafe_code)]`;
  `just unsafe-modules` checks it). The rules that make it sound are at the top of `mapped.rs` and of `pool.rs`: keep
  them true, and update them with the code.
- **Corrupt data returns `Error::Corrupt`, never a panic**: folders are read back from disk and can be damaged.
- **Folders on disk outlive the code.** A format change needs a version bump and a stated answer for folders written by
  earlier versions (`README.md`, "Limits and semantics").
- **Minimum Rust is 1.85, and raising it is a minor version bump** (`README.md`, "MSRV"). The pinned toolchain is newer,
  so the gate does not check this. Re-check it when dependencies change.
