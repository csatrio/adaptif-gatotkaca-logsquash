//! UTF-8 checks of text read back from files (DESIGN.md decision 195).
//!
//! Text that the crate wrote is valid UTF-8, so a check only guards against damage, and it must answer
//! [`Error::Corrupt`], never panic. These helpers are the one place that decides how: [`simdutf8`] for long inputs,
//! where its SIMD validation is faster, and `std` for short ones (most words are a few bytes), where the standard
//! library's ASCII fast path wins and simdutf8 pays for its setup. Neither needs `unsafe` here.

use crate::error::{Error, Result};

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

/// A copy of `bytes` as a `String`, or `Error::Corrupt(what)` if they are not valid UTF-8. Checked before the copy, so
/// damaged bytes are not copied.
#[inline]
pub(crate) fn string_of(bytes: &[u8], what: &'static str) -> Result<String> {
    str_of(bytes, what).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_and_long_inputs_are_checked_alike() {
        for len in [0, 1, SIMD_MIN_LEN - 1, SIMD_MIN_LEN, SIMD_MIN_LEN + 1, 1000] {
            let ascii = "a".repeat(len);
            assert_eq!(str_of(ascii.as_bytes(), "x").unwrap(), ascii);
            // a character of 3 bytes across the boundary of the two paths, and at the end
            let mixed: String = "€".repeat(len / 3 + 1);
            assert_eq!(string_of(mixed.as_bytes(), "x").unwrap(), mixed);
            let mut cut = mixed.clone().into_bytes();
            cut.pop(); // the last character loses its last byte
            assert!(matches!(str_of(&cut, "cut"), Err(Error::Corrupt("cut"))), "{len}");
            let mut bad = ascii.into_bytes();
            bad.push(0xff);
            assert!(matches!(str_of(&bad, "bad"), Err(Error::Corrupt("bad"))), "{len}");
            bad.insert(0, 0xc0); // an overlong start
            assert!(str_of(&bad, "bad").is_err());
        }
    }
}
