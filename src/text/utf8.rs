//! UTF-8 checks of text read back from files (DESIGN.md decision 195).
//!
//! Text that the crate wrote is valid UTF-8, so a check only guards against damage, and it must answer
//! [`Error::Corrupt`], never panic. These helpers are the one place that decides how: [`simdutf8`] for long inputs,
//! where its SIMD validation is faster, and `std` for short ones (most words are a few bytes), where the standard
//! library's ASCII fast path wins and simdutf8 pays for its setup. Neither needs `unsafe` here.

use crate::error::{Error, Result};
use crate::helpers::simdutf8;

/// Inputs shorter than this are checked by `std` (see the module documentation).
const SIMD_MIN_LEN: usize = 64;

/// `bytes` as text, or `Error::Corrupt(what)` if they are not valid UTF-8.
#[inline]
pub(crate) fn str_of<'a>(bytes: &'a [u8], what: &'static str) -> Result<&'a str> {
    let checked = if bytes.len() < SIMD_MIN_LEN {
        std::str::from_utf8(bytes).map_err(|_| ())
    } else {
        simdutf8::basic::from_utf8(bytes).map_err(|_| ())
    };
    checked.map_err(|()| Error::Corrupt(what))
}

/// The most bytes a stored word can take: the splitter ends a word at [`MAX_WORD_CHARS`] characters of at most 4 bytes.
/// A longer one in a file is damage, and bounding it bounds how far a short symbol stream expands when decoded (each
/// word symbol of one byte at most this many bytes of text).
///
/// [`MAX_WORD_CHARS`]: crate::splitter::MAX_WORD_CHARS
pub(crate) const MAX_WORD_BYTES: usize = 4 * crate::splitter::MAX_WORD_CHARS;

/// `bytes` as a stored word: text of at most [`MAX_WORD_BYTES`] bytes, or `Error::Corrupt(what)`.
#[inline]
pub(crate) fn word_of<'a>(bytes: &'a [u8], what: &'static str) -> Result<&'a str> {
    if bytes.len() > MAX_WORD_BYTES {
        return Err(Error::Corrupt(what));
    }
    str_of(bytes, what)
}

/// A copy of `bytes` as a `String`, or `Error::Corrupt(what)` if they are not valid UTF-8. Checked before the copy, so
/// damaged bytes are not copied.
#[inline]
pub(crate) fn string_of(bytes: &[u8], what: &'static str) -> Result<String> {
    str_of(bytes, what).map(str::to_owned)
}
