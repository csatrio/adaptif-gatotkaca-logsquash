// Copied from base64 0.23.1, Copyright (c) 2025 Alice Maz, Marshall Pierce, MIT OR Apache-2.0.
// Modified: see VENDORED.md in this folder.

//! The standard and the URL-safe alphabet.

/// Unsurprisingly, there are 64 symbols in a Base64 alphabet.
const ALPHABET_LEN: usize = 64;

/// Pad symbol for non-weird alphabets.
pub(crate) const PADDING_SYMBOL: Symbol = Symbol(b'=');

/// An alphabet of 64 symbols and the padding symbol.
pub(crate) struct Alphabet {
    pub(crate) symbols: [u8; ALPHABET_LEN],
    pub(crate) padding: Symbol,
}

impl Alphabet {
    const fn from_str_unchecked(alphabet: &str, padding: Symbol) -> Self {
        let mut symbols = [0_u8; ALPHABET_LEN];
        let source_bytes = alphabet.as_bytes();

        // a way to copy that's allowed in const fn
        let mut index = 0;
        while index < ALPHABET_LEN {
            symbols[index] = source_bytes[index];
            index += 1;
        }

        Self { symbols, padding }
    }
}

/// A symbol of an alphabet, or the padding symbol.
#[derive(Clone, Copy)]
pub(crate) struct Symbol(u8);

impl Symbol {
    pub(crate) const fn as_u8(&self) -> u8 {
        self.0
    }
}

/// The standard alphabet (with `+` and `/`) specified in [RFC 4648][].
///
/// [RFC 4648]: https://datatracker.ietf.org/doc/html/rfc4648#section-4
pub(crate) const STANDARD: Alphabet = Alphabet::from_str_unchecked(
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/",
    PADDING_SYMBOL,
);

/// The URL-safe alphabet (with `-` and `_`) specified in [RFC 4648][].
///
/// [RFC 4648]: https://datatracker.ietf.org/doc/html/rfc4648#section-5
pub(crate) const URL_SAFE: Alphabet = Alphabet::from_str_unchecked(
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_",
    PADDING_SYMBOL,
);
