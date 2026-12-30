//! The in-memory dataframe (DESIGN.md 6): typed columns of `u64` cells, with strings and blobs in a row heap.

use crate::cell;
use crate::dictionary::xxh3;
use crate::error::{Error, Result};
use crate::schema::{Column, Schema};
use crate::splitter::ColumnSplitter;
use crate::sync::Unpoison;
use crate::tokenizer::{Tokenizer, TokenizerOptions, decode_string_with, decode_with};
use crate::types::{ColumnType, OwnedValue, Value};
use crate::varint;
use crate::words::{Words, WordsWriter};
use bytes::{BufMut, BytesMut};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

/// Options of a [`DataFrame`].
#[derive(Debug, Clone)]
pub struct DataFrameOptions {
    /// Thresholds of the tokenizer.
    pub tokenizer: TokenizerOptions,
    /// Maximum entries of the whole-string dedup map; once full, new strings are stored but not remembered.
    pub dedup_entries: usize,
    /// Target size of a row-heap block in bytes (an entry never crosses a block boundary).
    pub row_heap_block_bytes: usize,
}

impl Default for DataFrameOptions {
    fn default() -> Self {
        Self { tokenizer: TokenizerOptions::default(), dedup_entries: 4_000_000, row_heap_block_bytes: 1 << 20 }
    }
}

/// One bit per row, set for null.
#[derive(Default)]
pub(crate) struct NullBits {
    words: Vec<u64>,
    len: usize,
}

impl NullBits {
    pub(crate) fn push(&mut self, null: bool) {
        if self.len.is_multiple_of(64) {
            self.words.push(0);
        }
        if null {
            *self.words.last_mut().expect("a word was just pushed") |= 1 << (self.len % 64);
        }
        self.len += 1;
    }

    pub(crate) fn get(&self, index: usize) -> bool {
        (self.words[index / 64] >> (index % 64)) & 1 == 1
    }
}

#[derive(Default)]
pub(crate) struct ColumnData {
    /// Fixed-size types: the encoded value. String/Blob: row-heap offset + 1.
    pub(crate) cells: Vec<u64>,
    pub(crate) nulls: NullBits,
}

#[derive(Default)]
pub(crate) struct Inner {
    pub(crate) columns: Vec<ColumnData>,
    pub(crate) rows: u64,
    /// Symbol streams of strings and `[varint length][bytes]` blobs, back to back.
    pub(crate) row_heap: BytesMut,
    /// Start offsets of the row-heap blocks (an entry never crosses a block boundary).
    pub(crate) block_starts: Vec<u64>,
    /// Whole-string dedup: hash of an entry -> (offset, length).
    dedup: HashMap<u64, (u64, u32)>,
    scratch: BytesMut,
}

/// A cell prepared for insertion.
pub(crate) enum Prepared {
    /// The cell, or `None` for a null.
    Cell(Option<u64>),
    /// A range of the scratch buffer to store in the row heap.
    Entry { start: usize, end: usize, dedup: bool },
}

/// Turns the values of a row into cells and row-heap entries. Shared by the in-memory buffer ([`DataFrame`]) and the
/// mapped pending buffer of a store (DESIGN.md 14.5).
pub(crate) struct RowEncoder {
    schema: Arc<Schema>,
    tokenizer: Tokenizer,
}

impl RowEncoder {
    pub(crate) fn new(schema: Arc<Schema>, words: Arc<Words>, options: TokenizerOptions) -> Self {
        Self { schema, tokenizer: Tokenizer::new(words, options) }
    }

    /// The shared word store.
    pub(crate) fn words(&self) -> &Arc<Words> {
        self.tokenizer.words()
    }

    /// The schema.
    #[cfg_attr(not(feature = "mmap"), allow(dead_code))]
    pub(crate) fn schema(&self) -> &Schema {
        &self.schema
    }

    /// Prepares every cell of `row` into `out`, with the entries of strings and blobs back to back in `entries`. The
    /// new words of the row are staged in `words` (the writer of this encoder's word store, with nothing staged yet):
    /// the caller publishes them before the row becomes visible, or discards them if the row fails later. On an error
    /// here they are discarded.
    pub(crate) fn prepare_row(
        &self,
        words: &mut WordsWriter<'_>,
        row: &[Value<'_>],
        entries: &mut BytesMut,
        out: &mut Vec<Prepared>,
    ) -> Result<()> {
        let columns = self.schema.columns();
        if row.len() != columns.len() {
            return Err(Error::ColumnCount { expected: columns.len(), got: row.len() });
        }
        entries.clear();
        out.clear();
        for (column, value) in columns.iter().zip(row) {
            match self.prepare(words, entries, column, value) {
                Ok(p) => out.push(p),
                Err(e) => {
                    words.discard();
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    fn prepare(&self, words: &mut WordsWriter<'_>, entries: &mut BytesMut, column: &Column, value: &Value<'_>) -> Result<Prepared> {
        let start = entries.len();
        match (column.ty, value) {
            (ty, Value::Str(text)) if ty.is_temporal() => {
                let parsed = crate::datetime::parse(ty, &column.text_format, text).map_err(|e| match e {
                    Error::DateParse { reason, .. } => Error::DateParse { column: column.name.clone(), reason },
                    other => other,
                })?;
                Ok(Prepared::Cell(cell::encode(ty, &column.name, &parsed.as_value())?))
            }
            (ty, _) if !ty.is_variable() => Ok(Prepared::Cell(cell::encode(ty, &column.name, value)?)),
            (_, Value::Null) => Ok(Prepared::Cell(None)),
            (ColumnType::String, Value::Str(text)) => {
                let splitter = ColumnSplitter::new(column.flags.json_escapes);
                self.tokenizer.encode_with(words, text, &splitter, entries)?;
                entry_fits(column, entries.len() - start)?;
                Ok(Prepared::Entry { start, end: entries.len(), dedup: true })
            }
            (ColumnType::Blob, Value::Blob(bytes)) => {
                entry_fits(column, bytes.len())?;
                varint::put(entries, bytes.len() as u64);
                entries.put_slice(bytes);
                Ok(Prepared::Entry { start, end: entries.len(), dedup: false })
            }
            _ => Err(Error::TypeMismatch { column: column.name.clone() }),
        }
    }
}

/// A value whose stored form is more than `MAX_ENTRY_BYTES` is refused, so that a block of the row heap (a target size of at
/// most that, plus one entry) never exceeds what a reader accepts. Nothing of the row is stored.
fn entry_fits(column: &Column, bytes: usize) -> Result<()> {
    if bytes > crate::codec::MAX_ENTRY_BYTES { Err(Error::ValueOutOfRange { column: column.name.clone() }) } else { Ok(()) }
}

/// A table of typed columns sharing a word store with other dataframes.
pub struct DataFrame {
    schema: Arc<Schema>,
    encoder: RowEncoder,
    dedup_entries: usize,
    block_bytes: u64,
    inner: RwLock<Inner>,
}

impl DataFrame {
    /// An empty dataframe with default options.
    pub fn new(schema: Schema, words: Arc<Words>) -> Self {
        Self::with_options(schema, words, DataFrameOptions::default())
    }

    /// An empty dataframe.
    pub fn with_options(schema: Schema, words: Arc<Words>, options: DataFrameOptions) -> Self {
        let columns = (0..schema.len()).map(|_| ColumnData::default()).collect();
        let schema = Arc::new(schema);
        Self {
            encoder: RowEncoder::new(schema.clone(), words, options.tokenizer),
            schema,
            dedup_entries: options.dedup_entries,
            block_bytes: options.row_heap_block_bytes.clamp(1, crate::codec::MAX_ENTRY_BYTES) as u64,
            inner: RwLock::new(Inner { columns, ..Inner::default() }),
        }
    }

    /// The schema.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// Number of rows.
    pub fn len(&self) -> u64 {
        self.inner.read().ignore_poison().rows
    }

    /// Whether there are no rows.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Appends a row and returns its row number. On any error nothing is added (not even new words).
    pub fn push_row(&self, row: &[Value<'_>]) -> Result<u64> {
        let mut guard = self.inner.write().or_poisoned()?;
        let Inner { columns: data, rows, row_heap, block_starts, dedup, scratch } = &mut *guard;
        let mut entries = std::mem::take(scratch);
        let mut prepared = Vec::with_capacity(self.schema.len());
        // The buffer lock, then the writer of the words (a leaf): the order of every push. Nothing below can fail, so
        // the words are published here; the row shows when the buffer lock is released, after its words.
        let mut words = self.encoder.words().writer()?;
        if let Err(e) = self.encoder.prepare_row(&mut words, row, &mut entries, &mut prepared) {
            *scratch = entries;
            return Err(e);
        }
        words.publish();
        drop(words);

        for (column, p) in data.iter_mut().zip(prepared) {
            match p {
                Prepared::Cell(Some(cell)) => {
                    column.cells.push(cell);
                    column.nulls.push(false);
                }
                Prepared::Cell(None) => {
                    column.cells.push(0);
                    column.nulls.push(true);
                }
                Prepared::Entry { start, end, dedup: remember } => {
                    let cap = (self.dedup_entries, self.block_bytes);
                    let offset = store_entry(row_heap, block_starts, dedup, cap, &entries[start..end], remember);
                    column.cells.push(offset + 1);
                    column.nulls.push(false);
                }
            }
        }
        *rows += 1;
        *scratch = entries;
        Ok(*rows - 1)
    }

    /// Reads one row.
    pub fn row(&self, row: u64) -> Result<Vec<OwnedValue>> {
        let inner = self.inner.read().or_poisoned()?;
        (0..self.schema.len()).map(|column| self.value_at(&inner, row, column)).collect()
    }

    /// Reads one value.
    pub fn value(&self, row: u64, column: usize) -> Result<OwnedValue> {
        let inner = self.inner.read().or_poisoned()?;
        self.value_at(&inner, row, column)
    }

    /// Writes the text of a string cell into `out` without allocating a `String`. Returns `false` for null.
    pub fn write_string(&self, row: u64, column: usize, out: &mut BytesMut) -> Result<bool> {
        let inner = self.inner.read().or_poisoned()?;
        let col = self.check(&inner, row, column)?;
        if col.ty != ColumnType::String {
            return Err(Error::TypeMismatch { column: col.name.clone() });
        }
        match inner.columns[column].cells[row as usize] {
            0 => Ok(false),
            cell => {
                decode_with(self.encoder.words(), &inner.row_heap[(cell - 1) as usize..], out)?;
                Ok(true)
            }
        }
    }

    /// An iterator over all rows in insertion order; each step reads one row.
    pub fn rows(&self) -> Rows<'_> {
        Rows { frame: self, next: 0 }
    }

    /// Size of the row heap in bytes.
    pub fn row_heap_len(&self) -> u64 {
        self.inner.read().ignore_poison().row_heap.len() as u64
    }

    /// A copy of the row heap (for measuring tools).
    pub fn row_heap_snapshot(&self) -> Vec<u8> {
        self.inner.read().ignore_poison().row_heap.to_vec()
    }

    /// Entries in the whole-string dedup map.
    pub fn dedup_len(&self) -> usize {
        self.inner.read().ignore_poison().dedup.len()
    }

    /// Runs `f` on the buffered rows under the buffer lock (writing a segment, a query or an index over the buffer).
    pub(crate) fn with_inner<R>(&self, f: impl FnOnce(&Inner) -> R) -> R {
        f(&self.inner.read().ignore_poison())
    }

    fn check(&self, inner: &Inner, row: u64, column: usize) -> Result<&Column> {
        let col = self.schema.columns().get(column).ok_or_else(|| Error::ColumnOutOfRange)?;
        if row >= inner.rows {
            return Err(Error::RowOutOfRange);
        }
        Ok(col)
    }

    fn value_at(&self, inner: &Inner, row: u64, column: usize) -> Result<OwnedValue> {
        let col = self.check(inner, row, column)?;
        let data = &inner.columns[column];
        let cell = data.cells[row as usize];
        let null = data.nulls.get(row as usize);
        let tail = if col.ty.is_variable() && !null { &inner.row_heap[(cell - 1) as usize..] } else { &[] };
        decode_value(col.ty, null, cell, tail, self.encoder.words())
    }
}

/// Appends `bytes` to the row heap (or reuses an identical earlier entry when `remember` is set); returns its offset.
/// `cap` is `(dedup map capacity, target block bytes)`.
fn store_entry(
    heap: &mut BytesMut,
    block_starts: &mut Vec<u64>,
    map: &mut HashMap<u64, (u64, u32)>,
    cap: (usize, u64),
    bytes: &[u8],
    remember: bool,
) -> u64 {
    let key = remember.then(|| xxh3(bytes, 0));
    if let Some(key) = key
        && let Some(&(offset, len)) = map.get(&key)
    {
        let start = offset as usize;
        if len as usize == bytes.len() && &heap[start..start + bytes.len()] == bytes {
            return offset;
        }
    }
    let offset = heap.len() as u64;
    if block_starts.last().is_none_or(|&last| offset - last >= cap.1) {
        block_starts.push(offset);
    }
    heap.put_slice(bytes);
    if let Some(key) = key
        && map.len() < cap.0
    {
        map.entry(key).or_insert((offset, bytes.len() as u32));
    }
    offset
}

/// Decodes one cell into a value. `heap_tail` starts at the entry of a string or blob cell (it may run on past the entry).
pub(crate) fn decode_value(ty: ColumnType, null: bool, cell: u64, heap_tail: &[u8], words: &Words) -> Result<OwnedValue> {
    if null {
        return Ok(OwnedValue::Null);
    }
    match ty {
        ColumnType::String => {
            let mut text = String::new();
            decode_string_with(words, heap_tail, &mut text)?;
            Ok(OwnedValue::Str(text))
        }
        ColumnType::Blob => {
            let mut pos = 0;
            let len = varint::get(heap_tail, &mut pos)? as usize;
            let bytes = heap_tail.get(pos..pos.checked_add(len).ok_or_else(|| Error::Corrupt("blob length"))?);
            bytes.map(|b| OwnedValue::Blob(b.to_vec())).ok_or_else(|| Error::Corrupt("blob is cut off"))
        }
        ty => Ok(cell::decode(ty, cell)),
    }
}

/// Iterator over the rows of a [`DataFrame`].
pub struct Rows<'a> {
    frame: &'a DataFrame,
    next: u64,
}

impl Iterator for Rows<'_> {
    type Item = Result<Vec<OwnedValue>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next >= self.frame.len() {
            return None;
        }
        self.next += 1;
        Some(self.frame.row(self.next - 1))
    }
}
