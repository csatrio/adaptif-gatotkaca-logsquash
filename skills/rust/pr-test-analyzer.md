# Test analyzer: Rust

Use when a Rust change comes with tests, or should, and you need to know whether those tests run at all, in which
configuration, and whether they would notice the change breaking.

Adds to `general/pr-test-analyzer.md`, which carries the method (list the behaviours, map tests onto them, reason
through a mutation, rate the gaps): this page holds what Rust's test machinery adds. The first question in Rust is
often not "is it tested" but "did that test compile and run in the configuration that matters".

## Did the test run?

- **Where it lives decides what it sees.** A `#[cfg(test)]` module inside the crate sees private items. A file in
  `tests/` is a separate crate with the public API only. A doctest compiles against the public API and is the only
  test of the documented example.
- **Tests that silently do not exist**: a test behind `#[cfg(feature = …)]` or a `target_os` that the run did not
  enable; a file in a subdirectory of `tests/` that no test target includes (cargo finds the top-level files and a
  subdirectory's `main.rs`, nothing else); a test target with required features that were off; a function with no
  `#[test]`; `#[ignore]`. Check by name in the runner's output and by the count, not by the green result.
- **Doctests are a separate pass.** Some runners do not execute them; find out whether the project's test command
  does.
- **Feature sets.** A change under a feature is tested only by a run with that feature. A workspace-wide run unifies
  features across members, so a crate can pass there and fail when built alone, or the reverse. Where features are
  mutually exclusive there is no "all features" run: each legal set needs its own.
- **Profile.** Tests run in the debug profile by default. Behaviour that differs in release (wrapping arithmetic,
  `debug_assert!` removed) is untested unless something runs the tests in the shipping profile.

## Tests that mislead in Rust

- `#[should_panic]` passes on any panic, including an `unwrap` in the set-up. It needs `expected = "…"`, or better,
  the function returns an error the test matches.
- `assert!(result.is_ok())` and `assert!(matches!(..))` throw away the value that would explain a failure, and often
  assert less than the behaviour. Match on the error variant; compare the `Display` text only when the text is the
  contract.
- **An assertion in a spawned thread or task fails nothing** unless the test joins the handle and checks its result.
  The same for a panic in a callback run elsewhere.
- Tests in one binary run as parallel threads of one process. Environment variables, the current directory, global
  statics, fixed ports and fixed temporary names are shared: a test that passes alone and fails in the suite (or the
  reverse) is one of these.
- A `compile_fail` doctest passes for any compile error, a typo included. Say which error is expected, or keep the
  must-not-compile case next to a nearly identical one that must compile.
- A sleep standing in for a signal. If the runtime offers a controllable clock for tests, the test should use it.

## Dimensions beyond the ordinary run

Match the kind of code to the kind of check, and say for each whether it ran:
- **`unsafe`**: the tests run under miri, and reach every `unsafe` block including its error and unwinding paths.
  Miri checks only what executes, and cannot run most foreign calls.
- **Atomics and hand-written synchronisation**: a model checker (loom or similar) over every pair of operations that
  can race, on the code that ships, not a copy. A stress loop on one machine proves little.
- **Data races and memory errors across FFI**: sanitizers, where the toolchain in use supports them.
- **Parsers, decoders, anything fed by an outside party**: a property test (round trip, compare with a simple model,
  "never panics") or a fuzz target. Check that the generator reaches the interesting inputs and that failing cases
  found earlier are kept as regression tests.
- **Type-level promises** (`Send`, `Sync`, `Unpin`, a size, "this must not compile"): a compile-time assertion or a
  compile-fail test. Nothing else notices when a new field takes the promise away.

## Seams

Where a failure must be provoked (a full disk, a short read, a peer that hangs), the usual Rust seam is a trait or a
generic parameter with a small hand-written fake. A fake that returns one byte at a time or fails on the nth call
tests more than a mock that counts calls.

## Judging what you find

Rate each gap by what breaks in use if the behaviour regresses: **Critical** for data loss, undefined behaviour, a
hang, or a wrong result that looks right; **High** for an error in normal use; **Medium** for the unusual case. A
test that never runs in the relevant configuration counts as no test.

## What to do with what you find

Follow the request. Asked whether the tests are adequate, answer that in a sentence, give the gaps and change
nothing. Checking your own work, write the Critical and High tests, confirm each fails when the behaviour is broken,
run the project's test command on the feature sets involved and say what was added. One merged list when several
lenses are applied.
