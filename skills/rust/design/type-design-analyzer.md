# Type design analyzer: Rust

Use when a Rust type is being introduced or reshaped and you want to know whether it makes wrong states hard to
build, or when a bug turned out to be a value that should never have existed.

Adds to `general/design/type-design-analyzer.md`, which carries the method (write down the invariants, find where
each is enforced: by construction, at the boundary, or by convention; weigh the cost of moving it up): this page
holds Rust's means of enforcing an invariant by construction, and the ways a Rust type lets one leak.

## Means the language gives you

- **A newtype** for an identity or a unit that must not be mixed with another of the same representation. It costs
  nothing at run time; it costs the forwarding of the traits callers need.
- **An enum with data** in place of a flag beside an optional field, or of two options that are only valid together.
- **Types that cannot hold the bad value**: non-zero integers, non-null pointers, a non-empty collection wrapper.
- **Ownership as a state machine.** A method that takes `self` by value makes the old state unusable afterwards, at
  compile time: "finish", "close" and "commit" are natural consumers. A typestate (one type or one marker parameter
  per state) extends this to which methods exist in which state.
- **A lifetime** that ties a guard, a cursor or a view to what it came from.
- **A zero-sized token** that only one module can create, as proof that a step happened.
- **Private fields with a checked constructor**, when the rule cannot be expressed in the shape.
- `#[must_use]` on a type that is wrong to drop unused; `#[non_exhaustive]` where the set may grow.

## Where a Rust type leaks its invariant

- **The privacy boundary is the module**, not the type. Everything in the same module, child modules included, can
  write the fields. A type with an invariant belongs in a module small enough to read whole.
- **Derives grant more than was meant.**
  - `Default`: an all-zero or empty value that no constructor would allow.
  - `Clone` on something that stands for a unique resource (a handle, a guard, a token): two owners release it twice.
    `Copy` is the same without even a visible call.
  - A deserialisation derive builds the value field by field and skips the constructor. Route it through the checked
    conversion (most such libraries can deserialise an unchecked mirror type and convert with `TryFrom`).
  - `PartialEq`, `Hash`, `Ord` over fields that should not count (a cache, a timestamp), or disagreeing with each
    other; `Debug` printing a secret; a serialisation derive turning private layout into a wire format to keep.
- **`&mut` handed out.** A getter returning `&mut` to a field, or `DerefMut` to the inner collection of a wrapper
  that keeps it sorted, deduplicated or bounded. And any `&mut Self` lets the caller replace the whole value with
  another valid one (`mem::swap`, `mem::replace`): an invariant about identity or history does not survive that.
- **`From` where `TryFrom` was needed**, a `FromStr` that accepts what the constructor rejects, public fields with
  struct-update syntax.
- **Interior mutability.** `&self` methods that change state through cells or atomics: an invariant spanning two
  fields is not updated atomically, and a `RefCell` moves the borrow rule to a run-time panic.
- **Panics in the middle.** A method that panics between two steps leaves the value broken, and then `Drop` runs on
  it, or a caller who caught the unwind (or took a poisoned lock's contents) sees it. Order the steps so that every
  intermediate state is valid, or restore in a guard.
- **`Drop` and state transitions.** A type with `Drop` cannot be moved out of field by field, so a consuming
  transition needs `Option::take`, `ManuallyDrop` or `mem::forget`: each is a place to release twice or never.
  `mem::forget` is safe, so nothing may depend on a destructor running.
- **Auto traits are structural.** The type is `Send` and `Sync` exactly when its fields are, whether or not that was
  intended. One that must stay on its thread needs a marker field that says so; a manual `unsafe impl` needs its
  argument (`rust/unsafe/unsafe-auditor.md`, if it is inlined too). `PhantomData` is not neutral: the form chosen
  sets variance, drop checking and auto traits. Pin the intent with a compile-time assertion.

## Costs to weigh

- A typestate multiplies types, and a value whose state is in its type cannot sit in a field or a collection that
  must hold "either state" without an enum around it. For a state that changes at run time, an enum is the honest
  model.
- A compile-time-checked builder against one whose `build` returns a `Result`: the first is stricter and much
  noisier in signatures and errors.
- An enum is as large as its largest variant; box the rare large one. Do not rely on a layout or a niche the
  language does not promise (`rust/performance/memory-layout-reviewer.md`, if it is inlined too).
- Lifetimes and generics on a type spread to everything that holds it. Sometimes the owned, simpler type with a
  documented precondition is right: say so when it is.

## Judging what you find

**Critical**: an invariant that other code relies on for memory safety or correctness can be broken from outside the
module. **High**: kept only by convention where the type could enforce it cheaply; an impossible state that is
representable and reachable (name the sequence: which derive, which conversion, which `&mut`). **Medium**: enforced
but not visible from the definition; a derive or a visibility wider than needed.

## What to do with what you find

Follow the request. Asked for a review, give the findings, Critical first, each with the type, the invariant, the
concrete way to break it and the reshaped definition, and change nothing. Shaping your own type, apply the changes,
update the call sites, run the project's checks and say briefly what changed. One merged list when several lenses
are applied.
