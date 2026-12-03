# Public API reviewer: Rust

Use when a Rust library's public surface is added to or changed: public items, signatures, trait implementations or
bounds, feature flags, re-exports, or a release being prepared.

Adds to `general/api/public-api-reviewer.md`, which carries the lens (review from the caller's side, breaks against
the last release, a surface that is minimal, hard to misuse, extensible and documented): this page holds what counts
as a break in Rust, including the breaks no signature shows, and the language's tools for leaving room.

## The surface is wider than the `pub` items

Also public: every type named in a public signature, re-exports, trait implementations (including blanket ones),
the auto traits of each type (`Send`, `Sync`, `Unpin`, unwind safety), what a returned `impl Trait` can be used as,
exported macros and every path their expansion names, `#[doc(hidden)]` items a macro relies on, the feature list
and its defaults, and the minimum toolchain.

## Breaks that reviewers and tools miss

If a semver-checking or API-diffing tool for cargo is available, run it against the last release and say whether it
ran. It does not see behaviour, and these are easy to miss either way:
- a trait gains a method without a default, or a new bound or supertrait; a generic gains a bound;
- an enum gains a variant, or a struct with only public fields gains any field, without `#[non_exhaustive]` (adding
  that attribute later is itself a break);
- a type stops being `Send`, `Sync`, `Unpin`, `Clone`, `Copy` or `'static` because of a private field. Nothing in
  the diff of the public items shows it;
- the future or iterator returned as `impl Trait` stops being `Send`, or captures a lifetime it did not (which
  lifetimes are captured by default depends on the edition);
- a new blanket implementation, which conflicts with implementations downstream;
- a trait stops being usable as `dyn` because of a new generic method or a `Self`-returning one;
- an argument changes between `impl Trait` and a named generic (callers that named the type no longer compile);
- a function becomes `async`, `unsafe`, generic, or no longer `const`;
- a re-exported dependency moves a major version: its types are this crate's types to the caller;
- a feature is removed, renamed, taken out of the defaults, or an item moves behind one;
- the minimum toolchain rises. Whether that is a breaking change is the project's policy: find it;
- same signature, different behaviour: which errors and when, what panics, what blocks, what allocates.

Pin the invisible ones yourself: a compile-time assertion that each public type, and each future a public function
returns, is `Send`/`Sync`/`Unpin` as intended; and integration tests, which are outside crates, exercising the API
the way a user would (construct, match, implement, name the types).

## Leaving room

- `#[non_exhaustive]` on enums, structs and variants that may grow. Inside the defining crate it has no effect, so
  the crate's own unit tests do not prove that callers handle the wildcard.
- A trait that outsiders should call but not implement is sealed (a private supertrait); then methods can be added.
- Private fields with constructors or a builder; a getter instead of a public field.
- A newtype around a dependency's type in a signature, so the dependency can move without the API moving.
- An error type whose variants or kind can grow, that implements `Error` with its source, and is
  `Send + Sync + 'static` so callers can move it across threads and box it.
- A returned `impl Trait` frees the implementation, but callers cannot name or store it: choose per item.

## Conventions callers expect

- Names carry cost and ownership: `as_` borrows cheaply, `to_` may be expensive, `into_` consumes; `new`, `with_`,
  `try_`, `iter`/`iter_mut`/`into_iter`.
- Implement the common traits now (`Debug`, `Clone`, `Default`, `PartialEq`, `Hash` where they make sense): because
  of the orphan rule a user cannot add them later. Implement `From`, not `Into`.
- `#[must_use]` on a value that does nothing unless consumed (a builder, a guard, a status).

## Features, `unsafe` and documentation

- Features are additive, named for what they provide, and documented. An item whose signature or meaning changes
  with a feature is two APIs. An optional dependency should not leak as an accidental feature name.
- An `unsafe fn` or `unsafe trait` states its requirements under `# Safety`, as narrowly as possible. A safe public
  function through which a caller can reach undefined behaviour is the worst finding here.
- Each public item documents `# Errors`, `# Panics`, `# Safety`, and for async functions whether cancelling is safe
  and which runtime is required. Examples are doctests: check they compile and run, and that the docs build without
  broken links under each feature set that gates documented items.

## Judging what you find

**Critical**: an unrecorded break for existing users; undefined behaviour reachable from safe code. **High**: a
promise that will be costly to keep (a leaked internal or dependency type, an unsealed trait, a non-extensible
enum, an auto trait granted by accident). **Medium**: inconsistency with the conventions, missing documentation
sections, visibility wider than needed. **Nit**: naming taste.

## What to do with what you find

Follow the request. Asked for a review, give the findings, Critical first, each with the item, what a user would
experience and the change, and change nothing. Checking your own work, fix it, update the documentation and the
project's change record, run its checks and say briefly what changed. One merged list when several lenses are
applied. The project's rule file sets the compatibility policy; it outranks this page.
