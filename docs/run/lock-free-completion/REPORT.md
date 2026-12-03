# Report: the relay `lock-free-completion`, 2026-12-03

## The outcome

The checks are done, and so are the measurements. All four speed changes were reverted. Nothing was merged, pushed,
tagged or published. The work is on the branch `lock-free-completion`, waiting for your review.

- **The checks of the lock-free code ran on Linux and are green.** `just verify`, `just miri` and `just loom` all
  passed. The open items of `docs/TODO.md` on checker coverage are closed. The refresh of a mapped region keeps
  the longer chunk list through `Snapshot::keep_longer`: the same `rcu` as before, moved where Miri can test it (no
  change of behaviour). There is also one new guard: `just test` runs each `cargo test` with a 300 s limit, so a lost
  wake-up fails the gate instead of hanging it.
- **0.4.0 against 0.2.2 is measured for the first time,** on this machine (Linux x86_64, AMD Ryzen 5 7520U). 16 of the
  19 criterion benchmarks are faster. The searches that a quick run during the 0.4.0 work showed 2 to 16% slower are
  faster here: equality at 0.74 to 0.75 of the 0.2.2 time, phrase at 0.92 to 0.95. A commit's peak memory is the same
  as before (192,348 KiB against 194,856 KiB). With 8 reader threads beside a writer, 0.4.0 reads 3.95 times as many
  rows per second as 0.2.2. 0.2.2 reads fewer rows with 8 readers than with 4. The figures are in `DESIGN.md`
  section 16.13.
- **The four speed changes all failed the keep rule.** On this machine, the main figure (reads per second with 8
  readers) changes by 15 to 40% between two runs of the same binary. That is wider than the 3% the rule asks for. One
  change measured 8% faster for the worker and 14% slower for the judge, with the same code.

The branch differs from master in four ways. The code has `Snapshot::keep_longer`, and one test (`ingest`) waits
before it counts lanes. `just test` has its time limit, and `benches/store.rs` has a new `ingest` group. The
documents changed too: `DESIGN.md`, `README.md`, `AGENTS.md`, `CHANGELOG.md`, `docs/TODO.md`, `docs/GOTCHAS.md` and
the plan. `Cargo.toml` is still 0.4.0.

## What each node did

| Node | Model | What it did |
|---|---|---|
| `baseline` | Haiku | Built 0.2.2 (tag `v0.2.2`, in a worktree it removed afterwards) and 0.4.0. Ran the criterion suite twice on each, alternating the versions, and saved the `before` baseline. Measured commit memory and reader scaling three times each. |
| `checks` | Sonnet | C1 to C9: added `keep_longer` and its test. The plan's version of the test did not catch the bug it was meant to catch; the strengthened one catches it in 199 of 200 runs. It also fixed a latent flake in an ingest test, added the time limit to `just test`, ran Miri twice and loom once (all green), and updated the docs. |
| `checks_judge` | Opus | Mutated the code by hand to confirm that C1, C5 and C6 each catch what they should. Made three small corrections to `DESIGN.md` 16.14. |
| `speed` | Sonnet | Added the `ingest` benchmark. Tried S1 to S4 under the keep rule and kept only S2. Ran the whole suite against `before`. |
| `speed_judge` | Opus | Measured S2 again with freshly built binaries. It came out 0.864, below the rule, so the judge reverted it. Every speed change is now reverted. |
| `report` | Sonnet | Measured the branch the way `baseline` measured 0.4.0. Wrote `DESIGN.md` 16.13 and decisions 163 to 167, the README benchmark text, the CHANGELOG line, `docs/TODO.md`, the plan's status and this report. |

## The speed changes

Each change was one commit, measured before and after. The rule: keep a change only if one named figure is 3% better
and none is 3% worse. A criterion ratio is new over old, so lower is faster. A contention ratio is reads per second,
new over old, so higher is faster.

| Change | What it did | Figures | Verdict |
|---|---|---|---|
| S1 | The two counters of an ingest lane on separate cache lines | `ingest/4 senders x 25,000 rows, then close` 0.9985 | reverted: no gain |
| S2 | A read of a writable store skips upgrading the store's `Weak` | worker: contention `row` at 8 readers 1.0809, `hydrate one random row` 1.0041; judge's repeat: 0.864 and 1.0253 | reverted by the judge |
| S3 | A cached block is read under an `arc-swap` guard instead of a cloned `Arc` | `page of 50` 0.70, `time range` 0.70, `single char scan` 0.94, `phrase` 0.95, `hydrate 100 consecutive rows` 0.955; but `prefix suggestions` 1.0697, contention `row` 0.7608, contention `search` 0.9231 | reverted |
| S4 | A `View` holds the frame state once | `hydrate one random row` 1.0264, contention `row` 0.8692 | reverted |

S3 is the change most likely to be worth another try. Its search gains were large and held up on a second run. It
was reverted because of `prefix suggestions`, which runs code S3 does not touch, and because of the noisy contention
figure. `git revert 5f2f793` brings it back. Its two new tests have never run under Miri.

## Decided unattended

- The Miri group `words` keeps 2 seeds, even though it takes 167 to 168 s of its 180 s limit. Using fewer seeds or a
  smaller scenario would weaken the check. (`checks_judge`)
- The judge's revert commits were reworded to one line that says why, as the relay's commit rule asks. (`speed_judge`)

Every other point where the work differs from the plan is listed under "Plan changes" at the end of
`.claude/plans/lock-free-completion.md`.

## For you

- **Review the branch `lock-free-completion`, then merge it.** The relay may not merge.
- **Version and release:** `Cargo.toml` is still 0.4.0, and the changes are under `## [Unreleased]` in
  `CHANGELOG.md`. You choose the version.
- **`cargo +1.85 check --all-targets`:** Rust 1.85 is not installed here, and the relay did not install it.
- **`cargo xwin check --target x86_64-pc-windows-msvc`:** not run by the relay.
- **Size the Miri group `words` for this machine:** it has 13 s of headroom in its time limit. `CLAUDE.md` also says
  `just miri` takes about 5 minutes; here it takes about 9.
- **Before more speed work, use a quieter measure:** fewer readers than CPUs, longer or more runs, or counts of cache
  misses. `docs/TODO.md` lists the speed work that was not done.
- **The `speed` node's whole-suite comparison against `before` stops at the `ingest` group.** That group has no
  `before` baseline, so criterion exits with an error after running the other groups. A new `before` baseline would
  fix this.

## For the user

From the final judge, which read `git diff master...HEAD` against the plan and the batons of every node.

- **Review first: the code, which is small.** `src/snapshot.rs` (`keep_longer` and its test), `src/mapped.rs` (its
  one caller), `src/ingest.rs` (the wait in one test), `Justfile` (`test-rust` in its time box) and
  `benches/store.rs` (group `ingest`). Then `DESIGN.md` decisions 160 to 167 and section 16.13. Then `README.md`
  "Benchmarks": the plan said to add a pointer only, and the node `report` also replaced the paragraph "Not measured
  yet", which had become false.
- **The figures were checked.** Every figure in 16.13, decisions 163 to 167 and this report is in a baton of the relay
  (`.relay/lock-free-completion/*.md`, not in git) with its command; the ratios of the criterion table were computed
  again from the raw figures and agree. Two corrections were made: 16.13 credited the spread 1,138,176 to 2,007,429 to
  unit `speed` (it was its judge's runs), and this report called `keep_longer` a fix (it moves the same `rcu`).
- **Decided unattended by the final judge:** the `report` node's three steps past the plan's letter stay (the README
  paragraph above, a documentation line in `CHANGELOG.md`, a fifth item in `docs/TODO.md` for S3). Each makes a
  document true or records work the run found; none changes code, and undoing them would leave a false sentence.
- **Miri `words` is tighter than 16.14 says.** The runner's own `just miri` runs after the two judges took 170 s and
  169 s for `words` (`.relay/lock-free-completion/checks_judge.miri.log`, `speed_judge.miri.log`), 10 s inside its
  180 s box; 16.14 quotes the worker's 168 s and 167 s. A run that passes the box on a busier machine is this sizing,
  not a deadlock.
