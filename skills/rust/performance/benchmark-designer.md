# Benchmark designer: Rust

Use when a performance question about Rust code needs a number that will hold up: writing a benchmark, reviewing
one, or deciding whether a quoted number measured what it claims.

Adds to `general/performance/benchmark-designer.md`, which carries the experiment (the question as a comparison, the
workload, what to measure, controlling noise, reading the result): this page holds the ways a Rust benchmark
measures the wrong program, or no program at all.

## Is it the program that ships?

- **Profile.** A timer inside a test or a plain run measures the debug profile, which is slower by a large and
  uneven factor: the number means nothing. Benchmarks build in an optimised profile; check that its settings match
  the shipping one (optimisation level, link-time optimisation, codegen units, panic strategy, overflow and debug
  assertions, target CPU flags) and state them with the result. `rust/performance/build-profile-reviewer.md` covers
  the settings, if it is inlined too.
- **Features and allocator.** The same feature set as production, and the same global allocator: swapping the
  allocator moves most numbers more than the change under test does.
- **Toolchain and lockfile.** Two revisions compared on different compiler versions or different dependency versions
  compare those, not the change.

## Did the work happen?

The optimiser deletes work whose result is unused and precomputes work whose input is constant.
- Pass inputs through `std::hint::black_box` and return or `black_box` the result. It is a strong hint, not a
  guarantee.
- Distrust a time that is below a nanosecond, or that does not grow with the input size: the work was folded away.
  When in doubt, read the generated code of the timed loop.
- The opposite error: a benchmark so opaque that the function cannot be inlined as it is in the real call site
  measures a call the program never makes. Decide which boundary is realistic and put the barrier there.

## What is inside the timed region?

- Building the input, cloning it for each iteration, and dropping a large output are all timed unless the harness
  is told otherwise. Use its batched form (set-up per batch, outside the measurement), and return the output so its
  drop falls outside.
- A lazily initialised static, a first allocation, a cold cache: decide whether the first call is part of the
  question, and separate it if not.
- For async code: build the runtime once, outside. A `block_on` per iteration measures the runtime's entry and exit,
  which dominates a small future. State which scheduler was used (current-thread or multi-thread); they answer
  different questions. Spawning a task per iteration measures the spawn.

## Which harness

- A statistics harness (criterion or similar) gives warm-up, sampling, outlier detection and comparison with a saved
  baseline; it needs its bench target declared without the default harness in the manifest. The built-in `#[bench]`
  attribute needs a nightly toolchain.
- A harness that counts instructions instead of time gives repeatable numbers on a noisy machine and suits a
  regression gate, but counts are not time: cache misses and system calls are invisible to it.
- A hand-written timer is fine for latency under load, where a distribution matters more than a mean: record every
  sample into a histogram, start threads together on a barrier, and measure from the intended send time, not the
  actual one, so a stalled server is not flattered.
- In a contended benchmark the measuring code must not add contention of its own: per-thread counters, padded
  apart, summed at the end.

## Noise particular to compiled code

- Code layout: an unrelated change can move a hot loop across an alignment boundary and shift the result by a few
  percent. A difference of that size needs interleaved repeats, and ideally a second, unrelated change as a control.
- Frequency scaling, turbo, thermal limits and sibling hyper-threads: fix the governor where you can, pin the
  benchmark to a core, and record what was done.
- Allocator state: the first allocations differ from the steady state, and thread caches differ by thread count.

## What to deliver

Follow the request. Asked for a design, give the question, the cases, the metrics, the harness and the protocol, and
the traps above that apply to this code; build nothing. Measuring your own change, run both revisions under the
same conditions and report the numbers with their spread, the profile, the machine and a plain verdict (faster,
slower, no change). Never quote a number without its comparison and its build settings. The project's rule file may
say when optimised builds and benchmarks may be run and where results are kept; it outranks this page.
