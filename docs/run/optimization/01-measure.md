# Unit 01: a measure quiet enough to decide

**Status:** specified, not built. Nothing here was compiled or run except the baseline named under "Facts".

**Scope.** The benchmarks, the examples and the keep rule that the other units of this folder are judged by. No change
to `src/`. Out of scope: any speed change itself.

**Decisions it rests on.**
- User (`DESIGN.md` decision 163, quoted): "Internal only": no public API or format change. *This bound a speed
  change of the plan `lock-free-completion`; units 05 and 06 of this folder change the public surface and the format on
  the user's request of 2026-12-03, and say so in their own headers.*
- User (`CLAUDE.md`, "Rules"): "Benchmarks come from various computers, so measure your own baseline."
- Mine: the keep rule K below replaces the measuring half of decision 163 (the alternating runs of
  `examples/contention.rs` at 8 readers). Reason: decision 163 itself records that this figure cannot tell a 3%
  change on this machine. Log it as decision 168 when this unit is built (text in part 4).

**Depends on:** nothing. **Owns:** `benches/store.rs`, `examples/readers.rs` (new), `examples/reader_memory.rs` (new),
`scripts/ab.sh` (new).

**Facts** (read at commit `718df0a`, branch `lock-free-completion`):
- `benches/store.rs` has five groups (`tokenizer`, `dataframe`, `store`, `read` with `search`, `ingest`) over one
  synthetic store of 100,000 rows written with `zstd_level: 3` (`options`, `committed`).
- A quick run of the suite on this machine on 2026-12-03 is in `baseline-quick.txt` beside this file
  (`cargo bench --bench store -- --quick --noplot`; Linux x86_64, AMD Ryzen 5 7520U, 8 logical CPUs). It agrees with
  `DESIGN.md` 16.13 within 5%. The two slowest searches are scans: `search/phrase` 56.7 ms and
  `search/single char scan` 54.0 ms, against 0.1 to 0.8 ms for the indexed ones.
- `examples/contention.rs` runs N readers, a paced writer and a committer: 10 threads on 8 CPUs at N = 8.
- `perf` is installed, but `/proc/sys/kernel/perf_event_paranoid` is 4 on this machine, so `perf stat` and
  `perf record` fail without root. **Unverified:** that the user will lower it; the rule K does not need it.

## 1. Interfaces and data

### 1.1 `examples/readers.rs` (new)

```text
cargo run --release --example readers -- <seconds> <threads,threads,..> <row|page|scan> [sealed|writable]
```

- Builds, in a temporary folder, the store of `benches/store.rs` (`schema`, `row`, `fill`, `options`: copy them as
  `examples/contention.rs` does; 100,000 rows, `zstd_level: 3`). `sealed` (the default): `seal`, drop the store, open
  it with `Store::open_read_only`. `writable`: keep the `Store` that wrote it and read through its frame.
- For each thread count N: N threads start together on a `Barrier` and run for `<seconds>`; each counts its own reads;
  **no other thread runs** (no writer, no committer). One read is:
  - `row`: `frame.row(rng.next() % 100_000)`;
  - `page`: `frame.search_page(&Query::new().equals(2, Value::Str("ERROR")), &Page { order_by: Some(OrderBy { column: 0, descending: true }), offset: 0, limit: 50 })`;
  - `scan`: `frame.count(&Query::new().phrase(3, "attempt 3"))`.
- Prints one line per N, and nothing else on stdout: `readers=<N> mix=<mix> reads_per_s=<total / seconds, integer>`.
- Each thread's generator is `Rng(0x9E37_79B9 + thread index)`, so two runs read the same rows.
- It uses only calls that exist in 0.4.0 (no option of unit 05 or 06), so one file measures before and after.

### 1.2 `examples/reader_memory.rs` (new)

```text
/usr/bin/time -v cargo run --release --example reader_memory -- <mode>
```

- `<mode>` is `default`, or, once unit 05 is built, `small` (`CacheOptions::small()`). Until then `small` exits with
  status 2 and the message `mode 'small' needs unit 05`.
- Builds the benchmark store with `segment_rows: 10_000` (10 segments), seals it, opens it read-only with the
  options of the mode, then: counts `Query::new().word(3, "rejected")` once, and reads every 7th row with `frame.row`.
  Prints the two results (the count, the number of rows read) so the work cannot be optimised away.
- The figure is "Maximum resident set size" of GNU time, as for `examples/commit_memory.rs`.

### 1.3 New benchmarks in `benches/store.rs`

Each is added in the commit named in "Integration", before the change it measures, so that a `pre` baseline exists.

| Group / name | Store | What one iteration does | Unit that needs it |
|---|---|---|---|
| `read/iterate 10,000 rows` | `committed()` | `frame.rows().take(10_000)` consumed, each row `unwrap`ped | 02 |
| `read/hydrate one random row (cache_bytes 0)` | `committed()` opened with `cache_bytes: 0` | `frame.row(rng.next() % ROWS)` | 04 |
| `store/commit 20k rows with indexes (zstd 19)` | as the zstd 3 one, `zstd_level: 19`, `sample_size(10)` | as the zstd 3 one | 04 |
| `scan/word 'rejected' (no index)` | `unindexed()` | `count(word(3, "rejected"))` | 03 |
| `scan/word, case-insensitive (no index)` | `unindexed()` | `count(word_ci(3, "REJECTED"))` | 03 |
| `scan/equals level = ERROR (no index)` | `unindexed()` | `count(equals(2, Str("ERROR")))` | 03 |
| `search/word 'user7' + whole-day range` | `committed()` | `count(word(3, "user7").range(1, Some(Str("2026-11-18T00:00:00Z")), Some(Str("2026-11-18T23:59:59Z"))))` | 03 |
| `search/word + one hour (10 segments)` | `segmented()` | `count(word(3, "rejected").range(1, Some(Str("2026-11-18T05:00:00Z")), Some(Str("2026-11-18T06:00:00Z"))))` | 03 |
| `read/open_read_only (10 segments)` | `segmented()` | `Store::open_read_only` | 05 |

- `unindexed()`: as `committed()`, with `StoreOptions { indexing: false, ..options() }`.
- `segmented()`: as `committed()`, with `StoreOptions { segment_rows: 10_000, ..options() }`; `fill` already calls
  `commit_if_full` every 1,000 rows, so it writes 10 segments. The timestamps of `row` grow with the row number, so
  one hour lies in one or two segments.
- Both are built once per process behind a `OnceLock`, as `committed()` is.

### 1.4 `scripts/ab.sh` (new)

```text
scripts/ab.sh <runs> <pre binary> <post binary> -- <arguments of the example>
```

Runs the two binaries alternately (`pre`, `post`, `pre`, `post`, ...), `<runs>` times each, each with the given
arguments, and reads the value after `reads_per_s=` of every output line that has `readers=<N>`. For each N it prints:

```text
readers=<N> pre=<sorted values> post=<sorted values> ratio_of_medians=<post median / pre median, 4 decimals> separated=<yes|no>
```

`separated=yes` when the second smallest `post` value is larger than the second largest `pre` value (for a figure
where larger is better). `<runs>` must be odd and at least 5; anything else exits with status 2 and a usage line. A
run of a binary that exits non-zero, or prints no `readers=` line, ends the script with status 1 and that binary's
output. Shell rules of the repository apply (`shellcheck`, `shfmt -i 4 -ci`).

## 2. Behaviour

### 2.1 The keep rule K

A speed change is one commit. Before it is written, the unit names its **figures** (each unit's part 5 does). Then:

- K1. Build the benchmark binary of the commit before the change and save its figures:
  `cargo bench --bench store -- --save-baseline pre <filter>`.
- K2. Apply the change, run `cargo bench --bench store -- --baseline pre <filter>` **twice**. A criterion figure is
  the *larger* of the two `median.point_estimate` ratios (new over old; lower is faster), as in decision 163.
- K3. For a figure of `examples/readers.rs`: build the example before and after the change into two files
  (`cp target/release/examples/readers /tmp/readers-pre`, and `-post` after), then
  `scripts/ab.sh 7 /tmp/readers-pre /tmp/readers-post -- 5 4 <mix> <sealed|writable>`. **4 threads**: half the
  logical CPUs of this machine; on another machine, half of `nproc`. The figure is `ratio_of_medians` (higher is
  faster) and it counts as better only with `separated=yes`.
- K4. **Kept** when one named figure is at least 3% better (criterion ratio at most 0.97; readers ratio at least 1.03
  and separated), no named figure is 3% worse (criterion at least 1.03 in *both* runs; readers at most 0.97 and
  separated the other way), and `just verify` passes (and `just miri` and `just loom` where the unit says so).
  Otherwise `git revert`, and the figures go into the decision log entry of the change.
- K5. A figure on a path the change does not execute is not a named figure and decides nothing (decision 166 was
  reverted on `prefix suggestions`, which reads no segment block). Each unit lists its figures for this reason.
- K6. Nothing else runs on the machine during K1 to K3. Say which machine the figures came from.

### 2.2 Optional evidence: counts instead of times

If `cat /proc/sys/kernel/perf_event_paranoid` prints 2 or less:

```text
perf stat -e instructions:u,cache-misses:u -r 5 /tmp/readers-pre 5 4 row sealed
perf stat -e instructions:u,cache-misses:u -r 5 /tmp/readers-post 5 4 row sealed
```

Record instructions per read and cache misses per read (the count divided by `reads_per_s * 5`). These do not decide a
keep; they explain one. If the file prints more than 2, skip this and write "perf counters not available" in the
record.

## 3. Invariants and failure analysis

No concurrent structure, protocol or parser is added: there is no matrix. Two properties to keep:

1. A benchmark of this unit never measures the building of its store: every store is built in a `OnceLock` or in the
   untimed setup of `iter_batched`.
2. `scripts/ab.sh` never prints a ratio from fewer runs than asked: a failed run is an error, not a missing value.

## 4. Integration

- `benches/store.rs`: the functions `unindexed`, `segmented` and the benchmarks of 1.3. Commits, one per row of the
  table or one for all: the implementor's choice; each must precede the first change of the unit that names it.
- `examples/readers.rs`, `examples/reader_memory.rs`: new; `Cargo.toml` needs no entry (examples are found by path).
  Both are published (`include` has `examples/**`): check with `cargo package --list`.
- `scripts/ab.sh`: new, executable. `CLAUDE.md`, "Layout", line of `scripts/`: add "and `ab.sh`, which runs two
  builds of an example alternately".
- `DESIGN.md` section 8, **decision 168** (when built): "How is a speed change measured? Agent (folder
  `docs/run/optimization`, unit 01): rule K of that unit. It keeps decision 163's 3% and its one-commit-per-change, and
  replaces its contention figure (8 readers beside a writer and a committer, 10 threads on 8 CPUs) with
  `examples/readers.rs` at half the CPUs with no other thread, 7 alternating runs, and the condition that the two sets
  of runs do not overlap. Reason: 163 found its own figure to spread 15 to 40%." Mark 163 "measuring half replaced
  by 168" where it stands.
- `DESIGN.md` 16.13: one paragraph naming the new benchmarks and the two examples.
- No user-visible change: no `CHANGELOG.md` entry beyond "benchmarks and examples added".

## 5. Verification

- `just verify` (clippy builds the benches and examples with `--all-targets`).
- `scripts/ab.sh 5 /tmp/readers-pre /tmp/readers-pre -- 2 4 row sealed` (the same binary twice): the test of the
  measure itself. **Expected:** `ratio_of_medians` between 0.97 and 1.03 and `separated=no`. If it prints
  `separated=yes` for one binary against itself, the measure is still too noisy: raise the seconds to 10 and the runs
  to 9, record what was needed, and use those values in K3.
- `scripts/ab.sh 4 a b -- x` exits 2 (even number of runs).
- Not testable here: the figures on macOS and Windows; the example is built there by `cargo check --all-targets` only.

## 6. Gates

- `just check` already runs `shellcheck` and `shfmt -d` over `scripts/*.sh`: `ab.sh` is covered by its location.
- No new gate. The rule K is applied by whoever builds a unit, and its figures are written into the decision log.
