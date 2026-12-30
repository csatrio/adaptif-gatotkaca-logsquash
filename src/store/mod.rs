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
