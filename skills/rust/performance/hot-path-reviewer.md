# Hot-path reviewer: Rust

Use when Rust code runs per request, per connection, per poll or per item at volume and its cost matters: reviewing
a change on such a path, or finding what an existing path pays.

Adds to `general/performance/hot-path-reviewer.md`, which carries the lens (establish how often each piece runs
first, the kinds of cost, measuring against reasoning, judging by frequency): this page names where those costs hide
in Rust, where "zero-cost" is a statement about abstractions the optimiser removed, not about every line.

## Where Rust hides the cost

**Allocation that does not look like one.**
- `format!`, `to_string`, `String + &str`, `to_owned`, `vec![…]`, `collect()` into a `Vec` that is iterated once.
- `Box<dyn Trait>`, a boxed closure, a boxed future per call (including the ones a macro or a trait object adds for
  async methods), `Arc::new` per item.
- A `String` built only to look up a map keyed by `String`: the map accepts `&str`. The `entry` interface needs an
  owned key even when the entry exists.
- Growth: a `Vec`, `String` or map filled without a capacity, reallocating as it goes. A buffer that is cleared
  keeps its capacity; one that is recreated does not.
- An error value built eagerly on the success path (`ok_or(format!(…))`), and boxed errors on a path where failure
  is routine (a would-block, a miss).

**Copies.** A `.clone()` of a `String`, `Vec` or large struct to satisfy the borrow checker; a large value moved by
value through several calls (a move is a memory copy unless the optimiser removes it); an enum or a `Result` made
large by one rare variant, so every return of it copies that size: box the rare variant.
`rust/performance/zero-copy-reviewer.md` goes deeper, if it is inlined too.

**Reference counts.** `Arc::clone` and its drop are atomic writes to a line shared by every core that holds the
value. Passing `&Arc<T>` or `&T` down a call tree costs nothing; cloning at each level does. `Rc` is cheap but pins
the value to one thread.

**Dispatch.** A `dyn` call is indirect and blocks inlining of what it calls; a generic is monomorphised and inlined,
and pays in code size, which is also a cost on the instruction cache when many instantiations exist. Whether a small
function from another crate is inlined depends on `#[inline]`, on link-time optimisation and on the compiler
version: check a profile or the generated code before adding the attribute, and treat `#[inline(always)]` as a claim
that needs a measurement. `#[cold]` on the error path keeps the hot code compact.

**Formatting and hashing.** The `fmt` machinery is dynamic dispatch plus a writer: `write!` of a number per item is
slow next to a purpose-built encoder. The default map hasher is chosen to resist collision attacks and is slow on
small keys; a faster hasher is a fair change only when no outside party controls the keys, and the finding should
say so. For a handful of entries a sorted array or a `match` beats any map.

**Bounds checks.** Usually removed when the loop is an iterator, uses `chunks_exact`, or slices to the needed length
once before the loop. Removing them with unchecked indexing trades a branch for a proof obligation: only with a
measurement, and with the `unsafe` reviewed.

**I/O and system calls.** An unbuffered `File` or socket written or read in small pieces is one system call each
time; `println!` takes a lock and flushes at every line. Buffer, batch or use vectored writes.

**Locks and atomics.** An uncontended `std` mutex is cheap; a contended one sleeps in the kernel. A read lock still
writes the lock's own cache line. Orderings and false sharing: `rust/concurrency/lock-free-reviewer.md` and
`rust/performance/memory-layout-reviewer.md`, if inlined too.

**Async.** A future's size is copied when it is moved or spawned; a `select` that rebuilds its futures each round
pays for that each round; a waker clone is an atomic write. Iterator chains are nearly always as fast as the loop;
`chain`, `flat_map` and a `dyn Iterator` in the innermost loop sometimes are not: measure before rewriting either
way.

## Evidence in Rust

- Measure the build that ships: the release profile with the project's own settings
  (`rust/performance/build-profile-reviewer.md`, if it is inlined too). A debug build's profile is about a different
  program.
- To count allocations without a tool, wrap the global allocator in a counter inside a test and assert the number
  per operation; it also guards the result afterwards.
- A sampling profiler needs debug information in the optimised build to name lines; inlined frames are attributed to
  their caller otherwise.
- When the claim is "this is inlined", "this check is gone" or "this is vectorised", read the generated assembly for
  that function. Say whether you did.

## Judging what you find

**Critical**: a cost that grows without bound with load or stalls other work (a blocking call or a contended lock on
an executor thread). **High**: an allocation, a lock, a system call or a shared-line write per request or per poll
that a restructure removes. **Medium**: a rarer cost, or a saving too small to claim without a number. **Nit**:
taste. For each: how often it runs, what it costs, the change, and what the change costs in clarity or in `unsafe`.

## What to do with what you find

Follow the request. Asked for a review, give the findings, Critical first, and change nothing. Optimising your own
work, change one thing at a time, keep the tests passing, and say what was removed and what was measured; "faster"
is for something that was timed. One merged list when several lenses are applied. The project's rule file may
forbid some costs on some paths; it outranks this page.
