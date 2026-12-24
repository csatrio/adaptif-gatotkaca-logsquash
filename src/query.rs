//! Queries (DESIGN.md 6.5): word, phrase, equality and range filters over a dataframe, combined with AND.
//!
//! **What a word is.** Search works on the symbol streams, so a *word* is a word the tokenizer stored in the heap (two or
//! more characters), a single character, or an inline run that holds one run of letters and digits (a long id, a hash,
//! a long number), whole, by its text. A word that the store's [`TokenizerOptions`] may have stored that way is looked
//! for by scanning the rows. Other inline runs (UUIDs, base64 with punctuation) are not words and never match a word or
//! phrase filter; find them with an equality filter on the whole value. Words are matched with the column's splitter,
//! so a phrase is split into words the same way the text was when it was stored.

use crate::cell;
use crate::dataframe::Inner;
use crate::dictionary::xxh3;
use crate::error::{Error, Result};
use crate::index::{KIND_EQUAL, KIND_FOLD, KIND_WORD, SegmentIndex, fold_hash};
use crate::schema::Schema;
use crate::splitter::{ColumnSplitter, Splitter};
use crate::tokenizer::{Runs, Sym, TokenizerOptions, decode_with, search_symbols_into};
use crate::types::{ColumnType, OwnedValue, Value};
use crate::words::Words;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

/// One condition of a [`Query`].
#[derive(Debug, Clone, PartialEq)]
pub enum Filter {
    /// The string column contains the word. With `case_insensitive` the comparison uses full Unicode case folding.
    Word {
        /// Column index.
        column: usize,
        /// The word.
        word: String,
        /// Fold case before comparing.
        case_insensitive: bool,
    },
    /// The string column contains the words of `text` next to each other, in order.
    Phrase {
        /// Column index.
        column: usize,
        /// The phrase.
        text: String,
    },
    /// The column equals the value (`Null` matches null cells).
    Equals {
        /// Column index.
        column: usize,
        /// The value.
        value: OwnedValue,
    },
    /// The fixed-size column lies between the bounds (inclusive; `None` is unbounded). Nulls never match.
    Range {
        /// Column index.
        column: usize,
        /// Lower bound.
        min: Option<OwnedValue>,
        /// Upper bound.
        max: Option<OwnedValue>,
    },
}

/// Filters combined with AND. An empty query matches every row.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Query {
    pub(crate) filters: Vec<Filter>,
}

impl Query {
    /// A query that matches every row.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a filter.
    pub fn filter(mut self, filter: Filter) -> Self {
        self.filters.push(filter);
        self
    }

    /// Adds a case-sensitive word filter.
    pub fn word(self, column: usize, word: &str) -> Self {
        self.filter(Filter::Word { column, word: word.to_owned(), case_insensitive: false })
    }

    /// Adds a case-insensitive word filter.
    pub fn word_ci(self, column: usize, word: &str) -> Self {
        self.filter(Filter::Word { column, word: word.to_owned(), case_insensitive: true })
    }

    /// Adds a phrase filter.
    pub fn phrase(self, column: usize, text: &str) -> Self {
        self.filter(Filter::Phrase { column, text: text.to_owned() })
    }

    /// Adds an equality filter.
    pub fn equals(self, column: usize, value: Value<'_>) -> Self {
        self.filter(Filter::Equals { column, value: value.to_owned_value() })
    }

    /// Adds a range filter: the rows whose value is at least `min` and at most `max` (both included), `None` meaning
    /// no bound. Text bounds of a date/time column are parsed with the column's `text_format`.
    ///
    /// **Floats are compared in IEEE 754 total order** ([`f64::total_cmp`]), the order in which they are stored and
    /// sorted: `-NaN < -inf < ... < -0.0 < +0.0 < ... < +inf < +NaN`. So a `min` of `0.0` excludes `-0.0` (use `-0.0`
    /// to include both), and a bounded side excludes the NaNs beyond it: a range from `-inf` to `+inf` holds no NaN,
    /// while an unbounded side holds them (`DESIGN.md` decision 191).
    pub fn range(self, column: usize, min: Option<Value<'_>>, max: Option<Value<'_>>) -> Self {
        self.filter(Filter::Range { column, min: min.map(|v| v.to_owned_value()), max: max.map(|v| v.to_owned_value()) })
    }
}

/// How a search with an index finds the rows of an `equals` on a text and of a case-insensitive word
/// ([`StoreOptions::text_match`](crate::StoreOptions::text_match)).
///
/// Their indexes are keyed by a 64-bit hash of the text, or of the folded word: two texts with the same hash share a
/// posting list. A search without an index always compares the text itself, as do a case-sensitive word (keyed by
/// the word's ordinal), a phrase and an `equals` on a value that is not text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextMatch {
    /// The posting list is the answer, read from the index alone. A row whose text has the same hash as the one asked
    /// for is returned too. Texts that collide by chance are rare (for 2 million distinct texts in a column, about one
    /// store in ten million has a pair), but texts can be made to collide on purpose (xxh3 is not built to resist it),
    /// for example log lines written by a user to show up in someone else's search. The default, as before 0.6.
    #[default]
    Hash,
    /// The rows of the posting list are checked: the text is decoded and compared byte for byte (the folded words for
    /// `word_ci`), so a row is returned only when it matches. Choose it when the logged text comes from people who
    /// should not be able to put rows into another search. It reads the row heap of every candidate row, as a phrase
    /// does: on the benchmark corpus a `word_ci` took 55 times as long (15 µs to 830 µs), an `equals` on a text 6 times
    /// (28 µs to 174 µs), a page of 50 by `equals` 1.8 times (`DESIGN.md` decision 193).
    HashAndBytes,
}

/// Sort order of a page of results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderBy {
    /// A fixed-size column.
    pub column: usize,
    /// Largest first.
    pub descending: bool,
}

/// Which rows of the matches to return. Without `order_by` rows come in insertion order, and only the rows of the page are
/// kept in memory. With it every match is read and held (about 50 bytes each) before the page is known:
/// see [`Frame::search_page`](crate::Frame::search_page).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Page {
    /// Sort order.
    pub order_by: Option<OrderBy>,
    /// Matches to skip.
    pub offset: usize,
    /// Matches to return.
    pub limit: usize,
}

/// A page of matching row numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageResult {
    /// Number of matches in all.
    pub total: u64,
    /// The row numbers of this page.
    pub rows: Vec<u64>,
}

/// Rows of one segment (or of the buffer of unwritten rows) that a query is evaluated on.
pub(crate) trait RowSource {
    fn row_count(&self) -> u64;
    fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)>;
    /// Calls `f` with the row-heap bytes that start at the entry of a string cell.
    fn with_entry(&self, cell: u64, f: impl FnMut(&[u8]) -> Result<()>) -> Result<()>;
    /// Rows whose non-null cell in `column` lies in `lo..=hi`.
    fn range(&self, column: usize, lo: u64, hi: u64) -> Result<Vec<u32>>;
    /// How many times this source has not had what it was asked for and went on without it: `with_entry` then returns
    /// without calling `f`. Always 0 for a source that holds its rows or reads them when asked. A source that counts
    /// here is one whose caller evaluates again once the missing parts are loaded and does not use the result of this
    /// evaluation (the segment of an asynchronous store, see `segment::Pinned`); the count only lets the evaluation
    /// tell "this row does not match" from "this row could not be looked at".
    fn skipped(&self) -> u64 {
        0
    }
    /// Whether a non-null cell of `column` in `lo..=hi` can exist, by what the source knows without reading a block.
    /// `true` when it cannot tell. `false` is a promise: `range(column, lo, hi)` would be empty.
    fn may_match_range(&self, _column: usize, _lo: u64, _hi: u64) -> bool {
        true
    }
}

/// The rows buffered in a dataframe, as a query (and index) source, over a buffer lock the caller already holds.
///
/// The caller holds the buffer lock (`DataFrame::with_inner`) for the whole source: a source that locked the buffer per
/// cell would read-lock it recursively. Reading the words takes no lock.
pub(crate) struct BufferSource<'a> {
    inner: &'a Inner,
    /// Rows visible through this source (a snapshot: rows pushed later are not seen).
    rows: u64,
}

impl<'a> BufferSource<'a> {
    /// All rows of the buffer.
    pub(crate) fn all(inner: &'a Inner) -> Self {
        Self { inner, rows: inner.rows }
    }

    /// The first `rows` rows of the buffer.
    pub(crate) fn first(inner: &'a Inner, rows: u64) -> Self {
        Self { inner, rows: rows.min(inner.rows) }
    }

    fn column(&self, column: usize) -> Result<&crate::dataframe::ColumnData> {
        self.inner.columns.get(column).ok_or_else(|| Error::ColumnOutOfRange)
    }
}

impl RowSource for BufferSource<'_> {
    fn row_count(&self) -> u64 {
        self.rows
    }

    fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)> {
        let data = self.column(column)?;
        if row >= self.rows {
            return Err(Error::RowOutOfRange);
        }
        Ok((data.cells[row as usize], data.nulls.get(row as usize)))
    }

    fn with_entry(&self, cell: u64, mut f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let tail = self.inner.row_heap.get((cell - 1) as usize..).ok_or_else(|| Error::Corrupt("row heap offset"))?;
        f(tail)
    }

    fn range(&self, column: usize, lo: u64, hi: u64) -> Result<Vec<u32>> {
        let data = self.column(column)?;
        Ok((0..self.rows as usize).filter(|&r| !data.nulls.get(r) && (lo..=hi).contains(&data.cells[r])).map(|r| r as u32).collect())
    }
}

/// A query symbol of a phrase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum QSym {
    Word(u32),
    Char(char),
    /// A run of letters and digits that the tokenizer may have stored inline: it matches that inline run by its text,
    /// or the word of the heap if the run is one, or the words of the heap that the splitter cuts it into.
    Run {
        text: String,
        ordinal: Option<u32>,
        /// The run as the tokenizer stores it when it does not store it inline and the splitter cuts it into more
        /// than one word (a run of more than 64 characters): `Word`s and `Char`s. Empty if it is one word (`ordinal`)
        /// or if one of its words is not in the heap. `TokenizerOptions::may_store_inline` holds for more runs than
        /// are stored inline (a base64 run that does not decode), so both forms are looked for.
        cut: Vec<QSym>,
    },
}

/// Whether the stored symbols start with the phrase `syms`. A `QSym::Run` takes one stored symbol (the inline run, or
/// its one word) or the symbols of its `cut`; the first of those is never the whole run, so at most one way fits.
fn phrase_starts(symbols: &[Sym], syms: &[QSym], runs: &Runs) -> bool {
    let mut at = 0;
    let same = |have: Option<&Sym>, want: &QSym| match (have, want) {
        (Some(Sym::Word(a)), QSym::Word(b)) => a == b,
        (Some(Sym::Char(a)), QSym::Char(b)) => a == b,
        (Some(Sym::Word(a)), QSym::Run { ordinal, .. }) => Some(*a) == *ordinal,
        (Some(Sym::Run(n)), QSym::Run { text, .. }) => runs.text(*n) == text.as_bytes(),
        _ => false,
    };
    for want in syms {
        if same(symbols.get(at), want) {
            at += 1;
        } else if let QSym::Run { cut, .. } = want
            && !cut.is_empty()
            && cut.iter().enumerate().all(|(i, part)| same(symbols.get(at + i), part))
        {
            at += cut.len();
        } else {
            return false;
        }
    }
    true
}

#[derive(Debug)]
pub(crate) enum Target {
    Cell(u64),
    Text { text: String, hash: u64 },
    Null,
}

/// A query with its words resolved against the store.
#[derive(Debug)]
pub(crate) enum Prepared {
    /// Can never match.
    Nothing,
    WordMulti {
        column: usize,
        ordinal: Option<u32>,
        fold_hash: u64,
        folded: String,
        ci: bool,
        /// Case-insensitive, and some single character folds to `folded` too (`ß` to `ss`): such a character is a
        /// character symbol, not a word, so the fold index does not list its rows and the rows are scanned.
        char_fold: bool,
        /// The word, as given.
        word: String,
        /// The tokenizer may have stored the word inline (`TokenizerOptions::may_store_inline`): such a run is in no
        /// index, so the rows are scanned.
        inline: bool,
    },
    WordSingle {
        column: usize,
        c: char,
        folded: String,
        ci: bool,
    },
    Phrase {
        column: usize,
        syms: Vec<QSym>,
        ordinals: Vec<u32>,
    },
    Equals {
        column: usize,
        target: Target,
    },
    Range {
        column: usize,
        lo: u64,
        hi: u64,
    },
}

fn splitter_for(schema: &Schema, column: usize) -> ColumnSplitter {
    ColumnSplitter::new(schema.columns()[column].flags.json_escapes)
}

fn string_column(schema: &Schema, column: usize) -> Result<()> {
    let col = schema.columns().get(column).ok_or_else(|| Error::ColumnOutOfRange)?;
    if col.ty != ColumnType::String {
        return Err(Error::TypeMismatch { column: col.name.clone() });
    }
    Ok(())
}

/// The cell value of a filter value; text is parsed with the column's text format for date/time columns.
fn encode_bound(col: &crate::schema::Column, ty: ColumnType, value: &OwnedValue) -> Result<u64> {
    let parsed;
    let value = match value {
        OwnedValue::Str(text) if ty.is_temporal() => {
            parsed = crate::datetime::parse(ty, &col.text_format, text).map_err(|e| match e {
                Error::DateParse { reason, .. } => Error::DateParse { column: col.name.clone(), reason },
                other => other,
            })?;
            &parsed
        }
        other => other,
    };
    cell::encode(ty, &col.name, &value.as_value())?.ok_or_else(|| Error::TypeMismatch { column: col.name.clone() })
}

/// Whether a single character's full case fold is `folded` (`ß` and `ẞ` to "ss", `ﬁ` to "fi"). Only a fold of more
/// than one character can be one of another length than its character; Unicode's (the `F` entries of
/// `CaseFolding.txt`) all come from characters between U+00DF and U+FB17, so those are the ones collected, once.
fn char_folds_to(folded: &str) -> bool {
    static LONG_FOLDS: std::sync::OnceLock<std::collections::HashSet<String>> = std::sync::OnceLock::new();
    if folded.chars().nth(1).is_none() {
        return false;
    }
    LONG_FOLDS
        .get_or_init(|| {
            (0xDFu32..=0xFB17)
                .filter_map(char::from_u32)
                .map(|c| caseless::default_case_fold_str(c.encode_utf8(&mut [0; 4])))
                .filter(|fold| fold.chars().nth(1).is_some())
                .collect()
        })
        .contains(folded)
}

/// The words of a phrase, as `tokenizer` would store `text` (`Tokenizer::encode_with`): a run of letters and digits
/// that it may store inline is one word, whole; the others are cut by the splitter. A run of the heap is cut into
/// words of at most 64 characters, an inline one is not.
fn phrase_words<'a>(splitter: &ColumnSplitter, tokenizer: &TokenizerOptions, text: &'a str) -> Vec<(&'a str, bool)> {
    let (mut out, mut pos) = (Vec::new(), 0);
    while pos < text.len() {
        let rest = &text[pos..];
        if rest.chars().next().is_some_and(char::is_alphanumeric) {
            let end = pos + rest.find(|c: char| !c.is_alphanumeric()).unwrap_or(rest.len());
            if tokenizer.may_store_inline(&text[pos..end]) {
                out.push((&text[pos..end], true));
                pos = end;
                continue;
            }
            while pos < end {
                let n = splitter.word_len(&text[pos..end]);
                out.push((&text[pos..pos + n], false));
                pos += n;
            }
        } else {
            let n = splitter.word_len(rest);
            out.push((&rest[..n], false));
            pos += n;
        }
    }
    out
}

/// Resolves the words and values of `query`. Fails on bad columns, types and bounds. `tokenizer` are the options of
/// the store, which say what words it may have stored inline.
pub(crate) fn prepare(query: &Query, schema: &Schema, words: &Words, tokenizer: &TokenizerOptions) -> Result<Vec<Prepared>> {
    let mut out = Vec::new();
    for filter in &query.filters {
        out.push(match filter {
            Filter::Word { column, word, case_insensitive } => {
                string_column(schema, *column)?;
                let (column, ci) = (*column, *case_insensitive);
                let mut chars = word.chars();
                match (chars.next(), chars.next()) {
                    (None, _) => return Err(Error::InvalidQuery("empty word")),
                    (Some(c), None) => Prepared::WordSingle { column, c, folded: caseless::default_case_fold_str(word), ci },
                    _ => {
                        let ordinal = words.lookup(word);
                        let folded = caseless::default_case_fold_str(word);
                        let inline = if ci { tokenizer.may_store_inline_folded(&folded) } else { tokenizer.may_store_inline(word) };
                        if ordinal.is_none() && !ci && !inline {
                            Prepared::Nothing
                        } else {
                            Prepared::WordMulti {
                                column,
                                ordinal,
                                fold_hash: fold_hash(word),
                                char_fold: ci && char_folds_to(&folded),
                                folded,
                                ci,
                                word: word.clone(),
                                inline,
                            }
                        }
                    }
                }
            }
            Filter::Phrase { column, text } => {
                string_column(schema, *column)?;
                if text.is_empty() {
                    return Err(Error::InvalidQuery("empty phrase"));
                }
                let mut syms = Vec::new();
                let mut missing = false;
                for (w, inline) in phrase_words(&splitter_for(schema, *column), tokenizer, text) {
                    let mut chars = w.chars();
                    match (chars.next(), chars.next()) {
                        (Some(c), None) => syms.push(QSym::Char(c)),
                        _ if inline => {
                            // the same run when the tokenizer did not store it inline: the words of the splitter
                            let splitter = splitter_for(schema, *column);
                            let (mut cut, mut rest) = (Vec::new(), w);
                            while !rest.is_empty() {
                                let (part, after) = rest.split_at(splitter.word_len(rest));
                                let mut chars = part.chars();
                                match (chars.next(), chars.next(), words.lookup(part)) {
                                    (Some(c), None, _) => cut.push(QSym::Char(c)),
                                    (_, _, Some(ordinal)) => cut.push(QSym::Word(ordinal)),
                                    _ => {
                                        cut.clear();
                                        break;
                                    }
                                }
                                rest = after;
                            }
                            if cut.len() < 2 {
                                cut.clear(); // one word: `ordinal` is it
                            }
                            syms.push(QSym::Run { text: w.to_owned(), ordinal: words.lookup(w), cut });
                        }
                        _ => match words.lookup(w) {
                            Some(o) => syms.push(QSym::Word(o)),
                            None => missing = true,
                        },
                    }
                }
                if missing {
                    Prepared::Nothing
                } else {
                    let ordinals = syms.iter().filter_map(|s| if let QSym::Word(o) = s { Some(*o) } else { None }).collect();
                    Prepared::Phrase { column: *column, syms, ordinals }
                }
            }
            Filter::Equals { column, value } => {
                let col = schema.columns().get(*column).ok_or_else(|| Error::ColumnOutOfRange)?;
                let target = match (col.ty, value) {
                    (_, OwnedValue::Null) => Target::Null,
                    (ColumnType::String, OwnedValue::Str(text)) => Target::Text { hash: xxh3(text.as_bytes(), 0), text: text.clone() },
                    (ColumnType::String | ColumnType::Blob, _) => return Err(Error::TypeMismatch { column: col.name.clone() }),
                    (ty, v) => Target::Cell(encode_bound(col, ty, v)?),
                };
                Prepared::Equals { column: *column, target }
            }
            Filter::Range { column, min, max } => {
                let col = schema.columns().get(*column).ok_or_else(|| Error::ColumnOutOfRange)?;
                if col.ty.is_variable() {
                    return Err(Error::TypeMismatch { column: col.name.clone() });
                }
                let bound = |v: &Option<OwnedValue>, default: u64| match v {
                    None => Ok(default),
                    Some(v) => encode_bound(col, col.ty, v),
                };
                let (mut lo, mut hi) = (bound(min, 0)?, bound(max, u64::MAX)?);
                if col.ty == ColumnType::TimestampTz {
                    // A cell is the instant, then the offset in its low 16 bits (`cell::from_tz`). A range is by instant:
                    // every offset of the instants at its ends is inside, whatever offset the bounds were given in.
                    lo &= !0xffff;
                    hi |= 0xffff;
                }
                Prepared::Range { column: *column, lo, hi }
            }
        });
    }
    Ok(out)
}

/// Intersection of two ascending lists.
fn intersect(a: &[u32], b: &[u32]) -> Vec<u32> {
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out
}

/// A `Range` filter is checked row by row, not turned into a list, when the shortest list an index gave has at most
/// `rows / RANGE_CHECK_DIVISOR` rows. Any value gives the same results.
const RANGE_CHECK_DIVISOR: u64 = 16;
/// Most verdicts a scan filter remembers for the cells of one source. Any value gives the same results.
const VERDICT_ENTRIES: usize = 1 << 16;
/// After this many lookups a scan filter gives its memo up unless at least one lookup in `VERDICT_MIN_HIT_DIVISOR`
/// was a hit: a column of distinct strings would only pay for it. Any values give the same results.
const VERDICT_TRIAL: u32 = 1024;
const VERDICT_MIN_HIT_DIVISOR: u32 = 8;

/// What one evaluation reuses from row to row, so that a row allocates nothing. One per call of [`evaluate`].
#[derive(Default)]
struct Scratch {
    /// The symbols of the entry being looked at.
    symbols: Vec<Sym>,
    /// The text of its inline runs that a filter compares.
    runs: Runs,
    /// The decoded text of the entry being looked at (`Equals` on text).
    text: Vec<u8>,
}

/// A hasher for keys that are `u64` already: the key is the hash. Its users mix their keys themselves (see
/// [`Verdicts::key`]), so hashing them again would be work for nothing.
#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write_u64(&mut self, key: u64) {
        self.0 = key;
    }

    /// Only `u64` keys are used; this keeps the hasher correct (if slower) for anything else.
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3);
        }
    }
}

/// A map from `u64` to `V` that uses the key as its hash (DESIGN.md decision 174). It had its own type in
/// `adaptif-gatotkaca-utils` until 0.18, which removed it in 0.19.
type FastU64Map<V> = HashMap<u64, V, BuildHasherDefault<KeyHasher>>;

/// What a scan filter has decided for the cells of one source. The cell of a string is the place of its entry, so two
/// rows with the same cell have the same entry and the same verdict; whole-string dedup makes that common (a level,
/// a host, a repeated message).
#[derive(Default)]
struct Verdicts {
    /// By cell, mixed (see [`Verdicts::key`]): whether the entry satisfies the filter.
    known: FastU64Map<bool>,
    /// Lookups and hits of the trial (the first `VERDICT_TRIAL` lookups).
    lookups: u32,
    hits: u32,
    /// The trial ended with too few hits: the filter looks at every entry from here on.
    off: bool,
    /// A case-insensitive filter: whether the fold of a word (key: its ordinal) or of a single character (key:
    /// `1 << 32 | code point`) equals the fold of the filter's word. Words repeat from row to row, so each is folded
    /// once, not once per row. At most `VERDICT_ENTRIES` entries; it stays when the memo of the cells is given up.
    folds: FastU64Map<bool>,
}

impl Verdicts {
    /// The key of a cell. The map uses the key as its hash, and cells are small numbers that would all fall into the
    /// same groups of it: multiplying by an odd constant spreads them and keeps distinct cells distinct.
    fn key(cell: u64) -> u64 {
        cell.wrapping_mul(0x9E37_79B9_7F4A_7C15)
    }

    /// What is known for `cell`, counting the lookup while the trial runs.
    fn get(&mut self, cell: u64) -> Option<bool> {
        let known = self.known.get(&Self::key(cell)).copied();
        if self.lookups < VERDICT_TRIAL {
            self.lookups += 1;
            self.hits += u32::from(known.is_some());
            if self.lookups == VERDICT_TRIAL && self.hits < VERDICT_TRIAL / VERDICT_MIN_HIT_DIVISOR {
                self.off = true;
                self.known = FastU64Map::default();
            }
        }
        known
    }

    /// Whether the text that `key` stands for folds to `folded`; `text` gives it when it is not known yet (`None`: the
    /// store has no such word, which matches nothing).
    fn fold_equals<T: AsRef<str>>(&mut self, key: u64, folded: &str, text: impl FnOnce() -> Option<T>) -> bool {
        if let Some(&known) = self.folds.get(&key) {
            return known;
        }
        let equal = text().is_some_and(|text| caseless::default_case_fold_str(text.as_ref()) == folded);
        if self.folds.len() < VERDICT_ENTRIES {
            self.folds.insert(key, equal);
        }
        equal
    }

    fn remember(&mut self, cell: u64, verdict: bool) {
        if !self.off && self.known.len() < VERDICT_ENTRIES {
            self.known.insert(Self::key(cell), verdict);
        }
    }
}

/// Whether `row` matches `filter`. A row whose entry the source skipped (see [`RowSource::skipped`]) does not match.
fn row_matches(
    src: &impl RowSource,
    words: &Words,
    filter: &Prepared,
    row: u64,
    scratch: &mut Scratch,
    verdicts: &mut Verdicts,
) -> Result<bool> {
    let column = match filter {
        Prepared::Nothing => return Ok(false),
        Prepared::Equals { column, target: Target::Null } => return Ok(src.cell(row, *column)?.1),
        Prepared::Equals { column, target: Target::Cell(c) } => {
            let (cell, null) = src.cell(row, *column)?;
            return Ok(!null && cell == *c);
        }
        Prepared::Range { column, lo, hi } => {
            let (cell, null) = src.cell(row, *column)?;
            return Ok(!null && cell >= *lo && cell <= *hi);
        }
        Prepared::WordMulti { column, .. }
        | Prepared::WordSingle { column, .. }
        | Prepared::Phrase { column, .. }
        | Prepared::Equals { column, target: Target::Text { .. } } => *column,
    };
    let (cell, null) = src.cell(row, column)?;
    if null {
        return Ok(false);
    }
    if verdicts.off {
        return decide(src, words, filter, cell, scratch, verdicts);
    }
    if let Some(known) = verdicts.get(cell) {
        return Ok(known);
    }
    let skipped = src.skipped();
    let verdict = decide(src, words, filter, cell, scratch, verdicts)?;
    // not for an entry the source could not look at: its `false` means "not decided"
    if src.skipped() == skipped {
        verdicts.remember(cell, verdict);
    }
    Ok(verdict)
}

/// Whether the string entry of `cell` satisfies `filter`, which is one of the filters that look at an entry: a word, a
/// single character, a phrase, or equality with a text. `false` if the source skipped the entry.
fn decide(
    src: &impl RowSource,
    words: &Words,
    filter: &Prepared,
    cell: u64,
    scratch: &mut Scratch,
    verdicts: &mut Verdicts,
) -> Result<bool> {
    if let Prepared::Equals { target: Target::Text { text, .. }, .. } = filter {
        let mut read = false;
        scratch.text.clear();
        src.with_entry(cell, |tail| {
            read = true;
            decode_with(words, tail, &mut scratch.text).map(|_| ())
        })?;
        return Ok(read && scratch.text == text.as_bytes());
    }
    let mut read = false;
    let max_run_len = run_len_limit(filter);
    src.with_entry(cell, |tail| {
        read = true;
        search_symbols_into(tail, &mut scratch.symbols, &mut scratch.runs, max_run_len)
    })?;
    if !read {
        return Ok(false);
    }
    let (symbols, runs) = (&scratch.symbols, &scratch.runs);
    Ok(match filter {
        Prepared::WordMulti { ordinal, folded, ci, char_fold, word, .. } => {
            let mut found = false;
            for s in symbols {
                found = match s {
                    Sym::Word(o) if !ci => Some(*o) == *ordinal,
                    Sym::Word(o) => verdicts.fold_equals(u64::from(*o), folded, || words.get(*o)),
                    // `ß` for "ss": a character whose fold is the word's
                    Sym::Char(x) if *char_fold => verdicts.fold_equals(1 << 32 | u64::from(*x), folded, || Some(x.to_string())),
                    // a run is kept only for a filter that may find one (`run_len_limit`)
                    Sym::Run(n) if !ci => runs.text(*n) == word.as_bytes(),
                    Sym::Run(n) => {
                        caseless::default_case_fold_str(crate::utf8::str_of(runs.text(*n), "inline run is not UTF-8")?) == *folded
                    }
                    _ => false,
                };
                if found {
                    break;
                }
            }
            found
        }
        Prepared::WordSingle { c, folded, ci, .. } => {
            // "ss" for `ß`: a word whose fold is the character's, possible only when that fold is longer than one
            let long_fold = *ci && folded.chars().nth(1).is_some();
            symbols.iter().any(|s| match s {
                // the same character has the same fold, so it needs none
                Sym::Char(x) if !ci || x == c => x == c,
                Sym::Char(x) => verdicts.fold_equals(1 << 32 | u64::from(*x), folded, || Some(x.to_string())),
                Sym::Word(o) if long_fold => verdicts.fold_equals(u64::from(*o), folded, || words.get(*o)),
                _ => false,
            })
        }
        Prepared::Phrase { syms, .. } => (0..symbols.len()).any(|start| phrase_starts(&symbols[start..], syms, runs)),
        // the filters that look at no entry were answered by the caller
        Prepared::Nothing | Prepared::Equals { .. } | Prepared::Range { .. } => false,
    })
}

/// The longest inline run whose text `filter` compares, in bytes: 0 unless it may find a word stored inline. A case
/// fold changes the length of a text by at most a factor of 3 (`K`, the Kelvin sign, is 3 bytes and folds to `k`).
fn run_len_limit(filter: &Prepared) -> usize {
    match filter {
        Prepared::WordMulti { inline: true, ci: false, word, .. } => word.len(),
        Prepared::WordMulti { inline: true, ci: true, folded, .. } => folded.len().saturating_mul(3),
        Prepared::Phrase { syms, .. } => {
            syms.iter().map(|s| if let QSym::Run { text, .. } = s { text.len() } else { 0 }).max().unwrap_or(0)
        }
        _ => 0,
    }
}

/// The ascending row numbers of `src` that match every filter. `index` is the index of these rows, if there is one;
/// `text_match` says whether the rows of its hashed posting lists are checked.
pub(crate) fn evaluate(
    src: &impl RowSource,
    index: Option<&SegmentIndex>,
    words: &Words,
    filters: &[Prepared],
    text_match: TextMatch,
) -> Result<Vec<u32>> {
    let check_hashed = text_match == TextMatch::HashAndBytes;
    let mut exact: Vec<Vec<u32>> = Vec::new();
    let mut scans: Vec<&Prepared> = Vec::new();
    let mut ranges: Vec<(usize, u64, u64)> = Vec::new();
    let usable = |column: usize, kind: u8| index.filter(|i| i.has(column, kind));
    // A posting list is ascending (checked by `postings`), so its last row bounds it: a damaged index must not name a
    // row of the next segment, or one past the end.
    let in_range = |list: Option<Vec<u32>>| -> Result<Vec<u32>> {
        let list = list.unwrap_or_default();
        match list.last() {
            Some(&last) if u64::from(last) >= src.row_count() => Err(Error::Corrupt("posting list row")),
            _ => Ok(list),
        }
    };
    // Before anything is read: a filter that nothing can match, and a range that the source knows it does not hold
    // (a segment by the smallest and largest cell of its blocks). A query for one hour then costs nothing in the
    // segments of the other hours.
    for filter in filters {
        match filter {
            Prepared::Nothing => return Ok(Vec::new()),
            Prepared::Range { column, lo, hi } if !src.may_match_range(*column, *lo, *hi) => return Ok(Vec::new()),
            _ => {}
        }
    }
    for filter in filters {
        match filter {
            Prepared::Nothing => return Ok(Vec::new()),
            // a fold that a single character has too, or a word stored inline: its rows are not all in an index
            Prepared::WordMulti { char_fold: true, .. } | Prepared::WordMulti { inline: true, .. } => scans.push(filter),
            Prepared::WordMulti { column, ordinal, fold_hash, ci, .. } => {
                let list = if *ci {
                    usable(*column, KIND_FOLD).map(|i| i.postings(*column, KIND_FOLD, *fold_hash))
                } else {
                    usable(*column, KIND_WORD).map(|i| i.postings(*column, KIND_WORD, u64::from(ordinal.unwrap_or(u32::MAX))))
                };
                match list {
                    Some(postings) => {
                        exact.push(in_range(postings?)?);
                        // a fold hash may be shared by another fold; an ordinal is exact
                        if *ci && check_hashed {
                            scans.push(filter);
                        }
                    }
                    None => scans.push(filter),
                }
            }
            Prepared::WordSingle { .. } => scans.push(filter),
            Prepared::Phrase { column, ordinals, .. } => {
                if let Some(i) = usable(*column, KIND_WORD) {
                    for o in ordinals {
                        exact.push(in_range(i.postings(*column, KIND_WORD, u64::from(*o))?)?);
                    }
                }
                scans.push(filter); // the phrase itself is always verified against the symbols
            }
            Prepared::Equals { column, target } => {
                let key = match target {
                    Target::Cell(c) => Some(*c),
                    Target::Text { hash, .. } => Some(*hash),
                    Target::Null => None,
                };
                match (usable(*column, KIND_EQUAL), key) {
                    (Some(i), Some(key)) => {
                        exact.push(in_range(i.postings(*column, KIND_EQUAL, key)?)?);
                        // a text is keyed by its hash, which another text may share; a cell is exact
                        if matches!(target, Target::Text { .. }) && check_hashed {
                            scans.push(filter);
                        }
                    }
                    _ => scans.push(filter),
                }
            }
            Prepared::Range { column, lo, hi } => ranges.push((*column, *lo, *hi)),
        }
        // a list with no row: no row matches, and the lists of the other filters need not be read
        if exact.last().is_some_and(Vec::is_empty) {
            return Ok(Vec::new());
        }
    }
    // A range is a list of its own (every block of the column that may hold it is decoded) unless an index already
    // left few rows: then it is cheaper to look at the cell of each of them, and the result is the same rows.
    let shortest = exact.iter().map(Vec::len).min();
    let check_ranges = shortest.is_some_and(|rows| rows as u64 * RANGE_CHECK_DIVISOR <= src.row_count());
    if !check_ranges {
        for &(column, lo, hi) in &ranges {
            exact.push(src.range(column, lo, hi)?);
            if exact.last().is_some_and(Vec::is_empty) {
                return Ok(Vec::new());
            }
        }
    }
    exact.sort_by_key(Vec::len);
    let mut candidates: Vec<u32> = match exact.split_first() {
        None => (0..src.row_count() as u32).collect(),
        Some((first, rest)) => rest.iter().fold(first.clone(), |acc, list| intersect(&acc, list)),
    };
    if check_ranges {
        for &(column, lo, hi) in &ranges {
            let mut kept = Vec::with_capacity(candidates.len());
            for row in candidates {
                let (cell, null) = src.cell(u64::from(row), column)?;
                if !null && cell >= lo && cell <= hi {
                    kept.push(row);
                }
            }
            candidates = kept;
        }
    }
    if !scans.is_empty() {
        let mut scratch = Scratch::default();
        let mut verdicts: Vec<Verdicts> = scans.iter().map(|_| Verdicts::default()).collect();
        let mut kept = Vec::with_capacity(candidates.len());
        for row in candidates {
            let mut all = true;
            for (filter, verdicts) in scans.iter().zip(&mut verdicts) {
                let skipped = src.skipped();
                // A row that could not be looked at is not decided: its other filters are looked at too, so that one
                // evaluation finds everything the source is missing for the row.
                if !row_matches(src, words, filter, u64::from(row), &mut scratch, verdicts)? && src.skipped() == skipped {
                    all = false;
                    break;
                }
            }
            if all {
                kept.push(row);
            }
        }
        candidates = kept;
    }
    Ok(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intersection() {
        assert_eq!(intersect(&[1, 3, 5, 7], &[3, 4, 5, 8]), [3, 5]);
        assert!(intersect(&[], &[1]).is_empty());
    }

    use crate::dataframe::DataFrame;
    use crate::schema::Column;
    use std::cell::Cell;

    fn frame(rows: u64) -> (DataFrame, std::sync::Arc<Words>) {
        let schema = Schema::new(vec![
            Column::new("id", ColumnType::U64),
            Column::new("level", ColumnType::String),
            Column::new("msg", ColumnType::String),
        ])
        .unwrap();
        let words = Words::new(1 << 24);
        let frame = DataFrame::new(schema, words.clone());
        for id in 0..rows {
            // levels repeat (one entry each, by dedup); messages are distinct except every 10th, which is fixed
            let level = ["INFO", "warn", "Error"][(id % 3) as usize];
            let msg = match id {
                _ if id % 10 == 0 => "disk is full: retry later".to_owned(),
                _ if id % 100 == 3 => format!("request {id} had a timeout after {} ms", id % 97),
                _ => format!("request {id} took {} ms: ok", id % 97),
            };
            let level = if id % 50 == 7 { Value::Null } else { Value::Str(level) };
            frame.push_row(&[Value::U64(id), level, Value::Str(&msg)]).unwrap();
        }
        (frame, words)
    }

    /// The rows of `frame` for which `keep` holds of the decoded row.
    fn filtered(frame: &DataFrame, keep: impl Fn(&[OwnedValue]) -> bool) -> Vec<u32> {
        (0..frame.len()).filter(|&row| keep(&frame.row(row).unwrap())).map(|row| row as u32).collect()
    }

    fn text(value: &OwnedValue) -> Option<&str> {
        if let OwnedValue::Str(text) = value { Some(text) } else { None }
    }

    #[test]
    fn scans_agree_with_a_filter_over_the_decoded_rows() {
        // more rows than the trial of a memo, so that both a memo that stays and one that gives up are used
        let (frame, words) = frame(u64::from(VERDICT_TRIAL) * 2 + 500);
        fn has_word(value: &OwnedValue, word: &str) -> bool {
            text(value).is_some_and(|t| t.split(|c: char| !c.is_alphanumeric()).any(|w| w == word))
        }
        fn has_word_ci(value: &OwnedValue, word: &str) -> bool {
            text(value).is_some_and(|t| t.split(|c: char| !c.is_alphanumeric()).any(|w| w.to_lowercase() == word.to_lowercase()))
        }
        type Check = fn(&[OwnedValue]) -> bool;
        let cases: Vec<(Query, Check)> = vec![
            (Query::new().equals(1, Value::Str("warn")), |r| text(&r[1]) == Some("warn")),
            (Query::new().equals(1, Value::Str("WARN")), |_| false),
            (Query::new().equals(1, Value::Null), |r| r[1] == OwnedValue::Null),
            (Query::new().word(1, "Error"), |r| has_word(&r[1], "Error")),
            (Query::new().word_ci(1, "ERROR"), |r| has_word_ci(&r[1], "error")),
            (Query::new().word_ci(2, "DISK"), |r| has_word_ci(&r[2], "disk")),
            (Query::new().word(2, "retry"), |r| has_word(&r[2], "retry")),
            (Query::new().word(2, ":"), |r| text(&r[2]).is_some_and(|t| t.contains(':'))),
            (Query::new().word_ci(2, "7"), |r| has_word(&r[2], "7")),
            (Query::new().phrase(2, "is full"), |r| text(&r[2]).is_some_and(|t| t.contains("is full"))),
            (Query::new().phrase(2, "took 5 ms"), |r| text(&r[2]).is_some_and(|t| t.contains("took 5 ms"))),
            (Query::new().equals(1, Value::Str("INFO")).word(2, "retry").range(0, Some(Value::U64(100)), Some(Value::U64(5000))), |r| {
                text(&r[1]) == Some("INFO") && has_word(&r[2], "retry") && matches!(r[0], OwnedValue::U64(100..=5000))
            }),
        ];
        for (query, keep) in &cases {
            let prepared = prepare(query, frame.schema(), &words, &TokenizerOptions::default()).unwrap();
            let found =
                frame.with_inner(|inner| evaluate(&BufferSource::all(inner), None, &words, &prepared, TextMatch::default())).unwrap();
            assert_eq!(found, filtered(&frame, keep), "{query:?}");
        }
    }

    #[test]
    fn a_memo_keeps_repeated_cells_and_gives_up_on_distinct_ones() {
        let mut repeated = Verdicts::default();
        for round in 0..u64::from(VERDICT_TRIAL) * 2 {
            let cell = round % 3 + 1;
            match repeated.get(cell) {
                Some(known) => assert_eq!(known, cell == 2),
                None => repeated.remember(cell, cell == 2),
            }
        }
        assert!(!repeated.off && repeated.known.len() == 3);

        let mut distinct = Verdicts::default();
        for cell in 1..=u64::from(VERDICT_TRIAL) {
            assert_eq!(distinct.get(cell), None);
            distinct.remember(cell, true);
        }
        assert!(distinct.off && distinct.known.is_empty(), "no hit in the trial: the memo is off and holds nothing");
        distinct.remember(1, true);
        assert!(distinct.known.is_empty(), "a memo that is off takes nothing");

        let mut full = Verdicts::default();
        // cells that repeat often enough to pass the trial, and more distinct ones than the memo takes
        for cell in (0..VERDICT_ENTRIES as u64 * 2).flat_map(|cell| [cell, cell]) {
            if full.get(cell).is_none() {
                full.remember(cell, false);
            }
        }
        assert!(!full.off && full.known.len() == VERDICT_ENTRIES);
    }

    /// A source that does not have the entry of a cell the first time it is asked for it, as the segment of an
    /// asynchronous store whose row-heap block is not loaded.
    struct Skipping<'a> {
        rows: BufferSource<'a>,
        skipped: Cell<u64>,
        seen: std::cell::RefCell<std::collections::HashSet<u64>>,
    }

    impl RowSource for Skipping<'_> {
        fn row_count(&self) -> u64 {
            self.rows.row_count()
        }

        fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)> {
            self.rows.cell(row, column)
        }

        fn with_entry(&self, cell: u64, f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
            if self.seen.borrow_mut().insert(cell) {
                self.skipped.set(self.skipped.get() + 1);
                return Ok(());
            }
            self.rows.with_entry(cell, f)
        }

        fn range(&self, column: usize, lo: u64, hi: u64) -> Result<Vec<u32>> {
            self.rows.range(column, lo, hi)
        }

        fn skipped(&self) -> u64 {
            self.skipped.get()
        }
    }

    #[test]
    fn a_verdict_is_not_remembered_for_a_skipped_entry() {
        let (frame, words) = frame(60);
        let prepared = prepare(&Query::new().equals(1, Value::Str("warn")), frame.schema(), &words, &TokenizerOptions::default()).unwrap();
        frame
            .with_inner(|inner| {
                let source = Skipping { rows: BufferSource::all(inner), skipped: Cell::new(0), seen: Default::default() };
                // the first row of each level is skipped and kept as "not decided"; the later ones are decided by their entry
                let found = evaluate(&source, None, &words, &prepared, TextMatch::default())?;
                let expected: Vec<u32> = (0..60).filter(|id| id % 3 == 1 || [0, 2].contains(id)).filter(|id| id % 50 != 7).collect();
                assert_eq!(found, expected);
                assert_eq!(source.skipped(), 3);
                Result::<()>::Ok(())
            })
            .unwrap();
    }

    /// A source that counts what is asked of it.
    struct Counting<'a> {
        rows: BufferSource<'a>,
        cells: Cell<u64>,
        ranges: Cell<u64>,
        may_match: bool,
    }

    impl RowSource for Counting<'_> {
        fn row_count(&self) -> u64 {
            self.rows.row_count()
        }

        fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)> {
            self.cells.set(self.cells.get() + 1);
            self.rows.cell(row, column)
        }

        fn with_entry(&self, cell: u64, f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
            self.rows.with_entry(cell, f)
        }

        fn range(&self, column: usize, lo: u64, hi: u64) -> Result<Vec<u32>> {
            self.ranges.set(self.ranges.get() + 1);
            self.rows.range(column, lo, hi)
        }

        fn may_match_range(&self, _: usize, _: u64, _: u64) -> bool {
            self.may_match
        }
    }

    /// A collision of the hashes the text indexes are keyed by, simulated: the filter asks for one text with the hash
    /// of another, so the index's list holds rows of the other text. `Hash` returns them; `HashAndBytes` compares the
    /// text and returns none. Without a collision both give the same rows.
    #[test]
    fn hashed_lists_are_checked_byte_for_byte_unless_hash_only() {
        let (frame, words) = frame(1000);
        let schema = Schema::new(vec![
            Column::new("id", ColumnType::U64),
            Column::new("level", ColumnType::String).index_equality(),
            Column::new("msg", ColumnType::String).index_words().case_insensitive(),
        ])
        .unwrap();
        let index = frame.with_inner(|inner| crate::index::build_index(&BufferSource::all(inner), &schema, &words)).unwrap();
        let index = SegmentIndex::from_vec(index).unwrap();
        let run = |prepared: &[Prepared], text_match| {
            frame.with_inner(|inner| evaluate(&BufferSource::all(inner), Some(&index), &words, prepared, text_match)).unwrap()
        };
        let warn_rows = filtered(&frame, |r| text(&r[1]) == Some("warn"));
        let timeout_rows = filtered(&frame, |r| text(&r[2]).is_some_and(|t| t.contains("timeout")));
        assert!(!warn_rows.is_empty() && !timeout_rows.is_empty());

        // "INFO" with the hash of "warn"
        let equals = [Prepared::Equals { column: 1, target: Target::Text { text: "INFO".into(), hash: xxh3(b"warn", 0) } }];
        assert_eq!(run(&equals, TextMatch::Hash), warn_rows, "hash only: the rows of the other text");
        assert!(run(&equals, TextMatch::HashAndBytes).is_empty(), "checked: none of them is INFO");
        // "disk", case-insensitive, with the fold hash of "timeout"
        let word = [Prepared::WordMulti {
            column: 2,
            ordinal: words.lookup("disk"),
            fold_hash: fold_hash("timeout"),
            folded: "disk".into(),
            ci: true,
            char_fold: false,
            word: "disk".into(),
            inline: false,
        }];
        assert_eq!(run(&word, TextMatch::Hash), timeout_rows);
        assert!(run(&word, TextMatch::HashAndBytes).is_empty());

        for query in [Query::new().equals(1, Value::Str("warn")), Query::new().word_ci(2, "TIMEOUT"), Query::new().word_ci(2, "absent")] {
            let prepared = prepare(&query, &schema, &words, &TokenizerOptions::default()).unwrap();
            let (hash, bytes) = (run(&prepared, TextMatch::Hash), run(&prepared, TextMatch::HashAndBytes));
            assert_eq!(hash, bytes, "{query:?}");
            assert_eq!(
                bytes,
                frame.with_inner(|inner| evaluate(&BufferSource::all(inner), None, &words, &prepared, TextMatch::Hash)).unwrap()
            );
        }
    }

    #[test]
    fn a_short_list_checks_the_range_row_by_row_and_a_range_nothing_holds_reads_nothing() {
        let (frame, words) = frame(4000);
        // an index of the rows, so that the word filters give lists
        let schema = Schema::new(vec![
            Column::new("id", ColumnType::U64),
            Column::new("level", ColumnType::String).index_equality(),
            Column::new("msg", ColumnType::String).index_words(),
        ])
        .unwrap();
        let index = frame.with_inner(|inner| crate::index::build_index(&BufferSource::all(inner), &schema, &words)).unwrap();
        let index = SegmentIndex::from_vec(index).unwrap();
        let run = |query: &Query, may_match: bool| {
            let prepared = prepare(query, &schema, &words, &TokenizerOptions::default()).unwrap();
            frame.with_inner(|inner| {
                let source = Counting { rows: BufferSource::all(inner), cells: Cell::new(0), ranges: Cell::new(0), may_match };
                let found = evaluate(&source, Some(&index), &words, &prepared, TextMatch::default()).unwrap();
                (found, source.cells.get(), source.ranges.get())
            })
        };
        let range = |query: Query| query.range(0, Some(Value::U64(100)), Some(Value::U64(3000)));
        // one row in a hundred holds the word
        let rare = range(Query::new().word(2, "timeout"));
        let expected: Vec<u32> = (100..=3000).filter(|id| id % 100 == 3).collect();
        let (found, cells, ranges) = run(&rare, true);
        assert_eq!((found, ranges), (expected.clone(), 0), "the range was checked on the rows the index left");
        assert!(cells > 0);
        // a filter that leaves most rows: the range is a list
        let common = range(Query::new().word(2, "ms"));
        let (found, _, ranges) = run(&common, true);
        assert_eq!(ranges, 1);
        assert_eq!(found, (100..=3000).filter(|id| id % 10 != 0).collect::<Vec<u32>>());
        assert_eq!(cells, 40, "one cell for each of the 40 rows the index left");
        // a range alone is a list, as before
        assert_eq!(run(&range(Query::new()), true).2, 1);
        // a range the source says it does not hold: nothing is asked of it
        assert_eq!(run(&rare, false), (Vec::new(), 0, 0));
    }

    #[test]
    fn query_builder() {
        let q = Query::new().word(1, "a").word_ci(1, "b").phrase(2, "c d").equals(0, Value::I64(1)).range(0, Some(Value::I64(1)), None);
        assert_eq!(q.filters.len(), 5);
        assert_eq!(q.filters[4], Filter::Range { column: 0, min: Some(OwnedValue::I64(1)), max: None });
    }
}
