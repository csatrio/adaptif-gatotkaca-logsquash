//! Stores (DESIGN.md 7 and 14): a folder holding a shared word heap and the segments of one or more dataframes, plus
//! the rows pushed since the last commit (the pending buffer).
//!
//! ```text
//! <folder>/manifest          what is committed (atomically replaced; the commit point)
//! <folder>/heap.bin          append-only zstd blocks of words, shared by all dataframes
//! <folder>/f<id>-<n>.seg     immutable segment files (see the segment module)
//! <folder>/lock              held exclusively by the process that has the store open for writing
//! <pending dir>/p-<id>-<epoch>.*   the mapped pending buffer (PendingMode::Mapped, see the pending module)
//! ```
//! Rows are pending until [`Store::commit`], which writes the new words, then one segment per dataframe that has new
//! rows, then the manifest. A crash before the manifest is replaced leaves the previous commit intact; stray files are
//! removed the next time the store is opened for writing. With [`PendingMode::Mapped`] (the default) the pending rows
//! live in memory-mapped files: they survive a crash of the writer process, and read-only stores in other processes
//! search them.

use crate::codec::{Compressor, Reader, Writer};
use crate::dataframe::{DataFrame, DataFrameOptions, decode_value};
use crate::dictionary::xxh3;
use crate::error::{Error, Result};
use crate::fs::{AsyncFileHandle, AsyncFsExt, FileHandle, FileSystem, FsBase, FsExt, OpenMode, StdFs};
use crate::gate::Gate;
use crate::index::{SegmentIndex, WordTable, build_index, compress_index};
use crate::ingest::{self, IngestOptions, IngestWriter};
use crate::lock::FileLock;
use crate::maybe::io_impl;
use crate::pending::{
    ChunkSizes, Epoch, EpochWriter, FrameWriter, MappedFrame, MappedSource, SEALED, now_unix_ms, remove_epoch, remove_other_epochs,
};
use crate::query::{self, BufferSource, Page, PageResult, Prepared, Query, RowSource, TextMatch};
use crate::schema::{Column, ColumnFlags, Schema};
use crate::segment::{
    CacheBudget, DEFAULT_MAX_OPEN_SEGMENTS, FilePool, PackFile, Prefetch, SegmentReader, SegmentReaderAsync, SegmentReaderPinned,
    SegmentRows, StoreCache, WriteOptions, encode_segment,
};
use crate::snapshot::{Snapshot, SnapshotOption};
use crate::sync::Unpoison;
use crate::tokenizer::{TokenizerOptions, decode_with};
use crate::types::{ColumnType, OwnedValue, Value};
use crate::varint;
use crate::words::Words;
use bytes::BytesMut;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

mod async_store;
#[cfg(feature = "mmap")]
pub(crate) mod pending;
#[cfg(not(feature = "mmap"))]
#[path = "pending_stub.rs"]
pub(crate) mod pending;
pub use async_store::{AsyncFrame, AsyncFrameRows, AsyncRowIds, AsyncStore, AsyncStoreBuilder};

const MANIFEST_MAGIC: &[u8; 8] = b"LSQMANI1";
const HEAP_MAGIC: &[u8; 8] = b"LSQHEAP1";
/// The newest manifest format this code reads (2: the manifest names the epoch of the pending buffer; 3: it names
/// the layout of the folder, and in a packed folder where every segment and index is). A folder in the layout of
/// separate files is written as format 2, so that older versions still open it.
const FORMAT_VERSION: u32 = 3;
/// The first bytes of a pack file.
const PACK_MAGIC: &[u8; 8] = b"LSQPACK1";
/// The segments of a packed folder, and its indexes and word table.
const SEGMENTS_FILE: &str = "segments.bin";
const INDEXES_FILE: &str = "indexes.bin";
/// Version of the splitting rules (default and JSON-escape splitters); a folder is only opened if it matches.
const SPLITTER_VERSION: u8 = 1;
const HEAP_RECORD_HEADER: usize = 4 + 4 + 4 + 8;

/// Where a store keeps the rows pushed since the last commit (DESIGN.md 14).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PendingMode {
    /// In memory-mapped files (the default): pending rows survive a crash of the writer process (not a power loss or a
    /// kernel crash), and read-only stores in other processes see and search them. Without the `mmap` feature this
    /// behaves as [`PendingMode::Memory`].
    #[default]
    Mapped,
    /// In the writer's memory (the 0.1 behaviour): pending rows are lost if the process ends before a commit, and only
    /// the writer process sees them.
    Memory,
}

/// What a store keeps in memory to answer the next read faster ([`StoreOptions::cache`]). Whatever is chosen, the
/// results of reads and queries are the same: only memory and speed differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheOptions {
    /// Keep decoded column blocks (the cells of `block_rows` rows of one column: about 32 KiB each). Default true.
    /// Without them every query decodes the blocks it filters or sorts by again.
    pub column_blocks: bool,
    /// Keep decompressed row-heap blocks (the text of rows: `row_heap_block_bytes`, 1 MiB, each). Default true. Without
    /// them every [`Frame::row`] decompresses the blocks of its strings again.
    pub row_heap_blocks: bool,
    /// When the index file of a segment is loaded (default [`IndexCache::AtOpen`]).
    pub indexes: IndexCache,
    /// Most bytes of kept blocks, and of indexes loaded on demand, in the whole store, beside `cache_bytes` per
    /// segment. The default is 256 MiB ([`CacheOptions::DEFAULT_STORE_BYTES`]; until 0.9 it was `None`). `None`: no
    /// limit for the store, so a store of many segments keeps up to `cache_bytes` for each: every segment that was
    /// ever read, decompressed. When the limit is passed, what whole segments keep is dropped, the segment that was
    /// read longest ago first. It is a target, not a hard bound: see [`Store::cached_bytes`]. For a limit over
    /// several stores, see [`StoreOptions::cache_budget`].
    pub store_bytes: Option<usize>,
}

/// When a store loads the index file of a segment ([`CacheOptions::indexes`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IndexCache {
    /// When the segment is opened, and kept as long as the store (0.4.0). A damaged index file fails the open.
    #[default]
    AtOpen,
    /// When a query first needs it, so that opening a store reads no index. A compressed index file (the default,
    /// `compress_indexes`) counts against the limits and is dropped with the blocks of its segment; a query that needs
    /// it again loads it again. A damaged or missing index file fails the query that needs it (it is not replaced by
    /// a scan, which would hide the damage).
    OnDemand,
}

impl Default for CacheOptions {
    fn default() -> Self {
        Self { column_blocks: true, row_heap_blocks: true, indexes: IndexCache::AtOpen, store_bytes: Some(Self::DEFAULT_STORE_BYTES) }
    }
}

impl CacheOptions {
    /// The default of [`CacheOptions::store_bytes`]: 256 MiB, eight segments at the default `cache_bytes`.
    pub const DEFAULT_STORE_BYTES: usize = 256 << 20;

    /// For a reader that should stay small: indexes on demand, and 64 MiB of blocks and indexes for the whole store.
    pub fn small() -> Self {
        Self { indexes: IndexCache::OnDemand, store_bytes: Some(64 << 20), ..Self::default() }
    }
}

/// How a store folder keeps its committed data ([`StoreOptions::layout`]). It is chosen when the folder is created
/// and written in its manifest: an existing folder keeps its layout, and the opens ignore the option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StoreLayout {
    /// One segment file and one index file per dataframe and commit, and `words.idx` (0.1 to 0.4). The default.
    #[default]
    Files,
    /// All segments in `segments.bin`, all indexes and the word table in `indexes.bin`: with `manifest`, `lock` and
    /// `heap.bin`, five files however many commits there were (the files of pending rows are apart: see
    /// `pending_dir`). The data and the results are the same. Such a folder needs 0.5.0 or later to be opened, there
    /// is no conversion between the layouts, and a commit that fails can leave bytes at the end of the two files that
    /// the next commit writes over.
    Packed,
}

/// When [`Store::commit_if_due`] commits, besides `StoreOptions::segment_rows` rows in one dataframe (DESIGN.md 14.9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitPolicy {
    /// Commit when the pending rows of the store take this many bytes (cells, row heaps and new words; default 256 MiB).
    /// Bounds the memory (or page cache) the pending buffer uses and the time a commit takes.
    pub max_bytes: u64,
    /// Commit when the oldest pending row is this old (default: no limit). The time is kept across restarts.
    pub max_age: Option<Duration>,
}

impl Default for CommitPolicy {
    fn default() -> Self {
        Self { max_bytes: 256 << 20, max_age: None }
    }
}

/// Why [`Store::commit_if_due`] committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitTrigger {
    /// A dataframe reached `StoreOptions::segment_rows` pending rows.
    Rows,
    /// The pending rows reached `CommitPolicy::max_bytes`.
    Bytes,
    /// The oldest pending row reached `CommitPolicy::max_age`.
    Age,
}

/// What opening a store found in its pending buffer (see [`Store::recovery`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecoveryReport {
    /// Pending rows found (rows pushed but not committed before the store was last closed or its process ended).
    pub pending_rows: u64,
    /// The manifest names a mapped pending buffer whose files are gone, for example a tmpfs `pending_dir` after a
    /// reboot. Its rows are lost.
    pub pending_files_missing: bool,
}

/// Settings of a [`Store`].
#[derive(Debug, Clone)]
pub struct StoreOptions {
    /// Tokenizer thresholds.
    pub tokenizer: TokenizerOptions,
    /// Limit of the dictionary's estimated memory in bytes (default 64 MiB).
    pub dictionary_bytes: usize,
    /// Entries of the whole-string dedup map of each dataframe buffer.
    pub dedup_entries: usize,
    /// zstd level of every block (default 19).
    pub zstd_level: i32,
    /// Rows at which [`Store::commit_if_full`] and [`Store::commit_if_due`] commit (default 100,000).
    pub segment_rows: usize,
    /// Rows per column block (default 4,096).
    pub block_rows: usize,
    /// Target size of a row-heap block in bytes (default 1 MiB; bigger compresses better but makes random row reads slower).
    pub row_heap_block_bytes: usize,
    /// Target size of a heap block in bytes (default 1 MiB).
    pub heap_block_bytes: usize,
    /// Bytes of decoded blocks each segment reader keeps for reuse (default 32 MiB).
    pub cache_bytes: usize,
    /// What the store keeps in memory besides that limit per segment: which kinds of block, how much in the whole
    /// store, and when indexes are loaded (default: as 0.4.0).
    pub cache: CacheOptions,
    /// A limit that this store's cache shares with the caches of other stores (default `None`: the store's own limits
    /// only). Give clones of one [`CacheBudget`] to several stores, and together they keep at most its bytes.
    pub cache_budget: Option<CacheBudget>,
    /// The layout of a folder made by [`Store::create`] (default [`StoreLayout::Files`]). Ignored when a folder is
    /// opened: [`Store::layout`] tells what it has.
    pub layout: StoreLayout,
    /// Write search index files when committing (default true). Without them, searches scan the rows; the indexes can
    /// be built later with [`Store::build_indexes`].
    pub indexing: bool,
    /// Store the search index files zstd-compressed (default true; about 2.7 times smaller, but read into memory
    /// instead of memory-mapped).
    pub compress_indexes: bool,
    /// Where the rows since the last commit are kept (default [`PendingMode::Mapped`]).
    pub pending: PendingMode,
    /// Directory of the mapped pending buffer (default `None`: the store folder). A tmpfs such as `/dev/shm` avoids disk
    /// writes but loses pending rows on reboot. Readers find it through the manifest.
    pub pending_dir: Option<PathBuf>,
    /// Size of the first chunk file of each mapped region (default 1 MiB); later chunks double up to
    /// `pending_chunk_max_bytes`.
    pub pending_chunk_min_bytes: u64,
    /// Largest chunk file of a mapped region (default 64 MiB), except for single entries that are larger.
    pub pending_chunk_max_bytes: u64,
    /// When [`Store::commit_if_due`] commits.
    pub commit_policy: CommitPolicy,
    /// Whether a search checks the text of the rows an index finds by hash, for `equals` on a text column and
    /// `word_ci` (default [`TextMatch::Hash`]: it answers from the index alone). [`TextMatch::HashAndBytes`] compares
    /// the text byte for byte, at a cost: see there.
    pub text_match: TextMatch,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            tokenizer: TokenizerOptions::default(),
            dictionary_bytes: 64 << 20,
            dedup_entries: 4_000_000,
            zstd_level: 19,
            segment_rows: 100_000,
            block_rows: 4096,
            row_heap_block_bytes: 1 << 20,
            heap_block_bytes: 1 << 20,
            cache_bytes: crate::segment::DEFAULT_CACHE_BYTES,
            cache: CacheOptions::default(),
            cache_budget: None,
            layout: StoreLayout::Files,
            indexing: true,
            compress_indexes: true,
            pending: PendingMode::Mapped,
            pending_dir: None,
            pending_chunk_min_bytes: 1 << 20,
            pending_chunk_max_bytes: 64 << 20,
            commit_policy: CommitPolicy::default(),
            text_match: TextMatch::default(),
        }
    }
}

impl StoreOptions {
    fn mapped(&self) -> bool {
        cfg!(feature = "mmap") && self.pending == PendingMode::Mapped
    }

    fn chunk_sizes(&self) -> ChunkSizes {
        ChunkSizes { min: self.pending_chunk_min_bytes, max: self.pending_chunk_max_bytes }
    }

    /// The cache of a store with these options.
    fn store_cache(&self) -> Arc<StoreCache> {
        let cache = &self.cache;
        StoreCache::with_budget(self.cache_bytes, cache.store_bytes, self.cache_budget.as_ref(), cache.column_blocks, cache.row_heap_blocks)
    }

    fn dataframe_options(&self) -> DataFrameOptions {
        DataFrameOptions {
            tokenizer: self.tokenizer.clone(),
            dedup_entries: self.dedup_entries,
            row_heap_block_bytes: self.row_heap_block_bytes,
        }
    }

    /// The options with `pending_dir` made absolute against the current directory of now, so that the commits of a
    /// store opened with a relative one compare it with the manifest the same way after the process changes directory.
    fn resolved(mut self) -> Result<Self> {
        if let Some(path) = &self.pending_dir {
            self.pending_dir = Some(std::path::absolute(path)?);
        }
        Ok(self)
    }

    /// The pending directory as recorded in the manifest: empty for the store folder, else an absolute path.
    fn pending_dir_text(&self) -> Result<String> {
        match &self.pending_dir {
            None => Ok(String::new()),
            Some(path) => std::path::absolute(path)?
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, "pending_dir must be valid UTF-8"))),
        }
    }
}

fn pending_dir(dir: &Path, text: &str) -> PathBuf {
    if text.is_empty() { dir.to_path_buf() } else { PathBuf::from(text) }
}

/// A random-enough id for the pending files of a new store (they may share a directory with other stores).
fn new_store_id(dir: &Path) -> u128 {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let seed = format!("{}|{nanos}|{}|{:?}", dir.display(), std::process::id(), std::thread::current().id());
    let id = (u128::from(xxh3(seed.as_bytes(), 1)) << 64) | u128::from(xxh3(seed.as_bytes(), 2));
    id.max(1)
}

// ---------------------------------------------------------------------------------------------------------------------
// Manifest

/// A part of a pack file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Part {
    offset: u64,
    len: u64,
}

impl Part {
    /// No part: a segment without an index, a folder without a word table.
    const NONE: Part = Part { offset: 0, len: 0 };

    /// Whether the part is not empty and lies in the first `bytes` bytes of a pack file, after its magic.
    fn within(self, bytes: u64) -> bool {
        self.offset >= PACK_MAGIC.len() as u64 && self.len > 0 && self.offset.checked_add(self.len).is_some_and(|end| end <= bytes)
    }
}

/// Where a segment of a packed folder is in `segments.bin` and its index in `indexes.bin` ([`Part::NONE`]: it has no
/// index).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PackPlace {
    segment: Part,
    index: Part,
}

/// The committed lengths of the two pack files, and where the word table of a sealed folder is in `indexes.bin`
/// ([`Part::NONE`]: there is none). Bytes of a pack file at or above its committed length are not part of the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PackMeta {
    segments_bytes: u64,
    indexes_bytes: u64,
    table: Part,
}

#[derive(Debug, Clone, PartialEq)]
struct SegmentMeta {
    /// The name of the segment's file; in a packed folder a label only (no file has that name).
    file: String,
    rows: u64,
    /// `Some` exactly in a packed folder.
    place: Option<PackPlace>,
}

/// The name of segment `number` of dataframe `frame`.
fn segment_name(frame: usize, number: u32) -> String {
    format!("f{frame}-{number:06}.seg")
}

#[derive(Debug, Clone, PartialEq)]
struct FrameMeta {
    name: String,
    schema: Schema,
    segments: Vec<SegmentMeta>,
    next_segment: u32,
}

#[derive(Debug, Clone, PartialEq)]
struct Manifest {
    sealed: bool,
    /// Committed length of `heap.bin` in bytes.
    heap_bytes: u64,
    heap_words: u32,
    frames: Vec<FrameMeta>,
    /// The epoch of the pending buffer (incremented by every commit; 0 in a format 1 manifest).
    epoch: u64,
    /// Names the pending files (0 in a format 1 manifest: a new id is made at the next commit).
    store_id: u128,
    /// Whether the pending buffer of `epoch` is mapped.
    mapped: bool,
    /// Directory of the mapped pending buffer: empty for the store folder.
    pending_dir: String,
    /// `Some` exactly in a packed folder ([`StoreLayout::Packed`]), which is written as format 3.
    pack: Option<PackMeta>,
}

fn write_schema(w: &mut Writer, schema: &Schema) {
    w.varint(schema.len() as u64);
    for c in schema.columns() {
        w.str(&c.name);
        w.u8(c.ty.code());
        let f = c.flags;
        w.u8(u8::from(f.json_escapes) | u8::from(f.case_insensitive) << 1 | u8::from(f.index_equality) << 2 | u8::from(f.index_words) << 3);
        w.str(&c.text_format);
    }
}

fn read_schema(r: &mut Reader<'_>) -> Result<Schema> {
    let mut columns = Vec::new();
    for _ in 0..r.varint()? {
        let name = r.str()?;
        let ty = ColumnType::from_code(r.u8()?).ok_or_else(|| Error::Corrupt("unknown column type"))?;
        let bits = r.u8()?;
        let flags = ColumnFlags {
            json_escapes: bits & 1 != 0,
            case_insensitive: bits & 2 != 0,
            index_equality: bits & 4 != 0,
            index_words: bits & 8 != 0,
        };
        columns.push(Column { name, ty, flags, text_format: r.str()? });
    }
    Schema::new(columns).map_err(|_| Error::Corrupt("invalid schema in manifest"))
}

impl Manifest {
    fn encode_with_version(&self, version: u32) -> Vec<u8> {
        let mut w = Writer::new();
        w.buf.extend_from_slice(MANIFEST_MAGIC);
        w.u32(version);
        w.u8(SPLITTER_VERSION);
        w.u8(u8::from(self.sealed));
        let packed = version >= 3 && self.pack.is_some();
        if version >= 3 {
            w.u8(u8::from(packed));
        }
        let part = |w: &mut Writer, part: Part| {
            w.u64(part.offset);
            w.u64(part.len);
        };
        w.u64(self.heap_bytes);
        w.u32(self.heap_words);
        w.varint(self.frames.len() as u64);
        for frame in &self.frames {
            w.str(&frame.name);
            write_schema(&mut w, &frame.schema);
            w.u32(frame.next_segment);
            w.varint(frame.segments.len() as u64);
            for segment in &frame.segments {
                w.str(&segment.file);
                w.u64(segment.rows);
                if packed {
                    // a segment of a packed folder always has its place (`open_segment` opens no other)
                    let place = segment.place.unwrap_or(PackPlace { segment: Part::NONE, index: Part::NONE });
                    part(&mut w, place.segment);
                    part(&mut w, place.index);
                }
            }
        }
        if version >= 2 {
            w.u64(self.epoch);
            w.u64((self.store_id >> 64) as u64);
            w.u64(self.store_id as u64);
            w.u8(u8::from(self.mapped));
            w.str(&self.pending_dir);
        }
        if let (true, Some(pack)) = (packed, &self.pack) {
            w.u64(pack.segments_bytes);
            w.u64(pack.indexes_bytes);
            part(&mut w, pack.table);
        }
        let checksum = xxh3(&w.buf, 0);
        w.u64(checksum);
        w.buf
    }

    /// The bytes of the manifest file: format 3 for a packed folder, format 2 otherwise (what 0.2 to 0.4 read).
    fn encode(&self) -> Vec<u8> {
        self.encode_with_version(if self.pack.is_some() { 3 } else { 2 })
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let body_len = bytes.len().checked_sub(8).ok_or_else(|| Error::Corrupt("manifest is too short"))?;
        let (body, tail) = bytes.split_at(body_len);
        if body.get(..8) != Some(MANIFEST_MAGIC.as_slice()) {
            return Err(Error::Corrupt("manifest magic"));
        }
        if u64::from_le_bytes(tail.try_into().expect("8 bytes")) != xxh3(body, 0) {
            return Err(Error::Corrupt("manifest checksum"));
        }
        let mut r = Reader::new(&body[8..]);
        let version = r.u32()?;
        if version > FORMAT_VERSION || r.u8()? != SPLITTER_VERSION {
            return Err(Error::UnsupportedVersion);
        }
        if version == 0 {
            // there is no format 0: it would be read as format 1, without the epoch and the pending buffer
            return Err(Error::Corrupt("manifest version"));
        }
        let sealed = r.u8()? != 0;
        let packed = match if version >= 3 { r.u8()? } else { 0 } {
            0 => false,
            1 => true,
            _ => return Err(Error::Corrupt("manifest layout")),
        };
        let part = |r: &mut Reader<'_>| -> Result<Part> { Ok(Part { offset: r.u64()?, len: r.u64()? }) };
        let (heap_bytes, heap_words) = (r.u64()?, r.u32()?);
        let mut frames = Vec::new();
        for _ in 0..r.varint()? {
            let name = r.str()?;
            let schema = read_schema(&mut r)?;
            let next_segment = r.u32()?;
            if next_segment == u32::MAX {
                return Err(Error::Corrupt("manifest next segment number"));
            }
            let mut segments = Vec::new();
            for _ in 0..r.varint()? {
                let (file, rows) = (r.str()?, r.u64()?);
                // the name is joined to the folder (and, with `.seg` made `.idx`, again): a single plain file name, or the
                // manifest of a hostile folder would point outside it
                if file.is_empty() || file.contains(['/', '\\']) || file == ".." || (!packed && !file.ends_with(".seg")) {
                    return Err(Error::Corrupt("manifest segment file name"));
                }
                let place = if packed { Some(PackPlace { segment: part(&mut r)?, index: part(&mut r)? }) } else { None };
                segments.push(SegmentMeta { file, rows, place });
            }
            frames.push(FrameMeta { name, schema, segments, next_segment });
        }
        let (epoch, store_id, mapped, pending_dir) = if version >= 2 {
            let epoch = r.u64()?;
            if epoch == u64::MAX {
                // the next commit freezes into `epoch + 1`
                return Err(Error::Corrupt("manifest epoch"));
            }
            let store_id = (u128::from(r.u64()?) << 64) | u128::from(r.u64()?);
            (epoch, store_id, r.u8()? != 0, r.str()?)
        } else {
            (0, 0, false, String::new())
        };
        let pack = if packed { Some(PackMeta { segments_bytes: r.u64()?, indexes_bytes: r.u64()?, table: part(&mut r)? }) } else { None };
        if !r.is_empty() {
            return Err(Error::Corrupt("manifest has trailing bytes"));
        }
        if let Some(pack) = &pack {
            // Every part lies below the committed length of its file, so that no read of this store reaches bytes a
            // failed commit left behind, or the end of the file. Overlap is not looked for: a part is only read, and
            // carries its own checksums.
            let magic = PACK_MAGIC.len() as u64;
            let optional = |part: Part, bytes: u64| part == Part::NONE || part.within(bytes);
            let places = frames.iter().flat_map(|frame| &frame.segments).filter_map(|segment| segment.place);
            let segments_fit =
                places.into_iter().all(|place| place.segment.within(pack.segments_bytes) && optional(place.index, pack.indexes_bytes));
            if pack.segments_bytes < magic || pack.indexes_bytes < magic || !segments_fit || !optional(pack.table, pack.indexes_bytes) {
                return Err(Error::Corrupt("manifest pack range"));
            }
        }
        Ok(Self { sealed, heap_bytes, heap_words, frames, epoch, store_id, mapped, pending_dir, pack })
    }
}

/// The name of the index file of the segment file `file` (`Manifest::decode` made sure it ends with `.seg`).
fn index_file_name(file: &str) -> String {
    format!("{}.idx", file.strip_suffix(".seg").unwrap_or(file))
}

// ---------------------------------------------------------------------------------------------------------------------
// heap.bin

/// Checks the bytes of `heap.bin` ([`StoreFs::read_heap`]) block by block and hands every word to `each` with its ordinal, in
/// ordinal order. It does no I/O. `each` may have taken words when this fails.
fn decode_heap(bytes: &[u8], committed_words: u32, each: impl FnMut(u32, &str) -> Result<()>) -> Result<()> {
    decode_heap_records(&bytes[8..], 0, committed_words, each)
}

/// [`decode_heap`] for the records of `heap.bin` from a committed length on (`records`, without the magic of the
/// file): the first word has the ordinal `first`, the last must have `committed_words - 1`. Every commit appends whole
/// records after the committed length, so the records after the length of one manifest start at its word count.
fn decode_heap_records(records: &[u8], first: u32, committed_words: u32, mut each: impl FnMut(u32, &str) -> Result<()>) -> Result<()> {
    let mut ordinal = first;
    let mut r = Reader::new(records);
    while !r.is_empty() {
        let (comp_len, raw_len, words, checksum) = (r.u32()?, r.u32()?, r.u32()?, r.u64()?);
        let comp = r.take(comp_len as usize)?;
        if xxh3(comp, 0) != checksum {
            return Err(Error::Corrupt("heap block checksum"));
        }
        let raw =
            crate::codec::decompress_exact(comp, u64::from(raw_len), crate::codec::MAX_BLOCK_RAW_BYTES, "heap block does not decompress")?;
        let mut pos = 0;
        for _ in 0..words {
            let len = varint::get(&raw, &mut pos)? as usize;
            let word = raw
                .get(pos..pos.checked_add(len).ok_or_else(|| Error::Corrupt("word length"))?)
                .ok_or_else(|| Error::Corrupt("heap block"))?;
            if ordinal >= committed_words {
                return Err(Error::Corrupt("heap word count"));
            }
            each(ordinal, crate::utf8::word_of(word, "heap word is too long or not UTF-8")?)?;
            ordinal += 1;
            pos += len;
        }
        if pos != raw.len() {
            return Err(Error::Corrupt("heap block has trailing bytes"));
        }
    }
    if ordinal != committed_words {
        return Err(Error::Corrupt("heap word count"));
    }
    Ok(())
}

/// The bytes of `words` as heap blocks, as they are appended to `heap.bin`. It does no I/O. The words are borrowed from
/// the word store, which takes no lock, so a commit compresses them while rows are pushed (DESIGN.md 14.17).
fn encode_heap_blocks(words: &[&str], block_bytes: usize, level: i32) -> Result<Vec<u8>> {
    // a block of more than the cap would be refused by every reader
    let block_bytes = block_bytes.min(crate::codec::MAX_ENTRY_BYTES);
    let mut out = Vec::new();
    let mut next = 0;
    let mut compressor = Compressor::new(level)?;
    while next < words.len() {
        let mut raw = Writer::new();
        let mut count = 0u32;
        while next < words.len() && (count == 0 || raw.buf.len() < block_bytes) {
            raw.str(words[next]);
            next += 1;
            count += 1;
        }
        let comp = compressor.compress(&raw.buf)?;
        let mut record = Writer::new();
        record.u32(comp.len() as u32);
        record.u32(raw.buf.len() as u32);
        record.u32(count);
        record.u64(xxh3(&comp, 0));
        debug_assert_eq!(record.buf.len(), HEAP_RECORD_HEADER);
        out.extend_from_slice(&record.buf);
        out.extend_from_slice(&comp);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------------------------------
// Pending buffers

// One per dataframe, behind an `Arc`: the size difference does not matter.
#[allow(clippy::large_enum_variant)]
enum Buffer {
    Memory(DataFrame),
    Mapped(MappedFrame),
}

/// The rows of one dataframe pushed since the last commit. A commit replaces it with a new one, so a [`View`] that
/// holds the old one keeps a consistent snapshot.
struct Pending {
    buffer: Buffer,
    columns: usize,
    /// Index of the pending rows, valid while there are this many rows. Any thread that searches stores it, with no
    /// exclusion: two threads may build the index of the same rows, both are right and the last store wins.
    index: SnapshotOption<(u64, Arc<SegmentIndex>)>,
    /// Memory buffers: when the first row was pushed (Unix milliseconds), or 0.
    first_push_ms: AtomicU64,
}

impl Pending {
    fn memory(schema: &Schema, words: &Arc<Words>, options: &StoreOptions) -> Self {
        let buffer = Buffer::Memory(DataFrame::with_options(schema.clone(), words.clone(), options.dataframe_options()));
        Self { buffer, columns: schema.len(), index: SnapshotOption::empty(), first_push_ms: AtomicU64::new(0) }
    }

    fn mapped(frame: MappedFrame, schema: &Schema) -> Self {
        Self { buffer: Buffer::Mapped(frame), columns: schema.len(), index: SnapshotOption::empty(), first_push_ms: AtomicU64::new(0) }
    }

    /// The buffer of a frame: mapped from `epoch` when there is one (and its files exist), in memory otherwise. A
    /// mapped buffer of a writable epoch comes with its writer, which belongs into the [`WriterState`].
    fn open(
        epoch: Option<&Arc<Epoch>>,
        id: usize,
        schema: &Schema,
        words: &Arc<Words>,
        options: &StoreOptions,
    ) -> Result<(Self, Option<FrameWriter>)> {
        if let Some(epoch) = epoch
            && let Some((frame, writer)) = epoch.open_frame(id, Arc::new(schema.clone()), words, &options.dataframe_options())?
        {
            return Ok((Self::mapped(frame, schema), writer));
        }
        Ok((Self::memory(schema, words, options), None))
    }

    /// [`Pending::open`] for the opening of a store. When the store is writable, files of a frame that a power loss left
    /// damaged or incomplete (the manifest is synced, they are not) must not leave a folder that no store can open: the
    /// frame's buffer then starts again, empty, as when its epoch is missing, and `lost` says so
    /// (`RecoveryReport::pending_files_missing`). A store that only reads reports the error: it cannot repair.
    fn open_recovering(
        epoch: Option<&Arc<Epoch>>,
        id: usize,
        schema: &Schema,
        words: &Arc<Words>,
        options: &StoreOptions,
        writable: bool,
        expect_files: bool,
    ) -> Result<(Self, Option<FrameWriter>, bool)> {
        // A writable open creates a counter file that is not there, with no rows in it: for the epoch that takes the rows
        // (`expect_files`) every frame has one, so one that is missing was lost, with its rows.
        let vanished = writable && expect_files && epoch.is_some_and(|epoch| !epoch.has_frame_counters(id));
        let damaged = match Self::open(epoch, id, schema, words, options) {
            Ok((pending, writer)) => return Ok((pending, writer, vanished)),
            Err(Error::Corrupt(_)) => true,
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(e) => return Err(e),
        };
        match epoch {
            Some(epoch) if damaged && writable => {
                epoch.remove_frame_files(id)?;
                let (pending, writer) = Self::open(Some(epoch), id, schema, words, options)?;
                Ok((pending, writer, true))
            }
            // unreachable without an epoch (nothing was read), and a reader cannot repair
            _ => Self::open(epoch, id, schema, words, options).map(|(pending, writer)| (pending, writer, false)),
        }
    }

    /// [`Pending::open`] for a store that only reads.
    fn open_read_only(epoch: Option<&Arc<Epoch>>, id: usize, schema: &Schema, words: &Arc<Words>, options: &StoreOptions) -> Result<Self> {
        Self::open(epoch, id, schema, words, options).map(|(pending, _)| pending)
    }

    /// The number of the dataframe's row that is the first of this buffer, if it is mapped and records it.
    fn first_row(&self) -> Option<u64> {
        match &self.buffer {
            Buffer::Memory(_) => None,
            Buffer::Mapped(frame) => frame.first_row(),
        }
    }

    /// Writer: records the first row of a mapped buffer (see `pending::FIRST_ROW`).
    fn set_first_row(&self, row: u64) {
        if let Buffer::Mapped(frame) = &self.buffer {
            frame.set_first_row(row);
        }
    }

    /// Whether the open of a writer found rows in this buffer that its counters do not publish (lost with the power).
    fn had_unpublished_rows(&self) -> bool {
        match &self.buffer {
            Buffer::Memory(_) => false,
            Buffer::Mapped(frame) => frame.had_unpublished_rows(),
        }
    }

    /// Rows that can be read (all rows for the writer; the published rows for a reader).
    fn rows(&self) -> Result<u64> {
        match &self.buffer {
            Buffer::Memory(frame) => Ok(frame.len()),
            Buffer::Mapped(frame) => frame.published_rows(),
        }
    }

    /// Appends a row; the caller holds the writer token. `writer` and `epoch` are the writers of this buffer and of
    /// its epoch, which a mapped buffer needs (without them it belongs to a store that only reads).
    fn push_row(&self, writer: Option<&mut FrameWriter>, epoch: Option<&mut EpochWriter>, row: &[Value<'_>]) -> Result<u64> {
        match &self.buffer {
            Buffer::Memory(frame) => {
                let number = frame.push_row(row)?;
                if number == 0 {
                    self.first_push_ms.store(now_unix_ms().max(1), Ordering::Relaxed);
                }
                Ok(number)
            }
            Buffer::Mapped(frame) => match (writer, epoch) {
                (Some(writer), Some(epoch)) => frame.push_row(writer, epoch, row),
                _ => Err(Error::ReadOnly),
            },
        }
    }

    /// A commit takes this buffer over (under the writer token): a mapped buffer keeps what its segment is written
    /// from that only `writer`, its writer, knows.
    fn freeze(&self, writer: Option<&FrameWriter>) {
        if let (Buffer::Mapped(frame), Some(writer)) = (&self.buffer, writer) {
            frame.freeze(writer);
        }
    }

    fn pending_bytes(&self) -> u64 {
        match &self.buffer {
            Buffer::Memory(frame) => frame.len() * self.columns as u64 * 8 + frame.row_heap_len(),
            Buffer::Mapped(frame) => frame.pending_bytes(),
        }
    }

    fn first_push_ms(&self) -> u64 {
        match &self.buffer {
            Buffer::Memory(_) => self.first_push_ms.load(Ordering::Relaxed),
            Buffer::Mapped(frame) => frame.first_push_ms(),
        }
    }

    /// Runs `f` on the first `rows` rows. A memory buffer is locked while `f` runs.
    fn with_source<R>(&self, rows: u64, f: impl FnOnce(&PendingSource<'_>) -> Result<R>) -> Result<R> {
        match &self.buffer {
            Buffer::Memory(frame) => frame.with_inner(|inner| f(&PendingSource::Memory(BufferSource::first(inner, rows)))),
            Buffer::Mapped(frame) => f(&PendingSource::Mapped(frame.source(rows)?)),
        }
    }

    /// The bytes of the segment file of every row. It does no I/O: the commit writes them (see
    /// `Shared::write_segment`). The index of the rows is [`Pending::encode_index`], made after these bytes are
    /// written and freed: a commit holds one of the two at a time (DESIGN.md decision 215).
    fn encode_rows(&self, options: &StoreOptions) -> Result<Vec<u8>> {
        let write_options = WriteOptions { block_rows: options.block_rows, zstd_level: options.zstd_level };
        match &self.buffer {
            Buffer::Memory(frame) => frame.with_inner(|inner| encode_segment(inner, write_options)),
            Buffer::Mapped(frame) => encode_segment(&frame.segment_source()?, write_options),
        }
    }

    /// The bytes of the index file of every row, when indexing is on. It does no I/O.
    fn encode_index(&self, schema: &Schema, words: &Arc<Words>, options: &StoreOptions) -> Result<Option<Vec<u8>>> {
        if !options.indexing {
            return Ok(None);
        }
        // Reading the words takes no lock, so inserts go on meanwhile (DESIGN.md 14.17).
        match &self.buffer {
            Buffer::Memory(frame) => frame.with_inner(|inner| encode_index(options, schema, &BufferSource::all(inner), words)),
            Buffer::Mapped(frame) => encode_index(options, schema, &frame.segment_source()?, words),
        }
        .map(Some)
    }

    /// The index of the first `source.row_count()` rows, rebuilt when there are more rows than when it was built.
    fn index(&self, source: &impl RowSource, schema: &Schema, words: &Words) -> Result<Option<Arc<SegmentIndex>>> {
        let flags = |c: &Column| c.flags.index_words || c.flags.case_insensitive || c.flags.index_equality;
        if !schema.columns().iter().any(flags) {
            return Ok(None);
        }
        let rows = source.row_count();
        if let Some(cached) = self.index.load().filter(|cached| cached.0 == rows) {
            return Ok(Some(Arc::clone(&cached.1)));
        }
        let bytes = build_index(source, schema, words)?;
        let index = Arc::new(SegmentIndex::from_vec(bytes)?);
        self.index.store((rows, Arc::clone(&index)));
        Ok(Some(index))
    }
}

/// The rows of a pending buffer as a query source: one of the two kinds of buffer, told apart by a `match` (no `dyn`).
enum PendingSource<'a> {
    Memory(BufferSource<'a>),
    Mapped(MappedSource),
}

impl RowSource for PendingSource<'_> {
    fn row_count(&self) -> u64 {
        match self {
            PendingSource::Memory(source) => source.row_count(),
            PendingSource::Mapped(source) => source.row_count(),
        }
    }

    fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)> {
        match self {
            PendingSource::Memory(source) => source.cell(row, column),
            PendingSource::Mapped(source) => RowSource::cell(source, row, column),
        }
    }

    fn with_entry(&self, cell: u64, f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        match self {
            PendingSource::Memory(source) => source.with_entry(cell, f),
            PendingSource::Mapped(source) => source.with_entry(cell, f),
        }
    }

    fn range(&self, column: usize, lo: u64, hi: u64) -> Result<Vec<u32>> {
        match self {
            PendingSource::Memory(source) => source.range(column, lo, hi),
            PendingSource::Mapped(source) => source.range(column, lo, hi),
        }
    }
}

/// Decodes one value of a pending row.
fn source_value(source: &impl RowSource, column: &Column, words: &Words, row: u64, index: usize) -> Result<OwnedValue> {
    let (cell, null) = source.cell(row, index)?;
    if !column.ty.is_variable() || null {
        return decode_value(column.ty, null, cell, &[], words);
    }
    let mut value = None;
    source.with_entry(cell, |tail| {
        value = Some(decode_value(column.ty, false, cell, tail, words)?);
        Ok(())
    })?;
    value.ok_or_else(|| Error::Corrupt("row heap entry"))
}

// ---------------------------------------------------------------------------------------------------------------------
// Frames

struct Segment<F: FsBase> {
    file: String,
    rows: u64,
    start: u64,
    reader: SegmentReader<F>,
    index: IndexSlot,
    /// Where the segment and its index are, in a packed folder.
    place: Option<PackPlace>,
}

/// Where the index of a segment is read from.
enum IndexSource {
    /// A file of its own.
    File(PathBuf),
    /// A part of `indexes.bin` (the path) of a packed folder.
    Pack(PathBuf, Part),
}

impl IndexSource {
    /// Reads (or maps) the index, through `std` (see [`crate::fs`]).
    fn open(&self) -> Result<SegmentIndex> {
        match self {
            IndexSource::File(path) => SegmentIndex::open(path),
            IndexSource::Pack(path, part) => SegmentIndex::open_range(path, part.offset, part.len),
        }
    }
}

/// Where the index of a segment is.
enum IndexSlot {
    /// The segment has no index file.
    None,
    /// Loaded when the segment was opened, and kept ([`IndexCache::AtOpen`]).
    Held(Arc<SegmentIndex>),
    /// Loaded from there when a query needs it ([`IndexCache::OnDemand`]); the reader of the segment keeps a loaded
    /// one with its blocks.
    OnDemand(IndexSource),
}

impl<F: FsBase> Segment<F> {
    /// What the manifest says of the segment.
    fn meta(&self) -> SegmentMeta {
        SegmentMeta { file: self.file.clone(), rows: self.rows, place: self.place }
    }

    /// The index of the segment, loaded now if it is loaded on demand and not at hand. `None`: it has no index file.
    ///
    /// It reads through `std`, as the open of an index always did (see [`crate::fs`]), so on an asynchronous store it
    /// blocks the task for the read of one file. Two threads that need the same index at once both load it; the
    /// results are equal and the last one stays.
    fn index(&self) -> Result<Option<Arc<SegmentIndex>>> {
        match &self.index {
            IndexSlot::None => Ok(None),
            IndexSlot::Held(index) => Ok(Some(Arc::clone(index))),
            IndexSlot::OnDemand(source) => {
                if let Some(index) = self.reader.kept_index() {
                    return Ok(Some(index));
                }
                let index = Arc::new(source.open()?);
                self.reader.keep_index(&index);
                Ok(Some(index))
            }
        }
    }
}

/// What a frame holds at one moment. It is never changed in place: `Frame::state` is replaced by a new value.
struct FrameState<F: FsBase> {
    segments: Arc<Vec<Arc<Segment<F>>>>,
    committed_rows: u64,
    next_segment: u32,
    /// The rows of a commit under way (DESIGN.md 14.17): frozen, numbered after the segments and before `pending`.
    committing: Option<Arc<Pending>>,
    pending: Arc<Pending>,
}

// not derived: a derive would ask for `F: Clone`, which has nothing to do with it
impl<F: FsBase> Clone for FrameState<F> {
    fn clone(&self) -> Self {
        Self {
            segments: self.segments.clone(),
            committed_rows: self.committed_rows,
            next_segment: self.next_segment,
            committing: self.committing.clone(),
            pending: self.pending.clone(),
        }
    }
}

impl<F: FsBase> FrameState<F> {
    fn new(segments: Vec<Arc<Segment<F>>>, committed_rows: u64, next_segment: u32, pending: Pending) -> Self {
        Self { segments: Arc::new(segments), committed_rows, next_segment, committing: None, pending: Arc::new(pending) }
    }

    /// The pending buffers, oldest first: the committing one, then the one that takes new rows.
    fn buffers(&self) -> impl Iterator<Item = &Arc<Pending>> {
        self.committing.iter().chain(std::iter::once(&self.pending))
    }
}

/// A consistent snapshot of a frame for one read or query: the state of the frame when it was taken, and how many rows
/// of its buffers could be read then. It holds the state once: taking a view writes one reference count, not one per
/// part of the state.
struct View<F: FsBase> {
    state: Arc<FrameState<F>>,
    /// Readable rows of the rows of a commit under way (0 without one).
    committing_rows: u64,
    /// Readable rows of the pending buffer.
    pending_rows: u64,
}

// not derived: a derive would ask for `F: Clone`, which has nothing to do with it
impl<F: FsBase> Clone for View<F> {
    fn clone(&self) -> Self {
        Self { state: self.state.clone(), committing_rows: self.committing_rows, pending_rows: self.pending_rows }
    }
}

impl<F: FsBase> View<F> {
    fn segments(&self) -> &[Arc<Segment<F>>] {
        &self.state.segments
    }

    fn committed_rows(&self) -> u64 {
        self.state.committed_rows
    }

    /// The buffer of a commit under way and its readable rows.
    fn committing(&self) -> Option<(&Arc<Pending>, u64)> {
        self.state.committing.as_ref().map(|buffer| (buffer, self.committing_rows))
    }

    fn pending(&self) -> &Arc<Pending> {
        &self.state.pending
    }

    fn committing_rows(&self) -> u64 {
        self.committing_rows
    }

    /// Rows not in a segment yet.
    fn buffered_rows(&self) -> u64 {
        self.committing_rows + self.pending_rows
    }

    /// Rows in all: committed and buffered.
    fn len(&self) -> u64 {
        self.committed_rows() + self.buffered_rows()
    }

    /// The committed segment holding `row` and the row's number in it; `None` if `row` is not committed or past the end.
    fn locate(&self, row: u64) -> Option<(usize, u64)> {
        if row >= self.committed_rows() {
            return None;
        }
        let segments = self.segments();
        let i = segments.partition_point(|s| s.start + s.rows <= row);
        Some((i, row - segments[i].start))
    }

    /// The buffer holding an uncommitted `row`, its readable rows, and the row's number in it.
    fn buffer_row(&self, row: u64) -> Result<(&Arc<Pending>, u64, u64)> {
        let mut local = row.checked_sub(self.committed_rows()).ok_or_else(|| Error::RowOutOfRange)?;
        if let Some((buffer, rows)) = self.committing() {
            if local < rows {
                return Ok((buffer, rows, local));
            }
            local -= rows;
        }
        if local < self.pending_rows { Ok((self.pending(), self.pending_rows, local)) } else { Err(Error::RowOutOfRange) }
    }
}

/// One dataframe of a store: committed segments on disk plus the rows pushed since the last commit. `F` is the file
/// system of its store (see [`Store`]). The reads are methods of the dataframe of a blocking store; the dataframe of an
/// [`AsyncStore`] is an [`AsyncFrame`], whose reads return futures.
pub struct Frame<F: FsBase = StdFs> {
    id: usize,
    name: String,
    schema: Schema,
    words: Arc<Words>,
    writable: Arc<AtomicBool>,
    /// The writer token of the store (see `Shared::writer`), which also holds the writer of this frame's buffer.
    writer: Arc<Mutex<WriterState>>,
    /// Segments and buffers. Read without a lock; stored (rule S1 of [`crate::snapshot`]) by the holder of the commit
    /// gate in a writable store (the freeze of a commit also holds the writer token, so a push sees the buffer that
    /// its writer belongs to) and by the holder of the reload gate in a read-only store.
    state: Snapshot<FrameState<F>>,
    /// The store, for the auto refresh of read-only stores (DESIGN.md 14.7).
    shared: OnceLock<Weak<Shared<F>>>,
    /// `Shared::follows` of the store: whether a read has to look for news of a writer first.
    follows: Arc<AtomicBool>,
    /// [`StoreOptions::text_match`] of the store.
    text_match: TextMatch,
    /// [`StoreOptions::tokenizer`] of the store: which words a search looks for in inline runs too.
    tokenizer: TokenizerOptions,
    /// Set when the store is dropped: the rows its buffers had then, those of a commit under way and the pending ones,
    /// and the bytes of both.
    /// A dataframe that outlives its store reads no more than these. Its mapped buffers are the files of the folder,
    /// which the next writer of this process goes on with: the counts in them grow with rows whose words this
    /// dataframe's word store never gets.
    left: OnceLock<(u64, u64, u64)>,
}

impl<F: FsBase> Frame<F> {
    /// The name given when the dataframe was created.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The schema.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// What the frame holds now, as a snapshot for one read or query. It does not look for news of a writer (see `view`).
    fn snapshot(&self) -> Result<View<F>> {
        let state = self.state.load();
        let committing_rows = match &state.committing {
            Some(buffer) => buffer.rows()?,
            None => 0,
        };
        let pending_rows = state.pending.rows()?;
        // after the counts: a store that is dropped between the two leaves counts that are no smaller
        let (committing_rows, pending_rows) = match self.left.get() {
            Some(&(committing, pending, _)) => (committing_rows.min(committing), pending_rows.min(pending)),
            None => (committing_rows, pending_rows),
        };
        Ok(View { state, committing_rows, pending_rows })
    }

    /// Bytes the pending rows of this dataframe take (cells and row heap), including those of a commit under way.
    pub fn pending_bytes(&self) -> u64 {
        let bytes = self.state.load().buffers().map(|b| b.pending_bytes()).sum();
        self.left.get().map_or(bytes, |&(_, _, left)| bytes.min(left))
    }

    /// When the oldest pending row was pushed (Unix milliseconds), or 0 if there is none.
    fn first_push_ms(&self) -> u64 {
        self.state.load().buffers().map(|b| b.first_push_ms()).filter(|&ms| ms > 0).min().unwrap_or(0)
    }

    /// Appends a row and returns its row number. With [`PendingMode::Mapped`] the row survives a crash of the process
    /// once this returns; it is in a segment after [`Store::commit`]. A commit running on another thread does not hold
    /// it up, except for the moment it takes the pending rows over. Fails with [`Error::ReadOnly`] if the store is
    /// read-only, sealed or being sealed, or was dropped.
    pub fn push_row(&self, row: &[Value<'_>]) -> Result<u64> {
        if !self.writable.load(Ordering::Acquire) {
            return Err(Error::ReadOnly);
        }
        let mut writer = self.writer.lock().or_poisoned()?;
        // again under the token: a seal and the drop of the store clear it under the token
        if !self.writable.load(Ordering::Acquire) {
            return Err(Error::ReadOnly);
        }
        // Under the token the pending buffer is the one the writers below belong to: only the freeze of a commit
        // replaces it, and that holds the token. The finish of a commit may replace the state meanwhile; it moves the
        // committing rows into a segment, so both states give the same row number and the same pending buffer.
        let state = self.state.load();
        let before = state.committed_rows + state.committing.as_ref().map_or(Ok(0), |c| c.rows())?;
        let WriterState { frames, epoch } = &mut *writer;
        let frame_writer = frames.get_mut(self.id).and_then(Option::as_mut);
        Ok(before + state.pending.push_row(frame_writer, epoch.as_mut(), row)?)
    }

    /// Starts an [`IngestWriter`] for this dataframe: a thread of the library (named `logsquash-ingest`) that pushes
    /// the rows other threads send to it, so that producers do not wait for each other. The thread calls
    /// [`push_row`](Self::push_row), so the rows are stored exactly as if their producers had called it. It does not
    /// commit: keep calling [`Store::commit_if_due`]. The thread holds the dataframe until the writer is closed or
    /// dropped. Fails with [`Error::ReadOnly`] if the store is read-only, sealed or dropped.
    pub fn ingest(self: &Arc<Self>, options: IngestOptions) -> Result<IngestWriter> {
        let frame = Arc::clone(self);
        ingest::start(move |row| frame.push_row(row), self.writable.clone(), options)
    }

    /// Holds the writer token of the store, so that every `push_row` waits until the result is dropped.
    #[cfg(test)]
    pub(crate) fn hold_writer_token(&self) -> impl Sized + '_ {
        self.writer.lock().unwrap()
    }

    fn search_in(&self, view: View<F>, query: &Query) -> Result<RowIds<'_, F>> {
        let prepared = query::prepare(query, &self.schema, &self.words, &self.tokenizer)?;
        Ok(RowIds { frame: self, view, prepared, unit: 0, pending: Vec::new().into_iter(), done: false })
    }
}

io_impl! {
impl<F> Frame<F>, async trait FrameAsync {
    /// A snapshot for one read or query. A read-only store first picks up new commits and pending rows of the writer.
    fn view(&self) -> Result<View<F>> {
        // A store that follows nobody has nothing to pick up, so the store is not upgraded and none of its cells is
        // loaded: a writable store returns at once from both calls below, and so does a read-only one that is sealed
        // or whose writer keeps its rows in memory (no epoch, no new word). Acquire: `reload_from` stores `false`
        // (release) after the states, the words and the epochs of the reload that found the store sealed, so the
        // snapshot taken here is of that final state.
        if !self.follows.load(Ordering::Acquire) {
            return self.snapshot();
        }
        // A store that follows a writer and was dropped can no longer pick up what the writer commits: reading on from the
        // last snapshot would show a stale count as the truth (as `len` says: a zero would look like an empty dataframe).
        let shared = self.shared.get().map(|store| store.upgrade().ok_or_else(|| Error::Io(std::io::Error::other(crate::fs::STORE_GONE)))).transpose()?;
        let mut tries = 0;
        loop {
            if let Some(shared) = &shared {
                aw!(shared.refresh())?;
                // A reload on another thread stores the epochs and then the state of each dataframe. Between the two,
                // `refresh` finds the epochs up to date while this dataframe still has the buffers of an epoch that the
                // writer committed and deleted: a snapshot of them is short of rows, or fails on a file that is gone
                // (and the tries below run out while that thread is not scheduled). Wait for it instead.
                if shared.reload.is_busy() {
                    drop(enter!(shared.reload));
                }
            }
            let view = self.snapshot().and_then(|view| {
                // after the row counts: the words of those rows are published before them
                match &shared {
                    Some(shared) => shared.load_pending_words().map(|()| view),
                    None => Ok(view),
                }
            });
            match view {
                // The writer committed after `refresh` and deleted the pending files of the epoch this snapshot was
                // taken on, before it mapped them all. What it held is in a segment now: start over on the new epoch
                // (the same retry as a reload that finds its manifest outdated, decision 128). A file that is really
                // missing keeps failing, and the error comes out after the tries.
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound && tries < READER_RETRIES => {
                    tries += 1;
                    std::thread::yield_now();
                }
                view => return view,
            }
        }
    }

    /// Number of rows, committed and pending. Fails when a read-only store that follows a writer cannot pick up the
    /// writer's latest state (an I/O error, damaged pending files): a count of 0 would look like an empty dataframe.
    pub fn len(&self) -> Result<u64> {
        Ok(aw!(self.view())?.len())
    }

    /// Whether there are no rows. Fails as [`len`](Self::len) does.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(aw!(self.len())? == 0)
    }

    /// Rows not committed yet: pushed since the last commit, including those of a commit under way. A read-only store
    /// counts the rows the writer has published. Fails as [`len`](Self::len) does.
    pub fn pending_rows(&self) -> Result<u64> {
        Ok(aw!(self.view())?.buffered_rows())
    }

    /// Reads one row.
    pub fn row(&self, row: u64) -> Result<Vec<OwnedValue>> {
        let view = aw!(self.view())?;
        match view.locate(row) {
            Some((segment, local)) => {
                let reader = &view.segments()[segment].reader;
                aw!(reader.with_blocks(Prefetch::Block, |rows| rows.row(&self.schema, &self.words, local)))
            }
            None => {
                let (buffer, rows, local) = view.buffer_row(row)?;
                buffer.with_source(rows, |source| {
                    let columns = self.schema.columns().iter().enumerate();
                    columns.map(|(i, column)| source_value(source, column, &self.words, local, i)).collect()
                })
            }
        }
    }

    /// Reads one value.
    pub fn value(&self, row: u64, column: usize) -> Result<OwnedValue> {
        let view = aw!(self.view())?;
        match view.locate(row) {
            Some((segment, local)) => {
                let reader = &view.segments()[segment].reader;
                aw!(reader.with_blocks(Prefetch::Block, |rows| rows.value(&self.schema, &self.words, local, column)))
            }
            None => {
                let (buffer, rows, local) = view.buffer_row(row)?;
                let col = self.schema.columns().get(column).ok_or_else(|| Error::ColumnOutOfRange)?;
                buffer.with_source(rows, |source| source_value(source, col, &self.words, local, column))
            }
        }
    }

    /// Writes the text of a string cell into `out`; `false` for null.
    pub fn write_string(&self, row: u64, column: usize, out: &mut BytesMut) -> Result<bool> {
        let col = self.schema.columns().get(column).ok_or_else(|| Error::ColumnOutOfRange)?;
        if col.ty != ColumnType::String {
            return Err(Error::TypeMismatch { column: col.name.clone() });
        }
        let view = aw!(self.view())?;
        match view.locate(row) {
            Some((segment, local)) => {
                let reader = &view.segments()[segment].reader;
                // run again after a missing block (see `with_blocks`), it has written nothing yet: the text is decoded
                // when the cell and its row-heap block are there
                aw!(reader.with_blocks(Prefetch::Block, |rows| rows.write_string(&self.words, local, column, out)))
            }
            None => {
                let (buffer, rows, local) = view.buffer_row(row)?;
                buffer.with_source(rows, |source| {
                    let (cell, null) = source.cell(local, column)?;
                    if null {
                        return Ok(false);
                    }
                    source.with_entry(cell, |tail| decode_with(&self.words, tail, out).map(|_| ()))?;
                    Ok(true)
                })
            }
        }
    }

    /// The row numbers that match `query`, in insertion order, evaluated one segment at a time and then over the pending
    /// rows. The search works on a snapshot taken when it starts: rows pushed or committed later are not seen.
    pub fn search(&self, query: &Query) -> Result<RowIds<'_, F>> {
        let view = aw!(self.view())?;
        self.search_in(view, query)
    }

    /// The number of rows that match `query`.
    pub fn count(&self, query: &Query) -> Result<u64> {
        let view = aw!(self.view())?;
        let prepared = query::prepare(query, &self.schema, &self.words, &self.tokenizer)?;
        let (mut n, mut unit) = (0, 0);
        while let Some((_, rows)) = aw!(self.evaluate_unit(&view, &prepared, unit))? {
            n += rows.len() as u64;
            unit += 1;
        }
        Ok(n)
    }

    /// One page of the rows that match `query`, optionally sorted by a fixed-size column (nulls last). `total` is the number
    /// of matches in all, whatever the page.
    ///
    /// **What a page costs.**
    /// - *Without `order_by`* the page is a window of the matches in row order: the matches are counted as the segments are
    ///   searched and only the rows of the window are kept, so the memory is that of the page (`limit` row numbers), not of
    ///   the matches. Every segment is still searched to the end, since `total` needs every match.
    /// - *With `order_by`* every match is needed before the first row of the page is known: the sort column of every segment
    ///   that holds a match is read (its blocks, not the row heap), and the row number and key of each match are in memory at
    ///   once, about 50 bytes per match (10 million matches take about 500 MB), whatever `offset` and `limit` are. Only the
    ///   rows up to the end of the page are put in order (a pass that finds the matches already in the order, or in its
    ///   reverse, as a key that grows with the row number does; otherwise a selection and a sort of that part), so the sort
    ///   is cheap, the read and the memory are not. Matches that the page cannot reach cost the same as those it can.
    /// - Ties of the key come in row order, and a null key sorts last in both directions, so the same query on the same
    ///   rows gives the same page.
    ///
    /// For a long result, page through it without an order, or narrow the query (a range on the sort column) first. The
    /// rows are of the snapshot taken when the call starts.
    pub fn search_page(&self, query: &Query, page: &Page) -> Result<PageResult> {
        let view = aw!(self.view())?;
        let prepared = query::prepare(query, &self.schema, &self.words, &self.tokenizer)?;
        let (mut rows, mut unit, mut total): (Vec<u64>, usize, u64) = (Vec::new(), 0, 0);
        // Without an order the page is a window of the matches in row order: only the rows in the window are kept (the
        // rest are counted), so the memory is that of the page, not of the matches. With an order every match needs its key.
        let window = (page.offset as u64, (page.offset as u64).saturating_add(page.limit as u64));
        while let Some(found) = aw!(self.search_unit(&view, &prepared, unit))? {
            if page.order_by.is_none() {
                let len = found.len() as u64;
                let (from, to) = (window.0.saturating_sub(total).min(len) as usize, window.1.saturating_sub(total).min(len) as usize);
                rows.extend_from_slice(&found[from..to]);
            } else {
                rows.extend_from_slice(&found);
            }
            total += found.len() as u64;
            unit += 1;
        }
        if let Some(order) = page.order_by {
            let column = self.schema.columns().get(order.column).ok_or_else(|| Error::ColumnOutOfRange)?;
            if column.ty.is_variable() {
                return Err(Error::TypeMismatch { column: column.name.clone() });
            }
            let keys = aw!(self.sort_keys(&view, &rows, order.column))?;
            let mut keyed: Vec<(Option<u64>, u64)> = keys.into_iter().zip(rows).collect();
            // a total order with no ties: it ends with the row number, which is unique
            let order = |a: &(Option<u64>, u64), b: &(Option<u64>, u64)| match (a.0, b.0) {
                (Some(x), Some(y)) => (if order.descending { y.cmp(&x) } else { x.cmp(&y) }).then(a.1.cmp(&b.1)),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => a.1.cmp(&b.1),
            };
            // Only the rows up to the end of the page are put in order: the first `wanted` of the order are picked
            // (in any order) and sorted. Without ties they are the rows a sort of everything would put first.
            let wanted = page.offset.saturating_add(page.limit);
            if wanted == 0 {
                keyed.clear();
            }
            // Rows come in row order, and the key often grows with it (an id, a timestamp): then the rows are in order
            // already, or in the reverse of it, which one pass tells and a selection would not use.
            else if keyed.is_sorted_by(|a, b| order(a, b).is_le()) {
                keyed.truncate(wanted);
            } else if keyed.is_sorted_by(|a, b| order(a, b).is_ge()) {
                keyed.reverse();
                keyed.truncate(wanted);
            } else if wanted < keyed.len() {
                keyed.select_nth_unstable_by(wanted - 1, order);
                keyed.truncate(wanted);
                keyed.sort_unstable_by(order);
            } else {
                keyed.sort_unstable_by(order);
            }
            rows = keyed.into_iter().map(|(_, row)| row).collect();
        }
        // ordered rows are the first `offset + limit` of the order: the page skips `offset` of them; unordered rows are
        // the window itself already
        let skip = if page.order_by.is_some() { page.offset } else { 0 };
        Ok(PageResult { total, rows: rows.into_iter().skip(skip).take(page.limit).collect() })
    }

    /// The cells of `column` to sort `rows` by (`None` for null), in the order of `rows`: ascending row numbers of
    /// `view`, as a search gives them. The rows of one segment are read together.
    fn sort_keys(&self, view: &View<F>, rows: &[u64], column: usize) -> Result<Vec<Option<u64>>> {
        let mut keys = Vec::with_capacity(rows.len());
        let mut rest = rows;
        for segment in view.segments() {
            let (inside, after) = rest.split_at(rest.partition_point(|&row| row < segment.start + segment.rows));
            rest = after;
            if inside.is_empty() {
                continue;
            }
            let found: Vec<Option<u64>> = aw!(segment.reader.with_blocks(Prefetch::Column, |blocks| {
                let key = |&row: &u64| SegmentRows::cell(blocks, row - segment.start, column).map(|(cell, null)| (!null).then_some(cell));
                inside.iter().map(key).collect()
            }))?;
            keys.extend(found);
        }
        for &row in rest {
            let (buffer, readable, local) = view.buffer_row(row)?;
            let (cell, null) = buffer.with_source(readable, |source| source.cell(local, column))?;
            keys.push((!null).then_some(cell));
        }
        Ok(keys)
    }

    /// The matches of `prepared` in one unit of `view`, as global row numbers: the segments in order, then the rows of a
    /// commit under way, then the pending rows. `None` after the last.
    fn search_unit(&self, view: &View<F>, prepared: &[Prepared], unit: usize) -> Result<Option<Vec<u64>>> {
        let found = aw!(self.evaluate_unit(view, prepared, unit))?;
        Ok(found.map(|(base, rows)| rows.into_iter().map(|r| base + u64::from(r)).collect()))
    }

    /// The matches of `prepared` in one unit of `view` (see `search_unit`): the number of the unit's first row and the
    /// matching rows counted from it. A count needs only how many there are.
    fn evaluate_unit(&self, view: &View<F>, prepared: &[Prepared], unit: usize) -> Result<Option<(u64, Vec<u32>)>> {
        if let Some(segment) = view.segments().get(unit) {
            // before the evaluation, which does no I/O
            let index = segment.index()?;
            let index = index.as_deref();
            let rows = aw!(segment.reader.with_blocks(Prefetch::Column, |blocks| query::evaluate(blocks, index, &self.words, prepared, self.text_match)))?;
            return Ok(Some((segment.start, rows)));
        }
        let (buffer, rows, base) = match unit - view.segments().len() {
            0 => match view.committing() {
                Some((buffer, rows)) => (buffer, rows, view.committed_rows()),
                None => return Ok(Some((view.committed_rows(), Vec::new()))),
            },
            1 => (view.pending(), view.pending_rows, view.committed_rows() + view.committing_rows()),
            _ => return Ok(None),
        };
        if rows == 0 {
            return Ok(Some((base, Vec::new())));
        }
        let found = buffer.with_source(rows, |source| {
            let index = buffer.index(source, &self.schema, &self.words)?;
            query::evaluate(source, index.as_deref(), &self.words, prepared, self.text_match)
        })?;
        Ok(Some((base, found)))
    }
}
}

impl<F: FileSystem> Frame<F> {
    /// An iterator over all rows in insertion order.
    pub fn rows(&self) -> FrameRows<'_, F> {
        FrameRows::new(self)
    }
}

/// Lazy iterator over the row numbers that match a query; see [`Frame::search`].
pub struct RowIds<'a, F: FsBase = StdFs> {
    frame: &'a Frame<F>,
    view: View<F>,
    prepared: Vec<Prepared>,
    unit: usize,
    pending: std::vec::IntoIter<u64>,
    done: bool,
}

io_impl! {
impl<F> RowIds<'_, F>, async trait RowIdsAsync {
    /// The next match: `Iterator::next`, and the `next` of an [`AsyncRowIds`]. One unit is evaluated per call that
    /// finds no match left from the unit before.
    fn next_row(&mut self) -> Option<Result<u64>> {
        loop {
            if let Some(row) = self.pending.next() {
                return Some(Ok(row));
            }
            if self.done {
                return None;
            }
            match aw!(self.frame.search_unit(&self.view, &self.prepared, self.unit)) {
                Ok(Some(rows)) => {
                    self.unit += 1;
                    self.pending = rows.into_iter();
                }
                Ok(None) => self.done = true,
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}
}

impl<F: FileSystem> Iterator for RowIds<'_, F> {
    type Item = Result<u64>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_row()
    }
}

/// Iterator over the rows of a [`Frame`].
pub struct FrameRows<'a, F: FsBase = StdFs> {
    frame: &'a Frame<F>,
    next: u64,
    /// Rows the dataframe had when it was last looked at: rows below it are read without looking again.
    known: u64,
    /// A look at the dataframe failed: the error was yielded and the iterator has ended.
    failed: bool,
}

impl<'a, F: FsBase> FrameRows<'a, F> {
    pub(crate) fn new(frame: &'a Frame<F>) -> Self {
        Self { frame, next: 0, known: 0, failed: false }
    }
}

io_impl! {
impl<F> FrameRows<'_, F>, async trait FrameRowsAsync {
    /// The next row: `Iterator::next`, and the `next` of an [`AsyncFrameRows`].
    ///
    /// The dataframe is looked at again (for rows pushed meanwhile, and in a read-only store for news of the writer)
    /// only when every row known so far was yielded. If that look fails, its error is yielded once and the iteration
    /// is over: every later look would fail the same way, and it must not end as if the dataframe were finished.
    fn next_row(&mut self) -> Option<Result<Vec<OwnedValue>>> {
        if self.failed {
            return None;
        }
        if self.next >= self.known {
            match aw!(self.frame.view()) {
                Ok(view) => self.known = view.len(),
                Err(e) => {
                    self.failed = true;
                    return Some(Err(e));
                }
            }
            if self.next >= self.known {
                return None;
            }
        }
        // The cursor moves after the read: an async `next` dropped while it reads must not lose the row (read futures
        // may be dropped). A read that fails still moves it on, as before.
        let item = aw!(self.frame.row(self.next));
        self.next += 1;
        Some(item)
    }
}
}

impl<F: FileSystem> Iterator for FrameRows<'_, F> {
    type Item = Result<Vec<OwnedValue>>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_row()
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Store

struct Committed {
    heap_bytes: u64,
    heap_words: u32,
    sealed: bool,
    epoch: u64,
    store_id: u128,
    mapped: bool,
    pending_dir: String,
    /// Bytes of the words in the word store at the last commit (to measure the pending words).
    word_bytes: u64,
    /// The committed lengths of the pack files, in a packed folder.
    pack: Option<PackMeta>,
}

impl Committed {
    fn from_manifest(manifest: &Manifest, word_bytes: u64) -> Self {
        Self {
            heap_bytes: manifest.heap_bytes,
            heap_words: manifest.heap_words,
            sealed: manifest.sealed,
            epoch: manifest.epoch,
            store_id: manifest.store_id,
            mapped: manifest.mapped,
            pending_dir: manifest.pending_dir.clone(),
            word_bytes,
            pack: manifest.pack,
        }
    }
}

/// The epochs of the mapped pending buffer in use (DESIGN.md 14.17). Never changed in place: `Shared::epochs` is
/// replaced by a new value.
#[derive(Clone, Default)]
struct Epochs {
    /// The epoch of a commit under way: frozen, it gets no more rows or words. The manifest still names it.
    committing: Option<Arc<Epoch>>,
    /// The epoch that takes new rows.
    live: Option<Arc<Epoch>>,
}

impl Epochs {
    /// The epoch the manifest names.
    fn base(&self) -> Option<&Arc<Epoch>> {
        self.committing.as_ref().or(self.live.as_ref())
    }

    fn all(&self) -> impl Iterator<Item = &Arc<Epoch>> {
        self.committing.iter().chain(self.live.iter())
    }
}

/// A commit whose rows are frozen in the `committing` buffers of the frames (DESIGN.md 14.17), and what its manifest
/// will say.
struct Frozen {
    /// Words the commit puts into the heap: all words when it froze.
    words: u32,
    /// Bytes of those words in the word store.
    word_bytes: u64,
    /// The epoch the manifest will name.
    next: u64,
    store_id: u128,
    mapped: bool,
    pending_text: String,
    seal: bool,
}

/// Where the pending rows go after a commit: what the options ask for (nowhere after a seal).
struct PendingTarget {
    store_id: u128,
    mapped: bool,
    /// The pending directory as the manifest records it.
    pending_text: String,
}

/// What a call of `Shared::commit_gated` is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CommitKind {
    /// [`Store::commit`]: a failure after the freeze leaves the frozen rows to the next commit.
    Commit,
    /// [`Store::seal`]: pushes are refused from the freeze on; a failure undoes the freeze.
    Seal,
    /// The commit at a writable open that moves the pending rows to another mode, directory or store id: readers
    /// cannot follow it into the next epoch, and a failure undoes the freeze.
    Switch,
}

/// Armed while the second step of a commit runs (`Shared::finish`), and forgotten when that returns. It is dropped only
/// when the step does not return: its future was dropped at an await (or it panicked, which the gate records by
/// itself). The files of the commit may then be written in part, the manifest may or may not be replaced, and nothing
/// in memory was switched over, so the next commit could not tell what to do: the commit gate is poisoned, and commits,
/// seals and new dataframes fail with [`Error::Corrupt`] until the store is opened again. Opening it finishes the
/// commit from the files, as after a crash. A blocking store never drops it.
struct Unfinished<'a>(&'a Gate);

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        self.0.poison();
    }
}

/// What the writer token guards: the writers of the pending buffers that take new rows. Readers never need it.
#[derive(Default)]
struct WriterState {
    /// By frame id: the writer of the frame's `FrameState::pending` buffer if that is mapped, `None` for a memory
    /// buffer (which has its own lock).
    frames: Vec<Option<FrameWriter>>,
    /// The writer of the words region of the live epoch, if the pending buffers are mapped.
    epoch: Option<EpochWriter>,
}

/// How many times a read-only store reads the manifest again when the writer deleted the pending files it names (it
/// committed again meanwhile). Each try follows a commit, so more are needed only when commits come faster than a
/// manifest can be read.
const READER_RETRIES: usize = 64;

/// The lock of the pending files of one store in a shared `pending_dir` (DESIGN.md 14.18): `p-<store id>.lock`, which
/// holds the canonical path of the store that writes them.
struct PendingLock {
    dir: PathBuf,
    store_id: u128,
    lock: FileLock,
}

enum Claim {
    Ours(PendingLock),
    /// Another store has the same id: this one is a copy of it (`cp -r`, or a backup restored next to it).
    Copy,
}

/// What opening the epochs of a manifest found.
#[derive(Default)]
struct OpenedEpochs {
    epochs: Epochs,
    /// The writer of the live epoch (a writable open).
    writer: Option<EpochWriter>,
    /// The manifest names pending files that do not exist.
    missing: bool,
    /// During a commit: the words, and their bytes, before the epoch that took the new rows.
    split: Option<(u32, u64)>,
}

/// The name by which a store owns pending files in a shared `pending_dir`: the canonical path of its folder (what the
/// lock of the directory holds, and what `Epoch::record_owner` writes for readers).
fn owner_name(store_dir: &Path) -> Result<String> {
    Ok(std::fs::canonicalize(store_dir)?.to_string_lossy().into_owned())
}

/// Opens the epoch the manifest names and, while a commit of it is under way, the next one, and loads their words
/// (DESIGN.md 14.17). `words` holds the heap words.
fn open_epochs(pdir: &Path, manifest: &Manifest, options: &StoreOptions, words: &Words, writable: bool) -> Result<OpenedEpochs> {
    if !manifest.mapped || manifest.sealed {
        return Ok(OpenedEpochs::default());
    }
    let sizes = options.chunk_sizes();
    let id = manifest.store_id;
    // An epoch with its words loaded. A writer takes an epoch whose words are damaged as missing, like one whose header
    // is (`Epoch::open`): it starts the epoch again, where a folder that no store can open would be left. A store that
    // only reads reports the damage: it cannot repair.
    let open = |number, base_words| -> Result<Option<(Arc<Epoch>, Option<EpochWriter>)>> {
        let Some(opened) = Epoch::open(pdir, id, number, base_words, sizes, writable)? else {
            return Ok(None);
        };
        if writable {
            return Ok(opened.0.recover_words(&mut words.writer()?)?.then_some(opened));
        }
        opened.0.load_words(&mut words.writer()?)?;
        Ok(Some(opened))
    };
    let Some((base, base_writer)) = open(manifest.epoch, manifest.heap_words)? else {
        return Ok(OpenedEpochs { missing: true, ..OpenedEpochs::default() });
    };
    let next = base.next();
    if next != 0 && base.superseded_by() == 0 {
        if !writable {
            // A reader loaded the words of the epoch while its writer may still have pushed rows. Once `next` is set
            // the epoch gets no more words: all of them now, since the words of the next epoch count on from them.
            base.load_words(&mut words.writer()?)?;
        }
        let split = (words.word_count(), words.byte_len());
        let mut recreated = false;
        let live = match open(next, split.0)? {
            Some(live) => Some(live),
            // deleted by hand or lost: the frozen epoch must not take rows again
            None if writable => {
                recreated = true;
                Some(Epoch::create(pdir, id, next, split.0, sizes).map(|(epoch, writer)| (epoch, Some(writer)))?)
            }
            None => None,
        };
        if let Some((live, writer)) = live {
            // the frozen epoch gets no more words: its writer is not kept
            let epochs = Epochs { committing: Some(base), live: Some(live) };
            // the live epoch was made again if its files were gone (a power loss): its rows are lost, and the report says so
            return Ok(OpenedEpochs { epochs, writer, missing: recreated, split: Some(split) });
        }
    }
    Ok(OpenedEpochs { epochs: Epochs { committing: None, live: Some(base) }, writer: base_writer, ..OpenedEpochs::default() })
}

/// The state of a store, shared with its frames (which use it to refresh a read-only store).
///
/// Locks and their order (the whole graph): the commit gate, then the writer token, then the lock of a memory buffer
/// (`DataFrame::inner`), then the writer of the words ([`Words::writer`], a leaf). The gates are not locks (see
/// [`crate::gate`]) and are held across file I/O. No lock is, across I/O through `fs`. Reading words takes no lock, so
/// a read or a search never waits for a push. The reload gate is used by read-only stores, which use neither the
/// commit gate nor the token; they take the writer of the words to load the words of a writer process. Every other field that changes is a
/// snapshot cell (rule S1 of [`crate::snapshot`]): stored by the holder of the commit gate in a writable store and by
/// the holder of the reload gate in a read-only one, read by anyone without a lock.
///
/// A panic under the token poisons it, and a panic inside a gate is remembered by the gate (a change of several cells
/// may be half-made): the calls that need them then fail with [`Error::Corrupt`] and the store has to be opened again.
struct Shared<F: FsBase> {
    /// What the files of the folder are read and written through, except the lock and the mapped files (see
    /// [`crate::fs`]).
    fs: F,
    dir: PathBuf,
    options: StoreOptions,
    words: Arc<Words>,
    /// Whether rows can be added. Cleared and set under the writer token (a seal, its failure, the drop).
    writable: Arc<AtomicBool>,
    /// Opened with [`Store::open_read_only`]: the store may follow a writer. Unlike `writable` it never changes, so a
    /// store that is being sealed is not taken for a reader of itself.
    read_only: bool,
    /// The writer token: serializes everything that changes the pending rows (inserting a row, the freeze of a commit,
    /// adding the buffer of a new dataframe; DESIGN.md 14.17) and owns the writers of the pending buffers. A folder has
    /// one writer at a time. It is never held across file I/O through `fs`.
    writer: Arc<Mutex<WriterState>>,
    /// Serializes commits, seals and the creation of dataframes (the writers of the manifest).
    commit: Gate,
    /// A commit that froze its rows but failed to write them; the next commit finishes it first. Commit gate.
    backlog: SnapshotOption<Frozen>,
    /// What the manifest says. Commit gate, or reload gate.
    committed: Snapshot<Committed>,
    /// The dataframes, by id. Commit gate (`create_frame`), or reload gate.
    frames: Snapshot<Vec<Arc<Frame<F>>>>,
    /// The sorted word table, present once the store has been sealed. Set once: by the seal, or by the reload that
    /// finds the store sealed.
    word_table: OnceLock<WordTable>,
    /// The open segment files of all dataframes, at most [`Store::max_open_segments`] of them.
    segment_files: Arc<FilePool<F>>,
    /// What the segment readers of all dataframes keep in memory, and its limits (`StoreOptions::cache`).
    cache: Arc<StoreCache>,
    /// `segments.bin` of a packed folder, which its segment readers share. Never changes: a folder keeps its layout.
    pack: Option<Arc<PackFile<F>>>,
    /// The epochs of the mapped pending buffer. Commit gate, or reload gate.
    epochs: Snapshot<Epochs>,
    /// Serializes the reloads of a read-only store.
    reload: Gate,
    recovery: RecoveryReport,
    /// A weak reference to this, for the frames a reload adds.
    me: OnceLock<Weak<Shared<F>>>,
    /// The writer lock of the folder: held while the store is open for writing, released by the seal. Commit gate.
    lock: SnapshotOption<FileLock>,
    /// The locks of this store's pending files in a shared `pending_dir` (DESIGN.md 14.18). Commit gate.
    pending_locks: Snapshot<Vec<Arc<PendingLock>>>,
    /// Whether a read has to look for news of a writer first: true only in a read-only store whose manifest says the
    /// pending rows are mapped and the store is not sealed. A hint for `Frame::view`; `follows_writer` stays the
    /// authority for everything that holds a gate. It is false from the start or goes from true to false once, and
    /// never back: a store whose manifest is sealed or not mapped is never reloaded. Stored by the holder of the
    /// reload gate (`reload_from`), after everything else that reload stores.
    follows: Arc<AtomicBool>,
}

impl<F: FsBase> Drop for Shared<F> {
    /// Frames can outlive their store. Their writes stop here, under the writer token, before the writer lock is
    /// released with the fields: another writer may open the folder right after (DESIGN.md decision 124).
    fn drop(&mut self) {
        let _writer = self.writer.lock().ignore_poison();
        self.writable.store(false, Ordering::Release);
        // Their reads stop at the rows there are now (`Frame::left`). A count that cannot be read (a reader whose
        // pending files went away) is not kept: that dataframe's reads fail the same way.
        for frame in self.frames.load().iter() {
            let state = frame.state.load();
            if let (Ok(committing), Ok(pending)) = (state.committing.as_ref().map_or(Ok(0), |buffer| buffer.rows()), state.pending.rows()) {
                let bytes = state.buffers().map(|b| b.pending_bytes()).sum();
                let _ = frame.left.set((committing, pending, bytes));
            }
        }
    }
}

/// What the segments of a store are opened with: the pool of its open files, its cache, and its pack file if the
/// folder is packed.
struct SegmentHome<'a, F: FsBase> {
    pool: &'a Arc<FilePool<F>>,
    cache: &'a Arc<StoreCache>,
    pack: Option<&'a Arc<PackFile<F>>>,
}

/// A folder with a shared word heap and dictionary and the dataframes that use them.
///
/// A store opened for writing holds the folder's writer lock. A read-only store ([`Store::open_read_only`]) of a store
/// whose writer keeps its pending rows mapped ([`PendingMode::Mapped`]) follows the writer: every read and query first
/// picks up new commits and new pending rows (DESIGN.md 14.7).
///
/// `F` is the [`FileSystem`] the files of the folder are read and written through: [`StdFs`] (`std::fs`) unless the
/// store is made with [`Store::create_in`], [`Store::open_in`] or [`Store::open_read_only_in`]. The writer lock and
/// the memory-mapped files use `std` in any case (see [`crate::fs`]).
///
/// The calls block the thread while they read or write files. [`AsyncStore`] is the same store for asynchronous code:
/// the same files, written by the same code, behind an [`AsyncFileSystem`](crate::fs::AsyncFileSystem).
pub struct Store<F: FsBase = StdFs> {
    shared: Arc<Shared<F>>,
}

/// Takes the writer lock of a folder (an exclusive lock on its `lock` file, see [`crate::lock`]); released when dropped.
fn acquire_writer_lock(dir: &Path) -> Result<FileLock> {
    FileLock::try_lock(&dir.join("lock"))
}

io_impl! {
impl<F> F, trait StoreFs, async trait AsyncStoreFs {
    /// Makes the renames in `dir` durable where the file system can. A failure is not reported (as before the store had a
    /// file system to plug in): the renamed file is complete and in place, so the caller's work is done and visible, and
    /// reporting an error after the commit point would make a commit that happened look like one that did not.
    fn sync_dir_quietly(&self, dir: &Path) {
        let _ = aw!(self.sync_dir(dir));
    }

    /// Replaces the manifest atomically: write a temporary file, sync it, rename it over the old one.
    fn write_manifest(&self, dir: &Path, manifest: &Manifest) -> Result<()> {
        let tmp = dir.join("manifest.tmp");
        let file = aw!(self.open(&tmp, OpenMode::Create))?;
        aw!(file.write_all_at(manifest.encode(), 0))?;
        aw!(file.sync_all())?;
        drop(file);
        aw!(self.rename(&tmp, &dir.join("manifest")))?;
        aw!(self.sync_dir_quietly(dir));
        Ok(())
    }

    fn read_manifest(&self, dir: &Path) -> Result<Manifest> {
        Manifest::decode(&aw!(self.read(&dir.join("manifest")))?)
    }

    /// Reads the committed part of `heap.bin` (to be decoded with [`decode_heap`]).
    fn read_heap(&self, path: &Path, committed_bytes: u64) -> Result<Vec<u8>> {
        let corrupt = || Error::Corrupt("heap file header or length");
        let file = aw!(self.open(path, OpenMode::Read))?;
        // the length first: a damaged manifest must not make this allocate more than the file holds
        if aw!(file.stat())?.len < committed_bytes {
            return Err(corrupt());
        }
        let bytes = aw!(file.read_exact_at(vec![0u8; usize::try_from(committed_bytes).map_err(|_| corrupt())?], 0))?;
        if bytes.get(..8) != Some(HEAP_MAGIC.as_slice()) {
            return Err(corrupt());
        }
        Ok(bytes)
    }

    /// Reads the bytes `from..to` of `heap.bin`, both committed lengths of it (to be decoded with
    /// [`decode_heap_records`]). The magic of the file is not read again: the open checked it.
    fn read_heap_tail(&self, path: &Path, from: u64, to: u64) -> Result<Vec<u8>> {
        let corrupt = || Error::Corrupt("heap file header or length");
        if from >= to {
            return Ok(Vec::new());
        }
        let file = aw!(self.open(path, OpenMode::Read))?;
        // the length first: a damaged manifest must not make this allocate more than the file holds
        if aw!(file.stat())?.len < to {
            return Err(corrupt());
        }
        Ok(aw!(file.read_exact_at(vec![0u8; usize::try_from(to - from).map_err(|_| corrupt())?], from))?)
    }

    /// Reads the committed words of `heap.bin` into `words`, which must be empty, and publishes them: word `i` of the file
    /// gets ordinal `i`. The file is read before the writer of the words is taken.
    fn load_heap(&self, path: &Path, committed_bytes: u64, committed_words: u32, words: &Words) -> Result<()> {
        let bytes = aw!(self.read_heap(path, committed_bytes))?;
        let mut words = words.writer()?;
        // Room up front, so the table is not rebuilt on the way; bounded by the bytes read, since `committed_words`
        // comes from the manifest and is checked only as the words are decoded (a damaged count would reserve
        // gigabytes first). Words that compress below a byte each just grow the table as they come.
        words.reserve(committed_words.min(u32::try_from(bytes.len()).unwrap_or(u32::MAX)));
        decode_heap(&bytes, committed_words, |ordinal, word| {
            // a word that is in the file twice gets its first ordinal back
            if words.intern(word)? != ordinal {
                return Err(Error::Corrupt("heap word ordinal"));
            }
            // published one by one: nothing piles up in the staging area, and no reader has this store yet
            words.publish();
            Ok(())
        })
    }

    /// Writes `blocks` (see [`encode_heap_blocks`]) after byte `at` of `heap.bin`, dropping anything after `at`, and syncs
    /// the file; returns the new length. A file that is shorter than `at` (the committed length) is damaged:
    /// [`Error::Corrupt`], and nothing is written.
    fn append_heap(&self, path: &Path, at: u64, blocks: Vec<u8>) -> Result<u64> {
        // `OpenMode::Write` creates a missing file, and a heap that starts with `at` zero bytes would follow
        if !aw!(self.exists(path))? {
            return Err(Error::Io(std::io::Error::new(std::io::ErrorKind::NotFound, "heap.bin is missing")));
        }
        let file = aw!(self.open(path, OpenMode::Write))?;
        // `set_len` would fill a file that lost its end with zeros, and the words of this commit would follow them
        if aw!(file.stat())?.len < at {
            return Err(Error::Corrupt("heap file is shorter than the manifest says"));
        }
        aw!(file.set_len(at))?;
        let length = at + blocks.len() as u64;
        if !blocks.is_empty() {
            aw!(file.write_all_at(blocks, at))?;
        }
        aw!(file.sync_all())?;
        Ok(length)
    }

    /// Takes the pending files of `store_id` in `pdir` for the store in `store_dir` (the lock file and the directory through
    /// `std`, as all pending files: see [`crate::fs`]), unless they belong to another store
    /// with the same id: one that holds them now, or the one whose path the lock file names if a store with that id is still
    /// there. A store moved to another path (the lock file names a path without that store) takes them over.
    /// A store that only reads: whether the pending files of `epoch` in the shared directory `pdir` are another store's,
    /// by the rule of [`StoreFs::claim_pending`]: the epoch records another folder as its owner (`Epoch::record_owner`),
    /// and a store with this id is still there. A copy of a folder (`cp -r`, a restored backup) has the id and the
    /// `pending_dir` of its original, and would show the original's pending rows as its own.
    fn pending_is_foreign(&self, pdir: &Path, store_id: u128, epoch: u64, store_dir: &Path) -> Result<bool> {
        let Some(owner) = crate::pending::read_owner(pdir, store_id, epoch) else { return Ok(false) };
        // also when the recorded path is another name of this folder (the store was moved and a link left behind)
        let me = owner_name(store_dir)?;
        if owner == me || owner_name(Path::new(&owner)).is_ok_and(|canonical| canonical == me) {
            return Ok(false);
        }
        Ok(match aw!(self.read_manifest(Path::new(&owner))) {
            Ok(manifest) => manifest.store_id == store_id,
            // the store was moved or deleted: the files are this one's
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => true,
        })
    }

    fn claim_pending(&self, pdir: &Path, store_id: u128, store_dir: &Path) -> Result<Claim> {
        std::fs::create_dir_all(pdir)?;
        let path = pdir.join(format!("p-{store_id:032x}.lock"));
        let me = owner_name(store_dir)?;
        let lock = match FileLock::try_lock(&path) {
            Ok(lock) => lock,
            Err(Error::Locked) => return Ok(Claim::Copy),
            Err(e) => return Err(e),
        };
        let mut owner = String::new();
        // through the lock's handle: another handle would release the lock when closed (see crate::lock)
        let mut file = lock.file();
        file.read_to_string(&mut owner)?;
        // another name of this folder is this folder (the store was moved and a link left at the old path)
        let same = owner == me || owner_name(Path::new(&owner)).is_ok_and(|canonical| canonical == me);
        if !owner.is_empty() && !same {
            // Only a manifest that is not there (the store was moved or deleted) or names another store frees the files. Any
            // other failure to read it (permissions, I/O, damage) leaves the owner possibly alive: take nothing, since
            // taking its pending rows would lose them for it when it opens again.
            let still_there = match aw!(self.read_manifest(Path::new(&owner))) {
                Ok(m) => m.store_id == store_id,
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => true,
            };
            if still_there {
                return Ok(Claim::Copy);
            }
        }
        if owner != me {
            file.set_len(0)?;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(me.as_bytes())?;
            file.sync_all()?;
        }
        Ok(Claim::Ours(PendingLock { dir: pdir.to_path_buf(), store_id, lock }))
    }

    /// Opens the segment `meta` of the folder `dir`, and its index if there is one: files of their own, or parts of
    /// the pack files when the folder is packed.
    fn open_segment(
        &self,
        dir: &Path,
        meta: &SegmentMeta,
        columns: usize,
        start: u64,
        options: &StoreOptions,
        home: SegmentHome<'_, Self>,
    ) -> Result<Segment<Self>> {
        let reader = match (&meta.place, home.pack) {
            (Some(place), Some(pack)) => aw!(SegmentReader::<Self>::open_at(self, pack, place.segment.offset, place.segment.len, columns))?,
            (None, None) => aw!(SegmentReader::<Self>::open(self, &dir.join(&meta.file), columns, home.pool))?,
            // `Manifest::decode` gives every segment of a packed folder a place, and no other segment one
            _ => return Err(Error::Corrupt("manifest pack range")),
        };
        let reader = reader.with_cache(home.cache);
        if reader.rows() != meta.rows {
            return Err(Error::Corrupt("segment row count differs from the manifest"));
        }
        let source = match &meta.place {
            Some(place) if place.index == Part::NONE => None,
            Some(place) => Some(IndexSource::Pack(dir.join(INDEXES_FILE), place.index)),
            None => {
                let path = dir.join(index_file_name(&meta.file));
                if aw!(self.exists(&path))? { Some(IndexSource::File(path)) } else { None }
            }
        };
        let index = match (source, options.cache.indexes) {
            (None, _) => IndexSlot::None,
            (Some(source), IndexCache::AtOpen) => IndexSlot::Held(Arc::new(source.open()?)),
            (Some(source), IndexCache::OnDemand) => IndexSlot::OnDemand(source),
        };
        Ok(Segment { file: meta.file.clone(), rows: meta.rows, start, reader, index, place: meta.place })
    }

    /// Checks the two pack files of a packed folder against the lengths `pack` of its manifest (each is there, has
    /// its magic and is at least as long as committed), and gives `segments.bin` a place in `pool`.
    fn open_pack(&self, dir: &Path, pack: &PackMeta, pool: &Arc<FilePool<Self>>) -> Result<Arc<PackFile<Self>>> {
        let mut id = (0, 0);
        for (name, committed) in [(INDEXES_FILE, pack.indexes_bytes), (SEGMENTS_FILE, pack.segments_bytes)] {
            let file = aw!(self.open(&dir.join(name), OpenMode::Read))?;
            let stat = aw!(file.stat())?;
            // the length first: a file that lost its end has lost committed parts
            if stat.len < committed {
                return Err(Error::Corrupt("pack file is shorter than the manifest says"));
            }
            if aw!(file.read_exact_at(vec![0u8; PACK_MAGIC.len()], 0))? != PACK_MAGIC {
                return Err(Error::Corrupt("pack file magic"));
            }
            id = stat.id;
        }
        Ok(PackFile::new(dir.join(SEGMENTS_FILE), id, pool))
    }

    /// Opens the pack file at `path` to write parts from its committed length `at` on. A missing file is an error
    /// (`OpenMode::Write` would create one that starts with `at` zero bytes), a file shorter than `at` is damaged.
    /// Nothing is cut off: what a failed commit left above `at` is written over (DESIGN.md decision 182).
    fn open_pack_writer(&self, path: &Path, at: u64) -> Result<Self::File> {
        if !aw!(self.exists(path))? {
            return Err(Error::Io(std::io::Error::new(std::io::ErrorKind::NotFound, "a pack file is missing")));
        }
        let file = aw!(self.open(path, OpenMode::Write))?;
        if aw!(file.stat())?.len < at {
            return Err(Error::Corrupt("pack file is shorter than the manifest says"));
        }
        Ok(file)
    }

    /// Writes `bytes` at `*end` of the pack file `file` and moves `*end` past them; returns where they are.
    fn append_part(&self, file: &Self::File, end: &mut u64, bytes: Vec<u8>) -> Result<Part> {
        let part = Part { offset: *end, len: bytes.len() as u64 };
        aw!(file.write_all_at(bytes, part.offset))?;
        *end += part.len;
        Ok(part)
    }

    /// The word table of the folder `dir` as `manifest` describes it: of a sealed folder, a file of its own or a part
    /// of `indexes.bin`. `None`: not sealed, or it was never written (`Store::build_indexes` writes it).
    fn open_word_table(&self, dir: &Path, manifest: &Manifest) -> Result<Option<WordTable>> {
        if !manifest.sealed {
            return Ok(None);
        }
        match &manifest.pack {
            Some(pack) if pack.table == Part::NONE => Ok(None),
            Some(pack) => Ok(Some(WordTable::open_range(&dir.join(INDEXES_FILE), pack.table.offset, pack.table.len)?)),
            None => {
                let path = dir.join("words.idx");
                if aw!(self.exists(&path))? { Ok(Some(WordTable::open(&path)?)) } else { Ok(None) }
            }
        }
    }
}
}

impl Store {
    /// Creates a new, empty store in `path` (the folder is created if needed and must not hold a store yet).
    pub fn create(path: impl AsRef<Path>, options: StoreOptions) -> Result<Self> {
        Self::create_in(StdFs, path, options)
    }

    /// Opens an existing store for reading and writing. Fails with [`Error::Locked`] if another process has it open for
    /// writing, and with [`Error::ReadOnly`] if it was sealed. Files left by an interrupted commit are removed, and a
    /// commit that a crash interrupted after it took the pending rows over is finished. Pending rows left by a process
    /// that ended without committing are recovered (see [`Store::recovery`]). If the options ask for another
    /// [`PendingMode`] or `pending_dir` than the store uses, the pending rows are committed and the store switches.
    pub fn open(path: impl AsRef<Path>, options: StoreOptions) -> Result<Self> {
        Self::open_in(StdFs, path, options)
    }

    /// Opens an existing store for reading only. It does not take the writer lock, so it works while another process
    /// is writing. If that writer keeps its pending rows mapped, this store follows it: reads and queries see new
    /// commits and pending rows. Otherwise it sees the data committed when it was opened.
    pub fn open_read_only(path: impl AsRef<Path>, options: StoreOptions) -> Result<Self> {
        Self::open_read_only_in(StdFs, path, options)
    }

    /// Builds the search indexes that are missing in the store at `path`, from the stored segments and the heap: a segment
    /// without an index file gets one (for columns flagged in its schema), and a sealed store without `words.idx` gets
    /// one. Use it after committing with [`StoreOptions::indexing`] off, or on a store written before indexes existed. It
    /// takes the writer lock, so the store must not be open for writing elsewhere; it can be run on a sealed store.
    /// Stores that are already open do not notice new index files until they are reopened.
    pub fn build_indexes(path: impl AsRef<Path>, options: StoreOptions) -> Result<IndexReport> {
        Self::build_indexes_in(StdFs, path, options)
    }
}

impl<F: FsBase> Store<F> {
    fn with_me(self) -> Self {
        let _ = self.shared.me.set(Arc::downgrade(&self.shared));
        self
    }

    /// The word store shared by all dataframes.
    pub fn words(&self) -> &Arc<Words> {
        &self.shared.words
    }

    /// The folder.
    pub fn path(&self) -> &Path {
        &self.shared.dir
    }

    /// What opening the store found in its pending buffer: rows recovered from a process that ended without committing,
    /// and whether the pending files were missing.
    pub fn recovery(&self) -> RecoveryReport {
        self.shared.recovery
    }

    /// The most segment files the store keeps open at once (default 64). Each committed segment is read from its own
    /// file; when more segments than this are read, the least recently used file is closed and opened again on its next
    /// read. Files that a read is using at that moment are closed when the read ends, so the count can briefly exceed
    /// the limit by the number of reads in progress.
    pub fn max_open_segments(&self) -> usize {
        self.shared.segment_files.limit()
    }

    /// Changes the most segment files the store keeps open (at least 1; see [`Store::max_open_segments`]). Lowering it
    /// closes the least recently used files at once. Read results do not depend on it, only how often a file is reopened.
    pub fn set_max_open_segments(&self, limit: usize) {
        self.shared.segment_files.set_limit(limit);
    }

    /// Segment files the store has open now.
    pub fn open_segment_files(&self) -> usize {
        self.shared.segment_files.open_files()
    }

    /// Bytes of decoded blocks, and of indexes loaded on demand, that the store holds now for reuse. It can pass
    /// `cache_bytes` and `CacheOptions::store_bytes` by what running reads hold and by one block per reading thread
    /// and segment (a block stored at the moment its segment is emptied).
    pub fn cached_bytes(&self) -> usize {
        self.shared.cache.bytes()
    }

    /// The layout of this folder: what it was created with.
    pub fn layout(&self) -> StoreLayout {
        if self.shared.pack.is_some() { StoreLayout::Packed } else { StoreLayout::Files }
    }

    /// Whether rows can still be added.
    pub fn is_writable(&self) -> bool {
        self.shared.writable.load(Ordering::Acquire)
    }

    /// Bytes the pending rows take: the cells and row heaps of all dataframes and the words added since the last commit
    /// (including those of a commit under way).
    pub fn pending_bytes(&self) -> u64 {
        let s = &self.shared;
        let frames: u64 = s.frames.load().iter().map(|f| f.pending_bytes()).sum();
        let word_bytes = s.committed.load().word_bytes;
        frames + s.words.byte_len().saturating_sub(word_bytes)
    }
}

io_impl! {
impl<F> Store<F>, async trait StoreAsync {
    /// [`Store::create`] through the file system `fs`.
    pub fn create_in(fs: F, path: impl AsRef<Path>, options: StoreOptions) -> Result<Self> {
        let options = options.resolved()?;
        // absolute against the current directory of now, like the `pending_dir`: the store opens files by this path for
        // as long as it lives, and the process may change directory
        let dir = std::path::absolute(path.as_ref())?;
        aw!(fs.create_dir_all(&dir))?;
        let manifest_path = dir.join("manifest");
        let already = || Error::Io(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "a store exists in this folder"));
        if aw!(fs.exists(&manifest_path))? {
            return Err(already());
        }
        let lock = acquire_writer_lock(&dir)?;
        // again under the lock: a create that ran between the check and the lock made a store here (DESIGN.md decision 127)
        if aw!(fs.exists(&manifest_path))? {
            return Err(already());
        }
        // durable before the manifest that names its 8 bytes: a manifest without its heap is a store that cannot open
        let heap = aw!(fs.open(&dir.join("heap.bin"), OpenMode::Create))?;
        aw!(heap.write_all_at(HEAP_MAGIC.to_vec(), 0))?;
        aw!(heap.sync_all())?;
        drop(heap);
        // the pack files of a packed folder, durable before the manifest that names their 8 bytes
        let pack = match options.layout {
            StoreLayout::Files => None,
            StoreLayout::Packed => {
                for name in [SEGMENTS_FILE, INDEXES_FILE] {
                    let file = aw!(fs.open(&dir.join(name), OpenMode::Create))?;
                    aw!(file.write_all_at(PACK_MAGIC.to_vec(), 0))?;
                    aw!(file.sync_all())?;
                }
                let magic = PACK_MAGIC.len() as u64;
                Some(PackMeta { segments_bytes: magic, indexes_bytes: magic, table: Part::NONE })
            }
        };
        let store_id = new_store_id(&dir);
        let mapped = options.mapped();
        let pending_text = if mapped { options.pending_dir_text()? } else { String::new() };
        let mut pending_locks = Vec::new();
        let (epoch, epoch_writer) = if mapped {
            let pdir = pending_dir(&dir, &pending_text);
            if !pending_text.is_empty() {
                match aw!(fs.claim_pending(&pdir, store_id, &dir))? {
                    Claim::Ours(lock) => pending_locks.push(Arc::new(lock)),
                    // a new random id that another store has: practically impossible
                    Claim::Copy => return Err(Error::Locked),
                }
            }
            let (epoch, writer) = Epoch::create(&pdir, store_id, 1, 0, options.chunk_sizes())?;
            if !pending_text.is_empty() {
                epoch.record_owner(&owner_name(&dir)?)?;
            }
            (Some(epoch), Some(writer))
        } else {
            (None, None)
        };
        let manifest = Manifest {
            sealed: false,
            heap_bytes: HEAP_MAGIC.len() as u64,
            heap_words: 0,
            frames: Vec::new(),
            epoch: 1,
            store_id,
            mapped,
            pending_dir: pending_text,
            pack,
        };
        aw!(fs.write_manifest(&dir, &manifest))?;
        let words = Words::new(options.dictionary_bytes);
        let cache = options.store_cache();
        let segment_files = FilePool::new(DEFAULT_MAX_OPEN_SEGMENTS);
        let pack_file = match &pack {
            Some(pack) => Some(aw!(fs.open_pack(&dir, pack, &segment_files))?),
            None => None,
        };
        Ok(Self {
            shared: Arc::new(Shared {
                fs,
                dir,
                options,
                words,
                writable: Arc::new(AtomicBool::new(true)),
                read_only: false,
                writer: Arc::new(Mutex::new(WriterState { frames: Vec::new(), epoch: epoch_writer })),
                commit: Gate::new(),
                backlog: SnapshotOption::empty(),
                committed: Snapshot::new(Committed::from_manifest(&manifest, 0)),
                frames: Snapshot::new(Vec::new()),
                word_table: OnceLock::new(),
                cache,
                pack: pack_file,
                segment_files,
                epochs: Snapshot::new(Epochs { committing: None, live: epoch }),
                reload: Gate::new(),
                recovery: RecoveryReport::default(),
                me: OnceLock::new(),
                lock: SnapshotOption::new(Some(lock)),
                pending_locks: Snapshot::new(pending_locks),
                follows: Arc::new(AtomicBool::new(false)),
            }),
        }
        .with_me())
    }

    /// [`Store::open`] through the file system `fs`.
    pub fn open_in(fs: F, path: impl AsRef<Path>, options: StoreOptions) -> Result<Self> {
        // The file system is kept in the store as it was given (not a clone of it), so that a file system carrying an
        // owner handle of a pool (`PoolFs`) is dropped with the store and not before: its drop ends the pool.
        let mut fs = Some(fs);
        aw!(Self::open_with(&mut fs, path.as_ref(), options, true))
    }

    /// [`Store::open_read_only`] through the file system `fs`.
    pub fn open_read_only_in(fs: F, path: impl AsRef<Path>, options: StoreOptions) -> Result<Self> {
        let mut fs = Some(fs);
        aw!(Self::open_with(&mut fs, path.as_ref(), options, false))
    }

    fn open_with(fs: &mut Option<F>, dir: &Path, options: StoreOptions, writable: bool) -> Result<Self> {
        let options = options.resolved()?;
        // absolute, as in `create_in`
        let dir = &std::path::absolute(dir)?;
        let mut lock = if writable { Some(acquire_writer_lock(dir)?) } else { None };
        // A reader may read a manifest whose pending files the writer deletes right after, because it committed again:
        // it starts over from the new manifest (DESIGN.md decision 128). The writer lock keeps the manifest of a writer.
        let mut tries = 0;
        loop {
            let manifest = aw!(fs.as_ref().expect("the file system").read_manifest(dir))?;
            let epoch = manifest.epoch;
            let opened = aw!(Self::open_from(fs, dir, &options, &mut lock, manifest));
            if let Ok(Some(store)) = opened {
                return Ok(store);
            }
            let outdated = !writable
                && tries < READER_RETRIES
                && aw!(fs.as_ref().expect("the file system").read_manifest(dir))?.epoch != epoch;
            match opened {
                _ if outdated => {}
                Ok(_) => return Err(Error::Corrupt("the pending files of the manifest keep disappearing")),
                Err(e) => return Err(e),
            }
            tries += 1;
        }
    }

    /// Opens the store as `manifest` describes it. A reader gets `None` if the pending files are gone because the
    /// manifest is outdated.
    fn open_from(
        fs: &mut Option<F>,
        dir: &Path,
        options: &StoreOptions,
        lock: &mut Option<FileLock>,
        manifest: Manifest,
    ) -> Result<Option<Self>> {
        let fs_ref = fs;
        let fs = fs_ref.as_ref().expect("the file system");
        let mut manifest = manifest;
        let writable = lock.is_some();
        if writable && manifest.sealed {
            // A seal killed after its manifest, or one whose deletions failed (Windows, while a reader mapped the
            // files), leaves the epoch of its last pending rows: no commit and no writable open comes after a seal to
            // remove it, and a reader still on it would never move on. This open holds the writer lock, so it marks
            // the epoch sealed and removes it. Only from the folder itself: a shared `pending_dir` may hold the files of
            // a copy with the same store id, which only a claim of the directory tells apart.
            if manifest.store_id != 0 && manifest.pending_dir.is_empty() {
                // best effort: what cannot be removed now (a reader maps it) is tried at the next such open
                let _ = remove_other_epochs(dir, manifest.store_id, &[], SEALED);
            }
            return Err(Error::ReadOnly);
        }
        if writable {
            // a packed folder has no file of a segment or an index: the names in its manifest are labels
            let mut known: std::collections::HashSet<String> = std::collections::HashSet::new();
            if manifest.pack.is_none() {
                for segment in manifest.frames.iter().flat_map(|f| &f.segments) {
                    known.insert(index_file_name(&segment.file));
                    known.insert(segment.file.clone());
                }
            }
            for entry in aw!(fs.read_dir(dir))? {
                let name = entry.to_string_lossy().into_owned();
                let stray = (name.ends_with(".seg") || (name.ends_with(".idx") && name != "words.idx")) && !known.contains(&name);
                if name == "manifest.tmp" || name.ends_with(".idx.tmp") || stray {
                    aw!(fs.remove_file(&dir.join(&entry)))?;
                }
            }
        }
        let heap_path = dir.join("heap.bin");
        let limit = if writable { options.dictionary_bytes } else { usize::MAX };
        let words = Words::new(limit);
        aw!(fs.load_heap(&heap_path, manifest.heap_bytes, manifest.heap_words, &words))?;
        // what an interrupted commit appended (the file was just read, so it is there)
        if writable && aw!(fs.stat(&heap_path))?.is_some_and(|stat| stat.len > manifest.heap_bytes) {
            let heap = aw!(fs.open(&heap_path, OpenMode::Write))?;
            aw!(heap.set_len(manifest.heap_bytes))?;
        }
        let word_bytes = words.byte_len();

        let mut recovery = RecoveryReport::default();
        let pdir = pending_dir(dir, &manifest.pending_dir);
        let in_use = manifest.mapped && !manifest.sealed;
        // A copy of a store with a shared pending_dir has the same store id: the pending files are the other store's.
        let mut pending_locks = Vec::new();
        let mut copy = false;
        if writable && in_use && !manifest.pending_dir.is_empty() {
            match aw!(fs.claim_pending(&pdir, manifest.store_id, dir))? {
                Claim::Ours(lock) => pending_locks.push(Arc::new(lock)),
                Claim::Copy => copy = true,
            }
        }
        // A store that only reads takes no lock: it asks the epoch whose it is.
        let shared_dir = in_use && !manifest.pending_dir.is_empty();
        let foreign = !writable && shared_dir && aw!(fs.pending_is_foreign(&pdir, manifest.store_id, manifest.epoch, dir))?;
        let opened = if copy || foreign { OpenedEpochs::default() } else { open_epochs(&pdir, &manifest, options, &words, writable)? };
        if opened.missing && !writable {
            // gone with a tmpfs pending_dir, or deleted by a commit that came after this manifest
            if aw!(fs.read_manifest(dir))?.epoch != manifest.epoch {
                return Ok(None);
            }
        }
        recovery.pending_files_missing = opened.missing || copy;
        if writable && !copy && let Some(live) = opened.epochs.live.as_ref() {
            // Epochs after the live one are leftovers of a commit that never linked them, and are deleted below. With
            // rows in them, the link was lost instead (the header of the epoch came back as it was before the commit).
            recovery.pending_files_missing |= crate::pending::later_epoch_has_rows(&pdir, manifest.store_id, live.number());
        }
        let mut epochs = opened.epochs;
        let mut writer_state = WriterState { frames: Vec::new(), epoch: opened.writer };
        if writable && in_use && !copy && epochs.live.is_none() {
            // the files are gone: the same epoch starts again, empty
            let (epoch, writer) = Epoch::create(&pdir, manifest.store_id, manifest.epoch, manifest.heap_words, options.chunk_sizes())?;
            epochs.live = Some(epoch);
            writer_state.epoch = Some(writer);
        }
        if writable && shared_dir && !copy {
            // also the epochs of a store that was moved here, and those of a writer that recorded none
            let owner = owner_name(dir)?;
            epochs.all().try_for_each(|epoch| epoch.record_owner(&owner))?;
        }
        if copy {
            // the switch commit below gives this store an id of its own
            manifest.store_id = 0;
        }
        let flag = Arc::new(AtomicBool::new(writable));
        let follows = Arc::new(AtomicBool::new(!writable && manifest.mapped && !manifest.sealed));
        let segment_files = FilePool::new(DEFAULT_MAX_OPEN_SEGMENTS);
        let cache = options.store_cache();
        // The pack files are checked and never cut back to their committed lengths, as `heap.bin` is above: a reader
        // may have a part of them mapped (DESIGN.md decision 182).
        let pack = match &manifest.pack {
            Some(pack) => Some(aw!(fs.open_pack(dir, pack, &segment_files))?),
            None => None,
        };

        // The frames get the token when the writers of all their buffers are in it.
        let mut states = Vec::new();
        for (id, meta) in manifest.frames.iter().enumerate() {
            let mut segments = Vec::new();
            let mut start = 0;
            for segment in &meta.segments {
                let home = SegmentHome { pool: &segment_files, cache: &cache, pack: pack.as_ref() };
                segments.push(Arc::new(aw!(fs.open_segment(dir, segment, meta.schema.len(), start, options, home))?));
                start += segment.rows;
            }
            // The buffer frozen by a commit that a crash interrupted comes first: the rows of the live buffer are
            // numbered after its rows. It takes no more rows, so its writer is only asked for what the segment is
            // written from.
            let mut committing = None;
            let mut before = start;
            if epochs.committing.is_some() {
                let (frozen, frozen_writer, lost) =
                    Pending::open_recovering(epochs.committing.as_ref(), id, &meta.schema, &words, options, writable, false)?;
                recovery.pending_files_missing |= lost || frozen.had_unpublished_rows();
                frozen.freeze(frozen_writer.as_ref());
                before += frozen.rows()?;
                recovery.pending_rows += frozen.rows()?;
                committing = Some(Arc::new(frozen));
            }
            let (mut pending, mut frame_writer, lost) =
                Pending::open_recovering(epochs.live.as_ref(), id, &meta.schema, &words, options, writable, true)?;
            recovery.pending_files_missing |= lost || pending.had_unpublished_rows();
            if writable && let Some(live) = epochs.live.as_ref() {
                if pending.first_row().is_some_and(|first| first != before) {
                    // The rows before this buffer are not the ones it was made after: the frozen buffer was lost or came
                    // back from a power loss with fewer rows. Its rows would be shown under the numbers of those: they
                    // are given up too, and the report says so.
                    drop((pending, frame_writer));
                    live.remove_frame_files(id)?;
                    (pending, frame_writer) = Pending::open(Some(live), id, &meta.schema, &words, options)?;
                    recovery.pending_files_missing = true;
                }
                if pending.rows()? == 0 {
                    // a buffer made by this open (or an empty one)
                    pending.set_first_row(before);
                }
            } else if !writable && epochs.committing.is_some() && pending.first_row().is_some_and(|first| first != before) {
                // A store that only reads cannot give the buffer up, and must not show its rows under the numbers of
                // the lost ones. Unless the commit ended meanwhile and its files went: then the manifest is outdated.
                if aw!(fs.read_manifest(dir))?.epoch != manifest.epoch {
                    return Ok(None);
                }
                return Err(Error::Corrupt("the pending rows of a commit under way are fewer than the rows after them say"));
            }
            writer_state.frames.push(frame_writer);
            recovery.pending_rows += pending.rows()?;
            let mut state = FrameState::new(segments, start, meta.next_segment, pending);
            state.committing = committing;
            states.push(state);
        }
        let writer = Arc::new(Mutex::new(writer_state));
        let frames: Vec<Arc<Frame<F>>> = manifest
            .frames
            .iter()
            .zip(states)
            .enumerate()
            .map(|(id, (meta, state))| {
                Arc::new(Frame {
                    id,
                    name: meta.name.clone(),
                    schema: meta.schema.clone(),
                    words: words.clone(),
                    writable: flag.clone(),
                    writer: writer.clone(),
                    state: Snapshot::new(state),
                    shared: OnceLock::new(),
                    follows: follows.clone(),
                    text_match: options.text_match,
                    tokenizer: options.tokenizer.clone(),
                    left: OnceLock::new(),
                })
            })
            .collect();
        let word_table = OnceLock::new();
        if let Some(table) = aw!(fs.open_word_table(dir, &manifest))? {
            let _ = word_table.set(table);
        }
        // a commit that a crash interrupted after its freeze: finished below
        let backlog = match (writable, opened.split, &epochs.live) {
            (true, Some((words, word_bytes)), Some(live)) => Some(Frozen {
                words,
                word_bytes,
                next: live.number(),
                store_id: manifest.store_id,
                mapped: true,
                pending_text: manifest.pending_dir.clone(),
                seal: false,
            }),
            _ => None,
        };
        let shared = Arc::new(Shared {
            fs: fs_ref.take().expect("the file system"),
            dir: dir.to_path_buf(),
            options: options.clone(),
            words,
            writable: flag,
            read_only: !writable,
            writer,
            commit: Gate::new(),
            backlog: SnapshotOption::new(backlog),
            committed: Snapshot::new(Committed::from_manifest(&manifest, word_bytes)),
            frames: Snapshot::new(frames),
            word_table,
            segment_files,
            cache,
            pack,
            epochs: Snapshot::new(epochs.clone()),
            reload: Gate::new(),
            recovery,
            me: OnceLock::new(),
            lock: SnapshotOption::new(lock.take()),
            pending_locks: Snapshot::new(pending_locks),
            follows,
        });
        let _ = shared.me.set(Arc::downgrade(&shared));
        for frame in shared.frames.load().iter() {
            let _ = frame.shared.set(Arc::downgrade(&shared));
        }
        if writable {
            if let Some(live) = &epochs.live {
                // older epochs left by an interrupted commit (and files Windows could not delete before)
                let keep: Vec<u64> = epochs.all().map(|e| e.number()).collect();
                let base = epochs.base().map_or(live.number(), |e| e.number());
                remove_other_epochs(live.dir(), manifest.store_id, &keep, base)?;
            }
            // nobody else has the store yet: the gate is taken because what follows stores what it guards
            let _gate = enter!(shared.commit);
            // a failure leaves the commit for the next one; its rows stay readable meanwhile
            let _ = aw!(shared.flush_backlog());
            // The only commit that changes the pending mode, directory or store id: the options and what the manifest
            // says can differ here and nowhere else, because every later commit writes what the options say.
            if shared.needs_switch()? {
                aw!(shared.commit_gated(CommitKind::Switch))?;
            }
        }
        Ok(Some(Self { shared }))
    }

    /// Adds a dataframe. It is recorded in the manifest at once, so read-only stores see it; its rows are pending until
    /// the next commit. It waits for a commit running on another thread.
    pub fn create_frame(&self, name: &str, schema: Schema) -> Result<Arc<Frame<F>>> {
        let s = &self.shared;
        if s.read_only {
            return Err(Error::ReadOnly);
        }
        let _gate = enter!(s.commit);
        s.commit_intact()?;
        if !self.is_writable() {
            return Err(Error::ReadOnly);
        }
        // a new dataframe has no rows in the commit: that commit is finished first
        aw!(s.flush_backlog())?;
        let frames = s.frames.load();
        let id = frames.len();
        let pending = {
            let mut writer = s.writer.lock().or_poisoned()?;
            if !self.is_writable() {
                return Err(Error::ReadOnly);
            }
            if frames.iter().any(|f| f.name == name) {
                return Err(Error::FrameExists);
            }
            let live = s.epochs.load().live.clone();
            let (pending, frame_writer) = Pending::open(live.as_ref(), id, &schema, &s.words, &s.options)?;
            pending.set_first_row(0);
            writer.frames.truncate(id);
            writer.frames.push(frame_writer);
            pending
        };
        let frame = Arc::new(Frame {
            id,
            name: name.to_owned(),
            schema,
            words: s.words.clone(),
            writable: s.writable.clone(),
            writer: s.writer.clone(),
            state: Snapshot::new(FrameState::new(Vec::new(), 0, 0, pending)),
            shared: OnceLock::new(),
            follows: s.follows.clone(),
            text_match: s.options.text_match,
            tokenizer: s.options.tokenizer.clone(),
            left: OnceLock::new(),
        });
        let _ = frame.shared.set(Arc::downgrade(s));
        let mut all: Vec<Arc<Frame<F>>> = frames.to_vec();
        all.push(frame.clone());
        // Without the token: nobody has the frame yet, so no row reaches its buffer, and the gate keeps commits out.
        // An async future dropped at this await may have replaced the manifest or not, and the frame is not in memory:
        // the gate is poisoned, as for a commit (see `Unfinished`), so that no later manifest drops the frame and
        // gives its id to another one, which readers would show under the first one's name.
        let unfinished = Unfinished(&s.commit);
        let written = aw!(s.fs.write_manifest(&s.dir, &s.manifest_now(&s.committed.load(), &all)));
        std::mem::forget(unfinished);
        if let Err(e) = written {
            s.writer.lock().ignore_poison().frames.truncate(id);
            return Err(e);
        }
        s.frames.store(all);
        Ok(frame)
    }

    /// The dataframe with the given name.
    pub fn frame(&self, name: &str) -> Result<Arc<Frame<F>>> {
        let s = &self.shared;
        aw!(s.refresh())?;
        let find = || s.frames.load().iter().find(|f| f.name == name).cloned();
        if let Some(frame) = find() {
            return Ok(frame);
        }
        if s.follows_writer() {
            // the writer may have created it since this store was opened
            aw!(s.reload())?;
        }
        find().ok_or_else(|| Error::UnknownFrame)
    }

    /// Names of all dataframes. A read-only store that follows a writer reads the manifest again first, and fails if
    /// it cannot (the names it had could miss the writer's new dataframes).
    pub fn frame_names(&self) -> Result<Vec<String>> {
        let s = &self.shared;
        if s.follows_writer() {
            aw!(s.reload())?;
        }
        Ok(s.frames.load().iter().map(|f| f.name.clone()).collect())
    }

    /// Rows not committed yet in all dataframes, including those of a commit under way. Fails as [`Frame::len`] does.
    pub fn pending_rows(&self) -> Result<u64> {
        let mut rows = 0;
        for frame in self.shared.frames.load().iter() {
            rows += aw!(frame.pending_rows())?;
        }
        Ok(rows)
    }

    /// Commits if any dataframe has at least `segment_rows` pending rows. Returns whether it committed.
    pub fn commit_if_full(&self) -> Result<bool> {
        if self.shared.read_only {
            return Err(Error::ReadOnly);
        }
        let rows = self.shared.options.segment_rows as u64;
        let mut full = false;
        for frame in self.shared.frames.load().iter() {
            if aw!(frame.pending_rows())? >= rows {
                full = true;
                break;
            }
        }
        if full {
            aw!(self.commit())?;
        }
        Ok(full)
    }

    /// Commits when it is due (DESIGN.md 14.9): a dataframe has `segment_rows` pending rows, the pending rows take
    /// `commit_policy.max_bytes`, or the oldest pending row is `commit_policy.max_age` old. Returns what triggered the
    /// commit, or `None`; also `None` while a commit runs on another thread (its rows are being committed). Call it
    /// regularly while writing (for example every 1,000 rows, and from a timer when an age limit is set). Called from a
    /// thread of its own, the commit does not hold up `push_row` (DESIGN.md 14.17).
    pub fn commit_if_due(&self) -> Result<Option<CommitTrigger>> {
        let s = &self.shared;
        if s.read_only {
            return Err(Error::ReadOnly);
        }
        // a commit or a seal is running: its rows are being committed
        let Some(_gate) = s.commit.try_enter() else { return Ok(None) };
        if !self.is_writable() {
            return Err(Error::ReadOnly);
        }
        let trigger = aw!(self.due())?;
        if trigger.is_some() {
            aw!(s.commit_gated(CommitKind::Commit))?;
        }
        Ok(trigger)
    }

    fn due(&self) -> Result<Option<CommitTrigger>> {
        let s = &self.shared;
        let policy = &s.options.commit_policy;
        let frames = s.frames.load();
        for frame in frames.iter() {
            if aw!(frame.pending_rows())? >= s.options.segment_rows as u64 {
                return Ok(Some(CommitTrigger::Rows));
            }
        }
        if self.pending_bytes() >= policy.max_bytes {
            return Ok(Some(CommitTrigger::Bytes));
        }
        let Some(max_age) = policy.max_age else { return Ok(None) };
        let Some(oldest) = frames.iter().map(|f| f.first_push_ms()).filter(|&ms| ms > 0).min() else { return Ok(None) };
        Ok((u128::from(now_unix_ms().saturating_sub(oldest)) >= max_age.as_millis()).then_some(CommitTrigger::Age))
    }

    /// Writes everything pending to disk: new words, one segment per dataframe with new rows, then the manifest. Rows
    /// pushed from other threads meanwhile go to the next commit; `push_row` waits only while the pending rows are taken
    /// over, not while they are compressed and written (DESIGN.md 14.17).
    pub fn commit(&self) -> Result<()> {
        aw!(self.shared.commit(CommitKind::Commit))
    }

    /// Commits and closes the store for writing; it can only be opened read-only afterwards (log rotation). While it
    /// runs, `push_row` fails with [`Error::ReadOnly`] instead of waiting; if the seal fails, the store is writable
    /// again and no row is lost. The writer lock is released at once, so [`Store::build_indexes`] can run on the folder.
    pub fn seal(&self) -> Result<()> {
        aw!(self.shared.commit(CommitKind::Seal))
    }

    /// [`Store::build_indexes`] through the file system `fs`.
    pub fn build_indexes_in(fs: F, path: impl AsRef<Path>, options: StoreOptions) -> Result<IndexReport> {
        let dir = path.as_ref();
        let _lock = acquire_writer_lock(dir)?;
        let mut manifest = aw!(fs.read_manifest(dir))?;
        let words = Words::new(usize::MAX);
        aw!(fs.load_heap(&dir.join("heap.bin"), manifest.heap_bytes, manifest.heap_words, &words))?;
        let mut report = IndexReport { segments_indexed: 0, word_table_written: false };
        let segment_files = FilePool::new(1);
        let flags = |c: &Column| c.flags.index_words || c.flags.case_insensitive || c.flags.index_equality;
        if let Some(pack) = manifest.pack {
            // A packed folder: the new indexes and the table are parts appended to `indexes.bin`, and the manifest
            // that names them is the commit point (this holds the writer lock). Nothing to add writes nothing.
            let pack_file = aw!(fs.open_pack(dir, &pack, &segment_files))?;
            let indexes = aw!(fs.open_pack_writer(&dir.join(INDEXES_FILE), pack.indexes_bytes))?;
            let mut next = pack;
            for frame in &mut manifest.frames {
                if !frame.schema.columns().iter().any(flags) {
                    continue;
                }
                for segment in &mut frame.segments {
                    let Some(place) = &mut segment.place else { return Err(Error::Corrupt("manifest pack range")) };
                    if place.index != Part::NONE {
                        continue;
                    }
                    let (offset, len) = (place.segment.offset, place.segment.len);
                    let reader = aw!(SegmentReader::<F>::open_at(&fs, &pack_file, offset, len, frame.schema.len()))?;
                    let bytes = aw!(reader.with_blocks(Prefetch::All, |rows| encode_index(&options, &frame.schema, rows, &words)))?;
                    place.index = aw!(fs.append_part(&indexes, &mut next.indexes_bytes, bytes))?;
                    report.segments_indexed += 1;
                }
            }
            if manifest.sealed && next.table == Part::NONE {
                next.table = aw!(fs.append_part(&indexes, &mut next.indexes_bytes, WordTable::encode(&words)))?;
                report.word_table_written = true;
            }
            if next != pack {
                aw!(indexes.sync_all())?;
                drop(indexes);
                manifest.pack = Some(next);
                aw!(fs.write_manifest(dir, &manifest))?;
            }
            return Ok(report);
        }
        for frame in &manifest.frames {
            if !frame.schema.columns().iter().any(flags) {
                continue;
            }
            for segment in &frame.segments {
                let index_path = dir.join(index_file_name(&segment.file));
                if aw!(fs.exists(&index_path))? {
                    continue;
                }
                let reader = aw!(SegmentReader::<F>::open(&fs, &dir.join(&segment.file), frame.schema.len(), &segment_files))?;
                // every block of the segment goes into the index
                let bytes = aw!(reader.with_blocks(Prefetch::All, |rows| encode_index(&options, &frame.schema, rows, &words)))?;
                aw!(fs.write_file_atomically(&index_path, bytes))?;
                report.segments_indexed += 1;
            }
        }
        let table = dir.join("words.idx");
        if manifest.sealed && !aw!(fs.exists(&table))? {
            aw!(fs.write_file_atomically(&table, WordTable::encode(&words)))?;
            report.word_table_written = true;
        }
        // not quiet: no commit point is behind it, and an index that is not durable is the caller's to know (DESIGN 16.4)
        aw!(fs.sync_dir(dir))?;
        Ok(report)
    }

    /// The ordinal of a word in the shared heap (including the words of pending rows); `Ok(None)` if the store does not
    /// have it. Fails when a read-only store that follows a writer cannot pick up the writer's words, rather than
    /// answer `None` for a word it may have.
    pub fn lookup_word(&self, word: &str) -> Result<Option<u32>> {
        let s = &self.shared;
        aw!(s.refresh_with_words())?;
        // through the chains of the word store, which holds every word of a sealed store too: one hash and a short
        // chain, where the sorted word table needs a binary search that compares texts
        Ok(s.words.lookup(word))
    }

    /// Up to `limit` words that start with `prefix`, in byte order (for suggestions). A sealed store answers from its
    /// memory-mapped word table; otherwise the heap is scanned.
    /// Fails as [`lookup_word`](Self::lookup_word) does.
    pub fn words_with_prefix(&self, prefix: &str, limit: usize) -> Result<Vec<String>> {
        let s = &self.shared;
        aw!(s.refresh_with_words())?;
        let words = &s.words;
        if let Some(table) = s.word_table.get() {
            return Ok(table.prefix(words, prefix, limit));
        }
        let mut found: Vec<String> =
            (0..words.word_count()).filter_map(|o| words.get(o)).filter(|w| w.starts_with(prefix)).map(str::to_owned).collect();
        found.sort();
        found.truncate(limit);
        Ok(found)
    }

    /// Checks every stored checksum (all blocks of the heap, the segment indexes and the word table). Reads every file.
    pub fn verify(&self) -> Result<()> {
        let s = &self.shared;
        // a store that follows a writer first picks up what the writer committed, so that the segments checked are those
        // of the manifest that is read
        aw!(s.refresh())?;
        let manifest = aw!(s.fs.read_manifest(&s.dir))?;
        let heap = aw!(s.fs.read_heap(&s.dir.join("heap.bin"), manifest.heap_bytes))?;
        decode_heap(&heap, manifest.heap_words, |_, _| Ok(()))?;
        drop(heap);
        for frame in s.frames.load().iter() {
            let segments = frame.state.load().segments.clone();
            for segment in segments.iter() {
                aw!(segment.reader.verify())?;
                if let Some(index) = segment.index()? {
                    index.verify()?;
                }
            }
        }
        if let Some(table) = s.word_table.get() {
            table.verify()?;
        }
        Ok(())
    }

    /// Size in bytes of the files of the store (manifest, heap, segments and indexes). The pending buffer is not
    /// counted. The pack files of a packed folder count whole, with what a failed commit left at their end.
    pub fn disk_bytes(&self) -> Result<u64> {
        let s = &self.shared;
        let mut total = 0;
        for entry in aw!(s.fs.read_dir(&s.dir))? {
            let name = entry.to_string_lossy();
            let packed = s.pack.is_some() && (name == SEGMENTS_FILE || name == INDEXES_FILE);
            if name == "manifest" || name == "heap.bin" || name.ends_with(".seg") || name.ends_with(".idx") || packed {
                // a file removed since the listing (a manifest being replaced, an index being rebuilt) takes no space
                total += aw!(s.fs.stat(&s.dir.join(&entry)))?.map_or(0, |stat| stat.len);
            }
        }
        Ok(total)
    }
}
}

impl<F: FsBase> Shared<F> {
    fn is_writable(&self) -> bool {
        self.writable.load(Ordering::Acquire)
    }

    /// The manifest of the committed state with `frames` (used when a dataframe is added between commits).
    fn manifest_now(&self, committed: &Committed, frames: &[Arc<Frame<F>>]) -> Manifest {
        Manifest {
            sealed: committed.sealed,
            heap_bytes: committed.heap_bytes,
            heap_words: committed.heap_words,
            frames: frames
                .iter()
                .map(|frame| {
                    let state = frame.state.load();
                    FrameMeta {
                        name: frame.name.clone(),
                        schema: frame.schema.clone(),
                        segments: state.segments.iter().map(|s| s.meta()).collect(),
                        next_segment: state.next_segment,
                    }
                })
                .collect(),
            epoch: committed.epoch,
            store_id: committed.store_id,
            mapped: committed.mapped,
            pending_dir: committed.pending_dir.clone(),
            pack: committed.pack,
        }
    }

    /// What a segment of this store is opened with.
    fn home(&self) -> SegmentHome<'_, F> {
        SegmentHome { pool: &self.segment_files, cache: &self.cache, pack: self.pack.as_ref() }
    }

    /// With the commit gate held: an error if a commit, a seal or a `create_frame` panicked before (it may have switched
    /// part of the state over), as a poisoned commit lock was.
    fn commit_intact(&self) -> Result<()> {
        if self.commit.panicked() { Err(Error::Corrupt(crate::sync::POISONED)) } else { Ok(()) }
    }

    /// Whether the options ask for another pending mode or directory than the manifest names, or the store has no id
    /// of its own yet (a format 1 store, or a copy). True only between a writable open and its switch commit.
    fn needs_switch(&self) -> Result<bool> {
        let wanted = if self.options.mapped() { self.options.pending_dir_text()? } else { String::new() };
        let committed = self.committed.load();
        Ok(committed.store_id == 0 || committed.mapped != self.options.mapped() || committed.pending_dir != wanted)
    }

    /// Releases (and deletes) the pending locks other than the one of the files in use. Commit gate.
    fn keep_pending_lock(&self, mapped: bool, pending_text: &str, store_id: u128) {
        let keep = (mapped && !pending_text.is_empty()).then(|| PathBuf::from(pending_text));
        let locks = self.pending_locks.load();
        let (kept, released): (Vec<_>, Vec<_>) =
            locks.iter().cloned().partition(|l| keep.as_ref().is_some_and(|dir| *dir == l.dir) && l.store_id == store_id);
        if released.is_empty() {
            return;
        }
        self.pending_locks.store(kept);
        drop(locks);
        for lock in released {
            // Only holders of the commit gate load the list, so this is the last reference. If it ever is not, the
            // lock is released when that one goes and its file stays, as after a deletion that fails.
            if let Ok(lock) = Arc::try_unwrap(lock) {
                lock.lock.remove();
            }
        }
    }

    /// Step 1 of a commit, under the commit gate and the writer token `writer` (DESIGN.md 14.17): the pending buffers
    /// become the committing ones and new, empty buffers in the next epoch take the next rows. With `link`, readers in
    /// other processes follow into the next epoch at once; the files of that epoch must then have the same directory and
    /// store id. It does no file I/O through `fs` (the epoch files are mapped files, written with `std`).
    ///
    /// Returns the frozen commit and the writers that were replaced: those of the buffers that are now frozen, which
    /// `unfreeze` puts back.
    fn freeze(&self, writer: &mut WriterState, target: &PendingTarget, seal: bool, link: bool) -> Result<(Frozen, WriterState)> {
        let (number, old_id) = {
            let committed = self.committed.load();
            (committed.epoch, committed.store_id)
        };
        let store_id = target.store_id;
        // Under the writer token no row is pushed, so every row names a word below this count. A word can still be
        // interned through `Store::words`: one below the count that no push has written into the epoch that ends is
        // written now, so that its files hold exactly the words below the count (the base of the next epoch's
        // ordinals); one interned later belongs to the next epoch. The writer of the words is not taken: a thread
        // that holds one of its own may commit.
        let words = self.words.word_count();
        if let (Some(old), Some(epoch_writer)) = (self.epochs.load().live.as_ref(), writer.epoch.as_mut()) {
            old.sync_words(epoch_writer, &self.words, words)?;
        }
        let word_bytes = self.words.byte_len_of(words);
        let frames = self.frames.load();
        // The numbers that a manifest holds and `Manifest::decode` accepts: a commit that would write one it refuses leaves
        // a folder that no store opens. Refused here, before anything is written.
        let next = number.checked_add(1).filter(|&n| n < u64::MAX).ok_or(Error::Corrupt("epoch numbers are used up"))?;
        if frames.iter().any(|frame| frame.state.load().next_segment >= u32::MAX - 1) {
            return Err(Error::Corrupt("segment numbers are used up"));
        }
        // the rows of each dataframe before its new buffer: under the writer token, none is pushed meanwhile
        let firsts: Vec<u64> = frames
            .iter()
            .map(|frame| {
                let state = frame.state.load();
                let frozen = state.committing.as_ref().map_or(Ok(0), |buffer| buffer.rows())?;
                Ok(state.committed_rows + frozen + state.pending.rows()?)
            })
            .collect::<Result<_>>()?;
        let (live, epoch_writer) = if target.mapped {
            let dir = pending_dir(&self.dir, &target.pending_text);
            let (epoch, epoch_writer) = Epoch::create(&dir, store_id, next, words, self.options.chunk_sizes())?;
            if !target.pending_text.is_empty()
                && let Err(e) = owner_name(&self.dir).and_then(|owner| epoch.record_owner(&owner))
            {
                drop((epoch, epoch_writer));
                remove_epoch(&dir, store_id, next);
                return Err(e);
            }
            (Some(epoch), Some(epoch_writer))
        } else {
            (None, None)
        };
        let opened: Result<Vec<(Pending, Option<FrameWriter>)>> =
            frames.iter().map(|f| Pending::open(live.as_ref(), f.id, &f.schema, &self.words, &self.options)).collect();
        let opened = match opened {
            Ok(opened) => opened,
            Err(e) => {
                if let Some(live) = live {
                    let dir = live.dir().to_path_buf();
                    drop(live);
                    remove_epoch(&dir, store_id, next);
                }
                return Err(e);
            }
        };
        opened.iter().zip(&firsts).for_each(|((pending, _), first)| pending.set_first_row(*first));
        // From here on nothing fails.
        let old = self.epochs.load().live.clone();
        if link {
            let same_files = |o: &Arc<Epoch>| live.as_ref().is_some_and(|l| l.dir() == o.dir()) && store_id == old_id;
            if let Some(old) = old.as_ref().filter(|o| same_files(o)) {
                // after the last row of the old epoch (the writer token is held), before the next one gets rows
                old.set_next(next);
            }
        }
        let mut replaced =
            WriterState { frames: Vec::with_capacity(frames.len()), epoch: std::mem::replace(&mut writer.epoch, epoch_writer) };
        writer.frames.resize_with(frames.len(), || None);
        for ((frame, slot), (pending, frame_writer)) in frames.iter().zip(&mut writer.frames).zip(opened) {
            let state = frame.state.load();
            let frozen_writer = std::mem::replace(slot, frame_writer);
            state.pending.freeze(frozen_writer.as_ref());
            replaced.frames.push(frozen_writer);
            let pending = Arc::new(pending);
            frame.state.store(FrameState { committing: Some(state.pending.clone()), pending, ..(*state).clone() });
        }
        self.epochs.store(Epochs { committing: old, live });
        let frozen = Frozen { words, word_bytes, next, store_id, mapped: target.mapped, pending_text: target.pending_text.clone(), seal };
        Ok((frozen, replaced))
    }

    /// Undoes a freeze whose commit failed, under the commit gate and the writer token `writer`; no row was pushed
    /// since the freeze. The frozen buffers take rows again, with the writers `replaced` that the freeze took out.
    fn unfreeze(&self, writer: &mut WriterState, frozen: &Frozen, replaced: WriterState) {
        for frame in self.frames.load().iter() {
            let state = frame.state.load();
            if let Some(committing) = state.committing.clone() {
                frame.state.store(FrameState { committing: None, pending: committing, ..(*state).clone() });
            }
        }
        let epochs = self.epochs.load();
        let new = epochs.live.clone();
        self.epochs.store(Epochs { committing: None, live: epochs.committing.clone() });
        drop(epochs);
        // the writers of the new buffers go here: their chunks are unmapped before the files are deleted
        *writer = replaced;
        if let Some(new) = new {
            let dir = new.dir().to_path_buf();
            drop(new);
            remove_epoch(&dir, frozen.store_id, frozen.next);
        }
        let committed = self.committed.load();
        self.keep_pending_lock(committed.mapped, &committed.pending_dir, committed.store_id);
    }

    /// Whether this is a read-only store that follows a writer with a mapped pending buffer.
    fn follows_writer(&self) -> bool {
        if !self.read_only {
            return false;
        }
        let committed = self.committed.load();
        committed.mapped && !committed.sealed
    }

    /// Read-only stores: loads the words of pending rows published since the last call (cheap when there are none).
    fn load_pending_words(&self) -> Result<()> {
        if !self.read_only {
            return Ok(());
        }
        let has_new = self.epochs.load().all().any(|e| e.has_new_words());
        if has_new {
            // the writer of the words first, then the epochs: advance and reload switch them while they hold it
            let mut words = self.words.writer()?;
            let epochs = self.epochs.load();
            for epoch in epochs.all() {
                epoch.load_words(&mut words)?;
            }
        }
        Ok(())
    }

    /// With the reload gate held: an error if a reload panicked before, as a poisoned reload lock was.
    fn reload_intact(&self) -> Result<()> {
        if self.reload.panicked() { Err(Error::Corrupt(crate::sync::POISONED)) } else { Ok(()) }
    }
}

io_impl! {
impl<F> Shared<F>, async trait SharedAsync {
    /// A commit or a seal: waits for the commit gate (a commit running on another thread), then runs.
    fn commit(&self, kind: CommitKind) -> Result<()> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        let _gate = enter!(self.commit);
        aw!(self.commit_gated(kind))
    }

    /// Commits (DESIGN.md 7 and 14.17), with the commit gate held: finishes an earlier commit that failed, freezes the
    /// pending rows under the writer token (short, no file I/O through `fs`), then writes them without it.
    ///
    /// A commit that fails after its freeze leaves the frozen rows readable and to the next commit. A seal clears
    /// `writable` in its freeze, so that pushes fail at once instead of waiting for its file I/O, and a seal that
    /// fails is undone: the frozen buffers take rows again and the store is writable again. The switch commit of a
    /// writable open is undone the same way.
    fn commit_gated(&self, kind: CommitKind) -> Result<()> {
        self.commit_intact()?;
        // after the gate: a seal that was running when this call came has succeeded or been undone by now
        if !self.is_writable() {
            return Err(Error::ReadOnly);
        }
        aw!(self.flush_backlog())?;
        if kind == CommitKind::Commit && self.needs_switch()? {
            // only a writable open sees options that differ from the manifest (see `Store::open_from`)
            return Err(Error::Corrupt("the pending settings changed after open"));
        }
        let seal = kind == CommitKind::Seal;
        let target = aw!(self.pending_target(seal))?;
        let (frozen, replaced) = {
            let mut writer = self.writer.lock().or_poisoned()?;
            let (frozen, replaced) = self.freeze(&mut writer, &target, seal, kind == CommitKind::Commit)?;
            if seal {
                self.writable.store(false, Ordering::Release);
            }
            // a commit never gives the frozen buffers back: their writers (and dedup maps) go now
            (frozen, (kind != CommitKind::Commit).then_some(replaced))
        };
        let Err(e) = aw!(self.finish(&frozen)) else { return Ok(()) };
        match replaced {
            // the frozen rows stay readable; the next commit finishes this one first
            None => drop(self.backlog.store(frozen)),
            Some(replaced) => {
                // No push went on since the freeze of a seal (`writable` was clear). After that of a switch commit
                // nobody else has the store. A poisoned token was refused at the freeze, and no push ran since.
                let mut writer = self.writer.lock().ignore_poison();
                self.unfreeze(&mut writer, &frozen, replaced);
                if seal {
                    self.writable.store(true, Ordering::Release);
                }
            }
        }
        Err(e)
    }

    /// Finishes a commit whose rows were frozen before (one that failed, or that a crash interrupted). Commit gate.
    fn flush_backlog(&self) -> Result<()> {
        if let Some(frozen) = self.backlog.load() {
            aw!(self.finish(&frozen))?;
            self.backlog.take();
        }
        Ok(())
    }

    /// Where the next epoch goes, with the lock of its files taken if they are in a shared directory. Commit gate, and
    /// before the writer token: taking that lock can read another store's manifest.
    fn pending_target(&self, seal: bool) -> Result<PendingTarget> {
        let old_id = self.committed.load().store_id;
        let mut store_id = if old_id == 0 { new_store_id(&self.dir) } else { old_id };
        let mapped = !seal && self.options.mapped();
        let pending_text = if mapped { self.options.pending_dir_text()? } else { String::new() };
        if mapped && !pending_text.is_empty() {
            store_id = aw!(self.hold_pending_lock(&pending_dir(&self.dir, &pending_text), store_id))?;
        }
        Ok(PendingTarget { store_id, mapped, pending_text })
    }

    /// Takes the lock of the pending files of `store_id` in the shared directory `dir` (DESIGN.md 14.18). Returns the id
    /// to use: a new one if another store holds `store_id` there. Commit gate.
    fn hold_pending_lock(&self, dir: &Path, store_id: u128) -> Result<u128> {
        let locks = self.pending_locks.load();
        if locks.iter().any(|l| l.dir == dir && l.store_id == store_id) {
            return Ok(store_id);
        }
        let mut id = store_id;
        for _ in 0..3 {
            match aw!(self.fs.claim_pending(dir, id, &self.dir))? {
                Claim::Ours(lock) => {
                    let mut held: Vec<Arc<PendingLock>> = locks.to_vec();
                    held.push(Arc::new(lock));
                    self.pending_locks.store(held);
                    return Ok(id);
                }
                Claim::Copy => id = new_store_id(&self.dir),
            }
        }
        Err(Error::Locked)
    }

    /// Step 2 of a commit, under the commit gate and without the writer token: the new words and one segment per
    /// dataframe from the committing buffers, then the manifest, then the switch-over. Everything that can fail comes
    /// before the manifest, so a failure changes nothing in memory and the commit can be finished later (DESIGN.md
    /// decision 126). No lock is held while a file is read or written.
    ///
    /// It has to run to its end once it has begun: see [`Unfinished`].
    fn finish(&self, frozen: &Frozen) -> Result<()> {
        let unfinished = Unfinished(&self.commit);
        let result = aw!(self.finish_steps(frozen));
        // it returned: whatever it says, it left nothing half-done
        std::mem::forget(unfinished);
        result
    }

    /// The steps of [`Shared::finish`].
    fn finish_steps(&self, frozen: &Frozen) -> Result<()> {
        let committed = self.committed.load();
        let (heap_bytes, heap_words, old_id) = (committed.heap_bytes, committed.heap_words, committed.store_id);
        let o = &self.options;
        let new_words: Vec<&str> =
            (heap_words..frozen.words).map(|i| self.words.get(i).ok_or_else(|| Error::Corrupt("missing word"))).collect::<Result<_>>()?;
        let blocks = encode_heap_blocks(&new_words, o.heap_block_bytes, o.zstd_level)?;
        drop(new_words);
        let heap_len = aw!(self.fs.append_heap(&self.dir.join("heap.bin"), heap_bytes, blocks))?;

        let frames = self.frames.load();
        // the states do not change until the switch-over below: only the holder of the commit gate stores them
        let states: Vec<Arc<FrameState<F>>> = frames.iter().map(|frame| frame.state.load()).collect();
        let mut new_segments: Vec<Option<Segment<F>>> = frames.iter().map(|_| None).collect();
        let written = aw!(self.write_commit(frozen, heap_len, &committed, &frames, &states, &mut new_segments));
        let (manifest, table) = match written {
            Ok(written) => written,
            Err(e) => {
                // The segments that were written before the step that failed. In a packed folder there is no file to
                // remove: what was written lies above the committed lengths, and the next commit writes over it.
                for segment in new_segments.into_iter().flatten() {
                    let file = segment.file.clone();
                    drop(segment);
                    if committed.pack.is_none() {
                        aw!(self.remove_segment_files(&file));
                    }
                }
                return Err(e);
            }
        };

        // The manifest is replaced: the commit happened. Now switch the in-memory state over (nothing fails here).
        for ((frame, state), new) in frames.iter().zip(&states).zip(new_segments) {
            let mut next = FrameState { committing: None, ..(**state).clone() };
            if let Some(segment) = new {
                let mut segments: Vec<Arc<Segment<F>>> = state.segments.iter().cloned().collect();
                next.committed_rows += segment.rows;
                segments.push(Arc::new(segment));
                next.segments = Arc::new(segments);
                next.next_segment += 1;
            }
            frame.state.store(next);
        }
        drop(states);
        self.committed.store(Committed::from_manifest(&manifest, frozen.word_bytes));
        let (old, live) = {
            let epochs = self.epochs.load();
            self.epochs.store(Epochs { committing: None, live: epochs.live.clone() });
            (epochs.committing.clone(), epochs.live.clone())
        };
        if let Some(table) = table {
            // a seal comes once, so the table is not set yet
            let _ = self.word_table.set(table);
        }
        if frozen.seal {
            // already clear after the freeze of a seal; a seal that a crash interrupted is finished as a backlog
            self.writable.store(false, Ordering::Release);
            // nothing is written any more: free the folder (for build_indexes) without waiting for the drop
            drop(self.lock.take());
        }
        // Readers still on the old epoch move on at their next query; then its files go (later on Windows if a reader
        // still maps them: retried at the next commit and open).
        if let Some(old) = old {
            old.set_superseded_by(if frozen.seal { SEALED } else { frozen.next });
            let dir = old.dir().to_path_buf();
            drop(old);
            // The live epoch is kept whenever it has the id of the old one, whatever its directory is called: a
            // `pending_dir` can name the directory of the old epoch another way (`<folder>/sub/..`, a link), and two
            // paths that differ do not say that two directories do. In a directory that is another one, no epoch has
            // that number.
            let keep: Vec<u64> = live.iter().filter(|_| frozen.store_id == old_id).map(|e| e.number()).collect();
            let _ = remove_other_epochs(&dir, old_id, &keep, frozen.next);
        }
        if let Some(live) = &live {
            let _ = remove_other_epochs(live.dir(), frozen.store_id, &[frozen.next], frozen.next);
        }
        self.keep_pending_lock(frozen.mapped, &frozen.pending_text, frozen.store_id);
        Ok(())
    }

    /// What a commit writes after the heap: one segment (and its index) per dataframe with committing rows, put into
    /// `new_segments` as they are made, the word table of a seal, and last the manifest, which is the commit point.
    /// When it fails, the caller removes the files of `new_segments`. `states` are the states of `frames`, `committed`
    /// what the manifest says now.
    fn write_commit(
        &self,
        frozen: &Frozen,
        heap_len: u64,
        committed: &Committed,
        frames: &[Arc<Frame<F>>],
        states: &[Arc<FrameState<F>>],
        new_segments: &mut [Option<Segment<F>>],
    ) -> Result<(Manifest, Option<WordTable>)> {
        let (pack, table) = match &committed.pack {
            Some(pack) => {
                let (pack, table) = aw!(self.write_parts(frozen, pack, frames, states, new_segments))?;
                (Some(pack), table)
            }
            None => (None, aw!(self.write_files(frozen, frames, states, new_segments))?),
        };
        let manifest = Manifest {
            sealed: frozen.seal || committed.sealed,
            heap_bytes: heap_len,
            heap_words: frozen.words,
            frames: frames
                .iter()
                .zip(states)
                .zip(new_segments.iter())
                .map(|((frame, state), new)| {
                    let mut segments: Vec<SegmentMeta> = state.segments.iter().map(|s| s.meta()).collect();
                    segments.extend(new.as_ref().map(Segment::meta));
                    FrameMeta {
                        name: frame.name.clone(),
                        schema: frame.schema.clone(),
                        segments,
                        next_segment: state.next_segment + u32::from(new.is_some()),
                    }
                })
                .collect(),
            epoch: frozen.next,
            store_id: frozen.store_id,
            mapped: frozen.mapped,
            pending_dir: frozen.pending_text.clone(),
            pack,
        };
        aw!(self.fs.write_manifest(&self.dir, &manifest))?;
        Ok((manifest, table))
    }

    /// The segments, indexes and word table of a commit in a folder of separate files ([`StoreLayout::Files`]).
    fn write_files(
        &self,
        frozen: &Frozen,
        frames: &[Arc<Frame<F>>],
        states: &[Arc<FrameState<F>>],
        new_segments: &mut [Option<Segment<F>>],
    ) -> Result<Option<WordTable>> {
        for (i, (frame, state)) in frames.iter().zip(states).enumerate() {
            let Some(committing) = &state.committing else { continue };
            let rows = committing.rows()?;
            if rows == 0 {
                continue;
            }
            let meta = SegmentMeta { file: segment_name(frame.id, state.next_segment), rows, place: None };
            let made = aw!(self.write_segment(frame, committing, &meta, state.committed_rows));
            if made.is_err() {
                aw!(self.remove_segment_files(&meta.file));
            }
            new_segments[i] = Some(made?);
        }
        if !frozen.seal {
            return Ok(None);
        }
        let path = self.dir.join("words.idx");
        aw!(self.fs.write_file_atomically(&path, WordTable::encode(&self.words)))?;
        Ok(Some(WordTable::open(&path)?))
    }

    /// The segments, indexes and word table of a commit in a packed folder: parts written to the two pack files from
    /// their committed lengths `pack` on, synced, and read back before the manifest names them. Returns the lengths
    /// the manifest is to name. A committed part is never written again: `pack` is what the holder of the commit gate
    /// has, and the writing only moves up from it. When this fails, what it wrote stays above the committed lengths,
    /// where nothing reads it and the next commit writes over it.
    fn write_parts(
        &self,
        frozen: &Frozen,
        pack: &PackMeta,
        frames: &[Arc<Frame<F>>],
        states: &[Arc<FrameState<F>>],
        new_segments: &mut [Option<Segment<F>>],
    ) -> Result<(PackMeta, Option<WordTable>)> {
        let indexes_path = self.dir.join(INDEXES_FILE);
        let segments = aw!(self.fs.open_pack_writer(&self.dir.join(SEGMENTS_FILE), pack.segments_bytes))?;
        let indexes = aw!(self.fs.open_pack_writer(&indexes_path, pack.indexes_bytes))?;
        let mut next = *pack;
        let mut written: Vec<(usize, SegmentMeta)> = Vec::new();
        for (i, (frame, state)) in frames.iter().zip(states).enumerate() {
            let Some(committing) = &state.committing else { continue };
            let rows = committing.rows()?;
            if rows == 0 {
                continue;
            }
            // one segment and its index in memory at a time, as with files
            let segment = committing.encode_rows(&self.options)?;
            let segment = aw!(self.fs.append_part(&segments, &mut next.segments_bytes, segment))?;
            let index = match committing.encode_index(&frame.schema, &self.words, &self.options)? {
                Some(index) => aw!(self.fs.append_part(&indexes, &mut next.indexes_bytes, index))?,
                None => Part::NONE,
            };
            written.push((i, SegmentMeta { file: segment_name(frame.id, state.next_segment), rows, place: Some(PackPlace { segment, index }) }));
        }
        if frozen.seal {
            next.table = aw!(self.fs.append_part(&indexes, &mut next.indexes_bytes, WordTable::encode(&self.words)))?;
        }
        // durable before the manifest names them
        aw!(segments.sync_all())?;
        aw!(indexes.sync_all())?;
        drop((segments, indexes));
        for (i, meta) in &written {
            let (columns, start) = (frames[*i].schema.len(), states[*i].committed_rows);
            new_segments[*i] = Some(aw!(self.fs.open_segment(&self.dir, meta, columns, start, &self.options, self.home()))?);
        }
        let table = match frozen.seal {
            true => Some(WordTable::open_range(&indexes_path, next.table.offset, next.table.len)?),
            false => None,
        };
        Ok((next, table))
    }

    /// Encodes the rows of `committing` as the segment `meta` of `frame`, writes its files and opens it; `start` is the
    /// number of its first row.
    fn write_segment(&self, frame: &Frame<F>, committing: &Pending, meta: &SegmentMeta, start: u64) -> Result<Segment<F>> {
        // Not `write_new_file`: a commit that failed may have left this file (a write that failed half way, or a
        // removal that failed), and its retry, under the same name, would fail with `AlreadyExists` until a reopen.
        // No manifest names the file yet, so nobody reads it.
        let segment = committing.encode_rows(&self.options)?;
        aw!(self.fs.write_whole_file(&self.dir.join(&meta.file), segment))?;
        if let Some(index) = committing.encode_index(&frame.schema, &self.words, &self.options)? {
            aw!(self.fs.write_file_atomically(&self.dir.join(index_file_name(&meta.file)), index))?;
        }
        aw!(self.fs.open_segment(&self.dir, meta, frame.schema.len(), start, &self.options, self.home()))
    }

    /// Removes what a commit that failed wrote of the segment `file` and its index. A failure is not reported: the
    /// commit already returns its own error, files that were never written are the usual case, the retry of the
    /// commit writes over what stays (`write_segment`), and the next open for writing removes it
    /// (`Store::open_from`).
    fn remove_segment_files(&self, file: &str) {
        let _ = aw!(self.fs.remove_file(&self.dir.join(file)));
        let _ = aw!(self.fs.remove_file(&self.dir.join(index_file_name(file))));
    }

    /// Read-only stores: picks up a commit of the writer, and follows it into the next epoch when it starts one
    /// (DESIGN.md 14.7 and 14.17). Costs a few atomic loads when nothing changed.
    fn refresh(&self) -> Result<()> {
        // Until there is no news: a commit of the writer that ends while this reloads leaves the store on an epoch that
        // is over again, without the rows pushed since its freeze. A writer that commits faster than this can follow
        // is given up after the tries (the answer is then one of a moment ago, not an error).
        for _ in 0..=READER_RETRIES {
            if !self.follows_writer() {
                return Ok(());
            }
            let epochs = self.epochs.load();
            let (reload, again) = match epochs.base() {
                Some(base) => (base.superseded_by() != 0, true),
                None => {
                    // The pending files were missing: a writer that reopens the store creates them again, and a commit names
                    // new ones (the manifest is read only in this state). Looked at once: if they stay missing, the
                    // next call looks again.
                    let committed = self.committed.load();
                    let (dir, id, number) = (pending_dir(&self.dir, &committed.pending_dir), committed.store_id, committed.epoch);
                    // files that are there and another store's (this folder is a copy) are not news either
                    let there = crate::pending::epoch_exists(&dir, id, number)
                        && !(!committed.pending_dir.is_empty() && aw!(self.fs.pending_is_foreign(&dir, id, number, &self.dir))?);
                    (there || aw!(self.fs.read_manifest(&self.dir))?.epoch != number, false)
                }
            };
            if reload {
                aw!(self.reload())?;
            }
            let epochs = self.epochs.load();
            let starts_next = epochs.committing.is_none() && epochs.live.as_ref().is_some_and(|e| e.next() != 0 && e.superseded_by() == 0);
            if starts_next {
                aw!(self.advance())?;
            }
            if !(again && reload || starts_next) {
                return Ok(());
            }
            // A round that changed nothing has no more to find: an epoch whose `next` is set and whose next epoch is not
            // there (a copy of a folder taken during a commit, files lost with the power) stays as it is.
            let now = self.epochs.load();
            let same = |a: &Option<Arc<Epoch>>, b: &Option<Arc<Epoch>>| match (a, b) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            };
            if !reload && same(&epochs.committing, &now.committing) && same(&epochs.live, &now.live) {
                return Ok(());
            }
        }
        Ok(())
    }

    /// [`Shared::refresh`], then the words of the pending rows. A words file that went away between the two (the writer
    /// committed and deleted the epoch) is not a failure: the next round finds the commit, as `Frame::view` does.
    fn refresh_with_words(&self) -> Result<()> {
        let mut tries = 0;
        loop {
            aw!(self.refresh())?;
            match self.load_pending_words() {
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound && tries < READER_RETRIES => {
                    tries += 1;
                    std::thread::yield_now();
                }
                loaded => return loaded,
            }
        }
    }

    /// Read-only stores: the writer froze the current epoch for a commit; its buffers become the committing ones and the
    /// next epoch's take the new rows.
    fn advance(&self) -> Result<()> {
        let _reload = enter!(self.reload);
        self.reload_intact()?;
        let epochs = self.epochs.load();
        let Some(current) = epochs.live.clone() else { return Ok(()) };
        let number = current.next();
        if epochs.committing.is_some() || number == 0 {
            return Ok(()); // another thread did it
        }
        if current.superseded_by() != 0 {
            return aw!(self.reload_gated());
        }
        let store_id = self.committed.load().store_id;
        // A file of the two epochs that is gone once the commit is over (the writer marks the epoch superseded, then
        // deletes its files and those of the next one if it committed again): not a failure, the manifest has the news.
        let over = |e: &Error| matches!(e, Error::Io(io) if io.kind() == std::io::ErrorKind::NotFound) && current.superseded_by() != 0;
        // The frozen epoch gets no more words: all of them, then the next epoch's words come after them.
        let loaded = self.words.writer().and_then(|mut words| current.load_words(&mut words).map(|()| words.word_count()));
        let base_words = match loaded {
            Ok(count) => count,
            Err(e) if over(&e) => return aw!(self.reload_gated()),
            Err(e) => return Err(e),
        };
        let Some((next, _)) = Epoch::open(current.dir(), store_id, number, base_words, self.options.chunk_sizes(), false)? else {
            // the commit is over and the writer deleted it already
            return aw!(self.reload_gated());
        };
        let frames = self.frames.load();
        let opened: Result<Vec<Arc<Pending>>> = frames
            .iter()
            .map(|f| Pending::open_read_only(Some(&next), f.id, &f.schema, &self.words, &self.options).map(Arc::new))
            .collect();
        let pending = match opened {
            Ok(pending) => pending,
            Err(e) if over(&e) => return aw!(self.reload_gated()),
            Err(e) => return Err(e),
        };
        if current.superseded_by() != 0 {
            // The commit ended while the buffers were opened: the writer may have deleted the next epoch already (it
            // committed again), and a buffer whose files are gone opens as an empty one, not as an error.
            return aw!(self.reload_gated());
        }
        for (frame, next) in frames.iter().zip(&pending) {
            // The rows of the next epoch are numbered after those of the frozen one, which are final now. Fewer of
            // them than the next buffer was made after: lost with the power, and its rows would show under their numbers.
            let state = frame.state.load();
            let (Buffer::Mapped(_), Some(first)) = (&state.pending.buffer, next.first_row()) else { continue };
            let frozen = match state.pending.rows() {
                Ok(rows) => rows,
                // the commit ended meanwhile and the files of the frozen epoch went
                Err(e) if over(&e) => return aw!(self.reload_gated()),
                Err(e) => return Err(e),
            };
            if first != state.committed_rows + frozen {
                if current.superseded_by() != 0 {
                    return aw!(self.reload_gated());
                }
                return Err(Error::Corrupt("the pending rows of a commit under way are fewer than the rows after them say"));
            }
        }
        {
            // the epochs before the buffers, under the writer of the words: their words load before any of their rows
            // show (load_pending_words takes the same writer before it reads the epochs)
            let _words = self.words.writer()?;
            self.epochs.store(Epochs { committing: Some(current), live: Some(next) });
        }
        for (frame, pending) in frames.iter().zip(pending) {
            let state = frame.state.load();
            frame.state.store(FrameState { committing: Some(state.pending.clone()), pending, ..(*state).clone() });
        }
        Ok(())
    }

    /// Read-only stores: re-reads the manifest and takes over what changed: new words, new segments, new dataframes and
    /// the pending buffers of a new epoch.
    fn reload(&self) -> Result<()> {
        let _reload = enter!(self.reload);
        self.reload_intact()?;
        aw!(self.reload_gated())
    }

    /// [`Shared::reload`] with the reload gate held.
    fn reload_gated(&self) -> Result<()> {
        let mut tries = 0;
        loop {
            let manifest = aw!(self.fs.read_manifest(&self.dir))?;
            let reloaded = aw!(self.reload_from(&manifest));
            if let Ok(true) = reloaded {
                return Ok(());
            }
            // the writer committed again and deleted what this manifest names: start over (DESIGN.md decision 128)
            let newer = aw!(self.fs.read_manifest(&self.dir))?;
            // a seal ends the epoch too, whatever number its manifest has
            let outdated = tries < READER_RETRIES && (newer.epoch != manifest.epoch || newer.sealed != manifest.sealed);
            match reloaded {
                _ if outdated => {}
                Ok(_) => return Err(Error::Corrupt("the pending files of the manifest keep disappearing")),
                Err(e) => return Err(e),
            }
            tries += 1;
        }
    }

    /// Takes over `manifest`, with the reload gate held. Everything that can fail happens before anything changes;
    /// `Ok(false)` if the pending files it names are gone and it is outdated.
    fn reload_from(&self, manifest: &Manifest) -> Result<bool> {
        enum Plan {
            /// The manifest names the epoch this store is on.
            Same,
            /// The commit this store followed is over: the epoch it followed into is the manifest's.
            Reuse,
            /// Another epoch (or none).
            Fresh(Option<Arc<Epoch>>),
        }
        // a folder keeps its layout: a manifest of the other one is not of this store
        if manifest.pack.is_some() != self.pack.is_some() {
            return Err(Error::Corrupt("the manifest changed the layout of the folder"));
        }
        let epochs = self.epochs.load();
        let named = |e: &Arc<Epoch>| e.number() == manifest.epoch && e.superseded_by() == 0;
        let plan = if epochs.base().is_some_and(named) {
            Plan::Same
        } else if epochs.committing.is_some() && epochs.live.as_ref().is_some_and(named) {
            Plan::Reuse
        } else if manifest.mapped && !manifest.sealed {
            let pdir = pending_dir(&self.dir, &manifest.pending_dir);
            let sizes = self.options.chunk_sizes();
            let foreign = !manifest.pending_dir.is_empty()
                && aw!(self.fs.pending_is_foreign(&pdir, manifest.store_id, manifest.epoch, &self.dir))?;
            // the files of the store this folder is a copy of are not opened
            let opened = if foreign { None } else { Epoch::open(&pdir, manifest.store_id, manifest.epoch, manifest.heap_words, sizes, false)? };
            match opened {
                None if foreign => Plan::Fresh(None),
                Some((epoch, _)) => Plan::Fresh(Some(epoch)),
                None => {
                    if aw!(self.fs.read_manifest(&self.dir))?.epoch != manifest.epoch {
                        return Ok(false);
                    }
                    Plan::Fresh(None)
                }
            }
        } else {
            Plan::Fresh(None)
        };
        let (committing_epoch, live_epoch) = match &plan {
            Plan::Same => (epochs.committing.clone(), epochs.live.clone()),
            Plan::Reuse => (None, epochs.live.clone()),
            Plan::Fresh(epoch) => (None, epoch.clone()),
        };

        // What changes per dataframe: new segments; the committing buffer (outer None: unchanged); the pending buffer.
        type Update<F> = (Option<(Arc<Vec<Arc<Segment<F>>>>, u64)>, Option<Option<Arc<Pending>>>, Option<Arc<Pending>>);
        let known = self.frames.load();
        // Dataframes are only ever added, and matched by id: a manifest that lost one, or has another at an id, is not
        // a later state of what this store shows (a writer that wrote it would show rows of one under the other).
        if manifest.frames.len() < known.len() {
            return Err(Error::Corrupt("the manifest lost dataframes"));
        }
        if known.iter().zip(&manifest.frames).any(|(frame, meta)| frame.name != meta.name || frame.schema != meta.schema) {
            return Err(Error::Corrupt("the manifest has another dataframe at an id"));
        }
        let mut updates: Vec<Update<F>> = Vec::new();
        for (id, meta) in manifest.frames.iter().enumerate() {
            let (segments, committed_rows, memory) = match known.get(id) {
                Some(frame) => {
                    let state = frame.state.load();
                    (state.segments.clone(), state.committed_rows, matches!(state.pending.buffer, Buffer::Memory(_)))
                }
                None => (Arc::new(Vec::new()), 0, true),
            };
            if meta.segments.len() < segments.len() {
                return Err(Error::Corrupt("the manifest lost segments"));
            }
            let new_segments = if meta.segments.len() > segments.len() {
                let mut all: Vec<Arc<Segment<F>>> = segments.iter().cloned().collect();
                let mut start = committed_rows;
                for segment in &meta.segments[segments.len()..] {
                    let columns = meta.schema.len();
                    let opened = aw!(self.fs.open_segment(&self.dir, segment, columns, start, &self.options, self.home()))?;
                    all.push(Arc::new(opened));
                    start += segment.rows;
                }
                Some((Arc::new(all), start))
            } else {
                None
            };
            let is_new = id >= known.len();
            // a new epoch, a new dataframe, or one whose pending files did not exist yet when it was opened
            let reopen = matches!(plan, Plan::Fresh(_)) || is_new || (live_epoch.is_some() && memory);
            let open =
                |epoch: Option<&Arc<Epoch>>| Pending::open_read_only(epoch, id, &meta.schema, &self.words, &self.options).map(Arc::new);
            let pending = if reopen { Some(open(live_epoch.as_ref())?) } else { None };
            let committing = match &plan {
                Plan::Same if reopen => Some(committing_epoch.as_ref().map(|e| open(Some(e))).transpose()?),
                Plan::Same => None,
                Plan::Reuse | Plan::Fresh(_) => Some(None),
            };
            updates.push((new_segments, committing, pending));
        }
        if let Plan::Fresh(Some(epoch)) = &plan
            && epoch.superseded_by() != 0
        {
            // The writer committed again while the buffers of the manifest's epoch were opened, and may have deleted
            // its files: a buffer whose files are gone opens as an empty one, not as an error. The manifest is outdated.
            return Ok(false);
        }
        // The committed words this store does not have yet, read before the writer of the words is taken (no lock is
        // held across file I/O). Only this thread adds heap words (it holds the reload gate), and a thread that loads
        // pending words meanwhile makes the store hold more than `have`: those are skipped below.
        let have = self.words.word_count();
        let heap: Option<Vec<Box<str>>> = match &plan {
            Plan::Fresh(_) if have < manifest.heap_words => {
                // Only what the heap gained since the manifest this store has: its length there is the end of a record
                // and its word count the ordinal of the next (`have` is at least that count). Reading the whole
                // file would cost every such reload the vocabulary of the folder.
                let (from, first) = {
                    let known = self.committed.load();
                    (known.heap_bytes, known.heap_words)
                };
                if manifest.heap_bytes < from || manifest.heap_words < first {
                    return Err(Error::Corrupt("the manifest lost heap words"));
                }
                let bytes = aw!(self.fs.read_heap_tail(&self.dir.join("heap.bin"), from, manifest.heap_bytes))?;
                let mut tail = Vec::new();
                decode_heap_records(&bytes, first, manifest.heap_words, |ordinal, word| {
                    if ordinal >= have {
                        tail.push(word.into());
                    }
                    Ok(())
                })?;
                Some(tail)
            }
            _ => None,
        };
        let table = match self.word_table.get() {
            None => aw!(self.fs.open_word_table(&self.dir, manifest))?,
            Some(_) => None,
        };

        // The words committed since they were loaded, and the switch of the epochs, under the writer of the words (see
        // load_pending_words), before the dataframes show rows of the new epochs.
        let word_bytes = {
            let mut words = self.words.writer()?;
            let mut word_bytes = self.committed.load().word_bytes;
            if let Plan::Fresh(_) = plan {
                if let Some(heap) = &heap {
                    for ordinal in words.word_count()..manifest.heap_words {
                        let word = heap.get((ordinal - have) as usize).ok_or_else(|| Error::Corrupt("missing word"))?;
                        if words.intern(word)? != ordinal {
                            return Err(Error::Corrupt("heap word ordinal"));
                        }
                        words.publish();
                    }
                } else if words.word_count() > manifest.heap_words {
                    return Err(Error::Corrupt("the word store has more words than the heap"));
                }
            }
            if !matches!(plan, Plan::Same) {
                // the heap words: those of the manifest, loaded either from the heap or from the epoch that was committed
                word_bytes = self.words.byte_len_of(manifest.heap_words);
            }
            self.epochs.store(Epochs { committing: committing_epoch, live: live_epoch });
            word_bytes
        };
        let mut frames: Vec<Arc<Frame<F>>> = known.to_vec();
        for (id, (meta, (segments, committing, pending))) in manifest.frames.iter().zip(updates).enumerate() {
            let existing = frames.get(id);
            let mut state = match existing {
                Some(frame) => (*frame.state.load()).clone(),
                None => FrameState::new(Vec::new(), 0, 0, Pending::memory(&meta.schema, &self.words, &self.options)),
            };
            if let Some((segments, rows)) = segments {
                state.segments = segments;
                state.committed_rows = rows;
            }
            state.next_segment = meta.next_segment;
            if let Some(committing) = committing {
                state.committing = committing;
            }
            if let Some(pending) = pending {
                state.pending = pending;
            }
            if let Some(frame) = existing {
                frame.state.store(state);
                continue;
            }
            let frame = Arc::new(Frame {
                id,
                name: meta.name.clone(),
                schema: meta.schema.clone(),
                words: self.words.clone(),
                writable: self.writable.clone(),
                writer: self.writer.clone(),
                state: Snapshot::new(state),
                shared: OnceLock::new(),
                follows: self.follows.clone(),
                text_match: self.options.text_match,
                tokenizer: self.options.tokenizer.clone(),
                left: OnceLock::new(),
            });
            if let Some(me) = self.me.get() {
                let _ = frame.shared.set(me.clone());
            }
            frames.push(frame);
        }
        if frames.len() > known.len() {
            self.frames.store(frames);
        }
        if let Some(table) = table {
            // only reloads set it in a read-only store, and they hold the gate
            let _ = self.word_table.set(table);
        }
        self.committed.store(Committed::from_manifest(manifest, word_bytes));
        // last: a read that sees `false` skips the store, so it must find everything above stored (see `Frame::view`)
        self.follows.store(self.read_only && manifest.mapped && !manifest.sealed, Ordering::Release);
        Ok(true)
    }
}
}

/// The bytes of the index file of a segment, built from its rows in `src`. It does no I/O.
fn encode_index(options: &StoreOptions, schema: &Schema, src: &impl RowSource, words: &Words) -> Result<Vec<u8>> {
    let bytes = build_index(src, schema, words)?;
    if options.compress_indexes { compress_index(&bytes, options.zstd_level) } else { Ok(bytes) }
}

/// What [`Store::build_indexes`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexReport {
    /// Segments that got a new index file.
    pub segments_indexed: usize,
    /// Whether `words.idx` was written.
    pub word_table_written: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BlockingExecutor;
    use crate::dataframe::decode_value;
    use crate::fs::tests::TestPool;
    use crate::fs::{AsyncFileSystem, PoolFile, PoolFs};
    use crate::gate::tests::block_on;

    fn read_manifest(dir: &Path) -> Result<Manifest> {
        StdFs.read_manifest(dir)
    }

    fn options() -> StoreOptions {
        StoreOptions {
            zstd_level: 3,
            block_rows: 16,
            row_heap_block_bytes: 256,
            heap_block_bytes: 512,
            // small chunk files, so the tests cross many chunks
            pending_chunk_min_bytes: 4096,
            pending_chunk_max_bytes: 16384,
            ..StoreOptions::default()
        }
    }

    fn schema() -> Schema {
        Schema::new(vec![
            Column::new("id", ColumnType::U64),
            Column::new("msg", ColumnType::String),
            Column::new("data", ColumnType::String).json_escapes(),
            Column::new("blob", ColumnType::Blob),
            Column::new("score", ColumnType::F64),
        ])
        .unwrap()
    }

    fn push(frame: &impl Probe, id: u64) -> u64 {
        let msg = format!("request {} from host-{} finished with status {}", id % 13, id % 5, 200 + id % 3);
        let data = format!(r#"{{"id":{id},"text":"line one\nline {}","tags":["a","b"]}}"#, id % 9);
        let score = if id.is_multiple_of(4) { Value::Null } else { Value::F64(id as f64 * 0.5) };
        frame.push_values(&[Value::U64(id), Value::Str(&msg), Value::Str(&data), Value::Blob(&[id as u8; 4]), score]).unwrap()
    }

    fn all_rows(frame: &impl Probe) -> Vec<Vec<OwnedValue>> {
        frame.all_rows()
    }

    // ---- one scenario, both stores --------------------------------------------------------------------------------------

    /// What the helpers of these tests need of a dataframe, whichever store it belongs to: the dataframe of an
    /// [`AsyncStore`] answers by running its futures to their end on the calling thread.
    trait Probe {
        fn push_values(&self, row: &[Value<'_>]) -> Result<u64>;
        fn row_count(&self) -> u64;
        fn read_row(&self, row: u64) -> Result<Vec<OwnedValue>>;
        fn all_rows(&self) -> Vec<Vec<OwnedValue>>;
        fn ids(&self, query: &Query) -> Vec<u64>;
        fn matches(&self, query: &Query) -> u64;
    }

    impl<F: FileSystem> Probe for Frame<F> {
        fn push_values(&self, row: &[Value<'_>]) -> Result<u64> {
            self.push_row(row)
        }

        fn row_count(&self) -> u64 {
            self.len().unwrap()
        }

        fn read_row(&self, row: u64) -> Result<Vec<OwnedValue>> {
            self.row(row)
        }

        fn all_rows(&self) -> Vec<Vec<OwnedValue>> {
            self.rows().map(|r| r.unwrap()).collect()
        }

        fn ids(&self, query: &Query) -> Vec<u64> {
            self.search(query).unwrap().map(|r| r.unwrap()).collect()
        }

        fn matches(&self, query: &Query) -> u64 {
            self.count(query).unwrap()
        }
    }

    impl<F: AsyncFileSystem> Probe for AsyncFrame<F> {
        fn push_values(&self, row: &[Value<'_>]) -> Result<u64> {
            self.push_row(row)
        }

        fn row_count(&self) -> u64 {
            block_on(self.len()).0.unwrap()
        }

        fn read_row(&self, row: u64) -> Result<Vec<OwnedValue>> {
            block_on(self.row(row)).0
        }

        fn all_rows(&self) -> Vec<Vec<OwnedValue>> {
            block_on(async {
                let (mut rows, mut all) = (self.rows(), Vec::new());
                while let Some(row) = rows.next().await {
                    all.push(row.unwrap());
                }
                all
            })
            .0
        }

        fn ids(&self, query: &Query) -> Vec<u64> {
            block_on(async { asynchronous::next_ids_of(&mut self.search(query).await.unwrap(), usize::MAX).await }).0
        }

        fn matches(&self, query: &Query) -> u64 {
            block_on(self.count(query)).0.unwrap()
        }
    }

    impl<T: Probe> Probe for Arc<T> {
        fn push_values(&self, row: &[Value<'_>]) -> Result<u64> {
            (**self).push_values(row)
        }

        fn row_count(&self) -> u64 {
            (**self).row_count()
        }

        fn read_row(&self, row: u64) -> Result<Vec<OwnedValue>> {
            (**self).read_row(row)
        }

        fn all_rows(&self) -> Vec<Vec<OwnedValue>> {
            (**self).all_rows()
        }

        fn ids(&self, query: &Query) -> Vec<u64> {
            (**self).ids(query)
        }

        fn matches(&self, query: &Query) -> u64 {
            (**self).matches(query)
        }
    }

    /// What a scenario of [`both_stores!`] sees when it runs on a blocking store.
    mod blocking {
        use super::*;

        /// The file system of the scenarios that count calls or inject failures.
        pub(super) type Fs = TestFs;

        pub(super) fn create_store(path: impl AsRef<Path>, options: StoreOptions) -> Result<Store<StdFs>> {
            Store::create(path, options)
        }
        pub(super) fn open_store(path: impl AsRef<Path>, options: StoreOptions) -> Result<Store<StdFs>> {
            Store::open(path, options)
        }
        pub(super) fn open_store_read_only(path: impl AsRef<Path>, options: StoreOptions) -> Result<Store<StdFs>> {
            Store::open_read_only(path, options)
        }
        pub(super) fn build_store_indexes(path: impl AsRef<Path>, options: StoreOptions) -> Result<IndexReport> {
            Store::build_indexes(path, options)
        }
        pub(super) fn create_store_in<F: FileSystem>(fs: F, path: impl AsRef<Path>, options: StoreOptions) -> Result<Store<F>> {
            Store::create_in(fs, path, options)
        }
        pub(super) fn open_store_in<F: FileSystem>(fs: F, path: impl AsRef<Path>, options: StoreOptions) -> Result<Store<F>> {
            Store::open_in(fs, path, options)
        }
        pub(super) fn open_store_read_only_in<F: FileSystem>(fs: F, path: impl AsRef<Path>, options: StoreOptions) -> Result<Store<F>> {
            Store::open_read_only_in(fs, path, options)
        }
        pub(super) fn build_store_indexes_in<F: FileSystem>(fs: F, path: impl AsRef<Path>, options: StoreOptions) -> Result<IndexReport> {
            Store::build_indexes_in(fs, path, options)
        }

        /// A call of the store or of a dataframe, run to its end: here the call itself.
        macro_rules! run_blocking {
            ($call:expr) => {
                $call
            };
        }
        pub(super) use run_blocking as run;

        pub(super) fn shared<F: FsBase>(store: &Store<F>) -> &Arc<Shared<F>> {
            &store.shared
        }

        /// The next `n` matches of a running search.
        #[cfg(feature = "mmap")]
        pub(super) fn next_ids<F: FileSystem>(ids: &mut RowIds<'_, F>, n: usize) -> Vec<u64> {
            ids.by_ref().take(n).map(|r| r.unwrap()).collect()
        }
    }

    /// What a scenario of [`both_stores!`] sees when it runs on an asynchronous store.
    mod asynchronous {
        use super::*;

        pub(super) type Fs = AsyncTestFs;

        pub(super) fn create_store(
            path: impl AsRef<Path>,
            options: StoreOptions,
        ) -> impl std::future::Future<Output = Result<AsyncStore<PoolFs<TestPool>>>> {
            AsyncStore::create(TestPool::new(2), path, options)
        }
        pub(super) fn open_store(
            path: impl AsRef<Path>,
            options: StoreOptions,
        ) -> impl std::future::Future<Output = Result<AsyncStore<PoolFs<TestPool>>>> {
            AsyncStore::open(TestPool::new(2), path, options)
        }
        pub(super) fn open_store_read_only(
            path: impl AsRef<Path>,
            options: StoreOptions,
        ) -> impl std::future::Future<Output = Result<AsyncStore<PoolFs<TestPool>>>> {
            AsyncStore::open_read_only(TestPool::new(2), path, options)
        }
        pub(super) fn build_store_indexes(
            path: impl AsRef<Path>,
            options: StoreOptions,
        ) -> impl std::future::Future<Output = Result<IndexReport>> {
            AsyncStore::build_indexes(TestPool::new(2), path, options)
        }
        pub(super) fn create_store_in<F: AsyncFileSystem>(
            fs: F,
            path: impl AsRef<Path>,
            options: StoreOptions,
        ) -> impl std::future::Future<Output = Result<AsyncStore<F>>> {
            AsyncStore::create_in(fs, path, options)
        }
        pub(super) fn open_store_in<F: AsyncFileSystem>(
            fs: F,
            path: impl AsRef<Path>,
            options: StoreOptions,
        ) -> impl std::future::Future<Output = Result<AsyncStore<F>>> {
            AsyncStore::open_in(fs, path, options)
        }
        pub(super) fn open_store_read_only_in<F: AsyncFileSystem>(
            fs: F,
            path: impl AsRef<Path>,
            options: StoreOptions,
        ) -> impl std::future::Future<Output = Result<AsyncStore<F>>> {
            AsyncStore::open_read_only_in(fs, path, options)
        }
        pub(super) fn build_store_indexes_in<F: AsyncFileSystem>(
            fs: F,
            path: impl AsRef<Path>,
            options: StoreOptions,
        ) -> impl std::future::Future<Output = Result<IndexReport>> {
            AsyncStore::build_indexes_in(fs, path, options)
        }

        /// A call of the store or of a dataframe, run to its end: its future, polled on this thread until it is ready.
        macro_rules! run_asynchronous {
            ($call:expr) => {
                crate::gate::tests::block_on($call).0
            };
        }
        pub(super) use run_asynchronous as run;

        pub(super) fn shared<F: AsyncFileSystem>(store: &AsyncStore<F>) -> &Arc<Shared<F>> {
            &store.store.shared
        }

        pub(super) async fn next_ids_of<F: AsyncFileSystem>(ids: &mut AsyncRowIds<'_, F>, n: usize) -> Vec<u64> {
            let mut found = Vec::new();
            while found.len() < n {
                match ids.next().await {
                    Some(row) => found.push(row.unwrap()),
                    None => break,
                }
            }
            found
        }

        #[cfg(feature = "mmap")]
        pub(super) fn next_ids<F: AsyncFileSystem>(ids: &mut AsyncRowIds<'_, F>, n: usize) -> Vec<u64> {
            block_on(next_ids_of(ids, n)).0
        }
    }

    /// One scenario for both stores: makes a module `$name` with the tests `blocking` and `asynchronous`, which run the
    /// same body. In the body `S` is the store ([`Store`] or [`AsyncStore`]), `Fs` its fault-injecting file system, and
    /// `run!(call)` runs a call of the store or of a dataframe to its end (the call itself, or its future under
    /// `block_on`); `shared` and `next_ids` are the functions of the modules above.
    macro_rules! both_stores {
        ($(#[$meta:meta])* fn $name:ident() $body:block) => {
            $(#[$meta])*
            mod $name {
                // not every scenario names something of the tests module
                #[allow(unused_imports)]
                use super::*;

                #[test]
                fn blocking() {
                    #[allow(unused_imports)]
                    use super::blocking::*;
                    $body
                }

                #[test]
                fn asynchronous() {
                    #[allow(unused_imports)]
                    use super::asynchronous::*;
                    $body
                }
            }
        };
    }

    /// A search over the buffered rows while another thread pushes rows with new words (and a third commits) must not
    /// deadlock: the buffer lock comes before the writer of the words on every path, and reading words takes no lock.
    #[test]
    fn concurrent_push_search_and_commit_do_not_deadlock() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::create(dir.path(), StoreOptions { segment_rows: 1 << 30, ..options() }).unwrap());
        let schema = Schema::new(vec![
            Column::new("run", ColumnType::U64).index_equality(),
            Column::new("id", ColumnType::U64),
            Column::new("text", ColumnType::String).index_words().case_insensitive(),
        ])
        .unwrap();
        store.create_frame("events", schema).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<&'static str>();
        let mut threads = Vec::new();
        {
            let (store, tx) = (store.clone(), done_tx.clone());
            threads.push(std::thread::spawn(move || {
                let frame = store.frame("events").unwrap();
                for id in 0..3000u64 {
                    // every row brings new words, so each push publishes words while the searches read them
                    let text = format!("tool output w{id} x{} y{}", id * 7, id * 13);
                    frame.push_row(&[Value::U64(id % 3), Value::U64(id), Value::Str(&text)]).unwrap();
                }
                tx.send("writer").unwrap();
            }));
        }
        for n in 0..3u64 {
            let (store, stop) = (store.clone(), stop.clone());
            threads.push(std::thread::spawn(move || {
                let frame = store.frame("events").unwrap();
                while !stop.load(Ordering::Relaxed) {
                    let q = Query::new().equals(0, Value::U64(n)).range(1, Some(Value::U64(0)), None);
                    for row in frame.search(&q).unwrap() {
                        frame.value(row.unwrap(), 2).unwrap();
                    }
                }
            }));
        }
        {
            let (store, stop) = (store.clone(), stop.clone());
            threads.push(std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(3));
                    store.commit().unwrap();
                }
            }));
        }
        let r = done_rx.recv_timeout(std::time::Duration::from_secs(60));
        stop.store(true, Ordering::Relaxed);
        assert_eq!(r, Ok("writer"), "push, search and commit deadlocked");
        for t in threads {
            t.join().unwrap();
        }
        store.commit().unwrap();
        assert_eq!(store.frame("events").unwrap().len().unwrap(), 3000);
    }

    both_stores! {
        fn commit_and_reopen_round_trip() {
            let dir = tempfile::tempdir().unwrap();
            let before;
            {
                let store = run!(create_store(dir.path(), options())).unwrap();
                let frame = run!(store.create_frame("logs", schema())).unwrap();
                for id in 0..100 {
                    assert_eq!(push(&frame, id), id);
                }
                run!(store.commit()).unwrap();
                for id in 100..150 {
                    assert_eq!(push(&frame, id), id);
                }
                run!(store.commit()).unwrap();
                assert_eq!((run!(frame.len()).unwrap(), run!(frame.pending_rows()).unwrap(), run!(store.pending_rows()).unwrap()), (150, 0, 0));
                before = all_rows(&frame);
            }
            let store = run!(open_store(dir.path(), options())).unwrap();
            let frame = run!(store.frame("logs")).unwrap();
            assert_eq!((run!(frame.len()).unwrap(), run!(frame.is_empty()).unwrap()), (150, false));
            assert_eq!(all_rows(&frame), before);
            assert_eq!(run!(frame.row(120)).unwrap()[0], OwnedValue::U64(120));
            assert_eq!(run!(frame.value(120, 0)).unwrap(), OwnedValue::U64(120));
            assert_eq!(run!(frame.value(120, 1)).unwrap(), before[120][1]);
            let mut out = BytesMut::from(&b"> "[..]);
            assert!(run!(frame.write_string(7, 1, &mut out)).unwrap());
            assert_eq!(&out[..], b"> request 7 from host-2 finished with status 201");
            assert_eq!(run!(store.frame_names()).unwrap(), ["logs"]);
            assert!(matches!(run!(store.frame("nope")), Err(Error::UnknownFrame)));
            assert!(matches!(run!(frame.row(150)), Err(Error::RowOutOfRange)));
            assert!(run!(store.disk_bytes()).unwrap() > 0);
            assert_eq!((frame.name(), frame.schema().len(), store.path(), store.is_writable()), ("logs", 5, dir.path(), true));
        }
    }

    both_stores! {
        fn uncommitted_rows_are_readable_but_lost_on_close_in_memory_mode() {
            let dir = tempfile::tempdir().unwrap();
            let options = || StoreOptions { pending: PendingMode::Memory, ..options() };
            {
                let store = run!(create_store(dir.path(), options())).unwrap();
                let frame = run!(store.create_frame("logs", schema())).unwrap();
                for id in 0..10 {
                    push(&frame, id);
                }
                run!(store.commit()).unwrap();
                for id in 10..15 {
                    push(&frame, id);
                }
                assert_eq!(run!(frame.len()).unwrap(), 15);
                assert_eq!(frame.read_row(12).unwrap()[0], OwnedValue::U64(12)); // from the buffer
                assert_eq!(frame.read_row(3).unwrap()[0], OwnedValue::U64(3)); // from a segment
            }
            let store = run!(open_store(dir.path(), options())).unwrap();
            assert_eq!(run!(store.frame("logs")).unwrap().row_count(), 10);
            assert_eq!(store.recovery(), RecoveryReport::default());
    }
    }

    both_stores! {
        #[cfg(feature = "mmap")]
        fn uncommitted_rows_survive_a_close_in_mapped_mode() {
            let dir = tempfile::tempdir().unwrap();
            let expected = {
                let store = run!(create_store(dir.path(), options())).unwrap();
                let frame = run!(store.create_frame("logs", schema())).unwrap();
                for id in 0..10 {
                    push(&frame, id);
                }
                run!(store.commit()).unwrap();
                for id in 10..15 {
                    push(&frame, id);
                }
                all_rows(&frame)
            };
            let store = run!(open_store(dir.path(), options())).unwrap();
            assert_eq!(store.recovery(), RecoveryReport { pending_rows: 5, pending_files_missing: false });
            let frame = run!(store.frame("logs")).unwrap();
            assert_eq!((run!(frame.len()).unwrap(), run!(frame.pending_rows()).unwrap()), (15, 5));
            assert_eq!(all_rows(&frame), expected);
            // writing goes on after the recovered rows
            push(&frame, 15);
            run!(store.commit()).unwrap();
            drop(store);
            // the reader stays: a dataframe cannot read once its store is dropped
            let reader = run!(open_store_read_only(dir.path(), options())).unwrap();
            let frame = run!(reader.frame("logs")).unwrap();
            assert_eq!((run!(frame.len()).unwrap(), run!(frame.pending_rows()).unwrap()), (16, 0));
            assert_eq!(&all_rows(&frame)[..15], &expected[..]);
    }
    }

    both_stores! {
        fn the_dictionary_survives_a_reopen() {
            let dir = tempfile::tempdir().unwrap();
            let count;
            {
                let store = run!(create_store(dir.path(), options())).unwrap();
                let frame = run!(store.create_frame("logs", schema())).unwrap();
                for id in 0..50 {
                    push(&frame, id);
                }
                run!(store.commit()).unwrap();
                count = store.words().word_count();
            }
            let store = run!(open_store(dir.path(), options())).unwrap();
            let frame = run!(store.frame("logs")).unwrap();
            assert_eq!(store.words().word_count(), count);
            for id in 0..50 {
                push(&frame, id); // the same words again
            }
            assert_eq!(store.words().word_count(), count);
            run!(store.commit()).unwrap();
            drop(store);
            let store = run!(open_store(dir.path(), options())).unwrap();
            assert_eq!(run!(store.frame("logs")).unwrap().row_count(), 100);
            assert_eq!(run!(store.frame("logs")).unwrap().read_row(77).unwrap()[0], OwnedValue::U64(27));
    }
    }

    both_stores! {
        fn two_dataframes_share_one_heap() {
            let dir = tempfile::tempdir().unwrap();
            let store = run!(create_store(dir.path(), options())).unwrap();
            let a = run!(store.create_frame("a", schema())).unwrap();
            let b = run!(store.create_frame("b", schema())).unwrap();
            assert!(matches!(run!(store.create_frame("a", schema())), Err(Error::FrameExists)));
            push(&a, 1);
            let count = store.words().word_count();
            push(&b, 1);
            assert_eq!(store.words().word_count(), count);
            run!(store.commit()).unwrap();
            drop(store);
            let store = run!(open_store(dir.path(), options())).unwrap();
            assert_eq!(run!(store.frame("b")).unwrap().read_row(0).unwrap(), run!(store.frame("a")).unwrap().read_row(0).unwrap());
    }
    }

    both_stores! {
        fn a_second_writer_is_refused_but_readers_see_committed_data() {
            let dir = tempfile::tempdir().unwrap();
            let options = || StoreOptions { pending: PendingMode::Memory, ..options() };
            let store = run!(create_store(dir.path(), options())).unwrap();
            let frame = run!(store.create_frame("logs", schema())).unwrap();
            for id in 0..20 {
                push(&frame, id);
            }
            run!(store.commit()).unwrap();
            for id in 20..30 {
                push(&frame, id); // not committed
            }
            assert!(matches!(run!(open_store(dir.path(), options())), Err(Error::Locked)));
            let reader = run!(open_store_read_only(dir.path(), options())).unwrap();
            let seen = run!(reader.frame("logs")).unwrap();
            assert_eq!(run!(seen.len()).unwrap(), 20);
            assert_eq!(seen.read_row(19).unwrap()[0], OwnedValue::U64(19));
            assert!(matches!(seen.push_row(&vec![Value::Null; 5]), Err(Error::ReadOnly)));
            assert!(matches!(run!(reader.commit()), Err(Error::ReadOnly)));
            assert!(matches!(run!(reader.create_frame("x", schema())), Err(Error::ReadOnly)));
            run!(store.commit()).unwrap();
            assert_eq!(run!(run!(open_store_read_only(dir.path(), options())).unwrap().frame("logs")).unwrap().row_count(), 30);
    }
    }

    /// A child process forked by another thread holds a copy of the lock file until it executes; dropping a store must
    /// release the lock for that copy too, so an immediate reopen never fails with `Error::Locked`.
    #[cfg(unix)]
    #[test]
    fn reopening_while_another_thread_spawns_children_is_never_locked() {
        let dir = tempfile::tempdir().unwrap();
        let options = || StoreOptions { pending: PendingMode::Memory, ..options() };
        drop(Store::create(dir.path(), options()).unwrap());
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let spawner = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let _ = std::process::Command::new("true").status();
                }
            })
        };
        let mut locked = 0;
        for _ in 0..1000 {
            match Store::open(dir.path(), options()) {
                Ok(store) => drop(store),
                Err(Error::Locked) => locked += 1,
                Err(e) => panic!("{e}"),
            }
        }
        stop.store(true, Ordering::Relaxed);
        spawner.join().unwrap();
        assert_eq!(locked, 0, "spurious Error::Locked on reopen");
    }

    both_stores! {
        fn sealing_ends_writing() {
            let dir = tempfile::tempdir().unwrap();
            {
                let store = run!(create_store(dir.path(), options())).unwrap();
                let frame = run!(store.create_frame("logs", schema())).unwrap();
                for id in 0..5 {
                    push(&frame, id);
                }
                run!(store.seal()).unwrap();
                assert!(!store.is_writable());
                assert!(matches!(frame.push_row(&vec![Value::Null; 5]), Err(Error::ReadOnly)));
                assert!(matches!(run!(store.commit()), Err(Error::ReadOnly)));
            }
            assert!(matches!(run!(open_store(dir.path(), options())), Err(Error::ReadOnly)));
            assert_eq!(run!(run!(open_store_read_only(dir.path(), options())).unwrap().frame("logs")).unwrap().row_count(), 5);
    }
    }

    both_stores! {
        fn leftovers_of_an_interrupted_commit_are_cleaned_up() {
            let dir = tempfile::tempdir().unwrap();
            {
                let store = run!(create_store(dir.path(), options())).unwrap();
                let frame = run!(store.create_frame("logs", schema())).unwrap();
                for id in 0..40 {
                    push(&frame, id);
                }
                run!(store.commit()).unwrap();
            }
            let committed = std::fs::metadata(dir.path().join("heap.bin")).unwrap().len();
            let mut heap = std::fs::OpenOptions::new().append(true).open(dir.path().join("heap.bin")).unwrap();
            heap.write_all(b"half written words").unwrap();
            std::fs::write(dir.path().join("f0-000099.seg"), b"stray segment").unwrap();
            std::fs::write(dir.path().join("manifest.tmp"), b"stray manifest").unwrap();
            let store = run!(open_store(dir.path(), options())).unwrap();
            assert_eq!(run!(store.frame("logs")).unwrap().row_count(), 40);
            assert_eq!(std::fs::metadata(dir.path().join("heap.bin")).unwrap().len(), committed);
            assert!(!dir.path().join("f0-000099.seg").exists() && !dir.path().join("manifest.tmp").exists());
            push(&run!(store.frame("logs")).unwrap(), 40);
            run!(store.commit()).unwrap();
            assert_eq!(run!(store.frame("logs")).unwrap().row_count(), 41);
    }
    }

    #[test]
    fn damaged_files_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = Store::create(dir.path(), options()).unwrap();
            let frame = store.create_frame("logs", schema()).unwrap();
            for id in 0..40 {
                push(&frame, id);
            }
            store.commit().unwrap();
        }
        let flip = |name: &str, position: usize| {
            let path = dir.path().join(name);
            let mut bytes = std::fs::read(&path).unwrap();
            let at = position.min(bytes.len() - 1);
            bytes[at] ^= 0xff;
            std::fs::write(&path, bytes).unwrap();
        };
        let opens = || Store::open_read_only(dir.path(), options());
        assert!(opens().is_ok());
        flip("manifest", 12);
        assert!(matches!(opens(), Err(Error::Corrupt(_))));
        flip("manifest", 12);
        flip("heap.bin", 30);
        assert!(matches!(opens(), Err(Error::Corrupt(_))));
        flip("heap.bin", 30);
        assert!(opens().is_ok());
        std::fs::remove_file(dir.path().join("f0-000000.seg")).unwrap();
        assert!(matches!(opens(), Err(Error::Io(_))));
    }

    #[test]
    fn a_newer_format_version_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        drop(Store::create(dir.path(), options()).unwrap());
        let manifest = read_manifest(dir.path()).unwrap();
        std::fs::write(dir.path().join("manifest"), manifest.encode_with_version(FORMAT_VERSION + 1)).unwrap();
        assert!(matches!(Store::open_read_only(dir.path(), options()), Err(Error::UnsupportedVersion)));
        std::fs::write(dir.path().join("manifest"), manifest.encode()).unwrap();
        assert!(Store::open_read_only(dir.path(), options()).is_ok());
    }

    #[test]
    fn a_heap_file_is_loaded_in_ordinal_order_and_a_damaged_one_is_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("heap.bin");
        let write = |words: &[&str]| {
            let mut bytes = HEAP_MAGIC.to_vec();
            // two words per block at most
            bytes.extend(encode_heap_blocks(words, 4, 3).unwrap());
            std::fs::write(&path, &bytes).unwrap();
            bytes.len() as u64
        };
        let load = |len: u64, count: u32, limit: usize| {
            let words = Words::new(limit);
            StdFs.load_heap(&path, len, count, &words).map(|()| words)
        };
        let len = write(&["aa", "bb", "cc", "dddd", "ee"]);
        let words = load(len, 5, usize::MAX).unwrap();
        assert_eq!((words.word_count(), words.lookup("aa"), words.lookup("ee"), words.get(3)), (5, Some(0), Some(4), Some("dddd")));
        assert_eq!(words.byte_len(), 3 * 4 + 5);
        // the manifest names another number of words than the file holds
        assert!(matches!(load(len, 4, usize::MAX), Err(Error::Corrupt("heap word count"))));
        assert!(matches!(load(len, 6, usize::MAX), Err(Error::Corrupt("heap word count"))));
        // a writer opens with a dictionary that is too small for the words of the folder
        assert!(matches!(load(len, 5, 4 * crate::dictionary::ENTRY_COST_BYTES), Err(Error::DictionaryFull)));
        assert!(load(len, 5, 5 * crate::dictionary::ENTRY_COST_BYTES).is_ok());
        // a word twice: its second ordinal could never be looked up
        let len = write(&["aa", "bb", "aa"]);
        assert!(matches!(load(len, 3, usize::MAX), Err(Error::Corrupt("heap word ordinal"))));
        // cut off
        assert!(matches!(load(len + 1, 3, usize::MAX), Err(Error::Corrupt(_))));
    }

    #[test]
    fn a_full_dictionary_loses_nothing_that_was_committed() {
        let dir = tempfile::tempdir().unwrap();
        let tiny = StoreOptions { dictionary_bytes: crate::dictionary::ENTRY_COST_BYTES * 60, ..options() };
        let store = Store::create(dir.path(), tiny.clone()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        let mut stored = 0;
        for id in 0..1000 {
            let msg = format!("unique-word-{id} unique-token-{id}");
            match frame.push_row(&[Value::U64(id), Value::Str(&msg), Value::Null, Value::Null, Value::Null]) {
                Ok(_) => stored += 1,
                Err(Error::DictionaryFull) => break,
                Err(e) => panic!("{e}"),
            }
        }
        assert!(stored > 5 && stored < 1000);
        assert_eq!(frame.len().unwrap(), stored);
        store.commit().unwrap();
        drop(store);
        let reopened = Store::open(dir.path(), tiny).unwrap();
        assert_eq!(reopened.frame("logs").unwrap().len().unwrap(), stored);
        assert_eq!(all_rows(&reopened.frame("logs").unwrap()).len() as u64, stored);
    }

    both_stores! {
        fn commit_if_full_and_concurrent_writers() {
            let dir = tempfile::tempdir().unwrap();
            let small = StoreOptions { segment_rows: 50, ..options() };
            let store = run!(create_store(dir.path(), small.clone())).unwrap();
            let frame = run!(store.create_frame("logs", schema())).unwrap();
            std::thread::scope(|scope| {
                for thread in 0..4u64 {
                    let (frame, store) = (&frame, &store);
                    scope.spawn(move || {
                        for i in 0..100u64 {
                            push(frame, thread * 1000 + i);
                            if i % 10 == 0 {
                                run!(store.commit_if_full()).unwrap();
                            }
                        }
                    });
                }
            });
            run!(store.commit()).unwrap();
            assert_eq!(run!(frame.len()).unwrap(), 400);
            drop(store);
            let store = run!(open_store(dir.path(), small)).unwrap();
            let rows = all_rows(&run!(store.frame("logs")).unwrap());
            let mut ids: Vec<u64> = rows.iter().map(|r| if let OwnedValue::U64(id) = r[0] { id } else { panic!() }).collect();
            assert!(read_manifest(dir.path()).unwrap().frames[0].segments.len() > 1);
            ids.sort_unstable();
            ids.dedup();
            assert_eq!(ids.len(), 400);
    }
    }

    // ---- search ----------------------------------------------------------------------------------------------------

    use crate::query::{OrderBy, Page};
    use crate::splitter::{ColumnSplitter, split_words};

    fn search_schema(indexed: bool) -> Schema {
        let flag = |c: Column, on: bool, f: fn(Column) -> Column| if on { f(c) } else { c };
        Schema::new(vec![
            flag(Column::new("id", ColumnType::I64), indexed, Column::index_equality),
            flag(Column::new("level", ColumnType::String), indexed, Column::index_equality),
            flag(flag(Column::new("msg", ColumnType::String), indexed, Column::index_words), indexed, Column::case_insensitive),
            flag(Column::new("data", ColumnType::String).json_escapes(), indexed, Column::index_words),
            flag(Column::new("n", ColumnType::I64), indexed, Column::index_equality),
        ])
        .unwrap()
    }

    const LEVELS: [&str; 3] = ["INFO", "WARN", "ERROR"];
    const TAILS: [&str; 4] = ["ok", "failed: timeout", "retry later", "Done."];

    /// Words the tokenizer stores inline (DESIGN.md 6.5): an opaque run, a hex run of digits, a hex run of letters.
    const CAMEL: &str = "AbstractSingletonProxyFactoryBean";
    const SHA: &str = "9fceb02d0ae598e95dc970b74767f19372d61af8";

    fn order_number(i: u64) -> String {
        (100_000_000_000_000_000 + i % 3).to_string()
    }

    fn texts(i: u64) -> (String, String, String) {
        let level = LEVELS[(i % 3) as usize];
        let mut msg = format!("{level} request {} for user{} took {}ms {}", i % 13, i % 7, i % 50, TAILS[(i % 4) as usize]);
        match i % 5 {
            0 => msg += &format!(" caller {CAMEL}"),
            1 => msg += &format!(" order {}", order_number(i)),
            2 => msg += &format!(" commit {SHA}"),
            _ => {}
        }
        let data = format!(r#"{{"k":{i},"text":"line a\nline b {}"}}"#, i % 5);
        (level.to_owned(), msg, data)
    }

    fn push_search_row(frame: &impl Probe, i: u64) {
        let (level, msg, data) = texts(i);
        let n = if i.is_multiple_of(10) { Value::Null } else { Value::I64(((i * 7) % 100) as i64) };
        frame.push_values(&[Value::I64(i as i64), Value::Str(&level), Value::Str(&msg), Value::Str(&data), n]).unwrap();
    }

    fn has_word(text: &str, word: &str, ci: bool, splitter: ColumnSplitter) -> bool {
        let fold = |s: &str| caseless::default_case_fold_str(s);
        split_words(&splitter, text).iter().any(|w| if ci { fold(w) == fold(word) } else { *w == word })
    }

    fn has_phrase(text: &str, phrase: &str, splitter: ColumnSplitter) -> bool {
        let (hay, needle) = (split_words(&splitter, text), split_words(&splitter, phrase));
        hay.windows(needle.len()).any(|w| w == needle.as_slice())
    }

    /// The queries to try and the ids each must return (computed from the generating rules, not from any index).
    fn cases(rows: u64) -> Vec<(String, Query, Vec<u64>)> {
        fn truth(rows: u64, pred: impl Fn(u64) -> bool) -> Vec<u64> {
            (0..rows).filter(|&i| pred(i)).collect()
        }
        let msg = |i: u64| texts(i).1;
        let data = |i: u64| texts(i).2;
        let n = |i: u64| if i.is_multiple_of(10) { None } else { Some(((i * 7) % 100) as i64) };
        let (d, j) = (ColumnSplitter::Default, ColumnSplitter::JsonEscape);
        vec![
            ("word request".into(), Query::new().word(2, "request"), truth(rows, |_| true)),
            ("word timeout".into(), Query::new().word(2, "timeout"), truth(rows, |i| i % 4 == 1)),
            ("word user3".into(), Query::new().word(2, "user3"), truth(rows, |i| i % 7 == 3)),
            ("word missing".into(), Query::new().word(2, "nonexistent"), vec![]),
            ("word inline opaque".into(), Query::new().word(2, CAMEL), truth(rows, |i| i % 5 == 0)),
            ("word inline opaque ci".into(), Query::new().word_ci(2, &CAMEL.to_lowercase()), truth(rows, |i| i % 5 == 0)),
            ("word inline opaque wrong case".into(), Query::new().word(2, &CAMEL.to_uppercase()), vec![]),
            ("word inline prefix".into(), Query::new().word(2, "Abstract"), vec![]),
            ("word inline number".into(), Query::new().word(2, &order_number(3)), truth(rows, |i| i % 5 == 1 && i % 3 == 0)),
            ("word inline hex ci".into(), Query::new().word_ci(2, &SHA.to_uppercase()), truth(rows, |i| i % 5 == 2)),
            ("word inline hex wrong case".into(), Query::new().word(2, &SHA.to_uppercase()), vec![]),
            ("phrase inline".into(), Query::new().phrase(2, &format!("Done. caller {CAMEL}")), truth(rows, |i| i % 5 == 0 && i % 4 == 3)),
            (
                "phrase inline number".into(),
                Query::new().phrase(2, &format!("order {}", order_number(1))),
                truth(rows, |i| i % 5 == 1 && i % 3 == 1),
            ),
            ("inline and index".into(), Query::new().word(2, SHA).equals(1, Value::Str("WARN")), truth(rows, |i| i % 5 == 2 && i % 3 == 1)),
            ("word ci ERROR".into(), Query::new().word_ci(2, "ERROR"), truth(rows, |i| has_word(&msg(i), "error", true, d))),
            ("word ci error".into(), Query::new().word_ci(2, "error"), truth(rows, |i| i % 3 == 2)),
            ("word cs error".into(), Query::new().word(2, "error"), vec![]),
            ("word ci missing".into(), Query::new().word_ci(2, "NONEXISTENT"), vec![]),
            ("single char colon".into(), Query::new().word(2, ":"), truth(rows, |i| has_word(&msg(i), ":", false, d))),
            ("single char dot".into(), Query::new().word(2, "."), truth(rows, |i| i % 4 == 3)),
            ("single char absent".into(), Query::new().word(2, "x"), vec![]),
            ("phrase failed: timeout".into(), Query::new().phrase(2, "failed: timeout"), truth(rows, |i| i % 4 == 1)),
            (
                "phrase request 3 for".into(),
                Query::new().phrase(2, "request 3 for"),
                truth(rows, |i| has_phrase(&msg(i), "request 3 for", d)),
            ),
            ("phrase wrong order".into(), Query::new().phrase(2, "for request"), vec![]),
            (
                "phrase json escape".into(),
                Query::new().phrase(3, "line a\\nline b 2"),
                truth(rows, |i| has_phrase(&data(i), "line a\\nline b 2", j)),
            ),
            ("json word".into(), Query::new().word(3, "text"), truth(rows, |_| true)),
            ("equals level".into(), Query::new().equals(1, Value::Str("WARN")), truth(rows, |i| i % 3 == 1)),
            ("equals level missing".into(), Query::new().equals(1, Value::Str("nope")), vec![]),
            ("equals id".into(), Query::new().equals(0, Value::I64(42)), truth(rows, |i| i == 42)),
            ("equals null".into(), Query::new().equals(4, Value::Null), truth(rows, |i| i % 10 == 0)),
            ("equals n".into(), Query::new().equals(4, Value::I64(49)), truth(rows, |i| n(i) == Some(49))),
            ("range id".into(), Query::new().range(0, Some(Value::I64(10)), Some(Value::I64(19))), truth(rows, |i| (10..=19).contains(&i))),
            ("range open".into(), Query::new().range(4, Some(Value::I64(90)), None), truth(rows, |i| n(i).is_some_and(|v| v >= 90))),
            ("range empty".into(), Query::new().range(0, Some(Value::I64(500)), None), vec![]),
            ("all rows".into(), Query::new(), truth(rows, |_| true)),
            (
                "combo".into(),
                Query::new().word(2, "timeout").equals(1, Value::Str("WARN")).range(0, Some(Value::I64(20)), Some(Value::I64(80))),
                truth(rows, |i| i % 4 == 1 && i % 3 == 1 && (20..=80).contains(&i)),
            ),
            (
                "combo words".into(),
                Query::new().word(2, "request").word_ci(2, "WARN").phrase(2, "took 3"),
                truth(rows, |i| has_word(&msg(i), "warn", true, d) && has_phrase(&msg(i), "took 3", d)),
            ),
        ]
    }

    fn check_search(frame: &impl Probe, label: &str) {
        let rows = frame.row_count();
        for (name, query, expected) in cases(rows) {
            assert_eq!(frame.ids(&query), expected, "{label}: {name}");
            assert_eq!(frame.matches(&query), expected.len() as u64, "{label}: {name} (count)");
        }
    }

    /// The ground-truth queries on the writer's frames and, with a mapped buffer, on a read-only store that follows the
    /// writer: pending rows only, one segment, a segment plus pending rows, and after sealing. A macro, because it runs
    /// inside a scenario of [`both_stores!`].
    macro_rules! ground_truth_in_every_state {
        ($options:expr) => {{
            let options: StoreOptions = $options;
            let dir = tempfile::tempdir().unwrap();
            let store = run!(create_store(dir.path(), options.clone())).unwrap();
            let indexed = run!(store.create_frame("indexed", search_schema(true))).unwrap();
            let plain = run!(store.create_frame("plain", search_schema(false))).unwrap();
            let reader = run!(open_store_read_only(dir.path(), options.clone())).unwrap();
            let live = options.mapped();
            let check_reader = |label: &str| {
                if live {
                    check_search(&run!(reader.frame("indexed")).unwrap(), &format!("reader, {label}"));
                    check_search(&run!(reader.frame("plain")).unwrap(), &format!("reader plain, {label}"));
                }
            };
            let push = |range: std::ops::Range<u64>| {
                for i in range {
                    push_search_row(&indexed, i);
                    push_search_row(&plain, i);
                }
            };
            push(0..60); // everything still in the buffer
            check_search(&indexed, "indexed, buffer");
            check_search(&plain, "plain, buffer");
            check_reader("buffer");
            assert_eq!(run!(reader.frame("indexed")).unwrap().row_count(), if live { 60 } else { 0 });
            run!(store.commit()).unwrap();
            check_search(&indexed, "indexed, segment");
            check_search(&plain, "plain, segment");
            check_reader("segment");
            push(60..100); // a segment plus a buffer
            check_search(&indexed, "indexed, segment+buffer");
            check_search(&plain, "plain, segment+buffer");
            check_reader("segment+buffer");
            run!(store.commit()).unwrap();
            push(100..130);
            check_reader("two segments+buffer");
            run!(store.commit()).unwrap();
            run!(store.seal()).unwrap();
            check_reader("sealed");
            if live {
                assert_eq!(run!(reader.frame("indexed")).unwrap().row_count(), 130);
                assert!(!run!(reader.words_with_prefix("req", 5)).unwrap().is_empty());
                assert!(shared(&reader).word_table.get().is_some(), "the reader took over the word table of the seal");
            }
            drop(store);
            let store = run!(open_store_read_only(dir.path(), options)).unwrap();
            check_search(&run!(store.frame("indexed")).unwrap(), "indexed, reopened, 3 segments");
            check_search(&run!(store.frame("plain")).unwrap(), "plain, reopened");
            run!(store.verify()).unwrap();
            match store.layout() {
                StoreLayout::Files => assert!(dir.path().join("f0-000000.idx").exists() && dir.path().join("words.idx").exists()),
                StoreLayout::Packed => assert_eq!(folder_files(dir.path()), PACKED_FILES),
            }
        }};
    }

    both_stores! {
        fn search_matches_the_ground_truth_in_every_state() {
            ground_truth_in_every_state!(options());
        }
    }

    both_stores! {
        /// `results_do_not_depend_on_the_layout`: the scenario above in a packed folder, where the reader that follows
        /// the writer finds every new segment and index in a file it has open already, and the sealed store its word
        /// table in `indexes.bin`. With plain indexes the reader has parts of that file mapped while the writer appends.
        fn search_matches_the_ground_truth_in_every_state_in_a_packed_folder() {
            ground_truth_in_every_state!(StoreOptions { layout: StoreLayout::Packed, ..options() });
            ground_truth_in_every_state!(StoreOptions { layout: StoreLayout::Packed, compress_indexes: false, ..options() });
            let on_demand = CacheOptions { indexes: IndexCache::OnDemand, ..CacheOptions::default() };
            ground_truth_in_every_state!(StoreOptions { layout: StoreLayout::Packed, cache: on_demand, ..options() });
            ground_truth_in_every_state!(StoreOptions { layout: StoreLayout::Packed, pending: PendingMode::Memory, ..options() });
        }
    }

    both_stores! {
        fn search_matches_the_ground_truth_in_every_state_in_memory_mode() {
            ground_truth_in_every_state!(StoreOptions { pending: PendingMode::Memory, ..options() });
        }
    }

    both_stores! {
        fn the_buffer_index_is_refreshed_after_inserts_and_commits() {
            let dir = tempfile::tempdir().unwrap();
            let store = run!(create_store(dir.path(), options())).unwrap();
            let frame = run!(store.create_frame("indexed", search_schema(true))).unwrap();
            let q = Query::new().word(2, "request");
            for i in 0..10 {
                push_search_row(&frame, i);
            }
            assert_eq!(frame.matches(&q), 10);
            for i in 10..15 {
                push_search_row(&frame, i);
            }
            assert_eq!(frame.matches(&q), 15);
            run!(store.commit()).unwrap();
            for i in 15..25 {
                push_search_row(&frame, i); // same buffer size as before the first commit's cached index
            }
            assert_eq!(frame.matches(&q), 25);
            assert_eq!(frame.matches(&Query::new().equals(0, Value::I64(24))), 1);
    }
    }

    both_stores! {
        fn sorting_and_pagination() {
            let dir = tempfile::tempdir().unwrap();
            let store = run!(create_store(dir.path(), options())).unwrap();
            let frame = run!(store.create_frame("indexed", search_schema(true))).unwrap();
            for i in 0..40 {
                push_search_row(&frame, i);
            }
            run!(store.commit()).unwrap();
            for i in 40..50 {
                push_search_row(&frame, i);
            }
            let all = Query::new();
            let by_n = |descending| Some(OrderBy { column: 4, descending });
            let page = |order_by, offset, limit| run!(frame.search_page(&all, &Page { order_by, offset, limit })).unwrap();
            let plain = page(None, 5, 3);
            assert_eq!((plain.total, plain.rows), (50, vec![5, 6, 7]));
            let key = |row: u64| if row.is_multiple_of(10) { None } else { Some(((row * 7) % 100) as i64) };
            let mut expected: Vec<u64> = (0..50).collect();
            expected.sort_by_key(|&r| (key(r).is_none(), key(r), r)); // nulls last, ties by row number
            assert_eq!(page(by_n(false), 0, 50).rows, expected);
            let mut descending: Vec<u64> = (0..50).filter(|&r| key(r).is_some()).collect();
            descending.sort_by_key(|&r| (std::cmp::Reverse(key(r)), r));
            let result = page(by_n(true), 0, 50).rows;
            assert_eq!(result[..descending.len()], descending[..]);
            assert!(result[descending.len()..].iter().all(|&r| r % 10 == 0));
            assert_eq!(page(by_n(false), 45, 10).rows, expected[45..]);
            let timeout = Query::new().word(2, "timeout");
            let filtered = run!(frame.search_page(&timeout, &Page { order_by: by_n(true), offset: 0, limit: 2 })).unwrap();
            assert_eq!((filtered.total, filtered.rows.len()), (13, 2));
            let text_order = Page { order_by: Some(OrderBy { column: 1, descending: false }), offset: 0, limit: 1 };
            assert!(matches!(run!(frame.search_page(&all, &text_order)), Err(Error::TypeMismatch { .. })));
            // the same pages when every row is in segments (three of them) and the store was opened again
            run!(store.commit()).unwrap();
            for i in 50..60 {
                push_search_row(&frame, i);
            }
            run!(store.seal()).unwrap();
            drop((frame, store));
            let store = run!(open_store_read_only(dir.path(), options())).unwrap();
            let frame = run!(store.frame("indexed")).unwrap();
            let in_range = Query::new().range(0, None, Some(Value::I64(49)));
            let page = |order_by, offset, limit| run!(frame.search_page(&in_range, &Page { order_by, offset, limit })).unwrap();
            assert_eq!(page(by_n(false), 0, 50).rows, expected);
            assert_eq!(page(by_n(true), 0, 50).rows[..descending.len()], descending[..]);
            assert_eq!(page(by_n(false), 45, 10).rows, expected[45..]);
        }
    }

    both_stores! {
        fn invalid_queries_are_errors() {
            let dir = tempfile::tempdir().unwrap();
            let store = run!(create_store(dir.path(), options())).unwrap();
            let frame = run!(store.create_frame("f", search_schema(true))).unwrap();
            push_search_row(&frame, 1);
            assert!(matches!(run!(frame.search(&Query::new().word(2, ""))), Err(Error::InvalidQuery(_))));
            assert!(matches!(run!(frame.search(&Query::new().phrase(2, ""))), Err(Error::InvalidQuery(_))));
            assert!(matches!(run!(frame.search(&Query::new().word(0, "x"))), Err(Error::TypeMismatch { .. })));
            assert!(matches!(run!(frame.search(&Query::new().word(9, "x"))), Err(Error::ColumnOutOfRange)));
            assert!(matches!(run!(frame.search(&Query::new().range(1, None, None))), Err(Error::TypeMismatch { .. })));
            assert!(matches!(run!(frame.search(&Query::new().equals(0, Value::Str("x")))), Err(Error::TypeMismatch { .. })));
            let mixed = Query::new().equals(0, Value::I64(1)).range(0, Some(Value::Str("a")), None);
            assert!(matches!(run!(frame.search(&mixed)), Err(Error::TypeMismatch { .. })));
            assert!(matches!(run!(frame.count(&mixed)), Err(Error::TypeMismatch { .. })));
        }
    }

    both_stores! {
        fn an_inline_run_of_letters_and_digits_is_a_word_and_a_uuid_is_found_by_equality() {
            let dir = tempfile::tempdir().unwrap();
            let store = run!(create_store(dir.path(), options())).unwrap();
            let schema = Schema::new(vec![
                Column::new("id", ColumnType::String).index_equality(),
                Column::new("text", ColumnType::String).index_words(),
            ])
            .unwrap();
            let frame = run!(store.create_frame("f", schema)).unwrap();
            let uuid = "28cb7d12-4175-485f-8b91-02be9c532039";
            let tool = "toolu_01UAgYH3kvbEkEaocV5KPN7N";
            frame.push_row(&[Value::Str(uuid), Value::Str(&format!("session {uuid} used {tool}"))]).unwrap();
            frame.push_row(&[Value::Str(tool), Value::Str("session none")]).unwrap();
            run!(store.commit()).unwrap();
            assert_eq!(frame.matches(&Query::new().word(1, "session")), 2);
            assert_eq!(frame.matches(&Query::new().word(1, "28cb7d12")), 0); // part of an inline UUID
            // an inline opaque run is one word, whole (DESIGN.md 6.5)
            assert_eq!(frame.matches(&Query::new().word(1, "01UAgYH3kvbEkEaocV5KPN7N")), 1);
            assert_eq!(frame.matches(&Query::new().word_ci(1, "01uagyh3kvbekeaocv5kpn7n")), 1);
            assert_eq!(frame.matches(&Query::new().phrase(1, "toolu_01UAgYH3kvbEkEaocV5KPN7N")), 1);
            assert_eq!(frame.matches(&Query::new().word(1, "01UAgYH3kvbEkEaocV5KPN7")), 0);
            assert_eq!(frame.matches(&Query::new().equals(0, Value::Str(uuid))), 1);
            assert_eq!(frame.matches(&Query::new().equals(0, Value::Str(tool))), 1);
    }
    }

    both_stores! {
        fn word_table_gives_prefix_suggestions_before_and_after_sealing() {
            let dir = tempfile::tempdir().unwrap();
            let store = run!(create_store(dir.path(), options())).unwrap();
            let frame = run!(store.create_frame("f", search_schema(true))).unwrap();
            for i in 0..30 {
                push_search_row(&frame, i);
            }
            let before = run!(store.words_with_prefix("us", 100)).unwrap();
            assert_eq!(before, ["user0", "user1", "user2", "user3", "user4", "user5", "user6"]);
            assert!(run!(store.lookup_word("timeout")).unwrap().is_some());
            run!(store.seal()).unwrap();
            assert_eq!(run!(store.words_with_prefix("us", 3)).unwrap(), ["user0", "user1", "user2"]);
            drop(store);
            let reopened = run!(open_store_read_only(dir.path(), options())).unwrap();
            assert_eq!(run!(reopened.words_with_prefix("us", 100)).unwrap(), before);
            assert!(run!(reopened.words_with_prefix("zzz", 5)).unwrap().is_empty());
            assert_eq!(run!(reopened.lookup_word("timeout")).unwrap(), reopened.words().lookup("timeout"));
            assert!(run!(reopened.lookup_word("timeout")).unwrap().is_some() && run!(reopened.lookup_word("zzz")).unwrap().is_none());
        }
    }

    both_stores! {
        fn verify_detects_a_damaged_index() {
            for compress in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let opts = StoreOptions { compress_indexes: compress, ..options() };
                {
                    let store = run!(create_store(dir.path(), opts.clone())).unwrap();
                    let frame = run!(store.create_frame("f", search_schema(true))).unwrap();
                    for i in 0..30 {
                        push_search_row(&frame, i);
                    }
                    run!(store.seal()).unwrap();
                }
                let verify = || match run!(open_store_read_only(dir.path(), opts.clone())) {
                    Ok(store) => run!(store.verify()),
                    Err(e) => Err(e),
                };
                let path = dir.path().join("f0-000000.idx");
                let good = std::fs::read(&path).unwrap();
                verify().unwrap();
                let mut bad = good.clone();
                let at = bad.len() - 30;
                bad[at] ^= 0x01;
                std::fs::write(&path, &bad).unwrap();
                // a plain (memory-mapped) file is only checked by verify(); a compressed one is decoded when the store opens
                assert!(verify().is_err(), "compress = {compress}");
                std::fs::write(&path, &good).unwrap();
                verify().unwrap();
                // a block of the segment and a block of the heap
                for (file, at) in [("f0-000000.seg", 20), ("heap.bin", 40)] {
                    let path = dir.path().join(file);
                    let good = std::fs::read(&path).unwrap();
                    let mut bad = good.clone();
                    bad[at] ^= 0x01;
                    std::fs::write(&path, &bad).unwrap();
                    assert!(matches!(verify(), Err(Error::Corrupt(_))), "{file}, compress = {compress}");
                    std::fs::write(&path, &good).unwrap();
                }
                verify().unwrap();
            }
        }
    }

    both_stores! {
        fn index_files_of_an_interrupted_commit_are_cleaned_up() {
            let dir = tempfile::tempdir().unwrap();
            {
                let store = run!(create_store(dir.path(), options())).unwrap();
                let frame = run!(store.create_frame("f", search_schema(true))).unwrap();
                push_search_row(&frame, 1);
                run!(store.commit()).unwrap();
            }
            std::fs::write(dir.path().join("f0-000077.idx"), b"stray").unwrap();
            let store = run!(open_store(dir.path(), options())).unwrap();
            assert!(!dir.path().join("f0-000077.idx").exists() && dir.path().join("f0-000000.idx").exists());
            assert_eq!(run!(store.frame("f")).unwrap().matches(&Query::new().word(2, "request")), 1);
    }
    }

    both_stores! {
        fn indexing_can_be_off_and_built_later_from_the_stored_data() {
            let dir = tempfile::tempdir().unwrap();
            let off = StoreOptions { indexing: false, ..options() };
            {
                let store = run!(create_store(dir.path(), off.clone())).unwrap();
                let frame = run!(store.create_frame("indexed", search_schema(true))).unwrap();
                for i in 0..70 {
                    push_search_row(&frame, i);
                }
                run!(store.commit()).unwrap();
                for i in 70..100 {
                    push_search_row(&frame, i);
                }
                run!(store.seal()).unwrap();
                check_search(&frame, "no index files yet"); // scans, still correct
            }
            let files = |ext: &str| {
                std::fs::read_dir(dir.path()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(ext)).count()
            };
            assert_eq!((files(".seg"), files(".idx")), (2, 1)); // only words.idx, which sealing always writes
            std::fs::remove_file(dir.path().join("words.idx")).unwrap();

            let report = run!(build_store_indexes(dir.path(), options())).unwrap();
            assert_eq!(report, IndexReport { segments_indexed: 2, word_table_written: true });
            assert_eq!((files(".idx"), files(".tmp")), (3, 0));
            let again = run!(build_store_indexes(dir.path(), options())).unwrap();
            assert_eq!(again, IndexReport { segments_indexed: 0, word_table_written: false });

            let store = run!(open_store_read_only(dir.path(), options())).unwrap();
            check_search(&run!(store.frame("indexed")).unwrap(), "indexes built later");
            run!(store.verify()).unwrap();
            assert_eq!(run!(store.words_with_prefix("us", 2)).unwrap(), ["user0", "user1"]);
        }
    }

    #[test]
    fn building_indexes_needs_the_writer_lock_and_leaves_no_partial_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), StoreOptions { indexing: false, ..options() }).unwrap();
        let frame = store.create_frame("indexed", search_schema(true)).unwrap();
        push_search_row(&frame, 1);
        store.commit().unwrap();
        assert!(matches!(Store::build_indexes(dir.path(), options()), Err(Error::Locked)));
        drop(store);
        std::fs::write(dir.path().join("f0-000000.idx.tmp"), b"half written").unwrap();
        Store::open(dir.path(), options()).unwrap(); // a writable open removes the leftover
        assert!(!dir.path().join("f0-000000.idx.tmp").exists());
        assert_eq!(Store::build_indexes(dir.path(), options()).unwrap().segments_indexed, 1);
    }

    #[test]
    fn writes_to_different_dataframes_are_serialized_with_commits() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), StoreOptions { segment_rows: 25, ..options() }).unwrap();
        let (a, b) = (store.create_frame("a", search_schema(true)).unwrap(), store.create_frame("b", search_schema(true)).unwrap());
        std::thread::scope(|scope| {
            for frame in [&a, &b] {
                for thread in 0..2u64 {
                    let store = &store;
                    scope.spawn(move || {
                        for i in 0..60u64 {
                            push_search_row(frame, thread * 100 + i);
                            if i % 5 == 0 {
                                store.commit_if_full().unwrap();
                            }
                        }
                    });
                }
            }
        });
        store.commit().unwrap();
        assert_eq!((a.len().unwrap(), b.len().unwrap()), (120, 120));
        drop(store);
        let store = Store::open(dir.path(), options()).unwrap();
        assert_eq!(store.frame("a").unwrap().count(&Query::new().word(2, "request")).unwrap(), 120);
        store.verify().unwrap();
    }

    #[test]
    fn date_and_time_columns_take_text_and_format_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let schema = Schema::new(vec![
            Column::new("ts", ColumnType::TimestampMs).index_equality(),
            Column::new("at", ColumnType::TimestampTz).text_format("builtin:clf"),
            Column::new("day", ColumnType::Date).text_format("strftime:%d.%m.%Y"),
            Column::new("clock", ColumnType::TimeOfDay),
            Column::new("msg", ColumnType::String),
        ])
        .unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("t", schema.clone()).unwrap();
        let rows = [
            ["2026-11-21T10:15:30.123Z", "21/Nov/2026:17:15:30 +0700", "21.11.2026", "10:15:30.5", "first"],
            ["2026-11-20T23:59:59.999+01:00", "20/Nov/2026:23:59:59 -0500", "20.11.2026", "23:59:59", "second"],
            ["2026-11-22 00:00:00.000", "22/Nov/2026:00:00:00 +0000", "22.11.2026", "00:00", "third"],
        ];
        for row in &rows {
            frame.push_row(&row.map(Value::Str)).unwrap();
        }
        let first = frame.row(0).unwrap();
        assert_eq!(first[0], OwnedValue::TimestampMs(1_795_256_130_123));
        assert_eq!(first[1], OwnedValue::TimestampTz { millis: 1_795_256_130_000, offset_minutes: 420 });
        assert_eq!((first[2].clone(), first[3].clone()), (OwnedValue::Date(20_778), OwnedValue::TimeOfDay(36_930_500_000_000)));
        let shown = |row: u64, column: usize| schema.columns()[column].format_value(&frame.row(row).unwrap()[column]).unwrap().unwrap();
        assert_eq!(shown(0, 0), "2026-11-21T10:15:30.123Z");
        assert_eq!(shown(1, 0), "2026-11-20T22:59:59.999Z"); // the offset is folded into the UTC instant
        assert_eq!(shown(1, 1), "20/Nov/2026:23:59:59 -0500"); // a TimestampTz keeps it
        assert_eq!(shown(0, 2), "21.11.2026");
        assert_eq!(shown(2, 3), "00:00:00.000000000");
        assert_eq!(schema.columns()[4].format_value(&OwnedValue::Null).unwrap(), None);
        // a value that cannot be written names its column too
        let rfc = Column::new("when", ColumnType::TimestampSec).text_format("builtin:rfc2822");
        assert!(
            matches!(rfc.format_value(&OwnedValue::TimestampSec(1_700_000_000_000)), Err(Error::DateParse { ref column, .. }) if column == "when")
        );

        // a bad value names its column and adds nothing, not even the new words of the other columns
        let words_before = store.words().word_count();
        let bad = ["2026-11-21T10:15:30.123456Z", "21/Nov/2026:17:15:30 +0700", "21.11.2026", "10:15", "some new words"];
        match frame.push_row(&bad.map(Value::Str)) {
            Err(Error::DateParse { column, reason }) => assert_eq!((column.as_str(), reason.contains("precision")), ("ts", true)),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            frame.push_row(&[Value::TimestampSec(1), Value::Null, Value::Null, Value::Null, Value::Null]),
            Err(Error::TypeMismatch { .. })
        ));
        assert_eq!((frame.len().unwrap(), store.words().word_count()), (3, words_before));

        store.commit().unwrap();
        frame.push_row(&rows[0].map(Value::Str)).unwrap(); // the same instant again, now in the buffer
        for label in ["buffer + segment", "reopened"] {
            let reopened;
            let frame = if label == "reopened" {
                store.commit().unwrap();
                reopened = Store::open_read_only(dir.path(), options()).unwrap();
                reopened.frame("t").unwrap()
            } else {
                frame.clone()
            };
            // text bounds are parsed with the column's format
            let day_20 = Query::new().range(0, Some(Value::Str("2026-11-20T00:00:00Z")), Some(Value::Str("2026-11-20T23:59:59.999Z")));
            assert_eq!(frame.search(&day_20).unwrap().map(|r| r.unwrap()).collect::<Vec<_>>(), [1], "{label}");
            let from_21 = Query::new().range(0, Some(Value::Str("2026-11-21")), None);
            assert_eq!(frame.search(&from_21).unwrap().map(|r| r.unwrap()).collect::<Vec<_>>(), [0, 2, 3], "{label}");
            let same = Query::new().equals(0, Value::Str("2026-11-21T10:15:30.123Z"));
            assert_eq!(frame.search(&same).unwrap().map(|r| r.unwrap()).collect::<Vec<_>>(), [0, 3], "{label}");
            let by_time = Page { order_by: Some(OrderBy { column: 0, descending: true }), offset: 0, limit: 10 };
            assert_eq!(frame.search_page(&Query::new(), &by_time).unwrap().rows, [2, 0, 3, 1], "{label}");
            assert!(matches!(frame.search(&Query::new().range(0, Some(Value::Str("yesterday")), None)), Err(Error::DateParse { .. })));
        }
    }

    #[test]
    fn schemas_reject_bad_text_formats() {
        let bad = |ty, format: &str| matches!(Schema::new(vec![Column::new("c", ty).text_format(format)]), Err(Error::InvalidSchema(_)));
        assert!(
            bad(ColumnType::TimestampMs, "nonsense") && bad(ColumnType::TimestampMs, "strftime:%Q") && bad(ColumnType::Date, "builtin:clf")
        );
        assert!(bad(ColumnType::String, "builtin:iso8601") && bad(ColumnType::I64, "strftime:%Y"));
        assert!(Schema::new(vec![Column::new("c", ColumnType::TimestampSec).text_format("builtin:rfc2822")]).is_ok());
    }

    #[test]
    fn empty_store_and_decode_value_helper() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        store.create_frame("empty", schema()).unwrap();
        store.commit().unwrap();
        drop(store);
        let store = Store::open(dir.path(), options()).unwrap();
        assert!(store.frame("empty").unwrap().is_empty().unwrap());
        assert!(store.disk_bytes().unwrap() > 0);
        let words = store.words();
        assert_eq!(
            decode_value(ColumnType::U64, false, crate::cell::from_signed(0), &[], words).unwrap(),
            OwnedValue::U64(crate::cell::from_signed(0))
        );
        assert!(matches!(Store::create(dir.path(), options()), Err(Error::Io(_))));
    }

    /// Open `*.seg` files of this process inside `dir`, counted from `/proc/self/fd`.
    #[cfg(target_os = "linux")]
    fn seg_fds(dir: &Path) -> usize {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .filter_map(|e| std::fs::read_link(e.path()).ok())
            .filter(|t| t.starts_with(dir) && t.extension().is_some_and(|x| x == "seg"))
            .count()
    }

    fn msg_of(id: u64) -> String {
        format!("request {} from host-{} finished with status {}", id % 13, id % 5, 200 + id % 3)
    }

    /// Everything the read API returns for a frame, as text: rows, single values, strings, searches, counts and pages.
    /// `check` runs after every read.
    fn read_everything(frame: &Frame, check: impl Fn()) -> Vec<String> {
        let mut out = Vec::new();
        for row in frame.rows() {
            out.push(format!("{:?}", row.unwrap()));
            check();
        }
        let mut buf = BytesMut::new();
        for row in (0..frame.len().unwrap()).rev().step_by(7) {
            for column in 0..frame.schema().len() {
                out.push(format!("{:?}", frame.value(row, column).unwrap()));
            }
            buf.clear();
            let present = frame.write_string(row, 2, &mut buf).unwrap();
            out.push(format!("{present} {:?}", &buf[..]));
            check();
        }
        let queries = [
            Query::new().word(1, "host"),
            Query::new().word(1, "request").equals(0, Value::U64(17)),
            Query::new().phrase(1, "from host-3 finished"),
            Query::new().word_ci(1, "STATUS").range(0, Some(Value::U64(100)), Some(Value::U64(400))),
            Query::new().range(4, Some(Value::F64(10.0)), Some(Value::F64(60.0))),
            Query::new().phrase(2, "line one\nline 4"),
        ];
        for q in &queries {
            let rows: Vec<u64> = frame.search(q).unwrap().map(|r| r.unwrap()).collect();
            out.push(format!("{rows:?} {}", frame.count(q).unwrap()));
            check();
            for order_by in [None, Some(OrderBy { column: 0, descending: true }), Some(OrderBy { column: 4, descending: false })] {
                let page = frame.search_page(q, &Page { order_by, offset: 3, limit: 25 }).unwrap();
                out.push(format!("{page:?}"));
                check();
            }
        }
        out
    }

    #[test]
    fn many_segments_read_the_same_with_few_open_files() {
        const SEGMENTS: u64 = 200;
        const ROWS: u64 = 4;
        const LIMIT: usize = 8;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        assert_eq!(store.max_open_segments(), 64);
        store.set_max_open_segments(LIMIT);
        let frame = store.create_frame("events", schema()).unwrap();
        let bounded = |store: &Store| {
            assert!(store.open_segment_files() <= LIMIT, "{} open", store.open_segment_files());
            #[cfg(target_os = "linux")]
            assert!(seg_fds(dir.path()) <= LIMIT, "{} descriptors", seg_fds(dir.path()));
        };
        for s in 0..SEGMENTS {
            for i in 0..ROWS {
                push(&frame, s * ROWS + i);
            }
            store.commit().unwrap();
            bounded(&store);
            // read across every segment so far now and then, while committing
            if s % 50 == 49 {
                let q = Query::new().word(1, "request");
                assert_eq!(frame.count(&q).unwrap(), (s + 1) * ROWS);
                bounded(&store);
            }
        }
        assert_eq!(frame.len().unwrap(), SEGMENTS * ROWS);
        #[cfg(target_os = "linux")]
        assert!(seg_fds(dir.path()) <= LIMIT);
        let written = read_everything(&frame, || bounded(&store));
        for row in 0..frame.len().unwrap() {
            assert_eq!(frame.value(row, 0).unwrap(), OwnedValue::U64(row));
        }
        drop((frame, store));

        // the reference: a store that keeps every file open
        let wide = Store::open_read_only(dir.path(), options()).unwrap();
        wide.set_max_open_segments(usize::MAX);
        let expected = read_everything(&wide.frame("events").unwrap(), || {});
        assert_eq!(wide.open_segment_files(), SEGMENTS as usize, "nothing was closed");
        #[cfg(target_os = "linux")]
        assert_eq!(seg_fds(dir.path()), SEGMENTS as usize);
        drop(wide);
        #[cfg(target_os = "linux")]
        assert_eq!(seg_fds(dir.path()), 0, "dropping the store closes its files");

        let narrow = Store::open_read_only(dir.path(), options()).unwrap();
        assert!(narrow.open_segment_files() <= 64);
        narrow.set_max_open_segments(LIMIT);
        let read = read_everything(&narrow.frame("events").unwrap(), || bounded(&narrow));
        assert_eq!(written, expected);
        assert_eq!(read, expected);
        narrow.verify().unwrap();
        bounded(&narrow);
        narrow.set_max_open_segments(1);
        assert!(narrow.open_segment_files() <= 1);
        assert_eq!(read_everything(&narrow.frame("events").unwrap(), || assert!(narrow.open_segment_files() <= 1)), expected);
    }

    /// Readers on several threads while another thread pushes and commits, with fewer open files allowed than segments:
    /// files are closed and reopened under the readers' feet, and every read must still be right.
    #[test]
    fn concurrent_reads_and_commits_with_few_open_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::create(dir.path(), options()).unwrap());
        store.set_max_open_segments(3);
        let frame = store.create_frame("events", schema()).unwrap();
        for id in 0..60 {
            push(&frame, id);
            if id % 3 == 2 {
                store.commit().unwrap();
            }
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<&'static str>();
        let mut threads = Vec::new();
        {
            let (store, tx) = (store.clone(), done_tx.clone());
            threads.push(std::thread::spawn(move || {
                let frame = store.frame("events").unwrap();
                for id in 60..600u64 {
                    assert_eq!(push(&frame, id), id);
                    if id % 4 == 3 {
                        store.commit().unwrap();
                    }
                }
                store.commit().unwrap();
                tx.send("writer").unwrap();
            }));
        }
        for n in 0..4u64 {
            let (store, stop) = (store.clone(), stop.clone());
            threads.push(std::thread::spawn(move || {
                let frame = store.frame("events").unwrap();
                let mut buf = BytesMut::new();
                let mut x = n + 1;
                while !stop.load(Ordering::Relaxed) {
                    let len = frame.len().unwrap();
                    for _ in 0..20 {
                        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                        let row = (x >> 33) % len;
                        assert_eq!(frame.value(row, 0).unwrap(), OwnedValue::U64(row));
                        buf.clear();
                        assert!(frame.write_string(row, 1, &mut buf).unwrap());
                        assert_eq!(&buf[..], msg_of(row).as_bytes());
                    }
                    let k = (x >> 20) % len;
                    let q = Query::new().equals(0, Value::U64(k));
                    assert_eq!(frame.search(&q).unwrap().map(|r| r.unwrap()).collect::<Vec<_>>(), vec![k]);
                    let q = Query::new().range(0, Some(Value::U64(0)), Some(Value::U64(len - 1)));
                    assert!(frame.count(&q).unwrap() >= len);
                }
            }));
        }
        let r = done_rx.recv_timeout(std::time::Duration::from_secs(120));
        stop.store(true, Ordering::Relaxed);
        assert_eq!(r, Ok("writer"), "reads and commits deadlocked");
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(frame.len().unwrap(), 600);
        assert!(store.open_segment_files() <= 3);
        let rows = all_rows(&frame);
        for (id, row) in rows.iter().enumerate() {
            assert_eq!(row[0], OwnedValue::U64(id as u64));
        }
        drop((frame, store));
        let wide = Store::open_read_only(dir.path(), options()).unwrap();
        wide.set_max_open_segments(usize::MAX);
        assert_eq!(all_rows(&wide.frame("events").unwrap()), rows);
    }

    // -----------------------------------------------------------------------------------------------------------------
    // Version 2: mapped pending buffer, live readers, recovery, commit policy (DESIGN.md 14)

    #[cfg(feature = "mmap")]
    /// Rows that exercise the row heap: repeated strings (dedup), long strings that cross chunk files, blobs and nulls.
    fn push_varied(frame: &impl Probe, id: u64) {
        let msg = match id % 5 {
            0 => format!("long {} {}", id, "lorem ipsum dolor sit amet ".repeat(200)),
            1 | 2 => "the same message every time".to_owned(),
            _ => format!("request {} from host-{} took {} ms", id % 13, id % 5, id * 7),
        };
        let data = format!(r#"{{"id":{id},"text":"line\n{}"}}"#, id % 4);
        let blob = vec![id as u8; (id % 3) as usize * 700];
        let score = if id.is_multiple_of(4) { Value::Null } else { Value::F64(id as f64) };
        let msg = if id.is_multiple_of(11) { Value::Null } else { Value::Str(&msg) };
        frame.push_values(&[Value::U64(id), msg, Value::Str(&data), Value::Blob(&blob), score]).unwrap();
    }

    #[cfg(feature = "mmap")]
    /// The bytes of every file of a store that a commit writes (heap, segments, indexes).
    fn committed_files(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n == "heap.bin" || n.ends_with(".seg") || n.ends_with(".idx"))
            .map(|n| (n.clone(), std::fs::read(dir.join(&n)).unwrap()))
            .collect();
        files.sort();
        files
    }

    #[cfg(feature = "mmap")]
    fn pending_files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("p-"))
            .collect();
        names.sort();
        names
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn mapped_and_memory_buffers_write_identical_segments_even_after_recovery() {
        let indexed = || {
            Schema::new(vec![
                Column::new("id", ColumnType::U64).index_equality(),
                Column::new("msg", ColumnType::String).index_words().case_insensitive(),
                Column::new("data", ColumnType::String).json_escapes().index_words(),
                Column::new("blob", ColumnType::Blob),
                Column::new("score", ColumnType::F64),
            ])
            .unwrap()
        };
        let write = |mode: PendingMode, restarts: &[u64]| {
            let dir = tempfile::tempdir().unwrap();
            let options = StoreOptions { pending: mode, ..options() };
            let store = Store::create(dir.path(), options.clone()).unwrap();
            store.create_frame("logs", indexed()).unwrap();
            drop(store);
            let mut from = 0;
            let mut store = None;
            for &to in restarts.iter().chain([&300]) {
                // each writer but the last ends without committing: the next one recovers the pending rows
                drop(store.take());
                let next = Store::open(dir.path(), options.clone()).unwrap();
                assert_eq!(next.recovery().pending_rows, from);
                let frame = next.frame("logs").unwrap();
                for id in from..to {
                    push_varied(&frame, id);
                }
                from = to;
                store = Some(next);
            }
            let store = store.unwrap();
            store.commit().unwrap();
            (committed_files(dir.path()), all_rows(&store.frame("logs").unwrap()), dir)
        };
        let (memory, rows, _a) = write(PendingMode::Memory, &[]);
        let (mapped, mapped_rows, _b) = write(PendingMode::Mapped, &[]);
        assert_eq!(mapped_rows, rows);
        assert!(memory.iter().any(|(n, _)| n.ends_with(".idx")));
        assert_eq!(mapped, memory, "the segment, index and heap files are byte for byte the same");
        // recovery rebuilds the dedup map and the row-heap blocks exactly
        let (recovered, recovered_rows, _c) = write(PendingMode::Mapped, &[1, 77, 150, 151, 299]);
        assert_eq!(recovered_rows, rows);
        assert_eq!(recovered, memory, "the same files after five restarts without commits");
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn a_failed_row_in_mapped_mode_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        push(&frame, 0);
        let words = store.words().word_count();
        let bad = frame.push_row(&[Value::U64(1), Value::Str("brand new words here"), Value::I32(3), Value::Null, Value::Null]);
        assert!(matches!(bad, Err(Error::TypeMismatch { .. })));
        assert!(matches!(frame.push_row(&[Value::U64(1)]), Err(Error::ColumnCount { .. })));
        assert_eq!((frame.len().unwrap(), store.words().word_count()), (1, words));
        push(&frame, 1);
        drop(store);
        let store = Store::open(dir.path(), options()).unwrap();
        let frame = store.frame("logs").unwrap();
        assert_eq!(frame.len().unwrap(), 2);
        assert_eq!(frame.row(1).unwrap()[0], OwnedValue::U64(1));
    }

    both_stores! {
        #[cfg(feature = "mmap")]
        fn a_reader_follows_commits_new_frames_and_a_running_search_keeps_its_snapshot() {
            let dir = tempfile::tempdir().unwrap();
            let store = run!(create_store(dir.path(), options())).unwrap();
            let writer = run!(store.create_frame("indexed", search_schema(true))).unwrap();
            let reader = run!(open_store_read_only(dir.path(), options())).unwrap();
            let frame = run!(reader.frame("indexed")).unwrap();
            for i in 0..40 {
                push_search_row(&writer, i);
            }
            // a search started now sees 40 rows, whatever happens while it runs
            let all = Query::new();
            let mut running = run!(frame.search(&all)).unwrap();
            let first = next_ids(&mut running, 5);
            run!(store.commit()).unwrap();
            for i in 40..50 {
                push_search_row(&writer, i);
            }
            let rest = next_ids(&mut running, usize::MAX);
            assert_eq!([first, rest].concat(), (0..40).collect::<Vec<_>>());
            assert_eq!((run!(frame.len()).unwrap(), run!(frame.pending_rows()).unwrap(), run!(reader.pending_rows()).unwrap()), (50, 10, 10));
            check_search(&frame, "after a commit");
            assert_eq!(run!(frame.row(45)).unwrap(), run!(writer.row(45)).unwrap());
            // a dataframe created after the reader opened
            let late = run!(store.create_frame("late", schema())).unwrap();
            push(&late, 7);
            assert_eq!(run!(reader.frame_names()).unwrap(), ["indexed", "late"]);
            let seen = run!(reader.frame("late")).unwrap();
            assert_eq!(run!(seen.row(0)).unwrap(), run!(late.row(0)).unwrap());
            push(&late, 8);
            run!(store.commit()).unwrap();
            assert_eq!(run!(seen.len()).unwrap(), 2);
            assert_eq!(run!(seen.pending_rows()).unwrap(), 0);
            // words of pending rows are known to the reader
            let w = run!(writer.row(0)).unwrap();
            let OwnedValue::Str(text) = &w[2] else { panic!("text column") };
            let word = text.split(' ').next().unwrap();
            assert!(run!(reader.lookup_word(word)).unwrap().is_some());
            // a reader writes nothing
            assert!(matches!(run!(reader.commit()), Err(Error::ReadOnly)));
            assert!(matches!(run!(reader.commit_if_due()), Err(Error::ReadOnly)));
            assert!(matches!(run!(reader.create_frame("x", schema())).map(drop), Err(Error::ReadOnly)));
            assert!(matches!(seen.push_row(&vec![Value::Null; 5]), Err(Error::ReadOnly)));
        }
    }

    #[test]
    fn rows_sees_rows_pushed_while_it_iterates() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        (0..3).for_each(|id| _ = push(&frame, id));
        let mut rows = frame.rows();
        let ids = |rows: &mut FrameRows<'_>| -> Vec<OwnedValue> { rows.map(|row| row.unwrap()[0].clone()).collect() };
        assert_eq!(ids(&mut rows), [OwnedValue::U64(0), OwnedValue::U64(1), OwnedValue::U64(2)]);
        // at the end it looks again, every time it is asked
        assert!(rows.next().is_none());
        (3..5).for_each(|id| _ = push(&frame, id));
        store.commit().unwrap();
        assert_eq!(ids(&mut rows), [OwnedValue::U64(3), OwnedValue::U64(4)]);
        assert!(rows.next().is_none());
        push(&frame, 5);
        assert_eq!(ids(&mut rows), [OwnedValue::U64(5)]);
    }

    #[test]
    #[cfg(feature = "mmap")]
    fn rows_yields_the_error_of_a_failed_look_at_the_writer() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let writer = store.create_frame("logs", schema()).unwrap();
        let reader = Store::open_read_only(dir.path(), options()).unwrap();
        let frame = reader.frame("logs").unwrap();
        (0..3).for_each(|id| _ = push(&writer, id));
        let mut rows = frame.rows();
        for id in 0..3 {
            assert_eq!(rows.next().unwrap().unwrap()[0], OwnedValue::U64(id));
        }
        // the writer commits, and the manifest the reader then has to read is damaged
        store.commit().unwrap();
        let manifest = dir.path().join("manifest");
        let good = std::fs::read(&manifest).unwrap();
        std::fs::write(&manifest, b"not a manifest").unwrap();
        assert!(matches!(rows.next(), Some(Err(Error::Corrupt(_)))), "the failure is told, the dataframe has not ended");
        assert!(rows.next().is_none() && rows.next().is_none(), "after the error the iteration is over");
        // a new iteration over the repaired folder reads everything
        std::fs::write(&manifest, good).unwrap();
        assert_eq!(frame.rows().filter(|row| row.is_ok()).count(), 3);
    }

    /// The counts and word lookups of a reader that cannot read the writer's state return that error, where they
    /// answered 0 rows, `None`, nothing or the names they had (decision 192).
    #[test]
    #[cfg(feature = "mmap")]
    fn counts_and_lookups_return_the_error_of_a_failed_look_at_the_writer() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let writer = store.create_frame("logs", schema()).unwrap();
        let reader = Store::open_read_only(dir.path(), options()).unwrap();
        let frame = reader.frame("logs").unwrap();
        (0..3).for_each(|id| _ = push(&writer, id));
        assert_eq!((frame.len().unwrap(), frame.pending_rows().unwrap(), frame.is_empty().unwrap()), (3, 3, false));
        assert!(reader.lookup_word("request").unwrap().is_some() && reader.lookup_word("absent").unwrap().is_none());
        store.commit().unwrap();
        let manifest = dir.path().join("manifest");
        let good = std::fs::read(&manifest).unwrap();
        std::fs::write(&manifest, b"not a manifest").unwrap();
        let corrupt = |result: Result<()>| matches!(result, Err(Error::Corrupt(_)));
        assert!(corrupt(frame.len().map(drop)), "not 0 rows");
        assert!(corrupt(frame.is_empty().map(drop)));
        assert!(corrupt(frame.pending_rows().map(drop)));
        assert!(corrupt(reader.pending_rows().map(drop)));
        assert!(corrupt(reader.frame_names().map(drop)), "not the names it had");
        assert!(corrupt(reader.lookup_word("request").map(drop)), "not None");
        assert!(corrupt(reader.words_with_prefix("req", 5).map(drop)), "not an empty list");
        std::fs::write(&manifest, good).unwrap();
        assert_eq!((frame.len().unwrap(), frame.pending_rows().unwrap()), (3, 0));
    }

    #[test]
    fn a_page_is_the_same_slice_of_the_full_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        let rows = 57u64;
        // the last column (`F64`) is null in every fourth row and has ties: (id % 6) / 2
        for id in 0..rows {
            let score = if id % 4 == 0 { Value::Null } else { Value::F64((id % 6) as f64 * 0.5) };
            frame.push_row(&[Value::U64(id), Value::Str("m"), Value::Str("{}"), Value::Blob(&[]), score]).unwrap();
            if id == 30 {
                store.commit().unwrap();
            }
        }
        let n = rows as usize;
        // column 4 is in no order; column 0 (the id) is in row order, which the page takes without a selection
        for (column, descending) in [(4, false), (4, true), (0, false), (0, true)] {
            let key = |id: u64| if column == 0 { Some(id) } else { (!id.is_multiple_of(4)).then(|| ((id % 6) as f64 * 0.5).to_bits()) };
            let mut all: Vec<u64> = (0..rows).collect();
            all.sort_by(|&a, &b| match (key(a), key(b)) {
                (Some(x), Some(y)) => (if descending { y.cmp(&x) } else { x.cmp(&y) }).then(a.cmp(&b)),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => a.cmp(&b),
            });
            for offset in [0, 1, 7, n - 1, n, n + 5] {
                for limit in [0, 1, 7, n, usize::MAX] {
                    let page = Page { order_by: Some(OrderBy { column, descending }), offset, limit };
                    let found = frame.search_page(&Query::new(), &page).unwrap();
                    let expected: Vec<u64> = all.iter().copied().skip(offset).take(limit).collect();
                    assert_eq!(
                        (found.total, found.rows),
                        (rows, expected),
                        "column {column}, offset {offset}, limit {limit}, descending {descending}"
                    );
                }
            }
        }
    }

    #[test]
    fn lookup_word_agrees_with_the_word_table() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        (0..40).for_each(|id| _ = push(&frame, id));
        store.seal().unwrap();
        drop((frame, store));
        let store = Store::open_read_only(dir.path(), options()).unwrap();
        let (words, table) = (store.words(), store.shared.word_table.get().expect("a sealed store has its word table"));
        assert!(words.word_count() > 10);
        for ordinal in 0..words.word_count() {
            let word = words.get(ordinal).unwrap();
            assert_eq!((store.lookup_word(word).unwrap(), table.lookup(words, word)), (Some(ordinal), Some(ordinal)), "{word}");
        }
        for absent in ["", "zz", "reques", "requestx", "Request", "\u{e9}t\u{e9}"] {
            assert_eq!((store.lookup_word(absent).unwrap(), table.lookup(words, absent)), (None, None), "{absent:?}");
        }
    }

    #[test]
    fn heap_records_decode_from_a_committed_length() {
        let first = encode_heap_blocks(&["alpha", "beta"], 1 << 20, 3).unwrap();
        let second = encode_heap_blocks(&["gamma", "delta", "epsilon"], 4, 3).unwrap();
        let file = [HEAP_MAGIC.as_slice(), &first, &second].concat();
        let collect = |records: &[u8], from: u32, words: u32| {
            let mut found = Vec::new();
            decode_heap_records(records, from, words, |ordinal, word| {
                found.push((ordinal, word.to_owned()));
                Ok(())
            })
            .map(|()| found)
        };
        let whole = collect(&file[8..], 0, 5).unwrap();
        assert_eq!(whole.len(), 5);
        // the records after the first commit, numbered from its word count: the same words with the same ordinals
        assert_eq!(collect(&second, 2, 5).unwrap(), whole[2..]);
        assert_eq!(collect(&[], 5, 5).unwrap(), []);
        // a tail that does not start or end where the manifest says is refused
        assert!(matches!(collect(&second, 1, 5), Err(Error::Corrupt("heap word count"))));
        assert!(matches!(collect(&second, 2, 4), Err(Error::Corrupt("heap word count"))));
        assert!(matches!(collect(&second[1..], 2, 5), Err(Error::Corrupt(_))));
    }

    #[test]
    #[cfg(feature = "mmap")]
    fn a_reader_that_missed_commits_reads_only_the_new_words() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let writer = store.create_frame("indexed", search_schema(true)).unwrap();
        (0..10).for_each(|i| push_search_row(&writer, i));
        store.commit().unwrap();
        let fs = TestFs::default();
        let reader = Store::open_read_only_in(fs.clone(), dir.path(), options()).unwrap();
        let frame = reader.frame("indexed").unwrap();
        assert_eq!(frame.len().unwrap(), 10);
        let heap_at_open = reader.shared.committed.load().heap_bytes;
        // two commits with new words while the reader looks at nothing: the epochs that held them are gone
        for round in 1..3u64 {
            let text = format!("zebra{round} quagga{round} okapi{round}");
            writer
                .push_row(&[Value::I64(1000 + round as i64), Value::Str("INFO"), Value::Str(&text), Value::Str("{}"), Value::Null])
                .unwrap();
            store.commit().unwrap();
        }
        let before = fs.state.heap_bytes_read.load(Ordering::SeqCst);
        assert_eq!(before, heap_at_open, "the open read the whole heap");
        assert_eq!(frame.len().unwrap(), 12);
        let heap_now = reader.shared.committed.load().heap_bytes;
        assert!(heap_now > heap_at_open);
        for round in 1..3u64 {
            assert_eq!(frame.count(&Query::new().word(2, &format!("quagga{round}"))).unwrap(), 1);
            assert!(reader.lookup_word(&format!("okapi{round}")).unwrap().is_some());
        }
        assert_eq!(frame.row(11).unwrap(), writer.row(11).unwrap());
        // the manifest and the new end of the heap, not the heap from its start
        let heap_read = fs.state.heap_bytes_read.load(Ordering::SeqCst) - before;
        assert_eq!(heap_read, heap_now - heap_at_open);
    }

    /// A sealed folder of 300 rows of the search schema in 3 segments, with compressed index files.
    fn sealed_search_folder() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("indexed", search_schema(true)).unwrap();
        for i in 0..300 {
            push_search_row(&frame, i);
            if i % 100 == 99 {
                store.commit().unwrap();
            }
        }
        store.seal().unwrap();
        dir
    }

    both_stores! {
        /// Whatever a store is told to keep, its reads and its searches give what the default gives.
        fn results_do_not_depend_on_the_cache() {
            let dir = sealed_search_folder();
            let nothing = CacheOptions { column_blocks: false, row_heap_blocks: false, indexes: IndexCache::OnDemand, store_bytes: Some(0) };
            let settings = [
                ("the default", CacheOptions::default()),
                ("small", CacheOptions::small()),
                ("no kind kept", CacheOptions { column_blocks: false, row_heap_blocks: false, ..CacheOptions::default() }),
                ("a store limit of one block", CacheOptions { store_bytes: Some(4096), ..CacheOptions::default() }),
                ("nothing kept at all", nothing),
            ];
            let reference = Store::open_read_only(dir.path(), options()).unwrap();
            let expected = all_rows(&reference.frame("indexed").unwrap());
            for (label, cache) in settings {
                let store = run!(open_store_read_only(dir.path(), StoreOptions { cache, ..options() })).unwrap();
                let frame = run!(store.frame("indexed")).unwrap();
                for round in 0..2 {
                    check_search(&frame, &format!("{label}, round {round}"));
                    assert_eq!(all_rows(&frame), expected, "{label}, round {round}");
                }
                run!(store.verify()).unwrap();
                if let Some(limit) = cache.store_bytes {
                    // a target passed by at most what one read stores before the next one makes room
                    assert!(store.cached_bytes() <= limit.max(options().cache_bytes.min(1 << 20)), "{label}: {}", store.cached_bytes());
                }
                if label == "nothing kept at all" {
                    assert_eq!(store.cached_bytes(), 0);
                }
            }
        }
    }

    #[test]
    fn the_default_cache_of_a_store_has_a_limit() {
        assert_eq!(CacheOptions::default().store_bytes, Some(256 << 20));
        assert_eq!(StoreOptions::default().cache.store_bytes, Some(CacheOptions::DEFAULT_STORE_BYTES));
        assert!(StoreOptions::default().cache_budget.is_none(), "a budget is shared only when it is given");
    }

    both_stores! {
        /// Stores that share a budget keep no more than it together, and read what a store of its own reads.
        fn stores_of_one_budget_keep_no_more_than_it_together() {
            let dirs = [sealed_search_folder(), sealed_search_folder(), sealed_search_folder()];
            let on_demand = CacheOptions { indexes: IndexCache::OnDemand, store_bytes: None, ..CacheOptions::default() };
            // what one store keeps when it has read everything, with no limit but that of a segment
            let reference = Store::open_read_only(dirs[0].path(), StoreOptions { cache: on_demand, ..options() }).unwrap();
            let expected = all_rows(&reference.frame("indexed").unwrap());
            check_search(&reference.frame("indexed").unwrap(), "the reference");
            let alone = reference.cached_bytes();
            assert!(alone > 4096, "the folder is too small for this test: {alone}");
            // a budget of that much for three such stores
            let budget = CacheBudget::new(alone);
            let shared = StoreOptions { cache: on_demand, cache_budget: Some(budget.clone()), ..options() };
            let mut stores = Vec::new();
            for dir in &dirs {
                stores.push(run!(open_store_read_only(dir.path(), shared.clone())).unwrap());
            }
            for round in 0..2 {
                for (at, store) in stores.iter().enumerate() {
                    let frame = run!(store.frame("indexed")).unwrap();
                    check_search(&frame, &format!("store {at}, round {round}"));
                    assert_eq!(all_rows(&frame), expected, "store {at}, round {round}");
                    let kept: usize = stores.iter().map(|store| store.cached_bytes()).sum();
                    assert_eq!(budget.cached_bytes(), kept, "the budget counts what its stores count");
                    assert!(kept <= alone, "store {at}, round {round}: {kept} bytes kept in a budget of {alone}");
                }
            }
            assert!(budget.cached_bytes() > 0);
            drop(stores);
            assert_eq!(budget.cached_bytes(), 0, "closed stores give the budget back");
        }
    }

    /// Readers of two stores and a writer that commits, in a budget of a few blocks: the segments empty each other all
    /// the time, a commit adds segments meanwhile, and nobody waits for anybody (the cache has no lock). Every read
    /// gives the right row, and at the end the budget holds what its stores hold.
    #[test]
    fn readers_and_a_committing_writer_share_a_small_budget() {
        let sealed = sealed_search_folder();
        let reference = Store::open_read_only(sealed.path(), options()).unwrap();
        let expected = all_rows(&reference.frame("indexed").unwrap());
        let budget = CacheBudget::new(2048);
        let small = StoreOptions {
            cache: CacheOptions { indexes: IndexCache::OnDemand, ..CacheOptions::default() },
            cache_budget: Some(budget.clone()),
            ..options()
        };
        let old = Store::open_read_only(sealed.path(), small.clone()).unwrap();
        let old_frame = old.frame("indexed").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), small).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        const ROWS: u64 = 600;
        let errors = Query::new().equals(1, Value::Str("ERROR"));
        let matches = reference.frame("indexed").unwrap().count(&errors).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for id in 0..ROWS {
                    push(&*frame, id);
                    if id % 40 == 39 {
                        store.commit().unwrap();
                    }
                }
            });
            for reader in 0..3u64 {
                let (frame, old_frame, expected, errors) = (&frame, &old_frame, &expected, &errors);
                scope.spawn(move || {
                    let mut step = reader;
                    while frame.len().unwrap() < ROWS {
                        step += 7;
                        let row = step % 300;
                        assert_eq!(old_frame.row(row).unwrap(), expected[row as usize]);
                        let len = frame.len().unwrap();
                        if len > 0 {
                            assert_eq!(frame.value(step % len, 0).unwrap(), OwnedValue::U64(step % len));
                        }
                        if step % 16 == 0 {
                            assert_eq!(old_frame.count(errors).unwrap(), matches);
                        }
                    }
                });
            }
        });
        store.commit().unwrap();
        assert_eq!(budget.cached_bytes(), store.cached_bytes() + old.cached_bytes());
        // one more read of each, alone: the limit holds again once the threads are gone
        old_frame.row(0).unwrap();
        frame.row(0).unwrap();
        assert!(budget.cached_bytes() <= 2048, "{} bytes kept in a budget of 2048", budget.cached_bytes());
        drop((frame, store, old_frame, old));
        assert_eq!(budget.cached_bytes(), 0);
    }

    #[test]
    fn an_index_on_demand_is_loaded_by_the_first_query_that_needs_it() {
        let dir = sealed_search_folder();
        let on_demand = StoreOptions { cache: CacheOptions { indexes: IndexCache::OnDemand, ..CacheOptions::default() }, ..options() };
        let store = Store::open_read_only(dir.path(), on_demand).unwrap();
        let frame = store.frame("indexed").unwrap();
        assert_eq!(store.cached_bytes(), 0, "the open read no index and no block");
        let errors = Query::new().equals(1, Value::Str("ERROR"));
        let reference = Store::open_read_only(dir.path(), options()).unwrap();
        let expected = reference.frame("indexed").unwrap().count(&errors).unwrap();
        assert!(expected > 0);
        assert_eq!(frame.count(&errors).unwrap(), expected);
        let with_indexes = store.cached_bytes();
        assert!(with_indexes > 0, "the three indexes are held and counted");
        assert_eq!(frame.count(&errors).unwrap(), expected);
        assert_eq!(store.cached_bytes(), with_indexes, "the second query loaded nothing");
        // the index files are read at the first query, not at the open: without them the query fails, the open does not
        for segment in 0..3 {
            std::fs::remove_file(dir.path().join(format!("f0-{segment:06}.idx"))).unwrap();
        }
        assert_eq!(frame.count(&errors).unwrap(), expected, "this store holds its indexes");
        let late = Store::open_read_only(dir.path(), options()).unwrap();
        assert_eq!(late.frame("indexed").unwrap().count(&errors).unwrap(), expected, "a folder without index files is scanned");
    }

    #[test]
    fn a_damaged_index_fails_the_query_not_the_open() {
        let dir = sealed_search_folder();
        let index = dir.path().join("f0-000001.idx");
        let mut bytes = std::fs::read(&index).unwrap();
        let end = bytes.len();
        bytes.truncate(end / 2);
        std::fs::write(&index, &bytes).unwrap();
        // at the open, as before
        assert!(matches!(Store::open_read_only(dir.path(), options()), Err(Error::Corrupt(_))));
        // on demand: the open succeeds, the query that needs the index says what is wrong, every time
        let on_demand = StoreOptions { cache: CacheOptions { indexes: IndexCache::OnDemand, ..CacheOptions::default() }, ..options() };
        let store = Store::open_read_only(dir.path(), on_demand.clone()).unwrap();
        let frame = store.frame("indexed").unwrap();
        let errors = Query::new().equals(1, Value::Str("ERROR"));
        assert!(matches!(frame.count(&errors), Err(Error::Corrupt(_))));
        assert!(matches!(frame.count(&errors), Err(Error::Corrupt(_))));
        assert!(matches!(store.verify(), Err(Error::Corrupt(_))));
        assert_eq!(frame.rows().filter(|row| row.is_ok()).count(), 300, "rows need no index");
        // an index file that disappeared after the open
        std::fs::remove_file(&index).unwrap();
        let store = Store::open_read_only(dir.path(), on_demand).unwrap();
        std::fs::remove_file(dir.path().join("f0-000002.idx")).unwrap();
        assert!(matches!(store.frame("indexed").unwrap().count(&errors), Err(Error::Io(_))));
    }

    // --- 0.5.0: the packed layout (DESIGN.md decisions 181 and 182) ------------------------------------------------

    /// The files of a packed folder, sorted.
    const PACKED_FILES: [&str; 5] = ["heap.bin", "indexes.bin", "lock", "manifest", "segments.bin"];

    fn packed() -> StoreOptions {
        StoreOptions { layout: StoreLayout::Packed, ..options() }
    }

    /// The names of the files of a folder that are not files of pending rows, sorted.
    fn folder_files(dir: &Path) -> Vec<String> {
        let names = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned());
        let mut names: Vec<String> = names.filter(|name| !name.starts_with("p-")).collect();
        names.sort();
        names
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The manifest of a folder of separate files is what 0.4.0 wrote, byte for byte: older versions still open what
    /// this one writes there. The bytes are those of the code before the packed layout.
    #[test]
    fn format_2_is_written_unchanged() {
        let columns =
            vec![Column::new("ts", ColumnType::TimestampMs), Column::new("line", ColumnType::String).index_words().case_insensitive()];
        let segment = |file: &str, rows| SegmentMeta { file: file.into(), rows, place: None };
        let mut manifest = Manifest {
            sealed: true,
            heap_bytes: 1234,
            heap_words: 56,
            frames: vec![FrameMeta {
                name: "logs".into(),
                schema: Schema::new(columns).unwrap(),
                segments: vec![segment("f0-000000.seg", 100), segment("f0-000001.seg", 7)],
                next_segment: 2,
            }],
            epoch: 9,
            store_id: 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10,
            mapped: true,
            pending_dir: "/dev/shm/x".into(),
            pack: None,
        };
        const BEFORE: &str = "4c53514d414e4931020000000101d2040000000000003800000001046c6f6773020274730e0000046c696e65140a0002000000020d66302d3030303030302e73656764000000000000000d66302d3030303030312e736567070000000000000009000000000000000807060504030201100f0e0d0c0b0a09010a2f6465762f73686d2f782e34847018ff9444";
        assert_eq!(hex(&manifest.encode()), BEFORE);
        assert_eq!(Manifest::decode(&manifest.encode()).unwrap(), manifest);
        // the version field is what an older version tests (`version > FORMAT_VERSION`): 2 here, 3 for a packed folder,
        // which 0.4.0 and older therefore refuse with `UnsupportedVersion`
        assert_eq!(manifest.encode()[8..12], 2u32.to_le_bytes());
        let place = |at| PackPlace { segment: Part { offset: at, len: 40 }, index: Part::NONE };
        manifest.frames[0].segments[0].place = Some(place(8));
        manifest.frames[0].segments[1].place = Some(PackPlace { index: Part { offset: 8, len: 12 }, ..place(48) });
        manifest.pack = Some(PackMeta { segments_bytes: 88, indexes_bytes: 30, table: Part { offset: 20, len: 10 } });
        assert_eq!(manifest.encode()[8..12], 3u32.to_le_bytes());
        assert_eq!(Manifest::decode(&manifest.encode()).unwrap(), manifest);
    }

    #[test]
    fn a_packed_folder_has_five_files() {
        let elsewhere = tempfile::tempdir().unwrap();
        let mapped = StoreOptions { pending_dir: Some(elsewhere.path().to_path_buf()), ..packed() };
        for options in [StoreOptions { pending: PendingMode::Memory, ..packed() }, mapped] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::create(dir.path(), options.clone()).unwrap();
            assert_eq!(store.layout(), StoreLayout::Packed);
            assert_eq!(folder_files(dir.path()), PACKED_FILES, "after the create");
            let (a, b) =
                (store.create_frame("indexed", search_schema(true)).unwrap(), store.create_frame("plain", search_schema(false)).unwrap());
            for i in 0..120 {
                push_search_row(&a, i);
                push_search_row(&b, i);
                if i % 20 == 19 {
                    store.commit().unwrap();
                }
            }
            store.seal().unwrap();
            let files: Vec<String> =
                std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            assert_eq!(files.len(), 5, "{files:?}");
            assert_eq!(folder_files(dir.path()), PACKED_FILES);
            let on_disk: u64 = ["manifest", "heap.bin", "segments.bin", "indexes.bin"]
                .iter()
                .map(|f| std::fs::metadata(dir.path().join(f)).unwrap().len())
                .sum();
            assert_eq!(store.disk_bytes().unwrap(), on_disk);
            drop((a, b, store));
            // the layout is the folder's: an open with the other one in its options reads what is there
            let reopened = Store::open_read_only(dir.path(), StoreOptions { layout: StoreLayout::Files, ..options }).unwrap();
            assert_eq!(reopened.layout(), StoreLayout::Packed);
            check_search(&reopened.frame("indexed").unwrap(), "reopened");
            check_search(&reopened.frame("plain").unwrap(), "reopened, plain");
            assert_eq!(reopened.words_with_prefix("us", 2).unwrap(), ["user0", "user1"]);
            reopened.verify().unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Store::create(dir.path(), options()).unwrap().layout(), StoreLayout::Files);
    }

    /// The same rows in both layouts: every part of the pack files is the file of that segment or index in the other
    /// folder, and the table part is its `words.idx`.
    #[test]
    fn both_layouts_hold_the_same_bytes() {
        let write = |options: StoreOptions| {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::create(dir.path(), StoreOptions { pending: PendingMode::Memory, ..options }).unwrap();
            let (a, b) =
                (store.create_frame("indexed", search_schema(true)).unwrap(), store.create_frame("plain", search_schema(false)).unwrap());
            for i in 0..90 {
                push_search_row(&a, i);
                if i < 50 {
                    push_search_row(&b, i);
                }
                if i % 30 == 29 {
                    store.commit().unwrap();
                }
            }
            store.seal().unwrap();
            dir
        };
        for compress_indexes in [true, false] {
            let (files, pack) =
                (write(StoreOptions { compress_indexes, ..options() }), write(StoreOptions { compress_indexes, ..packed() }));
            let read = |dir: &tempfile::TempDir, name: &str| std::fs::read(dir.path().join(name)).unwrap();
            let (segments, indexes) = (read(&pack, "segments.bin"), read(&pack, "indexes.bin"));
            let part = |bytes: &[u8], part: Part| bytes[part.offset as usize..(part.offset + part.len) as usize].to_vec();
            let (there, here) = (read_manifest(files.path()).unwrap(), read_manifest(pack.path()).unwrap());
            let mut parts = 0;
            for (frame_there, frame_here) in there.frames.iter().zip(&here.frames) {
                assert_eq!(frame_there.segments.len(), frame_here.segments.len());
                for (segment_there, segment_here) in frame_there.segments.iter().zip(&frame_here.segments) {
                    assert_eq!((&segment_there.file, segment_there.rows), (&segment_here.file, segment_here.rows));
                    let place = segment_here.place.unwrap();
                    assert_eq!(part(&segments, place.segment), read(&files, &segment_here.file), "{}", segment_here.file);
                    let index = files.path().join(segment_here.file.replace(".seg", ".idx"));
                    match index.exists() {
                        true => assert_eq!(part(&indexes, place.index), std::fs::read(index).unwrap(), "index of {}", segment_here.file),
                        false => assert_eq!(place.index, Part::NONE),
                    }
                    parts += 1;
                }
            }
            assert_eq!(parts, 5, "three segments of one dataframe and two of the other");
            let pack_meta = here.pack.unwrap();
            assert_eq!(part(&indexes, pack_meta.table), read(&files, "words.idx"));
            assert_eq!(
                (pack_meta.segments_bytes, pack_meta.indexes_bytes),
                (segments.len() as u64, indexes.len() as u64),
                "nothing else in the files"
            );
            assert_eq!(read(&files, "heap.bin"), read(&pack, "heap.bin"));
        }
    }

    both_stores! {
        /// A write or rename that fails at any step of a commit or a seal in a packed folder returns the error, loses
        /// no row and leaves the work to the next commit, which writes over what the failed one left in the pack
        /// files: after it they hold the parts of the commits that happened and nothing else.
        fn a_failed_packed_commit_leaves_stale_bytes_that_the_next_overwrites() {
            let commit_steps = ["write heap.bin", "write segments.bin", "write indexes.bin", "write manifest.tmp", "rename manifest"];
            let seal_steps = [&commit_steps[..3], &["write indexes.bin"], &commit_steps[3..]].concat();
            for (seal, pending) in
                [(false, PendingMode::Mapped), (false, PendingMode::Memory), (true, PendingMode::Mapped), (true, PendingMode::Memory)]
            {
                let options = StoreOptions { pending, ..packed() };
                let mut failures = Vec::new();
                for n in 1.. {
                    let label = format!("seal {seal}, {pending:?}, step {n}");
                    let dir = tempfile::tempdir().unwrap();
                    let fs = Fs::default();
                    let store = run!(create_store_in(fs.clone(), dir.path(), options.clone())).unwrap();
                    let frame = run!(store.create_frame("indexed", search_schema(true))).unwrap();
                    (0..40).for_each(|i| push_search_row(&frame, i));
                    run!(store.commit()).unwrap();
                    (40..80).for_each(|i| push_search_row(&frame, i));
                    let expected = all_rows(&frame);
                    let before = read_manifest(dir.path()).unwrap().pack.unwrap();
                    let finish = || if seal { run!(store.seal()) } else { run!(store.commit()) };

                    fs.fail_at(n);
                    let result = finish();
                    let Some(failure) = fs.take_failure() else {
                        result.expect(&label); // past the last step: nothing failed
                        break;
                    };
                    assert!(matches!(&result, Err(Error::Io(e)) if e.to_string() == INJECTED), "{label}: {result:?}");
                    assert_eq!(all_rows(&frame), expected, "{label}: the rows stay readable");
                    check_search(&frame, &label);
                    assert!(store.is_writable(), "{label}");
                    if failure != "rename manifest" {
                        assert_eq!(read_manifest(dir.path()).unwrap().pack.unwrap(), before, "{label}: nothing is committed");
                    }
                    failures.push(failure);
                    finish().expect(&label);
                    assert_eq!(run!(frame.pending_rows()).unwrap(), 0, "{label}");
                    check_search(&frame, &format!("{label}, finished"));
                    drop((frame, store));

                    // what is committed is two segments, two indexes and the table of a seal: the bytes of the commit
                    // that failed are not among them, and no file is longer than what is committed
                    let manifest = read_manifest(dir.path()).unwrap();
                    let pack = manifest.pack.unwrap();
                    let places: Vec<PackPlace> = manifest.frames[0].segments.iter().map(|s| s.place.unwrap()).collect();
                    assert_eq!(places.len(), 2, "{label}");
                    let segments: u64 = places.iter().map(|place| place.segment.len).sum();
                    let indexes: u64 = places.iter().map(|place| place.index.len).sum::<u64>() + pack.table.len;
                    assert_eq!((pack.segments_bytes, pack.indexes_bytes), (8 + segments, 8 + indexes), "{label}");
                    assert_eq!(pack.table != Part::NONE, seal, "{label}");
                    let length = |name: &str| std::fs::metadata(dir.path().join(name)).unwrap().len();
                    assert_eq!((length("segments.bin"), length("indexes.bin")), (pack.segments_bytes, pack.indexes_bytes), "{label}");

                    let reopened = run!(open_store_read_only_in(fs.clone(), dir.path(), options.clone())).expect(&label);
                    let reread = run!(reopened.frame("indexed")).unwrap();
                    assert_eq!(all_rows(&reread), expected, "{label}");
                    check_search(&reread, &format!("{label}, reopened"));
                    run!(reopened.verify()).expect(&label);
                    assert_eq!(reopened.recovery(), RecoveryReport::default(), "{label}");
                }
                let steps = if seal { &seal_steps[..] } else { &commit_steps[..] };
                assert_eq!(failures, steps, "seal {seal}, {pending:?}");
            }
        }
    }

    /// A commit that failed after a longer one leaves bytes above the committed lengths; they are never cut off, and
    /// neither a reopen for writing nor a reader looks at them.
    #[test]
    fn stale_bytes_of_a_pack_file_are_not_part_of_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let fs = TestFs::default();
        let options = StoreOptions { pending: PendingMode::Memory, ..packed() };
        let store = Store::create_in(fs.clone(), dir.path(), options.clone()).unwrap();
        let frame = store.create_frame("indexed", search_schema(true)).unwrap();
        (0..10).for_each(|i| push_search_row(&frame, i));
        store.commit().unwrap();
        (10..200).for_each(|i| push_search_row(&frame, i));
        fs.fail_at(4); // the manifest: both pack files hold the whole commit above their committed lengths
        assert!(store.commit().is_err());
        assert_eq!(fs.take_failure().as_deref(), Some("write manifest.tmp"));
        let committed = read_manifest(dir.path()).unwrap().pack.unwrap();
        let length = |name: &str| std::fs::metadata(dir.path().join(name)).unwrap().len();
        let stale = (length("segments.bin"), length("indexes.bin"));
        assert!(stale.0 > committed.segments_bytes && stale.1 > committed.indexes_bytes, "{stale:?} {committed:?}");
        drop((frame, store)); // the pending rows were in memory: they are gone, the stale bytes are not

        let reader = Store::open_read_only(dir.path(), options.clone()).unwrap();
        assert_eq!(reader.frame("indexed").unwrap().len().unwrap(), 10);
        reader.verify().unwrap();
        let store = Store::open(dir.path(), options).unwrap();
        assert_eq!((length("segments.bin"), length("indexes.bin")), stale, "a pack file is never truncated");
        let frame = store.frame("indexed").unwrap();
        (10..20).for_each(|i| push_search_row(&frame, i));
        store.commit().unwrap(); // shorter than the stale bytes: it lies inside them
        assert_eq!((length("segments.bin"), length("indexes.bin")), stale);
        let now = read_manifest(dir.path()).unwrap().pack.unwrap();
        assert!(now.segments_bytes > committed.segments_bytes && now.segments_bytes < stale.0);
        check_search(&frame, "written over stale bytes");
        check_search(&reader.frame("indexed").unwrap(), "the reader, which does not follow a memory writer, still reads its 10 rows");
        let fresh = Store::open_read_only(dir.path(), packed()).unwrap();
        check_search(&fresh.frame("indexed").unwrap(), "a new reader");
        fresh.verify().unwrap();
        assert_eq!(store.disk_bytes().unwrap(), length("manifest") + length("heap.bin") + stale.0 + stale.1, "the stale end counts");
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn a_killed_packed_writer_is_recovered() {
        let dir = tempfile::tempdir().unwrap();
        drop(Store::create(dir.path(), packed()).unwrap().create_frame("indexed", search_schema(true)).unwrap());
        // the child opens the folder with the default options: the layout is the folder's
        let status = spawn_child("abort", dir.path()).wait().unwrap();
        assert!(!status.success(), "the child aborts");
        let reader = Store::open_read_only(dir.path(), options()).unwrap();
        let seen = reader.frame("indexed").unwrap();
        assert_eq!((reader.layout(), seen.len().unwrap(), seen.pending_rows().unwrap()), (StoreLayout::Packed, 250, 50));
        check_search(&seen, "reader after the crash");
        let store = Store::open(dir.path(), options()).unwrap();
        assert_eq!(store.recovery(), RecoveryReport { pending_rows: 50, pending_files_missing: false });
        let frame = store.frame("indexed").unwrap();
        check_search(&frame, "recovered writer");
        (250..260).for_each(|i| push_search_row(&frame, i));
        store.commit().unwrap();
        check_search(&frame, "recovered and committed");
        check_search(&seen, "the reader followed");
        store.seal().unwrap();
        check_search(&seen, "the reader followed the seal");
        assert_eq!(reader.words_with_prefix("us", 2).unwrap(), ["user0", "user1"]);
        drop((frame, store, seen, reader));
        assert_eq!(folder_files(dir.path()), PACKED_FILES);
    }

    /// An unordered page is a window of the matches in row order, taken while they are counted: the same rows as slicing the
    /// whole result, over segments and the pending rows, for every window that starts or ends on a unit boundary or not.
    #[test]
    fn an_unordered_page_is_a_window_of_the_matches() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", search_schema(true)).unwrap();
        let mut id = 0;
        for batch in [13, 0, 20, 7] {
            (0..batch).for_each(|_| {
                push_search_row(&frame, id);
                id += 1;
            });
            store.commit().unwrap();
        }
        (0..9).for_each(|_| {
            push_search_row(&frame, id);
            id += 1;
        });
        for query in [Query::new().word(2, "request"), Query::new().word(2, "timeout"), Query::new().word(2, "nonexistent")] {
            let all: Vec<u64> = frame.search(&query).unwrap().map(|r| r.unwrap()).collect();
            for offset in [0, 1, 12, 13, 14, 33, 40, 49, 60] {
                for limit in [0, 1, 5, 13, 100] {
                    let page = frame.search_page(&query, &Page { order_by: None, offset, limit }).unwrap();
                    let expected: Vec<u64> = all.iter().copied().skip(offset).take(limit).collect();
                    assert_eq!((page.total, page.rows), (all.len() as u64, expected), "offset {offset} limit {limit}");
                }
            }
        }
    }

    /// A leftover epoch whose header names no counter slots is damaged, not a reason to panic: the open removes it.
    #[test]
    #[cfg(feature = "mmap")]
    fn a_leftover_epoch_header_with_no_slots_does_not_panic_the_open() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        (0..3).for_each(|id| _ = push(&frame, id));
        store.commit().unwrap();
        drop((frame, store));
        let manifest = read_manifest(dir.path()).unwrap();
        let mut header = Vec::new();
        header.extend_from_slice(b"LSQCTR01");
        header.extend_from_slice(&1u32.to_le_bytes()); // format
        header.extend_from_slice(&0u32.to_le_bytes()); // slot count: none
        header.extend_from_slice(&0x0102_0304_0506_0708u64.to_ne_bytes()); // byte order
        header.resize(4096, 0);
        let leftover = dir.path().join(format!("{}.hdr", crate::pending::epoch_prefix(manifest.store_id, manifest.epoch - 1)));
        std::fs::write(&leftover, header).unwrap();
        let store = Store::open(dir.path(), options()).unwrap();
        assert_eq!(store.frame("logs").unwrap().len().unwrap(), 3);
        assert!(!leftover.exists(), "the damaged leftover is removed");
    }

    /// A pending buffer whose counter file is gone (a power loss) has lost its rows, and the report says so: the writable open
    /// creates the file again, which is no sign that it was there.
    #[test]
    #[cfg(feature = "mmap")]
    fn a_missing_frame_counter_is_reported_as_lost_pending_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        (0..10).for_each(|id| _ = push(&frame, id));
        store.commit().unwrap();
        (10..15).for_each(|id| _ = push(&frame, id));
        drop((frame, store));
        let ctr: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().ends_with(".f0.ctr"))
            .collect();
        assert_eq!(ctr.len(), 1, "{ctr:?}");
        std::fs::remove_file(&ctr[0]).unwrap();
        let store = Store::open(dir.path(), options()).unwrap();
        assert_eq!(store.frame("logs").unwrap().len().unwrap(), 10, "the pending rows are lost");
        assert!(store.recovery().pending_files_missing, "{:?}", store.recovery());
        // and a store that lost nothing reports nothing
        let again = dir.path().join("again");
        let store = Store::create(&again, options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        push(&frame, 0);
        drop((frame, store));
        assert!(!Store::open(&again, options()).unwrap().recovery().pending_files_missing);
    }

    /// A commit never writes a manifest that its own decoder refuses: with the numbers used up it fails before it writes
    /// anything, and the folder still opens.
    #[test]
    fn a_commit_refuses_what_would_leave_an_unopenable_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        (0..5).for_each(|id| _ = push(&frame, id));
        store.commit().unwrap();
        drop((frame, store));
        let mut manifest = read_manifest(dir.path()).unwrap();
        manifest.frames[0].next_segment = u32::MAX - 1;
        std::fs::write(dir.path().join("manifest"), manifest.encode()).unwrap();
        let store = Store::open(dir.path(), options()).unwrap();
        let frame = store.frame("logs").unwrap();
        push(&frame, 5);
        assert!(matches!(store.commit(), Err(Error::Corrupt("segment numbers are used up"))));
        drop((frame, store));
        let store = Store::open(dir.path(), options()).unwrap();
        let rows = if cfg!(feature = "mmap") { 6 } else { 5 };
        assert_eq!(store.frame("logs").unwrap().len().unwrap(), rows, "the failed commit lost nothing: the row is in the mapped buffer");
    }

    /// The live epoch of a commit that a crash interrupted lost its files (a power loss): the rows pushed after the freeze are
    /// gone, and the report says so.
    #[test]
    #[cfg(feature = "mmap")]
    fn a_lost_live_epoch_of_an_interrupted_commit_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        (0..10).for_each(|id| _ = push(&frame, id));
        store.commit().unwrap();
        (10..15).for_each(|id| _ = push(&frame, id));
        let _frozen = freeze(&store);
        (15..18).for_each(|id| _ = push(&frame, id));
        drop((frame, store));
        let manifest = read_manifest(dir.path()).unwrap();
        let prefix = format!("p-{:032x}-{}.words.", manifest.store_id, manifest.epoch + 1);
        let words: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.file_name().is_some_and(|name| name.to_string_lossy().starts_with(&prefix)))
            .collect();
        assert!(!words.is_empty(), "{words:?}");
        words.iter().for_each(|file| std::fs::remove_file(file).unwrap());
        let store = Store::open(dir.path(), options()).unwrap();
        assert_eq!(store.recovery(), RecoveryReport { pending_rows: 5, pending_files_missing: true });
        assert_eq!(store.frame("logs").unwrap().len().unwrap(), 15);
    }

    /// A manifest with a correct checksum but impossible values is `Corrupt` when it is decoded: no format 0, no segment
    /// name that leaves the folder, no epoch or segment number that cannot advance.
    #[test]
    fn a_manifest_with_impossible_values_is_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), StoreOptions { pending: PendingMode::Memory, ..options() }).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        (0..5).for_each(|id| _ = push(&frame, id));
        store.commit().unwrap();
        drop((frame, store));
        let good = read_manifest(dir.path()).unwrap();
        assert_eq!(Manifest::decode(&good.encode()).unwrap(), good);
        let refuse = |label: &str, change: fn(&mut Manifest)| {
            let mut manifest = good.clone();
            change(&mut manifest);
            assert!(matches!(Manifest::decode(&manifest.encode()), Err(Error::Corrupt(_))), "{label}");
        };
        for name in ["/etc/hostname", "../x.seg", "a/b.seg", "a\\b.seg", "", "..", "no-suffix"] {
            let mut manifest = good.clone();
            manifest.frames[0].segments[0].file = name.to_owned();
            assert!(matches!(Manifest::decode(&manifest.encode()), Err(Error::Corrupt(_))), "{name:?}");
        }
        refuse("epoch", |m| m.epoch = u64::MAX);
        refuse("next segment", |m| m.frames[0].next_segment = u32::MAX);
        // no format 0
        let mut bytes = good.encode();
        let body = bytes.len() - 8;
        bytes[8..12].copy_from_slice(&0u32.to_le_bytes());
        let sum = xxh3(&bytes[..body], 0);
        bytes[body..].copy_from_slice(&sum.to_le_bytes());
        assert!(matches!(Manifest::decode(&bytes), Err(Error::Corrupt("manifest version"))));
    }

    /// A packed manifest that names a range outside the committed length of its file, or an unknown layout, is refused
    /// when it is decoded: nothing is opened or read by it. The checksum is right in every case.
    #[test]
    fn a_damaged_packed_manifest_is_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), StoreOptions { pending: PendingMode::Memory, ..packed() }).unwrap();
        let frame = store.create_frame("indexed", search_schema(true)).unwrap();
        (0..30).for_each(|i| push_search_row(&frame, i));
        store.seal().unwrap();
        drop((frame, store));
        let good = read_manifest(dir.path()).unwrap();
        let (place, pack) = (good.frames[0].segments[0].place.unwrap(), good.pack.unwrap());
        let case = (dir.path().to_path_buf(), good.clone(), place, pack);
        fn refused(case: &(PathBuf, Manifest, PackPlace, PackMeta), label: &str, change: impl Fn(&mut PackPlace, &mut PackMeta)) {
            let (dir, good, place, pack) = case;
            let mut manifest = good.clone();
            let (mut place, mut pack) = (*place, *pack);
            change(&mut place, &mut pack);
            manifest.frames[0].segments[0].place = Some(place);
            manifest.pack = Some(pack);
            let decoded = Manifest::decode(&manifest.encode());
            assert!(matches!(decoded, Err(Error::Corrupt("manifest pack range"))), "{label}: {decoded:?}");
            std::fs::write(dir.join("manifest"), manifest.encode()).unwrap();
            assert!(matches!(Store::open_read_only(dir, options()), Err(Error::Corrupt("manifest pack range"))), "{label}");
        }
        refused(&case, "a segment past the committed length", |place, _| place.segment.len += 1);
        refused(&case, "a segment inside the magic", |place, _| place.segment.offset = 7);
        refused(&case, "a segment of no bytes", |place, _| place.segment.len = 0);
        refused(&case, "a segment whose end overflows", |place, _| place.segment = Part { offset: u64::MAX - 3, len: 8 });
        refused(&case, "an index past the committed length", |place, pack| place.index.len = pack.indexes_bytes);
        refused(&case, "an index of no bytes at an offset", |place, _| place.index = Part { offset: 9, len: 0 });
        refused(&case, "an index whose end overflows", |place, _| place.index = Part { offset: 8, len: u64::MAX });
        refused(&case, "a table past the committed length", |_, pack| pack.table.offset += 1);
        refused(&case, "a table inside the magic", |_, pack| pack.table = Part { offset: 0, len: 9 });
        refused(&case, "committed lengths that cut the parts off", |_, pack| pack.segments_bytes -= 1);
        refused(&case, "a committed length below the magic", |place, pack| {
            (place.index, pack.table, pack.indexes_bytes) = (Part::NONE, Part::NONE, 7)
        });

        // the layout byte: offset 14, after the magic, the version, the splitter and the sealed flag
        let mut bytes = good.encode();
        bytes[14] = 2;
        let body = bytes.len() - 8;
        let checksum = xxh3(&bytes[..body], 0);
        bytes[body..].copy_from_slice(&checksum.to_le_bytes());
        assert!(matches!(Manifest::decode(&bytes), Err(Error::Corrupt("manifest layout"))));
        // format 3 with the layout of separate files: read as such a folder (this code never writes it)
        let files = Manifest { pack: None, frames: Vec::new(), ..good.clone() };
        assert_eq!(Manifest::decode(&files.encode_with_version(3)).unwrap(), files);
        // and the good one still opens
        std::fs::write(dir.path().join("manifest"), good.encode()).unwrap();
        Store::open_read_only(dir.path(), options()).unwrap().verify().unwrap();
    }

    #[test]
    fn a_short_or_foreign_pack_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let options = StoreOptions { pending: PendingMode::Memory, ..packed() };
        let store = Store::create(dir.path(), options.clone()).unwrap();
        let frame = store.create_frame("indexed", search_schema(true)).unwrap();
        (0..30).for_each(|i| push_search_row(&frame, i));
        store.commit().unwrap();
        (30..40).for_each(|i| push_search_row(&frame, i));
        for name in ["segments.bin", "indexes.bin"] {
            let path = dir.path().join(name);
            let good = std::fs::read(&path).unwrap();
            let opens = || Store::open_read_only(dir.path(), options.clone()).map(drop);
            // shorter than the manifest says: at the open, and at the next commit of the store that is open
            std::fs::write(&path, &good[..good.len() - 1]).unwrap();
            assert!(matches!(opens(), Err(Error::Corrupt("pack file is shorter than the manifest says"))), "{name}");
            assert!(matches!(store.commit(), Err(Error::Corrupt("pack file is shorter than the manifest says"))), "{name}");
            // not a pack file
            let mut foreign = good.clone();
            foreign[0] ^= 1;
            std::fs::write(&path, &foreign).unwrap();
            assert!(matches!(opens(), Err(Error::Corrupt("pack file magic"))), "{name}");
            // gone: the commit does not make a new one, which would start with zeros
            std::fs::remove_file(&path).unwrap();
            assert!(matches!(opens(), Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound), "{name}");
            assert!(matches!(store.commit(), Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound), "{name}");
            assert!(!path.exists(), "{name}");
            std::fs::write(&path, &good).unwrap();
            opens().unwrap();
        }
        // This store still has the `segments.bin` that was removed open, and writes into the one that took its place:
        // what it wrote does not read back, so the commit fails before the manifest and nothing is committed.
        assert!(store.commit().is_err());
        assert_eq!(frame.len().unwrap(), 40, "its rows stay readable");
        drop((frame, store));
        // a store opened on the files that are there now commits as ever
        let store = Store::open(dir.path(), options).unwrap();
        let frame = store.frame("indexed").unwrap();
        assert_eq!(frame.len().unwrap(), 30);
        (30..40).for_each(|i| push_search_row(&frame, i));
        store.commit().unwrap();
        check_search(&frame, "after the pack files came back");
        store.verify().unwrap();
        // a folder of separate files does not look at a file with the name of a pack file
        let plain = tempfile::tempdir().unwrap();
        let store = Store::create(plain.path(), StoreOptions { pending: PendingMode::Memory, ..self::options() }).unwrap();
        std::fs::write(plain.path().join("segments.bin"), b"not a pack").unwrap();
        let frame = store.create_frame("indexed", search_schema(true)).unwrap();
        (0..30).for_each(|i| push_search_row(&frame, i));
        store.seal().unwrap();
        check_search(&Store::open_read_only(plain.path(), self::options()).unwrap().frame("indexed").unwrap(), "separate files");
    }

    both_stores! {
        fn build_indexes_appends_to_a_packed_folder() {
            let dir = tempfile::tempdir().unwrap();
            let unindexed = StoreOptions { indexing: false, ..packed() };
            {
                let store = run!(create_store(dir.path(), unindexed.clone())).unwrap();
                let frame = run!(store.create_frame("indexed", search_schema(true))).unwrap();
                let plain = run!(store.create_frame("plain", search_schema(false))).unwrap();
                for i in 0..100 {
                    push_search_row(&frame, i);
                    push_search_row(&plain, i);
                    if i == 69 {
                        run!(store.commit()).unwrap();
                    }
                }
                run!(store.seal()).unwrap();
                check_search(&frame, "no index yet"); // scans, still correct
            }
            let sealed = read_manifest(dir.path()).unwrap();
            assert!(sealed.frames.iter().flat_map(|f| &f.segments).all(|s| s.place.unwrap().index == Part::NONE));
            // a folder that was sealed by a version that wrote no table part: the table is built too
            let mut bare = sealed.clone();
            bare.pack.as_mut().unwrap().table = Part::NONE;
            std::fs::write(dir.path().join("manifest"), bare.encode()).unwrap();

            let report = run!(build_store_indexes(dir.path(), options())).unwrap();
            assert_eq!(report, IndexReport { segments_indexed: 2, word_table_written: true });
            assert_eq!(folder_files(dir.path()), PACKED_FILES);
            let built = read_manifest(dir.path()).unwrap();
            let indexed = |manifest: &Manifest, frame: usize| manifest.frames[frame].segments.iter().filter(|s| s.place.unwrap().index != Part::NONE).count();
            assert_eq!((indexed(&built, 0), indexed(&built, 1)), (2, 0), "only the dataframe with flagged columns");
            assert!(built.pack.unwrap().indexes_bytes > sealed.pack.unwrap().indexes_bytes && built.pack.unwrap().table != Part::NONE);
            let bytes = std::fs::read(dir.path().join("manifest")).unwrap();
            let again = run!(build_store_indexes(dir.path(), options())).unwrap();
            assert_eq!(again, IndexReport { segments_indexed: 0, word_table_written: false });
            assert_eq!(std::fs::read(dir.path().join("manifest")).unwrap(), bytes, "nothing to add writes nothing");

            let store = run!(open_store_read_only(dir.path(), options())).unwrap();
            let frame = run!(store.frame("indexed")).unwrap();
            check_search(&frame, "indexes built later");
            check_search(&run!(store.frame("plain")).unwrap(), "plain");
            assert!(shared(&store).frames.load()[0].state.load().segments.iter().all(|s| !matches!(s.index, IndexSlot::None)));
            run!(store.verify()).unwrap();
            assert_eq!(run!(store.words_with_prefix("us", 2)).unwrap(), ["user0", "user1"]);
        }
    }

    #[test]
    fn a_writable_store_never_follows() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        assert!(!store.shared.follows.load(Ordering::Acquire) && !frame.follows.load(Ordering::Acquire));
        push(&frame, 0);
        drop((frame, store));
        let store = Store::open(dir.path(), options()).unwrap();
        assert!(!store.frame("logs").unwrap().follows.load(Ordering::Acquire));
    }

    #[test]
    fn a_sealed_reader_takes_a_view_without_its_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        (0..5).for_each(|id| _ = push(&frame, id));
        store.seal().unwrap();
        drop((frame, store));
        let reader = Store::open_read_only(dir.path(), options()).unwrap();
        let frame = reader.frame("logs").unwrap();
        assert!(!frame.follows.load(Ordering::Acquire));
        drop(reader);
        assert_eq!(frame.len().unwrap(), 5);
        assert_eq!(frame.row(4).unwrap()[0], OwnedValue::U64(4));
    }

    #[test]
    #[cfg(feature = "mmap")]
    fn a_follower_stops_following_when_the_writer_seals() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let writer = store.create_frame("logs", schema()).unwrap();
        let reader = Store::open_read_only(dir.path(), options()).unwrap();
        let frame = reader.frame("logs").unwrap();
        assert!(frame.follows.load(Ordering::Acquire), "a reader of a mapped, unsealed store follows");
        (0..7).for_each(|id| _ = push(&writer, id));
        assert_eq!(frame.len().unwrap(), 7);
        store.seal().unwrap();
        assert_eq!(frame.len().unwrap(), 7);
        assert!(!frame.follows.load(Ordering::Acquire) && !reader.shared.follows.load(Ordering::Acquire));
        // the words of the last rows came with the reload that found the store sealed
        assert_eq!(frame.row(6).unwrap(), writer.row(6).unwrap());
        assert_eq!(frame.len().unwrap(), 7);
    }

    both_stores! {
        #[cfg(feature = "mmap")]
        fn commit_if_due_commits_by_rows_bytes_and_age() {
            let dir = tempfile::tempdir().unwrap();
            let policy = CommitPolicy { max_bytes: u64::MAX, max_age: None };
            let store = run!(create_store(dir.path(), StoreOptions { segment_rows: 10, commit_policy: policy, ..options() })).unwrap();
            let frame = run!(store.create_frame("logs", schema())).unwrap();
            for id in 0..9 {
                push(&frame, id);
                assert_eq!(run!(store.commit_if_due()).unwrap(), None);
            }
            push(&frame, 9);
            assert_eq!(run!(store.commit_if_due()).unwrap(), Some(CommitTrigger::Rows));
            assert_eq!(run!(frame.pending_rows()).unwrap(), 0);
            drop((frame, store));

            let by_bytes = StoreOptions { commit_policy: CommitPolicy { max_bytes: 4000, max_age: None }, ..options() };
            let store = run!(open_store(dir.path(), by_bytes)).unwrap();
            let frame = run!(store.frame("logs")).unwrap();
            let mut id = 10;
            let trigger = loop {
                let before = store.pending_bytes();
                push(&frame, id);
                assert!(store.pending_bytes() > before);
                id += 1;
                if let Some(trigger) = run!(store.commit_if_due()).unwrap() {
                    break trigger;
                }
            };
            assert_eq!(trigger, CommitTrigger::Bytes);
            assert_eq!(store.pending_bytes(), 0);
            drop((frame, store));

            let options =
                StoreOptions { commit_policy: CommitPolicy { max_bytes: u64::MAX, max_age: Some(Duration::from_millis(40)) }, ..options() };
            let store = run!(open_store(dir.path(), options.clone())).unwrap();
            assert_eq!(run!(store.commit_if_due()).unwrap(), None, "nothing pending");
            push(&run!(store.frame("logs")).unwrap(), 100);
            assert_eq!(run!(store.commit_if_due()).unwrap(), None, "too young");
            drop(store);
            std::thread::sleep(Duration::from_millis(60));
            // the age of the oldest pending row survives a restart
            let store = run!(open_store(dir.path(), options)).unwrap();
            assert_eq!(run!(store.commit_if_due()).unwrap(), Some(CommitTrigger::Age));
            assert_eq!(run!(store.commit_if_due()).unwrap(), None);
            let reader = run!(open_store_read_only(dir.path(), StoreOptions::default())).unwrap();
            assert!(matches!(run!(reader.commit_if_due()), Err(Error::ReadOnly)));
    }
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn a_format_1_store_is_read_and_upgraded() {
        let dir = tempfile::tempdir().unwrap();
        let memory = StoreOptions { pending: PendingMode::Memory, ..options() };
        {
            let store = Store::create(dir.path(), memory).unwrap();
            let frame = store.create_frame("logs", schema()).unwrap();
            for id in 0..20 {
                push(&frame, id);
            }
            store.commit().unwrap();
        }
        let v1 = read_manifest(dir.path()).unwrap().encode_with_version(1);
        std::fs::write(dir.path().join("manifest"), v1).unwrap();
        let expected = all_rows(&Store::open_read_only(dir.path(), options()).unwrap().frame("logs").unwrap());
        assert_eq!(expected.len(), 20);
        {
            let store = Store::open(dir.path(), options()).unwrap();
            let manifest = read_manifest(dir.path()).unwrap();
            assert!(manifest.mapped && manifest.store_id != 0 && manifest.epoch >= 1, "upgraded to format 2 with a mapped buffer");
            push(&store.frame("logs").unwrap(), 20);
        }
        let store = Store::open(dir.path(), options()).unwrap();
        assert_eq!(store.recovery().pending_rows, 1);
        let rows = all_rows(&store.frame("logs").unwrap());
        assert_eq!((&rows[..20], rows.len()), (&expected[..], 21));
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn switching_the_pending_mode_commits_the_pending_rows() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = Store::create(dir.path(), options()).unwrap();
            let frame = store.create_frame("logs", schema()).unwrap();
            for id in 0..5 {
                push(&frame, id);
            }
        }
        assert!(!pending_files(dir.path()).is_empty());
        {
            let store = Store::open(dir.path(), StoreOptions { pending: PendingMode::Memory, ..options() }).unwrap();
            assert_eq!(store.recovery().pending_rows, 5);
            let frame = store.frame("logs").unwrap();
            assert_eq!((frame.len().unwrap(), frame.pending_rows().unwrap()), (5, 0), "committed when switching");
            assert!(pending_files(dir.path()).is_empty());
            push(&frame, 5);
            store.commit().unwrap();
        }
        let store = Store::open(dir.path(), options()).unwrap();
        assert!(!pending_files(dir.path()).is_empty());
        assert_eq!(store.frame("logs").unwrap().len().unwrap(), 6);
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn a_separate_pending_dir_and_lost_pending_files() {
        let dir = tempfile::tempdir().unwrap();
        let shm = tempfile::tempdir().unwrap();
        let options = StoreOptions { pending_dir: Some(shm.path().to_path_buf()), ..options() };
        {
            let store = Store::create(dir.path(), options.clone()).unwrap();
            let frame = store.create_frame("logs", schema()).unwrap();
            for id in 0..10 {
                push(&frame, id);
            }
            store.commit().unwrap();
            for id in 10..14 {
                push(&frame, id);
            }
        }
        assert!(pending_files(dir.path()).is_empty(), "nothing pending in the store folder");
        assert!(!pending_files(shm.path()).is_empty());
        // a reader finds the pending rows through the manifest, without being told the directory
        let reader = Store::open_read_only(dir.path(), StoreOptions::default()).unwrap();
        assert_eq!(reader.frame("logs").unwrap().len().unwrap(), 14);
        drop(reader);

        // a reboot empties the tmpfs
        for name in pending_files(shm.path()) {
            std::fs::remove_file(shm.path().join(name)).unwrap();
        }
        let reader = Store::open_read_only(dir.path(), StoreOptions::default()).unwrap();
        let seen = reader.frame("logs").unwrap();
        assert_eq!(seen.len().unwrap(), 10);
        let store = Store::open(dir.path(), options).unwrap();
        assert_eq!(store.recovery(), RecoveryReport { pending_rows: 0, pending_files_missing: true });
        let frame = store.frame("logs").unwrap();
        assert_eq!(frame.len().unwrap(), 10);
        push(&frame, 10);
        // the reader picks up the pending files the writer created again
        assert_eq!(seen.len().unwrap(), 11);
        assert_eq!(seen.row(10).unwrap(), frame.row(10).unwrap());
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn old_epoch_files_are_deleted_and_retried() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        push(&frame, 0);
        let id = read_manifest(dir.path()).unwrap().store_id;
        let epoch = read_manifest(dir.path()).unwrap().epoch;
        assert!(pending_files(dir.path()).iter().all(|n| n.starts_with(&crate::pending::epoch_prefix(id, epoch))));
        // a file of an older epoch that could not be deleted before (as on Windows while a reader maps it), and a file of
        // another store sharing the directory
        let stale = dir.path().join(format!("{}.f0.cells.0000", crate::pending::epoch_prefix(id, epoch - 1)));
        let other = dir.path().join(format!("{}.hdr", crate::pending::epoch_prefix(id ^ 1, 7)));
        std::fs::write(&stale, b"x").unwrap();
        std::fs::write(&other, b"x").unwrap();
        store.commit().unwrap();
        let epoch = read_manifest(dir.path()).unwrap().epoch;
        assert!(!stale.exists() && other.exists());
        let ours: Vec<String> =
            pending_files(dir.path()).into_iter().filter(|n| !n.starts_with(&crate::pending::epoch_prefix(id ^ 1, 7))).collect();
        assert!(ours.iter().all(|n| n.starts_with(&format!("{}.", crate::pending::epoch_prefix(id, epoch)))), "{ours:?}");
        store.seal().unwrap();
        let ours: Vec<String> = pending_files(dir.path()).into_iter().filter(|n| n.contains(&format!("{id:032x}"))).collect();
        assert!(ours.is_empty(), "a sealed store has no pending files: {ours:?}");
    }

    // ---- across processes: a child process writes, the test process reads

    #[cfg(feature = "mmap")]
    fn search_ids(frame: &Frame, query: &Query) -> Vec<u64> {
        frame.search(query).unwrap().map(|r| r.unwrap()).collect()
    }

    /// Entry point of the child processes of the cross-process tests; does nothing in a normal test run.
    #[cfg(feature = "mmap")]
    #[test]
    fn child_process_entry() {
        let Ok(spec) = std::env::var("LSQ_STORE_CHILD") else { return };
        let (role, dir) = spec.split_once(':').unwrap();
        let store = Store::open(Path::new(dir), options()).unwrap();
        let frame = store.frame("indexed").unwrap();
        match role {
            "write" => {
                for i in 0..450 {
                    push_search_row(&frame, i);
                    if i % 120 == 119 {
                        store.commit().unwrap();
                    }
                }
                store.seal().unwrap();
            }
            "abort" => {
                for i in 0..250 {
                    push_search_row(&frame, i);
                    if i == 199 {
                        store.commit().unwrap();
                    }
                }
                std::process::abort();
            }
            "hold" => {
                // holds the writer lock until the parent says so
                std::fs::write(Path::new(dir).join("child-ready"), b"").unwrap();
                while !Path::new(dir).join("child-release").exists() {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            other => panic!("unknown child role {other}"),
        }
    }

    #[cfg(feature = "mmap")]
    fn spawn_child(role: &str, dir: &Path) -> std::process::Child {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "store::tests::child_process_entry", "--test-threads=1", "--nocapture"])
            .env("LSQ_STORE_CHILD", format!("{role}:{}", dir.display()))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn a_reader_process_searches_while_a_writer_process_pushes_and_commits() {
        let dir = tempfile::tempdir().unwrap();
        drop(Store::create(dir.path(), options()).unwrap().create_frame("indexed", search_schema(true)).unwrap());
        let reader = Store::open_read_only(dir.path(), options()).unwrap();
        let frame = reader.frame("indexed").unwrap();
        let mut child = spawn_child("write", dir.path());
        type Rule = fn(u64) -> bool;
        let queries: Vec<(Query, Rule)> = vec![
            (Query::new().word(2, "timeout"), |i| i % 4 == 1),
            (Query::new().equals(1, Value::Str("WARN")), |i| i % 3 == 1),
            (Query::new().word_ci(2, "ERROR").range(0, Some(Value::I64(100)), None), |i| i % 3 == 2 && i >= 100),
        ];
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        let (mut checks, mut seen_partial) = (0, false);
        loop {
            assert!(std::time::Instant::now() < deadline, "the writer process did not finish");
            let finished = child.try_wait().unwrap().is_some();
            for (query, rule) in &queries {
                // rows are pushed in order: every match below the length before the search must be there, and nothing
                // past the length after it
                let before = frame.len().unwrap();
                let got = search_ids(frame.as_ref(), query);
                let after = frame.len().unwrap();
                assert!(got.windows(2).all(|w| w[0] < w[1]), "ascending, no duplicates");
                assert!(got.iter().all(|&i| rule(i) && i < after), "only real matches");
                let expected: Vec<u64> = (0..before).filter(|&i| rule(i)).collect();
                assert_eq!(&got[..expected.len().min(got.len())], &expected[..], "no match is missed");
                seen_partial |= before > 0 && before < 450;
                checks += 1;
            }
            if let Some(n) = (!frame.is_empty().unwrap()).then(|| frame.len().unwrap() - 1) {
                assert_eq!(frame.row(n).unwrap()[0], OwnedValue::I64(n as i64));
            }
            if finished {
                break;
            }
        }
        assert!(child.wait().unwrap().success());
        assert!(checks > 3 && seen_partial, "the reader saw the writer at work ({checks} checks)");
        assert_eq!(frame.len().unwrap(), 450);
        check_search(&frame, "after the writer process sealed");
        assert!(!reader.is_writable());
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn a_writer_process_killed_mid_way_loses_no_pushed_row() {
        let dir = tempfile::tempdir().unwrap();
        drop(Store::create(dir.path(), options()).unwrap().create_frame("indexed", search_schema(true)).unwrap());
        let status = spawn_child("abort", dir.path()).wait().unwrap();
        assert!(!status.success(), "the child aborts");
        // a reader sees every pushed row while no writer runs
        let reader = Store::open_read_only(dir.path(), options()).unwrap();
        let seen = reader.frame("indexed").unwrap();
        assert_eq!((seen.len().unwrap(), seen.pending_rows().unwrap()), (250, 50));
        check_search(&seen, "reader after the crash");
        let store = Store::open(dir.path(), options()).unwrap();
        assert_eq!(store.recovery(), RecoveryReport { pending_rows: 50, pending_files_missing: false });
        let frame = store.frame("indexed").unwrap();
        check_search(&frame, "recovered writer");
        for i in 250..260 {
            push_search_row(&frame, i);
        }
        store.commit().unwrap();
        check_search(&frame, "recovered and committed");
        check_search(&seen, "the reader followed");
    }

    // --- 0.2.2: locking (DESIGN.md decisions 122 and 124-131) -----------------------------------------------------------

    /// Every row `0..rows` is there, in order, with the values `push` gave it.
    fn assert_rows(frame: &impl Probe, rows: u64) {
        assert_eq!(frame.row_count(), rows);
        for n in 0..rows {
            let row = frame.read_row(n).unwrap();
            assert_eq!(row[0], OwnedValue::U64(n), "row {n}");
            assert_eq!(row[3], OwnedValue::Blob(vec![n as u8; 4]), "row {n}");
        }
        let hits = frame.ids(&Query::new().equals(0, Value::U64(rows / 2)));
        assert_eq!(hits, if rows > 0 { vec![rows / 2] } else { vec![] });
    }

    #[test]
    fn a_frame_that_outlives_its_store_cannot_write() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let old = store.create_frame("logs", schema()).unwrap();
        push(&old, 0);
        drop(store); // releases the writer lock: the frame must not write any more
        let row = vec![Value::Null; 5];
        assert!(matches!(old.push_row(&row), Err(Error::ReadOnly)));
        let store = Store::open(dir.path(), options()).unwrap();
        let frame = store.frame("logs").unwrap();
        // the row survived in mapped mode only (memory buffers end with their store)
        let kept = if store.shared.options.mapped() { 1 } else { 0 };
        assert_eq!(frame.len().unwrap(), kept);
        push(&frame, kept);
        assert!(matches!(old.push_row(&row), Err(Error::ReadOnly)));
        assert_rows(&frame, kept + 1);
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn another_process_sees_the_writer_lock() {
        let dir = tempfile::tempdir().unwrap();
        drop(Store::create(dir.path(), options()).unwrap().create_frame("indexed", search_schema(true)).unwrap());
        let mut child = spawn_child("hold", dir.path());
        let ready = dir.path().join("child-ready");
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !ready.exists() {
            assert!(std::time::Instant::now() < deadline, "the child did not start");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(Store::open(dir.path(), options()), Err(Error::Locked)));
        assert!(matches!(Store::build_indexes(dir.path(), options()), Err(Error::Locked)));
        std::fs::write(dir.path().join("child-release"), b"").unwrap();
        assert!(child.wait().unwrap().success());
        Store::open(dir.path(), options()).unwrap();
    }

    #[test]
    fn a_seal_releases_the_writer_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), StoreOptions { indexing: false, ..options() }).unwrap();
        let frame = store.create_frame("logs", search_schema(true)).unwrap();
        for i in 0..40 {
            push_search_row(&frame, i);
        }
        assert!(matches!(Store::build_indexes(dir.path(), options()), Err(Error::Locked)));
        store.seal().unwrap();
        // the sealing store is still alive
        let report = Store::build_indexes(dir.path(), options()).unwrap();
        assert_eq!(report.segments_indexed, 1);
        assert!(matches!(Store::open(dir.path(), options()), Err(Error::ReadOnly)));
        assert_eq!(frame.len().unwrap(), 40);
    }

    #[test]
    fn a_poisoned_lock_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::create(dir.path(), options()).unwrap());
        let frame = store.create_frame("logs", schema()).unwrap();
        push(&frame, 0);
        let poisoner = store.clone();
        let _ = std::thread::spawn(move || {
            let _token = poisoner.shared.writer.lock().unwrap();
            panic!("a bug while pushing");
        })
        .join();
        assert!(matches!(frame.push_row(&vec![Value::Null; 5]), Err(Error::Corrupt(crate::sync::POISONED))));
        assert!(matches!(store.commit(), Err(Error::Corrupt(crate::sync::POISONED))));
        assert!(matches!(store.seal(), Err(Error::Corrupt(crate::sync::POISONED))));
        assert!(matches!(store.create_frame("more", schema()), Err(Error::Corrupt(crate::sync::POISONED))));
        assert!(store.is_writable(), "a seal that could not take the token leaves the store as it was");
        // reads do not need the writer token
        assert_rows(&frame, 1);
    }

    /// Readers take no lock that a writer holds while it pushes: with the writer token held by another thread for the
    /// whole time, rows of a segment, of a commit under way and of the pending buffer are read, and searched.
    #[cfg(feature = "mmap")]
    #[test]
    fn readers_never_block_on_a_push() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::create(dir.path(), StoreOptions { pending: PendingMode::Mapped, ..options() }).unwrap());
        let frame = store.create_frame("logs", schema()).unwrap();
        (0..40).for_each(|id| _ = push(&frame, id));
        store.commit().unwrap();
        (40..60).for_each(|id| _ = push(&frame, id));
        let _frozen = freeze(&store); // rows 40..60 are those of a commit under way
        (60..80).for_each(|id| _ = push(&frame, id));
        assert_eq!((frame.len().unwrap(), frame.pending_rows().unwrap()), (80, 40));

        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let store = store.clone();
            std::thread::spawn(move || {
                let _token = store.shared.writer.lock().unwrap();
                held_tx.send(()).unwrap();
                // until the reader is done (or gone)
                let _ = release_rx.recv();
            })
        };
        held_rx.recv().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let reader = {
            let frame = frame.clone();
            std::thread::spawn(move || {
                for n in 0..10_000u64 {
                    // a committed row, a row of the commit under way and a pending row in turn
                    let row = [n % 40, 40 + n % 20, 60 + n % 20][(n % 3) as usize];
                    assert_eq!(frame.row(row).unwrap()[0], OwnedValue::U64(row), "row {row}");
                }
                assert_eq!(frame.value(79, 0).unwrap(), OwnedValue::U64(79));
                assert_eq!(search_ids(&frame, &Query::new().equals(0, Value::U64(65))), [65]);
                assert_eq!((frame.len().unwrap(), frame.pending_rows().unwrap(), frame.pending_bytes() > 0), (80, 40, true));
                done_tx.send(()).unwrap();
            })
        };
        let done = done_rx.recv_timeout(Duration::from_secs(120));
        // a push does wait for the token: it is not through while the token is held
        let pusher = {
            let frame = frame.clone();
            std::thread::spawn(move || push(&frame, 80))
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(!pusher.is_finished(), "a push needs the writer token");
        release_tx.send(()).unwrap();
        assert_eq!(done, Ok(()), "a reader waited for the writer token");
        reader.join().unwrap();
        holder.join().unwrap();
        assert_eq!(pusher.join().unwrap(), 80);
    }

    /// Freezes the pending rows like a commit does, without writing them (a commit stopped between its two steps).
    fn freeze(store: &Store) -> Frozen {
        let s = &store.shared;
        let _gate = s.commit.enter();
        let target = s.pending_target(false).unwrap();
        let mut writer = s.writer.lock().unwrap();
        s.freeze(&mut writer, &target, false, true).unwrap().0
    }

    #[test]
    fn rows_pushed_during_a_commit_go_to_the_next_one() {
        for pending in [PendingMode::Mapped, PendingMode::Memory] {
            if pending == PendingMode::Mapped && !cfg!(feature = "mmap") {
                continue;
            }
            let dir = tempfile::tempdir().unwrap();
            let options = || StoreOptions { pending, ..options() };
            let store = Store::create(dir.path(), options()).unwrap();
            let frame = store.create_frame("logs", schema()).unwrap();
            for id in 0..30 {
                push(&frame, id);
            }
            store.commit().unwrap();
            for id in 30..50 {
                push(&frame, id);
            }
            let reader = Store::open_read_only(dir.path(), options()).unwrap();
            let seen = reader.frame("logs").unwrap();
            let frozen = freeze(&store);
            // the commit is between its steps: pushes go on into the next buffer and every row stays readable
            for id in 50..70 {
                assert_eq!(push(&frame, id), id);
            }
            assert_eq!((frame.pending_rows().unwrap(), store.pending_rows().unwrap()), (40, 40));
            assert_rows(&frame, 70);
            if pending == PendingMode::Mapped {
                // a reader in another store follows the writer into the next epoch
                assert_rows(&seen, 70);
            }
            store.shared.finish(&frozen).unwrap();
            assert_eq!(frame.pending_rows().unwrap(), 20);
            assert_rows(&frame, 70);
            if pending == PendingMode::Mapped {
                assert_rows(&seen, 70);
            }
            store.commit().unwrap();
            assert_rows(&frame, 70);
            drop(store);
            let reopened = Store::open_read_only(dir.path(), options()).unwrap();
            assert_rows(&reopened.frame("logs").unwrap(), 70);
            if pending == PendingMode::Mapped {
                assert_rows(&seen, 70);
            }
        }
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn a_commit_interrupted_between_its_steps_is_finished_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        for id in 0..25 {
            push(&frame, id);
        }
        let _frozen = freeze(&store);
        for id in 25..40 {
            push(&frame, id);
        }
        // a reader opened now finds both epochs
        let reader = Store::open_read_only(dir.path(), options()).unwrap();
        assert_rows(&reader.frame("logs").unwrap(), 40);
        drop((frame, store)); // the process dies before the second step
        let store = Store::open(dir.path(), options()).unwrap();
        assert_eq!(store.recovery().pending_rows, 40);
        let frame = store.frame("logs").unwrap();
        // the frozen rows were committed at open; the later ones are pending
        assert_eq!(frame.pending_rows().unwrap(), 15);
        assert_eq!(read_manifest(dir.path()).unwrap().frames[0].segments.len(), 1);
        assert_rows(&frame, 40);
        assert_rows(&reader.frame("logs").unwrap(), 40);
        for id in 40..45 {
            push(&frame, id);
        }
        store.commit().unwrap();
        assert_rows(&frame, 45);
        // only the files of the current epoch are left
        let epochs: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".hdr"))
            .collect();
        assert_eq!(epochs.len(), 1, "{epochs:?}");
    }

    /// Makes `dir` read-only for the duration of `f`; `false` if the user can write there anyway (root).
    #[cfg(unix)]
    fn with_read_only_dir(dir: &Path, f: impl FnOnce()) -> bool {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let probe = dir.join("probe");
        if std::fs::write(&probe, b"").is_ok() {
            let _ = std::fs::remove_file(&probe);
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            return false;
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
        true
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_commit_keeps_its_rows_and_the_next_commit_finishes_it() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("store");
        let pending_dir = if cfg!(feature = "mmap") { Some(root.path().join("pending")) } else { None };
        let options = || StoreOptions { pending_dir: pending_dir.clone(), ..options() };
        let store = Store::create(&dir, options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        for id in 0..20 {
            push(&frame, id);
        }
        store.commit().unwrap();
        for id in 20..35 {
            push(&frame, id);
        }
        let ran = with_read_only_dir(&dir, || {
            // the segment cannot be created: the commit fails after its freeze
            assert!(store.commit().is_err());
            for id in 35..40 {
                push(&frame, id);
            }
            assert_rows(&frame, 40);
            assert_eq!(frame.pending_rows().unwrap(), 20);
            // a seal that fails is undone
            assert!(store.seal().is_err());
            assert!(store.is_writable());
            push(&frame, 40);
            assert_rows(&frame, 41);
        });
        if !ran {
            return; // root ignores the permissions
        }
        store.commit().unwrap();
        assert_rows(&frame, 41);
        assert_eq!(read_manifest(&dir).unwrap().frames[0].segments.len(), 3);
        store.seal().unwrap();
        drop(store);
        assert_rows(&Store::open_read_only(&dir, options()).unwrap().frame("logs").unwrap(), 41);
    }

    both_stores! {
        /// A store that may keep one segment file open reads the same as one that keeps them all: a reader whose file the
        /// pool closed opens it again.
        fn one_open_segment_file_is_enough() {
            let dir = tempfile::tempdir().unwrap();
            {
                let store = run!(create_store(dir.path(), options())).unwrap();
                let frame = run!(store.create_frame("logs", search_schema(true))).unwrap();
                for segment in 0..6 {
                    (segment * 30..segment * 30 + 30).for_each(|i| push_search_row(&frame, i));
                    run!(store.commit()).unwrap();
                }
                run!(store.seal()).unwrap();
            }
            let store = run!(open_store_read_only(dir.path(), StoreOptions { cache_bytes: 0, ..options() })).unwrap();
            let frame = run!(store.frame("logs")).unwrap();
            assert_eq!((store.max_open_segments(), store.open_segment_files()), (64, 6));
            let expected = all_rows(&frame);
            store.set_max_open_segments(1);
            assert_eq!((store.max_open_segments(), store.open_segment_files()), (1, 1));
            // every row, segment after segment and then jumping between segments, and the searches over all of them
            assert_eq!(all_rows(&frame), expected);
            for row in (0..180).map(|i| (i * 67) % 180) {
                assert_eq!(run!(frame.row(row)).unwrap(), expected[row as usize], "row {row}");
                assert!(store.open_segment_files() <= 1);
            }
            check_search(&frame, "one open file");
            run!(store.verify()).unwrap();
            assert_eq!(store.open_segment_files(), 1);
        }
    }

    both_stores! {
        fn pushes_and_commits_on_other_threads_keep_every_row() {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(run!(create_store(dir.path(), options())).unwrap());
            let frame = run!(store.create_frame("logs", schema())).unwrap();
            let reader = run!(open_store_read_only(dir.path(), options())).unwrap();
            let seen = run!(reader.frame("logs")).unwrap();
            let done = Arc::new(AtomicBool::new(false));
            // two of them: one finds the other at the commit gate and waits there (parked, or as a task)
            let committers: Vec<_> = (0..2)
                .map(|_| {
                    let (store, done) = (store.clone(), done.clone());
                    std::thread::spawn(move || {
                        let mut commits = 0;
                        while !done.load(Ordering::Acquire) {
                            run!(store.commit()).unwrap();
                            commits += 1;
                        }
                        commits
                    })
                })
                .collect();
            let watcher = {
                let (seen, done) = (seen.clone(), done.clone());
                std::thread::spawn(move || {
                    let mut last = 0;
                    while !done.load(Ordering::Acquire) {
                        let len = run!(seen.len()).unwrap();
                        assert!(len >= last, "a reader saw rows disappear");
                        if len > 0 {
                            assert_eq!(run!(seen.row(len - 1)).unwrap()[0], OwnedValue::U64(len - 1));
                        }
                        last = len;
                    }
                })
            };
            for id in 0..1500 {
                assert_eq!(push(&frame, id), id);
            }
            done.store(true, Ordering::Release);
            assert!(committers.into_iter().map(|t| t.join().unwrap()).all(|commits| commits > 0));
            watcher.join().unwrap();
            run!(store.commit()).unwrap();
            assert_rows(&frame, 1500);
            if shared(&store).options.mapped() {
                assert_rows(&seen, 1500);
            }
        }
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn a_reader_that_read_an_outdated_manifest_follows_the_writer() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        push(&frame, 0);
        store.commit().unwrap();
        let outdated = std::fs::read(dir.path().join("manifest")).unwrap();
        push(&frame, 1);
        store.commit().unwrap(); // deletes the pending files the outdated manifest names
        let current = std::fs::read(dir.path().join("manifest")).unwrap();
        // a reader that read the manifest just before that commit and opened its pending files just after
        std::fs::write(dir.path().join("manifest"), &outdated).unwrap();
        let reader = Store::open_read_only(dir.path(), options()).unwrap();
        std::fs::write(dir.path().join("manifest"), &current).unwrap();
        let seen = reader.frame("logs").unwrap();
        push(&frame, 2);
        store.commit().unwrap();
        push(&frame, 3);
        assert_rows(&seen, 4);
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn a_copied_store_with_a_shared_pending_dir_gets_pending_files_of_its_own() {
        let root = tempfile::tempdir().unwrap();
        let shared_dir = root.path().join("shm");
        let options = || StoreOptions { pending_dir: Some(shared_dir.clone()), ..options() };
        let copy_folder = |from: &Path, to: &Path| {
            std::fs::create_dir(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap().flatten() {
                std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
        };
        let (a, b) = (root.path().join("a"), root.path().join("b"));
        let store = Store::create(&a, options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        push(&frame, 0);
        store.commit().unwrap();
        push(&frame, 1);
        // a copy made while the original runs
        copy_folder(&a, &b);
        let copy = Store::open(&b, options()).unwrap();
        assert_eq!(copy.recovery(), RecoveryReport { pending_rows: 0, pending_files_missing: true });
        let copied = copy.frame("logs").unwrap();
        assert_rows(&copied, 1);
        push(&frame, 2);
        push(&copied, 1);
        push(&copied, 2);
        copy.commit().unwrap();
        assert_rows(&frame, 3);
        assert_rows(&copied, 3);
        store.commit().unwrap();
        assert_rows(&frame, 3);
        push(&frame, 3);
        drop((frame, store, copied, copy));

        // the original, not running: a copy of it still does not take its pending rows
        let c = root.path().join("c");
        copy_folder(&a, &c);
        let copy = Store::open(&c, options()).unwrap();
        assert!(copy.recovery().pending_files_missing);
        assert_rows(&copy.frame("logs").unwrap(), 3);
        drop(copy);
        let store = Store::open(&a, options()).unwrap();
        assert_eq!(store.recovery().pending_rows, 1);
        assert_rows(&store.frame("logs").unwrap(), 4);
        drop(store);

        // a moved store keeps its pending rows
        let moved = root.path().join("moved");
        std::fs::rename(&a, &moved).unwrap();
        let store = Store::open(&moved, options()).unwrap();
        assert_eq!(store.recovery(), RecoveryReport { pending_rows: 1, pending_files_missing: false });
        assert_rows(&store.frame("logs").unwrap(), 4);
        store.seal().unwrap();
        // the seal deletes the pending files and the lock file of the store
        let left: Vec<_> = std::fs::read_dir(&shared_dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert!(
            left.iter().all(|n| !n.to_string_lossy().contains(&format!("{:032x}", read_manifest(&moved).unwrap().store_id))),
            "{left:?}"
        );
    }

    /// The error of a write or rename that [`TestFs`] was told to fail.
    const INJECTED: &str = "injected failure";

    /// [`StdFs`] for tests: it counts its reads and writes, remembers the files made through it, and fails one write
    /// or rename on request.
    #[derive(Clone, Default)]
    struct TestFs {
        state: Arc<TestFsState>,
    }

    #[derive(Default)]
    struct TestFsState {
        reads: AtomicU64,
        /// Bytes read from the file `heap.bin` through a blocking handle.
        heap_bytes_read: AtomicU64,
        writes: AtomicU64,
        /// Paths opened with a mode that creates the file, and the targets of renames.
        made: Mutex<std::collections::BTreeSet<PathBuf>>,
        /// Writes and renames left until one fails; 0: none fails.
        countdown: Mutex<u64>,
        /// The one that fails panics instead of returning an error.
        panics: AtomicBool,
        /// The write or rename that failed, as `"<operation> <file name>"`.
        failure: Mutex<Option<String>>,
        /// The names of the files that were synced, in order.
        synced: Mutex<Vec<String>>,
        /// Asynchronous handles only: every read of an open file fails with `WouldBlock`.
        reads_would_block: AtomicBool,
        /// A write or rename (`"<operation> <file name>"`) that reports itself on the first channel and then waits for
        /// the second one before it goes on.
        pause: Mutex<Option<Pause>>,
    }

    /// The step to pause at, the channel that reports it and the channel that lets it go on.
    type Pause = (String, std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

    impl TestFsState {
        /// Counts a write or rename of `path` down, and fails it when it is the one to fail.
        fn step(&self, operation: &str, path: &Path) -> std::io::Result<()> {
            let name = path.file_name().unwrap().to_string_lossy();
            let paused = self.pause.lock().unwrap().take_if(|(step, ..)| *step == format!("{operation} {name}"));
            if let Some((_, reached, go_on)) = paused {
                reached.send(()).unwrap();
                go_on.recv().unwrap();
            }
            let mut left = self.countdown.lock().unwrap();
            let hit = *left == 1;
            *left = left.saturating_sub(1);
            drop(left);
            if hit {
                assert!(!self.panics.load(Ordering::SeqCst), "{INJECTED}: {operation} {name}");
                *self.failure.lock().unwrap() = Some(format!("{operation} {name}"));
                return Err(std::io::Error::other(INJECTED));
            }
            Ok(())
        }
    }

    impl TestFs {
        /// Makes write or rename number `n` from now (from 1) fail.
        fn fail_at(&self, n: u64) {
            *self.state.countdown.lock().unwrap() = n;
        }

        /// The write or rename that failed since the last call, and no further failure.
        fn take_failure(&self) -> Option<String> {
            *self.state.countdown.lock().unwrap() = 0;
            self.state.failure.lock().unwrap().take()
        }

        fn counts(&self) -> (u64, u64) {
            (self.state.reads.load(Ordering::SeqCst), self.state.writes.load(Ordering::SeqCst))
        }

        /// Makes the next `step` (`"<operation> <file name>"`) wait. The receiver tells when it is reached; a send on
        /// the sender lets it go on (to fail, if `fail_at(1)` was called meanwhile).
        fn pause_at(&self, step: &str) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
            let (reached_tx, reached_rx) = std::sync::mpsc::channel();
            let (go_on_tx, go_on_rx) = std::sync::mpsc::channel();
            *self.state.pause.lock().unwrap() = Some((step.to_owned(), reached_tx, go_on_rx));
            (reached_rx, go_on_tx)
        }
    }

    struct TestFile {
        file: crate::fs::StdFile,
        path: PathBuf,
        state: Arc<TestFsState>,
    }

    impl FileHandle for TestFile {
        fn read_exact_at(&self, buf: Vec<u8>, offset: u64) -> std::io::Result<Vec<u8>> {
            self.state.reads.fetch_add(1, Ordering::SeqCst);
            if self.path.file_name().is_some_and(|name| name == "heap.bin") {
                self.state.heap_bytes_read.fetch_add(buf.len() as u64, Ordering::SeqCst);
            }
            self.file.read_exact_at(buf, offset)
        }

        fn write_all_at(&self, data: Vec<u8>, offset: u64) -> std::io::Result<Vec<u8>> {
            self.state.step("write", &self.path)?;
            self.state.writes.fetch_add(1, Ordering::SeqCst);
            self.file.write_all_at(data, offset)
        }

        fn stat(&self) -> std::io::Result<crate::fs::FileStat> {
            self.file.stat()
        }

        fn set_len(&self, len: u64) -> std::io::Result<()> {
            self.file.set_len(len)
        }

        fn sync_all(&self) -> std::io::Result<()> {
            self.state.synced.lock().unwrap().push(self.path.file_name().unwrap().to_string_lossy().into_owned());
            self.file.sync_all()
        }
    }

    impl crate::fs::FsBase for TestFs {
        type File = TestFile;
    }

    impl FileSystem for TestFs {
        fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<TestFile> {
            let file = StdFs.open(path, mode)?;
            if mode != OpenMode::Read {
                self.state.made.lock().unwrap().insert(path.to_path_buf());
            }
            Ok(TestFile { file, path: path.to_path_buf(), state: self.state.clone() })
        }

        fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
            self.state.reads.fetch_add(1, Ordering::SeqCst);
            StdFs.read(path)
        }

        fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.state.step("rename", to)?;
            StdFs.rename(from, to)?;
            self.state.made.lock().unwrap().insert(to.to_path_buf());
            Ok(())
        }

        fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            StdFs.remove_file(path)
        }

        fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
            StdFs.create_dir_all(path)
        }

        fn read_dir(&self, dir: &Path) -> std::io::Result<Vec<std::ffi::OsString>> {
            StdFs.read_dir(dir)
        }

        fn stat(&self, path: &Path) -> std::io::Result<Option<crate::fs::FileStat>> {
            StdFs.stat(path)
        }

        fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
            StdFs.sync_dir(dir)
        }
    }

    /// [`TestFs`] for an [`AsyncStore`]: the same counters, pauses and injected failures, in front of a [`PoolFs`], so the
    /// calls do suspend their task. The controls are those of the `TestFs` it derefs to.
    #[derive(Clone)]
    struct AsyncTestFs {
        controls: TestFs,
        pool: PoolFs<TestPool>,
        /// The test's file system plays the store: it owns the pool that its [`PoolFs`] runs on.
        _owner: Arc<TestPool>,
    }

    impl Default for AsyncTestFs {
        fn default() -> Self {
            let owner = Arc::new(TestPool::new(2));
            Self { controls: TestFs::default(), pool: PoolFs::new((*owner).clone()), _owner: owner }
        }
    }

    impl std::ops::Deref for AsyncTestFs {
        type Target = TestFs;

        fn deref(&self) -> &TestFs {
            &self.controls
        }
    }

    struct AsyncTestFile {
        file: PoolFile<TestPool>,
        path: PathBuf,
        state: Arc<TestFsState>,
    }

    impl AsyncFileHandle for AsyncTestFile {
        async fn read_exact_at(&self, buf: Vec<u8>, offset: u64) -> std::io::Result<Vec<u8>> {
            self.state.reads.fetch_add(1, Ordering::SeqCst);
            if self.state.reads_would_block.load(Ordering::SeqCst) {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            self.file.read_exact_at(buf, offset).await
        }

        async fn write_all_at(&self, data: Vec<u8>, offset: u64) -> std::io::Result<Vec<u8>> {
            self.state.step("write", &self.path)?;
            self.state.writes.fetch_add(1, Ordering::SeqCst);
            self.file.write_all_at(data, offset).await
        }

        async fn stat(&self) -> std::io::Result<crate::fs::FileStat> {
            self.file.stat().await
        }

        async fn set_len(&self, len: u64) -> std::io::Result<()> {
            self.file.set_len(len).await
        }

        async fn sync_all(&self) -> std::io::Result<()> {
            self.state.synced.lock().unwrap().push(self.path.file_name().unwrap().to_string_lossy().into_owned());
            self.file.sync_all().await
        }
    }

    impl crate::fs::FsBase for AsyncTestFs {
        type File = AsyncTestFile;
    }

    impl AsyncFileSystem for AsyncTestFs {
        async fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<AsyncTestFile> {
            let file = self.pool.open(path, mode).await?;
            if mode != OpenMode::Read {
                self.state.made.lock().unwrap().insert(path.to_path_buf());
            }
            Ok(AsyncTestFile { file, path: path.to_path_buf(), state: self.state.clone() })
        }

        async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
            self.state.reads.fetch_add(1, Ordering::SeqCst);
            self.pool.read(path).await
        }

        async fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.state.step("rename", to)?;
            self.pool.rename(from, to).await?;
            self.state.made.lock().unwrap().insert(to.to_path_buf());
            Ok(())
        }

        async fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            self.pool.remove_file(path).await
        }

        async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
            self.pool.create_dir_all(path).await
        }

        async fn read_dir(&self, dir: &Path) -> std::io::Result<Vec<std::ffi::OsString>> {
            self.pool.read_dir(dir).await
        }

        async fn stat(&self, path: &Path) -> std::io::Result<Option<crate::fs::FileStat>> {
            self.pool.stat(path).await
        }

        async fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
            self.pool.sync_dir(dir).await
        }
    }

    both_stores! {
        /// Nothing the store keeps in its folder bypasses its file system, except the lock and the mapped pending files.
        fn a_counting_file_system_sees_every_read_and_write() {
            fn row(frame: &impl Probe, id: u64) -> u64 {
                let msg = format!("request {id} took {} ms on host-{}", id * 7, id % 3);
                frame.push_values(&[Value::U64(id), Value::Str(&msg)]).unwrap()
            }
            fn found(frame: &impl Probe) -> u64 {
                frame.matches(&Query::new().word_ci(1, "REQUEST").equals(0, Value::U64(7)))
            }
            let dir = tempfile::tempdir().unwrap();
            let fs = Fs::default();
            let schema = || {
                Schema::new(vec![
                    Column::new("id", ColumnType::U64).index_equality(),
                    Column::new("msg", ColumnType::String).index_words().case_insensitive(),
                ])
                .unwrap()
            };

            let store = run!(create_store_in(fs.clone(), dir.path(), options())).unwrap();
            let (_, created) = fs.counts();
            assert!(created >= 2, "the heap header and the manifest are written through the file system");
            let frame = run!(store.create_frame("logs", schema())).unwrap();
            (0..50).for_each(|id| _ = row(&frame, id));
            let (_, before) = fs.counts();
            run!(store.commit()).unwrap();
            let (_, after) = fs.counts();
            assert!(after >= before + 4, "a commit writes words, a segment, its index and the manifest: {before} -> {after}");
            (50..60).for_each(|id| _ = row(&frame, id));
            drop((frame, store));

            let store = run!(open_store_in(fs.clone(), dir.path(), options())).unwrap();
            let frame = run!(store.frame("logs")).unwrap();
            // the pending rows are recovered from the mapped files, which the file system does not see
            let recovered = if cfg!(feature = "mmap") { 10 } else { 0 };
            assert_eq!(run!(frame.len()).unwrap(), 50 + recovered);
            (60..70).for_each(|id| _ = row(&frame, id));
            let (before, _) = fs.counts();
            assert_eq!(run!(frame.row(7)).unwrap()[0], OwnedValue::U64(7));
            let (after, _) = fs.counts();
            assert!(after > before, "a row of a segment is read through the file system");
            assert_eq!(found(&frame), 1);
            run!(store.commit()).unwrap();
            row(&frame, 70);
            run!(store.seal()).unwrap();
            drop((frame, store));

            let (before, writes) = fs.counts();
            let store = run!(open_store_read_only_in(fs.clone(), dir.path(), options())).unwrap();
            let frame = run!(store.frame("logs")).unwrap();
            assert_eq!(run!(frame.len()).unwrap(), 61 + recovered);
            assert_eq!(run!(frame.row(60 + recovered)).unwrap()[0], OwnedValue::U64(70));
            assert_eq!(found(&frame), 1);
            assert_eq!(run!(store.lookup_word("request")).unwrap(), store.words().lookup("request"));
            run!(store.verify()).unwrap();
            assert!(run!(store.disk_bytes()).unwrap() > 0);
            let (after, _) = fs.counts();
            assert!(after >= before + 5, "the manifest, the heap and three segments are read: {before} -> {after}");
            assert_eq!(fs.counts().1, writes, "a read-only store writes nothing");
            let report = run!(build_store_indexes_in(fs.clone(), dir.path(), options())).unwrap();
            assert_eq!(report, IndexReport { segments_indexed: 0, word_table_written: false });

            // every file of the folder was made through the file system, except the lock and the pending files
            let made = fs.state.made.lock().unwrap().clone();
            let mut names: Vec<String> =
                std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            names.retain(|name| name != "lock" && !name.starts_with("p-"));
            names.sort();
            let segments = ["f0-000000", "f0-000001", "f0-000002"].iter().flat_map(|s| [format!("{s}.idx"), format!("{s}.seg")]);
            let expected: Vec<String> = segments.chain(["heap.bin", "manifest", "words.idx"].map(String::from)).collect();
            assert_eq!(names, expected);
            for name in &names {
                assert!(made.contains(&dir.path().join(name)), "{name} was not made through the file system");
            }
        }
    }

    /// `heap.bin` is opened in a mode that would create it: a commit must still fail when it is gone, not start a new one.
    #[test]
    fn a_commit_does_not_create_a_missing_heap() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        push(&frame, 0);
        let heap = dir.path().join("heap.bin");
        std::fs::remove_file(&heap).unwrap();
        let result = store.commit();
        assert!(matches!(&result, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound), "{result:?}");
        assert!(!heap.exists());
        assert_eq!(all_rows(&frame).len(), 1);
    }

    both_stores! {
        /// A write or rename that fails at any step of a commit or seal (the heap, the segment, its index, the word table,
        /// the manifest) returns the error, loses no row, and leaves the work to the next commit. Both stores take the
        /// same steps in the same order.
        fn an_injected_write_error_leaves_the_commit_for_the_next_one() {
            let commit_steps = [
                "write heap.bin",
                "write f0-000001.seg",
                "write f0-000001.idx.tmp",
                "rename f0-000001.idx",
                "write manifest.tmp",
                "rename manifest",
            ];
            let seal_steps = [&commit_steps[..4], &["write words.idx.tmp", "rename words.idx"], &commit_steps[4..]].concat();
            for (seal, pending) in
                [(false, PendingMode::Mapped), (false, PendingMode::Memory), (true, PendingMode::Mapped), (true, PendingMode::Memory)]
            {
                let options = StoreOptions { pending, ..options() };
                let mut failures = Vec::new();
                for n in 1.. {
                    let label = format!("seal {seal}, {pending:?}, step {n}");
                    let dir = tempfile::tempdir().unwrap();
                    let fs = Fs::default();
                    let store = run!(create_store_in(fs.clone(), dir.path(), options.clone())).unwrap();
                    let frame = run!(store.create_frame("logs", schema())).unwrap();
                    (0..20).for_each(|id| _ = push(&frame, id));
                    run!(store.commit()).unwrap();
                    (20..40).for_each(|id| _ = push(&frame, id));
                    frame
                        .push_row(&[Value::U64(40), Value::Str("a word the heap does not have yet"), Value::Null, Value::Null, Value::Null])
                        .unwrap();
                    let expected = all_rows(&frame);
                    let finish = || if seal { run!(store.seal()) } else { run!(store.commit()) };

                    fs.fail_at(n);
                    let result = finish();
                    let Some(failure) = fs.take_failure() else {
                        result.expect(&label); // past the last step: nothing failed
                        break;
                    };
                    assert!(matches!(&result, Err(Error::Io(e)) if e.to_string() == INJECTED), "{label}: {result:?}");
                    failures.push(failure);
                    assert_eq!(all_rows(&frame), expected, "{label}: the rows stay readable");
                    assert!(store.is_writable(), "{label}");
                    assert_eq!(frame.push_row(&[Value::U64(41), Value::Null, Value::Null, Value::Null, Value::Null]).expect(&label), 41);
                    finish().expect(&label);
                    assert_eq!(run!(frame.pending_rows()).unwrap(), 0, "{label}");
                    drop((frame, store));

                    let reopened = run!(open_store_read_only_in(fs.clone(), dir.path(), options.clone())).expect(&label);
                    let rows = all_rows(&run!(reopened.frame("logs")).unwrap());
                    assert_eq!(rows.len(), 42, "{label}");
                    assert_eq!(rows[..41], expected[..], "{label}");
                    run!(reopened.verify()).expect(&label);
                    assert_eq!(reopened.recovery(), RecoveryReport::default(), "{label}");
                }
                let steps = if seal { &seal_steps[..] } else { &commit_steps[..] };
                assert_eq!(failures, steps, "seal {seal}, {pending:?}");
            }
        }
    }

    both_stores! {
        /// D10: a seal does not make pushes wait for its file I/O. From its freeze on they are refused; if it fails, the
        /// store is writable again, with every row.
        fn a_failed_seal_leaves_the_store_writable() {
            for pending in [PendingMode::Mapped, PendingMode::Memory] {
                let label = format!("{pending:?}");
                let dir = tempfile::tempdir().unwrap();
                let fs = Fs::default();
                let options = StoreOptions { pending, ..options() };
                let store = Arc::new(run!(create_store_in(fs.clone(), dir.path(), options.clone())).unwrap());
                let frame = run!(store.create_frame("logs", schema())).unwrap();
                (0..20).for_each(|id| _ = push(&frame, id));
                run!(store.commit()).unwrap();
                (20..30).for_each(|id| _ = push(&frame, id));
                let expected = all_rows(&frame);

                let (reached, go_on) = fs.pause_at("write words.idx.tmp");
                let sealer = {
                    let store = store.clone();
                    std::thread::spawn(move || run!(store.seal()))
                };
                reached.recv_timeout(Duration::from_secs(60)).expect("the seal did not get to its word table");
                // The seal is in the middle of its file I/O, and does not hold the writer token over it: a push gets its
                // answer at once, and it is `ReadOnly`.
                assert!(!store.is_writable(), "{label}");
                let refused = frame.push_row(&[Value::U64(30), Value::Null, Value::Null, Value::Null, Value::Null]);
                assert!(matches!(refused, Err(Error::ReadOnly)), "{label}: {refused:?}");
                assert!(shared(&store).writer.try_lock().is_ok(), "{label}: the seal holds the writer token while it writes");
                assert!(matches!(run!(store.commit_if_due()), Ok(None)), "{label}: a seal is a commit under way");
                assert_eq!(all_rows(&frame), expected, "{label}: every row is readable during the seal");
                fs.fail_at(1);
                go_on.send(()).unwrap();
                let result = sealer.join().unwrap();
                assert_eq!(fs.take_failure().as_deref(), Some("write words.idx.tmp"), "{label}");
                assert!(matches!(&result, Err(Error::Io(e)) if e.to_string() == INJECTED), "{label}: {result:?}");

                // undone: writable, the same rows, and the buffers take rows again
                assert!(store.is_writable(), "{label}");
                assert_eq!(all_rows(&frame), expected, "{label}");
                assert_eq!(run!(frame.pending_rows()).unwrap(), 10, "{label}");
                assert_eq!(push(&frame, 30), 30, "{label}");
                assert_eq!(read_manifest(dir.path()).unwrap().frames[0].segments.len(), 1, "{label}: the failed seal committed nothing");
                // a commit, then rows in the next buffer, then the seal: the rows of the failed seal are written once
                run!(store.commit()).unwrap();
                assert_eq!(push(&frame, 31), 31, "{label}");
                run!(store.seal()).unwrap();
                assert!(!store.is_writable(), "{label}");
                assert!(matches!(frame.push_row(&vec![Value::Null; 5]), Err(Error::ReadOnly)), "{label}");
                let rows = all_rows(&frame);
                assert_eq!((rows.len(), &rows[..30]), (32, &expected[..]), "{label}");
                drop((frame, store));
                let reopened = run!(open_store_read_only_in(fs.clone(), dir.path(), options)).expect(&label);
                assert_eq!(all_rows(&run!(reopened.frame("logs")).unwrap()), rows, "{label}");
                run!(reopened.verify()).expect(&label);
                assert_eq!(reopened.recovery(), RecoveryReport::default(), "{label}");
            }
        }
    }

    /// A seal that failed gave its frozen buffers back to the writer. What they hold for their segment (the row-heap
    /// block starts) is taken again at the next freeze: the files are those of a store whose seal never failed.
    #[cfg(feature = "mmap")]
    #[test]
    fn a_seal_that_failed_does_not_change_what_is_written_later() {
        let options = || StoreOptions { pending: PendingMode::Mapped, ..options() };
        let (failed, reference) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let fs = TestFs::default();
        let store = Store::create_in(fs.clone(), failed.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        (0..20).for_each(|id| push_varied(&frame, id));
        store.commit().unwrap();
        (20..30).for_each(|id| push_varied(&frame, id));
        fs.fail_at(5);
        assert!(store.seal().is_err());
        assert_eq!(fs.take_failure().as_deref(), Some("write words.idx.tmp"));
        (30..60).for_each(|id| push_varied(&frame, id));
        store.seal().unwrap();

        let store = Store::create(reference.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        (0..20).for_each(|id| push_varied(&frame, id));
        store.commit().unwrap();
        (20..60).for_each(|id| push_varied(&frame, id));
        store.seal().unwrap();
        let (got, expected) = (committed_files(failed.path()), committed_files(reference.path()));
        assert_eq!(got.iter().map(|(name, _)| name).collect::<Vec<_>>(), expected.iter().map(|(name, _)| name).collect::<Vec<_>>());
        for ((name, got), (_, expected)) in got.iter().zip(&expected) {
            assert!(got == expected, "{name} differs after a seal that failed");
        }
    }

    both_stores! {
        /// A commit that panics leaves the gate open, but may have switched part of the state over: later commits are
        /// errors, as with the poisoned commit lock that the gate replaced. Reads go on.
        fn a_commit_that_panicked_is_an_error_afterwards() {
            let dir = tempfile::tempdir().unwrap();
            let fs = Fs::default();
            let store = run!(create_store_in(fs.clone(), dir.path(), options())).unwrap();
            let frame = run!(store.create_frame("logs", schema())).unwrap();
            (0..10).for_each(|id| _ = push(&frame, id));
            fs.state.panics.store(true, Ordering::SeqCst);
            fs.fail_at(2);
            let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run!(store.commit())));
            assert!(panicked.is_err(), "the file system panicked in the commit");
            fs.state.panics.store(false, Ordering::SeqCst);
            fs.take_failure();
            for result in [run!(store.commit()), run!(store.seal()), run!(store.create_frame("more", schema())).map(|_| ())] {
                assert!(matches!(result, Err(Error::Corrupt(crate::sync::POISONED))), "{result:?}");
            }
            assert!(matches!(run!(store.commit_if_due()), Ok(None) | Err(Error::Corrupt(crate::sync::POISONED))));
            assert_eq!(all_rows(&frame).len(), 10, "the rows stay readable");
            drop((frame, store));
            // the panic came before the manifest: the rows are still pending for the next writer (in mapped files)
            let reopened = run!(open_store_in(fs, dir.path(), options())).unwrap();
            let rows = if cfg!(feature = "mmap") { 10 } else { 0 };
            assert_eq!(all_rows(&run!(reopened.frame("logs")).unwrap()).len(), rows);
            run!(reopened.commit()).unwrap();
        }
    }

    /// B1: the heap file of a new store is synced before the manifest that names its bytes is written.
    #[test]
    fn a_new_store_syncs_its_heap_before_its_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let fs = TestFs::default();
        let store = Store::create_in(fs.clone(), dir.path(), options()).unwrap();
        let synced = fs.state.synced.lock().unwrap().clone();
        assert_eq!(synced, ["heap.bin", "manifest.tmp"], "what is synced, in order");
        drop(store);
        assert!(Store::open_in(fs, dir.path(), options()).is_ok());
    }

    /// B2: a heap file that lost its end is damaged. A commit must not fill the gap with zeros and append to it.
    #[test]
    fn a_commit_does_not_extend_a_heap_that_is_too_short() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        push(&frame, 0);
        store.commit().unwrap();
        push(&frame, 1);
        frame.push_row(&[Value::U64(2), Value::Str("a word the heap does not have yet"), Value::Null, Value::Null, Value::Null]).unwrap();
        let heap = dir.path().join("heap.bin");
        let committed = read_manifest(dir.path()).unwrap().heap_bytes;
        assert!(committed > 12, "the first commit put words into the heap");
        let short = committed - 5;
        std::fs::OpenOptions::new().write(true).open(&heap).unwrap().set_len(short).unwrap();

        let result = store.commit();
        assert!(matches!(result, Err(Error::Corrupt("heap file is shorter than the manifest says"))), "{result:?}");
        assert_eq!(std::fs::metadata(&heap).unwrap().len(), short, "the damaged file is left as it is");
        assert_eq!(read_manifest(dir.path()).unwrap().heap_bytes, committed, "nothing was committed");
        // the rows are in memory and stay readable; the commit stays undone however often it is tried
        assert_eq!(all_rows(&frame).len(), 3);
        assert!(matches!(store.commit(), Err(Error::Corrupt(_))));
        assert_eq!(std::fs::metadata(&heap).unwrap().len(), short);
    }

    // ---- the asynchronous store (0.4.0) ---------------------------------------------------------------------------------

    /// D5: with [`PoolFs`] every future of the asynchronous store, of its dataframes and of their cursors is `Send`, so
    /// that a multi-threaded runtime can move the tasks that hold them. A compile-time fact; nothing here is polled.
    #[test]
    fn async_futures_are_send() {
        fn is_send<T: Send>(_: &T) {}
        fn is_send_and_sync<T: Send + Sync>() {}
        type TestFs = PoolFs<TestPool>;
        is_send_and_sync::<AsyncStore<TestFs>>();
        is_send_and_sync::<AsyncFrame<TestFs>>();
        is_send_and_sync::<AsyncRowIds<'static, TestFs>>();
        is_send_and_sync::<AsyncFrameRows<'static, TestFs>>();

        let dir = tempfile::tempdir().unwrap();
        let owner = Arc::new(TestPool::new(2));
        let (path, fs) = (dir.path().join("store"), PoolFs::new((*owner).clone()));
        is_send(&AsyncStore::create((*owner).clone(), &path, options()));
        is_send(&AsyncStore::open((*owner).clone(), &path, options()));
        is_send(&AsyncStore::open_read_only((*owner).clone(), &path, options()));
        is_send(&AsyncStore::build_indexes((*owner).clone(), &path, options()));
        is_send(&AsyncStore::create_in(fs.clone(), &path, options()));
        is_send(&AsyncStore::open_in(fs.clone(), path.clone(), options()));
        is_send(&AsyncStore::open_read_only_in(fs.clone(), path.as_path(), options()));
        is_send(&AsyncStore::build_indexes_in(fs, &path, options()));
        assert!(!path.exists(), "a future that is not polled does nothing");

        let store = block_on(AsyncStore::create((*owner).clone(), &path, options())).0.unwrap();
        is_send(&store.create_frame("other", schema()));
        is_send(&store.frame("logs"));
        is_send(&store.frame_names());
        is_send(&store.pending_rows());
        is_send(&store.commit_if_full());
        is_send(&store.commit_if_due());
        is_send(&store.commit());
        is_send(&store.seal());
        is_send(&store.lookup_word("word"));
        is_send(&store.words_with_prefix("w", 1));
        is_send(&store.verify());
        is_send(&store.disk_bytes());

        let frame = block_on(store.create_frame("logs", schema())).0.unwrap();
        let (query, page, mut out) = (Query::new().word(1, "request"), Page { order_by: None, offset: 0, limit: 1 }, BytesMut::new());
        is_send(&frame.len());
        is_send(&frame.is_empty());
        is_send(&frame.pending_rows());
        is_send(&frame.row(0));
        is_send(&frame.value(0, 0));
        is_send(&frame.write_string(0, 1, &mut out));
        is_send(&frame.search(&query));
        is_send(&frame.count(&query));
        is_send(&frame.search_page(&query, &page));
        let mut ids = block_on(frame.search(&query)).0.unwrap();
        is_send(&ids.next());
        let mut rows = frame.rows();
        is_send(&rows.next());
        assert_eq!(block_on(store.frame_names()).0.unwrap(), ["logs"], "none of the futures above ran");
    }

    /// The reader of segment `n` of the first dataframe of a store.
    fn segment_reader<F: FsBase>(shared: &Shared<F>, n: usize) -> Arc<Segment<F>> {
        shared.frames.load()[0].state.load().segments[n].clone()
    }

    /// D6: a read of an asynchronous store runs over the blocks it has, loads the first one it misses and runs again. It
    /// ends after at most one round more than the segment has blocks, also when the cache keeps nothing, and gives what
    /// the blocking store gives on the same folder.
    #[test]
    fn a_miss_is_loaded_and_retried() {
        /// A store to open for one call, so that the call finds nothing read yet.
        struct Fresh<'a> {
            fs: &'a AsyncTestFs,
            dir: &'a Path,
            options: &'a StoreOptions,
            name: &'a str,
        }
        /// The rounds and the file reads of `call` on a store that has read nothing yet, and the blocks of the segment.
        fn cold(fresh: &Fresh<'_>, call: impl Fn(&AsyncFrame<AsyncTestFs>)) -> (u64, u64, u64) {
            let store = block_on(AsyncStore::open_read_only_in(fresh.fs.clone(), fresh.dir, fresh.options.clone())).0.unwrap();
            let frame = block_on(store.frame(fresh.name)).0.unwrap();
            let id = usize::from(fresh.name == "plain");
            let segment = store.store.shared.frames.load()[id].state.load().segments[0].clone();
            let (rounds, reads) = (segment.reader.evaluations.load(Ordering::Relaxed), fresh.fs.counts().0);
            call(&frame);
            let rounds = segment.reader.evaluations.load(Ordering::Relaxed) - rounds;
            (rounds, fresh.fs.counts().0 - reads, segment.reader.block_count() as u64)
        }
        let dir = tempfile::tempdir().unwrap();
        {
            let store = Store::create(dir.path(), options()).unwrap();
            let (indexed, plain) =
                (store.create_frame("indexed", search_schema(true)).unwrap(), store.create_frame("plain", search_schema(false)).unwrap());
            for i in 0..200 {
                push_search_row(&indexed, i);
                push_search_row(&plain, i);
            }
            store.seal().unwrap();
        }
        let blocking = Store::open_read_only(dir.path(), options()).unwrap();
        for cache_bytes in [crate::segment::DEFAULT_CACHE_BYTES, 0] {
            for name in ["indexed", "plain"] {
                let label = format!("{name}, a cache of {cache_bytes} bytes");
                let fs = AsyncTestFs::default();
                let async_options = StoreOptions { cache_bytes, ..options() };
                let open = || block_on(AsyncStore::open_read_only_in(fs.clone(), dir.path(), async_options.clone()));
                let expected = blocking.frame(name).unwrap();
                let id = usize::from(name == "plain");
                let fresh = Fresh { fs: &fs, dir: dir.path(), options: &async_options, name };

                // one row: its five column blocks and the row-heap blocks of its three strings, each loaded alone
                let (rounds, reads, blocks) = cold(&fresh, |frame| {
                    assert_eq!(block_on(frame.row(123)).0.unwrap(), expected.row(123).unwrap(), "{label}");
                });
                assert!((2..=5 + 3 + 1).contains(&rounds) && rounds <= blocks + 1, "{label}: {rounds} rounds for a row");
                assert_eq!(reads, rounds - 1, "{label}: every round but the last ends with the read of one block");

                // a value and a text, each of one column
                let (rounds, ..) = cold(&fresh, |frame| {
                    assert_eq!(block_on(frame.value(77, 2)).0.unwrap(), expected.value(77, 2).unwrap(), "{label}");
                });
                assert_eq!(rounds, 3, "{label}: a column block, a row-heap block, and the round that has both");
                let (rounds, ..) = cold(&fresh, |frame| {
                    let (mut got, mut want) = (BytesMut::from(&b"kept "[..]), BytesMut::from(&b"kept "[..]));
                    assert!(block_on(frame.write_string(77, 2, &mut got)).0.unwrap() && expected.write_string(77, 2, &mut want).unwrap());
                    assert_eq!(got, want, "{label}: what a round that missed wrote is not left behind");
                });
                assert_eq!(rounds, 3, "{label}");

                // queries: every case of the ground truth, each on a store that has read nothing
                for (case, query, ids) in cases(200) {
                    let (rounds, reads, blocks) = cold(&fresh, |frame| {
                        assert_eq!(frame.ids(&query), ids, "{label}: {case}");
                        assert_eq!(frame.ids(&query), expected.ids(&query), "{label}: {case}");
                    });
                    assert!(rounds >= 2, "{label}: {case}: two searches, at least a round each");
                    assert!(rounds <= 2 * (blocks + 1), "{label}: {case}: {rounds} rounds for two searches of {blocks} blocks");
                    assert!(reads <= 2 * blocks, "{label}: {case}: {reads} reads of {blocks} blocks");
                    let (rounds, reads, blocks) =
                        cold(&fresh, |frame| assert_eq!(frame.matches(&query), ids.len() as u64, "{label}: {case}"));
                    assert!(rounds <= blocks + 1 && reads <= blocks, "{label}: {case}: {rounds} rounds, {reads} reads, {blocks} blocks");
                    if name == "plain" && case == "word timeout" {
                        // a scan of a text column: the blocks of its cells, then every row-heap block it needs at once
                        // (found by one round that skips what it cannot read), then the round that has them all
                        assert!(rounds == 3 && reads > 12, "{label}: {case}: {rounds} rounds, {reads} reads");
                    }
                }

                // a sorted page reads the sort column of the segment in one go
                let page = Page { order_by: Some(OrderBy { column: 4, descending: true }), offset: 3, limit: 20 };
                let (rounds, ..) = cold(&fresh, |frame| {
                    let got = block_on(frame.search_page(&Query::new(), &page)).0.unwrap();
                    assert_eq!(got, expected.search_page(&Query::new(), &page).unwrap(), "{label}");
                });
                assert_eq!(rounds, 3, "{label}: one round of the search, then the sort column and the round that has it");

                // with a cache the second call reads nothing and needs one round
                if cache_bytes > 0 {
                    let store = open().0.unwrap();
                    let frame = block_on(store.frame(name)).0.unwrap();
                    let segment = store.store.shared.frames.load()[id].state.load().segments[0].clone();
                    let query = Query::new().word(2, "timeout");
                    let first = (frame.ids(&query), block_on(frame.row(5)).0.unwrap());
                    let (rounds, reads) = (segment.reader.evaluations.load(Ordering::Relaxed), fs.counts().0);
                    let (again, waits) = block_on(async { (frame.count(&query).await.unwrap(), frame.row(5).await.unwrap()) });
                    assert_eq!((again.0, again.1), (first.0.len() as u64, first.1), "{label}");
                    assert_eq!(segment.reader.evaluations.load(Ordering::Relaxed) - rounds, 2, "{label}: one round per call");
                    assert_eq!((fs.counts().0 - reads, waits), (0, 0), "{label}: nothing is read and nothing is waited for");
                }
            }
        }
    }

    /// An error of the file system with the kind that marks a missing block inside the read path is an error like any
    /// other: it is returned at once and the read is not run again.
    #[test]
    fn a_would_block_error_of_the_file_system_is_returned() {
        let dir = tempfile::tempdir().unwrap();
        let fs = AsyncTestFs::default();
        let store = block_on(AsyncStore::create_in(fs.clone(), dir.path(), options())).0.unwrap();
        let frame = block_on(store.create_frame("plain", search_schema(false))).0.unwrap();
        (0..100).for_each(|i| push_search_row(&frame, i));
        block_on(store.commit()).0.unwrap();
        let segment = segment_reader(&store.store.shared, 0);
        let rounds = || segment.reader.evaluations.load(Ordering::Relaxed);
        let would_block = |result: Result<()>| matches!(&result, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock);
        let query = Query::new().word(2, "timeout");

        fs.state.reads_would_block.store(true, Ordering::SeqCst);
        let (before, reads) = (rounds(), fs.counts().0);
        assert!(would_block(block_on(frame.row(3)).0.map(drop)));
        assert!(would_block(block_on(frame.value(3, 2)).0.map(drop)));
        assert!(would_block(block_on(frame.write_string(3, 2, &mut BytesMut::new())).0.map(drop)));
        assert!(would_block(block_on(frame.count(&query)).0.map(drop)));
        let page = Page { order_by: Some(OrderBy { column: 0, descending: false }), offset: 0, limit: 5 };
        assert!(would_block(block_on(frame.search_page(&query, &page)).0.map(drop)));
        let mut ids = block_on(frame.search(&query)).0.unwrap();
        assert!(would_block(block_on(ids.next()).0.unwrap().map(drop)));
        assert!(block_on(ids.next()).0.is_none(), "a search ends at its error");
        assert!(would_block(block_on(store.verify()).0));
        assert_eq!(rounds() - before, 6, "one round for each of the six reads: none was run again");
        assert_eq!(fs.counts().0 - reads, 8, "each read asked the file once (and verify the manifest and the heap)");

        // nothing of the failed reads stays: the same calls work once the file system does
        fs.state.reads_would_block.store(false, Ordering::SeqCst);
        assert_eq!(block_on(frame.row(3)).0.unwrap()[0], OwnedValue::I64(3));
        assert_eq!(block_on(frame.count(&query)).0.unwrap(), 25);
        block_on(store.verify()).0.unwrap();
    }

    /// The format does not depend on the store that wrote it: the same rows and commits through an [`AsyncStore`] and
    /// through a [`Store`] give the same bytes in every committed file (the manifests differ in the store id only), with
    /// either pending buffer, with and without index files, and each store reads the folder of the other.
    #[test]
    fn async_and_blocking_stores_write_identical_files() {
        let committed = |dir: &Path| -> Vec<(String, Vec<u8>)> {
            let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n == "heap.bin" || n.ends_with(".seg") || n.ends_with(".idx"))
                .map(|n| (n.clone(), std::fs::read(dir.join(&n)).unwrap()))
                .collect();
            files.sort();
            files
        };
        let variants = [
            StoreOptions { pending: PendingMode::Mapped, ..options() },
            StoreOptions { pending: PendingMode::Memory, ..options() },
            StoreOptions { indexing: false, compress_indexes: false, ..options() },
            StoreOptions { compress_indexes: false, block_rows: 7, row_heap_block_bytes: 100, ..options() },
        ];
        for (n, options) in variants.into_iter().enumerate() {
            let (sync_dir, async_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            fn fill(rows: std::ops::Range<u64>, logs: &impl Probe, search: &impl Probe) {
                for id in rows {
                    push(logs, id);
                    push_search_row(search, id);
                }
            }
            {
                let store = Store::create(sync_dir.path(), options.clone()).unwrap();
                let (logs, search) =
                    (store.create_frame("logs", schema()).unwrap(), store.create_frame("search", search_schema(true)).unwrap());
                fill(0..70, &logs, &search);
                store.commit().unwrap();
                fill(70..100, &logs, &search);
                store.commit().unwrap();
                push(&logs, 1000); // a commit with rows in one dataframe only
                store.commit().unwrap();
                fill(100..130, &logs, &search);
                store.seal().unwrap();
            }
            {
                let store = block_on(AsyncStore::create(TestPool::new(2), async_dir.path(), options.clone())).0.unwrap();
                let logs = block_on(store.create_frame("logs", schema())).0.unwrap();
                let search = block_on(store.create_frame("search", search_schema(true))).0.unwrap();
                fill(0..70, &logs, &search);
                block_on(store.commit()).0.unwrap();
                fill(70..100, &logs, &search);
                block_on(store.commit()).0.unwrap();
                push(&logs, 1000);
                block_on(store.commit()).0.unwrap();
                fill(100..130, &logs, &search);
                block_on(store.seal()).0.unwrap();
            }
            let (expected, got) = (committed(sync_dir.path()), committed(async_dir.path()));
            let names = |files: &[(String, Vec<u8>)]| files.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>();
            assert_eq!(names(&got), names(&expected), "variant {n}");
            assert!(expected.len() >= if options.indexing { 14 } else { 9 }, "variant {n}: {:?}", names(&expected));
            for ((name, got), (_, expected)) in got.iter().zip(&expected) {
                assert!(got == expected, "variant {n}: {name} differs between the asynchronous and the blocking store");
            }
            let (mut theirs, mut ours) = (read_manifest(async_dir.path()).unwrap(), read_manifest(sync_dir.path()).unwrap());
            assert_ne!(theirs.store_id, ours.store_id);
            (theirs.store_id, ours.store_id) = (0, 0);
            assert_eq!(theirs, ours, "variant {n}");

            // each reads what the other wrote
            let blocking = Store::open_read_only(async_dir.path(), options.clone()).unwrap();
            let asynchronous = block_on(AsyncStore::open_read_only(TestPool::new(2), sync_dir.path(), options.clone())).0.unwrap();
            for name in ["logs", "search"] {
                let (a, b) = (blocking.frame(name).unwrap(), block_on(asynchronous.frame(name)).0.unwrap());
                assert_eq!(a.all_rows(), b.all_rows(), "variant {n}: {name}");
            }
            check_search(&blocking.frame("search").unwrap(), &format!("variant {n}: blocking reads asynchronous"));
            check_search(&block_on(asynchronous.frame("search")).0.unwrap(), &format!("variant {n}: asynchronous reads blocking"));
            blocking.verify().unwrap();
            block_on(asynchronous.verify()).0.unwrap();

            // and an index built later by either is the same file
            if !options.indexing {
                assert_eq!(Store::build_indexes(sync_dir.path(), options.clone()).unwrap().segments_indexed, 3);
                assert_eq!(
                    block_on(AsyncStore::build_indexes(TestPool::new(2), async_dir.path(), options.clone())).0.unwrap().segments_indexed,
                    3
                );
                let (expected, got) = (committed(sync_dir.path()), committed(async_dir.path()));
                assert_eq!(names(&got), names(&expected), "variant {n}");
                assert!(got == expected, "variant {n}: the index files built later differ");
            }
        }
    }

    /// A store that is given a pool (a clone) runs on it, shares it with the program and does not own it.
    #[test]
    fn an_async_store_given_a_pool_runs_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let pool = TestPool::new(3);
        let store = block_on(AsyncStoreBuilder::new().thread_pool(pool.clone()).create(dir.path(), options())).0.unwrap();
        assert!(!store.get_threadpool().is_my_pool());
        assert_eq!(store.get_threadpool().stats().threads, 3);
        // the store works on it, and the program can spawn on it too
        block_on(store.create_frame("logs", schema())).0.unwrap();
        assert_eq!(block_on(pool.spawn(|| 5)).0.unwrap(), 5);
        drop(store);
        // the other ways in with a pool of the program's: the builder's other methods and the constructors with a pool
        let store = block_on(AsyncStore::open(pool.clone(), dir.path(), options())).0.unwrap();
        assert!(!store.get_threadpool().is_my_pool());
        drop(store);
        let reader = block_on(AsyncStore::build_indexes(pool.clone(), dir.path(), options())).0;
        assert!(reader.is_ok());
        let reader = block_on(AsyncStoreBuilder::new().thread_pool(pool.clone()).open_read_only(dir.path(), options())).0.unwrap();
        assert!(!reader.get_threadpool().is_my_pool());
        drop(reader);
        block_on(AsyncStoreBuilder::new().thread_pool(pool.clone()).build_indexes(dir.path(), options())).0.unwrap();
        // a file system of the caller's runs on whatever its caller keeps: the store holds that file system's pool
        let store = block_on(AsyncStore::open_in(PoolFs::new(pool.clone()), dir.path(), options())).0.unwrap();
        assert!(!store.get_threadpool().is_my_pool());
        // the program's owner is the one that can shut it down
        drop(store);
        assert!(pool.is_my_pool() && pool.shutdown_timeout(std::time::Duration::from_secs(30)));
    }

    /// The pool of a store is any [`StorePool`]: a type of another engine's shape, which forwards to a [`TestPool`], runs
    /// a store as that pool does, with only `BlockingExecutor` implemented.
    #[test]
    fn an_async_store_given_another_pool_type_runs_on_it() {
        use crate::fs::tests::{TestHandle, TestPoolError};

        /// A handle of another engine's shape: it forwards every call to a [`TestPool`].
        #[derive(Clone)]
        struct Forwarding(TestPool);

        impl BlockingExecutor for Forwarding {
            type Error = TestPoolError;
            type Handle<R: Send + 'static> = TestHandle<R>;

            fn spawn<F, R>(&self, func: F) -> TestHandle<R>
            where
                F: FnOnce() -> R + Send + 'static,
                R: Send + 'static,
            {
                self.0.spawn(func)
            }

            fn is_my_pool(&self) -> bool {
                self.0.is_my_pool()
            }

            fn is_shutdown(&self) -> bool {
                self.0.is_shutdown()
            }
        }

        // nothing else to implement: a `BlockingExecutor` that is `Clone + Send + Sync + 'static` is a pool of a store
        let dir = tempfile::tempdir().unwrap();
        let pool = TestPool::new(2);
        let store = block_on(AsyncStoreBuilder::new().thread_pool(Forwarding(pool.clone())).create(dir.path(), options())).0.unwrap();
        assert!(!store.get_threadpool().is_my_pool());
        let frame = block_on(store.create_frame("logs", schema())).0.unwrap();
        (0..5).for_each(|id| _ = push(&frame, id));
        block_on(store.commit()).0.unwrap();
        drop((frame, store));
        let reader =
            block_on(AsyncStoreBuilder::new().thread_pool(Forwarding(pool.clone())).open_read_only(dir.path(), options())).0.unwrap();
        assert_eq!(block_on(block_on(reader.frame("logs")).0.unwrap().len()).0.unwrap(), 5);
        drop(reader);
        assert!(pool.is_my_pool() && pool.shutdown_timeout(std::time::Duration::from_secs(30)));
    }

    /// A store that is given the owner of a pool ends the pool with its drop, whatever is left of its dataframes: a file
    /// call of a dataframe that outlived the store is cancelled.
    #[test]
    fn a_store_given_the_owner_of_a_pool_ends_it_with_the_store() {
        let dir = tempfile::tempdir().unwrap();
        // sealed: a reader follows nobody, so a read goes straight to the file calls
        let writer = Store::create(dir.path(), options()).unwrap();
        let logs = writer.create_frame("logs", schema()).unwrap();
        (0..5).for_each(|id| _ = push(&logs, id));
        writer.seal().unwrap();
        drop((logs, writer));
        let pool = TestPool::new(2);
        // a fresh reader: the first row's block is not cached, so the read needs a file call
        let reader = block_on(AsyncStoreBuilder::new().thread_pool(pool).open_read_only(dir.path(), options())).0.unwrap();
        let frame = block_on(reader.frame("logs")).0.unwrap();
        assert!(reader.get_threadpool().is_my_pool());
        let observer = reader.get_threadpool().clone();
        assert!(!observer.is_my_pool());
        drop(reader);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while observer.stats().threads != 0 {
            assert!(std::time::Instant::now() < deadline, "the pool of a dropped store kept its threads");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let error = block_on(frame.row(0)).0.unwrap_err();
        assert!(matches!(&error, Error::Io(_)) && error.to_string().contains("cancelled"), "{error}");
    }

    /// A pool that the program gave (a clone of the owner it keeps) goes on working after the store is dropped: the store
    /// held a clone.
    #[test]
    fn a_store_given_a_clone_of_a_pool_leaves_it_running() {
        let dir = tempfile::tempdir().unwrap();
        let writer = Store::create(dir.path(), options()).unwrap();
        let logs = writer.create_frame("logs", schema()).unwrap();
        (0..5).for_each(|id| _ = push(&logs, id));
        writer.seal().unwrap();
        drop((logs, writer));
        let program_pool = TestPool::new(2);
        let reader = block_on(AsyncStoreBuilder::new().thread_pool(program_pool.clone()).open_read_only(dir.path(), options())).0.unwrap();
        let frame = block_on(reader.frame("logs")).0.unwrap();
        assert!(!reader.get_threadpool().is_my_pool());
        drop(reader);
        assert_eq!(block_on(frame.row(0)).0.unwrap()[0], OwnedValue::U64(0), "a given pool keeps working");
        assert_eq!(block_on(program_pool.spawn(|| 9)).0.unwrap(), 9);
    }

    /// A dataframe of a read-only store that follows a writer cannot pick up the writer's commits once its store is dropped:
    /// its reads fail, not answer from the last snapshot.
    #[test]
    #[cfg(feature = "mmap")]
    fn a_following_dataframe_fails_when_its_store_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let writer = Store::create(dir.path(), options()).unwrap();
        let logs = writer.create_frame("logs", schema()).unwrap();
        (0..5).for_each(|id| _ = push(&logs, id));
        writer.commit().unwrap();
        let pool = TestPool::new(2);
        let reader = block_on(AsyncStoreBuilder::new().thread_pool(pool.clone()).open_read_only(dir.path(), options())).0.unwrap();
        let frame = block_on(reader.frame("logs")).0.unwrap();
        drop(reader);
        for error in [block_on(frame.len()).0.unwrap_err(), block_on(frame.row(0)).0.unwrap_err()] {
            assert!(matches!(&error, Error::Io(_)) && error.to_string().contains(crate::fs::STORE_GONE), "{error}");
        }
        drop((logs, writer));
    }

    /// A commit whose future is dropped while it writes left nobody to finish it or to undo it: the store keeps its
    /// rows readable and refuses further commits, as after a panic in a commit, and the next writable open finishes the
    /// commit from the files.
    #[test]
    fn a_commit_future_dropped_half_way_stops_further_commits() {
        use std::task::{Context, Waker};
        let dir = tempfile::tempdir().unwrap();
        // a pool of its own, which the test can hold still
        let pool = TestPool::new(1);
        let store = block_on(AsyncStoreBuilder::new().thread_pool(pool.clone()).create(dir.path(), options())).0.unwrap();
        let frame = block_on(store.create_frame("logs", schema())).0.unwrap();
        (0..30).for_each(|id| _ = push(&frame, id));
        block_on(store.commit()).0.unwrap();
        (30..50).for_each(|id| _ = push(&frame, id));
        let expected = frame.all_rows();

        // dropped before it was polled: nothing happened
        drop(store.commit());
        block_on(store.commit()).0.unwrap();
        (50..60).for_each(|id| _ = push(&frame, id));
        let release = crate::fs::tests::block(&pool);
        {
            // polled once: the rows are frozen and the first file call is on its way (queued behind the blocker)
            let mut commit = std::pin::pin!(store.commit());
            assert!(commit.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        }
        // the call that the dropped future handed to the pool runs now, before the store is dropped and opened again
        crate::fs::tests::drain(&pool, release);
        assert_eq!(frame.all_rows().len(), 60, "the rows stay readable");
        assert_eq!(frame.all_rows()[..50], expected[..]);
        assert_eq!(push(&frame, 60), 60, "and rows are still taken");
        for result in [block_on(store.commit()).0, block_on(store.seal()).0, block_on(store.create_frame("more", schema())).0.map(drop)] {
            assert!(matches!(result, Err(Error::Corrupt(crate::sync::POISONED))), "{result:?}");
        }
        assert!(matches!(block_on(store.commit_if_due()).0, Ok(None) | Err(Error::Corrupt(crate::sync::POISONED))));
        drop((frame, store));

        // with a mapped buffer nothing is lost: the open finishes the commit that was left
        let reopened = block_on(AsyncStore::open(TestPool::new(2), dir.path(), options())).0.unwrap();
        let frame = block_on(reopened.frame("logs")).0.unwrap();
        let rows = if cfg!(feature = "mmap") { 61 } else { 50 };
        assert_eq!(frame.all_rows().len(), rows);
        assert_eq!(frame.all_rows()[..50], expected[..]);
        block_on(reopened.commit()).0.unwrap();
        block_on(reopened.verify()).0.unwrap();
    }

    /// A power loss can leave an epoch's files damaged while the synced manifest names them (they are not synced). The
    /// folder still opens, for writing and reading: the epoch counts as missing, its pending rows are lost and reported,
    /// and the committed rows are all there.
    #[test]
    #[cfg(feature = "mmap")]
    fn a_damaged_epoch_header_counts_as_missing_pending_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        (0..10).for_each(|id| _ = push(&frame, id));
        store.commit().unwrap();
        (10..15).for_each(|id| _ = push(&frame, id));
        drop((frame, store));
        let headers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "hdr"))
            .collect();
        assert_eq!(headers.len(), 1, "{headers:?}");
        // what delayed allocation can leave after a power loss: the page, zeroed
        std::fs::write(&headers[0], vec![0u8; 4096]).unwrap();

        let reader = Store::open_read_only(dir.path(), options()).unwrap();
        assert_eq!(reader.frame("logs").unwrap().len().unwrap(), 10);
        drop(reader);
        let store = Store::open(dir.path(), options()).unwrap();
        assert!(store.recovery().pending_files_missing);
        let frame = store.frame("logs").unwrap();
        assert_eq!(frame.len().unwrap(), 10, "the committed rows, not the lost pending ones");
        assert_eq!(push(&frame, 10), 10);
        store.commit().unwrap();
        store.verify().unwrap();
    }

    /// Reopening with a `pending_dir` that is another spelling of the directory the pending files are in already: the
    /// commit that switches must not delete the epoch it has just started (it did: the rows pushed after the open were
    /// in deleted files, unseen by readers and lost at the end of the process).
    #[cfg(feature = "mmap")]
    fn reopen_with_another_name(first: impl Fn(&Path) -> Option<PathBuf>, second: impl Fn(&Path) -> Option<PathBuf>) {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("store");
        let before = StoreOptions { pending_dir: first(&folder), ..options() };
        let after = StoreOptions { pending_dir: second(&folder), ..options() };
        {
            let store = Store::create(&folder, before).unwrap();
            let frame = store.create_frame("logs", schema()).unwrap();
            (0..10).for_each(|id| _ = push(&frame, id));
        }
        let store = Store::open(&folder, after.clone()).unwrap();
        assert_eq!(store.recovery(), RecoveryReport { pending_rows: 10, pending_files_missing: false });
        let frame = store.frame("logs").unwrap();
        (10..20).for_each(|id| _ = push(&frame, id));
        assert_eq!(frame.len().unwrap(), 20);
        let reader = Store::open_read_only(&folder, options()).unwrap();
        assert_eq!(reader.frame("logs").unwrap().len().unwrap(), 20, "a reader finds the pending rows");
        drop(reader);
        // the process ends without a commit: the next open recovers the rows
        drop((frame, store));
        let store = Store::open(&folder, after).unwrap();
        assert_eq!(store.recovery(), RecoveryReport { pending_rows: 10, pending_files_missing: false });
        assert_eq!(store.frame("logs").unwrap().len().unwrap(), 20);
    }

    #[test]
    #[cfg(feature = "mmap")]
    fn a_pending_dir_that_is_another_name_of_the_store_folder_keeps_the_pending_rows() {
        reopen_with_another_name(|_| None, |folder| Some(folder.join("sub").join("..")));
        reopen_with_another_name(|folder| Some(folder.join("sub").join("..")), |_| None);
    }

    /// A dataframe that outlives its store keeps the rows it had, also when the next writer of the folder (in this
    /// process) goes on with the same mapped pending files: it used to count that writer's rows as its own and fail
    /// with `Corrupt("unknown word ordinal")` reading them.
    #[test]
    fn a_frame_that_outlived_its_store_does_not_read_the_rows_of_the_next_writer() {
        let line = |n: u64| format!("line {n} with the new word fresh{n}");
        for pending in [PendingMode::Mapped, PendingMode::Memory] {
            let dir = tempfile::tempdir().unwrap();
            let options = StoreOptions { pending, ..options() };
            let old_store = Store::create(dir.path(), options.clone()).unwrap();
            let old = old_store.create_frame("logs", two_columns()).unwrap();
            (0..5).for_each(|n| _ = old.push_row(&[Value::U64(n), Value::Str(&line(n))]).unwrap());
            old_store.commit().unwrap();
            (5..10).for_each(|n| _ = old.push_row(&[Value::U64(n), Value::Str(&line(n))]).unwrap());
            if !options.mapped() {
                old_store.commit().unwrap();
            }
            drop(old_store);
            assert!(matches!(old.push_row(&[Value::U64(10), Value::Str("x")]), Err(Error::ReadOnly)));

            let new_store = Store::open(dir.path(), options).unwrap();
            let new = new_store.frame("logs").unwrap();
            let bytes = old.pending_bytes();
            (10..40).for_each(|n| assert_eq!(new.push_row(&[Value::U64(n), Value::Str(&line(n))]).unwrap(), n));
            assert_eq!(old.pending_bytes(), bytes, "{pending:?}");
            for round in 0..2 {
                assert_eq!(old.len().unwrap(), 10, "{pending:?}, round {round}");
                for n in 0..10 {
                    assert_eq!(old.row(n).unwrap(), [OwnedValue::U64(n), OwnedValue::Str(line(n))], "{pending:?}, round {round}");
                }
                assert_eq!(old.count(&Query::new().word(1, "line")).unwrap(), 10, "{pending:?}, round {round}");
                assert!(matches!(old.row(10), Err(Error::RowOutOfRange)), "{pending:?}, round {round}");
                // the files of the old dataframe's pending rows go away; what it has mapped stays
                new_store.commit().unwrap();
            }
            assert_eq!(new.len().unwrap(), 40);
        }
    }

    fn two_columns() -> Schema {
        Schema::new(vec![Column::new("id", ColumnType::U64), Column::new("msg", ColumnType::String).index_words()]).unwrap()
    }

    /// A chunk size that does not fit a file length is an error of the push. It used to wrap: a panic in a debug
    /// build, and in a release build a chunk file smaller than the capacity that later rows were written into.
    #[test]
    #[cfg(feature = "mmap")]
    fn a_pending_chunk_size_past_the_file_length_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let options = StoreOptions { pending_chunk_min_bytes: u64::MAX, ..options() };
        let pushed = Store::create(dir.path(), options).and_then(|store| {
            let frame = store.create_frame("logs", two_columns())?;
            frame.push_row(&[Value::U64(1), Value::Str("hello world")])
        });
        assert!(matches!(pushed, Err(Error::Io(_))), "{pushed:?}");
    }

    /// `block_rows` above what the segment index holds (32 bits) used to be written cut to its low bits, so that every
    /// commit failed with `Corrupt("segment index")`.
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn a_block_rows_above_32_bits_commits() {
        for block_rows in [1usize << 32, (1 << 32) + 5] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::create(dir.path(), StoreOptions { block_rows, ..options() }).unwrap();
            let frame = store.create_frame("logs", two_columns()).unwrap();
            (0..20).for_each(|id| _ = frame.push_row(&[Value::U64(id), Value::Str("hello world")]).unwrap());
            store.commit().unwrap();
            assert_eq!(frame.count(&Query::new().word(1, "hello")).unwrap(), 20, "{block_rows}");
            store.verify().unwrap();
        }
    }

    /// A run of more than 64 characters that the tokenizer may store inline and does not (base64 that does not decode,
    /// with the opaque runs switched off) is in the heap, cut into words: a phrase finds it in that form too.
    #[test]
    fn a_phrase_finds_a_long_run_that_was_cut_into_words() {
        let alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        let runs = [format!("{alphabet}ABx"), format!("q{alphabet}{alphabet}abcdef"), format!("yz{alphabet}")];
        assert_eq!(runs.each_ref().map(String::len), [65, 131, 64]);
        let no_opaque = TokenizerOptions { opaque_entropy_bits: 9.0, ..TokenizerOptions::default() };
        for tokenizer in [no_opaque, TokenizerOptions::default()] {
            for indexed in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let store = Store::create(dir.path(), StoreOptions { tokenizer: tokenizer.clone(), ..options() }).unwrap();
                let msg = Column::new("msg", ColumnType::String);
                let schema = Schema::new(vec![if indexed { msg.index_words() } else { msg }]).unwrap();
                let frame = store.create_frame("logs", schema).unwrap();
                for run in &runs {
                    frame.push_row(&[Value::Str(&format!("id {run} end"))]).unwrap();
                }
                frame.push_row(&[Value::Str("no id at the end")]).unwrap();
                for committed in [false, true] {
                    for (row, run) in runs.iter().enumerate() {
                        let found =
                            |text: &str| frame.search(&Query::new().phrase(0, text)).unwrap().collect::<Result<Vec<u64>>>().unwrap();
                        let state = format!("run {row}, indexed: {indexed}, committed: {committed}, {tokenizer:?}");
                        assert_eq!(found(run), [row as u64], "{state}");
                        assert_eq!(found(&format!("id {run} end")), [row as u64], "{state}");
                        assert!(found(&format!("{run} id")).is_empty(), "{state}");
                        assert!(found(&format!("{run}y")).is_empty(), "{state}");
                    }
                    store.commit().unwrap();
                }
            }
        }
    }

    /// Thresholds at the edge of what `TokenizerOptions` takes: the tokenizer and the search must agree on what is
    /// stored as an inline run. A NaN base64 threshold stored runs that the search took as never inline, and an opaque
    /// run of one character was looked for among characters and words only.
    #[test]
    fn words_are_found_with_tokenizer_thresholds_at_their_limits() {
        let nan = TokenizerOptions { base64_min_len: 4, base64_entropy_bits: f64::NAN, ..TokenizerOptions::default() };
        let one = TokenizerOptions { opaque_min_len: 1, opaque_entropy_bits: 0.0, ..TokenizerOptions::default() };
        for (tokenizer, text, word) in [(nan, "request took long", "took"), (one.clone(), "took 7 ms", "7"), (one, "took é ms", "é")] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::create(dir.path(), StoreOptions { tokenizer, ..options() }).unwrap();
            let frame = store.create_frame("logs", two_columns()).unwrap();
            frame.push_row(&[Value::U64(1), Value::Str(text)]).unwrap();
            for committed in [false, true] {
                assert_eq!(frame.row(0).unwrap()[1], OwnedValue::Str(text.into()));
                assert_eq!(frame.count(&Query::new().word(1, word)).unwrap(), 1, "word {word:?} in {text:?}, committed: {committed}");
                assert_eq!(frame.count(&Query::new().phrase(1, text)).unwrap(), 1, "phrase {text:?}, committed: {committed}");
                store.commit().unwrap();
            }
        }
    }

    /// The same for the words of an epoch: after a power loss the counter can name words whose pages came back as
    /// zeros. A writable open takes the epoch as missing instead of failing with `Corrupt` for ever, and the words of
    /// the lost rows are not left in the word store; a store that only reads reports the damage.
    #[test]
    #[cfg(feature = "mmap")]
    fn damaged_pending_words_do_not_brick_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        (0..10).for_each(|id| _ = push(&frame, id));
        store.commit().unwrap();
        let committed_words = store.words().word_count();
        (10..2000).for_each(|id| _ = push(&frame, id));
        drop((frame, store));
        let words: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().ends_with(".words.0000"))
            .collect();
        assert_eq!(words.len(), 1, "{words:?}");
        // the header page of the chunk and the start of its words survive, the rest is zeros
        let mut bytes = std::fs::read(&words[0]).unwrap();
        assert!(bytes.len() > 4096 + 64, "{}", bytes.len());
        bytes[4096 + 64..].fill(0);
        std::fs::write(&words[0], &bytes).unwrap();

        assert!(matches!(Store::open_read_only(dir.path(), options()), Err(Error::Corrupt(_))), "a reader cannot repair it");
        let store = Store::open(dir.path(), options()).unwrap();
        assert_eq!(store.recovery(), RecoveryReport { pending_rows: 0, pending_files_missing: true });
        assert_eq!(store.words().word_count(), committed_words, "no word of the lost rows stays");
        assert_eq!(store.frame("logs").unwrap().len().unwrap(), 10, "the committed rows, not the lost pending ones");
        drop(store);
        // the epoch was started again: the next open finds nothing wrong
        let store = Store::open(dir.path(), options()).unwrap();
        assert_eq!(store.recovery(), RecoveryReport::default());
        let frame = store.frame("logs").unwrap();
        assert_eq!(push(&frame, 10), 10);
        store.commit().unwrap();
        store.verify().unwrap();
        assert_eq!(all_rows(&frame).len(), 11);
    }

    /// The count of an epoch's words (its header) and the rows of a dataframe are in two files that are not synced:
    /// after a power loss the header can come back older than the rows. Those rows name words that are lost, and they
    /// were kept: unreadable (`Corrupt("unknown word ordinal")`) until the next rows gave their ordinals to other
    /// words, then read, and committed, as other text. A writable open now gives such a buffer up and says so.
    #[test]
    #[cfg(feature = "mmap")]
    fn pending_rows_whose_words_were_lost_are_given_up() {
        let line = |n: u64| format!("line {n} with the new word fresh{n} and zz{n}zz");
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", two_columns()).unwrap();
        let other = store.create_frame("other", two_columns()).unwrap();
        let push = |frame: &Frame, n: u64| frame.push_row(&[Value::U64(n), Value::Str(&line(n))]).unwrap();
        (0..10).for_each(|n| _ = push(&frame, n));
        store.commit().unwrap();
        (10..400).for_each(|n| _ = push(&frame, n));
        // rows of another dataframe that name only words there are at this point: they are kept
        (0..5).for_each(|n| _ = push(&other, n));
        let headers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "hdr"))
            .collect();
        assert_eq!(headers.len(), 1, "{headers:?}");
        let at_row_400 = std::fs::read(&headers[0]).unwrap();
        (400..800).for_each(|n| _ = push(&frame, n));
        drop((frame, other, store));
        // the header as it was at row 400: its count of word bytes is older than the rows
        std::fs::write(&headers[0], &at_row_400).unwrap();

        let store = Store::open(dir.path(), options()).unwrap();
        assert_eq!(store.recovery(), RecoveryReport { pending_rows: 5, pending_files_missing: true });
        let (frame, other) = (store.frame("logs").unwrap(), store.frame("other").unwrap());
        assert_eq!((frame.len().unwrap(), other.len().unwrap()), (10, 5));
        (10..20).for_each(|n| _ = push(&frame, n));
        store.commit().unwrap();
        store.verify().unwrap();
        for n in 0..20 {
            assert_eq!(frame.row(n).unwrap(), [OwnedValue::U64(n), OwnedValue::Str(line(n))]);
        }
        for n in 0..5 {
            assert_eq!(other.row(n).unwrap(), [OwnedValue::U64(n), OwnedValue::Str(line(n))]);
        }
        drop((frame, other, store));
        assert_eq!(Store::open(dir.path(), options()).unwrap().recovery(), RecoveryReport::default());
    }

    /// The same for the files of one dataframe: a zeroed counter file, or a chunk that its counter names and that is gone,
    /// must not leave a folder that no store can open. A writable open starts that dataframe's buffer again and reports
    /// it; a store that only reads reports the damage instead of guessing.
    #[test]
    #[cfg(feature = "mmap")]
    fn damaged_files_of_one_dataframe_do_not_brick_the_folder() {
        for damage in ["zeroed counters", "missing chunk"] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::create(dir.path(), options()).unwrap();
            let frame = store.create_frame("logs", schema()).unwrap();
            (0..10).for_each(|id| _ = push(&frame, id));
            store.commit().unwrap();
            (10..15).for_each(|id| _ = push(&frame, id));
            drop((frame, store));
            let files = |suffix: &str| -> Vec<std::path::PathBuf> {
                let found = std::fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap().path());
                found.filter(|path| path.to_string_lossy().contains(suffix)).collect()
            };
            if damage == "zeroed counters" {
                let ctr = files(".f0.ctr");
                assert_eq!(ctr.len(), 1, "{ctr:?}");
                std::fs::write(&ctr[0], vec![0u8; 4096]).unwrap();
            } else {
                let cells = files(".f0.cells.0000");
                assert_eq!(cells.len(), 1, "{cells:?}");
                std::fs::remove_file(&cells[0]).unwrap();
            }
            assert!(Store::open_read_only(dir.path(), options()).is_err(), "{damage}: a reader cannot repair it");
            let store = Store::open(dir.path(), options()).unwrap();
            assert_eq!(store.recovery(), RecoveryReport { pending_rows: 0, pending_files_missing: true }, "{damage}");
            let frame = store.frame("logs").unwrap();
            assert_eq!(frame.len().unwrap(), 10, "{damage}: the committed rows, not the lost pending ones");
            assert_eq!(push(&frame, 10), 10);
            store.commit().unwrap();
            store.verify().unwrap();
        }
    }

    /// A seal that was killed after its manifest leaves the epoch of its last pending rows. A writable open of the
    /// sealed folder still refuses with `ReadOnly`, and removes those files on the way.
    #[test]
    #[cfg(feature = "mmap")]
    fn opening_a_sealed_folder_for_writing_removes_a_leftover_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let pending = |dir: &Path| -> Vec<PathBuf> {
            let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.file_name().unwrap().to_string_lossy().starts_with("p-"))
                .collect();
            files.sort();
            files
        };
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("logs", schema()).unwrap();
        (0..5).for_each(|id| _ = push(&frame, id));
        let aside = tempfile::tempdir().unwrap();
        let before = pending(dir.path());
        assert!(!before.is_empty());
        for file in &before {
            std::fs::copy(file, aside.path().join(file.file_name().unwrap())).unwrap();
        }
        store.seal().unwrap();
        drop((frame, store));
        assert!(pending(dir.path()).is_empty(), "the seal removed them");
        // as if the seal had been killed between its manifest and the removal
        for file in &before {
            std::fs::copy(aside.path().join(file.file_name().unwrap()), file).unwrap();
        }
        assert!(matches!(Store::open(dir.path(), options()), Err(Error::ReadOnly)));
        assert!(pending(dir.path()).is_empty(), "{:?}", pending(dir.path()));
        assert_eq!(Store::open_read_only(dir.path(), options()).unwrap().frame("logs").unwrap().len().unwrap(), 5);
    }

    /// Read futures may be dropped: a `next` of the rows dropped while it reads a block loses no row.
    #[test]
    fn a_dropped_next_of_the_rows_loses_no_row() {
        use std::task::{Context, Waker};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let writer = store.create_frame("logs", schema()).unwrap();
        (0..5).for_each(|id| _ = push(&writer, id));
        store.commit().unwrap();
        drop((writer, store));
        // a pool of its own, which the test can hold still, and a fresh reader: the first row's block is not cached, so
        // `next` awaits a file call
        let pool = TestPool::new(1);
        let reader = block_on(AsyncStoreBuilder::new().thread_pool(pool.clone()).open_read_only(dir.path(), options())).0.unwrap();
        let frame = block_on(reader.frame("logs")).0.unwrap();
        let mut rows = frame.rows();
        let release = crate::fs::tests::block(&pool);
        {
            let mut next = std::pin::pin!(rows.next());
            assert!(next.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending(), "the block is read on the pool");
        }
        crate::fs::tests::drain(&pool, release);
        let ids: Vec<OwnedValue> = std::iter::from_fn(|| block_on(rows.next()).0).map(|row| row.unwrap()[0].clone()).collect();
        assert_eq!(ids, (0..5).map(OwnedValue::U64).collect::<Vec<_>>());
    }

    /// A `create_frame` whose future is dropped while it writes the manifest may leave the dataframe on disk and not in
    /// memory. If the store went on, its next manifest would drop the dataframe and give its id to the next one, which a
    /// reader would show under the first one's name: the store refuses further changes until it is opened again.
    #[test]
    fn a_create_frame_future_dropped_half_way_stops_further_changes() {
        use std::task::{Context, Waker};
        let dir = tempfile::tempdir().unwrap();
        let pool = TestPool::new(1);
        let store = block_on(AsyncStoreBuilder::new().thread_pool(pool.clone()).create(dir.path(), options())).0.unwrap();
        let frame = block_on(store.create_frame("logs", schema())).0.unwrap();
        (0..10).for_each(|id| _ = push(&frame, id));
        let release = crate::fs::tests::block(&pool);
        {
            // polled once: the manifest write is on its way (queued behind the blocker)
            let mut create = std::pin::pin!(store.create_frame("more", schema()));
            assert!(create.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        }
        crate::fs::tests::drain(&pool, release);
        assert_eq!(frame.all_rows().len(), 10, "the rows stay readable");
        for result in [block_on(store.commit()).0, block_on(store.create_frame("other", schema())).0.map(drop)] {
            assert!(matches!(result, Err(Error::Corrupt(crate::sync::POISONED))), "{result:?}");
        }
        drop((frame, store));

        let reopened = block_on(AsyncStore::open(TestPool::new(2), dir.path(), options())).0.unwrap();
        let names = block_on(reopened.frame_names()).0.unwrap();
        assert!(names == ["logs"] || names == ["logs", "more"], "{names:?}");
        let frame = block_on(reopened.frame("logs")).0.unwrap();
        assert_eq!(frame.all_rows().len(), if cfg!(feature = "mmap") { 10 } else { 0 });
        block_on(reopened.commit()).0.unwrap();
        block_on(reopened.verify()).0.unwrap();
    }

    /// A reader matches dataframes by id: a manifest that has another dataframe at an id, or fewer dataframes, is not a
    /// later state of the store it follows.
    #[test]
    fn a_reader_refuses_a_manifest_with_another_dataframe_at_an_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        store.create_frame("logs", schema()).unwrap();
        store.commit().unwrap();
        let reader = Store::open_read_only(dir.path(), options()).unwrap();
        let shared = &reader.shared;
        let mut manifest = read_manifest(dir.path()).unwrap();
        manifest.frames[0].name = "renamed".into();
        let _gate = shared.reload.enter();
        assert!(matches!(shared.reload_from(&manifest), Err(Error::Corrupt(_))));
        manifest.frames.clear();
        assert!(matches!(shared.reload_from(&manifest), Err(Error::Corrupt(_))));
    }

    /// `word_ci` folds fully, also where the fold changes the length: `ß` matches "ss" and "SS" and back, `ﬁ` matches
    /// "fi". A single character is a character symbol and not in the fold index, so such a query scans.
    #[test]
    fn word_ci_matches_folds_of_another_length() {
        for indexed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::create(dir.path(), options()).unwrap();
            let column = Column::new("msg", ColumnType::String);
            let column = if indexed { column.index_words().case_insensitive() } else { column };
            let frame = store.create_frame("t", Schema::new(vec![column]).unwrap()).unwrap();
            for text in ["ß", "ss", "SS", "Straße", "ﬁ x", "fi y", "FI", "s", "nothing"] {
                frame.push_row(&[Value::Str(text)]).unwrap();
            }
            let rows = |word: &str| -> Vec<u64> { frame.search(&Query::new().word_ci(0, word)).unwrap().map(Result::unwrap).collect() };
            for _ in ["pending", "committed"] {
                assert_eq!(rows("ss"), [0, 1, 2], "indexed {indexed}");
                assert_eq!(rows("ß"), [0, 1, 2], "indexed {indexed}");
                assert_eq!(rows("ẞ"), [0, 1, 2], "indexed {indexed}");
                assert_eq!(rows("fi"), [4, 5, 6], "indexed {indexed}");
                assert_eq!(rows("ﬁ"), [4, 5, 6], "indexed {indexed}");
                assert_eq!(rows("straße"), [3], "indexed {indexed}");
                assert_eq!(rows("s"), [7], "a fold of one character is not a word's");
                store.commit().unwrap();
            }
        }
    }

    /// A range on a `TimestampTz` column is by instant: the rows at an end of the range are in it whatever their offset
    /// (the cell holds the offset too, below the instant). `equals` compares the instant and the offset.
    #[test]
    fn a_timestamp_tz_range_is_by_instant() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("t", Schema::new(vec![Column::new("ts", ColumnType::TimestampTz)]).unwrap()).unwrap();
        const T: i64 = 1_795_256_130_000;
        for (millis, offset_minutes) in [(T - 1, 0), (T, 0), (T, 420), (T, -300), (T + 1, -300)] {
            frame.push_row(&[Value::TimestampTz { millis, offset_minutes }]).unwrap();
        }
        let at = |offset_minutes| Some(Value::TimestampTz { millis: T, offset_minutes });
        let count = |query: Query| frame.count(&query).unwrap();
        for _ in ["pending", "committed"] {
            assert_eq!(count(Query::new().range(0, at(0), at(0))), 3, "the instant T at any offset");
            assert_eq!(count(Query::new().range(0, at(420), at(-300))), 3, "the offsets of the bounds do not matter");
            assert_eq!(count(Query::new().range(0, at(0), None)), 4);
            assert_eq!(count(Query::new().range(0, None, at(0))), 4);
            assert_eq!(count(Query::new().equals(0, Value::TimestampTz { millis: T, offset_minutes: 420 })), 1, "exact");
            store.commit().unwrap();
        }
    }

    /// A float range is in IEEE 754 total order, pending and committed alike (`DESIGN.md` decision 191).
    #[test]
    fn a_float_range_follows_the_total_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let frame = store.create_frame("f", Schema::new(vec![Column::new("x", ColumnType::F64)]).unwrap()).unwrap();
        // in total order
        for x in [-f64::NAN, f64::NEG_INFINITY, -1.0, -0.0, 0.0, 1.0, f64::INFINITY, f64::NAN] {
            frame.push_row(&[Value::F64(x)]).unwrap();
        }
        let count =
            |min: Option<f64>, max: Option<f64>| frame.count(&Query::new().range(0, min.map(Value::F64), max.map(Value::F64))).unwrap();
        for _ in ["pending", "committed"] {
            assert_eq!(count(Some(0.0), None), 4, "0.0, 1, +inf, +NaN: not -0.0");
            assert_eq!(count(Some(-0.0), None), 5, "-0.0 and up");
            assert_eq!(count(Some(0.0), Some(0.0)), 1, "only +0.0");
            assert_eq!(count(Some(-0.0), Some(0.0)), 2);
            assert_eq!(count(Some(f64::NEG_INFINITY), Some(f64::INFINITY)), 6, "no NaN between the infinities");
            assert_eq!(count(None, None), 8, "unbounded: the NaNs too");
            assert_eq!(count(None, Some(-1.0)), 3, "-NaN, -inf, -1");
            store.commit().unwrap();
        }
    }
}
