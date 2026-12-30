# arc-swap

Copied from [arc-swap](https://github.com/vorner/arc-swap) 1.9.5, as published on crates.io (SHA-256 of the `.crate`:
`84a22b5d51209f6de83d37a0b33d320acb8da88823e42a94c075140708f032a5`). Copyright (c) 2017 arc-swap developers, by Michal
'vorner' Vaner and contributors. Licensed `MIT OR Apache-2.0`: `LICENSE-MIT` and `LICENSE-APACHE` here.

Only the part this crate uses was copied: `ArcSwap` and `ArcSwapOption` with the default strategy, and the calls
`concurrency/snapshot.rs` makes. The lock-free code (`debt/`, `strategy/hybrid.rs`) is upstream's.

Changes from upstream, none to the logic:

- `src/lib.rs` is `mod.rs`; `crate::` paths are `crate::helpers::arc_swap::`.
- Removed: tests, documentation examples, the `docs`, `access` and `cache` modules, the features this crate never
  enables (`serde`, `weak`, `rwlock-strategy`, `internal-test-strategies`, `experimental-thread-local`), and the
  unused items: `RefCnt` for `Rc` and `Pin`, `AsRaw` for all but `&T`, `IndependentStrategy`, `const_empty`,
  `into_inner` and `map` on the cell, and the `Debug`, `Display`, `Default` and `From` impls.
- Removed the `rustversion` attributes: every version they test for is older than this crate's minimum Rust.
- Edition 2018 to 2024: the variable `gen`, now a keyword, is written `r#gen`.

The files keep upstream's formatting and are not linted (`src/helpers/mod.rs`). To update, copy the new release the
same way and read the diff between the two releases; upstream fixes do not arrive by `cargo update` any more.
