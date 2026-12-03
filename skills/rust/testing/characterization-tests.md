# Characterization tests: Rust

Use when Rust code whose behaviour must not change is about to be rewritten, refactored, optimised or moved to a
new dependency version, and you are writing the tests that pin what it does today.

Adds to `general/testing/characterization-tests.md`, which carries the principles (the existing code is the oracle,
literal cases, cover the branches, runnable against old and new, a comparison that cannot run is a failure, prove
the tests can fail): this page holds what "observable behaviour" includes in Rust, and how to run old against new.

## What a caller can observe, beyond return values

Pin these when the change could move them; each has broken someone's upgrade without changing a signature:
- **Which error**, by variant or kind. Match on the variant. Pin the `Display` text only when the text is the
  contract (it is shown to users or parsed downstream).
- **Which inputs panic**, and with what: `#[should_panic(expected = …)]`, or catch the unwind and inspect it.
- **Arithmetic at the edges, in the profile that ships.** Overflow panics in debug and wraps in release by default,
  so a case near a limit pinned only under the default test profile pins the wrong program. Run those cases in both.
- **Order of side effects and of drops.** Record them (a shared log the test double appends to) and compare the
  sequence.
- **Bytes on a wire or in a file**: golden bytes, written with explicit endianness.
- **Type-level facts**: that a public type is `Send`, `Sync`, `Unpin`, `Copy`; its size or alignment where other
  code or an `unsafe` block depends on it. A compile-time assertion pins each; a refactor that adds a field
  otherwise changes them silently.
- **The public surface itself**, for a library: the output of an API-listing tool kept as a snapshot, if one is
  available.

Do not pin what was never promised and varies by itself: `HashMap` iteration order, addresses, the `Debug` output of
standard or third-party types (it changes between versions), timing.

## Snapshots

A snapshot test (through a snapshot crate, or hand-made: render to text, compare with a committed file, rewrite the
file only when an environment variable asks) pins a lot of behaviour cheaply. It stays honest only if:
- the rendering is deterministic: sort maps or use ordered ones, replace paths, times, ports and addresses with
  placeholders;
- the rendering is your own format or the type's real output format, not a derived `Debug`;
- every snapshot change in a diff is read as a behaviour change, never accepted in bulk;
- a missing snapshot fails the test in the normal run instead of being written.

## Old against new in the same build

- **A refactor or rewrite inside the crate.** Keep the old implementation beside the new one for the duration (a
  private module compiled for tests, or a copy in the test tree) and drive both through one function or trait.
- **A dependency upgrade.** A scratch crate can depend on both versions at once under two names (cargo can rename a
  dependency in the manifest), and a differential test feeds the same inputs to both. This finds the silent changes
  that no release note lists.
- **Differential inputs.** Beyond the literal cases, a loop over generated inputs from a fixed seed, asserting that
  old and new agree, covers a parser or an encoder far better than hand-picked cases. A property-testing crate does
  this with shrinking; a seeded generator in thirty lines is enough when none is at hand. Keep every disagreement it
  finds as a literal case.

## Across feature sets and targets

Behaviour selected by `cfg` is several behaviours. A suite compiled out in the cell being changed pins nothing
there: run the same cases under each feature set and target the change touches, and report per cell how many cases
executed. Mark a case the new code cannot pass yet with `#[ignore = "reason"]`, so the runner counts it, and make a
missing fixture a panic, not an early return.

## What to deliver

Follow the request. Asked only what should be pinned, give the list of cases and write nothing. Otherwise write the
tests in the project's style and location, then report: what is pinned, how many cases ran in which profiles and
cells, the mutation used to prove they can fail, what could not be pinned and why, and any behaviour that looks like
a bug (pinned as it is, reported separately). Substitute fake values for any secret or personal data in fixtures.
