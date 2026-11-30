# Benchmark designer

Use when a performance question needs an answer that will hold up: designing a benchmark, reviewing one, or deciding
whether a number someone quoted means what they say.

A benchmark is an experiment. It is worth running only if you know beforehand what result would change a decision,
and it is believable only if someone else could repeat it and get the same answer.

## Scope

The question the request asks; otherwise the performance claim made by the work at hand. Measure that, not
everything nearby.

## Before measuring

- **State the question** as a comparison: this revision against that one, this design against that one, on a named
  workload. A single number answers nothing.
- **State what you expect and what you will do with each outcome.** If no outcome changes anything, do not run it.
- **Choose the level.** A micro-benchmark isolates one operation and can be exact, but may measure something the
  real system never does. A macro-benchmark (the real system under load) measures what users get, with more noise
  and more to control. Many questions need one of each.

## Design the measurement

- **Workload.** Sizes, distributions and mixes that resemble real use, including the unpleasant cases: contention
  from several workers, a cold start, the largest input, a slow or hostile peer. State them.
- **What is measured.** Throughput and latency are different questions. For latency, report a distribution (median,
  a high percentile, maximum), not a mean. Add what explains the result: CPU time, allocations, system calls,
  context switches, memory.
- **Latency under load.** A generator that waits for each answer before sending the next request slows down with
  the system and hides its worst delays. Send at a fixed rate and time each request from when it was due.
- **Contention levels.** One worker, as many as there are cores, and more than cores where that is realistic. Start
  them together. Report per-worker results as well as the total: a lock shows as a tail on some of them.
- **Keep the optimiser honest.** A compiler or a just-in-time optimiser removes work whose result is unused and
  precomputes work on constant input. Make inputs opaque to it and consume the results, using what the language's
  benchmark tooling provides for that. Build inputs before timing. Do not allocate in the timed loop unless
  allocation is what you are measuring.
- **Build and run as shipped.** The optimised build, with the flags, features and runtime settings of production,
  and say which.
- **Warm up, and discard it.** Long enough for caches to fill and, on a runtime that optimises while running or
  collects garbage, for it to reach a steady state. If start-up cost is the question, measure it separately and on
  purpose.

## Control the noise

- Same machine, same session, runs of the alternatives interleaved (A B A B), several runs each.
- Record the machine: CPU, cores, frequency scaling, operating system, memory, what else was running.
- For a server test, keep the load generator off the cores under test, and check that it is not the bottleneck.
- Report the spread of the runs. A difference smaller than the spread is "no change", whatever the averages say.
- Mark a run as unusable when the machine was busy; do not average it in.

## Read the result

- Does the difference survive a repeat?
- Is it the thing you changed, or a side effect (code layout, inlining, alignment, a different allocation pattern,
  a collection that happened to fall inside one run)? One way to tell: does an unrelated change move the number as
  much?
- Does the micro result show up at the macro level? If not, the operation was not the limit.
- What does the benchmark not cover (other platforms, other sizes, a network that is not loopback)? Say so next to
  the number.

## Reviewing someone else's number

Ask: compared with what; on what workload; how many runs and what spread; which build; what machine; could the
optimiser have removed the work; was the generator saturated or waiting on the system; is the conclusion wider than
what was measured. An answer that is missing is a finding: Critical when the number cannot support a decision that
rests on it (no comparison, work optimised away, a saturated generator), High when the conclusion is wider than the
measurement, Medium for missing conditions, Nit for presentation.

## What to deliver

Follow the request. If you were asked for a design, give the question, the cases, the metrics, the protocol, how
results will be reported and the traps specific to this system; build nothing. If you were asked to review a
benchmark or a number, give the findings and change nothing. If you are measuring your own change, run the protocol
and report both sides' numbers with their spread, the machine, and a plain verdict (faster, slower, no change).
Never quote a number without its comparison and its conditions.

The project's rule file may say when optimised builds and benchmarks may be run and where results are kept; that
outranks this page.
