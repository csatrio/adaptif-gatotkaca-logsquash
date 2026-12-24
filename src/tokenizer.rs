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

#[cfg(test)]
mod tests {
    use super::*;

    /// A base64 run of letters and digits only (64 characters, no padding needed).
    const B64_WORD: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789AB";

    #[test]
    fn search_symbols_give_the_text_of_runs_that_are_one_word() {
        let tokenizer = Tokenizer::new(Words::new(1 << 20), TokenizerOptions::default());
        let (camel, number, sha) = ("AbstractSingletonProxyFactoryBean", "12345678901234567890", "0123456789abcdef0123456789ABCDEF");
        let uuid = "123e4567-e89b-12d3-a456-426614174000";
        let slashed = format!("{}/{}", &B64_WORD[..39], &B64_WORD[..40]); // 80 characters: base64 that decodes
        let text = format!("at {camel} id {number} sha {sha} uuid {uuid} img {B64_WORD} path {slashed}.");
        let mut stream = BytesMut::new();
        tokenizer.encode(&text, &DefaultSplitter, &mut stream).unwrap();
        let (mut syms, mut runs) = (vec![Sym::Other; 3], Runs::default());
        search_symbols_into(&stream, &mut syms, &mut runs, usize::MAX).unwrap();
        let texts: Vec<&[u8]> = syms.iter().filter_map(|s| if let Sym::Run(n) = s { Some(runs.text(*n)) } else { None }).collect();
        // the mixed-case hex is no hex run: an opaque one, so its text is as written
        assert_eq!(texts, [camel.as_bytes(), number.as_bytes(), sha.as_bytes(), B64_WORD.as_bytes()]);
        assert_eq!(syms.iter().filter(|s| **s == Sym::Other).count(), 2, "the UUID and the base64 run with a slash");

        // a limit keeps the runs that are longer out, and a second stream starts from nothing
        search_symbols_into(&stream, &mut syms, &mut runs, number.len()).unwrap();
        let texts: Vec<&[u8]> = syms.iter().filter_map(|s| if let Sym::Run(n) = s { Some(runs.text(*n)) } else { None }).collect();
        assert_eq!(texts, [number.as_bytes()]);
        // the public symbols are the same, with every run as `Inline`
        let public = symbols(&stream).unwrap();
        assert_eq!(public.len(), syms.len());
        assert!(public.iter().zip(&syms).all(|(p, s)| matches!((p, s), (Symbol::Inline, Sym::Run(_) | Sym::Other))
            || matches!((p, s), (Symbol::Word(a), Sym::Word(b)) if a == b)
            || matches!((p, s), (Symbol::Char(a), Sym::Char(b)) if a == b)));
        // a stream that is cut off: an error
        assert!(search_symbols_into(&[2, 1], &mut syms, &mut runs, usize::MAX).is_err());
    }

    #[test]
    fn a_base64_run_is_not_cut_out_of_a_longer_word() {
        let tokenizer = tokenizer(1 << 12);
        let mut stream = BytesMut::new();
        tokenizer.encode(&format!("{B64_WORD}é."), &DefaultSplitter, &mut stream).unwrap();
        let stats = analyze(&stream).unwrap();
        assert_eq!(stats.decoded_runs, 0, "{stats:?}");
        assert_eq!(tokenizer.decode_string(&stream).unwrap(), format!("{B64_WORD}é."));
    }

    proptest! {
        /// Every run the tokenizer stores inline as one word is one that a search scans for, in its case and folded.
        #[test]
        fn may_store_inline_holds_for_every_run_stored_inline(
            run in prop_oneof![
                "[0-9]{14,40}",
                "[0-9a-f]{14,40}",
                "[0-9A-F]{14,40}",
                "[A-Za-z0-9]{20,90}",
                "[A-Z][a-z]{3,8}([A-Z][a-z]{3,8}){2,6}",
                "[A-Za-z0-9ßéK]{20,40}",
            ]
        ) {
            let tokenizer = tokenizer(1 << 12);
            let mut stream = BytesMut::new();
            tokenizer.encode(&run, &DefaultSplitter, &mut stream).unwrap();
            let (mut syms, mut runs) = (Vec::new(), Runs::default());
            search_symbols_into(&stream, &mut syms, &mut runs, usize::MAX).unwrap();
            if syms == [Sym::Run(0)] {
                let options = TokenizerOptions::default();
                prop_assert_eq!(runs.text(0), run.as_bytes());
                prop_assert!(options.may_store_inline(&run));
                if run.is_ascii() {
                    prop_assert!(options.may_store_inline_folded(&caseless::default_case_fold_str(&run)));
                }
            } else {
                prop_assert!(syms.iter().all(|s| !matches!(s, Sym::Run(_) | Sym::Other)), "{:?}", syms);
            }
        }
    }
    use crate::dictionary::ENTRY_COST_BYTES;
    use crate::splitter::{ColumnSplitter, DefaultSplitter, JsonEscapeSplitter};
    use proptest::prelude::*;

    fn tokenizer(max_entries: usize) -> Tokenizer {
        Tokenizer::new(Words::new(max_entries * ENTRY_COST_BYTES), TokenizerOptions::default())
    }

    fn encode<S: Splitter>(t: &Tokenizer, text: &str, splitter: &S) -> BytesMut {
        let mut out = BytesMut::new();
        t.encode(text, splitter, &mut out).unwrap();
        out
    }

    fn word_count(t: &Tokenizer) -> u32 {
        t.words().word_count()
    }

    /// Pseudo-random bytes without pulling in a random number crate.
    fn noise(len: usize, mut seed: u64) -> Vec<u8> {
        (0..len)
            .map(|_| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (seed >> 33) as u8
            })
            .collect()
    }

    #[test]
    fn plain_text_round_trips_and_deduplicates() {
        let t = tokenizer(100);
        let text = "the quick brown fox, the quick brown dog";
        let stream = encode(&t, text, &DefaultSplitter);
        assert_eq!(t.decode_string(&stream).unwrap(), text);
        // the, quick, brown, fox, dog (single characters and repeated words are not new words)
        assert_eq!(word_count(&t), 5);
        assert!(stream.len() < text.len());
    }

    #[test]
    fn empty_string_and_unicode() {
        let t = tokenizer(100);
        for text in ["", " ", "héllo wörld — 日本語 😀", "tab\tnew\nline\r\n"] {
            assert_eq!(t.decode_string(&encode(&t, text, &DefaultSplitter)).unwrap(), text);
        }
    }

    #[test]
    fn uuid_is_stored_as_16_bytes_and_never_enters_the_dictionary() {
        let t = tokenizer(100);
        for uuid in ["28cb7d12-4175-485f-8b91-02be9c532039", "28CB7D12-4175-485F-8B91-02BE9C532039"] {
            let text = format!("session {uuid} ended");
            let stream = encode(&t, &text, &DefaultSplitter);
            assert_eq!(t.decode_string(&stream).unwrap(), text);
        }
        assert_eq!(word_count(&t), 2); // "session", "ended"
        // mixed case is not a canonical UUID: it falls back to ordinary words
        let mixed = "28cb7d12-4175-485F-8b91-02be9c532039";
        assert_eq!(t.decode_string(&encode(&t, mixed, &DefaultSplitter)).unwrap(), mixed);
        assert!(word_count(&t) > 2);
        // a UUID glued to letters is not a UUID
        let glued = "x28cb7d12-4175-485f-8b91-02be9c532039";
        assert_eq!(t.decode_string(&encode(&t, glued, &DefaultSplitter)).unwrap(), glued);
    }

    #[test]
    fn hex_runs_are_stored_as_bytes() {
        let t = tokenizer(100);
        for hex in ["4608ae6d1f0c9b2a", "4608AE6D1F0C9B2A3C5E", "0123456789012345"] {
            let stream = encode(&t, hex, &DefaultSplitter);
            assert_eq!(t.decode_string(&stream).unwrap(), hex);
            assert!(stream.len() <= hex.len() / 2 + 3);
        }
        assert_eq!(word_count(&t), 0);
        // mixed-case hex, odd length and short runs are ordinary words
        for text in ["4608aE6d1f0c9b2a", "4608ae6d1f0c9b2a1", "4608ae6"] {
            assert_eq!(t.decode_string(&encode(&t, text, &DefaultSplitter)).unwrap(), text);
        }
        assert_eq!(word_count(&t), 3);
    }

    #[test]
    fn base64_in_all_four_variants_round_trips_as_bytes() {
        let t = tokenizer(1000);
        let raw = noise(300, 7);
        let forms = [
            STANDARD.encode(&raw),
            STANDARD_NO_PAD.encode(&raw),
            URL_SAFE.encode(&raw),
            URL_SAFE_NO_PAD.encode(&raw),
            STANDARD.encode(&raw[..299]),
        ];
        for form in forms {
            let text = format!("data:image/png;base64,{form} end");
            let stream = encode(&t, &text, &DefaultSplitter);
            assert_eq!(t.decode_string(&stream).unwrap(), text);
            assert!(stream.len() < text.len() * 8 / 10, "{} vs {}", stream.len(), text.len());
        }
        // only "data", "image", "png", "base64" and "end" are words
        assert_eq!(word_count(&t), 5);
    }

    #[test]
    fn non_canonical_base64_falls_back_to_words() {
        let t = tokenizer(1000);
        let mut text = STANDARD_NO_PAD.encode(noise(100, 3)); // 134 characters, canonical
        text.pop();
        text.push('B'); // 133 characters; the last character carries non-zero trailing bits
        assert_eq!(t.decode_string(&encode(&t, &text, &DefaultSplitter)).unwrap(), text);
        assert!(word_count(&t) > 0);
    }

    #[test]
    fn long_plain_text_without_spaces_is_not_mistaken_for_base64() {
        let t = tokenizer(1000);
        let text = "src/components/ui/forms/inputs/text_field/validation/rules/required-field-checks/index";
        assert_eq!(t.decode_string(&encode(&t, text, &DefaultSplitter)).unwrap(), text);
        assert!(word_count(&t) > 5);
    }

    #[test]
    fn opaque_runs_skip_the_dictionary_unless_already_known() {
        let t = tokenizer(100);
        let id = "toolu_01UAgYH3kvbEkEaocV5KPN7N";
        let stream = encode(&t, id, &DefaultSplitter);
        assert_eq!(t.decode_string(&stream).unwrap(), id);
        assert_eq!(word_count(&t), 1); // only "toolu"; the 24-character id is inline
        // a known word is always an ordinal, even if it looks random
        let known = "01UAgYH3kvbEkEaocV5KPN7N";
        let mut writer = t.words().writer().unwrap();
        writer.intern(known).unwrap();
        writer.publish();
        drop(writer);
        let before = word_count(&t);
        let stream = encode(&t, known, &DefaultSplitter);
        assert_eq!((word_count(&t), stream.len()), (before, 2));
        assert_eq!(t.decode_string(&stream).unwrap(), known);
    }

    #[test]
    fn json_escape_splitter_keeps_words_clean() {
        let t = tokenizer(100);
        let text = r#"{"text":"line one\nline two\n\"quoted\" é"}"#;
        for splitter in [ColumnSplitter::Default, ColumnSplitter::JsonEscape] {
            assert_eq!(t.decode_string(&encode(&t, text, &splitter)).unwrap(), text);
        }
        let t2 = tokenizer(100);
        encode(&t2, text, &JsonEscapeSplitter);
        let words = t2.words();
        let all: Vec<_> = (0..words.word_count()).map(|i| words.get(i).unwrap().to_string()).collect();
        assert!(all.contains(&"\\n".to_string()) && !all.iter().any(|w| w.starts_with("nline")), "{all:?}");
    }

    #[test]
    fn a_failed_encode_leaves_no_words_behind() {
        let t = tokenizer(2);
        assert!(matches!(t.encode("aa bb cc", &DefaultSplitter, &mut BytesMut::new()), Err(Error::DictionaryFull)));
        assert_eq!(word_count(&t), 0);
        assert!(t.encode("aa bb", &DefaultSplitter, &mut BytesMut::new()).is_ok());
    }

    #[test]
    fn corrupt_streams_are_errors_not_panics() {
        let t = tokenizer(100);
        let stream = encode(&t, "hello 8f14e45fceea167a5a36dedd4bea2543 world", &DefaultSplitter);
        for cut in 0..stream.len() {
            let _ = t.decode_string(&stream[..cut]); // must not panic
        }
        let mut unknown = vec![1];
        varint::put(&mut unknown, 99 << 2); // word ordinal 99 does not exist
        assert!(t.decode_string(&unknown).is_err());
    }

    /// A `String` is built from checked pieces: an opaque run that is not UTF-8 (damage) fails it, short or long,
    /// while the byte decoder copies the run as it is. Long text round-trips through both paths alike.
    #[test]
    fn a_damaged_opaque_run_fails_the_string_decoder_only() {
        let t = tokenizer(100);
        for len in [2usize, 63, 64, 200] {
            let mut run = vec![b'a'; len];
            run[len / 2] = 0xff;
            let mut stream = vec![1];
            varint::put(&mut stream, (len as u64) << 2 | TAG_OPAQUE);
            stream.extend_from_slice(&run);
            assert!(matches!(t.decode_string(&stream), Err(Error::Corrupt(_))), "{len}");
            let mut bytes = Vec::new();
            t.decode(&stream, &mut bytes).unwrap();
            assert_eq!(bytes, run);
        }
        let long = format!("{} {} 日本語 {}", "x".repeat(300), "8f14e45fceea167a5a36dedd4bea2543", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8");
        let stream = encode(&t, &long, &DefaultSplitter);
        let mut bytes = Vec::new();
        t.decode(&stream, &mut bytes).unwrap();
        assert_eq!((t.decode_string(&stream).unwrap(), bytes), (long.clone(), long.into_bytes()));
    }

    fn piece() -> impl Strategy<Value = String> {
        prop_oneof![
            "[a-zA-Z0-9]{1,30}",
            "[a-zA-Z0-9]{60,150}",
            "[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
            "[0-9a-fA-F]{16,40}",
            prop::collection::vec(any::<u8>(), 40..200).prop_map(|b| STANDARD.encode(b)),
            prop::collection::vec(any::<u8>(), 40..200).prop_map(|b| URL_SAFE_NO_PAD.encode(b)),
            r"\\[a-z\\\x22]|\\u[0-9a-f]{4}",
            " |,|:|\n|\t|-|_|/|\\+|=|é|日",
            ".{0,10}",
        ]
    }

    proptest! {
        #[test]
        fn encode_decode_round_trips(parts in prop::collection::vec(piece(), 0..12)) {
            let text = parts.concat();
            for splitter in [ColumnSplitter::Default, ColumnSplitter::JsonEscape] {
                let t = tokenizer(10_000);
                let stream = encode(&t, &text, &splitter);
                prop_assert_eq!(t.decode_string(&stream).unwrap(), text.clone());
                // a second encode of the same text adds no words and gives the same stream
                let count = word_count(&t);
                prop_assert_eq!(encode(&t, &text, &splitter), stream);
                prop_assert_eq!(word_count(&t), count);
            }
        }
    }
}
