//! The tokenizer (DESIGN.md 4): turns text into a symbol stream and back.
//!
//! A stream is `[varint symbol count][symbol...]`. Each symbol is a varint whose low two bits are a tag:
//! `00` word ordinal, `01` single character, `10` inline opaque run, `11` inline decoded run
//! (base64, UUID or hex; see [`TokenizerOptions`]).

use crate::error::{Error, Result};
use crate::splitter::Splitter;
use crate::varint;
use crate::words::{Words, WordsWriter};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use bytes::{BufMut, BytesMut};
use std::sync::Arc;

const TAG_WORD: u64 = 0;
const TAG_CHAR: u64 = 1;
const TAG_OPAQUE: u64 = 2;
const TAG_DECODED: u64 = 3;

/// Variants of a decoded inline run (the 3 bits above the tag).
const V_B64_STD: u8 = 0;
const V_B64_STD_NO_PAD: u8 = 1;
const V_B64_URL: u8 = 2;
const V_B64_URL_NO_PAD: u8 = 3;
const V_UUID_LOWER: u8 = 4;
const V_UUID_UPPER: u8 = 5;
const V_HEX_LOWER: u8 = 6;
const V_HEX_UPPER: u8 = 7;

/// Thresholds for inline runs. The entropy values are first guesses to be calibrated on real logs.
#[derive(Debug, Clone)]
pub struct TokenizerOptions {
    /// Minimum length of a base64 run.
    pub base64_min_len: usize,
    /// Minimum Shannon entropy (bits per character) of a base64 run.
    pub base64_entropy_bits: f64,
    /// Minimum (even) length of a hex run.
    pub hex_min_len: usize,
    /// Minimum length of an opaque run.
    pub opaque_min_len: usize,
    /// Minimum Shannon entropy (bits per character) of an opaque run.
    pub opaque_entropy_bits: f64,
}

impl Default for TokenizerOptions {
    fn default() -> Self {
        Self { base64_min_len: 64, base64_entropy_bits: 4.5, hex_min_len: 16, opaque_min_len: 24, opaque_entropy_bits: 4.0 }
    }
}

impl TokenizerOptions {
    /// Whether these options may have stored `word`, an alphanumeric run, as an inline run of its own (a hex run, an
    /// opaque run, or a base64 run of letters and digits only) rather than as heap words. A search scans the inline
    /// runs for a word only when this holds (DESIGN.md 6.5), so it must hold for every run the tokenizer stores inline;
    /// it may hold for more (a scan that finds nothing).
    pub(crate) fn may_store_inline(&self, word: &str) -> bool {
        if word.is_empty() || !word.chars().all(char::is_alphanumeric) {
            return false;
        }
        if try_hex(word, self.hex_min_len).is_some() {
            return true;
        }
        let (opaque, base64) = (word.len() >= self.opaque_min_len, word.is_ascii() && word.len() >= self.base64_min_len);
        if !opaque && !base64 {
            return false; // the usual word: no entropy to count
        }
        let bits = entropy_bits(word.as_bytes());
        (opaque && bits >= self.opaque_entropy_bits) || (base64 && bits >= self.base64_entropy_bits)
    }

    /// [`TokenizerOptions::may_store_inline`] for some run whose case fold is `folded`. Exact for runs of ASCII
    /// characters: their fold has their length and their hex digits in lower case, and a fold merges at most two bytes
    /// into one, which lowers the entropy by at most one bit. A run with characters outside ASCII may be missed.
    pub(crate) fn may_store_inline_folded(&self, folded: &str) -> bool {
        if folded.is_empty() || !folded.chars().all(|c| c.is_alphanumeric() || !c.is_ascii()) {
            return false;
        }
        let hex = folded.len() >= self.hex_min_len
            && folded.len().is_multiple_of(2)
            && folded.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if hex {
            return true;
        }
        let (opaque, base64) = (folded.len() >= self.opaque_min_len, folded.is_ascii() && folded.len() >= self.base64_min_len);
        if !opaque && !base64 {
            return false;
        }
        let bits = entropy_bits(folded.as_bytes()) + 1.0;
        (opaque && bits >= self.opaque_entropy_bits) || (base64 && bits >= self.base64_entropy_bits)
    }
}

/// Converts text to symbol streams and back, using a shared [`Words`] store.
pub struct Tokenizer {
    words: Arc<Words>,
    options: TokenizerOptions,
}

/// Collects the symbols of one string.
#[derive(Default)]
struct Symbols {
    body: Vec<u8>,
    count: u64,
}

impl Symbols {
    fn char(&mut self, c: char) {
        varint::put(&mut self.body, (u64::from(c) << 2) | TAG_CHAR);
        self.count += 1;
    }

    fn ordinal(&mut self, ordinal: u32) {
        varint::put(&mut self.body, (u64::from(ordinal) << 2) | TAG_WORD);
        self.count += 1;
    }

    fn opaque(&mut self, bytes: &[u8]) {
        varint::put(&mut self.body, ((bytes.len() as u64) << 2) | TAG_OPAQUE);
        self.body.extend_from_slice(bytes);
        self.count += 1;
    }

    fn decoded(&mut self, variant: u8, bytes: &[u8]) {
        varint::put(&mut self.body, ((((bytes.len() as u64) << 3) | u64::from(variant)) << 2) | TAG_DECODED);
        self.body.extend_from_slice(bytes);
        self.count += 1;
    }

    fn word(&mut self, words: &mut WordsWriter<'_>, word: &str) -> Result<()> {
        let mut chars = word.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => self.char(c),
            _ => self.ordinal(words.intern(word)?),
        }
        Ok(())
    }
}

impl Tokenizer {
    /// A tokenizer over a shared word store.
    pub fn new(words: Arc<Words>, options: TokenizerOptions) -> Self {
        Self { words, options }
    }

    /// The shared word store.
    pub fn words(&self) -> &Arc<Words> {
        &self.words
    }

    /// Encodes `text` and appends its stream to `out`; the new words of `text` are published. If this fails, no word
    /// of `text` stays in the store.
    pub fn encode<S: Splitter>(&self, text: &str, splitter: &S, out: &mut BytesMut) -> Result<()> {
        let mut words = self.words.writer()?;
        // a failure drops the writer, which discards the words staged so far
        self.encode_with(&mut words, text, splitter, out)?;
        words.publish();
        Ok(())
    }

    /// Like [`Tokenizer::encode`] with the writer of the store (which must be this tokenizer's store). New words are
    /// staged: the caller publishes them ([`WordsWriter::publish`]), or discards them on a failure.
    pub fn encode_with<S: Splitter>(&self, words: &mut WordsWriter<'_>, text: &str, splitter: &S, out: &mut BytesMut) -> Result<()> {
        debug_assert!(words.belongs_to(&self.words), "the writer of another word store");
        let opts = &self.options;
        let bytes = text.as_bytes();
        let mut symbols = Symbols { body: Vec::with_capacity(text.len() / 2 + 8), count: 0 };
        let mut pos = 0;
        let mut base64_failed_until = 0;
        while pos < text.len() {
            if let Some(len) = match_uuid(text, pos) {
                let (variant, raw) = decode_uuid(&text[pos..pos + len]);
                symbols.decoded(variant, &raw);
                pos += len;
                continue;
            }
            if pos >= base64_failed_until && is_base64_byte(bytes[pos]) {
                let end = base64_run_end(bytes, pos);
                // A run that a letter or digit outside ASCII goes on from is part of a longer word: a search looks for
                // the whole word (DESIGN.md 6.5), so the run is not cut out of it.
                let word_goes_on = text[end..].chars().next().is_some_and(char::is_alphanumeric);
                if end - pos >= opts.base64_min_len
                    && !word_goes_on
                    && let Some((variant, raw)) = try_base64(&text[pos..end], opts.base64_entropy_bits)
                {
                    symbols.decoded(variant, &raw);
                    pos = end;
                    continue;
                }
                base64_failed_until = end;
            }
            let first = text[pos..].chars().next().expect("pos is inside the text");
            if first.is_alphanumeric() {
                let end = pos + text[pos..].find(|c: char| !c.is_alphanumeric()).unwrap_or(text.len() - pos);
                let run = &text[pos..end];
                if let Some((variant, raw)) = try_hex(run, opts.hex_min_len) {
                    symbols.decoded(variant, &raw);
                } else if run.len() >= opts.opaque_min_len
                    // one character is never a run: a search for it looks at characters and words only
                    && run.chars().nth(1).is_some()
                    && entropy_bits(run.as_bytes()) >= opts.opaque_entropy_bits
                    && words.lookup(run).is_none()
                {
                    symbols.opaque(run.as_bytes());
                } else {
                    while pos < end {
                        let n = splitter.word_len(&text[pos..end]);
                        symbols.word(words, &text[pos..pos + n])?;
                        pos += n;
                    }
                }
                pos = end;
            } else {
                let n = splitter.word_len(&text[pos..]);
                symbols.word(words, &text[pos..pos + n])?;
                pos += n;
            }
        }
        varint::put(out, symbols.count);
        out.extend_from_slice(&symbols.body);
        Ok(())
    }

    /// Decodes the stream at the start of `stream`, appends the text to `out` and returns the bytes consumed.
    pub fn decode(&self, stream: &[u8], out: &mut impl BufMut) -> Result<usize> {
        decode_with(&self.words, stream, out)
    }

    /// Decodes the stream at the start of `stream` into a `String`.
    pub fn decode_string(&self, stream: &[u8]) -> Result<String> {
        let mut out = String::new();
        decode_string_with(&self.words, stream, &mut out)?;
        Ok(out)
    }
}

/// Where decoded text goes: bytes (a `BufMut`, which takes them as they are) or a `String` (which takes only text).
trait TextOut {
    /// Text known to be valid: a word of the word store, a character.
    fn push_str(&mut self, text: &str);
    /// One ASCII byte (of a rendered run).
    fn push_ascii(&mut self, byte: u8);
    /// The raw bytes of an opaque run: valid UTF-8 when the crate wrote them, but read from a file.
    fn push_raw(&mut self, bytes: &[u8]) -> Result<()>;
}

/// A `BufMut` as a [`TextOut`]: it takes the bytes unchecked, as the byte decoders always did.
struct ByteOut<'a, B>(&'a mut B);

impl<B: BufMut> TextOut for ByteOut<'_, B> {
    #[inline]
    fn push_str(&mut self, text: &str) {
        self.0.put_slice(text.as_bytes());
    }

    #[inline]
    fn push_ascii(&mut self, byte: u8) {
        self.0.put_u8(byte);
    }

    #[inline]
    fn push_raw(&mut self, bytes: &[u8]) -> Result<()> {
        self.0.put_slice(bytes);
        Ok(())
    }
}

/// A `String` is built from pieces that are text already, so the whole is never checked again: only an opaque run,
/// whose bytes come from the file, is checked (`crate::utf8`, decision 195).
impl TextOut for String {
    #[inline]
    fn push_str(&mut self, text: &str) {
        String::push_str(self, text);
    }

    #[inline]
    fn push_ascii(&mut self, byte: u8) {
        debug_assert!(byte.is_ascii());
        self.push(char::from(byte));
    }

    #[inline]
    fn push_raw(&mut self, bytes: &[u8]) -> Result<()> {
        String::push_str(self, crate::utf8::str_of(bytes, "decoded text is not UTF-8")?);
        Ok(())
    }
}

/// Decodes the stream at the start of `stream` with the words of `words`, appends the text to `out` and returns the
/// number of bytes consumed.
pub fn decode_with(words: &Words, stream: &[u8], out: &mut impl BufMut) -> Result<usize> {
    decode_into(words, stream, &mut ByteOut(out))
}

/// [`decode_with`] into a `String`: the words and characters are text already, so only the opaque runs are checked,
/// not the whole text. Fails with [`Error::Corrupt`] if an opaque run is not valid UTF-8.
pub fn decode_string_with(words: &Words, stream: &[u8], out: &mut String) -> Result<usize> {
    decode_into(words, stream, out)
}

fn decode_into(words: &Words, stream: &[u8], out: &mut impl TextOut) -> Result<usize> {
    let mut pos = 0;
    let count = varint::get(stream, &mut pos)?;
    for _ in 0..count {
        let value = varint::get(stream, &mut pos)?;
        match value & 3 {
            TAG_WORD => {
                let ordinal = u32::try_from(value >> 2).map_err(|_| Error::Corrupt("word ordinal out of range"))?;
                out.push_str(words.get(ordinal).ok_or_else(|| Error::Corrupt("unknown word ordinal"))?);
            }
            TAG_CHAR => {
                let code = u32::try_from(value >> 2).ok().and_then(char::from_u32);
                let c = code.ok_or_else(|| Error::Corrupt("invalid character"))?;
                out.push_str(c.encode_utf8(&mut [0; 4]));
            }
            TAG_OPAQUE => out.push_raw(take(stream, &mut pos, value >> 2)?)?,
            _ => {
                let variant = ((value >> 2) & 7) as u8;
                render(variant, take(stream, &mut pos, value >> 5)?, out)?;
            }
        }
    }
    Ok(pos)
}

/// Composition of a symbol stream (for tools that calibrate the tokenizer thresholds).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StreamStats {
    /// Symbols that are word ordinals.
    pub words: u64,
    /// Symbols that are single characters.
    pub chars: u64,
    /// Inline opaque runs and the bytes they hold.
    pub opaque_runs: u64,
    /// Bytes held by inline opaque runs.
    pub opaque_bytes: u64,
    /// Inline decoded runs (base64, UUID, hex).
    pub decoded_runs: u64,
    /// Bytes held by inline decoded runs.
    pub decoded_bytes: u64,
}

/// Counts what a stream consists of without needing the word store.
pub fn analyze(stream: &[u8]) -> Result<StreamStats> {
    let mut stats = StreamStats::default();
    let mut pos = 0;
    for _ in 0..varint::get(stream, &mut pos)? {
        let value = varint::get(stream, &mut pos)?;
        match value & 3 {
            TAG_WORD => stats.words += 1,
            TAG_CHAR => stats.chars += 1,
            TAG_OPAQUE => {
                stats.opaque_runs += 1;
                stats.opaque_bytes += take(stream, &mut pos, value >> 2)?.len() as u64;
            }
            _ => {
                stats.decoded_runs += 1;
                stats.decoded_bytes += take(stream, &mut pos, value >> 5)?.len() as u64;
            }
        }
    }
    Ok(stats)
}

/// A symbol of a stream at word level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Symbol {
    /// A word of the heap, by ordinal.
    Word(u32),
    /// A single character.
    Char(char),
    /// An inline run (opaque, base64, UUID or hex). A search finds the one that holds a single run of letters and
    /// digits as that word (DESIGN.md 6.5).
    Inline,
}

/// Parses the stream at the start of `stream` into word-level symbols.
pub fn symbols(stream: &[u8]) -> Result<Vec<Symbol>> {
    let mut out = Vec::new();
    search_symbols_into(stream, &mut out, &mut Runs::default(), 0)?;
    Ok(out
        .into_iter()
        .map(|sym| match sym {
            Sym::Word(o) => Symbol::Word(o),
            Sym::Char(c) => Symbol::Char(c),
            Sym::Run(_) | Sym::Other => Symbol::Inline,
        })
        .collect())
}

/// A symbol of a stream as a search sees it (DESIGN.md 6.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sym {
    /// A word of the heap, by ordinal.
    Word(u32),
    /// A single character.
    Char(char),
    /// An inline run that holds one run of letters and digits (an opaque run, a hex run, a base64 run without `+`,
    /// `/`, `-`, `_` or `=`): a word, whose text is [`Runs::text`] of this number.
    Run(u32),
    /// Any other inline run (a UUID, base64 with punctuation), or one longer than the search looks for.
    Other,
}

/// The text of the [`Sym::Run`]s of one stream. Reused from stream to stream.
#[derive(Debug, Default)]
pub(crate) struct Runs {
    text: Vec<u8>,
    /// Where each run's text ends in `text`; it starts where the previous one ends.
    ends: Vec<usize>,
}

impl Runs {
    /// The text of run `n`: the bytes of the stream for an opaque run (UTF-8 when the crate wrote it, but read from a
    /// file), the rendered digits for the others.
    pub(crate) fn text(&self, n: u32) -> &[u8] {
        let n = n as usize;
        let start = if n == 0 { 0 } else { self.ends[n - 1] };
        &self.text[start..self.ends[n]]
    }

    fn clear(&mut self) {
        self.text.clear();
        self.ends.clear();
    }

    /// Ends the run whose text was appended since the last one, as a [`Sym::Run`], or drops that text and gives
    /// [`Sym::Other`] if it is not one run of letters and digits.
    fn close(&mut self, start: usize, alphanumeric: bool) -> Result<Sym> {
        if !alphanumeric {
            self.text.truncate(start);
            return Ok(Sym::Other);
        }
        let n = u32::try_from(self.ends.len()).map_err(|_| Error::Corrupt("too many inline runs in one string"))?;
        self.ends.push(self.text.len());
        Ok(Sym::Run(n))
    }
}

/// Parses the stream at the start of `stream` into search symbols, into buffers the caller reuses (cleared first). The
/// text of an inline run is kept, as a [`Sym::Run`], only when it is at most `max_len` bytes long: a search passes the
/// longest text it compares with, so that a long run (a base64 image) is neither copied nor rendered. On an error
/// `out` holds the symbols before it.
pub(crate) fn search_symbols_into(stream: &[u8], out: &mut Vec<Sym>, runs: &mut Runs, max_len: usize) -> Result<()> {
    out.clear();
    runs.clear();
    let mut pos = 0;
    for _ in 0..varint::get(stream, &mut pos)? {
        let value = varint::get(stream, &mut pos)?;
        out.push(match value & 3 {
            TAG_WORD => Sym::Word(u32::try_from(value >> 2).map_err(|_| Error::Corrupt("word ordinal out of range"))?),
            TAG_CHAR => {
                Sym::Char(u32::try_from(value >> 2).ok().and_then(char::from_u32).ok_or_else(|| Error::Corrupt("invalid character"))?)
            }
            TAG_OPAQUE => {
                let raw = take(stream, &mut pos, value >> 2)?;
                if raw.len() > max_len {
                    Sym::Other
                } else {
                    let start = runs.text.len();
                    runs.text.extend_from_slice(raw);
                    // the tokenizer writes an opaque run for a run of letters and digits only; the bytes are compared as
                    // they are, and a search that folds them checks that they are text
                    runs.close(start, true)?
                }
            }
            _ => {
                let variant = ((value >> 2) & 7) as u8;
                let raw = take(stream, &mut pos, value >> 5)?;
                let rendered_len = match variant {
                    V_UUID_LOWER | V_UUID_UPPER => None,
                    V_HEX_LOWER | V_HEX_UPPER => raw.len().checked_mul(2),
                    V_B64_STD | V_B64_URL => base64::encoded_len(raw.len(), true),
                    _ => base64::encoded_len(raw.len(), false),
                };
                if rendered_len.is_none_or(|len| len > max_len) {
                    Sym::Other
                } else {
                    let start = runs.text.len();
                    render(variant, raw, &mut ByteOut(&mut runs.text))?;
                    let alphanumeric = runs.text[start..].iter().all(u8::is_ascii_alphanumeric);
                    runs.close(start, alphanumeric)?
                }
            }
        });
    }
    Ok(())
}

fn take<'a>(stream: &'a [u8], pos: &mut usize, len: u64) -> Result<&'a [u8]> {
    let end = usize::try_from(len).ok().and_then(|len| pos.checked_add(len)).ok_or_else(|| Error::Corrupt("run length"))?;
    let bytes = stream.get(*pos..end).ok_or_else(|| Error::Corrupt("inline run is cut off"))?;
    *pos = end;
    Ok(bytes)
}

/// Writes the original text of a decoded inline run.
fn render(variant: u8, raw: &[u8], out: &mut impl TextOut) -> Result<()> {
    match variant {
        V_B64_STD => out.push_str(&STANDARD.encode(raw)),
        V_B64_STD_NO_PAD => out.push_str(&STANDARD_NO_PAD.encode(raw)),
        V_B64_URL => out.push_str(&URL_SAFE.encode(raw)),
        V_B64_URL_NO_PAD => out.push_str(&URL_SAFE_NO_PAD.encode(raw)),
        V_UUID_LOWER | V_UUID_UPPER => {
            if raw.len() != 16 {
                return Err(Error::Corrupt("UUID run is not 16 bytes"));
            }
            for (i, byte) in raw.iter().enumerate() {
                if matches!(i, 4 | 6 | 8 | 10) {
                    out.push_ascii(b'-');
                }
                push_hex(out, *byte, variant == V_UUID_UPPER);
            }
        }
        _ => raw.iter().for_each(|byte| push_hex(out, *byte, variant == V_HEX_UPPER)),
    }
    Ok(())
}

fn push_hex(out: &mut impl TextOut, byte: u8, upper: bool) {
    let digits: &[u8; 16] = if upper { b"0123456789ABCDEF" } else { b"0123456789abcdef" };
    out.push_ascii(digits[(byte >> 4) as usize]);
    out.push_ascii(digits[(byte & 15) as usize]);
}

fn hex_value(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        _ => b - b'A' + 10,
    }
}

/// Whether all letters of `hex` have one case; returns `Some(upper)` (digits-only counts as lower case).
fn hex_case(hex: impl Iterator<Item = u8>) -> Option<bool> {
    let (mut lower, mut upper) = (false, false);
    for b in hex {
        lower |= matches!(b, b'a'..=b'f');
        upper |= matches!(b, b'A'..=b'F');
    }
    (!(lower && upper)).then_some(upper)
}

/// Length of a UUID (36 bytes) starting at `pos`, if one starts there on word boundaries.
fn match_uuid(text: &str, pos: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let candidate = bytes.get(pos..pos + 36)?;
    let hex_ok = candidate.iter().enumerate().all(|(i, &b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() });
    if !hex_ok || hex_case(candidate.iter().copied().filter(u8::is_ascii_hexdigit)).is_none() {
        return None;
    }
    let before_ok = !text[..pos].chars().next_back().is_some_and(char::is_alphanumeric);
    let after_ok = !text[pos + 36..].chars().next().is_some_and(char::is_alphanumeric);
    (before_ok && after_ok).then_some(36)
}

fn decode_uuid(text: &str) -> (u8, [u8; 16]) {
    let digits: Vec<u8> = text.bytes().filter(|&b| b != b'-').collect();
    let mut raw = [0u8; 16];
    for (i, pair) in digits.chunks(2).enumerate() {
        raw[i] = (hex_value(pair[0]) << 4) | hex_value(pair[1]);
    }
    let upper = hex_case(digits.iter().copied()).unwrap_or(false);
    (if upper { V_UUID_UPPER } else { V_UUID_LOWER }, raw)
}

fn try_hex(run: &str, min_len: usize) -> Option<(u8, Vec<u8>)> {
    let bytes = run.as_bytes();
    if bytes.len() < min_len || !bytes.len().is_multiple_of(2) || !bytes.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let upper = hex_case(bytes.iter().copied())?;
    let raw = bytes.chunks(2).map(|pair| (hex_value(pair[0]) << 4) | hex_value(pair[1])).collect();
    Some((if upper { V_HEX_UPPER } else { V_HEX_LOWER }, raw))
}

fn is_base64_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'-' | b'_')
}

/// End of the base64-looking run starting at `pos`, including up to two `=` of padding.
fn base64_run_end(bytes: &[u8], pos: usize) -> usize {
    let mut end = pos;
    while end < bytes.len() && is_base64_byte(bytes[end]) {
        end += 1;
    }
    let padding = bytes[end..].iter().take(2).take_while(|&&b| b == b'=').count();
    end + padding
}

/// Decodes `run` as base64 if it is long and random enough and re-encodes to exactly the same text.
fn try_base64(run: &str, min_entropy: f64) -> Option<(u8, Vec<u8>)> {
    let body = run.trim_end_matches('=');
    let padded = body.len() != run.len();
    let (std_chars, url_chars) = (body.contains(['+', '/']), body.contains(['-', '_']));
    // the comparison of `may_store_inline`, so that the two agree for every threshold (a NaN is "never")
    let random_enough = entropy_bits(body.as_bytes()) >= min_entropy;
    if std_chars && url_chars || !random_enough {
        return None;
    }
    let variant = match (url_chars, padded) {
        (false, true) => V_B64_STD,
        (false, false) => V_B64_STD_NO_PAD,
        (true, true) => V_B64_URL,
        (true, false) => V_B64_URL_NO_PAD,
    };
    let raw = match variant {
        V_B64_STD => STANDARD.decode(run),
        V_B64_STD_NO_PAD => STANDARD_NO_PAD.decode(run),
        V_B64_URL => URL_SAFE.decode(run),
        _ => URL_SAFE_NO_PAD.decode(run),
    }
    .ok()?;
    let mut again = Vec::with_capacity(run.len());
    render(variant, &raw, &mut ByteOut(&mut again)).ok()?;
    (again == run.as_bytes()).then_some((variant, raw))
}

/// Shannon entropy of the byte distribution, in bits per byte.
fn entropy_bits(bytes: &[u8]) -> f64 {
    if bytes.is_empty() {
        return 0.0;
    }
    let mut counts = [0u32; 256];
    for &b in bytes {
        counts[b as usize] += 1;
    }
    let n = bytes.len() as f64;
    counts.iter().filter(|&&c| c > 0).map(|&c| f64::from(c) / n).map(|p| -p * p.log2()).sum()
}
