# Loom models

Use when you write or change model-checked tests (loom) for Rust code that shares state through atomics or
hand-written synchronisation, or when a model runs too long to be run on every change.

Loom runs a closure once per interleaving of the operations on its own types, so a model either finishes in
seconds or explodes. The craft is in asking small questions: many models that each race one pair of operations,
each fast enough to run after every edit, so a deadlock or a lost wakeup is reported in the first minute of the
work that introduced it and not at the end of a phase. A larger model is the exception, run last.

## Scope

The models the request names; otherwise the models for the code changed in this session. Facts about loom below
hold for 0.7; confirm them against the version the project pins.

## What a passing model proves

- **Found**: an assertion that fails in some schedule; a deadlock, which is also how a lost wakeup shows (every
  thread blocked, reported as `deadlock; threads = [...]`); a racing access to a `loom::cell::UnsafeCell`; a leaked
  loom `Arc` or tracked allocation.
- **Not seen**: anything that does not go through a loom type. A plain field, a `Box` freed twice, a std atomic:
  wrap the data the protocol protects in loom's `UnsafeCell` and access it through `with` and `with_mut`, or the
  model checks the flag and not what the flag guards.
- **Not modelled**: every reordering `Relaxed` permits, and some across different atomics. An ordering that matters
  only there has no tool behind it, only its written reason: say so instead of calling it proven.
- The modelled code is the shipped code: one source, its sync types switched by `cfg(loom)`. A simplified copy
  proves nothing about the original.

## The shape of a small model

1. **One question per model: one pair of operations that can race**, named in the test's name
   (`push_races_pop`, `drop_races_clone`). List the pairs from the type's operations, an operation against itself
   included, and note the pairs left out with the reason (both need `&mut`, so they cannot race).
2. **Two spawned threads; a third only when the property has three parties** (an ABA needs a thread that changes the
   value and one that changes it back).
3. **The racing operations run in spawned threads; the model's own thread sets up, spawns, joins and asserts.** An
   operation on the model's thread right after `spawn` is sometimes never interleaved. Measured on 0.7.3: a load
   there against a spawned load-then-compare-exchange explored one schedule and one outcome, and could not fail;
   against a spawned store it explored six. When the model's thread must take part, to save a thread, the count
   and the outcomes below decide whether the model is worth anything.
4. **One or two operations per thread, no loops, the smallest state that still has the boundary** (a ring of two,
   so the third push wraps). Every operation on a loom type is a branch point and the cost grows roughly
   exponentially with them. Whatever is not part of the question moves before the spawn, where nothing competes.
5. **A preemption bound, set in the model**: start at 2, which reaches most real bugs, and go to 3 only with a
   schedule in mind that needs it. Unbounded is for the smallest two-thread models only.
6. **All state under test is created inside the closure.** It runs once per schedule: a std `static`, or anything
   kept from the previous run, makes schedules depend on each other. Loom's atomics have no `const fn new`, so a
   `static` cell needs loom's `lazy_static` or a constructor called in the model. The test's own bookkeeping is
   the exception: the run counter and the tally of outcomes are std types outside the closure, because they must
   outlive it.
7. **Assert what every schedule must satisfy**, after the join: each item delivered exactly once, at least one
   wake, the count within its limit. Where several outcomes are legal, assert membership in the set, and check
   across the run that each expected outcome was reached.
8. **A loop that waits for another thread calls `loom::thread::yield_now`.** Loom's scheduler is unfair on purpose.
   "Model exceeded maximum number of branches" is nearly always a missing yield, not a limit to raise.

## Checks that a model means something

- **It explored more than one schedule.** Count the closure's runs and assert the count is above one.
- **It can fail.** In a scratch copy, weaken one ordering or remove one re-check, one change at a time, and see the
  model fail. A model that still passes does not guard that line.
- **Nothing ended it early.** `LOOM_MAX_PERMUTATIONS`, `LOOM_MAX_DURATION` and a checkpoint file are read from the
  environment by `Builder::new`, and a run they cut short passes. Reset those fields in the model and unset
  `LOOM_*` in the command that runs the gate.
- **A test ran at all.** A filter that matches nothing passes, and without `--cfg loom` the models are not
  compiled. The run fails when the number of tests passed is zero.

## The deadline, and two tiers

- **The small tier is every model of the piece being changed, and it finishes within a deadline between 30 seconds
  and 3 minutes**: seconds per model, about 30 seconds for one primitive, 3 minutes for all of them. Run it after
  every change to that code.
- **The deadline is enforced from outside, by a timeout that fails the run.** Never by `max_duration`: that one
  passes. Build first, so compilation is not counted.
- **A model over its budget is split, not given more time.** In this order, because the first steps keep coverage
  and the last ones give it up: one pair per model; setup moved before the spawn; fewer operations per thread;
  smaller capacity; two threads instead of three; a lower bound. An optimised build, with debug assertions kept
  on, buys a constant factor and nothing more.
- **A run cut by the deadline is a finding until shown otherwise**: a wait that never ends, or an explosion. The
  count of schedules tells which: stuck at one, or still climbing.
- **The full tier exists only where a small model cannot ask the question**: three parties, a schedule that
  provably needs more preemptions than the bound, two primitives whose handshake is the risk, a wrap under
  contention. Each full model says in a comment what the small ones cannot show. Keep them where a name selects
  them (a module `full`), so the small run skips them.
- **The full tier runs last**: after the small tier passed on the same commit, under its own stated deadline,
  before a merge or a release and not after every edit. A full model that cannot finish within it is not a test:
  reduce it, or bound it and report what stays unexplored.
- **A failure found by a full model is distilled into a small one**, so the next occurrence costs seconds.

## Debugging a failure, and what it leaves

A deadlock in 0.7 ends in a second panic that aborts the test process: no result line, no later model in that
binary, and nothing after `check` runs. So run a failing model alone, by exact name, and read the first panic. A
failing schedule is deterministic: a checkpoint file records it (loom's `checkpoint` feature; one model per file)
and the location and logging variables print it. Use them for the diagnosis, then delete the file and unset the
variables; a variable left set makes later runs resume from the file and skip schedules.

Models built with `--cfg loom` are a second full build: give them their own target directory, and remove it when
the phase is closed (`rust/phase-closeout.md`, if it is inlined too).

## What to deliver

Follow the request. Asked only which models are needed, list the pairs, the tier of each and the reason, and write
nothing. Otherwise write the models where the project keeps them, run the small tier under its deadline, and
report: the pairs modelled and those left out with reasons; per model, the bound, the schedules explored and the
time; the mutation each was shown to catch; which full models exist, why, and whether they ran; and what loom
cannot show for this code.
