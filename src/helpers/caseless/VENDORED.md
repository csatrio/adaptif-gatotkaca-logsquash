# caseless

Copied from [rust-caseless](https://github.com/unicode-rs/rust-caseless) 0.2.2, as published on crates.io (SHA-256 of the
`.crate`: `8b6fd507454086c8edfd769ca6ada439193cdb209c7681712ef6275cccbfe5d8`). Copyright (c) 2017 Simon Sapin. Licensed `MIT`: `LICENSE`
here. `case_folding_data.rs` is generated from the Unicode Character Database, `CaseFolding-16.0.0.txt`, Copyright (c)
2024 Unicode, Inc. (terms: <https://www.unicode.org/terms_of_use.html>).

Only default case folding was copied (`default_case_fold_str`): the iterator and the table, unchanged. Removed: the
`Caseless` trait, the canonical and compatibility matching (which needed `unicode-normalization`), and the tests.

**The table is part of the on-disk format**: the index files hold hashes of folded words. Changing it needs the answer
for existing folders that any format change needs.
