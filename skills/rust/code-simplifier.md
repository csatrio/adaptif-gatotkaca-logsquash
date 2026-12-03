# Code simplifier: Rust

Use when Rust code works and should be made easier to read without changing what it does.

Adds to `general/code-simplifier.md`, which carries the constraint (behaviour stays exactly the same), the scope and
where to stop: this page holds what "simpler" looks like in Rust, and the rewrites that look equivalent and are not.

## Rewrites that change behaviour quietly

Check each of these before calling a simplification behaviour-preserving:
- **Eager for lazy.** `unwrap_or(f())`, `ok_or(e())`, `then_some(x())` and `map_or(d(), …)` evaluate their argument
  always; the `_else` and closure forms only when needed. Swapping one for the other adds or removes a call, an
  allocation or a side effect.
- **When things drop.** Removing a binding, a block or a `drop(x)`, inlining a `let` into the expression that uses
  it, or reordering `let`s moves the point where a lock guard, a file or a span ends. Reordering struct fields
  changes their drop order, and the layout of a `repr(C)` type.
- **Loop to iterator chain.** A `?`, `return`, `break` or `.await` inside a loop body does not mean the same inside
  a closure: `?` returns from the closure. A chain is lazy, so side effects happen when it is consumed, not where it
  is written; collecting first and iterating second is not the same as doing both in one pass when a step can fail.
- **Public signatures.** `impl Trait` in argument position against a named generic (callers can no longer name the
  type), a concrete type against a generic, an added or removed derive, `&String` to `&str`: fine inside the crate, a
  change of the interface when the item is public.
- **Integer types and casts** tidied to "the obvious type" change where arithmetic wraps or truncates.

Clippy's style and complexity suggestions are a useful list of candidates, and its automatic fixes are usually
safe, but read each one against this list instead of applying them in bulk.

## What reads simpler

- `?` in place of a `match` that only forwards the error; `let … else` for "get the value or leave"; `if let` for a
  `match` with one arm that does something; `matches!` for a boolean test on a pattern.
- A plain loop when the body keeps state, exits early, awaits or can fail. An iterator chain when it is a short
  pipeline of map, filter and collect whose closures are one expression each.
- A named intermediate value in place of a five-deep method chain.
- Fewer needless copies: a `.clone()` or `.to_owned()` only there to satisfy the borrow checker where a borrow with
  a narrower scope would do, a `collect()` into a `Vec` that is iterated once.
- Fewer needless types: a generic parameter with one instantiation in private code, a trait with one implementor,
  an `Arc<Mutex<_>>` around a value that one owner uses, a wrapper that only forwards, a lifetime the compiler would
  have elided.
- Options and results handled once, at the point where the decision is made, instead of threaded through several
  combinators.

Newer syntax (let chains and the like) depends on the toolchain and the edition: check the project's minimum before
introducing it.

## Where to stop in Rust

- A chain with `fold`, nested closures or `and_then(|x| x.map(…).ok_or(…))` is denser, not clearer; the `match` it
  replaced was fine.
- A macro written to remove three repeated lines costs every later reader more than the repetition did.
- A trait or a generic introduced so two functions can share a body.
- Removing a `clone` by adding lifetimes to a struct trades a visible cost for a signature everyone must now read.
- An explicit type annotation, a turbofish or an exhaustive `match` that looks redundant may be what makes the
  compiler catch the next change. Leave a `match` without a wildcard arm exhaustive.

## What to do with what you find

Follow the request. Asked what could be simpler, list the changes with location and reason, and edit nothing.
Tidying your own work, make the changes, run the project's checks and tests to confirm nothing moved, and mention
only what a reader would want to know. One merged account when several lenses are applied. The project's rule file
and its formatter settle style; this page does not.
