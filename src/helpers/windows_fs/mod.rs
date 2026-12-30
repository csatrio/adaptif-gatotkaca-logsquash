//! Windows file calls that `std` lacks: the part of `fs4` that this crate uses: see `VENDORED.md`.

mod ffi;
mod windows;
pub(crate) use windows::allocate;
