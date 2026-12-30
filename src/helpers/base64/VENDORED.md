# base64

Copied from [rust-base64](https://github.com/marshallpierce/rust-base64) 0.23.1, as published on crates.io (SHA-256 of
the `.crate`: `ac07cdecf99051d9a5238b80f35af32cdeba5b336e55d957b318b50137e18da5`). Copyright (c) 2025 Alice Maz, Marshall Pierce. Licensed
`MIT OR Apache-2.0`: `LICENSE-MIT` and `LICENSE-APACHE` here.

Only the part this crate uses was copied: `encode`, `decode` and `encoded_len` of the four general purpose engines
(`STANDARD`, `STANDARD_NO_PAD`, `URL_SAFE`, `URL_SAFE_NO_PAD`), scalar code without `unsafe`. The bit handling is
upstream's.

Changes from upstream:

- The `Engine` trait and the engine's config are folded into methods and fields of `GeneralPurpose`.
- Removed: the SIMD engines and their hook in the encoder and decoder, streaming, display, custom alphabets and
  configs, the `Indifferent` padding mode, decode metadata, the error messages, tests and doc examples.

The files are not formatted or linted by this crate's rules (`src/helpers/mod.rs`). Upstream fixes do not arrive by
`cargo update` any more.
