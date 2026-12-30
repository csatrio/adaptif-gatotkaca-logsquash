// Copied from base64 0.23.1, Copyright (c) 2025 Alice Maz, Marshall Pierce, MIT OR Apache-2.0.
// Modified: see VENDORED.md in this folder.

//! Base64 of the standard and the URL-safe alphabet, with and without padding: the part of the `base64` crate that
//! `text/tokenizer.rs` uses.

mod alphabet;
mod decode;
mod encode;

use alphabet::{Alphabet, Symbol};
pub(crate) use decode::DecodeSliceError;
use decode::{decode_helper, decode_table};
pub(crate) use encode::encoded_len;
use encode::{add_padding, encode_scalar_tail, encode_table};

const INVALID_VALUE: u8 = 255;

/// What a decoder asks of the padding.
#[derive(Clone, Copy)]
enum DecodePaddingMode {
    /// The padding that makes the input a multiple of four.
    RequireCanonical,
    /// No padding.
    RequireNone,
}

/// An alphabet and how it is padded.
pub(crate) struct GeneralPurpose {
    encode_table: [u8; 64],
    decode_table: [u8; 256],
    padding: Symbol,
    encode_padding: bool,
    decode_padding_mode: DecodePaddingMode,
}

impl GeneralPurpose {
    const fn new(alphabet: &Alphabet, encode_padding: bool, decode_padding_mode: DecodePaddingMode) -> Self {
        Self {
            encode_table: encode_table(alphabet),
            decode_table: decode_table(alphabet),
            padding: alphabet.padding,
            encode_padding,
            decode_padding_mode,
        }
    }

    pub(crate) fn encode(&self, input: impl AsRef<[u8]>) -> String {
        let input = input.as_ref();
        let encoded_size = encoded_len(input.len(), self.encode_padding).expect("integer overflow when calculating buffer size");
        let mut buf = vec![0; encoded_size];
        let written = encode_scalar_tail(&self.encode_table, input, &mut buf, 0, 0);
        if self.encode_padding {
            add_padding(written, self.padding, &mut buf[written..]);
        }
        String::from_utf8(buf).expect("Invalid UTF8")
    }

    /// Strict: the padding the engine asks for, and no bits set after the last byte.
    pub(crate) fn decode(&self, input: impl AsRef<[u8]>) -> Result<Vec<u8>, DecodeSliceError> {
        let input = input.as_ref();
        let mut buffer = vec![0; input.len().div_ceil(4) * 3];
        let written = decode_helper(input, &mut buffer, &self.decode_table, false, self.padding, self.decode_padding_mode)?;
        buffer.truncate(written);
        Ok(buffer)
    }
}

pub(crate) const STANDARD: GeneralPurpose = GeneralPurpose::new(&alphabet::STANDARD, true, DecodePaddingMode::RequireCanonical);
pub(crate) const STANDARD_NO_PAD: GeneralPurpose = GeneralPurpose::new(&alphabet::STANDARD, false, DecodePaddingMode::RequireNone);
pub(crate) const URL_SAFE: GeneralPurpose = GeneralPurpose::new(&alphabet::URL_SAFE, true, DecodePaddingMode::RequireCanonical);
pub(crate) const URL_SAFE_NO_PAD: GeneralPurpose = GeneralPurpose::new(&alphabet::URL_SAFE, false, DecodePaddingMode::RequireNone);
