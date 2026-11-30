# Silent-failure hunter: Rust

Use when Rust code handles a `Result` or an `Option`, spawns work, cleans up in `Drop`, or substitutes a default,
and you need to know whether a failure could pass without anyone noticing.

Adds to `general/silent-failure-hunter.md`, which carries the method (list every place a failure can disappear, trace
each to a destination: returned, recorded, shown, or dropped with a stated reason): this page lists how Rust spells
those places. `Result` being `#[must_use]` makes ignoring an error a visible act, so the hiding places are the idioms
that satisfy the compiler.

## Where a failure disappears in Rust

**Discarded on purpose-looking lines.**
- `let _ = fallible();` and `_ = fallible();` silence the warning and the error together.
- `.ok()` on a `Result` nobody then inspects; `.ok()?` in a function returning `Option`, which turns every kind of
  error into "absent".
- `.unwrap_or(x)`, `.unwrap_or_default()`, `.unwrap_or_else(|_| …)`: a parse or a read failed and the program
  continues on zero, empty or a default configuration. Name the error that becomes the default.
- `if let Ok(v) = …` and `if let Some(v) = …` with no `else`; `while let Ok(..)` that ends a loop on the first error
  as though the input were finished; `.is_ok()` used as a boolean; `Err(_) => {}` and a wildcard arm on an error enum
  (it will also swallow the variants added later).
- `.map_err(|_| Other)` and `.to_string()` on an error: reported, but the kind and the cause are gone.

**Iterators.** `filter_map(Result::ok)` and `.flatten()` over results drop every failed item, and the count of what
was skipped is lost. Over an iterator that returns the same error forever (lines of a broken reader) they do not
terminate. Collect into `Result<Vec<_>, _>` to stop on the first error, or count the failures.

**`?` that loses the trail.** `?` returns the error, which is right, but through a broad `From` conversion it may
arrive without saying which operation or which input failed. Check what the top-level caller would print for it.

**What `#[must_use]` does not cover.** A `Result` inside a tuple, an `Option<Result<..>>` or a `Vec` of results; a
status returned as `bool` or as a plain enum; a function of the project's own that should carry the attribute and
does not; an `#[allow(unused_must_use)]`. A future that is created and never awaited does nothing at all, and
`let _ = make_future();` hides the warning that says so.

**Partial I/O.** `write` may write fewer bytes than given and `read` fewer than asked: an ignored count is lost data
that looks like success. `write_all` and `read_exact` exist for this. A `read` returning zero is end of input, not
"try again".

**`Drop` cannot return an error.** A buffered writer flushes when dropped and discards the failure; closing a file
discards it too. Where the data matters, the flush or sync is called explicitly and its `Result` handled before the
value goes out of scope. `Drop` also cannot await: asynchronous cleanup left to a destructor does not happen.
`process::exit` runs no destructors, so buffered output is lost without a word.

**Spawned work.**
- A `JoinHandle` that is dropped or never joined: the thread's or task's return value and its panic are observable
  only through the handle. The panic hook may print a line, but nothing in the program learns that the worker is
  gone, and whatever waits on it waits forever. (Whether dropping a task's handle detaches or cancels it depends on
  the runtime: check.)
- A panic caught at a boundary (`catch_unwind`, a task boundary, a thread) and turned into nothing, or into a log
  line while callers keep waiting.
- `let _ = tx.send(v);` is correct only when "the receiver is gone" means shutdown. If it can mean the consumer
  died, the sender should notice. `try_send` on a full channel and `try_lock` on a held lock are failures too.
- A poisoned lock handled by taking the inner value anyway: the program continues on state a panic left half
  updated. That needs a reason beside it.

**Checks that exist only in some builds.** `debug_assert!` and overflow checks are absent from a default release
build: a condition they guard fails silently where it ships.

**"Recorded" has to arrive somewhere.** A logging or tracing macro with no subscriber installed discards everything;
`eprintln!` in a library goes wherever the host sends stderr. Use the mechanism the project's rule file names, and
check it is live on this path.

## Judging what you find

**Critical**: a failure becomes a wrong result that looks right, loses data (an unflushed write, a dropped item), or
leaves something waiting forever on a dead worker. **High**: a failure is hidden or loses its kind and cause.
**Medium**: visible, but without the context to act on it. For each: the location, a concrete error it would hide,
and the destination to give it.

## What to do with what you find

Follow the request. Asked for a review, give the findings, Critical first, and change nothing. Checking your own
work, give each failure a destination, add a test for the Critical ones where the failure can be provoked, re-run
the project's checks and say briefly what changed. One merged list when several lenses are applied.
