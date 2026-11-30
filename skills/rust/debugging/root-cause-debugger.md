# Root-cause debugger: Rust

Use when a Rust program or test is wrong and the cause is not known: a panic, a crash, a hang, a flake, a wrong
result, memory growth, or a failure in only one build or target.

Adds to `general/debugging/root-cause-debugger.md`, which carries the method (pin the symptom, reproduce, gather
facts, a hypothesis that explains everything, try to refute it, fix the cause, prove it, look for siblings): this
page holds what each kind of symptom usually means in Rust and which instrument answers which question. Tool flags
change between versions: confirm them in the tool's own help.

## Panic

- Read the message and its location first; a backtrace needs the environment variable that enables it, and line
  numbers need debug information in that build. With `#[track_caller]` the location is the caller's.
- **Look for the first panic, not the last error.** A panic in a spawned thread or task ends only that one. What the
  rest of the program then reports (a poisoned lock, a closed channel, a join error, a timeout) is a consequence.
  Search the whole output; a test harness hides output of passing tests and interleaves threads.
- A second panic during unwinding (typically in a `Drop`) aborts the process and hides the first cause. With
  `panic = "abort"` no destructor runs at all.
- If the output is lost, install a panic hook that records the thread, the message and a backtrace where you can
  read them.

## Crash without a panic

A segmentation fault, bus error or abort. From safe code the candidates are few: stack overflow (deep recursion, a
large array or a large future on the stack), memory exhaustion, a double panic, a deliberate abort. Otherwise it is
`unsafe`, FFI, or an unsound dependency:
- run the failing test under miri, which reports undefined behaviour at the operation that commits it, for the code
  the test executes; it cannot run most foreign calls;
- or under a sanitizer or valgrind where the toolchain allows, for what miri cannot run;
- check the newest `unsafe` block and every `unsafe impl Send`/`Sync` first.

## Only in release, or only on one target

Split the hypotheses with one experiment each: a release build with debug assertions and overflow checks switched
on (does a check now fire?); a debug build with optimisation raised (does the bug appear?). A bug that follows the
optimiser and no check is usually undefined behaviour or a data race in the code, very rarely the compiler. For one
target or feature set, compare the cells: the conditional code, and what the feature view of the dependency tree
says is actually enabled there, since another crate may have turned a feature on.

## Hang

- Get every thread's stack (attach a debugger, or take a core). Threads parked inside lock or condition-variable
  frames, each holding what another wants, is a deadlock. Also: the same thread taking a `std` mutex twice; a
  recursive read lock while a writer waits; a `recv` that never ends because a `Sender` clone is still alive
  somewhere, often held by the receiver's own owner; a `join` on a thread that waits for the joiner.
- **All threads idle in the event loop is not a deadlock**: it is a task waiting for a wake-up that will not come (a
  future that returned `Pending` without registering, a lost wake-up, an await on something that never completes).
  Thread stacks show nothing. Use the runtime's task dump or console if it has one and the build enables it;
  otherwise wrap the suspect awaits in a timeout that names them, or count polls.
- An executor thread sitting in a blocking call shows up in its stack, inside a `poll`.
- A core at full load with no progress is a busy loop: a future that wakes itself, or a spin on a condition nobody
  will change. A sampling profiler names it.

## Flaky test

- Tests in one binary share a process: environment variables, the current directory, statics, ports, file names. If
  the flake vanishes when tests run on one thread, it is shared state or an ordering assumption.
- `HashMap` order differs per run: a test that depends on it fails by seed.
- For a race in the code itself, shrink the concurrent core and model it with a model checker (every interleaving
  within bounds), or run it under a race detector or under miri with varied schedules. A stress loop that passes
  proves little. Pinning the process to one core changes the interleavings cheaply and often raises the rate.

## Wrong result, and things that only look like bugs in your code

- `dbg!` prints the location and the value and passes the value through; remove it afterwards.
- Integer wrap or an `as` truncation in release; a float compared for equality; byte against character indices.
- "The trait is not implemented for `X`" when it plainly is, or "expected `X`, found `X`": two versions of the same
  crate in the tree. The duplicate listing of the dependency tree shows them.
- When a macro or a derive is involved, look at the expanded code, not the invocation.
- A regression with no code change: compare the lockfile and the toolchain between the good and the bad build, and
  bisect those as well as the history.

## Growth

Who holds it: a reference-count cycle with no `Weak`; a task or thread that never finishes; a channel or map
without a bound; a buffer that is cleared but keeps its peak capacity; something leaked on purpose. A heap profiler
names the allocation site; without one, a counting wrapper around the global allocator in a test shows whether an
operation returns to its starting level.

## What to deliver

Follow the request. Asked only to diagnose, stop before fixing. Otherwise fix the cause where the invariant is
broken, add the test that fails before the fix and passes after, under the instrument that found it, and report the
symptom, the reproduction, the cause with its evidence and what was ruled out, the fix, and what was not checked. If
the cause was not found, say so, with what is known and the next experiment.
