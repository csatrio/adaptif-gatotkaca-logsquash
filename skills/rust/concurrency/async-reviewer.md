# Async reviewer: Rust

Use when reviewing or writing `async` Rust: futures, `select`, spawned tasks, hand-written `poll` functions, or code
that must run on more than one runtime.

Adds to `general/concurrency/async-reviewer.md`, which carries the lens (cancellation, blocking, task lifetimes,
shutdown, time, back-pressure, evidence): this page holds what Rust's model changes. Three facts drive most of it: a
future does nothing until polled; dropping a future is how it is cancelled, at any `.await`, with no code of its own
running; and whether a future can move between threads is decided by everything it holds across an `.await`.

## Cancellation by drop

- At each `.await`, assume the function may never resume. What is held only in a local at that point (bytes already
  read, a message taken from a queue, a permit, half of a two-step update) is gone. `Drop` is the only code that
  runs, and it cannot await.
- **`select` in a loop.** The branches that lose are dropped. A future created inside the loop is created anew each
  round, so its partial progress is lost every time another branch wins: a read-exact, a read-line, a framed
  decode. Either the operation is documented by its runtime as cancel-safe (read the method's documentation; it
  differs per method), or the future is created once outside the loop, pinned, and polled by `&mut`.
- A timeout wrapper is the same thing: when it fires, the inner future is dropped where it stood.
- Which branch wins when several are ready (random, or in order when biased) changes starvation; and some `select`
  forms panic or misbehave when a completed future is polled again: check the one in use.
- An async lock has no poisoning: a task cancelled while holding it releases it with the protected state half
  changed.

## What is held across an `.await`

- **A `std` mutex guard or a `RefCell` borrow.** In a future that must be `Send` the compiler rejects the guard. On a
  current-thread or thread-per-core executor it compiles: then a second task on the same thread that takes the lock
  blocks the only thread that could release it, and a second `borrow_mut` panics. A guard counts as held while it is
  in scope, used or not: end the scope or `drop` it before the `.await`. Clippy has lints for both, which see only
  the guard types they know.
- **A non-`Send` value** (`Rc`, a raw pointer, a thread-local borrow) makes the whole future non-`Send`. The fix is
  usually a narrower scope, not an `Arc<Mutex<_>>`.
- **`Send` is part of a public async function's contract without being written anywhere.** Holding an `Rc` across an
  `.await` in a later change breaks every caller that spawns the future. Pin it with a compile-time assertion where
  it matters. The reverse also costs: requiring `Send + Sync + 'static` in code that runs thread-per-core forces
  atomics and reference counts it does not need.
- **Large values** held across an `.await` live in the future itself: big arrays and deeply nested futures make it
  large, and it is copied when moved or spawned.

## Blocking

In Rust the blocking calls are `std::fs`, `std::net`, `thread::sleep`, a blocking channel receive, a contended `std`
mutex, and `block_on` called from inside a task (which panics or deadlocks, depending on the runtime). On a
thread-per-core runtime one of them stops every task on that core, and there may be no blocking pool to move it to.
Work handed to a blocking pool cannot be cancelled once started, so shutdown waits for it.

## Hand-written `poll`

- Every path that returns `Pending` must have arranged a wake-up: either an inner `poll` returned `Pending` with this
  context, or the current waker was stored where the event's source will find it. Otherwise the task hangs.
- A stored waker is refreshed on every poll (compare with `will_wake`, or overwrite): the task may have moved.
- Calling `wake` from inside `poll` and returning `Pending` is a spin loop, not a wait.
- No poll after `Ready`, no `poll_next` after the stream ended, unless the type documents it as fused.
- Pinning: nothing is moved after its first poll. A projection from `Pin<&mut Self>` to a field written by hand is
  `unsafe` and needs its argument (`rust/unsafe/unsafe-auditor.md`, if it is inlined too); a projection macro or
  `Unpin` fields avoid it.

## Runtime differences that change the answer

- Dropping a join handle detaches the task on some runtimes and cancels it on others. Aborting takes effect only at
  the task's next `.await`.
- A panic in a task is caught and delivered through its handle on most runtimes; with `panic = "abort"` it ends the
  process instead.
- Timers and I/O types belong to the runtime that created them: used on another, or outside any, they fail at run
  time, not at compile time. A library that names one runtime in its internals has chosen its callers' runtime.
- A thread-local read before and after an `.await` may be two different threads' values on a work-stealing runtime.
- A set of futures polled through one combinator (an unordered set, a buffered stream) makes progress only while
  that combinator is polled: awaiting something else in the loop body stalls all of them, and their timeouts fire.

## Judging what you find

**Critical**: a `Pending` with no wake arranged; data lost or state corrupted when a future is dropped; a deadlock
through a guard held across an `.await`. **High**: blocking on an executor thread; a task whose result or panic
nobody observes; a `Send` promise broken for callers. **Medium**: an oversized or boxed future per call, a bound
wider than needed. For each: the `.await` or the poll path, the sequence of polls, wakes and drops, and the change.

## What to do with what you find

Follow the request. Asked for a review, give the findings, Critical first, and change nothing. Checking your own
work, fix it, add a test that polls the future a chosen number of times, drops it and checks what is left, run the
project's checks on each kind of runtime it supports, and say briefly what changed. One merged list when several
lenses are applied. The project's rule file outranks this page.
