//! Search indexes (DESIGN.md 6.5): per-segment term indexes and the folder's sorted word table.
//!
//! A segment index file holds, for every indexed column, up to three **term indexes**, each a sorted directory
//! `key -> posting list` plus the posting lists (ascending row numbers within the segment, delta-varint encoded):
//!
//! | kind | key | built for |
//! |------|-----|-----------|
//! | word | word ordinal | `String` columns with `index_words` |
//! | fold | xxh3 of the case-folded word | `String` columns with `case_insensitive` |
//! | equal | the cell value (strings: xxh3 of the text) | columns with `index_equality` |
//!
//! ```text
//! "LSQIDX01" | u32 term index count | table: per term index [u32 column, u8 kind, u64 directory offset, u32 entries,
//! u64 postings offset, u64 postings length] | directories (20-byte entries: u64 key, u64 postings offset, u32 count)
//! | posting lists | u64 xxh3 checksum of everything before it
//! ```
//! Files are read through [`FileBytes`] (memory-mapped), so a lookup touches only the pages it needs. The checksum is
//! only checked by [`SegmentIndex::verify`], not on every open, to keep opening lazy. This module builds the bytes of
//! the files and does not write them: the store does, through its file system (see [`crate::fs`]).
//!
//! Optionally the whole file is stored zstd-compressed (`"LSQIDXZ1" | u32 raw length | zstd bytes`), which is roughly
//! 2.7 times smaller; such a file is decompressed into memory when it is opened instead of being mapped.

use crate::codec::{Reader, Writer};
use crate::dictionary::xxh3;
use crate::error::{Error, Result};
use crate::filebytes::FileBytes;
use crate::query::RowSource;
use crate::schema::Schema;
use crate::tokenizer::{Symbol, decode_with, symbols};
use crate::types::ColumnType;
use crate::varint;
use crate::words::Words;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

pub(crate) const KIND_WORD: u8 = 0;
pub(crate) const KIND_FOLD: u8 = 1;
pub(crate) const KIND_EQUAL: u8 = 2;

const MAGIC: &[u8; 8] = b"LSQIDX01";
const MAGIC_COMPRESSED: &[u8; 8] = b"LSQIDXZ1";
const TABLE_ENTRY: usize = 4 + 1 + 8 + 4 + 8 + 8;
const DIR_ENTRY: usize = 8 + 8 + 4;

/// Hash of the case-folded word (full Unicode case folding).
pub(crate) fn fold_hash(word: &str) -> u64 {
    xxh3(caseless::default_case_fold_str(word).as_bytes(), 0)
}

/// Wraps a built index in the compressed file format.
pub(crate) fn compress_index(raw: &[u8], level: i32) -> Result<Vec<u8>> {
    let mut out = Vec::from(&MAGIC_COMPRESSED[..]);
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out.extend_from_slice(&crate::codec::Compressor::wide(level, raw.len())?.compress(raw)?);
    Ok(out)
}

/// What an index needs to know about one distinct string entry.
#[derive(Default)]
struct EntryInfo {
    ordinals: Vec<u32>,
    folds: Vec<u64>,
    text_hash: u64,
}

impl EntryInfo {
    /// What a column asks of the entry at `cell`: the ordinals of its words, their fold hashes, the hash of its text.
    fn of(src: &impl RowSource, cell: u64, want: Want, words: &Words, fold_of: &mut HashMap<u32, u64>) -> Result<Self> {
        let mut info = Self::default();
        src.with_entry(cell, |tail| {
            if want.words || want.fold {
                info.ordinals = symbols(tail)?.into_iter().filter_map(|s| if let Symbol::Word(o) = s { Some(o) } else { None }).collect();
                info.ordinals.sort_unstable();
                info.ordinals.dedup();
                info.ordinals.shrink_to_fit();
            }
            if want.fold {
                info.folds.reserve_exact(info.ordinals.len());
                for &ordinal in &info.ordinals {
                    let word = words.get(ordinal).ok_or_else(|| Error::Corrupt("unknown word ordinal"))?;
                    info.folds.push(*fold_of.entry(ordinal).or_insert_with(|| fold_hash(word)));
                }
                info.folds.sort_unstable();
                info.folds.dedup();
            }
            if want.equal {
                let mut text = Vec::new();
                decode_with(words, tail, &mut text)?;
                info.text_hash = xxh3(&text, 0);
            }
            Ok(())
        })?;
        Ok(info)
    }

    /// Bytes the entry takes in the memo of [`build_index`], with its place in the map.
    fn memo_bytes(&self) -> usize {
        size_of::<Self>() + 16 + 4 * self.ordinals.capacity() + 8 * self.folds.capacity()
    }
}

/// The term indexes a column gets.
#[derive(Clone, Copy)]
struct Want {
    words: bool,
    fold: bool,
    equal: bool,
}

impl Want {
    fn of(column: &crate::schema::Column) -> Self {
        let (flags, is_string) = (column.flags, column.ty == ColumnType::String);
        Self { words: flags.index_words && is_string, fold: flags.case_insensitive && is_string, equal: flags.index_equality }
    }

    fn tables(self) -> usize {
        usize::from(self.words) + usize::from(self.fold) + usize::from(self.equal)
    }
}

/// The most bytes of [`EntryInfo`] that [`build_index`] keeps for the entries of one column, so that an entry many
/// rows share is read once. Only an entry that more than one row has is kept ([`repeated_cells`]): a column of long
/// texts that differ keeps nothing, where it kept every text's word list, more than the index itself. Past the limit
/// an entry that is not kept is read again for each of its rows; the index is the same (DESIGN.md decision 215).
const MEMO_BYTES: usize = 8 << 20;

/// A posting list while it is built: the rows come in ascending order, and each is kept as the delta varint the file
/// holds, about a byte a row, not as a `u32` in a vector that doubles. A list of one row takes no allocation.
#[derive(Default)]
struct Postings {
    first: u32,
    last: u32,
    count: u32,
    /// The deltas of the rows after the first, as in the file.
    more: Vec<u8>,
}

impl Postings {
    fn push(&mut self, row: u32) {
        if self.count == 0 {
            self.first = row;
        } else {
            debug_assert!(row > self.last, "rows of a posting list ascend");
            varint::put(&mut self.more, u64::from(row - self.last));
        }
        self.last = row;
        self.count += 1;
    }

    /// Bytes of the list in the file.
    fn encoded_len(&self) -> usize {
        (64 - (u64::from(self.first) | 1).leading_zeros()).div_ceil(7) as usize + self.more.len()
    }

    fn write(&self, out: &mut Vec<u8>) {
        varint::put(out, u64::from(self.first));
        out.extend_from_slice(&self.more);
    }
}

type Lists = BTreeMap<u64, Postings>;

/// Appends one term index (its directory, then its posting lists) to the file `out` and its entry to `table`. The
/// lists are freed as they are written.
fn put_term(out: &mut Vec<u8>, table: &mut Writer, column: u32, kind: u8, lists: Lists) {
    let postings_len: usize = lists.values().map(Postings::encoded_len).sum();
    let directory_len = DIR_ENTRY * lists.len();
    // exactly what the term takes: the file is as large as everything else the build holds, so it does not double
    out.reserve_exact(directory_len + postings_len);
    let dir_offset = out.len() as u64;
    table.u32(column);
    table.u8(kind);
    table.u64(dir_offset);
    table.u32(lists.len() as u32);
    table.u64(dir_offset + directory_len as u64);
    table.u64(postings_len as u64);
    let mut at = 0u64;
    for (key, list) in &lists {
        out.extend_from_slice(&key.to_le_bytes());
        out.extend_from_slice(&at.to_le_bytes());
        out.extend_from_slice(&list.count.to_le_bytes());
        at += list.encoded_len() as u64;
    }
    for (_, list) in lists {
        list.write(out);
    }
}

/// The cells of `column` that more than one row has, ascending: the entries worth keeping once read. Texts that
/// differ in every row give none.
fn repeated_cells(src: &impl RowSource, column: usize) -> Result<Vec<u64>> {
    let mut cells = Vec::with_capacity(src.row_count() as usize);
    for row in 0..src.row_count() {
        let (cell, null) = src.cell(row, column)?;
        if !null {
            cells.push(cell);
        }
    }
    cells.sort_unstable();
    let mut repeated: Vec<u64> = cells.windows(2).filter(|pair| pair[0] == pair[1]).map(|pair| pair[0]).collect();
    repeated.dedup();
    Ok(repeated)
}

/// Builds the index file of a segment from its rows, wherever they are (the buffer they are written from, or a written segment).
///
/// What it holds besides the file it returns is one column's lists at a time, as the bytes the file takes, 8 bytes a
/// row to find the entries that repeat, and at most [`MEMO_BYTES`] of those (DESIGN.md decision 215): a commit of rows with long texts took six times the index
/// in vectors of row numbers and of every text's words.
pub(crate) fn build_index(src: &impl RowSource, schema: &Schema, words: &Words) -> Result<Vec<u8>> {
    build_index_within(src, schema, words, MEMO_BYTES)
}

/// [`build_index`] with a memo of at most `memo_limit` bytes for each column.
fn build_index_within(src: &impl RowSource, schema: &Schema, words: &Words, memo_limit: usize) -> Result<Vec<u8>> {
    let terms: usize = schema.columns().iter().map(|column| Want::of(column).tables()).sum();
    let header_len = MAGIC.len() + 4 + TABLE_ENTRY * terms;
    // the header is filled in at the end, when the table is known
    let mut out = vec![0u8; header_len];
    let mut table = Writer::new();
    let mut fold_of: HashMap<u32, u64> = HashMap::new();
    for (c, column) in schema.columns().iter().enumerate() {
        let want = Want::of(column);
        if want.tables() == 0 {
            continue;
        }
        let is_string = column.ty == ColumnType::String;
        let (mut word_lists, mut fold_lists, mut equal_lists) = (Lists::new(), Lists::new(), Lists::new());
        let repeated = if is_string { repeated_cells(src, c)? } else { Vec::new() };
        let mut memo: HashMap<u64, EntryInfo> = HashMap::new();
        let mut memo_bytes = 0usize;
        // the entry of the row at hand, when the memo does not keep it
        let mut unkept = EntryInfo::default();
        for row in 0..src.row_count() as usize {
            let (cell, null) = src.cell(row as u64, c)?;
            if null {
                continue;
            }
            if !is_string {
                equal_lists.entry(cell).or_default().push(row as u32);
                continue;
            }
            let kept = memo.contains_key(&cell) || {
                let info = EntryInfo::of(src, cell, want, words, &mut fold_of)?;
                let size = info.memo_bytes();
                let fits = memo_bytes + size <= memo_limit && repeated.binary_search(&cell).is_ok();
                if fits {
                    memo_bytes += size;
                    memo.insert(cell, info);
                } else {
                    unkept = info;
                }
                fits
            };
            let info = if kept { &memo[&cell] } else { &unkept };
            if want.words {
                info.ordinals.iter().for_each(|&o| word_lists.entry(u64::from(o)).or_default().push(row as u32));
            }
            if want.fold {
                info.folds.iter().for_each(|&h| fold_lists.entry(h).or_default().push(row as u32));
            }
            if want.equal {
                equal_lists.entry(info.text_hash).or_default().push(row as u32);
            }
        }
        drop(memo);
        if want.words {
            put_term(&mut out, &mut table, c as u32, KIND_WORD, word_lists);
        }
        if want.fold {
            put_term(&mut out, &mut table, c as u32, KIND_FOLD, fold_lists);
        }
        if want.equal {
            put_term(&mut out, &mut table, c as u32, KIND_EQUAL, equal_lists);
        }
    }
    debug_assert_eq!(table.buf.len(), TABLE_ENTRY * terms);
    out[..MAGIC.len()].copy_from_slice(MAGIC);
    out[MAGIC.len()..MAGIC.len() + 4].copy_from_slice(&(terms as u32).to_le_bytes());
    out[MAGIC.len() + 4..header_len].copy_from_slice(&table.buf);
    out.reserve_exact(8);
    let checksum = xxh3(&out, 0);
    out.extend_from_slice(&checksum.to_le_bytes());
    Ok(out)
}

#[derive(Debug, Clone, Copy)]
struct Term {
    column: u32,
    kind: u8,
    dir_offset: usize,
    entries: usize,
    post_offset: usize,
    post_len: usize,
}

/// A segment's index file, opened for lookups.
pub(crate) struct SegmentIndex {
    bytes: FileBytes,
    terms: Vec<Term>,
}

impl SegmentIndex {
    /// Opens an index file and validates its structure (not its checksum).
    pub(crate) fn open(path: &Path) -> Result<Self> {
        Self::from_file(FileBytes::open(path)?)
    }

    /// Opens the index that is the `len` bytes at `offset` of the file at `path` (a part of `indexes.bin`).
    pub(crate) fn open_range(path: &Path, offset: u64, len: u64) -> Result<Self> {
        Self::from_file(FileBytes::open_range(path, offset, len)?)
    }

    /// An index from the bytes of its file, compressed or plain.
    fn from_file(bytes: FileBytes) -> Result<Self> {
        if bytes.starts_with(MAGIC_COMPRESSED) {
            let raw_len = bytes
                .get(8..12)
                .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")) as usize)
                .ok_or_else(|| Error::Corrupt("segment index file"))?;
            let raw = crate::codec::decompress_exact(
                &bytes[12..],
                raw_len as u64,
                crate::codec::MAX_INDEX_RAW_BYTES,
                "segment index does not decompress",
            )?;
            return Self::from_vec(raw);
        }
        Self::from_bytes(bytes)
    }

    /// An index held in memory (for rows that are not in a segment yet).
    pub(crate) fn from_vec(bytes: Vec<u8>) -> Result<Self> {
        Self::from_bytes(FileBytes::Owned(bytes))
    }

    fn from_bytes(bytes: FileBytes) -> Result<Self> {
        let corrupt = || Error::Corrupt("segment index file");
        if bytes.len() < MAGIC.len() + 4 + 8 || &bytes[..8] != MAGIC {
            return Err(corrupt());
        }
        let body_end = bytes.len() - 8;
        let mut r = Reader::new(&bytes[8..body_end]);
        let count = r.u32()? as usize;
        let mut terms = Vec::new();
        for _ in 0..count {
            let (column, kind) = (r.u32()?, r.u8()?);
            let to_usize = |v: u64| usize::try_from(v).map_err(|_| corrupt());
            let (dir_offset, entries) = (to_usize(r.u64()?)?, r.u32()? as usize);
            let (post_offset, post_len) = (to_usize(r.u64()?)?, to_usize(r.u64()?)?);
            let dir_end = dir_offset.checked_add(entries.checked_mul(DIR_ENTRY).ok_or_else(corrupt)?).ok_or_else(corrupt)?;
            if dir_end != post_offset || post_offset.checked_add(post_len).is_none_or(|end| end > body_end) || kind > KIND_EQUAL {
                return Err(corrupt());
            }
            terms.push(Term { column, kind, dir_offset, entries, post_offset, post_len });
        }
        Ok(Self { bytes, terms })
    }

    /// Bytes of memory the index holds itself: its length when it was read or decompressed into memory, 0 when the
    /// file is mapped (the page cache holds it).
    pub(crate) fn held_bytes(&self) -> usize {
        match &self.bytes {
            #[cfg(feature = "mmap")]
            FileBytes::Mapped(_) => 0,
            FileBytes::Owned(bytes) => bytes.len(),
        }
    }

    /// Checks the whole-file checksum (reads every page of the file).
    pub(crate) fn verify(&self) -> Result<()> {
        let (body, tail) = self.bytes.split_at(self.bytes.len() - 8);
        if u64::from_le_bytes(tail.try_into().expect("8 bytes")) != xxh3(body, 0) {
            return Err(Error::Corrupt("segment index checksum"));
        }
        Ok(())
    }

    fn term(&self, column: usize, kind: u8) -> Option<&Term> {
        self.terms.iter().find(|t| t.column as usize == column && t.kind == kind)
    }

    /// Whether the index has a term index of this kind for the column.
    pub(crate) fn has(&self, column: usize, kind: u8) -> bool {
        self.term(column, kind).is_some()
    }

    /// The ascending row numbers stored under `key`; `None` if the key is absent or the column has no such index.
    pub(crate) fn postings(&self, column: usize, kind: u8, key: u64) -> Result<Option<Vec<u32>>> {
        let Some(term) = self.term(column, kind) else { return Ok(None) };
        let entry = |i: usize| &self.bytes[term.dir_offset + i * DIR_ENTRY..term.dir_offset + (i + 1) * DIR_ENTRY];
        let key_at = |i: usize| u64::from_le_bytes(entry(i)[..8].try_into().expect("8 bytes"));
        let (mut lo, mut hi) = (0, term.entries);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if key_at(mid) < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo == term.entries || key_at(lo) != key {
            return Ok(None);
        }
        let mut r = Reader::new(entry(lo));
        let (_, offset, count) = (r.u64()?, usize::try_from(r.u64()?).map_err(|_| Error::Corrupt("posting list"))?, r.u32()? as usize);
        let section = &self.bytes[term.post_offset..term.post_offset + term.post_len];
        // The lists are appended one after the other in key order, so a list ends where the next one starts (the last, at the
        // end of the section): its count must read exactly up to there. A damaged count (0, or one more) would otherwise
        // give a shorter list, or the first row of the next key.
        let end = if lo + 1 < term.entries {
            let mut next = Reader::new(entry(lo + 1));
            let (_, next_offset) = (next.u64()?, next.u64()?);
            usize::try_from(next_offset).map_err(|_| Error::Corrupt("posting list"))?
        } else {
            term.post_len
        };
        if count == 0 || offset >= end || end > section.len() {
            return Err(Error::Corrupt("posting list"));
        }
        // The index file is checked against its checksum only by `verify`: every varint is at least one byte, so a
        // damaged count above the bytes left must not size the allocation (it could abort the process).
        if count > section.len().saturating_sub(offset) {
            return Err(Error::Corrupt("posting list"));
        }
        let mut pos = offset;
        let mut rows = Vec::with_capacity(count);
        let mut previous = 0u32;
        for i in 0..count {
            let delta = u32::try_from(varint::get(section, &mut pos)?).map_err(|_| Error::Corrupt("posting list"))?;
            // rows are strictly ascending: a delta of 0 would count a row twice
            previous = match i {
                0 => delta,
                _ if delta == 0 => return Err(Error::Corrupt("posting list")),
                _ => previous.checked_add(delta).ok_or_else(|| Error::Corrupt("posting list"))?,
            };
            rows.push(previous);
        }
        if pos != end {
            return Err(Error::Corrupt("posting list"));
        }
        Ok(Some(rows))
    }
}

/// The folder's words sorted by their bytes (`words.idx`), for word lookup and prefix search without a dictionary.
pub(crate) struct WordTable {
    bytes: FileBytes,
    count: usize,
}

const WORD_MAGIC: &[u8; 8] = b"LSQWRD01";

impl WordTable {
    /// The bytes of the table file for all words of `words`.
    pub(crate) fn encode(words: &Words) -> Vec<u8> {
        let mut ordinals: Vec<u32> = (0..words.word_count()).collect();
        ordinals.sort_by(|&a, &b| words.get(a).map(str::as_bytes).cmp(&words.get(b).map(str::as_bytes)));
        let mut out = Vec::with_capacity(12 + 4 * ordinals.len() + 8);
        out.extend_from_slice(WORD_MAGIC);
        out.extend_from_slice(&(ordinals.len() as u32).to_le_bytes());
        ordinals.iter().for_each(|o| out.extend_from_slice(&o.to_le_bytes()));
        let checksum = xxh3(&out, 0);
        out.extend_from_slice(&checksum.to_le_bytes());
        out
    }

    pub(crate) fn open(path: &Path) -> Result<Self> {
        Self::from_file(FileBytes::open(path)?)
    }

    /// Opens the table that is the `len` bytes at `offset` of the file at `path` (a part of `indexes.bin`).
    pub(crate) fn open_range(path: &Path, offset: u64, len: u64) -> Result<Self> {
        Self::from_file(FileBytes::open_range(path, offset, len)?)
    }

    fn from_file(bytes: FileBytes) -> Result<Self> {
        let count = bytes.get(8..12).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")) as usize);
        match count {
            // checked: on a 32-bit target `4 * count` of a damaged count wraps into a plausible length
            Some(count)
                if bytes.starts_with(WORD_MAGIC) && count.checked_mul(4).and_then(|n| n.checked_add(12 + 8)) == Some(bytes.len()) =>
            {
                Ok(Self { bytes, count })
            }
            _ => Err(Error::Corrupt("word table file")),
        }
    }

    fn ordinal_at(&self, i: usize) -> u32 {
        u32::from_le_bytes(self.bytes[12 + 4 * i..16 + 4 * i].try_into().expect("4 bytes"))
    }

    /// Index of the first entry whose word is not below `key`.
    fn lower_bound(&self, words: &Words, key: &[u8]) -> usize {
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if words.get(self.ordinal_at(mid)).map(str::as_bytes).unwrap_or_default() < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// The ordinal of `word`, by a binary search of the table. The store answers `lookup_word` from the chains of the
    /// word store, which is faster; this stays as what a test compares that with.
    #[cfg(test)]
    pub(crate) fn lookup(&self, words: &Words, word: &str) -> Option<u32> {
        let i = self.lower_bound(words, word.as_bytes());
        (i < self.count).then(|| self.ordinal_at(i)).filter(|&o| words.get(o) == Some(word))
    }

    /// Up to `limit` words starting with `prefix`, in byte order.
    pub(crate) fn prefix(&self, words: &Words, prefix: &str, limit: usize) -> Vec<String> {
        let start = self.lower_bound(words, prefix.as_bytes());
        (start..self.count)
            .filter_map(|i| words.get(self.ordinal_at(i)))
            .take_while(|w| w.starts_with(prefix))
            .take(limit)
            .map(str::to_owned)
            .collect()
    }

    pub(crate) fn verify(&self) -> Result<()> {
        let (body, tail) = self.bytes.split_at(self.bytes.len() - 8);
        if u64::from_le_bytes(tail.try_into().expect("8 bytes")) != xxh3(body, 0) {
            return Err(Error::Corrupt("word table checksum"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell;
    use crate::dataframe::DataFrame;
    use crate::query::BufferSource;
    use crate::schema::Column;
    use crate::types::Value;
    use std::sync::Arc;

    fn shared() -> Arc<Words> {
        Words::new(1 << 20)
    }

    fn schema() -> Schema {
        Schema::new(vec![
            Column::new("n", ColumnType::I64).index_equality(),
            Column::new("msg", ColumnType::String).index_words().case_insensitive().index_equality(),
            Column::new("plain", ColumnType::String),
        ])
        .unwrap()
    }

    fn frame(shared: &Arc<Words>) -> DataFrame {
        let frame = DataFrame::new(schema(), shared.clone());
        for i in 0..50i64 {
            let msg = format!("Error code {} in Module{}", i % 3, i % 4);
            let row = [Value::I64(i % 5), if i % 7 == 0 { Value::Null } else { Value::Str(&msg) }, Value::Str("x y z")];
            frame.push_row(&row).unwrap();
        }
        frame
    }

    fn built(frame: &DataFrame, shared: &Arc<Words>) -> SegmentIndex {
        SegmentIndex::from_vec(frame.with_inner(|i| build_index(&BufferSource::all(i), frame.schema(), shared)).unwrap()).unwrap()
    }

    fn encode_postings(rows: &[u32], out: &mut Vec<u8>) {
        let mut previous = 0u32;
        for (i, &row) in rows.iter().enumerate() {
            varint::put(out, u64::from(if i == 0 { row } else { row - previous }));
            previous = row;
        }
    }

    /// The builder of the index until 0.9.0, kept as what the files are compared with: a vector of row numbers for each
    /// key, and the words of every distinct entry of a column, all held until the file is put together.
    fn first_builder(src: &impl RowSource, schema: &Schema, words: &Words) -> Result<Vec<u8>> {
        let mut tables: Vec<(u32, u8, BTreeMap<u64, Vec<u32>>)> = Vec::new();
        let mut fold_of: HashMap<u32, u64> = HashMap::new();
        for (c, column) in schema.columns().iter().enumerate() {
            let flags = column.flags;
            let is_string = column.ty == ColumnType::String;
            let (want_words, want_fold, want_equal) =
                (flags.index_words && is_string, flags.case_insensitive && is_string, flags.index_equality);
            if !(want_words || want_fold || want_equal) {
                continue;
            }
            let (mut word_lists, mut fold_lists, mut equal_lists) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::<u64, Vec<u32>>::new());
            let mut entries: HashMap<u64, EntryInfo> = HashMap::new();
            for row in 0..src.row_count() as usize {
                let (cell, null) = src.cell(row as u64, c)?;
                if null {
                    continue;
                }
                if !is_string {
                    equal_lists.entry(cell).or_default().push(row as u32);
                    continue;
                }
                if let std::collections::hash_map::Entry::Vacant(slot) = entries.entry(cell) {
                    let mut info = EntryInfo::default();
                    src.with_entry(cell, |tail| {
                        if want_words || want_fold {
                            info.ordinals =
                                symbols(tail)?.into_iter().filter_map(|s| if let Symbol::Word(o) = s { Some(o) } else { None }).collect();
                            info.ordinals.sort_unstable();
                            info.ordinals.dedup();
                        }
                        if !(want_fold || want_equal) {
                            return Ok(());
                        }
                        if want_fold {
                            for &ordinal in &info.ordinals {
                                let word = words.get(ordinal).ok_or_else(|| Error::Corrupt("unknown word ordinal"))?;
                                info.folds.push(*fold_of.entry(ordinal).or_insert_with(|| fold_hash(word)));
                            }
                            info.folds.sort_unstable();
                            info.folds.dedup();
                        }
                        if want_equal {
                            let mut text = Vec::new();
                            decode_with(words, tail, &mut text)?;
                            info.text_hash = xxh3(&text, 0);
                        }
                        Ok(())
                    })?;
                    slot.insert(info);
                }
                let info = &entries[&cell];
                if want_words {
                    info.ordinals.iter().for_each(|&o| word_lists.entry(u64::from(o)).or_insert_with(Vec::new).push(row as u32));
                }
                if want_fold {
                    info.folds.iter().for_each(|&h| fold_lists.entry(h).or_insert_with(Vec::new).push(row as u32));
                }
                if want_equal {
                    equal_lists.entry(info.text_hash).or_default().push(row as u32);
                }
            }
            if want_words {
                tables.push((c as u32, KIND_WORD, word_lists));
            }
            if want_fold {
                tables.push((c as u32, KIND_FOLD, fold_lists));
            }
            if want_equal {
                tables.push((c as u32, KIND_EQUAL, equal_lists));
            }
        }

        let header_len = MAGIC.len() + 4 + TABLE_ENTRY * tables.len();
        let mut body = Vec::new();
        let mut table = Writer::new();
        for (column, kind, lists) in &tables {
            let (mut directory, mut postings) = (Writer::new(), Vec::new());
            for (key, rows) in lists {
                directory.u64(*key);
                directory.u64(postings.len() as u64);
                directory.u32(rows.len() as u32);
                encode_postings(rows, &mut postings);
            }
            let dir_offset = (header_len + body.len()) as u64;
            table.u32(*column);
            table.u8(*kind);
            table.u64(dir_offset);
            table.u32(lists.len() as u32);
            table.u64(dir_offset + directory.buf.len() as u64);
            table.u64(postings.len() as u64);
            body.extend_from_slice(&directory.buf);
            body.extend_from_slice(&postings);
        }
        let mut out = Vec::with_capacity(header_len + body.len() + 8);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(tables.len() as u32).to_le_bytes());
        out.extend_from_slice(&table.buf);
        out.extend_from_slice(&body);
        let checksum = xxh3(&out, 0);
        out.extend_from_slice(&checksum.to_le_bytes());
        Ok(out)
    }

    /// The file is the one the first builder wrote, byte for byte, whatever the memo keeps: with room for every entry,
    /// for a few, and for none (every entry is then read again for each of its rows).
    #[test]
    fn the_index_file_is_the_one_the_first_builder_wrote() {
        let shared = shared();
        let wide = Schema::new(vec![
            Column::new("n", ColumnType::I64).index_equality(),
            Column::new("msg", ColumnType::String).index_words().case_insensitive().index_equality(),
            Column::new("plain", ColumnType::String),
            Column::new("words", ColumnType::String).index_words(),
            Column::new("fold", ColumnType::String).case_insensitive(),
            Column::new("key", ColumnType::String).index_equality(),
        ])
        .unwrap();
        let frame = DataFrame::new(wide, shared.clone());
        for i in 0..400i64 {
            // texts that repeat (the memo answers), texts that differ in every row, nulls, and a word in every row
            let msg = format!("Error code {} in Module{} at step {}", i % 3, i % 4, if i % 2 == 0 { i } else { 0 });
            let long = format!("row {i} token{} Mixed{} {}", i * 7, i % 11, "filler words here ".repeat((i % 5) as usize));
            let key = format!("id-{}", i % 50);
            let row = [
                Value::I64(i % 5),
                if i % 7 == 0 { Value::Null } else { Value::Str(&msg) },
                Value::Str("x y z"),
                Value::Str(&long),
                if i % 3 == 0 { Value::Null } else { Value::Str(&long) },
                Value::Str(&key),
            ];
            frame.push_row(&row).unwrap();
        }
        for frame in [&frame, &self::frame(&shared), &DataFrame::new(schema(), shared.clone())] {
            let expected = frame.with_inner(|i| first_builder(&BufferSource::all(i), frame.schema(), &shared)).unwrap();
            for memo_limit in [MEMO_BYTES, 600, 0] {
                let built = frame.with_inner(|i| build_index_within(&BufferSource::all(i), frame.schema(), &shared, memo_limit)).unwrap();
                assert!(built == expected, "a memo of {memo_limit} bytes: the file differs");
                SegmentIndex::from_vec(built).unwrap().verify().unwrap();
            }
        }
    }

    /// The length a list states for the directory is the length it writes, for a first row of every size.
    #[test]
    fn a_posting_list_takes_the_bytes_it_says() {
        for first in [0u32, 1, 127, 128, 16_383, 16_384, 2_097_151, 2_097_152, 268_435_455, 268_435_456, u32::MAX - 300] {
            let mut list = Postings::default();
            let rows = [first, first + 1, first + 200, first + 300];
            rows.iter().for_each(|&row| list.push(row));
            let (mut written, mut expected) = (Vec::new(), Vec::new());
            list.write(&mut written);
            encode_postings(&rows, &mut expected);
            assert_eq!((written.len(), &written, list.count), (list.encoded_len(), &expected, 4), "first row {first}");
        }
    }

    /// The count of a list reads exactly up to the start of the next list (or the end of the section): a damaged count that
    /// is 0, or one more, is `Corrupt`, not an empty list or the first row of the next key (the index is checked against its
    /// checksum only by `verify`, not by a query).
    #[test]
    fn a_damaged_posting_count_is_corrupt_not_a_shorter_or_longer_list() {
        let shared = shared();
        let frame = frame(&shared);
        let bytes = frame.with_inner(|i| build_index(&BufferSource::all(i), frame.schema(), &shared)).unwrap();
        let term = *SegmentIndex::from_vec(bytes.clone()).unwrap().term(0, KIND_EQUAL).unwrap();
        let key = u64::from_le_bytes(bytes[term.dir_offset..term.dir_offset + 8].try_into().unwrap());
        let count_at = term.dir_offset + 16;
        let original = u32::from_le_bytes(bytes[count_at..count_at + 4].try_into().unwrap());
        assert_eq!(original, 10);
        assert_eq!(SegmentIndex::from_vec(bytes.clone()).unwrap().postings(0, KIND_EQUAL, key).unwrap().unwrap().len(), 10);
        for damaged in [0, original - 1, original + 1, u32::MAX] {
            let mut changed = bytes.clone();
            changed[count_at..count_at + 4].copy_from_slice(&damaged.to_le_bytes());
            let index = SegmentIndex::from_vec(changed).unwrap();
            assert!(matches!(index.postings(0, KIND_EQUAL, key), Err(Error::Corrupt(_))), "count {damaged}");
        }
    }

    #[test]
    fn postings_match_a_brute_force_scan() {
        let shared = shared();
        let frame = frame(&shared);
        let index = built(&frame, &shared);
        index.verify().unwrap();
        assert!(index.has(0, KIND_EQUAL) && index.has(1, KIND_WORD) && index.has(1, KIND_FOLD) && index.has(1, KIND_EQUAL));
        assert!(!index.has(2, KIND_WORD) && !index.has(0, KIND_WORD));

        fn expect(pred: impl Fn(i64) -> bool) -> Vec<u32> {
            (0..50i64).filter(|&i| pred(i)).map(|i| i as u32).collect()
        }
        let words = &shared;
        let ordinal = |w: &str| u64::from(words.lookup(w).unwrap());
        assert_eq!(index.postings(1, KIND_WORD, ordinal("Error")).unwrap().unwrap(), expect(|i| i % 7 != 0));
        assert_eq!(index.postings(1, KIND_WORD, ordinal("Module2")).unwrap().unwrap(), expect(|i| i % 7 != 0 && i % 4 == 2));
        assert_eq!(index.postings(1, KIND_FOLD, fold_hash("module2")).unwrap().unwrap(), expect(|i| i % 7 != 0 && i % 4 == 2));
        assert_eq!(index.postings(1, KIND_FOLD, fold_hash("ERROR")).unwrap().unwrap(), expect(|i| i % 7 != 0));
        assert_eq!(index.postings(0, KIND_EQUAL, cell::from_signed(3)).unwrap().unwrap(), expect(|i| i % 5 == 3));
        let text_hash = xxh3(b"Error code 1 in Module1", 0);
        assert_eq!(index.postings(1, KIND_EQUAL, text_hash).unwrap().unwrap(), expect(|i| i % 7 != 0 && i % 3 == 1 && i % 4 == 1));
        assert_eq!(index.postings(1, KIND_WORD, 999_999).unwrap(), None);
        assert_eq!(index.postings(2, KIND_WORD, 0).unwrap(), None);
    }

    #[test]
    fn files_round_trip_and_damage_is_detected() {
        let shared = shared();
        let frame = frame(&shared);
        let words = &shared;
        let bytes = frame.with_inner(|i| build_index(&BufferSource::all(i), frame.schema(), &*words)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.idx");
        std::fs::write(&path, &bytes).unwrap();
        let index = SegmentIndex::open(&path).unwrap();
        index.verify().unwrap();
        assert!(index.postings(0, KIND_EQUAL, cell::from_signed(0)).unwrap().is_some());
        drop(index);

        let mut bad = bytes.clone();
        let middle = bad.len() - 20;
        bad[middle] ^= 0xff;
        std::fs::write(&path, &bad).unwrap();
        assert!(SegmentIndex::open(&path).unwrap().verify().is_err());
        for cut in [0, 5, 11, bytes.len() / 2, bytes.len() - 1] {
            std::fs::write(&path, &bytes[..cut]).unwrap();
            assert!(SegmentIndex::open(&path).is_err() || cut == bytes.len() - 1, "cut {cut}");
        }
        let mut wrong_magic = bytes.clone();
        wrong_magic[0] = b'X';
        std::fs::write(&path, &wrong_magic).unwrap();
        assert!(SegmentIndex::open(&path).is_err());
    }

    /// Damage that only `verify` would see: the open does not check the checksum, so a lookup meets it.
    #[test]
    fn a_damaged_posting_list_is_corrupt_not_a_huge_allocation_or_a_duplicate_row() {
        let shared = shared();
        let frame = frame(&shared);
        let bytes = frame.with_inner(|i| build_index(&BufferSource::all(i), frame.schema(), &shared)).unwrap();
        let term = *SegmentIndex::from_vec(bytes.clone()).unwrap().term(0, KIND_EQUAL).unwrap();
        // the first key of the term: n = 0, rows 0, 5, 10, ... (deltas 0, 5, 5, ...)
        let key = u64::from_le_bytes(bytes[term.dir_offset..term.dir_offset + 8].try_into().unwrap());
        let (offset_at, count_at) = (term.dir_offset + 8, term.dir_offset + 16);
        let offset = u64::from_le_bytes(bytes[offset_at..offset_at + 8].try_into().unwrap()) as usize;

        let mut huge_count = bytes.clone();
        huge_count[count_at..count_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        let index = SegmentIndex::from_vec(huge_count).unwrap();
        assert!(matches!(index.postings(0, KIND_EQUAL, key), Err(Error::Corrupt(_))));

        let mut zero_delta = bytes.clone();
        assert_eq!(zero_delta[term.post_offset + offset + 1], 5, "the second delta");
        zero_delta[term.post_offset + offset + 1] = 0;
        let index = SegmentIndex::from_vec(zero_delta).unwrap();
        assert!(matches!(index.postings(0, KIND_EQUAL, key), Err(Error::Corrupt(_))));
    }

    #[test]
    fn compressed_index_files_open_like_plain_ones() {
        let shared = shared();
        let frame = frame(&shared);
        let words = &shared;
        let raw = frame.with_inner(|i| build_index(&BufferSource::all(i), frame.schema(), &*words)).unwrap();
        let packed = compress_index(&raw, 3).unwrap();
        assert!(packed.len() < raw.len());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("z.idx");
        std::fs::write(&path, &packed).unwrap();
        let index = SegmentIndex::open(&path).unwrap();
        index.verify().unwrap();
        let plain = SegmentIndex::from_vec(raw).unwrap();
        for key in 0..5 {
            let key = cell::from_signed(key);
            assert_eq!(index.postings(0, KIND_EQUAL, key).unwrap(), plain.postings(0, KIND_EQUAL, key).unwrap());
        }
        std::fs::write(&path, &packed[..packed.len() - 3]).unwrap();
        assert!(SegmentIndex::open(&path).is_err());
    }

    #[test]
    fn word_table_looks_up_words_and_prefixes() {
        let shared = shared();
        let mut writer = shared.writer().unwrap();
        for w in ["banana", "apple", "applesauce", "Apple", "cherry", "app", "zebra"] {
            writer.intern(w).unwrap();
        }
        writer.publish();
        drop(writer);
        let store = &shared;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("words.idx");
        std::fs::write(&path, WordTable::encode(store)).unwrap();
        let table = WordTable::open(&path).unwrap();
        table.verify().unwrap();
        assert_eq!(table.lookup(store, "cherry"), store.lookup("cherry"));
        assert_eq!(table.lookup(store, "cherries"), None);
        assert_eq!(table.prefix(store, "app", 10), ["app", "apple", "applesauce"]);
        assert_eq!(table.prefix(store, "app", 2), ["app", "apple"]);
        assert_eq!(table.prefix(store, "", 100).len(), 7);
        assert!(table.prefix(store, "q", 5).is_empty());
        std::fs::write(&path, b"junk").unwrap();
        assert!(WordTable::open(&path).is_err());
    }
}
