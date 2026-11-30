# Portability reviewer: Rust

Use when Rust code must build or behave correctly on more than one target, feature set or toolchain: a change that
touches `cfg`, cargo features, a manifest, a build script or a platform API.

Adds to `general/platform/portability-reviewer.md`, which carries the lens (lay out the grid of supported cells, how
platforms differ in files, sockets, time and threads, saying what was done per cell): this page holds how Rust and
cargo select code, and where that selection goes wrong.

## `cfg`

- **Predicates are wider or narrower than they read.** `unix` includes macOS, the BSDs, Android and iOS;
  `not(windows)` includes WebAssembly; `target_os = "linux"` does not include Android; `target_env` separates glibc
  from musl, which differ in allocator speed, name resolution and static linking. Write the predicate for the cells
  meant, and check the complement: for every pair of gated definitions, is there a cell with two, or with none?
- An item defined under one predicate and used under a wider one compiles here and fails elsewhere. The same
  selection written in several places drifts: one definition, re-used.
- `cfg!(…)` is a value: both branches must compile on every target. `#[cfg(…)]` removes code. Using one where the
  other was meant either breaks another cell's build or leaves dead code that never type-checks.
- A misspelt name or value in a `cfg` is simply false. Recent toolchains warn about unknown ones, provided custom
  names emitted by a build script are declared; on older ones nothing does.
- Often forgotten: `target_pointer_width`, `target_has_atomic` (some 32-bit targets lack 64-bit atomics),
  `target_endian`.

## Cargo features

- **Features are unified across the whole build.** If any crate in the graph enables a feature of a dependency, every
  user of that dependency gets it. So features must be additive: enabling one must never remove or change an item.
  Code that assumes a feature is off is wrong in someone else's graph.
- Mutually exclusive features cannot be additive. If the project has them, they need a `compile_error!` with a clear
  message, an "all features" build does not exist, and every legal set is checked by name.
- `default-features = false` holds only if no other crate in the graph asks for the defaults.
- Building one workspace member alone and building the workspace give it different feature sets: a crate that
  compiles only because a sibling turned something on. Check each crate alone, and each feature alone and with none.
  How features unify between normal, build and dev dependencies depends on the resolver version in the manifest.
- An optional dependency is used in code only under its feature; a target-specific dependency only under the same
  predicate as its manifest table. Target tables in a manifest cannot test features.

## Build scripts and procedural macros

They run on the host. Inside one, `cfg!`, `#[cfg]` and `std::env::consts` describe the machine doing the build, not
the target: under cross-compilation that is the wrong answer. The target is in the environment variables cargo sets
for the script (`CARGO_CFG_TARGET_OS` and its siblings, `TARGET`), read at run time. A script that probes the
environment or the compiler also declares what should re-run it, or the answer goes stale.

## Manifests and workspaces

- `[patch]` and profiles are read only from the workspace root's manifest, apply to the whole tree, and cannot be
  gated by target; cargo's configuration files are read from where the command runs. None of them reaches a
  downstream user of a library, and a second workspace in the repository has its own.
- A crate that links a native library brings a C toolchain, a cross linker or a system package onto every target
  where it is enabled. Find which cells that touches.
- Host-specific flags (a native CPU target, a particular linker) must not reach cross builds.
- The minimum toolchain: a language or library feature newer than the declared minimum, a newer lockfile format than
  the minimum toolchain reads, a lint that becomes an error under the project's flags on a newer compiler.

## Types that differ by target

`usize` and pointer width; `c_char` signed on some architectures and unsigned on others; `c_long`, `time_t` and
`off_t` widths; fields of platform structs from a bindings crate; the alignment of 64-bit integers on 32-bit
targets; `repr(C)` layout. Byte order in anything written to a wire or a file: say `to_le_bytes` or `to_be_bytes`,
never a transmute. Paths and `OsStr` are not UTF-8: `to_str()` can fail. A memory-ordering bug that x86 hides shows
on ARM (`rust/concurrency/lock-free-reviewer.md`, if it is inlined too).

## Judging what you find

**Critical**: a supported cell does not build, or silently behaves differently in a way that loses data or weakens
security. **High**: a selection that can yield two or zero definitions; a feature that is not additive; a late
failure on a supported cell. **Medium**: duplicated selection logic, a supported cell nothing checks. For each: the
cell, the location, what goes wrong there, and the change.

## What to do with what you find

Follow the request. Asked for a review, give the findings, Critical first, and change nothing. Checking your own
work, fix it and run the project's target and feature checks. Say for each cell which was done: its tests ran, it
linked, it type-checked (which needs only that target's standard library and proves neither linking nor
behaviour), or the code was only read. One merged list when several lenses are applied. The project's rule file
names the supported cells; it outranks this page.
