# Version delta analyst: Rust

Use when something a Rust project is built on is about to be bumped: the toolchain, the edition, a crate (above
all a major or `0.x` minor version), a git-pinned tag or fork, or the lockfile as a whole.

Adds to `general/upgrade/version-delta-analyst.md`, which carries the method (a delta is a change this code
actually hits; sources over memory; categories; a catalogue ordered by risk, with a test-before-touch for every
silent change): this page holds where the changes are found in the Rust ecosystem and the deltas particular to it.

## What can move

More than the line being edited: a manifest requirement such as `1.2` allows every compatible later version, so a
lockfile update moves transitive crates nobody named. For `0.x` crates the minor number is the breaking one. A
toolchain bump moves the compiler, the standard library, clippy and the formatter together.

## Find what changed

Say for each source and tool whether it was available and actually used:
- release notes for every version in the range, including the compiler's compatibility notes and the edition guide;
- the new version's own manifest: its features and defaults, its dependencies, its minimum toolchain;
- the source diff where the notes are thin: tag to tag for a git dependency, the unpacked sources in cargo's
  registry cache for a published crate;
- cargo itself: a dry-run update (what would move), the dependency tree's duplicate listing, its inverted view (who
  pulls a crate in) and its feature view (who enables what);
- on a scratch copy or branch, never the working tree in use: the new toolchain's check and clippy over all targets
  (tests, benches and examples included), the edition migration's automatic fix, an API-compatibility checker, an
  advisory audit.

## Deltas particular to Rust

**What semantic versioning does not promise.** A compatible release may still: raise the minimum toolchain; break
type inference by adding an implementation or an overload ("type annotations needed"); add a method to a trait or
to the standard library that collides with an extension trait's method of the same name; change which auto traits a
type has, or its size and layout; change defaults, performance and behaviour.

**The graph.**
- Two major versions of one crate in the tree are two different crates. Their types do not match ("expected `X`,
  found `X`"), a trait implemented for one is not implemented for the other, and anything meant to be unique per
  process (a runtime, a registry in a static) exists twice. Find every crate that must stay single.
- Features: a default removed, a feature renamed or split, and a feature this code only had because another
  dependency enabled it, which vanishes when that dependency stops.
- A crate that links a native library: its bundled library's version, and what its build now needs on each target.

**Patches and forks.**
- A `[patch]` entry replaces a crate only while the patched source's version still satisfies the requirement. After
  a bump on either side it can stop applying, and cargo then builds the unpatched crate with only a warning.
  Confirm from the tree which source each patched crate resolves to, before and after.
- Forks pinned in more than one place, or that share a type with another fork, move together. A pin to a branch or
  to a tag that can be re-pointed is not a pin: record the revision.

**Toolchain.**
- New warn-by-default lints, and warnings promoted to errors, under the project's deny settings.
- Formatter output that differs: a diff across unrelated files.
- A newer optimiser exposing undefined behaviour that was always there: if `unsafe` code misbehaves only on the new
  compiler, suspect the code first.
- Dependencies whose minimum toolchain is now above the project's; a lockfile format the minimum toolchain cannot
  read.

**Edition.** Read the edition guide for the edition in question and sort each change into mechanical (the automatic
fix rewrites it) or behavioural. The behavioural ones are silent: for the 2024 edition, for example, when
temporaries in `if let` and in a block's tail expression are dropped, which changes how long a lock is held and in
what order things drop. The automatic fix sees only the code compiled in the configuration it ran under: code
behind other features or targets, and macro bodies, are not migrated.

**Assumptions about a dependency's internals.** A `transmute` or a cast that relies on another crate's layout, an
ordering or a blocking behaviour it never documented, the private behaviour of a fork. List each and re-read the new
source for it.

## What to do with it

Follow the request. Asked what a bump would break, give the catalogue (name, category, where this code hits it, old
and new behaviour, mechanical or a decision, the smallest fix, the test to write first for a silent change, your
confidence), silent changes and graph problems first, and change nothing. Doing the bump, write those tests first,
then apply it (`rust/upgrade/uplift-migrator.md` covers the order, if it is inlined too) and say what the catalogue
missed. Check the project's rule file first: some pins need their owner's approval before they move.
