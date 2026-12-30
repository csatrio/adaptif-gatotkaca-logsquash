# xxhash

Copied from [xxhash-rust](https://github.com/DoumanAsh/xxhash-rust) 0.8.21, as published on crates.io (SHA-256 of the
`.crate`: `40de123dbb523ebcc00d61ec01840ad192578afc378d859f3429caa38308fad5`). By Douman. Licensed under the Boost Software License 1.0: `LICENSE`.

Only the 64-bit XXH3 was copied: `xxh3_64_with_seed` and the streaming `Xxh3` (`new`, `update`, `digest`), with every
CPU path (SSE2, AVX2, AVX-512, NEON, WebAssembly and without vectors). The 128-bit hash, secrets of the caller's own, the
builders and the `Hasher` and `Write` implementations were left out. No kept function body is changed.

**These hashes are stored on disk** (checksums, word hashes, index keys). The test in
`logsquash-tests/unit/helpers/xxhash/mod.rs` pins them to values from 0.8.21.

The files are not formatted or linted by this crate's rules. Upstream fixes do not arrive by `cargo update`: check for
them by hand.
