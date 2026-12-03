# Phase closeout: Rust

Use when a phase of Rust work has just passed its checks and is being committed, merged and cleaned up before the
next one.

Adds to `general/phase-closeout.md`, which carries the order (the gate, the commit, the local merge, removing the
worktree and branch, removing what the checks left, checking the space) and the rule for what may be deleted: this
page holds where a Rust phase leaves files, how large they are and which are safe to remove.

## Where Rust work leaves files

Places to look; one with nothing in it produces nothing to do. Measure before and after (the size of each
directory under the target directory, the free space of the filesystem), so the report has numbers.

- **One target directory per worktree.** Each checkout builds everything again, often several gigabytes. It is
  ignored by git, so removing a merged worktree without forcing takes it along. Check that it did: when
  `CARGO_TARGET_DIR` or the cargo configuration points the build elsewhere, the directory outlives the worktree.
- **A second full build for every set of flags.** Changed `RUSTFLAGS`, another toolchain, another target triple and
  each profile are separate builds. The usual ones after a phase:
  - **miri**: its own directory under the target directory (`target/miri`), with the crate and every dependency
    built again for the interpreter;
  - **loom**: whatever target directory the models were given so that `--cfg loom` would not rebuild the normal
    one (`target/loom` is common). If they were given none, the normal directory now holds both builds: it stays
    unless the space is low, and the models get a directory of their own from the next run on;
  - sanitizer builds, cross-target builds, coverage builds and their data files.
- **Loom checkpoint files**, written wherever `LOOM_CHECKPOINT_FILE` pointed. Besides the space, one left in place
  with the variable still set makes the next run resume from it and skip schedules.
- **Processes.** A model or a miri run that was cut by its deadline, or abandoned, can still be running: look for
  the test binary, `cargo` and `miri` before deleting the directory they write to.
- **Temporary directories of killed tests.** A test that is killed runs no destructor, so its temporary directory
  stays.
- **Incremental data and old artefacts** under each profile's directory: what was built for crates, versions and
  flag sets no longer in use is not removed by a later build.

## What to remove, and what to keep

- **Remove at the end of every phase: the miri and loom build directories of the main checkout**, checkpoint
  files of failures already diagnosed, and the temporary directories this phase's tests created. The next run
  rebuilds the two directories, at the cost of one build each.
- **Remove with the worktree**: its whole target directory, wherever it is.
- **Keep the main checkout's normal build** unless the space is low: deleting it makes the next phase start with a
  full rebuild. When it must go, the incremental data and the profiles nobody is using go first.
- **Keep what is shared between checkouts**: miri's standard library build in the user's cache directory (asking
  miri to clean removes it for everyone), the compiler cache, the cargo registry and its git checkouts. Another
  session may be in the middle of a build that reads them. If one of these is what fills the disk, report its size.
- **Keep a checkpoint or a failing seed** of a failure that is not diagnosed yet, and say where it is.

## What to report

Follow `general/phase-closeout.md` when it is inlined; pasted alone, this page still ends the same way. After the
gate passed and the phase is committed and merged: what was removed and how much it freed, the free space now, and
what was left with the reason. "Nothing to remove" is a valid result.
