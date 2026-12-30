//! Third-party code copied into the crate instead of depending on it. Each folder has a `VENDORED.md` (where the code is
//! from, what was changed) and the licences of its authors.
//!
//! The copies keep their upstream form, so they are not formatted or linted by this crate's rules, and may hold
//! `unsafe` code of their own (DESIGN.md decision 224).

#[rustfmt::skip]
#[allow(unsafe_code, unsafe_op_in_unsafe_fn)]
pub(crate) mod arc_swap;

#[rustfmt::skip]
#[allow(clippy::all)]
pub(crate) mod base64;

#[rustfmt::skip]
#[allow(clippy::all)]
pub(crate) mod caseless;

#[rustfmt::skip]
#[allow(unsafe_code, clippy::all)]
pub(crate) mod chrono;

#[rustfmt::skip]
#[allow(unsafe_code, clippy::all)]
pub(crate) mod simdutf8;

#[rustfmt::skip]
#[allow(unsafe_code, clippy::all)]
// The streaming `Xxh3` serves the mapped pending buffer alone
#[cfg_attr(not(feature = "mmap"), allow(dead_code))]
pub(crate) mod xxhash;

// Windows only: Unix makes its own calls (`io/sys.rs`)
#[cfg(all(windows, feature = "mmap"))]
#[rustfmt::skip]
// `ffi.rs` keeps the names of the Windows API, and whole structures of which not every field is read
#[allow(unsafe_code, non_snake_case, non_camel_case_types, non_upper_case_globals, dead_code, clippy::all)]
pub(crate) mod windows_fs;

#[cfg(all(windows, feature = "mmap"))]
#[rustfmt::skip]
// `ffi.rs` keeps the names of the Windows API, and a whole structure of which one field is read
#[allow(unsafe_code, non_snake_case, non_camel_case_types, dead_code, clippy::all)]
pub(crate) mod mapped_windows;
