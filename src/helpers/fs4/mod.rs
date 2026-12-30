//! The part of `fs4` that this crate uses: see `VENDORED.md`.

mod windows;
pub(crate) use windows::allocate;
