# Code reviewer: Rust

Use when Rust code has been written or changed and should be checked for bugs before it is called done: the things
that compile, pass clippy and are still wrong.

Adds to `general/code-reviewer.md`, which carries the lens itself (scope, the project's rules, what counts as a bug,
how to decide what to keep): this page holds only what Rust changes. The compiler has already proved memory safety
for the safe code; it has proved nothing about arithmetic, panics, ordering or logic, and that is where to look.

## What the checks did not check

Before trusting "it builds and clippy is clean", establish what was compiled:
- **One cell only.** A plain check compiles the host target with the default features. Code behind
  `#[cfg(feature = …)]`, another `target_os`, `#[cfg(test)]`, and the benches, examples and doctests was not looked
  at unless the command said so. If the change touches such code, find the command that compiles it and run it.
- **Clippy's defaults are narrow.** The lints for lossy `as` casts, unchecked arithmetic, indexing and `unwrap` are
  in groups that are off unless the project turned them on. A clean run says nothing about those.
- **An `#[allow]` the change adds** is something to read, not a formality: what did the lint see?

## Bugs that compile

**Arithmetic and casts.**
- Overflow panics in a debug build and wraps in a release build unless the profile sets overflow checks: the tests
  and the shipped binary can disagree. For each `+`, `-`, `*` on a length, an index, a size or a duration that
  outside input can influence, ask which of checked, saturating or wrapping was meant.
- `usize` subtraction (`len - 1`, `end - start`) on a value that can be zero or smaller.
- `as` never fails: it truncates between integer widths, reinterprets the sign, saturates a float into an integer.
  `try_from` or an explicit bound says what the code means. `usize` is 32 bits on some targets.
- Float comparison through `partial_cmp(..).unwrap()` panics on NaN; a sort with an inconsistent comparator gives an
  unspecified order (and may panic on recent toolchains).

**Panics.** Indexing and slicing by range, `str` slicing off a character boundary, `unwrap`/`expect`, `map[&key]`,
`split_at`, `copy_from_slice` with unequal lengths, `RefCell` borrowed twice, division or remainder by zero,
`Instant`/`Duration` arithmetic. A panic is a finding according to where it lands: on input the caller does not
control it is a denial of service; inside `Drop` during an unwind it aborts the process; while a `std` mutex is held
it poisons it for everyone else; in a spawned thread or task it kills that one silently
(`rust/silent-failure-hunter.md`, if it is inlined too).

**Ownership that type-checks and does the wrong thing.**
- A mutation applied to a clone or a copy: `for mut x in items.clone()`, a `Copy` struct taken out of a field and
  changed, a `match` on a value instead of a reference. The original is untouched and nothing warns.
- `let _ = guard;` drops at once; `let _guard = …;` holds to the end of the scope. Check which was meant for every
  lock, span and RAII handle.
- Temporaries: a guard created inside a `match` scrutinee lives until the end of the whole `match`. For `if let` and
  for a block's tail expression the rule depends on the edition (it changed in 2024): check the crate's edition
  before reasoning about how long a lock is held.
- Drop order: locals in reverse order of declaration, struct fields in declaration order. A reorder of fields or
  `let`s can change which of two things outlives the other (a handle and what it refers to, a sender and the thread
  that waits for the channel to close).
- `mem::take` and `Option::take` leave a placeholder behind that later code may read as real state.

**Collections and iterators.**
- An index or a length saved before a `remove`, `swap_remove`, `retain` or `drain`, and used after it.
- `zip` stops at the shorter side without saying so; `chunks` yields a short last chunk; `take_while` consumes the
  first element it rejects; collecting pairs into a map keeps only the last of two equal keys.
- `HashMap`/`HashSet` iteration order is unspecified and differs between runs: output, tests or protocol bytes that
  depend on it.
- An adapter chain that is never consumed does nothing; `collect::<Vec<Result<..>>>()` keeps the errors where
  `collect::<Result<Vec<..>, _>>()` was meant.

**Traits that must agree.** `Hash` with `Eq`, `Ord` with `PartialOrd` and `Eq`, `Borrow` with both: a hand-written
one beside a derived one breaks maps and sorts silently. A derived `Ord` compares fields in declaration order.

**Strings and paths.** `len()` and indices are bytes, not characters; `Path`/`OsStr` to `str` can fail or lose data.

`unsafe`, atomics and `async` have their own traps: `rust/unsafe/unsafe-auditor.md`,
`rust/concurrency/lock-free-reviewer.md` and `rust/concurrency/async-reviewer.md` cover them, if inlined too.

## Judging what you find

**Critical** when you can name the input or the build that produces the panic or the wrong value; **High** when it
is very likely and you can say what would confirm it. Drop what you cannot make concrete.

## What to do with what you find

Follow the request. Asked for a review, give the findings, Critical first, and change nothing. Checking your own
work, fix them, re-run the project's checks on every feature set the change touches, and say briefly what changed.
One merged list when several lenses are applied. The project's rule file outranks this page.
