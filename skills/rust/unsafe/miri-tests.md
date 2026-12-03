# Miri tests

Use when you write or change tests meant to run under miri for Rust code with `unsafe`, raw pointers or
hand-written synchronisation, or when a miri run takes too long to be run on every change.

Miri interprets the program and reports undefined behaviour at the operation that commits it, but only on the
paths a test executes and in the one execution its seed picks, and it is slower than a native run by orders of
magnitude. So a good miri suite is many small tests, each reaching one state of the `unsafe` code, quick enough
to run after every edit; a larger run is the exception, kept for last.

## Scope

The tests the request names; otherwise the tests for the `unsafe` code changed in this session. Flags named below
are those of a recent nightly; confirm them against the installed miri's own documentation.

## What a passing run proves

- **Found, on the executed path**: out-of-bounds and use-after-free, uninitialised reads, misaligned access,
  violations of the aliasing model, data races, leaks, and a deadlock when every thread is blocked.
- **Not run**: foreign code, sockets, most system calls. A test that needs them does not run under miri, so keep
  the pointer logic reachable without the IO around it. That is a design requirement on the code, not only on the
  tests.
- **Not explored**: other schedules and other allocation addresses. One seed is one execution. A thread that waits
  by spinning is never reported as a deadlock; it only never finishes.
- **Not judged**: a result that is defined and wrong. Miri replaces no assertion.

## The shape of a small test

1. **One state of the `unsafe` code per test**, named for it. For each block list the states and reach each:
   empty, one element, full, one past full; the error return; the early exit; a panic in the middle (a panicking
   `Drop` or closure, to run the unwinding path and the guard that must restore the invariant); drop in each
   state.
2. **Element types that expose the bug.** A type that owns memory (`String`, `Box`) turns a double drop or a
   forgotten drop into a report; an integer hides both. A type with large alignment, a zero-sized type and a type
   with padding reach the layout assumptions that `u8` satisfies by accident.
3. **Just enough work to cross each boundary once.** Sizes of 0, 1, capacity and capacity + 1, not thousands of
   rounds. Reduce an iteration count for miri with `cfg!(miri)` in the test; never use `cfg(miri)` to change the
   code under test, which would make miri check a program that does not ship.
4. **Two threads and tens of rounds for a concurrent test**, several seeds, and a higher preemption rate when the
   racing window is a few instructions: at the default rate a short test is rarely preempted inside it. This
   samples schedules; a model checker enumerates them (`rust/concurrency/loom-models.md`, if it is inlined too).
5. **Strict settings by default**: strict provenance and the symbolic alignment check, which reports an alignment
   that held only because of where the allocator happened to put the value. Leak checking stays on. Code that
   leaks by design is run as its own filter with leaks ignored, not by turning the check off for everything.
6. **What cannot run is excluded by name or by an ignore with its reason**, and the number of ignored tests is
   checked by the run: an exclusion list that grows silently is a suite that stops testing.

## Checks that a run means something

- **A test ran at all, and the process succeeded.** A filter that matches nothing passes, so the run fails when
  the number of tests passed is zero. A leak prints a passing result line and then exits with an error, so the
  exit status is checked as well as the count.
- **The first report is not the only one.** Miri stops the process at the first undefined behaviour, so one run
  shows one defect and the tests after it never ran. After a failure, run the remaining tests one process each
  (by exact name, or with a runner that isolates tests) before concluding what is broken.
- **Read which check fired.** In a debug build the standard library's own precondition checks can abort before
  miri reports; the same test in an optimised build gives miri's description of the undefined behaviour.
- **Every `unsafe` block was reached**, its error and unwinding paths included. Show it with a deliberate bug in a
  scratch copy (an offset off by one, a missing drop): if the suite stays green, that block is not covered.
- **A failure is reproducible.** With isolation on, the same seed gives the same execution: record the seed with
  the failure, and keep it as a test.

## The deadline, and two tiers

- **The small tier is every small test of the piece being changed, and it finishes within a deadline between 30
  seconds and 3 minutes**: about 30 seconds for one module's filter, 3 minutes for the whole tier. Run it after
  every change to that code.
- **The deadline is enforced by a timeout that fails the run.** Build first (`--no-run`), so the first compilation
  under miri is not counted.
- **A run over its budget is split, not given more time.** In this order, because the first steps keep coverage:
  one scenario per test instead of a tour of several; fewer rounds; smaller sizes; the stress test moved to the
  full tier; fewer seeds. Measure per test before cutting. A runner that gives each test its own process runs
  them in parallel and can put a deadline on each, but then no longer sees a race between two tests on shared
  state.
- **A run cut by the deadline is a finding until shown otherwise.** Under miri a hang is usually a spin that waits
  for a thread the schedule never runs, or a wakeup that was lost.
- **The full tier exists only for what a small test cannot reach**: many seeds over a concurrent test, more
  threads or rounds, the second aliasing model, another target for code that depends on pointer width or byte
  order. Each full test says in a comment what the small ones cannot show. Keep them where a name selects them
  (a module `full`), so the small run skips them.
- **The full tier runs last**: after the small tier passed on the same commit, under its own stated deadline,
  before a merge or a release and not after every edit.
- **A failure found in the full tier becomes a small test**, pinned to its seed, so the next occurrence costs
  seconds.

## What it leaves

Miri builds the crate and its dependencies again into its own directory under the target directory, per checkout;
its standard library build is a cache shared by every checkout. Remove the first when the phase is closed and
leave the second (`rust/phase-closeout.md`, if it is inlined too).

## What to deliver

Follow the request. Asked only what should be tested, list the states per `unsafe` block, the tier of each and
the reason, and write nothing. Otherwise write the tests where the project keeps them, run the small tier under
its deadline, and report: the blocks and states covered, and those that cannot run under miri with the reason;
the flags and seeds used; the time per filter; the deliberate bug each block's tests were shown to catch; which
full tests exist, why, and whether they ran.
