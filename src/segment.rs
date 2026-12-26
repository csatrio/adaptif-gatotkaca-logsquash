//! Segment files (DESIGN.md 6.3, 6.4): an immutable, column-major, block-compressed chunk of a dataframe.
//!
//! ```text
//! "LSQSEG01"
//! column blocks   for each block of `block_rows` rows, for each column: zstd(flags, null bitmap?, byte planes of cells)
//! row heap blocks zstd blocks of the row heap (an entry never crosses a block)
//! index           zstd(rows, block table with min/max per column block, row heap block table)
//! footer          index offset, compressed and raw length, xxh3 checksum of the index, "LSQSEGEN"
//! ```
//! Every block is checksummed (xxh3-64 of its compressed bytes) in the index and verified when read.

use crate::codec::{Compressor, Reader, Writer};
use crate::dataframe::{Inner, decode_value};
use crate::dictionary::xxh3;
use crate::error::{Error, Result};
use crate::fs::{AsyncFileHandle, AsyncFileSystem, FileHandle, FileStat, FileSystem, FsBase, OpenMode};
use crate::index::SegmentIndex;
use crate::maybe::io_impl;
use crate::query::RowSource;
use crate::schema::Schema;
use crate::snapshot::{Snapshot, SnapshotOption};
use crate::types::OwnedValue;
use crate::words::Words;
use std::borrow::Cow;
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

const MAGIC: &[u8; 8] = b"LSQSEG01";
const FOOTER_MAGIC: &[u8; 8] = b"LSQSEGEN";
const FOOTER_LEN: u64 = 8 + 4 + 4 + 8 + 8;
/// Default size limit of the decoded-block cache of one segment reader, in bytes.
pub(crate) const DEFAULT_CACHE_BYTES: usize = 32 << 20;
/// Default number of segment files a store keeps open at once.
pub(crate) const DEFAULT_MAX_OPEN_SEGMENTS: usize = 64;

#[derive(Debug, Clone, Copy)]
pub(crate) struct BlockRef {
    offset: u64,
    comp_len: u32,
    raw_len: u32,
    checksum: u64,
}

#[derive(Debug, Clone, Copy)]
struct ColumnBlock {
    block: BlockRef,
    min: u64,
    max: u64,
    non_null: u32,
}

#[derive(Debug)]
pub(crate) struct Index {
    rows: u64,
    block_rows: u32,
    columns: u32,
    column_blocks: Vec<ColumnBlock>,
    /// `(logical start in the row heap, block)`.
    heap_blocks: Vec<(u64, BlockRef)>,
}

fn write_block_ref(w: &mut Writer, b: &BlockRef) {
    w.u64(b.offset);
    w.u32(b.comp_len);
    w.u32(b.raw_len);
    w.u64(b.checksum);
}

fn read_block_ref(r: &mut Reader<'_>) -> Result<BlockRef> {
    Ok(BlockRef { offset: r.u64()?, comp_len: r.u32()?, raw_len: r.u32()?, checksum: r.u64()? })
}

impl Index {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u64(self.rows);
        w.u32(self.block_rows);
        w.u32(self.columns);
        w.u32(self.column_blocks.len() as u32);
        for cb in &self.column_blocks {
            write_block_ref(&mut w, &cb.block);
            w.u64(cb.min);
            w.u64(cb.max);
            w.u32(cb.non_null);
        }
        w.u32(self.heap_blocks.len() as u32);
        for (start, block) in &self.heap_blocks {
            w.u64(*start);
            write_block_ref(&mut w, block);
        }
        w.buf
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let mut r = Reader::new(bytes);
        let (rows, block_rows, columns) = (r.u64()?, r.u32()?, r.u32()?);
        let mut column_blocks = Vec::new();
        for _ in 0..r.u32()? {
            let block = read_block_ref(&mut r)?;
            column_blocks.push(ColumnBlock { block, min: r.u64()?, max: r.u64()?, non_null: r.u32()? });
        }
        let mut heap_blocks = Vec::new();
        for _ in 0..r.u32()? {
            let start = r.u64()?;
            heap_blocks.push((start, read_block_ref(&mut r)?));
        }
        let blocks = rows.div_ceil(u64::from(block_rows.max(1)));
        // Row numbers inside a segment are `u32` (posting lists, query results), and the block count must not wrap:
        // a wrapped product could match a short block table and send later lookups past its end.
        let expected = blocks.checked_mul(u64::from(columns));
        if !r.is_empty() || block_rows == 0 || rows > u64::from(u32::MAX) || expected != Some(column_blocks.len() as u64) {
            return Err(Error::Corrupt("segment index"));
        }
        // The size of a column block follows from its rows (`decode_column`): a header that states another one, even
        // with a frame that really expands to it, must not make a reader decompress gigabytes first.
        for (at, column) in column_blocks.iter().enumerate() {
            let block = at as u64 / u64::from(columns);
            let rows = (rows - block * u64::from(block_rows)).min(u64::from(block_rows));
            let raw = u64::from(column.block.raw_len);
            if raw != 1 + 8 * rows && raw != 1 + rows.div_ceil(8) + 8 * rows {
                return Err(Error::Corrupt("column block size"));
            }
        }
        // A row-heap block is the heap from its start to the start of the next one: its size follows from the table, and
        // a header that states another one (even with a frame that really expands to it) is refused before any
        // allocation. The last block runs to the end of the heap, which the table does not hold: the cap bounds it.
        let first_start_ok = heap_blocks.first().is_none_or(|(start, _)| *start == 0);
        let sizes_ok =
            heap_blocks.windows(2).all(|pair| pair[1].0.checked_sub(pair[0].0).is_some_and(|size| size == u64::from(pair[0].1.raw_len)));
        let last_ok = heap_blocks.last().is_none_or(|(_, block)| u64::from(block.raw_len) <= crate::codec::MAX_BLOCK_RAW_BYTES);
        if !first_start_ok || !sizes_ok || !last_ok {
            return Err(Error::Corrupt("row heap block size"));
        }
        Ok(Self { rows, block_rows, columns, column_blocks, heap_blocks })
    }
}

/// Settings of [`encode_segment`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct WriteOptions {
    pub block_rows: usize,
    pub zstd_level: i32,
}

/// The bytes of a segment file while they are put together.
struct BlockWriter {
    out: Vec<u8>,
    /// One compressor for every block of the file.
    compressor: Compressor,
}

impl BlockWriter {
    fn put(&mut self, raw: &[u8]) -> Result<BlockRef> {
        let comp = self.compressor.compress(raw)?;
        let offset = self.out.len() as u64;
        // lengths the format holds in 32 bits: a block that does not fit is an error here, not a wrapped length
        let (comp_len, raw_len) = (u32::try_from(comp.len()), u32::try_from(raw.len()));
        let (Ok(comp_len), Ok(raw_len)) = (comp_len, raw_len) else { return Err(Error::HeapFull) };
        let block = BlockRef { offset, comp_len, raw_len, checksum: xxh3(&comp, 0) };
        self.out.extend_from_slice(&comp);
        Ok(block)
    }
}

/// The rows a segment is written from: the in-memory buffer of a dataframe or a mapped pending buffer.
pub(crate) trait SegmentInput {
    fn rows(&self) -> u64;
    fn columns(&self) -> usize;
    /// The cell of a row and whether it is null.
    fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)>;
    /// Number of row-heap blocks.
    fn heap_blocks(&self) -> usize;
    /// The logical start offset and the bytes of a row-heap block (an entry never crosses a block).
    fn heap_block(&self, index: usize) -> Result<(u64, Cow<'_, [u8]>)>;
}

impl SegmentInput for Inner {
    fn rows(&self) -> u64 {
        self.rows
    }

    fn columns(&self) -> usize {
        self.columns.len()
    }

    fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)> {
        let data = self.columns.get(column).ok_or_else(|| Error::ColumnOutOfRange)?;
        Ok((*data.cells.get(row as usize).ok_or_else(|| Error::RowOutOfRange)?, data.nulls.get(row as usize)))
    }

    fn heap_blocks(&self) -> usize {
        self.block_starts.len()
    }

    fn heap_block(&self, index: usize) -> Result<(u64, Cow<'_, [u8]>)> {
        let start = self.block_starts[index];
        let end = self.block_starts.get(index + 1).copied().unwrap_or(self.row_heap.len() as u64);
        Ok((start, Cow::Borrowed(&self.row_heap[start as usize..end as usize])))
    }
}

/// The bytes of the segment file of the buffered rows of a dataframe. It does no I/O: the caller writes them with
/// [`FsExt::write_new_file`](crate::fs::FsExt::write_new_file).
pub(crate) fn encode_segment(data: &impl SegmentInput, options: WriteOptions) -> Result<Vec<u8>> {
    let mut writer = BlockWriter { out: MAGIC.to_vec(), compressor: Compressor::new(options.zstd_level)? };

    // the index stores it in 32 bits (a segment holds at most 2^32 rows, so a larger block is no different)
    let block_rows = options.block_rows.clamp(1, u32::MAX as usize);
    let rows = data.rows() as usize;
    let columns = data.columns();
    let mut column_blocks = Vec::new();
    let mut payload = Vec::new();
    let mut cells = Vec::with_capacity(block_rows.min(rows));
    let mut nulls = Vec::with_capacity(block_rows.min(rows));
    for first in (0..rows).step_by(block_rows) {
        let last = (first + block_rows).min(rows);
        for column in 0..columns {
            cells.clear();
            nulls.clear();
            for row in first..last {
                let (cell, null) = data.cell(row as u64, column)?;
                cells.push(cell);
                nulls.push(null);
            }
            let has_nulls = nulls.iter().any(|&n| n);
            payload.clear();
            payload.push(u8::from(has_nulls));
            if has_nulls {
                payload.resize(1 + nulls.len().div_ceil(8), 0);
                for (i, _) in nulls.iter().enumerate().filter(|(_, n)| **n) {
                    payload[1 + i / 8] |= 1 << (i % 8);
                }
            }
            for plane in 0..8 {
                payload.extend(cells.iter().map(|&cell| (cell >> (8 * plane)) as u8));
            }
            let present = cells.iter().zip(&nulls).filter(|(_, null)| !**null).map(|(cell, _)| *cell);
            let (min, max, non_null) = present.fold((u64::MAX, 0u64, 0u32), |(lo, hi, n), c| (lo.min(c), hi.max(c), n + 1));
            let (min, max) = if non_null == 0 { (0, 0) } else { (min, max) };
            column_blocks.push(ColumnBlock { block: writer.put(&payload)?, min, max, non_null });
        }
    }

    let mut heap_blocks = Vec::new();
    for i in 0..data.heap_blocks() {
        let (start, bytes) = data.heap_block(i)?;
        heap_blocks.push((start, writer.put(&bytes)?));
    }

    let index = Index { rows: data.rows(), block_rows: block_rows as u32, columns: columns as u32, column_blocks, heap_blocks };
    let raw = index.encode();
    let comp = writer.compressor.compress(&raw)?;
    let index_offset = writer.out.len() as u64;
    writer.out.extend_from_slice(&comp);
    let mut footer = Writer::new();
    footer.u64(index_offset);
    footer.u32(comp.len() as u32);
    footer.u32(raw.len() as u32);
    footer.u64(xxh3(&comp, 0));
    footer.buf.extend_from_slice(FOOTER_MAGIC);
    writer.out.extend_from_slice(&footer.buf);
    Ok(writer.out)
}

/// Decoded cells of one column block.
pub(crate) struct ColumnData {
    cells: Vec<u64>,
    nulls: Option<Vec<u8>>,
}

impl ColumnData {
    fn is_null(&self, i: usize) -> bool {
        self.nulls.as_ref().is_some_and(|bits| (bits[i / 8] >> (i % 8)) & 1 == 1)
    }
}

/// An open segment file shared by the pool and the reads that use it. Dropping it closes the file. Reads are
/// positional, so any number of them use the handle at once.
pub(crate) struct Handle<F: FsBase> {
    file: F::File,
    live: Arc<AtomicUsize>,
}

impl<F: FsBase> Drop for Handle<F> {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The place of one open file in its [`FilePool`]: the file of one segment reader, or the pack file that the readers
/// of a packed store share ([`PackFile`]).
struct ReaderSlot<F: FsBase> {
    /// The open file of the reader; empty after the pool closed it. Stored by any thread that opens the file
    /// (`FilePool::insert`) or closes it (`FilePool::close`), with no exclusion: each is one atomic swap, and whatever
    /// order they come in, a file that was swapped out closes when the last read that uses it ends.
    file: SnapshotOption<Handle<F>>,
    /// The pool's tick when the file was last asked for: the smallest is closed first.
    used: AtomicU64,
}

/// The open segment files of one store, bounded by a limit and closed least recently used first. A reader whose file
/// was closed opens it again on its next read.
///
/// There is no lock: the limit, the tick and the counts are atomics, each reader's file is a snapshot cell, and a read
/// clones the handle out of the cell before it reads, so a file that is closed during a read closes when that read is
/// done. The counts are therefore approximate while files are opened and closed on several threads at once: the number
/// of open files can exceed the limit by the reads in progress and by the threads that are opening a file at that
/// moment, and two threads that open at once may close two files where one would do. When they are done at most
/// `limit` files stay open.
pub(crate) struct FilePool<F: FsBase> {
    /// Most files kept open (at least 1).
    limit: AtomicUsize,
    /// Counter of uses, for least-recently-used eviction.
    tick: AtomicU64,
    /// Files held by a reader's slot. Counted up before a file is put into a slot and down after one is taken out, so
    /// it is never below the true number.
    pooled: AtomicUsize,
    /// Open files, including closed-by-the-pool ones that a read still uses.
    live: Arc<AtomicUsize>,
    /// The slots of the readers, to find the file to close. Replaced with `rcu` when a reader is added (which also
    /// drops the slots of readers that are gone): readers are added under the commit or reload gate or at open, but a
    /// store and a `build_indexes` are not excluded from each other by a gate, so the cell does not rely on one.
    readers: Snapshot<Vec<Weak<ReaderSlot<F>>>>,
}

impl<F: FsBase> FilePool<F> {
    pub(crate) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit: AtomicUsize::new(limit.max(1)),
            tick: AtomicU64::new(0),
            pooled: AtomicUsize::new(0),
            live: Arc::new(AtomicUsize::new(0)),
            readers: Snapshot::new(Vec::new()),
        })
    }

    /// The limit of open files.
    pub(crate) fn limit(&self) -> usize {
        self.limit.load(Ordering::Relaxed)
    }

    /// Changes the limit (at least 1), closing files if there are too many.
    pub(crate) fn set_limit(&self, limit: usize) {
        self.limit.store(limit.max(1), Ordering::Relaxed);
        self.evict(None);
    }

    /// Segment files open now (those in the pool plus closed ones that a read still uses).
    pub(crate) fn open_files(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    /// A slot for a new reader.
    fn register(&self) -> Arc<ReaderSlot<F>> {
        let slot = Arc::new(ReaderSlot { file: SnapshotOption::empty(), used: AtomicU64::new(0) });
        self.readers.rcu(|readers| {
            let mut next: Vec<Weak<ReaderSlot<F>>> = readers.iter().filter(|r| r.strong_count() > 0).cloned().collect();
            next.push(Arc::downgrade(&slot));
            Arc::new(next)
        });
        slot
    }

    /// The open file of `slot`, if the pool did not close it; marks it as just used.
    fn get(&self, slot: &ReaderSlot<F>) -> Option<Arc<Handle<F>>> {
        slot.used.store(self.tick.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
        slot.file.load()
    }

    /// Puts the just opened `file` into `slot`, then closes the least recently used files of other readers while there
    /// are too many. If another thread opened the file of the same reader meanwhile, this one replaces it.
    fn insert(&self, slot: &Arc<ReaderSlot<F>>, file: F::File) -> Arc<Handle<F>> {
        self.live.fetch_add(1, Ordering::Relaxed);
        let handle = Arc::new(Handle { file, live: Arc::clone(&self.live) });
        self.pooled.fetch_add(1, Ordering::Relaxed);
        if slot.file.store_arc(Arc::clone(&handle)).is_some() {
            self.pooled.fetch_sub(1, Ordering::Relaxed);
        }
        self.evict(Some(slot));
        handle
    }

    /// Takes the file out of `slot`: it closes now, or when the reads that use it end.
    fn close(&self, slot: &ReaderSlot<F>) {
        if slot.file.take().is_some() {
            self.pooled.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Closes the least recently used files until at most `limit` are held, never the one of `keep`.
    fn evict(&self, keep: Option<&Arc<ReaderSlot<F>>>) {
        while self.pooled.load(Ordering::Relaxed) > self.limit() {
            let readers = self.readers.load();
            let candidates = readers.iter().filter_map(Weak::upgrade);
            let oldest = candidates
                .filter(|slot| !keep.is_some_and(|keep| Arc::ptr_eq(keep, slot)) && slot.file.is_some())
                .min_by_key(|slot| slot.used.load(Ordering::Relaxed));
            match oldest {
                Some(slot) => self.close(&slot),
                // the count runs ahead of the slots for a moment (see `pooled`), or only `keep` has a file
                None => break,
            }
        }
    }
}

/// What one segment reader keeps for reuse: its block cells, its index when that is loaded on demand, and the bytes
/// counted for them.
///
/// Any reading thread stores into a cell, with no exclusion: two threads may decode the same block, both results are
/// equal and the last store wins.
pub(crate) struct Cells {
    /// Decoded column blocks, in the order of `Index::column_blocks` (`block * columns + column`).
    columns: Box<[SnapshotOption<ColumnData>]>,
    /// Decompressed row-heap blocks, in the order of `Index::heap_blocks`.
    heap: Box<[SnapshotOption<Vec<u8>>]>,
    /// The index of the segment when it is loaded on demand (see `SegmentReader::keep_index`).
    index: SnapshotOption<SegmentIndex>,
    /// Bytes counted for the blocks in the cells since they were last emptied.
    bytes: AtomicUsize,
    /// Bytes counted for `index` since it was last emptied. Counted apart from the blocks: when the blocks of the
    /// segment pass its limit they go and the index stays (a query would load and decompress it again).
    index_bytes: AtomicUsize,
    /// The tick of the clock (`Sums::clock`) when the segment was last read or something was stored here: the smallest
    /// is emptied first.
    used: AtomicU64,
    /// The sums these bytes are part of.
    sums: Sums,
}

/// The sums the bytes of a segment are counted in: its store's, and the budget its store shares with others, if any.
struct Sums {
    store: Arc<Ledger>,
    budget: Option<Arc<Ledger>>,
}

impl Sums {
    fn each(&self) -> impl Iterator<Item = &Arc<Ledger>> {
        std::iter::once(&self.store).chain(&self.budget)
    }

    /// The ledger whose tick orders the segments: the widest one, so that the segments of every store of a budget
    /// compare.
    fn clock(&self) -> &Ledger {
        self.budget.as_ref().unwrap_or(&self.store)
    }
}

impl Cells {
    /// Takes `freed` bytes, which were counted for these cells, out of the sums.
    fn uncount(&self, freed: usize) {
        if freed > 0 {
            for ledger in self.sums.each() {
                ledger.total.fetch_sub(freed, Ordering::Relaxed);
            }
        }
    }

    /// Empties every block cell and takes the bytes of the blocks out of the sums. The index stays.
    fn empty_blocks(&self) {
        // only the cells that hold something: emptying a cell costs more than looking at it
        self.columns.iter().filter(|cell| cell.is_some()).for_each(|cell| drop(cell.take()));
        self.heap.iter().filter(|cell| cell.is_some()).for_each(|cell| drop(cell.take()));
        // Acquire, with the Release of `StoreCache::count`: the add to the sums of every count taken here happens
        // before this subtraction, so a sum never wraps below zero (Relaxed allows the subtraction to come first on ARM)
        self.uncount(self.bytes.swap(0, Ordering::Acquire));
    }

    /// Drops the index that was loaded on demand and takes its bytes out of the sums.
    fn empty_index(&self) {
        drop(self.index.take());
        self.uncount(self.index_bytes.swap(0, Ordering::Acquire));
    }

    /// Empties every cell and takes its bytes out of the sums.
    fn empty(&self) {
        self.empty_blocks();
        self.empty_index();
    }

    /// Bytes counted for what the cells keep.
    fn kept(&self) -> usize {
        self.bytes.load(Ordering::Relaxed) + self.index_bytes.load(Ordering::Relaxed)
    }

    /// Notes that the segment is being read, for the order in which segments are emptied: it is used after everything
    /// that was stored until now. It writes only when the clock has moved since the last note, and the clock moves
    /// only when a block is stored somewhere (a miss, which has just paid for a decode): reads that find everything
    /// kept write nothing, so readers on many threads share no line of memory that changes (DESIGN.md decision 216).
    /// The price is the order among the segments read between two stores, which is not kept: they are as recent as
    /// each other, and as the next block stored.
    fn touch(&self) {
        let now = self.sums.clock().tick.load(Ordering::Relaxed) + 1;
        if self.used.load(Ordering::Relaxed) != now {
            self.used.store(now, Ordering::Relaxed);
        }
    }
}

/// A sum of kept bytes with a limit, and the segments whose bytes it is the sum of: the cache of one store, or a
/// budget that several stores share ([`CacheBudget`]). There is no lock (see [`StoreCache`]).
pub(crate) struct Ledger {
    /// `usize::MAX`: none.
    limit: usize,
    /// The sum of the counts of the members; never below it (a reader adds here first, and an emptying takes from
    /// here exactly what it took from the cells' counts).
    total: AtomicUsize,
    /// Moves when a block is stored: the clock of `Cells::used`.
    tick: AtomicU64,
    /// The cells of the segment readers, to find the one to empty. Replaced with `rcu` when a reader is added, which
    /// also drops the entries of readers that are gone (as `FilePool::readers`).
    members: Snapshot<Vec<Weak<Cells>>>,
}

impl Ledger {
    fn new(limit: Option<usize>) -> Arc<Self> {
        Arc::new(Self {
            limit: limit.unwrap_or(usize::MAX),
            total: AtomicUsize::new(0),
            tick: AtomicU64::new(0),
            members: Snapshot::new(Vec::new()),
        })
    }

    fn bytes(&self) -> usize {
        self.total.load(Ordering::Relaxed)
    }

    fn add(&self, cells: &Arc<Cells>) {
        self.members.rcu(|members| {
            let mut next: Vec<Weak<Cells>> = members.iter().filter(|m| m.strong_count() > 0).cloned().collect();
            next.push(Arc::downgrade(cells));
            Arc::new(next)
        });
    }

    /// While the sum is above the limit: empties the member that was used longest ago, never `keep` (which the limit
    /// of a segment bounds). It ends: every round empties a member that held something, or finds none and stops.
    fn shrink(&self, keep: &Arc<Cells>) {
        while self.total.load(Ordering::Relaxed) > self.limit {
            let members = self.members.load();
            let oldest = members
                .iter()
                .filter_map(Weak::upgrade)
                .filter(|cells| !Arc::ptr_eq(cells, keep) && cells.kept() > 0)
                .min_by_key(|cells| cells.used.load(Ordering::Relaxed));
            match oldest {
                Some(cells) => cells.empty(),
                // only `keep` holds anything, or the counts run ahead of the cells for a moment
                None => break,
            }
        }
    }
}

/// A limit on the memory that the caches of several stores take together: give clones of one budget to the stores
/// ([`StoreOptions::cache_budget`](crate::StoreOptions)), and what they keep of decoded blocks and of indexes loaded
/// on demand stays under its bytes in sum. When the sum passes the limit, the segment that was read longest ago, of
/// whichever store, loses what it keeps; a read that needs it again reads its file again. Each store still obeys its
/// own limits (`cache_bytes` per segment, [`CacheOptions::store_bytes`](crate::CacheOptions) for the store).
///
/// A process with a store per day gives every day the same budget and so keeps what was read last, whatever day it
/// is of, and no more than the budget, however many days are open. The limit is a target, as a store's own: see
/// [`Store::cached_bytes`](crate::Store::cached_bytes). Not counted: the words of a store, indexes loaded at open
/// ([`IndexCache::AtOpen`](crate::IndexCache)) and pending rows.
///
/// Cloning is cheap (a reference count), and the clones are one budget. Results never depend on it.
#[derive(Clone)]
pub struct CacheBudget(Arc<Ledger>);

impl CacheBudget {
    /// A budget of `bytes` bytes. A segment of a store that has it keeps at most that much (and at most `cache_bytes`).
    pub fn new(bytes: usize) -> Self {
        Self(Ledger::new(Some(bytes)))
    }

    /// The limit the budget was made with, in bytes.
    pub fn limit_bytes(&self) -> usize {
        self.0.limit
    }

    /// Bytes the stores of the budget keep now, together (see [`Store::cached_bytes`](crate::Store::cached_bytes) for
    /// what is counted and how exact it is).
    pub fn cached_bytes(&self) -> usize {
        self.0.bytes()
    }
}

impl std::fmt::Debug for CacheBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheBudget").field("limit_bytes", &self.limit_bytes()).field("cached_bytes", &self.cached_bytes()).finish()
    }
}

/// The cache settings of a store and the sum of what its segment readers keep (DESIGN.md 16.7).
///
/// There is no lock. A reader counts a block before it stores it; when the blocks of one segment would pass
/// `segment_limit`, every block cell of that segment is emptied (the policy of 0.2; an index loaded on demand stays
/// while it fits beside the new block), and when the sum of all segments passes the limit of the store, or the sum
/// of the stores of a [`CacheBudget`] its limit, whole segments are emptied, the one that was used longest ago first
/// ([`Ledger::shrink`]). Whole segments, because the cells have no clock per block: one would put a write on every
/// read of a kept block. `Cells::used` is written when a block is stored, which is a miss that has just paid for a
/// decode, and by a read of the segment when the clock has moved since ([`Cells::touch`]).
///
/// The limits are targets: threads that store and empty at the same moment can leave a block kept and not counted
/// (one per thread and segment, until that segment is next emptied), and a block stored twice is counted twice.
pub(crate) struct StoreCache {
    /// Which kinds of block are kept.
    column_blocks: bool,
    row_heap_blocks: bool,
    /// The limit of one segment: the bytes per segment, or the bytes of the store or of the budget if that is less.
    segment_limit: usize,
    /// The sum of the store, with its limit.
    store: Arc<Ledger>,
    /// The budget the store shares with others.
    budget: Option<Arc<Ledger>>,
}

impl StoreCache {
    /// A cache that keeps the kinds of block asked for, at most `segment_bytes` per segment and `store_bytes` in all.
    pub(crate) fn new(segment_bytes: usize, store_bytes: Option<usize>, column_blocks: bool, row_heap_blocks: bool) -> Arc<Self> {
        Self::with_budget(segment_bytes, store_bytes, None, column_blocks, row_heap_blocks)
    }

    /// [`StoreCache::new`], counted in `budget` as well when there is one.
    pub(crate) fn with_budget(
        segment_bytes: usize,
        store_bytes: Option<usize>,
        budget: Option<&CacheBudget>,
        column_blocks: bool,
        row_heap_blocks: bool,
    ) -> Arc<Self> {
        let budget = budget.map(|budget| Arc::clone(&budget.0));
        let widest = budget.as_ref().map_or(usize::MAX, |budget| budget.limit);
        Arc::new(Self {
            column_blocks,
            row_heap_blocks,
            segment_limit: segment_bytes.min(store_bytes.unwrap_or(usize::MAX)).min(widest),
            store: Ledger::new(store_bytes),
            budget,
        })
    }

    /// A cache with a limit per segment only, which keeps every kind: what a reader has that is given no other.
    pub(crate) fn per_segment(bytes: usize) -> Arc<Self> {
        Self::new(bytes, None, true, true)
    }

    /// Bytes counted for what the segments of the store keep now.
    pub(crate) fn bytes(&self) -> usize {
        self.store.bytes()
    }

    /// Empty cells for a reader with this many column and row-heap blocks, known to the cache.
    fn register(&self, columns: usize, heap: usize) -> Arc<Cells> {
        let cells = Arc::new(Cells {
            columns: (0..columns).map(|_| SnapshotOption::empty()).collect(),
            heap: (0..heap).map(|_| SnapshotOption::empty()).collect(),
            index: SnapshotOption::empty(),
            bytes: AtomicUsize::new(0),
            index_bytes: AtomicUsize::new(0),
            used: AtomicU64::new(0),
            sums: Sums { store: Arc::clone(&self.store), budget: self.budget.clone() },
        });
        cells.sums.each().for_each(|ledger| ledger.add(&cells));
        cells
    }

    /// Empties every cell of `cells` and takes its bytes out of the sums.
    #[cfg(test)]
    fn empty(&self, cells: &Cells) {
        cells.empty();
    }

    /// Adds `size` bytes, about to be stored in `cells`, to the sums, and then to `count` (the count of the blocks or
    /// of the index of `cells`).
    fn add(cells: &Cells, count: &AtomicUsize, size: usize) {
        // the sums first: they must never be below the counts they are the sums of (an emptying in between would take
        // from them what they have not got yet)
        for ledger in cells.sums.each() {
            ledger.total.fetch_add(size, Ordering::Relaxed);
        }
        // Release: publishes the adds above to the emptying that takes these bytes (see `Cells::empty_blocks`)
        count.fetch_add(size, Ordering::Release);
        cells.used.store(cells.sums.clock().tick.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
    }

    /// Counts `size` bytes of a block for `cells`, emptying their blocks first if the segment would pass its limit,
    /// and the index with them if it does not fit beside the block. The caller then stores what it counted, and
    /// calls [`StoreCache::shrink`].
    fn count(&self, cells: &Cells, size: usize) {
        let index = cells.index_bytes.load(Ordering::Relaxed);
        if cells.bytes.load(Ordering::Relaxed) + index + size > self.segment_limit {
            cells.empty_blocks();
            if index + size > self.segment_limit {
                cells.empty_index();
            }
        }
        Self::add(cells, &cells.bytes, size);
    }

    /// Counts `size` bytes of an index loaded on demand for `cells` (it is at most the limit of a segment), in place
    /// of the one they keep, emptying their blocks first if it does not fit beside them.
    fn count_index(&self, cells: &Cells, size: usize) {
        // two threads may load the index of one segment at once: the second replaces the first, and its count
        cells.empty_index();
        if cells.bytes.load(Ordering::Relaxed) + size > self.segment_limit {
            cells.empty_blocks();
        }
        Self::add(cells, &cells.index_bytes, size);
    }

    /// While the store, or the budget it shares, holds more than its limit: empties the segment that was used
    /// longest ago, never `keep`.
    fn shrink(&self, keep: &Arc<Cells>) {
        keep.sums.each().for_each(|ledger| ledger.shrink(keep));
    }
}

/// `segments.bin` of a packed store, as its segment readers share it: one place in the file pool, one open file
/// however many segments there are. The file grows while it is open (a commit appends to it), so what is compared
/// when the pool closed it and it is opened again is its identity and that it still holds what the reader needs.
pub(crate) struct PackFile<F: FsBase> {
    path: PathBuf,
    /// Device and inode of the file when the store was opened (`(0, 0)` where the platform has none).
    id: (u64, u64),
    slot: Arc<ReaderSlot<F>>,
    pool: Arc<FilePool<F>>,
}

impl<F: FsBase> PackFile<F> {
    /// The pack file at `path`, which had the identity `id` when its store was opened. It is opened by the first read.
    pub(crate) fn new(path: PathBuf, id: (u64, u64), pool: &Arc<FilePool<F>>) -> Arc<Self> {
        Arc::new(Self { path, id, slot: pool.register(), pool: Arc::clone(pool) })
    }
}

impl<F: FsBase> Drop for PackFile<F> {
    fn drop(&mut self) {
        self.pool.close(&self.slot);
    }
}

io_impl! {
impl<F> PackFile<F>, async pub(crate) trait PackFileAsync {
    /// The open pack file, opened again if the pool closed it. `least` is the length the caller needs it to have.
    fn handle(&self, fs: &F, least: u64) -> Result<Arc<Handle<F>>> {
        if let Some(handle) = self.pool.get(&self.slot) {
            return Ok(handle);
        }
        let file = aw!(fs.open(&self.path, OpenMode::Read))?;
        let stat = aw!(file.stat())?;
        if stat.id != self.id || stat.len < least {
            return Err(Error::Io(std::io::Error::other("segment file was replaced while the store was open")));
        }
        Ok(self.pool.insert(&self.slot, file))
    }
}
}

/// Reads rows of one segment file lazily, block by block. The file is opened through the store's [`FilePool`]; when the
/// pool has closed it, the next block read opens it again.
///
/// Decoded blocks are kept for reuse in one snapshot cell per block, without a lock ([`Cells`]), under the limits and
/// the choices of the [`StoreCache`] the reader was given (its own, with the default limit per segment, otherwise).
///
/// The rows are read through [`SegmentRows`]. With a blocking file system the reader itself is the source of the rows
/// and reads a block that is not cached; with an asynchronous one the rows are read from a [`Pinned`]
/// (`with_blocks`).
pub(crate) struct SegmentReader<F: FsBase> {
    fs: F,
    path: PathBuf,
    /// What identified the file when it was opened, checked when it is opened again.
    file_id: FileStat,
    slot: Arc<ReaderSlot<F>>,
    pool: Arc<FilePool<F>>,
    /// The pack file the segment is a part of, in a packed store: the file is then the pack's, with its place in the
    /// pool, and `path`, `file_id` and `slot` are not used.
    pack: Option<Arc<PackFile<F>>>,
    /// Where the segment starts in its file (0 in a file of its own) and how long it is. No read goes outside.
    base: u64,
    len: u64,
    index: Index,
    /// What the reader keeps for reuse.
    cells: Arc<Cells>,
    /// The limits and the sum that `cells` count against.
    cache: Arc<StoreCache>,
    /// How often the rows were evaluated over pinned blocks (every round of every `with_blocks`).
    #[cfg(test)]
    pub(crate) evaluations: AtomicU64,
}

impl<F: FsBase> Drop for SegmentReader<F> {
    fn drop(&mut self) {
        // the sums of the cache lose what this reader kept
        self.cells.empty();
        // a pack file is closed by its `PackFile`, when the last reader of the store is gone
        if self.pack.is_none() {
            self.pool.close(&self.slot);
        }
    }
}

/// The cells of a column block, from the bytes of the block (`rows` rows).
fn decode_column(raw: &[u8], rows: usize) -> Result<ColumnData> {
    let (&flags, rest) = raw.split_first().ok_or_else(|| Error::Corrupt("empty column block"))?;
    let bitmap_len = if flags == 1 { rows.div_ceil(8) } else { 0 };
    if flags > 1 || rest.len() != bitmap_len + 8 * rows {
        return Err(Error::Corrupt("column block size"));
    }
    let (bitmap, planes) = rest.split_at(bitmap_len);
    let mut cells = vec![0u64; rows];
    for (plane, bytes) in planes.chunks(rows.max(1)).enumerate().take(8) {
        for (cell, &byte) in cells.iter_mut().zip(bytes) {
            *cell |= u64::from(byte) << (8 * plane);
        }
    }
    Ok(ColumnData { cells, nulls: (flags == 1).then(|| bitmap.to_vec()) })
}

impl<F: FsBase> SegmentReader<F> {
    /// A reader of the segment with `index` that is `span` (offset, length) of its file, with a cache of its own.
    /// `place` is the file's place in its pool; `pack` the pack file, if the file is one.
    fn new(
        fs: &F,
        path: PathBuf,
        file_id: FileStat,
        place: (Arc<ReaderSlot<F>>, Arc<FilePool<F>>),
        pack: Option<Arc<PackFile<F>>>,
        span: (u64, u64),
        index: Index,
    ) -> Self {
        let cache = StoreCache::per_segment(DEFAULT_CACHE_BYTES);
        Self {
            fs: fs.clone(),
            path,
            file_id,
            slot: place.0,
            pool: place.1,
            pack,
            base: span.0,
            len: span.1,
            cells: cache.register(index.column_blocks.len(), index.heap_blocks.len()),
            cache,
            index,
            #[cfg(test)]
            evaluations: AtomicU64::new(0),
        }
    }

    /// Makes the reader keep its blocks under `cache` (the cache of its store) and not under one of its own. For a
    /// reader that has kept nothing yet.
    pub(crate) fn with_cache(mut self, cache: &Arc<StoreCache>) -> Self {
        self.cells.empty();
        self.cells = cache.register(self.index.column_blocks.len(), self.index.heap_blocks.len());
        self.cache = Arc::clone(cache);
        self
    }

    /// Sets how many bytes of decoded blocks the reader may keep (default 32 MiB), in a cache of its own.
    #[cfg(test)]
    pub(crate) fn with_own_cache(self, bytes: usize) -> Self {
        self.with_cache(&StoreCache::per_segment(bytes))
    }

    /// Number of rows.
    pub(crate) fn rows(&self) -> u64 {
        self.index.rows
    }

    /// Column blocks and row-heap blocks of the segment.
    #[cfg(test)]
    pub(crate) fn block_count(&self) -> usize {
        self.index.column_blocks.len() + self.index.heap_blocks.len()
    }

    /// Smallest and largest non-null cell of a column in a block, and the number of non-null cells.
    #[cfg(test)]
    pub(crate) fn column_block_stats(&self, block: u64, column: usize) -> (u64, u64, u32) {
        let cb = &self.index.column_blocks[block as usize * self.index.columns as usize + column];
        (cb.min, cb.max, cb.non_null)
    }

    /// The bytes of a block from what was read of the file: checked and decompressed.
    fn unpack(block: &BlockRef, comp: &[u8]) -> Result<Vec<u8>> {
        if xxh3(comp, 0) != block.checksum {
            return Err(Error::Corrupt("block checksum"));
        }
        crate::codec::decompress_exact(comp, u64::from(block.raw_len), crate::codec::MAX_BLOCK_RAW_BYTES, "block does not decompress")
    }

    /// Keeps a decoded block for reuse, under the limits of the cache (see [`StoreCache`]).
    fn remember<T>(&self, slot: &SnapshotOption<T>, value: Arc<T>, size: usize) {
        self.cache.count(&self.cells, size);
        slot.store_arc(value);
        self.cache.shrink(&self.cells);
    }

    /// Decodes the column block at `at` (`block * columns + column`) from its bytes and keeps it for reuse, if the
    /// cache keeps column blocks.
    fn keep_column(&self, at: usize, raw: &[u8]) -> Result<Arc<ColumnData>> {
        let block_rows = u64::from(self.index.block_rows);
        let block = (at / self.index.columns as usize) as u64;
        let rows = (self.index.rows - block * block_rows).min(block_rows) as usize;
        let data = Arc::new(decode_column(raw, rows)?);
        if self.cache.column_blocks {
            let size = data.cells.len() * 8 + data.nulls.as_ref().map_or(0, Vec::len);
            self.remember(&self.cells.columns[at], Arc::clone(&data), size);
        }
        Ok(data)
    }

    /// Keeps the bytes of the row-heap block `index` for reuse, if the cache keeps row-heap blocks.
    fn keep_heap(&self, index: usize, raw: Vec<u8>) -> Arc<Vec<u8>> {
        let data = Arc::new(raw);
        if self.cache.row_heap_blocks {
            self.remember(&self.cells.heap[index], Arc::clone(&data), data.len());
        }
        data
    }

    /// The index of the segment that was loaded on demand and is still kept.
    pub(crate) fn kept_index(&self) -> Option<Arc<SegmentIndex>> {
        self.cells.touch();
        self.cells.index.load()
    }

    /// Keeps an index that was loaded on demand, counted with the blocks of the segment and dropped with them. One
    /// that alone is larger than the limit of a segment is not kept: the caller has it, and the next query loads it
    /// again.
    pub(crate) fn keep_index(&self, index: &Arc<SegmentIndex>) {
        let size = index.held_bytes();
        if size <= self.cache.segment_limit {
            self.cache.count_index(&self.cells, size);
            self.cells.index.store_arc(Arc::clone(index));
            self.cache.shrink(&self.cells);
        }
    }
}

io_impl! {
impl<F> SegmentReader<F>, async pub(crate) trait SegmentReaderAsync {
    /// Opens a segment and verifies its header, footer and index. Its file stays open in `pool` until evicted.
    pub(crate) fn open(fs: &F, path: &Path, columns: usize, pool: &Arc<FilePool<F>>) -> Result<Self> {
        let file = aw!(fs.open(path, OpenMode::Read))?;
        let file_id = aw!(file.stat())?;
        let index = aw!(Self::read_index(&file, 0, file_id.len, columns))?;
        let slot = pool.register();
        pool.insert(&slot, file);
        Ok(Self::new(fs, path.to_path_buf(), file_id, (slot, Arc::clone(pool)), None, (0, file_id.len), index))
    }

    /// Opens the segment that is the `len` bytes at `offset` of the pack file `pack`, with the checks of
    /// [`SegmentReader::open`]. It has no file of its own: its reads go through the pack's.
    pub(crate) fn open_at(fs: &F, pack: &Arc<PackFile<F>>, offset: u64, len: u64, columns: usize) -> Result<Self> {
        let end = offset.checked_add(len).ok_or_else(|| Error::Corrupt("segment file is too short"))?;
        let handle = aw!(pack.handle(fs, end))?;
        let index = aw!(Self::read_index(&handle.file, offset, len, columns))?;
        let file_id = FileStat { len: 0, id: pack.id };
        let place = (Arc::clone(&pack.slot), Arc::clone(&pack.pool));
        Ok(Self::new(fs, pack.path.clone(), file_id, place, Some(Arc::clone(pack)), (offset, len), index))
    }

    /// Reads and checks the header, the footer and the index of the segment that is the `len` bytes at `base` of
    /// `file`.
    fn read_index(file: &F::File, base: u64, len: u64, columns: usize) -> Result<Index> {
        if len < MAGIC.len() as u64 + FOOTER_LEN {
            return Err(Error::Corrupt("segment file is too short"));
        }
        if aw!(file.read_exact_at(vec![0u8; MAGIC.len()], base))? != MAGIC {
            return Err(Error::Corrupt("segment magic"));
        }
        let footer = aw!(file.read_exact_at(vec![0u8; FOOTER_LEN as usize], base + (len - FOOTER_LEN)))?;
        let mut r = Reader::new(&footer);
        let (offset, comp_len, raw_len, checksum) = (r.u64()?, r.u32()?, r.u32()?, r.u64()?);
        if r.take(8)? != FOOTER_MAGIC || offset.checked_add(u64::from(comp_len)) != Some(len - FOOTER_LEN) {
            return Err(Error::Corrupt("segment footer"));
        }
        let comp = aw!(file.read_exact_at(vec![0u8; comp_len as usize], base + offset))?;
        if xxh3(&comp, 0) != checksum {
            return Err(Error::Corrupt("segment index checksum"));
        }
        let index = Index::decode(&crate::codec::decompress_exact(&comp, u64::from(raw_len), crate::codec::MAX_INDEX_RAW_BYTES, "segment index")?)?;
        if index.columns as usize != columns {
            return Err(Error::Corrupt("segment column count"));
        }
        Ok(index)
    }

    /// The open file of the segment, opened again if the pool closed it. A file that is gone fails with the error of
    /// opening it; a different file at the same path (another length or, on Unix, another inode) is an error too.
    /// A pack file may have grown: it is the same file if it has its identity and still holds this segment.
    fn handle(&self) -> Result<Arc<Handle<F>>> {
        if let Some(pack) = &self.pack {
            return aw!(pack.handle(&self.fs, self.base + self.len));
        }
        if let Some(handle) = self.pool.get(&self.slot) {
            return Ok(handle);
        }
        let file = aw!(self.fs.open(&self.path, OpenMode::Read))?;
        if aw!(file.stat())? != self.file_id {
            return Err(Error::Io(std::io::Error::other("segment file was replaced while the store was open")));
        }
        Ok(self.pool.insert(&self.slot, file))
    }

    /// Reads and checks every block of the segment.
    pub(crate) fn verify(&self) -> Result<()> {
        for entry in &self.index.column_blocks {
            aw!(self.read_block(&entry.block))?;
        }
        for (_, block) in &self.index.heap_blocks {
            aw!(self.read_block(block))?;
        }
        Ok(())
    }

    fn read_block(&self, block: &BlockRef) -> Result<Vec<u8>> {
        // A block lies before the footer of its segment. In a pack file the bytes after a segment are another
        // segment's: a damaged index must not make this reader read its neighbour.
        if block.offset.checked_add(u64::from(block.comp_len)).is_none_or(|end| end > self.len.saturating_sub(FOOTER_LEN)) {
            return Err(Error::Corrupt("block is outside its segment"));
        }
        // the handle keeps the file open for this read, whatever the pool does meanwhile
        let handle = aw!(self.handle())?;
        let comp = aw!(handle.file.read_exact_at(vec![0u8; block.comp_len as usize], self.base + block.offset))?;
        Self::unpack(block, &comp)
    }

    /// Reads the column block at `at` (`block * columns + column`) from the file and keeps it for reuse.
    fn load_column(&self, at: usize) -> Result<Arc<ColumnData>> {
        let raw = aw!(self.read_block(&self.index.column_blocks[at].block))?;
        self.keep_column(at, &raw)
    }

    /// Reads the row-heap block `index` from the file and keeps it for reuse.
    fn load_heap(&self, index: usize) -> Result<Arc<Vec<u8>>> {
        let raw = aw!(self.read_block(&self.index.heap_blocks[index].1))?;
        Ok(self.keep_heap(index, raw))
    }
}
}

/// The blocks one read has at hand: the last column block it read of each column and the last row-heap block. The
/// cells of a block that is kept are read without asking the cache of the reader and without touching a reference
/// count, which every reading thread would otherwise write for every cell.
///
/// It belongs to one read on one thread (it holds `Cell`s, so it is not `Sync`), and holds at most `columns + 1`
/// blocks besides what the cache holds, for as long as the read runs. A kept block is never stale: the blocks of a
/// segment do not change.
pub(crate) struct BlockMemo {
    /// By column: the place (`block * columns + column`) and the data of the block kept for that column.
    columns: Box<[Kept<ColumnData>]>,
    /// The number and the bytes of the row-heap block kept.
    heap: Kept<Vec<u8>>,
}

/// A place of a [`BlockMemo`]: the number of a block and the block, or nothing yet.
type Kept<T> = Cell<Option<(usize, Arc<T>)>>;

/// Runs `f` on the block `at`: the one kept in `cell` if it is that block, otherwise the one `fetch` gives, which is
/// kept from then on. If `fetch` fails, what was kept stays kept.
///
/// The entry is taken out of the cell for the call and put back after it: a call that comes from inside `f` finds the
/// cell empty and fetches, which is correct and only slower, where a `RefCell` would panic.
fn kept<T, U: ?Sized, R>(cell: &Kept<T>, at: usize, fetch: impl FnOnce() -> Result<Arc<T>>, f: impl FnOnce(&U) -> R) -> Result<R>
where
    T: AsRef<U>,
{
    let data = match cell.take() {
        Some((kept, data)) if kept == at => data,
        other => match fetch() {
            Ok(data) => data,
            Err(e) => {
                cell.set(other);
                return Err(e);
            }
        },
    };
    let result = f((*data).as_ref());
    cell.set(Some((at, data)));
    Ok(result)
}

impl AsRef<ColumnData> for ColumnData {
    fn as_ref(&self) -> &ColumnData {
        self
    }
}

impl BlockMemo {
    pub(crate) fn new(columns: usize) -> Self {
        Self { columns: (0..columns).map(|_| Cell::new(None)).collect(), heap: Cell::new(None) }
    }

    /// The memo of a read of a segment with `columns` columns: none for the read of one row or one value.
    fn for_read(prefetch: Prefetch, columns: usize) -> Option<Self> {
        (prefetch != Prefetch::Block).then(|| Self::new(columns))
    }

    /// Runs `f` on the column block at `at` of `column` (see [`kept`]).
    fn column<R>(
        &self,
        column: usize,
        at: usize,
        fetch: impl FnOnce() -> Result<Arc<ColumnData>>,
        f: impl FnOnce(&ColumnData) -> R,
    ) -> Result<R> {
        kept(&self.columns[column], at, fetch, f)
    }

    /// Runs `f` on the bytes of the row-heap block that `pick` names: `pick` is given the number of the block kept (if
    /// one is) and answers with the number of the block wanted. The kept block is used if it is that one; otherwise
    /// `fetch` gives it and it is kept from then on (see [`kept`]).
    fn heap<R>(
        &self,
        pick: impl FnOnce(Option<usize>) -> Result<usize>,
        fetch: impl FnOnce(usize) -> Result<Arc<Vec<u8>>>,
        f: impl FnOnce(usize, &[u8]) -> R,
    ) -> Result<R> {
        let entry = self.heap.take();
        let index = match pick(entry.as_ref().map(|(index, _)| *index)) {
            Ok(index) => index,
            Err(e) => {
                self.heap.set(entry);
                return Err(e);
            }
        };
        let data = match entry {
            Some((kept, data)) if kept == index => data,
            other => match fetch(index) {
                Ok(data) => data,
                Err(e) => {
                    self.heap.set(other);
                    return Err(e);
                }
            },
        };
        let result = f(index, &data);
        self.heap.set(Some((index, data)));
        Ok(result)
    }
}

/// The rows of a segment, read from its decoded blocks. Whoever implements it says where the blocks come from; the
/// reading is written once, here, and does no I/O of its own.
pub(crate) trait SegmentRows {
    /// The index of the segment: its rows and the places of its blocks.
    fn index(&self) -> &Index;

    /// The decoded column block at `at` (`block * columns + column`, in range).
    fn column_data(&self, at: usize) -> Result<Arc<ColumnData>>;

    /// The bytes of the row-heap block `index` (in range).
    fn heap_block(&self, index: usize) -> Result<Arc<Vec<u8>>>;

    /// The memo of this read, if it has one. Without one every cell asks [`SegmentRows::column_data`].
    fn memo(&self) -> Option<&BlockMemo> {
        None
    }

    /// Runs `f` on the decoded column block at `at` (`block * columns + column`, in range).
    fn with_column<R>(&self, at: usize, f: impl FnOnce(&ColumnData) -> R) -> Result<R> {
        match self.memo() {
            // a segment that has a column block has a column
            Some(memo) => memo.column(at % self.index().columns as usize, at, || self.column_data(at), f),
            None => Ok(f(&*self.column_data(at)?)),
        }
    }

    /// Runs `f` on the row-heap bytes from `offset` to the end of its block.
    fn with_heap_at<R>(&self, offset: u64, f: impl FnOnce(&[u8]) -> R) -> Result<R> {
        let corrupt = || Error::Corrupt("row heap offset");
        let blocks = &self.index().heap_blocks;
        // the last block that starts at or below `offset`
        let search = || blocks.partition_point(|(start, _)| *start <= offset).checked_sub(1).ok_or_else(corrupt);
        let read = |i: usize, block: &[u8]| {
            let pos = usize::try_from(offset - blocks[i].0).map_err(|_| corrupt())?;
            if pos > block.len() { Err(corrupt()) } else { Ok(f(&block[pos..])) }
        };
        match self.memo() {
            Some(memo) => {
                // The block that was read last holds most next entries: then there is no search. The test picks the
                // block the search picks.
                let pick = |kept: Option<usize>| match kept {
                    Some(i)
                        if blocks.get(i).is_some_and(|(start, _)| *start <= offset)
                            && blocks.get(i + 1).is_none_or(|(next, _)| offset < *next) =>
                    {
                        Ok(i)
                    }
                    _ => search(),
                };
                memo.heap(pick, |i| self.heap_block(i), read)?
            }
            None => {
                let i = search()?;
                read(i, &self.heap_block(i)?)
            }
        }
    }

    /// The cell of a row and whether it is null.
    fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)> {
        let index = self.index();
        if row >= index.rows || column >= index.columns as usize {
            return Err(Error::RowOutOfRange);
        }
        let block_rows = u64::from(index.block_rows);
        let i = (row % block_rows) as usize;
        self.with_column((row / block_rows) as usize * index.columns as usize + column, |data| (data.cells[i], data.is_null(i)))
    }

    /// Calls `f` with the row-heap bytes starting at the entry of a string cell.
    fn with_entry(&self, cell: u64, mut f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        self.with_heap_at(cell.checked_sub(1).ok_or_else(|| Error::Corrupt("row heap offset"))?, |tail| f(tail))?
    }

    /// Rows whose non-null cell in `column` lies in `lo..=hi`, skipping blocks by their minimum and maximum.
    fn range(&self, column: usize, lo: u64, hi: u64) -> Result<Vec<u32>> {
        let index = self.index();
        let columns = index.columns as usize;
        if column >= columns {
            return Err(Error::ColumnOutOfRange);
        }
        let block_rows = u64::from(index.block_rows);
        let mut rows = Vec::new();
        for block in 0..index.rows.div_ceil(block_rows) {
            let at = block as usize * columns + column;
            let stats = &index.column_blocks[at];
            if stats.non_null == 0 || stats.max < lo || stats.min > hi {
                continue;
            }
            self.with_column(at, |data| {
                for (i, &c) in data.cells.iter().enumerate() {
                    if !data.is_null(i) && (lo..=hi).contains(&c) {
                        rows.push((block * block_rows) as u32 + i as u32);
                    }
                }
            })?;
        }
        Ok(rows)
    }

    /// Whether a block of `column` can hold a non-null cell in `lo..=hi`, by the smallest and largest cell of each
    /// block: what [`SegmentRows::range`] skips blocks by. It reads no block.
    fn may_match_range(&self, column: usize, lo: u64, hi: u64) -> bool {
        let index = self.index();
        let columns = index.columns as usize;
        if column >= columns {
            return true; // `range` reports the error
        }
        index.column_blocks.iter().skip(column).step_by(columns).any(|b| b.non_null > 0 && b.max >= lo && b.min <= hi)
    }

    /// Reads one value.
    fn value(&self, schema: &Schema, words: &Words, row: u64, column: usize) -> Result<OwnedValue> {
        let ty = schema.columns().get(column).ok_or_else(|| Error::ColumnOutOfRange)?.ty;
        let (cell, null) = self.cell(row, column)?;
        if ty.is_variable() && !null {
            let offset = cell.checked_sub(1).ok_or_else(|| Error::Corrupt("row heap offset"))?;
            self.with_heap_at(offset, |tail| decode_value(ty, null, cell, tail, words))?
        } else {
            decode_value(ty, null, cell, &[], words)
        }
    }

    /// Writes the text of a string cell into `out`; `false` for null.
    fn write_string(&self, words: &Words, row: u64, column: usize, out: &mut impl bytes::BufMut) -> Result<bool> {
        let (cell, null) = self.cell(row, column)?;
        if null {
            return Ok(false);
        }
        let offset = cell.checked_sub(1).ok_or_else(|| Error::Corrupt("row heap offset"))?;
        self.with_heap_at(offset, |tail| crate::tokenizer::decode_with(words, tail, out))??;
        Ok(true)
    }

    /// Reads one row.
    fn row(&self, schema: &Schema, words: &Words, row: u64) -> Result<Vec<OwnedValue>> {
        (0..schema.len()).map(|column| self.value(schema, words, row, column)).collect()
    }
}

/// The rows of a segment as `with_blocks` hands them to a read on a blocking file system: through a [`BlockMemo`] for a
/// read that goes over many rows, and straight from the reader for the read of one row or one value, which has one
/// cell in each block it touches and would only pay for a memo (measured: 5% of a row read).
pub(crate) struct Memoized<'a, S: SegmentRows> {
    rows: &'a S,
    memo: Option<BlockMemo>,
}

impl<'a, S: SegmentRows> Memoized<'a, S> {
    pub(crate) fn new(rows: &'a S, prefetch: Prefetch) -> Self {
        Self { rows, memo: BlockMemo::for_read(prefetch, rows.index().columns as usize) }
    }
}

impl<S: SegmentRows> SegmentRows for Memoized<'_, S> {
    fn index(&self) -> &Index {
        self.rows.index()
    }

    fn column_data(&self, at: usize) -> Result<Arc<ColumnData>> {
        self.rows.column_data(at)
    }

    fn heap_block(&self, index: usize) -> Result<Arc<Vec<u8>>> {
        self.rows.heap_block(index)
    }

    fn memo(&self) -> Option<&BlockMemo> {
        self.memo.as_ref()
    }
}

impl<S: SegmentRows> RowSource for Memoized<'_, S> {
    fn row_count(&self) -> u64 {
        self.index().rows
    }

    fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)> {
        SegmentRows::cell(self, row, column)
    }

    fn with_entry(&self, cell: u64, f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        SegmentRows::with_entry(self, cell, f)
    }

    fn range(&self, column: usize, lo: u64, hi: u64) -> Result<Vec<u32>> {
        SegmentRows::range(self, column, lo, hi)
    }

    fn may_match_range(&self, column: usize, lo: u64, hi: u64) -> bool {
        SegmentRows::may_match_range(self, column, lo, hi)
    }
}

/// With a blocking file system the reader is the source of its rows: a block that is not cached is read on the spot.
impl<F: FileSystem> SegmentRows for SegmentReader<F> {
    fn index(&self) -> &Index {
        &self.index
    }

    fn column_data(&self, at: usize) -> Result<Arc<ColumnData>> {
        match self.cells.columns[at].load() {
            Some(data) => Ok(data),
            None => self.load_column(at),
        }
    }

    fn heap_block(&self, index: usize) -> Result<Arc<Vec<u8>>> {
        match self.cells.heap[index].load() {
            Some(data) => Ok(data),
            None => self.load_heap(index),
        }
    }
}

/// How a read over a [`Pinned`] goes on when a block is missing, and how much is loaded then. A blocking reader reads
/// block by block and ignores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Prefetch {
    /// The read ends at the first missing block, and that block is loaded: for the read of a row.
    Block,
    /// For a query. A missing column block ends the round and brings every block of its column (a filter goes through
    /// its column). A missing row-heap block does not end the round: its entry is skipped (see
    /// [`RowSource::skipped`]) and the round goes on, so that it finds every row-heap block the query needs; they are
    /// loaded together. Ending the round at each of them would evaluate the segment once per row-heap block.
    Column,
    /// As [`Prefetch::Column`], and the first missing block brings every block of the segment: for what reads all of
    /// it (the build of an index).
    All,
}

/// The rows of a segment for a read that must not do I/O (the asynchronous path, decision D6 of the 0.4.0 plan): the
/// blocks it gives are those this read has loaded (pinned) and those in the cache of the reader. A block that is in
/// neither is noted as missing; the caller loads what was noted with [`Pinned::load`] and runs the read again
/// (`with_blocks`). Whether a block was missed is told by these notes alone, never by the kind of an error.
///
/// The pins are needed besides the cache: the cache may drop a block between its load and the next round (its limit
/// may even be zero), and a read that held nothing would then never end.
pub(crate) struct Pinned<'a, F: FsBase> {
    reader: &'a SegmentReader<F>,
    /// By the place of the block, as `SegmentReader::columns`.
    columns: Vec<Option<Arc<ColumnData>>>,
    /// By the number of the block, as `SegmentReader::heap`.
    heap: Vec<Option<Arc<Vec<u8>>>>,
    /// The first column block (its place) the current round could not get.
    missing_column: Cell<Option<usize>>,
    /// The row-heap blocks the current round could not get, by the number of the block.
    missing_heap: Box<[Cell<bool>]>,
    /// How often the current round was refused a block.
    misses: Cell<u64>,
    prefetch: Prefetch,
    /// The blocks the read is in: cells of them cost no reference count (the pins stay what holds the blocks). None
    /// for the read of one row.
    memo: Option<BlockMemo>,
}

impl<'a, F: FsBase> Pinned<'a, F> {
    fn new(reader: &'a SegmentReader<F>, prefetch: Prefetch) -> Self {
        Self {
            reader,
            columns: vec![None; reader.cells.columns.len()],
            heap: vec![None; reader.cells.heap.len()],
            missing_column: Cell::new(None),
            missing_heap: reader.cells.heap.iter().map(|_| Cell::new(false)).collect(),
            misses: Cell::new(0),
            prefetch,
            memo: BlockMemo::for_read(prefetch, reader.index.columns as usize),
        }
    }

    /// What a read gets in place of a block that is not here. The caller of the read looks at the notes, not at this
    /// error, so an error of the file system with the same kind is never taken for a miss.
    fn miss<T>(&self) -> Result<T> {
        self.misses.set(self.misses.get() + 1);
        Err(Error::Io(std::io::ErrorKind::WouldBlock.into()))
    }
}

impl<F: FsBase> SegmentRows for Pinned<'_, F> {
    fn index(&self) -> &Index {
        &self.reader.index
    }

    fn column_data(&self, at: usize) -> Result<Arc<ColumnData>> {
        if let Some(data) = &self.columns[at] {
            return Ok(Arc::clone(data));
        }
        if let Some(data) = self.reader.cells.columns[at].load() {
            return Ok(data);
        }
        if self.missing_column.get().is_none() {
            self.missing_column.set(Some(at));
        }
        self.miss()
    }

    fn heap_block(&self, index: usize) -> Result<Arc<Vec<u8>>> {
        if let Some(data) = &self.heap[index] {
            return Ok(Arc::clone(data));
        }
        if let Some(data) = self.reader.cells.heap[index].load() {
            return Ok(data);
        }
        self.missing_heap[index].set(true);
        self.miss()
    }

    fn memo(&self) -> Option<&BlockMemo> {
        self.memo.as_ref()
    }

    /// As the provided one, but a query does not end at an entry whose row-heap block is missing: `f` is not called
    /// for it, and the round goes on (see [`Prefetch::Column`]).
    fn with_entry(&self, cell: u64, mut f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let misses = self.misses.get();
        match self.with_heap_at(cell.checked_sub(1).ok_or_else(|| Error::Corrupt("row heap offset"))?, |tail| f(tail)) {
            Ok(result) => result,
            Err(_) if self.prefetch != Prefetch::Block && self.misses.get() != misses => Ok(()),
            Err(e) => Err(e),
        }
    }
}

impl<F: AsyncFileSystem> Pinned<'_, F> {
    /// Pins the column block at `at`, from the cache or the file.
    async fn pin_column(&mut self, at: usize) -> Result<()> {
        if self.columns[at].is_none() {
            let data = match self.reader.cells.columns[at].load() {
                Some(data) => data,
                None => self.reader.load_column(at).await?,
            };
            self.columns[at] = Some(data);
        }
        Ok(())
    }

    /// Pins the row-heap block `index`, from the cache or the file.
    async fn pin_heap(&mut self, index: usize) -> Result<()> {
        if self.heap[index].is_none() {
            let data = match self.reader.cells.heap[index].load() {
                Some(data) => data,
                None => self.reader.load_heap(index).await?,
            };
            self.heap[index] = Some(data);
        }
        Ok(())
    }

    /// Whether the round that just ended was refused a block: its result is then not to be used.
    fn missed(&self) -> bool {
        self.misses.get() > 0
    }

    /// Loads the blocks the round missed and what the [`Prefetch`] of this read brings with them, and clears the
    /// notes for the next round. A block that was noted is not pinned (a pinned block is never refused), so every call
    /// after a round that missed pins at least one more block.
    async fn load(&mut self) -> Result<()> {
        let column = self.missing_column.take();
        self.misses.set(0);
        if self.prefetch == Prefetch::All {
            self.missing_heap.iter().for_each(|missing| missing.set(false));
            for at in 0..self.columns.len() {
                self.pin_column(at).await?;
            }
            for index in 0..self.heap.len() {
                self.pin_heap(index).await?;
            }
            return Ok(());
        }
        match column {
            Some(at) if self.prefetch == Prefetch::Column => {
                // a segment that has a column block has a column
                let columns = self.reader.index.columns as usize;
                for at in (at % columns..self.columns.len()).step_by(columns) {
                    self.pin_column(at).await?;
                }
            }
            Some(at) => self.pin_column(at).await?,
            None => {}
        }
        for index in 0..self.heap.len() {
            if self.missing_heap[index].replace(false) {
                self.pin_heap(index).await?;
            }
        }
        Ok(())
    }
}

impl<F: FileSystem> SegmentReader<F> {
    /// Runs `read` on the rows of the segment. With a blocking file system that is all: `read` reads the blocks it
    /// needs as it goes. The asynchronous version of this function ([`SegmentReaderPinned`]) is where the two differ.
    pub(crate) fn with_blocks<R>(&self, prefetch: Prefetch, mut read: impl FnMut(&Memoized<'_, Self>) -> Result<R>) -> Result<R> {
        self.cells.touch();
        read(&Memoized::new(self, prefetch))
    }
}

/// `SegmentReader::with_blocks` for an asynchronous file system: the one function of the read path that is written
/// twice, because here the two paths differ in what they do, not only in where they wait.
pub(crate) trait SegmentReaderPinned<F: AsyncFileSystem> {
    /// Runs `read` on the rows of the segment, over the blocks that are pinned or cached; when it missed a block, loads
    /// it (see [`Prefetch`]) and runs `read` again from the start. `read` must therefore be free to run more than
    /// once. It runs at most once more than the segment has blocks: every load pins at least one more block.
    ///
    /// An error of the file system ends the loop and is returned, whatever its kind: only the notes of the `Pinned`
    /// say that a block was missed. They are looked at after a successful `read` too, because `read` may have gone on
    /// after a block it could not get.
    async fn with_blocks<R>(&self, prefetch: Prefetch, read: impl FnMut(&Pinned<'_, F>) -> Result<R>) -> Result<R>;
}

impl<F: AsyncFileSystem> SegmentReaderPinned<F> for SegmentReader<F> {
    async fn with_blocks<R>(&self, prefetch: Prefetch, mut read: impl FnMut(&Pinned<'_, F>) -> Result<R>) -> Result<R> {
        self.cells.touch();
        let mut pins = Pinned::new(self, prefetch);
        loop {
            #[cfg(test)]
            self.evaluations.fetch_add(1, Ordering::Relaxed);
            let result = read(&pins);
            if !pins.missed() {
                return result;
            }
            pins.load().await?;
        }
    }
}

impl<F: FileSystem> RowSource for SegmentReader<F> {
    fn row_count(&self) -> u64 {
        self.rows()
    }

    fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)> {
        SegmentRows::cell(self, row, column)
    }

    fn with_entry(&self, cell: u64, f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        SegmentRows::with_entry(self, cell, f)
    }

    fn range(&self, column: usize, lo: u64, hi: u64) -> Result<Vec<u32>> {
        SegmentRows::range(self, column, lo, hi)
    }

    fn may_match_range(&self, column: usize, lo: u64, hi: u64) -> bool {
        SegmentRows::may_match_range(self, column, lo, hi)
    }
}

impl<F: FsBase> RowSource for Pinned<'_, F> {
    fn row_count(&self) -> u64 {
        self.reader.rows()
    }

    fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)> {
        SegmentRows::cell(self, row, column)
    }

    fn with_entry(&self, cell: u64, f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        SegmentRows::with_entry(self, cell, f)
    }

    fn range(&self, column: usize, lo: u64, hi: u64) -> Result<Vec<u32>> {
        SegmentRows::range(self, column, lo, hi)
    }

    fn may_match_range(&self, column: usize, lo: u64, hi: u64) -> bool {
        SegmentRows::may_match_range(self, column, lo, hi)
    }

    fn skipped(&self) -> u64 {
        self.misses.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dataframe::{DataFrame, DataFrameOptions};
    use crate::fs::StdFs;
    use crate::schema::Column;
    use crate::types::{ColumnType, Value};
    use std::sync::Arc;

    fn words() -> Arc<Words> {
        Words::new(1 << 20)
    }

    /// A crafted index whose block count wraps (`rows` x `columns` past `u64`) or whose rows do not fit a `u32` is
    /// `Corrupt`: a wrapped product once matched a short block table, and later lookups ran past its end.
    #[test]
    fn an_index_whose_block_count_wraps_is_corrupt() {
        let block = || BlockRef { offset: 0, comp_len: 0, raw_len: 9, checksum: 0 }; // one row, no nulls
        let column = || ColumnBlock { block: block(), min: 0, max: 0, non_null: 0 };
        let index = |rows: u64| Index { rows, block_rows: 1, columns: 2, column_blocks: vec![column(), column()], heap_blocks: Vec::new() };
        assert!(Index::decode(&index(1).encode()).is_ok());
        let mut bomb = index(1);
        bomb.column_blocks[1].block.raw_len = u32::MAX; // a frame that really expands to 4 GiB would pass zstd
        assert!(matches!(Index::decode(&bomb.encode()), Err(Error::Corrupt("column block size"))));
        for rows in [(1 << 63) + 1, u64::from(u32::MAX) + 1, u64::MAX] {
            assert!(matches!(Index::decode(&index(rows).encode()), Err(Error::Corrupt(_))), "{rows}");
        }
    }

    /// A row-heap block is the heap from its start to the start of the next block, and the last one is capped: a header
    /// that states another size is refused whatever the frame holds (a frame that really expands to 4 GiB would pass zstd).
    #[test]
    fn a_row_heap_block_of_another_size_than_the_table_says_is_corrupt() {
        let block = |raw_len: u32| BlockRef { offset: 0, comp_len: 0, raw_len, checksum: 0 };
        let index =
            |heap_blocks: Vec<(u64, BlockRef)>| Index { rows: 0, block_rows: 1, columns: 0, column_blocks: Vec::new(), heap_blocks };
        let refused = |heap_blocks| matches!(Index::decode(&index(heap_blocks).encode()), Err(Error::Corrupt("row heap block size")));
        assert!(Index::decode(&index(vec![(0, block(10)), (10, block(7))]).encode()).is_ok());
        assert!(Index::decode(&index(Vec::new()).encode()).is_ok());
        assert!(refused(vec![(0, block(11)), (10, block(7))]), "the first block is longer than the heap up to the next");
        assert!(refused(vec![(0, block(9)), (10, block(7))]), "and shorter");
        assert!(refused(vec![(5, block(10))]), "the heap starts at 0");
        assert!(refused(vec![(10, block(10)), (0, block(10))]), "starts do not go back");
        assert!(refused(vec![(0, block(u32::MAX))]), "the last block states 4 GiB");
        let cap = crate::codec::MAX_BLOCK_RAW_BYTES as u32;
        assert!(Index::decode(&index(vec![(0, block(cap))]).encode()).is_ok());
        assert!(refused(vec![(0, block(cap + 1))]));
    }

    fn schema() -> Schema {
        Schema::new(vec![
            Column::new("id", ColumnType::I64),
            Column::new("score", ColumnType::F64),
            Column::new("msg", ColumnType::String),
            Column::new("raw", ColumnType::Blob),
            Column::new("flag", ColumnType::Bool),
        ])
        .unwrap()
    }

    fn filled(shared: &Arc<Words>, rows: i64) -> DataFrame {
        let options = DataFrameOptions { row_heap_block_bytes: 200, ..DataFrameOptions::default() };
        let frame = DataFrame::with_options(schema(), shared.clone(), options);
        for i in 0..rows {
            let msg = format!("message number {} says hello to {}", i % 7, i);
            let null = i % 5 == 0;
            let blob = [i as u8; 3];
            let row = [
                Value::I64(i - 50),
                if null { Value::Null } else { Value::F64(i as f64 / 4.0) },
                if i % 11 == 0 { Value::Null } else { Value::Str(&msg) },
                Value::Blob(&blob),
                Value::Bool(i % 2 == 0),
            ];
            frame.push_row(&row).unwrap();
        }
        frame
    }

    fn pool() -> Arc<FilePool<StdFs>> {
        FilePool::new(DEFAULT_MAX_OPEN_SEGMENTS)
    }

    fn write(frame: &DataFrame, dir: &Path, block_rows: usize) -> std::path::PathBuf {
        let path = dir.join("a.seg");
        let bytes = frame.with_inner(|inner| encode_segment(inner, WriteOptions { block_rows, zstd_level: 3 })).unwrap();
        crate::fs::FsExt::write_new_file(&StdFs, &path, bytes).unwrap();
        path
    }

    #[test]
    #[cfg_attr(miri, ignore = "real files and zstd (C code): Miri runs neither")]
    fn round_trips_across_many_blocks() {
        let shared = words();
        let frame = filled(&shared, 1000);
        let dir = tempfile::tempdir().unwrap();
        let path = write(&frame, dir.path(), 64);
        let reader = SegmentReader::open(&StdFs, &path, 5, &pool()).unwrap();
        assert_eq!(reader.rows(), 1000);
        let store = &shared;
        for row in (0..1000).chain([999, 0, 500]) {
            assert_eq!(reader.row(frame.schema(), store, row).unwrap(), frame.row(row).unwrap(), "row {row}");
        }
        let mut out = bytes::BytesMut::new();
        assert!(reader.write_string(store, 1, 2, &mut out).unwrap());
        assert_eq!(&out[..], b"message number 1 says hello to 1");
        assert!(!reader.write_string(store, 0, 2, &mut out).unwrap());
        assert!(matches!(reader.value(frame.schema(), store, 1000, 0), Err(Error::RowOutOfRange)));
    }

    #[test]
    #[cfg_attr(miri, ignore = "real files and zstd (C code): Miri runs neither")]
    fn min_max_and_null_counts_are_recorded_per_block() {
        let shared = words();
        let frame = filled(&shared, 100);
        let dir = tempfile::tempdir().unwrap();
        let reader = SegmentReader::open(&StdFs, &write(&frame, dir.path(), 40), 5, &pool()).unwrap();
        let (min, max, non_null) = reader.column_block_stats(1, 0); // ids 40..79 are -10..29
        assert_eq!((min, max, non_null), (crate::cell::from_signed(-10), crate::cell::from_signed(29), 40));
        let (_, _, score_non_null) = reader.column_block_stats(0, 1); // rows 0, 5, 10, ... are null
        assert_eq!(score_non_null, 32);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real files and zstd (C code): Miri runs neither")]
    fn empty_and_all_null_segments() {
        let shared = words();
        let dir = tempfile::tempdir().unwrap();
        let empty = DataFrame::new(schema(), shared.clone());
        let reader = SegmentReader::open(&StdFs, &write(&empty, dir.path(), 64), 5, &pool()).unwrap();
        assert_eq!(reader.rows(), 0);
        let nulls = DataFrame::new(schema(), shared.clone());
        nulls.push_row(&[Value::Null, Value::Null, Value::Null, Value::Null, Value::Null]).unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        let reader = SegmentReader::open(&StdFs, &write(&nulls, dir2.path(), 64), 5, &pool()).unwrap();
        let store = &shared;
        assert_eq!(reader.row(nulls.schema(), store, 0).unwrap(), vec![OwnedValue::Null; 5]);
        assert_eq!(reader.column_block_stats(0, 2), (0, 0, 0));
    }

    #[test]
    #[cfg_attr(miri, ignore = "real files and zstd (C code): Miri runs neither")]
    fn corruption_is_detected() {
        let shared = words();
        let frame = filled(&shared, 300);
        let dir = tempfile::tempdir().unwrap();
        let path = write(&frame, dir.path(), 64);
        let good = std::fs::read(&path).unwrap();
        let store = &shared;

        // a flipped byte inside a data block is caught by that block's checksum when it is read
        let mut bad = good.clone();
        bad[100] ^= 0xff;
        std::fs::write(&path, &bad).unwrap();
        let reader = SegmentReader::open(&StdFs, &path, 5, &pool()).unwrap();
        let all_ok = (0..300).all(|row| reader.row(frame.schema(), store, row).is_ok());
        assert!(!all_ok);

        // damage to the index, the footer or the length is caught when opening
        for position in [good.len() - 1, good.len() - 20, good.len() - 40] {
            let mut bad = good.clone();
            bad[position] ^= 0x55;
            std::fs::write(&path, &bad).unwrap();
            assert!(SegmentReader::open(&StdFs, &path, 5, &pool()).is_err(), "byte {position}");
        }
        std::fs::write(&path, &good[..good.len() - 5]).unwrap();
        assert!(SegmentReader::open(&StdFs, &path, 5, &pool()).is_err());
        std::fs::write(&path, &good).unwrap();
        assert!(SegmentReader::open(&StdFs, &path, 4, &pool()).is_err()); // wrong column count
        assert!(SegmentReader::open(&StdFs, &path, 5, &pool()).is_ok());
    }

    #[test]
    #[cfg_attr(miri, ignore = "real files and zstd (C code): Miri runs neither")]
    fn readers_reopen_files_closed_by_the_pool() {
        let shared = words();
        let frame = filled(&shared, 300);
        let dirs: Vec<_> = (0..5).map(|_| tempfile::tempdir().unwrap()).collect();
        let pool = FilePool::<StdFs>::new(2);
        let readers: Vec<_> = dirs.iter().map(|d| SegmentReader::open(&StdFs, &write(&frame, d.path(), 32), 5, &pool).unwrap()).collect();
        assert_eq!(pool.open_files(), 2);
        let store = &shared;
        for round in 0..3 {
            for (i, reader) in readers.iter().enumerate() {
                // a fresh reader of the same file has an empty cache, so every block read goes to the file
                let fresh = SegmentReader::open(&StdFs, &dirs[i].path().join("a.seg"), 5, &pool).unwrap().with_own_cache(0);
                for row in (round..300).step_by(37) {
                    assert_eq!(reader.row(frame.schema(), store, row).unwrap(), frame.row(row).unwrap());
                    assert_eq!(fresh.row(frame.schema(), store, row).unwrap(), frame.row(row).unwrap());
                    assert!(pool.open_files() <= 2);
                }
            }
        }
        drop(readers);
        assert!(pool.open_files() <= 2);
        pool.set_limit(1);
        assert!(pool.open_files() <= 1);
        let reader = SegmentReader::open(&StdFs, &dirs[0].path().join("a.seg"), 5, &pool).unwrap();
        drop(reader);
        assert_eq!(pool.open_files(), 0, "a dropped reader closes its file");
    }

    #[test]
    #[cfg_attr(miri, ignore = "real files and zstd (C code): Miri runs neither")]
    fn a_missing_or_replaced_file_fails_after_eviction() {
        let shared = words();
        let frame = filled(&shared, 300);
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let pool = FilePool::<StdFs>::new(1);
        let first = SegmentReader::open(&StdFs, &write(&frame, a.path(), 32), 5, &pool).unwrap().with_own_cache(0);
        let second = SegmentReader::open(&StdFs, &write(&frame, b.path(), 32), 5, &pool).unwrap().with_own_cache(0);
        let store = &shared;
        assert!(first.row(frame.schema(), store, 1).is_ok());
        assert!(second.row(frame.schema(), store, 1).is_ok()); // closes the file of `first`

        std::fs::remove_file(a.path().join("a.seg")).unwrap();
        let err = first.row(frame.schema(), store, 2).unwrap_err();
        assert!(matches!(&err, Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound), "{err:?}");
        assert!(second.row(frame.schema(), store, 2).is_ok());

        // a different file under the same name is not read in place of the old one
        let other = filled(&shared, 299);
        write(&other, a.path(), 32);
        assert!(matches!(first.row(frame.schema(), store, 2), Err(Error::Io(_))));
        assert!(second.row(frame.schema(), store, 3).is_ok());
    }

    // -----------------------------------------------------------------------------------------------------------------
    // The block cache and the file pool under several threads. One race per test, sized for Miri (`just miri` tries
    // several schedules of each) and run in full natively. Miri runs neither real files nor zstd, so these use a file
    // system in memory and, where Miri runs them, readers put together by hand whose blocks are kept as decoded.

    const fn sized(native: usize, miri: usize) -> usize {
        if cfg!(miri) { miri } else { native }
    }

    /// The files of a [`MemFs`] by path: the identity and the bytes of each.
    type MemFiles = std::collections::HashMap<PathBuf, (u64, Arc<Vec<u8>>)>;

    /// Files in memory. A file put again under the same path is another file (another identity).
    #[derive(Clone, Default)]
    struct MemFs {
        files: Arc<std::sync::Mutex<MemFiles>>,
        opened: Arc<AtomicUsize>,
    }

    struct MemFile {
        id: u64,
        bytes: Arc<Vec<u8>>,
    }

    impl MemFs {
        fn put(&self, path: &Path, bytes: Vec<u8>) {
            let mut files = self.files.lock().unwrap();
            let id = files.len() as u64 + 1;
            files.insert(path.to_path_buf(), (id, Arc::new(bytes)));
        }
    }

    fn unsupported<T>() -> std::io::Result<T> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    impl FileHandle for MemFile {
        fn read_exact_at(&self, mut buf: Vec<u8>, offset: u64) -> std::io::Result<Vec<u8>> {
            let end = offset as usize + buf.len();
            buf.copy_from_slice(self.bytes.get(offset as usize..end).ok_or(std::io::ErrorKind::UnexpectedEof)?);
            Ok(buf)
        }

        fn write_all_at(&self, _: Vec<u8>, _: u64) -> std::io::Result<Vec<u8>> {
            unsupported()
        }

        fn stat(&self) -> std::io::Result<FileStat> {
            Ok(FileStat { len: self.bytes.len() as u64, id: (0, self.id) })
        }

        fn set_len(&self, _: u64) -> std::io::Result<()> {
            unsupported()
        }

        fn sync_all(&self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl FsBase for MemFs {
        type File = MemFile;
    }

    impl FileSystem for MemFs {
        fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<MemFile> {
            assert_eq!(mode, OpenMode::Read, "a segment reader only reads");
            let (id, bytes) = self.files.lock().unwrap().get(path).cloned().ok_or(std::io::ErrorKind::NotFound)?;
            self.opened.fetch_add(1, Ordering::Relaxed);
            Ok(MemFile { id, bytes })
        }

        fn read(&self, _: &Path) -> std::io::Result<Vec<u8>> {
            unsupported()
        }

        fn rename(&self, _: &Path, _: &Path) -> std::io::Result<()> {
            unsupported()
        }

        fn remove_file(&self, _: &Path) -> std::io::Result<()> {
            unsupported()
        }

        fn create_dir_all(&self, _: &Path) -> std::io::Result<()> {
            unsupported()
        }

        fn read_dir(&self, _: &Path) -> std::io::Result<Vec<std::ffi::OsString>> {
            unsupported()
        }

        fn stat(&self, _: &Path) -> std::io::Result<Option<FileStat>> {
            unsupported()
        }

        fn sync_dir(&self, _: &Path) -> std::io::Result<()> {
            unsupported()
        }
    }

    /// Rows of a block of a reader made by [`bare_reader`].
    const BARE_ROWS: usize = 8;

    /// A reader of `blocks` column blocks (one column) and as many row-heap blocks, made without a segment file to
    /// decode: its file holds 64 times the byte `tag`, and its blocks are given to it with [`keep_block`].
    fn bare_reader(fs: &MemFs, pool: &Arc<FilePool<MemFs>>, tag: u8, blocks: usize) -> SegmentReader<MemFs> {
        let path = PathBuf::from(format!("{tag}.seg"));
        fs.put(&path, vec![tag; 64]);
        let file = fs.open(&path, OpenMode::Read).unwrap();
        let file_id = FileHandle::stat(&file).unwrap();
        let block = BlockRef { offset: 0, comp_len: 0, raw_len: 0, checksum: 0 };
        let index = Index {
            rows: (blocks * BARE_ROWS) as u64,
            block_rows: BARE_ROWS as u32,
            columns: 1,
            column_blocks: vec![ColumnBlock { block, min: 0, max: u64::MAX, non_null: BARE_ROWS as u32 }; blocks],
            heap_blocks: (0..blocks).map(|i| (i as u64 * 100, block)).collect(),
        };
        let slot = pool.register();
        pool.insert(&slot, file);
        SegmentReader::new(fs, path, file_id, (slot, Arc::clone(pool)), None, (0, 64), index)
    }

    /// The cell of every row of column block `at` of a bare reader.
    fn bare_cell(at: usize) -> u64 {
        0x0102_0304_0506_0708 * (at as u64 + 1)
    }

    /// What a read of column block `at` does after the file gave its bytes: decodes them and keeps the block.
    fn keep_block(reader: &SegmentReader<MemFs>, at: usize) -> Arc<ColumnData> {
        let mut raw = vec![0u8];
        (0..8).for_each(|plane| raw.extend(std::iter::repeat_n((bare_cell(at) >> (8 * plane)) as u8, BARE_ROWS)));
        reader.keep_column(at, &raw).unwrap()
    }

    fn assert_block(data: &ColumnData, at: usize) {
        assert_eq!(data.cells, [bare_cell(at); BARE_ROWS], "column block {at}");
    }

    /// Files that slots of the pool hold now.
    fn pooled_files(pool: &FilePool<MemFs>) -> usize {
        pool.readers.load().iter().filter_map(Weak::upgrade).filter(|slot| slot.file.is_some()).count()
    }

    #[test]
    fn a_memo_fetches_a_block_once_and_keeps_it_after_a_failed_fetch() {
        let memo = BlockMemo::new(2);
        let fetched = Cell::new(0);
        let block = |fill: u64| {
            fetched.set(fetched.get() + 1);
            Ok(Arc::new(ColumnData { cells: vec![fill; 4], nulls: None }))
        };
        assert_eq!(memo.column(0, 0, || block(7), |data| data.cells[1]).unwrap(), 7);
        assert_eq!(memo.column(0, 0, || block(8), |data| data.cells[1]).unwrap(), 7, "the kept block, not a new one");
        assert_eq!(fetched.get(), 1);
        // another column has its own place; another block of the same column replaces the kept one
        assert_eq!(memo.column(1, 1, || block(9), |data| data.cells[0]).unwrap(), 9);
        assert_eq!(memo.column(0, 0, || block(8), |data| data.cells[0]).unwrap(), 7);
        assert_eq!(fetched.get(), 2);
        // a fetch that fails loses nothing
        let failed = memo.column(0, 2, || Err(Error::Corrupt("gone")), |data: &ColumnData| data.cells[0]);
        assert!(matches!(failed, Err(Error::Corrupt("gone"))));
        assert_eq!(memo.column(0, 0, || block(8), |data| data.cells[0]).unwrap(), 7);
        assert_eq!(fetched.get(), 2);
        assert_eq!(memo.column(0, 2, || block(5), |data| data.cells[0]).unwrap(), 5);
        assert_eq!(memo.column(0, 0, || block(6), |data| data.cells[0]).unwrap(), 6, "block 0 was replaced by block 2");
        // a call from inside a call finds the place empty and fetches: no panic, the right block
        let nested =
            memo.column(1, 1, || block(1), |outer| outer.cells[0] + memo.column(1, 1, || block(3), |inner| inner.cells[0]).unwrap());
        assert_eq!(nested.unwrap(), 9 + 3);
        // the row heap: one place, and its number can be asked for
        let first = memo.heap(|kept| Ok(kept.unwrap_or(4)), |_| Ok(Arc::new(vec![1, 2, 3])), |index, bytes| (index, bytes.len()));
        assert_eq!(first.unwrap(), (4, 3));
        let again = memo.heap(|kept| Ok(kept.unwrap_or(0)), |_| Ok(Arc::new(vec![1])), |index, bytes| (index, bytes.len()));
        assert_eq!(again.unwrap(), (4, 3), "the kept block was offered and used");
        let refused = memo.heap(|_| Err(Error::Corrupt("nowhere")), |_| Ok(Arc::new(vec![1])), |_, bytes| bytes.len());
        assert!(matches!(refused, Err(Error::Corrupt("nowhere"))));
        let other = memo.heap(|_| Ok(5), |_| Err(Error::Corrupt("gone")), |_, bytes: &[u8]| bytes.len());
        assert!(matches!(other, Err(Error::Corrupt("gone"))));
        let kept = memo.heap(|kept| Ok(kept.unwrap_or(0)), |_| Ok(Arc::new(vec![1])), |index, bytes| (index, bytes.len()));
        assert_eq!(kept.unwrap(), (4, 3), "neither failure lost the kept block");
        // the read of one row has no memo
        assert!(BlockMemo::for_read(Prefetch::Block, 2).is_none() && BlockMemo::for_read(Prefetch::Column, 2).is_some());
    }

    #[test]
    fn cells_read_through_a_memo_are_those_of_the_blocks() {
        let (fs, pool) = (MemFs::default(), FilePool::new(4));
        let reader = bare_reader(&fs, &pool, 1, 3);
        (0..3).for_each(|at| _ = keep_block(&reader, at));
        let rows = BARE_ROWS as u64;
        let order = [0, 1, rows, 0, 2 * rows + 1, rows + 1, 3 * rows - 1, 0];
        let read = reader
            .with_blocks(Prefetch::Block, |blocks| order.iter().map(|&row| SegmentRows::cell(blocks, row, 0)).collect::<Result<Vec<_>>>());
        let expected: Vec<(u64, bool)> = order.iter().map(|&row| (bare_cell((row / rows) as usize), false)).collect();
        assert_eq!(read.unwrap(), expected);
        // the memo holds a block for its read only: with the cache emptied, the next read finds nothing
        reader.cells.columns.iter().for_each(|cell| drop(cell.take()));
        let missing = reader.with_blocks(Prefetch::Block, |blocks| SegmentRows::cell(blocks, 0, 0));
        assert!(missing.is_err(), "a bare reader has no file to read the block from");
    }

    #[test]
    #[cfg_attr(miri, ignore = "real files and zstd (C code): Miri runs neither")]
    fn a_memo_gives_the_rows_the_reader_gives() {
        let shared = words();
        let frame = filled(&shared, 600);
        let dir = tempfile::tempdir().unwrap();
        let path = write(&frame, dir.path(), 64);
        // with no cache at all, so that every block a read has comes from its memo or the file
        for (limit, prefetch) in [(DEFAULT_CACHE_BYTES, Prefetch::Block), (0, Prefetch::Column), (0, Prefetch::Block)] {
            let reader = SegmentReader::open(&StdFs, &path, 5, &pool()).unwrap().with_own_cache(limit);
            let orders: [Vec<u64>; 3] = [(0..600).collect(), (0..600).rev().collect(), (0..300).flat_map(|i| [i, 599 - i]).collect()];
            for order in &orders {
                let rows = reader.with_blocks(prefetch, |blocks| {
                    order.iter().map(|&row| blocks.row(frame.schema(), &shared, row)).collect::<Result<Vec<_>>>()
                });
                let expected: Vec<_> = order.iter().map(|&row| frame.row(row).unwrap()).collect();
                assert_eq!(rows.unwrap(), expected);
                let texts = reader.with_blocks(prefetch, |blocks| {
                    let mut texts = Vec::new();
                    for &row in order {
                        let mut out = Vec::new();
                        texts.push(blocks.write_string(&shared, row, 2, &mut out)?.then_some(out));
                    }
                    Ok(texts)
                });
                let expected: Vec<_> = order.iter().map(|&row| reader.value(frame.schema(), &shared, row, 2).unwrap()).collect();
                for (text, value) in texts.unwrap().into_iter().zip(expected) {
                    match value {
                        OwnedValue::Str(s) => assert_eq!(text.as_deref(), Some(s.as_bytes())),
                        other => assert_eq!((text, other), (None, OwnedValue::Null)),
                    }
                }
                let range = reader.with_blocks(Prefetch::Column, |blocks| RowSource::range(blocks, 0, 0, 100));
                assert_eq!(range.unwrap(), SegmentRows::range(&reader, 0, 0, 100).unwrap());
            }
        }
    }

    /// The bytes counted for one column block of a bare reader.
    const BARE_BLOCK: usize = 8 * BARE_ROWS;

    fn kept_columns(reader: &SegmentReader<MemFs>) -> usize {
        reader.cells.columns.iter().filter(|cell| cell.is_some()).count()
    }

    #[test]
    fn a_kind_that_is_off_is_never_kept() {
        let (fs, pool) = (MemFs::default(), FilePool::new(4));
        let no_columns = StoreCache::new(DEFAULT_CACHE_BYTES, None, false, true);
        let reader = bare_reader(&fs, &pool, 1, 3).with_cache(&no_columns);
        assert_block(&keep_block(&reader, 1), 1);
        assert_eq!(reader.keep_heap(1, vec![7; 10]).len(), 10);
        assert_eq!((kept_columns(&reader), reader.cells.heap[1].is_some(), no_columns.bytes()), (0, true, 10));

        let no_heap = StoreCache::new(DEFAULT_CACHE_BYTES, None, true, false);
        let reader = bare_reader(&fs, &pool, 2, 3).with_cache(&no_heap);
        assert_block(&keep_block(&reader, 1), 1);
        assert_eq!(reader.keep_heap(1, vec![7; 10]).len(), 10);
        assert_eq!((kept_columns(&reader), reader.cells.heap[1].is_some(), no_heap.bytes()), (1, false, BARE_BLOCK));
    }

    #[test]
    fn the_store_limit_empties_the_segment_filled_longest_ago() {
        let (fs, pool) = (MemFs::default(), FilePool::new(4));
        // room for two segments of two blocks in the store, and more than that per segment
        let cache = StoreCache::new(DEFAULT_CACHE_BYTES, Some(4 * BARE_BLOCK), true, true);
        let readers: Vec<_> = (1..=3).map(|tag| bare_reader(&fs, &pool, tag, 2).with_cache(&cache)).collect();
        for reader in &readers[..2] {
            (0..2).for_each(|at| _ = keep_block(reader, at));
        }
        assert_eq!((kept_columns(&readers[0]), kept_columns(&readers[1]), cache.bytes()), (2, 2, 4 * BARE_BLOCK));
        // the third segment: the first one, filled longest ago, goes whole
        keep_block(&readers[2], 0);
        assert_eq!((kept_columns(&readers[0]), kept_columns(&readers[1]), kept_columns(&readers[2])), (0, 2, 1));
        assert_eq!(cache.bytes(), 3 * BARE_BLOCK);
        // the first one is filled again: it is the newest now, and the second goes when room is needed
        (0..2).for_each(|at| _ = keep_block(&readers[0], at));
        assert_eq!((kept_columns(&readers[0]), kept_columns(&readers[1]), kept_columns(&readers[2])), (2, 0, 1));
        assert_eq!(cache.bytes(), 3 * BARE_BLOCK);
        // a reader that is dropped gives its bytes back
        drop(readers);
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn one_segment_holds_no_more_than_the_store_limit() {
        let (fs, pool) = (MemFs::default(), FilePool::new(4));
        let cache = StoreCache::new(DEFAULT_CACHE_BYTES, Some(2 * BARE_BLOCK), true, true);
        let reader = bare_reader(&fs, &pool, 1, 5).with_cache(&cache);
        for at in 0..5 {
            keep_block(&reader, at);
            assert!(cache.bytes() <= 2 * BARE_BLOCK && kept_columns(&reader) <= 2, "after block {at}");
        }
        // an index loaded on demand is counted with the blocks and goes with them; one larger than the limit is not kept
        let index = |bytes: usize| {
            let mut file = b"LSQIDX01".to_vec();
            file.extend_from_slice(&0u32.to_le_bytes());
            file.resize(file.len() + bytes, 0);
            Arc::new(SegmentIndex::from_vec(file).unwrap())
        };
        let small = index(BARE_BLOCK);
        reader.keep_index(&small);
        assert!(reader.kept_index().is_some_and(|kept| Arc::ptr_eq(&kept, &small)) && cache.bytes() <= 2 * BARE_BLOCK + 12);
        reader.keep_index(&index(3 * BARE_BLOCK));
        assert!(reader.kept_index().is_some_and(|kept| Arc::ptr_eq(&kept, &small)), "too large to keep: the kept one stays");
        (0..3).for_each(|at| _ = keep_block(&reader, at));
        assert!(reader.kept_index().is_none(), "emptied with the blocks of its segment");
    }

    /// An index of `bytes` bytes beside its header (12 bytes more are counted).
    fn bare_index(bytes: usize) -> Arc<SegmentIndex> {
        let mut file = b"LSQIDX01".to_vec();
        file.extend_from_slice(&0u32.to_le_bytes());
        file.resize(file.len() + bytes, 0);
        Arc::new(SegmentIndex::from_vec(file).unwrap())
    }

    #[test]
    fn an_index_loaded_on_demand_stays_when_the_blocks_of_its_segment_are_emptied() {
        let (fs, pool) = (MemFs::default(), FilePool::new(4));
        // a segment keeps four blocks, or the index and two
        let cache = StoreCache::new(4 * BARE_BLOCK, None, true, true);
        let reader = bare_reader(&fs, &pool, 1, 6).with_cache(&cache);
        let index = bare_index(2 * BARE_BLOCK - 12);
        reader.keep_index(&index);
        for at in 0..6 {
            keep_block(&reader, at);
            assert!(reader.kept_index().is_some_and(|kept| Arc::ptr_eq(&kept, &index)), "the index went with the blocks at block {at}");
            assert!(cache.bytes() <= 4 * BARE_BLOCK && kept_columns(&reader) <= 2, "after block {at}");
        }
        // the same index kept again (two queries loaded it at once) is counted once
        reader.keep_index(&index);
        assert_eq!(cache.bytes(), 2 * BARE_BLOCK + kept_columns(&reader) * BARE_BLOCK);
        drop(reader);
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn a_budget_bounds_the_stores_that_share_it_and_empties_the_segment_read_longest_ago() {
        let (fs, pool) = (MemFs::default(), FilePool::new(8));
        // room for two segments of two blocks in the budget; no limit of their own in the two stores
        let budget = CacheBudget::new(4 * BARE_BLOCK);
        let caches = [0, 1].map(|_| StoreCache::with_budget(DEFAULT_CACHE_BYTES, None, Some(&budget), true, true));
        let readers: Vec<_> = (0..4u8).map(|tag| bare_reader(&fs, &pool, tag, 2).with_cache(&caches[usize::from(tag) % 2])).collect();
        let kept = |readers: &[SegmentReader<MemFs>]| readers.iter().map(kept_columns).collect::<Vec<_>>();
        let fill = |reader: &SegmentReader<MemFs>| (0..2).for_each(|at| _ = keep_block(reader, at));
        // a segment of each store: the budget is full
        fill(&readers[0]);
        fill(&readers[1]);
        assert_eq!((kept(&readers), budget.cached_bytes()), (vec![2, 2, 0, 0], 4 * BARE_BLOCK));
        assert_eq!((caches[0].bytes(), caches[1].bytes()), (2 * BARE_BLOCK, 2 * BARE_BLOCK));
        // the first segment is read again (everything is kept: nothing is stored), then a third is filled: the second
        // goes, which was read longest ago, though it was filled last and is of the other store
        readers[0].with_blocks(Prefetch::Block, |rows| SegmentRows::cell(rows, 0, 0)).unwrap();
        fill(&readers[2]);
        assert_eq!((kept(&readers), budget.cached_bytes()), (vec![2, 0, 2, 0], 4 * BARE_BLOCK));
        // the store of the segment that went has its bytes back too
        assert_eq!((caches[0].bytes(), caches[1].bytes()), (4 * BARE_BLOCK, 0));
        // without the read, the order is that of the filling
        fill(&readers[3]);
        assert_eq!((kept(&readers), budget.cached_bytes()), (vec![0, 0, 2, 2], 4 * BARE_BLOCK));
        // a store that is closed gives the budget its bytes back
        let mut readers = readers;
        readers.retain(|reader| !Arc::ptr_eq(&reader.cache, &caches[0]));
        assert_eq!((budget.cached_bytes(), caches[0].bytes(), caches[1].bytes()), (2 * BARE_BLOCK, 0, 2 * BARE_BLOCK));
        drop(readers);
        assert_eq!(budget.cached_bytes(), 0);
        assert_eq!(format!("{budget:?}"), format!("CacheBudget {{ limit_bytes: {}, cached_bytes: 0 }}", 4 * BARE_BLOCK));
    }

    #[test]
    fn a_store_obeys_its_own_limit_inside_a_budget_and_a_segment_the_budget() {
        let (fs, pool) = (MemFs::default(), FilePool::new(8));
        let budget = CacheBudget::new(3 * BARE_BLOCK);
        // the first store may keep one block, the second has no limit of its own: the budget is its limit per segment
        let small = StoreCache::with_budget(DEFAULT_CACHE_BYTES, Some(BARE_BLOCK), Some(&budget), true, true);
        let large = StoreCache::with_budget(DEFAULT_CACHE_BYTES, None, Some(&budget), true, true);
        let (a, b) = (bare_reader(&fs, &pool, 1, 4).with_cache(&small), bare_reader(&fs, &pool, 2, 8).with_cache(&large));
        for at in 0..4 {
            keep_block(&a, at);
            assert!(small.bytes() <= BARE_BLOCK, "after block {at}");
        }
        for at in 0..8 {
            keep_block(&b, at);
            assert!(large.bytes() <= 3 * BARE_BLOCK && budget.cached_bytes() <= 3 * BARE_BLOCK, "after block {at}");
        }
        assert_eq!(budget.cached_bytes(), small.bytes() + large.bytes());
    }

    #[test]
    fn readers_of_two_stores_fill_one_budget_while_segments_are_emptied() {
        let (fs, pool) = (MemFs::default(), FilePool::new(8));
        // less than the four segments hold together, so the threads empty each other's segments all the time
        let budget = CacheBudget::new(6 * BARE_BLOCK);
        let caches = [0, 1].map(|_| StoreCache::with_budget(3 * BARE_BLOCK, Some(5 * BARE_BLOCK), Some(&budget), true, true));
        let readers: Vec<_> = (0..4u8).map(|tag| bare_reader(&fs, &pool, tag, 4).with_cache(&caches[usize::from(tag) % 2])).collect();
        let (threads, rounds) = if cfg!(miri) { (2, 12) } else { (4, 20_000) };
        std::thread::scope(|scope| {
            for thread in 0..threads {
                let readers = &readers;
                scope.spawn(move || {
                    for round in 0..rounds {
                        let reader = &readers[(thread + round) % 4];
                        // a read of the segment, which notes its use, then a block of it
                        reader.cells.touch();
                        assert_block(&keep_block(reader, round % 4), round % 4);
                    }
                });
            }
            let readers = &readers;
            scope.spawn(move || (0..rounds).for_each(|round| readers[round % 4].cells.empty()));
        });
        // every byte added to a sum was added to one segment, and taken out with it: in the stores and in the budget
        let counted = |tags: [usize; 2]| tags.iter().map(|&tag| readers[tag].cells.kept()).sum::<usize>();
        assert_eq!((caches[0].bytes(), caches[1].bytes()), (counted([0, 2]), counted([1, 3])));
        assert_eq!(budget.cached_bytes(), caches[0].bytes() + caches[1].bytes());
        drop(readers);
        assert_eq!((budget.cached_bytes(), caches[0].bytes(), caches[1].bytes()), (0, 0, 0));
    }

    #[test]
    fn the_sum_of_the_cache_is_the_sum_of_its_segments() {
        let (fs, pool) = (MemFs::default(), FilePool::new(4));
        let cache = StoreCache::new(3 * BARE_BLOCK, Some(4 * BARE_BLOCK), true, true);
        let readers: Vec<_> = (1..=2).map(|tag| bare_reader(&fs, &pool, tag, 4).with_cache(&cache)).collect();
        let rounds = if cfg!(miri) { 20 } else { 5_000 };
        std::thread::scope(|scope| {
            for thread in 0..4 {
                let readers = &readers;
                scope.spawn(move || {
                    for round in 0..rounds {
                        assert_block(&keep_block(&readers[(thread + round) % 2], round % 4), round % 4);
                    }
                });
            }
            // and one that empties under them
            let (cache, readers) = (&cache, &readers);
            scope.spawn(move || (0..rounds).for_each(|round| cache.empty(&readers[round % 2].cells)));
        });
        let counted: usize = readers.iter().map(|reader| reader.cells.bytes.load(Ordering::Relaxed)).sum();
        assert_eq!(cache.bytes(), counted, "every byte added to the sum was added to one segment, and taken out with it");
        assert!(counted <= 4 * 4 * BARE_BLOCK * 2, "the counts did not wrap below zero: {counted}");
        drop(readers);
        assert_eq!(cache.bytes(), 0);
    }

    /// A segment of a pack file reads only inside its part: a block that its index puts past its end (where the next
    /// segment lies) is refused before anything is read.
    #[test]
    fn a_block_outside_its_part_is_corrupt() {
        let (fs, pool) = (MemFs::default(), FilePool::new(4));
        let path = PathBuf::from("segments.bin");
        fs.put(&path, vec![9; 300]);
        let id = FileHandle::stat(&fs.open(&path, OpenMode::Read).unwrap()).unwrap().id;
        let pack = PackFile::new(path.clone(), id, &pool);
        // two segments of 100 bytes, at 8 and at 108
        let (base, len) = (8, 100);
        let inside = len - FOOTER_LEN;
        let reader = |offset: u64, comp_len: u32| {
            let block = BlockRef { offset, comp_len, raw_len: 0, checksum: 0 };
            let index = Index {
                rows: BARE_ROWS as u64,
                block_rows: BARE_ROWS as u32,
                columns: 1,
                column_blocks: vec![ColumnBlock { block, min: 0, max: u64::MAX, non_null: BARE_ROWS as u32 }],
                heap_blocks: vec![(0, block)],
            };
            let place = (Arc::clone(&pack.slot), Arc::clone(&pack.pool));
            SegmentReader::new(&fs, path.clone(), FileStat { len: 0, id }, place, Some(Arc::clone(&pack)), (base, len), index)
        };
        let outside = |result: Result<Vec<u8>>| matches!(result, Err(Error::Corrupt("block is outside its segment")));
        let block = |reader: &SegmentReader<MemFs>| reader.index.column_blocks[0].block;
        for (offset, comp_len) in [(inside, 1), (inside - 3, 4), (len, 10), (150, 10), (u64::MAX, 2), (0, u32::MAX)] {
            let reader = reader(offset, comp_len);
            assert!(outside(reader.read_block(&block(&reader))), "{offset}+{comp_len}");
            assert!(reader.verify().is_err() && SegmentRows::cell(&reader, 0, 0).is_err());
        }
        // a block that ends where the footer starts is read, at the offset of the segment in the file; its bytes are
        // not a block (no checksum matches), which is another error
        let reader = reader(inside - 4, 4);
        assert!(matches!(reader.read_block(&block(&reader)), Err(Error::Corrupt("block checksum"))));
        assert_eq!(pool.open_files(), 1, "the readers of a pack share its one open file");
        drop(reader);
        assert_eq!(pool.open_files(), 1, "a reader does not close the file of its pack");
        drop(pack);
        assert_eq!(pool.open_files(), 0);
        // the pack file was replaced by a shorter one while the pool had it closed: refused when it is opened again
        let pack = PackFile::new(path.clone(), id, &pool);
        fs.put(&path, vec![9; 50]);
        assert!(matches!(pack.handle(&fs, 108), Err(Error::Io(_))));
    }

    #[test]
    fn two_threads_keep_the_same_block() {
        // both decode it; both results are equal and either may stay in the cell
        for _ in 0..sized(500, 8) {
            let (fs, pool) = (MemFs::default(), FilePool::new(4));
            let reader = bare_reader(&fs, &pool, 1, 2);
            std::thread::scope(|scope| {
                for _ in 0..2 {
                    scope.spawn(|| {
                        assert_block(&keep_block(&reader, 1), 1);
                        assert_block(&reader.cells.columns[1].load().expect("nobody empties the cache here"), 1);
                    });
                }
            });
            assert_block(&reader.cells.columns[1].load().unwrap(), 1);
            assert!(reader.cells.columns[0].load().is_none());
            assert_eq!(reader.cells.bytes.load(Ordering::Relaxed), 2 * 8 * BARE_ROWS, "both were counted");
        }
    }

    #[test]
    fn the_cache_is_emptied_while_blocks_are_kept_and_read() {
        // a limit of two blocks and four blocks in turn: every third insert empties every cell, under the readers
        const BLOCKS: usize = 4;
        let (fs, pool) = (MemFs::default(), FilePool::new(4));
        let reader = bare_reader(&fs, &pool, 1, BLOCKS).with_own_cache(2 * 8 * BARE_ROWS);
        let rounds = sized(20_000, 30);
        std::thread::scope(|scope| {
            for thread in 0..2 {
                let reader = &reader;
                scope.spawn(move || {
                    for round in 0..rounds {
                        let at = (round + thread) % BLOCKS;
                        // what a read does: the cell, or the file and then the cell
                        let data = reader.cells.columns[at].load().unwrap_or_else(|| keep_block(reader, at));
                        assert_block(&data, at);
                        let heap = reader.keep_heap(at, vec![at as u8; 16]);
                        assert_eq!(**heap, [at as u8; 16]);
                    }
                });
            }
            scope.spawn(|| {
                for round in 0..rounds {
                    for at in 0..BLOCKS {
                        // a block that is there is the right one, and it stays whole after the cell is emptied
                        let (column, heap) = (reader.cells.columns[at].load(), reader.cells.heap[at].load());
                        column.iter().for_each(|data| assert_block(data, at));
                        heap.iter().for_each(|heap| assert_eq!(***heap, [at as u8; 16], "round {round}"));
                    }
                }
            });
        });
    }

    #[test]
    fn a_file_is_closed_under_a_read_that_holds_its_handle() {
        // one file may be open and two readers read: each opening closes the other's file
        let (fs, pool) = (MemFs::default(), FilePool::new(1));
        let readers = [bare_reader(&fs, &pool, 1, 1), bare_reader(&fs, &pool, 2, 1)];
        assert_eq!((pool.open_files(), pooled_files(&pool)), (1, 1));
        let rounds = sized(20_000, 25);
        std::thread::scope(|scope| {
            for (reader, tag) in readers.iter().zip([1u8, 2]) {
                scope.spawn(move || {
                    for _ in 0..rounds {
                        let handle = reader.handle().unwrap();
                        std::thread::yield_now();
                        // the handle keeps the file open for this read, whatever the pool did meanwhile
                        assert_eq!(handle.file.read_exact_at(vec![0; 4], 8).unwrap(), [tag; 4]);
                    }
                });
            }
        });
        // the reads are done: what is open is what the slots hold, and that is within the limit
        assert!(pooled_files(&pool) <= 1, "{} files in the slots, the limit is 1", pooled_files(&pool));
        assert_eq!(pool.open_files(), pooled_files(&pool), "a file that no slot and no read holds is still open");
        assert_eq!(pool.pooled.load(Ordering::Relaxed), pooled_files(&pool), "the count of the pool is off for good");
        drop(readers);
        assert_eq!((pool.open_files(), pool.pooled.load(Ordering::Relaxed)), (0, 0));
    }

    #[test]
    fn two_threads_open_the_file_of_one_reader() {
        for _ in 0..sized(1_000, 10) {
            let (fs, pool) = (MemFs::default(), FilePool::new(1));
            let reader = bare_reader(&fs, &pool, 7, 1);
            pool.close(&reader.slot);
            assert_eq!(pool.open_files(), 0);
            std::thread::scope(|scope| {
                for _ in 0..2 {
                    scope.spawn(|| {
                        let handle = reader.handle().unwrap();
                        assert_eq!(handle.file.read_exact_at(vec![0; 2], 0).unwrap(), [7; 2]);
                    });
                }
            });
            // one opened it and the other used that file, or both opened it and the second replaced the first
            assert!((2..=3).contains(&fs.opened.load(Ordering::Relaxed)));
            assert_eq!((pool.open_files(), pooled_files(&pool), pool.pooled.load(Ordering::Relaxed)), (1, 1, 1));
            drop(reader);
            assert_eq!((pool.open_files(), pool.pooled.load(Ordering::Relaxed)), (0, 0));
        }
    }

    #[test]
    fn readers_registered_at_once_are_all_known_to_the_pool() {
        // a slot lost from the list could never be closed: lowering the limit must reach every file
        for _ in 0..sized(500, 6) {
            let (fs, pool) = (MemFs::default(), FilePool::new(64));
            let gone = bare_reader(&fs, &pool, 100, 1);
            let readers: Vec<SegmentReader<MemFs>> = std::thread::scope(|scope| {
                let makers: Vec<_> = (0..3u8)
                    .map(|maker| {
                        let (fs, pool) = (&fs, &pool);
                        scope.spawn(move || (0..2).map(|n| bare_reader(fs, pool, maker * 2 + n, 1)).collect::<Vec<_>>())
                    })
                    .collect();
                // a reader that goes away while others come
                drop(gone);
                makers.into_iter().flat_map(|maker| maker.join().unwrap()).collect()
            });
            assert_eq!((pool.open_files(), pooled_files(&pool)), (6, 6));
            pool.set_limit(1);
            assert_eq!((pool.open_files(), pooled_files(&pool), pool.pooled.load(Ordering::Relaxed)), (1, 1, 1));
            readers.iter().for_each(|reader| _ = reader.handle().unwrap());
            assert_eq!(pool.open_files(), 1);
        }
    }

    #[test]
    fn the_limit_is_lowered_under_reads() {
        let (fs, pool) = (MemFs::default(), FilePool::new(3));
        let readers = [bare_reader(&fs, &pool, 1, 1), bare_reader(&fs, &pool, 2, 1), bare_reader(&fs, &pool, 3, 1)];
        let rounds = sized(10_000, 20);
        std::thread::scope(|scope| {
            for (reader, tag) in readers.iter().zip([1u8, 2, 3]) {
                scope.spawn(move || {
                    for _ in 0..rounds {
                        assert_eq!(reader.handle().unwrap().file.read_exact_at(vec![0; 1], 0).unwrap(), [tag]);
                    }
                });
            }
            scope.spawn(|| {
                for round in 0..rounds {
                    pool.set_limit(1 + round % 3);
                }
                pool.set_limit(2);
            });
        });
        // quiet again: one more opening by one thread brings the pool within its limit
        readers.iter().for_each(|reader| _ = reader.handle().unwrap());
        assert!(pooled_files(&pool) <= 2);
        assert_eq!((pool.open_files(), pool.pooled.load(Ordering::Relaxed)), (pooled_files(&pool), pooled_files(&pool)));
    }

    #[test]
    #[cfg_attr(miri, ignore = "zstd (C code): Miri cannot run it")]
    fn threads_read_rows_while_blocks_and_files_come_and_go() {
        // the whole read path: real segments in memory, one file open at a time, a cache of a few blocks
        let shared = words();
        let frame = filled(&shared, 300);
        let bytes = frame.with_inner(|inner| encode_segment(inner, WriteOptions { block_rows: 32, zstd_level: 3 })).unwrap();
        let (fs, pool) = (MemFs::default(), FilePool::new(1));
        let readers: Vec<_> = (0..2)
            .map(|n| {
                let path = PathBuf::from(format!("{n}.seg"));
                fs.put(&path, bytes.clone());
                SegmentReader::open(&fs, &path, 5, &pool).unwrap().with_own_cache(2_000)
            })
            .collect();
        let expected: Vec<_> = (0..300).map(|row| frame.row(row).unwrap()).collect();
        std::thread::scope(|scope| {
            for thread in 0..4usize {
                let (readers, expected, frame, shared) = (&readers, &expected, &frame, &shared);
                scope.spawn(move || {
                    for step in 0..3_000 {
                        let row = (step * 37 + thread * 11) % 300;
                        let reader = &readers[(step + thread) % 2];
                        assert_eq!(reader.row(frame.schema(), shared, row as u64).unwrap(), expected[row], "row {row}");
                    }
                });
            }
        });
        assert!(pool.open_files() <= 1);
        assert!(fs.opened.load(Ordering::Relaxed) > 2, "the files were closed and opened again");
        readers.iter().for_each(|reader| reader.verify().unwrap());
    }
}
