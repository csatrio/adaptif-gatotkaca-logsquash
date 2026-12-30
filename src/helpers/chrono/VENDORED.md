# chrono

Copied from [chrono](https://github.com/chronotope/chrono) 0.4.46, as published on crates.io (SHA-256 of the `.crate`:
`5431821880927e54cba8ee9780c01a498b96e7ae3e8fc9916bdd85c073c1e8cb`). Copyright (c) 2014--2026 Kang Seonghoon and contributors. Licensed
`MIT OR Apache-2.0`: `LICENSE.txt` here holds both.

Only the part this crate reaches was copied: what `data/datetime.rs` needs to parse and format with `strftime` patterns,
RFC 3339 and RFC 2822, with the features `std` and `alloc`. The items were trimmed until the compiler reported none as
unused and no trait impl could be removed; the bodies that remain are upstream's.

Changes from upstream:

- `lib.rs` is `mod.rs`; `crate::` paths are `crate::helpers::chrono::`, `alloc::` paths are `std::`.
- Removed: the local time zone, `round`, `weekday_set`, `serde` and the other optional features, the `num-traits` impls,
  tests, doc comments, and every unused item and trait impl.
- `Datelike::num_days_in_month` converts the month with `TryFrom<u8>`, not with `num-traits`.
- A few enums have variants that are never built here and are marked `allow(dead_code)`.

It holds one `unsafe` block, upstream's, in `naive/date/mod.rs`. The files are not formatted or linted by this crate's
rules (`src/helpers/mod.rs`). Upstream fixes do not arrive by `cargo update` any more.
