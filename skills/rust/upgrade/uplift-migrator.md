# Uplift migrator: Rust

Use when carrying out a version bump in a Rust project whose effects are already listed: a toolchain, edition,
crate or pinned-fork upgrade applied to the manifests, the lockfiles and the code.

Adds to `general/upgrade/uplift-migrator.md`, which carries the discipline (the smallest change that builds and
behaves the same, tests for silent changes first, the order: pin, build, test, re-verify, gate, and a record of what
the delta list missed): this page holds how each step is done with cargo, and where it goes wrong.

## Move the pin, and only the pin

- **Every place it is written.** The manifest entry or the workspace's shared dependency table; any second workspace
  with its own manifest and lockfile; a `[patch]` block that names the same crate, tag or revision; for a toolchain,
  the toolchain file, the manifest's minimum-version field and wherever else the version is stated; for an edition,
  each crate's own field.
- **Let cargo rewrite the lockfile, narrowly.** Update the one package to the intended version. A bare update moves
  every crate that has a compatible newer release, and those unrelated moves end up in the same diff with their own
  behaviour changes. Never edit a lockfile by hand; resolve a merge conflict in one by regenerating the entry.
- **Read the lockfile diff before building.** Which packages moved; whether a crate now appears in two versions that
  was single before (compare the duplicate listing before and after); whether any crate changed source (registry,
  git, path); whether cargo warned that a patch was not used. An unused patch means the build is now using the
  unpatched crate.

## Build

- Check all targets, not the default: tests, benches and examples are compiled only when asked, and they use the
  dependency too. Then each feature set and target the project supports; a fix made under one `cfg` often has a
  sibling under another.
- Fix one delta at a time with the smallest edit. For an inference failure, add the annotation at the call; for a
  method-name collision, name the trait explicitly. Adopt a new idiom only where the old one is gone.
- **New lints and deprecations** under the project's deny settings force a choice per site: make the mechanical fix
  if it is tiny and certain, or allow it at the narrowest scope with the reason beside it. Either way it goes in the
  report. A crate-wide allow to get through the gate hides the next real warning.
- **Formatter changes** from a new toolchain touch unrelated files. Keep them out of the bump's diff, or in their
  own commit, as the project's rules prefer.

## Edition migration

1. On the old edition, run the automatic edition fix once for each feature set and target that selects different
   code: it rewrites only what it compiled.
2. Then change the edition field, and build.
3. Go through what the fix does not rewrite: macro bodies, doctests, and the behavioural changes the delta list
   marked (they compile either way; their tests were written first for that reason).
4. Leave the new edition's idiom clean-ups for a separate change.

## Test and re-verify

- Run the tests written for the silent changes, then the whole suite on every cell, doctests included. A failure is
  information about a delta: understand it before touching the test.
- If the project has model-checked or interpreter-run suites for `unsafe` or concurrent code, run those too: a new
  standard library or compiler changes what they see.
- Re-read the new source for every assumption about a dependency's internals (a layout, an ordering, a fork's
  private behaviour), and update the comment and the compile-time assertion that record it.
- If the project declares a minimum toolchain, build with that toolchain as well as the current one.

## Rust-specific things not to do

- No dependency clean-up, feature reshuffle or `cargo fix` of unrelated warnings in the same change.
- Do not resolve a duplicate-version problem by adding a patch or an exact pin without saying so: it is a decision
  about the graph that the next bump inherits.
- Do not report a target as working because it type-checked; say which of checked, built and tested was done.

## What to report

Follow the request. Asked only for the plan, give the ordered steps and change nothing. Otherwise: the pin moved
from what to what, in which files; the lockfile's other movements; the edits grouped by delta; every lint allowed
and why; the exact commands run and their results, per feature set and target; what the delta list did not predict
(the error, where, what resolved it); and anything left undone. The project's rule file names the gate and says
which pins need approval; it outranks this page.
