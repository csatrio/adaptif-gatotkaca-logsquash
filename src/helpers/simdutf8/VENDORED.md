# simdutf8

Copied from [simdutf8](https://github.com/rusticstuff/simdutf8) 0.1.5, as published on crates.io (SHA-256 of the
`.crate`: `e3a9fe34e3e7a50316060351f37187a3f546bce95496156754b601a5fa71b76e`). By Hans Kratz. Licensed
`MIT OR Apache-2.0`, taken here under MIT: `LICENSE`.

Only `basic::from_utf8` was copied, for x86_64 (AVX2, SSE4.2), aarch64 (NEON) and without vectors. The head of each file
says what was left out or moved. One change is not in 0.1.5: the prefetch address in `algorithm.rs` is made with
`wrapping_add`.

The files are not formatted or linted by this crate's rules. Upstream fixes do not arrive by `cargo update`: check for
them by hand.
