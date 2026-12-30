//! Shared, memory-mapped files of the pending buffer (DESIGN.md 14.3, 14.4): **counter files**, a page of atomic slots
//! shared between processes, and **regions**, logical append-only byte streams stored in chunk files.
//!
//! With `filebytes`, this is the only module that uses `unsafe`. These rules make it sound:
//! - Bytes of a region below its published length are never written again. The writer writes only at or beyond its
//!   cursor (which is never below the published length), through raw pointers, so no `&mut [u8]` exists that could
//!   overlap a slice held by a reader, in this process or another.
//! - The writer of a region is unique: `append` takes `&mut RegionWriter`, and one `RegionWriter` exists per writable
//!   region (created by `Region::open`, not `Clone`). Every writer method checks that it was given its own region. Two
//!   writable `Region`s over the same files are excluded by the caller: the store opens them under its writer lock.
//! - Readers form slices only of bytes below a published length that they loaded with acquire ordering. The writer
//!   stored that length with release ordering after writing the bytes.
//! - Slices are bounded by the mapped capacity of their chunk, so even a wrong length cannot reach outside a mapping.
//!   A new chunk file is `PAGE` plus its capacity long, and that sum is checked: a capacity that wrapped it would name
//!   more bytes than the file and its map hold.
//! - Chunk and counter files are never resized or truncated while they exist. They appear by rename, already fully
//!   initialized, and are only deleted when no counter publishes them (or the whole epoch is over).
//! - Counters are `AtomicU64` values at 8-aligned offsets of a page-aligned map. A read-only map only loads them, and
//!   only with `Relaxed` loads (then an acquire fence): the standard allows no other atomic access on read-only memory.
//!
//! - A region with checksums (a counter file of format 2) keeps two more slots, `sum` and `prev`: the low 32 bits of a
//!   length and 32 bits of the xxh3 of the bytes below it. They are hints for recovery and take no part in the rules
//!   above: nothing is read or written by what they say, a mismatch is an error.
//!
//! Counters are native-endian: the files belong to one machine. A byte-order mark rejects files from another one.

#![allow(unsafe_code)]
// Used by the pending buffer from step 2 of DESIGN.md 14.15 on; until then only the tests use it.
#![cfg_attr(not(test), allow(dead_code))]

use crate::error::{Error, Result};
use crate::snapshot::Snapshot;
use memmap2::{MmapOptions, MmapRaw};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use xxhash_rust::xxh3::Xxh3;

/// Size of a counter file and of the header of a chunk file.
pub(crate) const PAGE: u64 = 4096;
const COUNTER_MAGIC: &[u8; 8] = b"LSQCTR01";
const CHUNK_MAGIC: &[u8; 8] = b"LSQCHNK1";
const FORMAT: u32 = 1;
/// The format of a counter file whose regions keep checksums (DESIGN.md decision 211). A writer that does not know it
/// would append without them, so it must not open the file: it gets `UnsupportedVersion`.
const FORMAT_SUMS: u32 = 2;
const BYTE_ORDER: u64 = 0x0102_0304_0506_0708;
const COUNTER_HEADER: usize = 64;
/// Slots that fit in one counter file.
pub(crate) const MAX_SLOTS: usize = (PAGE as usize - COUNTER_HEADER) / 8;

fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".tmp");
    PathBuf::from(name)
}

fn remove_if_present(path: &Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Reserves `len` bytes for `file`, so that writing through a map cannot fail later for lack of space (a full disk then
/// fails here, with `Error::Io`). File systems without allocation support get a sparse file instead.
fn reserve(file: &File, len: u64) -> Result<()> {
    match fs4::FileExt::allocate(file, len) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::Unsupported => {}
        Err(e) => return Err(e.into()),
    }
    if file.metadata()?.len() < len {
        file.set_len(len)?;
    }
    Ok(())
}

/// Creates `path` of `len` bytes starting with `header`, through a temporary file and a rename, so the file appears
/// complete. Fails with `AlreadyExists` if `path` exists.
fn create_file(path: &Path, header: &[u8], len: u64) -> Result<File> {
    if path.exists() {
        return Err(Error::Io(std::io::Error::new(ErrorKind::AlreadyExists, "mapped file exists")));
    }
    let tmp = tmp_path(path);
    remove_if_present(&tmp)?;
    let result = (|| {
        let mut file = OpenOptions::new().read(true).write(true).create_new(true).open(&tmp)?;
        reserve(&file, len)?;
        file.write_all(header)?;
        std::fs::rename(&tmp, path)?;
        Ok(file)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn map(file: &File, writable: bool) -> Result<MmapRaw> {
    let options = MmapOptions::new();
    Ok(if writable { options.map_raw(file)? } else { options.map_raw_read_only(file)? })
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

/// The first `len` bytes of a map. Only for headers, which never change once the file has its final name.
fn header_of(map: &MmapRaw, len: usize) -> &[u8] {
    assert!(map.len() >= len);
    // SAFETY: the map is at least `len` bytes long and the header is never written after the file was renamed into place.
    unsafe { std::slice::from_raw_parts(map.as_ptr(), len) }
}

/// One page of `AtomicU64` slots shared between processes (DESIGN.md 14.4).
///
/// Layout: magic `LSQCTR01`, format `u32` LE, slot count `u32` LE, byte-order mark `u64` (native), reserved up to byte
/// 64, then the slots.
pub(crate) struct CounterFile {
    map: MmapRaw,
    slots: usize,
    writable: bool,
    format: u32,
}

impl CounterFile {
    /// Creates a counter file with `slots` slots, all 0, whose regions keep checksums. Fails if `path` exists.
    pub(crate) fn create(path: &Path, slots: usize) -> Result<Self> {
        Self::create_as(path, slots, FORMAT_SUMS)
    }

    /// A counter file as writers before the checksums made it (the tests of what such a file still does).
    #[cfg(test)]
    pub(crate) fn create_without_sums(path: &Path, slots: usize) -> Result<Self> {
        Self::create_as(path, slots, FORMAT)
    }

    fn create_as(path: &Path, slots: usize, format: u32) -> Result<Self> {
        assert!(slots <= MAX_SLOTS, "too many counter slots");
        let mut header = Vec::with_capacity(COUNTER_HEADER);
        header.extend_from_slice(COUNTER_MAGIC);
        header.extend_from_slice(&format.to_le_bytes());
        header.extend_from_slice(&(slots as u32).to_le_bytes());
        header.extend_from_slice(&BYTE_ORDER.to_ne_bytes());
        header.resize(COUNTER_HEADER, 0);
        let file = create_file(path, &header, PAGE)?;
        Ok(Self { map: map(&file, true)?, slots, writable: true, format })
    }

    /// Opens an existing counter file; `writable` maps it for storing.
    pub(crate) fn open(path: &Path, writable: bool) -> Result<Self> {
        let file = OpenOptions::new().read(true).write(writable).open(path)?;
        if file.metadata()?.len() != PAGE {
            return Err(Error::Corrupt("counter file size"));
        }
        let map = map(&file, writable)?;
        let header = header_of(&map, COUNTER_HEADER);
        if &header[..8] != COUNTER_MAGIC {
            return Err(Error::Corrupt("counter file magic"));
        }
        let format = u32_at(header, 8);
        if format != FORMAT && format != FORMAT_SUMS {
            return Err(Error::UnsupportedVersion);
        }
        if header[16..24] != BYTE_ORDER.to_ne_bytes() {
            return Err(Error::Corrupt("counter file from a machine with another byte order"));
        }
        let slots = u32_at(header, 12) as usize;
        if slots > MAX_SLOTS {
            return Err(Error::Corrupt("counter file slot count"));
        }
        Ok(Self { map, slots, writable, format })
    }

    /// Whether the regions of this file keep checksums (it was made by a writer that knows them).
    pub(crate) fn has_sums(&self) -> bool {
        self.format >= FORMAT_SUMS
    }

    fn slot(&self, index: usize) -> &AtomicU64 {
        assert!(index < self.slots, "counter slot out of range");
        // SAFETY: the slot lies inside the page-sized map (checked against the slot count), is 8-aligned (the map is page
        // aligned and the slots start at byte 64), lives as long as `self`, and is only ever accessed atomically.
        unsafe { AtomicU64::from_ptr(self.map.as_mut_ptr().add(COUNTER_HEADER + 8 * index).cast()) }
    }

    /// Number of slots.
    pub(crate) fn slots(&self) -> usize {
        self.slots
    }

    /// Loads a slot with acquire ordering. On a read-only map the load is `Relaxed` followed by an acquire fence: the
    /// standard allows only (small) relaxed loads on read-only memory, and the fence gives the same ordering.
    pub(crate) fn load(&self, index: usize) -> u64 {
        if self.writable {
            return self.slot(index).load(Ordering::Acquire);
        }
        let value = self.slot(index).load(Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Acquire);
        value
    }

    /// Stores a slot with release ordering. Panics on a read-only counter file.
    pub(crate) fn store(&self, index: usize, value: u64) {
        assert!(self.writable, "store on a read-only counter file");
        self.slot(index).store(value, Ordering::Release);
    }
}

/// Data capacities of the chunks of a region: chunk `i` holds `min(max, min << i)` bytes, or more for an entry that is
/// larger (rounded up to whole pages).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChunkSizes {
    pub(crate) min: u64,
    pub(crate) max: u64,
}

impl Default for ChunkSizes {
    fn default() -> Self {
        Self { min: 1 << 20, max: 64 << 20 }
    }
}

impl ChunkSizes {
    fn capacity(&self, index: usize, need: u64) -> u64 {
        let min = self.min.max(PAGE);
        let grown = 1u64.checked_shl(index as u32).map_or(u64::MAX, |f| min.saturating_mul(f));
        grown.min(self.max.max(min)).max(need.div_ceil(PAGE) * PAGE)
    }
}

/// A mapped chunk file: a `PAGE` header, then `capacity` data bytes holding the logical bytes from `start`.
///
/// Header: magic `LSQCHNK1`, format `u32` LE, reserved `u32`, byte-order mark `u64` (native), start `u64` LE,
/// capacity `u64` LE.
struct Chunk {
    map: MmapRaw,
    start: u64,
    capacity: u64,
}

impl Chunk {
    fn data(&self) -> *mut u8 {
        // SAFETY: the map is `PAGE + capacity` bytes long (checked when mapped), so the data start is inside it.
        unsafe { self.map.as_mut_ptr().add(PAGE as usize) }
    }

    fn end(&self) -> u64 {
        self.start + self.capacity
    }
}

/// Published bytes of a region, borrowed from a chunk mapping (which stays mapped while this exists).
pub(crate) struct MappedSlice {
    chunk: Arc<Chunk>,
    offset: usize,
    len: usize,
}

impl Deref for MappedSlice {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: the range was checked to be inside the chunk's data capacity and below a published length when this
        // slice was made; published bytes are never written again, and the `Arc` keeps the mapping alive.
        unsafe { std::slice::from_raw_parts(self.chunk.data().add(self.offset), self.len) }
    }
}

impl std::fmt::Debug for MappedSlice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MappedSlice").field("start", &(self.chunk.start + self.offset as u64)).field("len", &self.len).finish()
    }
}

/// A range of published bytes: borrowed when it lies in one chunk, copied when it spans several.
#[derive(Debug)]
pub(crate) enum RegionBytes {
    Mapped(MappedSlice),
    Owned(Vec<u8>),
}

impl Deref for RegionBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            RegionBytes::Mapped(slice) => slice,
            RegionBytes::Owned(bytes) => bytes,
        }
    }
}

/// A logical append-only byte stream in chunk files `<base>.0000`, `<base>.0001`, ... (DESIGN.md 14.3), published
/// through two slots of a counter file: the length and the chunk count.
///
/// This is the part that readers share: it maps the published chunks and maps more on [`Region::refresh`]. A writable
/// region comes with its one [`RegionWriter`], which appends past the published length and publishes, or rolls back.
/// An entry (one `append`) never crosses a chunk: when it does not fit, a new chunk starts at the current logical
/// offset.
pub(crate) struct Region {
    /// Tells the regions of this process apart, so that a writer is only used with its own region.
    id: u64,
    base: PathBuf,
    counters: Arc<CounterFile>,
    len_slot: usize,
    chunks_slot: usize,
    /// The slot of the checksum of the published bytes, if the region keeps one; the slot after it holds the one
    /// before (see [`RegionWriter::publish`]).
    sum_slot: Option<usize>,
    sizes: ChunkSizes,
    writable: bool,
    /// Mapped chunks in order. In a writable region the list also holds the chunks created since the last publish
    /// (not counted yet), and it is stored by the region's one `RegionWriter` (`append`, `rollback`); `refresh` finds
    /// nothing to map there once the region is open, because the counters never name more chunks than the writer has
    /// mapped. In a read-only region any reading thread stores it, in `refresh`, with `rcu`: the longer list wins.
    chunks: Snapshot<Vec<Arc<Chunk>>>,
}

/// The writer of one writable [`Region`]: its cursor. There is exactly one per writable region (it comes from
/// [`Region::open`] and cannot be cloned), and its methods take `&mut self`, so appends to a region are never
/// concurrent. The store keeps it in its writer state, behind the writer token.
pub(crate) struct RegionWriter {
    /// The region this writer belongs to ([`Region::id`]).
    region: u64,
    /// Logical length written so far (published or not).
    cursor: u64,
    /// The last chunk of the region's list, so that an append does not load the list.
    last: Option<Arc<Chunk>>,
    /// The hash of every byte written so far and of the bytes published, if the region keeps a checksum.
    sums: Option<Box<Sums>>,
}

/// The running xxh3 of a region's bytes: `written` takes every append, `published` is its state at the last publish
/// (what a rollback goes back to).
struct Sums {
    written: Xxh3,
    published: Xxh3,
}

/// A checksum slot: the low 32 bits of the length the hash covers, and 32 bits of the hash. 0 is "no bytes", so a
/// sum of bytes is never 0.
fn pack_sum(len: u64, hash: u64) -> u64 {
    let packed = (len & 0xffff_ffff) << 32 | (hash & 0xffff_ffff);
    if packed == 0 { 1 } else { packed }
}

/// Whether the slot value `sum` is one for `len` published bytes.
fn sum_covers(sum: u64, len: u64) -> bool {
    if sum == 0 { len == 0 } else { len != 0 && sum >> 32 == len & 0xffff_ffff }
}

/// How many times a reader looks for a checksum of the length it loaded while the writer publishes.
const SUM_TRIES: usize = 3;

/// The path of chunk `index` of the region at `base`.
pub(crate) fn chunk_path(base: &Path, index: usize) -> PathBuf {
    let mut name = base.as_os_str().to_owned();
    name.push(format!(".{index:04}"));
    PathBuf::from(name)
}

/// The published length `len` if the mapped `chunks` hold every byte of it, else `Corrupt`. A counter page that was damaged
/// (a torn page after a power loss) can name a length past the chunks, and a reader that took it would read rows that were
/// never written. The writer's mapped chunks always cover what it published, and a reader loads the count after the length.
fn covered(chunks: &[Arc<Chunk>], len: u64) -> Result<u64> {
    if chunks.last().map_or(len == 0, |last| len <= last.end()) { Ok(len) } else { Err(Error::Corrupt("published length past its chunks")) }
}

static NEXT_REGION: AtomicU64 = AtomicU64::new(1);

impl Region {
    /// Opens the region at `base` whose length and chunk count are in slots `len_slot` and `chunks_slot` of `counters`.
    /// A new region is opened the same way (its counters are 0).
    ///
    /// A writable open recovers: it maps the published chunks writable, deletes chunk files the counters do not publish
    /// (and leftover temporary files), and returns the writer, which continues at the published length.
    pub(crate) fn open(
        base: &Path,
        counters: Arc<CounterFile>,
        len_slot: usize,
        chunks_slot: usize,
        sizes: ChunkSizes,
        writable: bool,
    ) -> Result<(Self, Option<RegionWriter>)> {
        Self::open_with_sum(base, counters, (len_slot, chunks_slot, None), sizes, writable)
    }

    /// [`Region::open`] for a region that keeps a checksum of its published bytes in the slots `sum` and `sum + 1`
    /// (`slots` is the length, the chunk count and `sum`). The open then checks the published bytes against it:
    /// after a power loss the counters can name bytes whose pages came back older or as zeros, and they would be read
    /// as rows. `Corrupt` if they differ. A writer leaves both slots saying what it found.
    pub(crate) fn open_with_sum(
        base: &Path,
        counters: Arc<CounterFile>,
        (len_slot, chunks_slot, sum_slot): (usize, usize, Option<usize>),
        sizes: ChunkSizes,
        writable: bool,
    ) -> Result<(Self, Option<RegionWriter>)> {
        assert!(!writable || counters.writable, "a writable region needs writable counters");
        let region = Self {
            id: NEXT_REGION.fetch_add(1, Ordering::Relaxed),
            base: base.to_path_buf(),
            counters,
            len_slot,
            chunks_slot,
            sum_slot,
            sizes,
            writable,
            chunks: Snapshot::new(Vec::new()),
        };
        let len = region.refresh()?;
        if !writable {
            region.check_sum_as_reader(len)?;
            return Ok((region, None));
        }
        let chunks = region.chunks.load();
        // `refresh` mapped the chunks that start before the length. More counted ones are left by a writer
        // killed between the two stores of `publish`: they hold only bytes of a row never published, and the cursor
        // (at the length) is before their start, so they are unpublished and deleted here.
        if region.counters.load(chunks_slot) > chunks.len() as u64 {
            region.counters.store(chunks_slot, chunks.len() as u64);
        }
        match chunks.last() {
            Some(last) if len > last.end() => return Err(Error::Corrupt("published length past its chunks")),
            None if len > 0 => return Err(Error::Corrupt("published length without chunks")),
            _ => {}
        }
        remove_chunk_files(base, chunks.len())?;
        let sums = match sum_slot {
            Some(slot) => {
                let hash = region.hash_published(len)?;
                let (sum, prev) = (region.counters.load(slot), region.counters.load(slot + 1));
                // One of the two is for the published length in every state a writer leaves, also when it was killed
                // between the stores of `publish`. Neither: the page is not one a writer made.
                let found =
                    [sum, prev].into_iter().find(|&s| sum_covers(s, len)).ok_or(Error::Corrupt("pending checksum of another length"))?;
                let expected = if len == 0 { 0 } else { pack_sum(len, hash.digest()) };
                if found != expected {
                    return Err(Error::Corrupt("pending bytes do not match their checksum"));
                }
                // both say the length now (`prev` first: a kill between the two leaves one that does)
                region.counters.store(slot + 1, expected);
                region.counters.store(slot, expected);
                Some(Box::new(Sums { written: hash.clone(), published: hash }))
            }
            None => None,
        };
        let writer = RegionWriter { region: region.id, cursor: len, last: chunks.last().cloned(), sums };
        Ok((region, Some(writer)))
    }

    /// The xxh3 state of the published bytes `0..len`, which the mapped chunks hold.
    fn hash_published(&self, len: u64) -> Result<Xxh3> {
        let view = self.view(len);
        if view.len() != len {
            return Err(Error::Corrupt("published length past its chunks"));
        }
        let mut hash = Xxh3::new();
        let mut at = 0;
        while at < len {
            let bytes = view.slice_from(at)?;
            hash.update(bytes);
            at += bytes.len() as u64;
        }
        Ok(hash)
    }

    /// A reader's check of the published bytes at its open. The writer may be publishing: a length that neither slot
    /// is for is loaded again, and after [`SUM_TRIES`] the check is left out (the bytes are then the writer's of
    /// this moment, not what a power loss left).
    fn check_sum_as_reader(&self, mut len: u64) -> Result<()> {
        let Some(slot) = self.sum_slot else { return Ok(()) };
        for _ in 0..SUM_TRIES {
            let (sum, prev) = (self.counters.load(slot), self.counters.load(slot + 1));
            if let Some(found) = [sum, prev].into_iter().find(|&s| sum_covers(s, len)) {
                let expected = if len == 0 { 0 } else { pack_sum(len, self.hash_published(len)?.digest()) };
                return if found == expected { Ok(()) } else { Err(Error::Corrupt("pending bytes do not match their checksum")) };
            }
            let again = self.refresh()?;
            if again == len {
                // nothing moves: the page is not one a writer made
                return Err(Error::Corrupt("pending checksum of another length"));
            }
            len = again;
        }
        Ok(())
    }

    /// The published length.
    pub(crate) fn published_len(&self) -> u64 {
        self.counters.load(self.len_slot)
    }

    /// Number of mapped chunks (the writer's unpublished ones too).
    pub(crate) fn chunk_count(&self) -> usize {
        self.chunks.load().len()
    }

    /// Loads the published length and maps any newly published chunks. Returns the published length; slices up to it
    /// can be read afterwards.
    pub(crate) fn refresh(&self) -> Result<u64> {
        // The writer stores the chunk count before the length, so a count loaded after the length covers it.
        let len = self.counters.load(self.len_slot);
        let count = usize::try_from(self.counters.load(self.chunks_slot)).map_err(|_| Error::Corrupt("chunk count"))?;
        let current = self.chunks.load();
        if current.len() >= count {
            return covered(&current, len);
        }
        let mut chunks: Vec<Arc<Chunk>> = current.to_vec();
        while chunks.len() < count {
            let chunk = match self.map_chunk(chunks.len()) {
                Ok(chunk) => chunk,
                // A chunk counted but gone, when the chunks mapped already hold every published byte: the one a writer
                // reopening after a cut `publish` deletes (see `open`), or one a rollback deleted. It holds nothing
                // published, so the length is readable without it; a later refresh maps whatever takes its name.
                Err(Error::Io(e)) if e.kind() == ErrorKind::NotFound && chunks.last().map_or(len == 0, |last| last.end() >= len) => break,
                Err(e) => return Err(e),
            };
            let ordered = match chunks.last() {
                Some(previous) => chunk.start > previous.start && chunk.start <= previous.end(),
                None => chunk.start == 0,
            };
            if !ordered {
                return Err(Error::Corrupt("chunk start offset"));
            }
            // A chunk that starts at or past the length holds no published byte yet. It may never hold one: a writer killed
            // between the two stores of `publish` leaves the count ahead, and the writer that opens next deletes that
            // chunk and makes another under the same name (see `open`). Mapped now, it would be kept in its place.
            if chunk.start >= len {
                break;
            }
            chunks.push(Arc::new(chunk));
        }
        if chunks.len() == current.len() {
            return covered(&current, len);
        }
        // Another thread may have mapped the same chunks meanwhile: the longer list stays, and the maps of the loser
        // are dropped. Both lists are maps of the same files in the same order, so either serves every reader.
        let covers = covered(&chunks, len);
        self.chunks.keep_longer(Arc::new(chunks));
        covers
    }

    fn map_chunk(&self, index: usize) -> Result<Chunk> {
        let file = OpenOptions::new().read(true).write(self.writable).open(chunk_path(&self.base, index))?;
        let file_len = file.metadata()?.len();
        if file_len < PAGE {
            return Err(Error::Corrupt("chunk file size"));
        }
        let map = map(&file, self.writable)?;
        let header = header_of(&map, 40);
        if &header[..8] != CHUNK_MAGIC {
            return Err(Error::Corrupt("chunk file magic"));
        }
        if u32_at(header, 8) != FORMAT {
            return Err(Error::UnsupportedVersion);
        }
        if header[16..24] != BYTE_ORDER.to_ne_bytes() {
            return Err(Error::Corrupt("chunk file from a machine with another byte order"));
        }
        let (start, capacity) = (u64_at(header, 24), u64_at(header, 32));
        if capacity.checked_add(PAGE).is_none_or(|need| need > map.len() as u64) || start.checked_add(capacity).is_none() {
            return Err(Error::Corrupt("chunk capacity"));
        }
        Ok(Chunk { map, start, capacity })
    }

    /// Writer: creates and maps the next chunk file, for `need` bytes at the logical offset `start`, and adds it to
    /// the list (called by the region's writer only, which is what makes the load and store here one step).
    fn new_chunk(&self, start: u64, need: u64) -> Result<Arc<Chunk>> {
        let chunks = self.chunks.load();
        let index = chunks.len();
        let capacity = self.sizes.capacity(index, need);
        let mut header = Vec::with_capacity(40);
        header.extend_from_slice(CHUNK_MAGIC);
        header.extend_from_slice(&FORMAT.to_le_bytes());
        header.extend_from_slice(&0u32.to_le_bytes());
        header.extend_from_slice(&BYTE_ORDER.to_ne_bytes());
        header.extend_from_slice(&start.to_le_bytes());
        header.extend_from_slice(&capacity.to_le_bytes());
        let path = chunk_path(&self.base, index);
        // A file left by an interrupted row (never published) may still be here.
        remove_if_present(&path)?;
        // checked: a wrapped length would make a file smaller than the capacity that the chunk then writes into
        let len =
            PAGE.checked_add(capacity).ok_or_else(|| std::io::Error::new(ErrorKind::InvalidInput, "pending chunk size is too large"))?;
        let file = create_file(&path, &header, len)?;
        let chunk = Arc::new(Chunk { map: map(&file, true)?, start, capacity });
        let mut next: Vec<Arc<Chunk>> = chunks.to_vec();
        next.push(chunk.clone());
        self.chunks.store(next);
        Ok(chunk)
    }

    /// A snapshot of the published bytes up to `limit` (at most the published length), readable without locks. Holds
    /// the chunks it covers mapped.
    pub(crate) fn view(&self, limit: u64) -> RegionView {
        // The chunk count is loaded after the length, so it covers every published byte (see `refresh`).
        let limit = limit.min(self.published_len());
        let counted = self.counters.load(self.chunks_slot) as usize;
        let chunks = self.chunks.load();
        // A reader that has not refreshed may have fewer chunks mapped: then the view ends where they end.
        let chunks: Vec<Arc<Chunk>> = chunks.iter().take(counted).cloned().collect();
        let limit = match chunks.last() {
            Some(last) => limit.min(last.end()),
            None => 0,
        };
        RegionView { chunks, limit }
    }

    /// The chunk holding `offset` and the logical end of the readable bytes in it (at most `limit`).
    fn locate(&self, offset: u64, limit: u64) -> Result<(Arc<Chunk>, u64)> {
        let limit = limit.min(self.published_len());
        let chunks = self.chunks.load();
        let index = chunks.partition_point(|c| c.start <= offset);
        let chunk = index.checked_sub(1).map(|i| &chunks[i]).ok_or_else(|| Error::Corrupt("mapped offset"))?;
        let next = chunks.get(index).map_or(u64::MAX, |c| c.start);
        let end = next.min(limit).min(chunk.end());
        if offset >= end {
            return Err(Error::Corrupt("mapped offset past the published bytes"));
        }
        Ok((chunk.clone(), end))
    }

    /// The published bytes from `offset` to the end of its chunk (or `limit`, or the published length, whichever comes
    /// first). An entry never crosses a chunk, so a whole entry starting at `offset` is in the result.
    pub(crate) fn slice_from(&self, offset: u64, limit: u64) -> Result<MappedSlice> {
        let (chunk, end) = self.locate(offset, limit)?;
        let start = offset - chunk.start;
        Ok(MappedSlice { len: (end - offset) as usize, offset: start as usize, chunk })
    }

    /// The `len` published bytes at `offset`, which must lie in one chunk (one entry, or part of one).
    pub(crate) fn read(&self, offset: u64, len: u64, limit: u64) -> Result<MappedSlice> {
        if len == 0 {
            return Err(Error::Corrupt("empty mapped read"));
        }
        let mut slice = self.slice_from(offset, limit)?;
        if (slice.len as u64) < len {
            return Err(Error::Corrupt("mapped read past the end of its chunk"));
        }
        slice.len = len as usize;
        Ok(slice)
    }

    /// The published bytes `start..end`, borrowed when they lie in one chunk and copied otherwise.
    pub(crate) fn range(&self, start: u64, end: u64, limit: u64) -> Result<RegionBytes> {
        if start >= end {
            return Ok(RegionBytes::Owned(Vec::new()));
        }
        let first = self.slice_from(start, limit)?;
        if first.len as u64 >= end - start {
            return Ok(RegionBytes::Mapped(self.read(start, end - start, limit)?));
        }
        let mut out = Vec::with_capacity((end - start) as usize);
        let mut at = start;
        while at < end {
            let slice = self.slice_from(at, limit)?;
            let take = (slice.len as u64).min(end - at) as usize;
            out.extend_from_slice(&slice[..take]);
            at += take as u64;
        }
        Ok(RegionBytes::Owned(out))
    }
}

impl RegionWriter {
    /// Whether this is the writer of `region`.
    pub(crate) fn belongs_to(&self, region: &Region) -> bool {
        region.writable && region.id == self.region
    }

    /// Panics if `region` is not the region this writer was made for: the writer's cursor says nothing about another
    /// region, and the soundness of `append` rests on it.
    fn check(&self, region: &Region) {
        assert!(self.belongs_to(region), "a region writer used with another region");
    }

    /// The length written so far, published or not.
    pub(crate) fn written_len(&self) -> u64 {
        self.cursor
    }

    /// Appends `bytes` after everything written so far, without publishing them, and returns their logical offset. The
    /// bytes never cross a chunk.
    pub(crate) fn append(&mut self, region: &Region, bytes: &[u8]) -> Result<u64> {
        self.check(region);
        let offset = self.cursor;
        if bytes.is_empty() {
            return Ok(offset);
        }
        let len = bytes.len() as u64;
        // every chunk starts at or before the cursor (`open` and `rollback` remove the others); checked all the same,
        // since the pointer arithmetic below rests on it
        let fits = match &self.last {
            Some(last) => {
                let into = offset.checked_sub(last.start).ok_or(Error::Corrupt("region cursor before its last chunk"))?;
                into.checked_add(len).is_some_and(|end| end <= last.capacity)
            }
            None => false,
        };
        if !fits {
            self.last = Some(region.new_chunk(offset, len)?);
        }
        let chunk = self.last.as_ref().expect("the last chunk was just checked or made");
        // SAFETY: `offset - start + len <= capacity`, so the destination is inside the chunk's data. The bytes at and after
        // the cursor are not published, so no reader holds a slice of them. The writer is unique: `append` takes
        // `&mut RegionWriter`, and one `RegionWriter` exists per writable region (created by `Region::open`, not
        // `Clone`; `check` made sure that this one belongs to `region`), so no other write to these bytes runs now.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), chunk.data().add((offset - chunk.start) as usize), bytes.len());
        }
        if let Some(sums) = &mut self.sums {
            sums.written.update(bytes);
        }
        self.cursor = offset + len;
        Ok(offset)
    }

    /// Publishes everything written so far (the chunk count, then the length).
    ///
    /// A region with a checksum stores it first: the sum of before into `prev`, then the new one into `sum`. In every
    /// state between these stores one of the two slots is for the published length, so a writer killed here leaves a
    /// region that the next open can check. The slots are in the page of the length: after a power loss they are of
    /// the same moment as the length, whatever the pages of the bytes are.
    pub(crate) fn publish(&mut self, region: &Region) {
        self.check(region);
        if let (Some(slot), Some(sums)) = (region.sum_slot, &mut self.sums)
            && self.cursor != region.counters.load(region.len_slot)
        {
            region.counters.store(slot + 1, region.counters.load(slot));
            region.counters.store(slot, pack_sum(self.cursor, sums.written.digest()));
            sums.published.clone_from(&sums.written);
        }
        let count = region.chunks.load().len();
        region.counters.store(region.chunks_slot, count as u64);
        region.counters.store(region.len_slot, self.cursor);
    }

    /// Forgets everything written since the last publish and deletes the chunk files created for it.
    pub(crate) fn rollback(&mut self, region: &Region) -> Result<()> {
        self.check(region);
        self.cursor = region.counters.load(region.len_slot);
        if let Some(sums) = &mut self.sums {
            sums.written.clone_from(&sums.published);
        }
        let counted = region.counters.load(region.chunks_slot) as usize;
        let chunks = region.chunks.load();
        if chunks.len() > counted {
            // Unpublished chunks are unmapped before they are deleted (required on Windows): the list and this writer
            // hold them, and a reader only for the moment it copies the published part of a list it loaded before.
            self.last = chunks[..counted].last().cloned();
            region.chunks.store(chunks[..counted].to_vec());
            drop(chunks);
            remove_chunk_files(&region.base, counted)?;
        }
        Ok(())
    }

    /// Whether the last chunk holds a byte that is not 0 at or after the logical offset `from` (at or past the cursor): data
    /// that nothing published. For the recovery of a writer, which asks whether more was written than the counters
    /// say (they can come back from a power loss older than the bytes).
    pub(crate) fn has_data_from(&self, region: &Region, from: u64) -> bool {
        self.check(region);
        let Some(chunk) = &self.last else { return false };
        let Some(start) = from.max(self.cursor).checked_sub(chunk.start).filter(|&start| start < chunk.capacity) else { return false };
        // SAFETY: `start..capacity` is inside the chunk's data, at or after the cursor: bytes that no reader has a slice
        // of and that only this writer writes (see `append`), which `&self` excludes while the slice exists.
        let rest = unsafe { std::slice::from_raw_parts(chunk.data().add(start as usize), (chunk.capacity - start) as usize) };
        rest.iter().any(|&byte| byte != 0)
    }

    /// Fills the last chunk with zeros from the cursor on: what [`RegionWriter::has_data_from`] found there is of rows
    /// that are lost, and the next open would find the same bytes again (rows written from here overwrite only as far
    /// as they reach).
    pub(crate) fn clear_unpublished(&mut self, region: &Region) {
        self.check(region);
        let Some(chunk) = &self.last else { return };
        let Some(start) = self.cursor.checked_sub(chunk.start).filter(|&start| start < chunk.capacity) else { return };
        // SAFETY: `start..capacity` is inside the chunk's data, at or after the cursor: bytes that are not published,
        // so no reader holds a slice of them, and that only this writer writes (see `append`; `&mut self`).
        unsafe { std::ptr::write_bytes(chunk.data().add(start as usize), 0, (chunk.capacity - start) as usize) };
    }

    /// Whether the written bytes at `offset` (published or not) equal `bytes` (for the whole-string dedup, which may
    /// reuse an entry written earlier in the same row).
    pub(crate) fn written_eq(&self, region: &Region, offset: u64, bytes: &[u8]) -> bool {
        self.check(region);
        let len = bytes.len() as u64;
        if offset.checked_add(len).is_none_or(|end| end > self.cursor) {
            return false;
        }
        let chunks = region.chunks.load();
        let index = chunks.partition_point(|c| c.start <= offset);
        let Some(chunk) = index.checked_sub(1).map(|i| &chunks[i]) else { return false };
        let end = chunks.get(index).map_or(u64::MAX, |c| c.start).min(chunk.end());
        if offset + len > end {
            return false;
        }
        // SAFETY: the range is inside the chunk's data and below the cursor. Only this writer writes to the region
        // (see `append`), it writes at or after its cursor, and the cursor only goes back in `rollback`: both need
        // `&mut self`, which the borrow of `self` excludes while the slice exists. `chunks` keeps the chunk mapped.
        let written = unsafe { std::slice::from_raw_parts(chunk.data().add((offset - chunk.start) as usize), bytes.len()) };
        written == bytes
    }
}

/// A snapshot of the published bytes `0..len()` of a region (see [`Region::view`]). Lookups take no lock.
pub(crate) struct RegionView {
    chunks: Vec<Arc<Chunk>>,
    limit: u64,
}

impl RegionView {
    /// Number of bytes in the view.
    pub(crate) fn len(&self) -> u64 {
        self.limit
    }

    /// The bytes from `offset` to the end of its chunk or of the view. A whole entry starting at `offset` is in it.
    pub(crate) fn slice_from(&self, offset: u64) -> Result<&[u8]> {
        let index = self.chunks.partition_point(|c| c.start <= offset);
        let chunk = index.checked_sub(1).map(|i| &self.chunks[i]).ok_or_else(|| Error::Corrupt("mapped offset"))?;
        let end = self.chunks.get(index).map_or(u64::MAX, |c| c.start).min(self.limit).min(chunk.end());
        if offset >= end {
            return Err(Error::Corrupt("mapped offset past the published bytes"));
        }
        // SAFETY: `offset..end` is inside the chunk's data and below a published length; published bytes are never
        // written again, and the view holds the chunk mapped for as long as the slice borrows it.
        Ok(unsafe { std::slice::from_raw_parts(chunk.data().add((offset - chunk.start) as usize), (end - offset) as usize) })
    }

    /// The `len` bytes at `offset`, which must lie in one chunk.
    pub(crate) fn read(&self, offset: u64, len: u64) -> Result<&[u8]> {
        let slice = self.slice_from(offset)?;
        slice.get(..len as usize).ok_or_else(|| Error::Corrupt("mapped read past the end of its chunk"))
    }

    /// The bytes `start..end`, borrowed when they lie in one chunk, copied otherwise.
    pub(crate) fn range(&self, start: u64, end: u64) -> Result<std::borrow::Cow<'_, [u8]>> {
        if start >= end {
            return Ok(std::borrow::Cow::Borrowed(&[]));
        }
        let first = self.slice_from(start)?;
        if first.len() as u64 >= end - start {
            return Ok(std::borrow::Cow::Borrowed(&first[..(end - start) as usize]));
        }
        let mut out = Vec::with_capacity((end - start) as usize);
        let mut at = start;
        while at < end {
            let slice = self.slice_from(at)?;
            let take = (slice.len() as u64).min(end - at) as usize;
            out.extend_from_slice(&slice[..take]);
            at += take as u64;
        }
        Ok(std::borrow::Cow::Owned(out))
    }
}

/// Deletes the chunk files of the region at `base` from index `from` on, and their temporary files. Chunk files are
/// created in order, so this stops at the first index that has neither.
pub(crate) fn remove_chunk_files(base: &Path, from: usize) -> Result<()> {
    let mut index = from;
    loop {
        let path = chunk_path(base, index);
        let removed = remove_if_present(&path)?;
        let removed_tmp = remove_if_present(&tmp_path(&path))?;
        if !removed && !removed_tmp {
            return Ok(());
        }
        index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    const SMALL: ChunkSizes = ChunkSizes { min: 4096, max: 16384 };

    fn open_writer(base: &Path, counters: Arc<CounterFile>) -> (Region, RegionWriter) {
        let (region, writer) = Region::open(base, counters, 0, 1, SMALL, true).unwrap();
        (region, writer.expect("a writable region has a writer"))
    }

    fn writer(dir: &Path) -> (Arc<CounterFile>, Region, RegionWriter) {
        let counters = Arc::new(CounterFile::create(&dir.join("r.ctr"), 4).unwrap());
        let (region, writer) = open_writer(&dir.join("r"), counters.clone());
        (counters, region, writer)
    }

    fn reader(dir: &Path, sizes: ChunkSizes) -> Region {
        let counters = Arc::new(CounterFile::open(&dir.join("r.ctr"), false).unwrap());
        let (region, writer) = Region::open(&dir.join("r"), counters, 0, 1, sizes, false).unwrap();
        assert!(writer.is_none(), "a read-only region has no writer");
        region
    }

    /// A test record: `[u64 number][u32 payload length][payload]`, the payload bytes derived from the number.
    fn record(number: u64, payload: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + payload);
        out.extend_from_slice(&number.to_le_bytes());
        out.extend_from_slice(&(payload as u32).to_le_bytes());
        out.extend((0..payload).map(|j| (number as u8).wrapping_add(j as u8)));
        out
    }

    /// Parses the record at the start of `bytes`, checks its payload and returns (number, length in bytes).
    fn parse(bytes: &[u8]) -> (u64, u64) {
        let number = u64_at(bytes, 0);
        let payload = u32_at(bytes, 8) as usize;
        let body = &bytes[12..12 + payload];
        assert!(body.iter().enumerate().all(|(j, &b)| b == (number as u8).wrapping_add(j as u8)), "payload of record {number}");
        (number, 12 + payload as u64)
    }

    fn read_all(region: &Region, limit: u64) -> Vec<u64> {
        let mut at = 0;
        let mut numbers = Vec::new();
        while at < limit {
            let (number, len) = parse(&region.slice_from(at, limit).unwrap());
            numbers.push(number);
            at += len;
        }
        assert_eq!(at, limit);
        numbers
    }

    fn payload_of(number: u64) -> usize {
        if number % 97 == 5 { 40_000 } else { (number % 300) as usize }
    }

    /// A region with a checksum, with `records` records published; returns the slots as they were before the last
    /// publish and after it: (prev, sum, chunks, len).
    fn summed(dir: &Path, counters: &Arc<CounterFile>, records: u64) -> ([u64; 4], [u64; 4]) {
        let slots = || [counters.load(3), counters.load(2), counters.load(1), counters.load(0)];
        let (region, writer) = Region::open_with_sum(&dir.join("r"), counters.clone(), (0, 1, Some(2)), SMALL, true).unwrap();
        let mut writer = writer.unwrap();
        let mut before = slots();
        for number in 0..records {
            before = slots();
            // the last record opens a chunk of its own: the chunk count moves with it
            let payload = if number + 1 == records { 20_000 } else { payload_of(number) };
            writer.append(&region, &record(number, payload)).unwrap();
            writer.publish(&region);
        }
        (before, slots())
    }

    /// A writer killed between any two of the stores of a publish leaves a region that opens, with the bytes of the
    /// publish before; every later publish and open works. A page that is no state of a writer is refused.
    #[test]
    fn a_checksum_is_for_the_published_bytes_in_every_cut_of_a_publish() {
        // the stores of a publish in their order: prev, sum, chunks, len
        for cut in 0..=4 {
            let dir = tempfile::tempdir().unwrap();
            let counters = Arc::new(CounterFile::create(&dir.path().join("c"), 4).unwrap());
            let (before, after) = summed(dir.path(), &counters, 12);
            assert!(after[1] != 0 && after[0] != after[1] && before[3] < after[3] && before[2] < after[2], "{before:?} {after:?}");
            // `before[0]` is the sum of two publishes ago: the first store of the last publish made it `before[1]`
            let stored = [before[1], after[1], after[2], after[3]];
            let state: Vec<u64> = (0..4).map(|i| if i < cut { stored[i] } else { before[i] }).collect();
            for (slot, value) in [3, 2, 1, 0].into_iter().zip(&state) {
                counters.store(slot, *value);
            }
            let published = if cut == 4 { 12 } else { 11 };
            for writable in [false, true] {
                let (region, writer) =
                    Region::open_with_sum(&dir.path().join("r"), counters.clone(), (0, 1, Some(2)), SMALL, writable).unwrap();
                assert_eq!(read_all(&region, region.published_len()).len(), published, "cut {cut}, writable {writable}");
                if let Some(mut writer) = writer {
                    assert_eq!(counters.load(2), counters.load(3), "cut {cut}: both slots say the length after a writable open");
                    for number in 100..103 {
                        writer.append(&region, &record(number, payload_of(number))).unwrap();
                        writer.rollback(&region).unwrap();
                        writer.append(&region, &record(number, payload_of(number))).unwrap();
                        writer.publish(&region);
                    }
                }
            }
            let (region, _) = Region::open_with_sum(&dir.path().join("r"), counters.clone(), (0, 1, Some(2)), SMALL, true).unwrap();
            assert_eq!(read_all(&region, region.published_len()).len(), published + 3, "cut {cut}");
            drop(region);
            // sums of other lengths: no state of a writer
            counters.store(2, pack_sum(1, 1));
            counters.store(3, pack_sum(2, 2));
            for writable in [false, true] {
                let opened = Region::open_with_sum(&dir.path().join("r"), counters.clone(), (0, 1, Some(2)), SMALL, writable);
                assert!(matches!(opened, Err(Error::Corrupt("pending checksum of another length"))), "cut {cut}");
            }
        }
    }

    /// What a power loss leaves: the counters of a late moment and a page of the bytes as zeros (or of an earlier
    /// moment). A region with a checksum refuses it; one without (a counter file of an older writer) takes it.
    #[test]
    fn published_bytes_that_do_not_match_their_checksum_are_corrupt() {
        for sums in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("c");
            let counters = if sums { CounterFile::create(&path, 4) } else { CounterFile::create_without_sums(&path, 4) };
            let counters = Arc::new(counters.unwrap());
            assert_eq!(counters.has_sums(), sums);
            let sum = sums.then_some(2);
            let (region, writer) = Region::open_with_sum(&dir.path().join("r"), counters.clone(), (0, 1, sum), SMALL, true).unwrap();
            let mut writer = writer.unwrap();
            for number in 0..40 {
                writer.append(&region, &record(number, 200)).unwrap();
                writer.publish(&region);
            }
            assert_eq!(counters.load(2) != 0, sums);
            drop((region, writer));
            let chunk = chunk_path(&dir.path().join("r"), 0);
            let mut bytes = std::fs::read(&chunk).unwrap();
            // within a payload, so that the records still parse
            bytes[PAGE as usize + 2 * 212 + 12..PAGE as usize + 2 * 212 + 100].fill(0);
            std::fs::write(&chunk, &bytes).unwrap();
            for writable in [false, true] {
                let opened = Region::open_with_sum(&dir.path().join("r"), counters.clone(), (0, 1, sum), SMALL, writable);
                match opened {
                    Err(Error::Corrupt("pending bytes do not match their checksum")) => assert!(sums),
                    Ok(_) => assert!(!sums),
                    Err(e) => panic!("{e:?}"),
                }
            }
            // an older writer must not append to a file with checksums: it does not know the format
            let header = std::fs::read(&path).unwrap();
            assert_eq!(u32_at(&header, 8), if sums { FORMAT_SUMS } else { FORMAT });
        }
    }

    #[test]
    fn counter_file_round_trip_and_checks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c");
        let counters = CounterFile::create(&path, 3).unwrap();
        counters.store(2, 42);
        assert!(matches!(CounterFile::create(&path, 3), Err(Error::Io(e)) if e.kind() == ErrorKind::AlreadyExists));
        let reader = CounterFile::open(&path, false).unwrap();
        assert_eq!((reader.slots(), reader.load(0), reader.load(2)), (3, 0, 42));
        counters.store(0, 7);
        assert_eq!(reader.load(0), 7, "a store is seen through another mapping");
        drop((counters, reader));

        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] = b'X';
        std::fs::write(&path, &bytes).unwrap();
        assert!(matches!(CounterFile::open(&path, false), Err(Error::Corrupt(_))));
        bytes[0] = b'L';
        bytes[8] = 9;
        std::fs::write(&path, &bytes).unwrap();
        assert!(matches!(CounterFile::open(&path, false), Err(Error::UnsupportedVersion)));
        std::fs::write(&path, &bytes[..100]).unwrap();
        assert!(matches!(CounterFile::open(&path, false), Err(Error::Corrupt(_))));
    }

    #[test]
    fn chunk_capacities_grow_and_fit_large_entries() {
        let sizes = ChunkSizes { min: 4096, max: 32768 };
        let caps: Vec<u64> = (0..6).map(|i| sizes.capacity(i, 1)).collect();
        assert_eq!(caps, [4096, 8192, 16384, 32768, 32768, 32768]);
        assert_eq!(sizes.capacity(0, 50_000), 53_248);
        assert_eq!(sizes.capacity(200, 1), 32768);
        assert_eq!(ChunkSizes { min: 1, max: 1 }.capacity(0, 1), PAGE);
    }

    #[test]
    fn appends_are_invisible_until_published() {
        let dir = tempfile::tempdir().unwrap();
        let (_counters, region, mut w) = writer(dir.path());
        let other = reader(dir.path(), SMALL);
        assert_eq!(w.append(&region, &record(0, 10)).unwrap(), 0);
        assert_eq!((w.written_len(), region.published_len(), other.refresh().unwrap()), (22, 0, 0));
        assert!(region.slice_from(0, u64::MAX).is_err(), "unpublished bytes cannot be read, even by the writer");
        w.publish(&region);
        assert_eq!(other.refresh().unwrap(), 22);
        assert_eq!(read_all(&other, 22), [0]);
        assert_eq!(read_all(&region, region.published_len()), [0]);
        assert_eq!(w.append(&region, &[]).unwrap(), 22);
    }

    /// A writer killed between the two stores of `publish`: the chunk count names a chunk that starts past the length.
    /// Before the fix the next writer's cursor sat before that chunk, and `append` wrapped `offset - start`.
    #[test]
    fn a_publish_cut_between_its_two_stores_is_recovered() {
        let dir = tempfile::tempdir().unwrap();
        let (counters, region, mut w) = writer(dir.path());
        w.append(&region, &record(0, 1000)).unwrap();
        w.publish(&region);
        let published = region.published_len();
        // the row that is cut: one entry still fits the first chunk, the next one needs a new chunk
        w.append(&region, &record(1, 1000)).unwrap();
        w.append(&region, &record(2, 4000)).unwrap();
        assert_eq!(region.chunk_count(), 2);
        counters.store(1, 2); // the count is stored, the length is not
        drop((region, w));

        // a reader in the window does not map the chunk that holds nothing published
        let other = reader(dir.path(), SMALL);
        assert_eq!((other.refresh().unwrap(), other.chunk_count()), (published, 1));
        // nor fails when the reopening writer has deleted it while the count still names it
        let base = dir.path().join("r");
        std::fs::copy(chunk_path(&base, 1), dir.path().join("kept")).unwrap();
        std::fs::remove_file(chunk_path(&base, 1)).unwrap();
        let late = reader(dir.path(), SMALL);
        assert_eq!((late.refresh().unwrap(), late.chunk_count()), (published, 1));
        std::fs::rename(dir.path().join("kept"), chunk_path(&base, 1)).unwrap();

        let (region, mut w) = open_writer(&dir.path().join("r"), counters.clone());
        assert_eq!((region.chunk_count(), counters.load(1), w.written_len()), (1, 1, published));
        // a smaller entry than the first one that was cut, then one that needs a new chunk
        for (number, payload) in [(3, 10), (4, 4000), (5, 20)] {
            w.append(&region, &record(number, payload)).unwrap();
        }
        w.publish(&region);
        let len = other.refresh().unwrap();
        assert_eq!(read_all(&other, len), [0, 3, 4, 5]);
        assert_eq!(read_all(&region, region.published_len()), [0, 3, 4, 5]);
    }

    /// The same cut when the counted chunk starts exactly at the published length (the cut row opened the chunk). A writer
    /// that kept it would put a bigger entry in a second chunk with the same start, and no reader could open the region.
    #[test]
    fn a_publish_cut_at_a_chunk_boundary_leaves_no_two_chunks_with_one_start() {
        let dir = tempfile::tempdir().unwrap();
        let (counters, region, mut w) = writer(dir.path());
        w.append(&region, &record(0, 1000)).unwrap();
        w.publish(&region);
        let published = region.published_len();
        w.append(&region, &record(1, 4000)).unwrap(); // does not fit the rest of the first chunk
        assert_eq!(region.chunk_count(), 2);
        counters.store(1, 2); // the count is stored, the length is not
        drop((region, w));

        let other = reader(dir.path(), SMALL);
        assert_eq!((other.refresh().unwrap(), other.chunk_count()), (published, 1), "it holds nothing published");
        let (region, mut w) = open_writer(&dir.path().join("r"), counters.clone());
        assert_eq!((region.chunk_count(), counters.load(1), w.written_len()), (1, 1, published));
        // bigger than the chunk that was cut would have been
        for (number, payload) in [(2, 9000), (3, 10)] {
            w.append(&region, &record(number, payload)).unwrap();
        }
        w.publish(&region);
        let fresh = reader(dir.path(), SMALL);
        let len = fresh.refresh().unwrap();
        assert_eq!(read_all(&fresh, len), [0, 2, 3]);
        assert_eq!(read_all(&region, region.published_len()), [0, 2, 3]);
    }

    #[test]
    fn entries_never_cross_chunks_and_readers_follow_new_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let (_counters, region, mut w) = writer(dir.path());
        let other = reader(dir.path(), SMALL);
        let mut expected_len = 0;
        for number in 0..400 {
            let bytes = record(number, payload_of(number));
            let offset = w.append(&region, &bytes).unwrap();
            assert_eq!(offset, expected_len, "logical offsets are dense");
            expected_len += bytes.len() as u64;
            if number % 7 == 0 {
                w.publish(&region);
            }
        }
        w.publish(&region);
        assert!(region.chunk_count() > 10);
        let len = other.refresh().unwrap();
        assert_eq!(len, expected_len);
        assert_eq!(other.chunk_count(), region.chunk_count());
        assert_eq!(read_all(&other, len), (0..400).collect::<Vec<_>>());
        // a range across chunks is copied, one inside a chunk is borrowed
        let whole = other.range(0, len, len).unwrap();
        assert!(matches!(whole, RegionBytes::Owned(_)));
        assert_eq!(whole.len() as u64, len);
        assert!(matches!(other.range(0, 12, len).unwrap(), RegionBytes::Mapped(_)));
        assert_eq!(&*other.range(0, 12, len).unwrap(), &whole[..12]);
        // a limit below the published length hides the rest
        assert_eq!(read_all(&other, 12 + 13), [0, 1]);
        assert!(other.read(0, len, len).is_err(), "a read must stay in one chunk");
    }

    #[test]
    #[should_panic(expected = "a region writer used with another region")]
    fn a_writer_only_writes_its_own_region() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (_counters_a, region_a, _writer_a) = writer(a.path());
        let (_counters_b, _region_b, mut writer_b) = writer(b.path());
        let _ = writer_b.append(&region_a, b"bytes");
    }

    /// Reader threads that map the same new chunks at once all end with the whole list, whoever stores it.
    #[test]
    fn concurrent_refreshes_keep_every_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let (_counters, region, mut w) = writer(dir.path());
        let other = Arc::new(reader(dir.path(), SMALL));
        let mut len = 0;
        for round in 0..20u64 {
            for number in round * 20..(round + 1) * 20 {
                len += record(number, 3000).len() as u64;
                w.append(&region, &record(number, 3000)).unwrap();
            }
            w.publish(&region);
            let threads: Vec<_> = (0..4)
                .map(|_| {
                    let other = other.clone();
                    std::thread::spawn(move || {
                        let seen = other.refresh().unwrap();
                        read_all(&other, seen).len() as u64
                    })
                })
                .collect();
            for t in threads {
                assert_eq!(t.join().unwrap(), (round + 1) * 20);
            }
            assert_eq!((other.refresh().unwrap(), other.chunk_count()), (len, region.chunk_count()));
        }
    }

    #[test]
    fn rollback_forgets_unpublished_bytes_and_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let (_counters, region, mut w) = writer(dir.path());
        w.append(&region, &record(0, 3000)).unwrap();
        w.publish(&region);
        // does not fit in the first chunk: creates chunk 1, which is never published
        w.append(&region, &record(1, 3000)).unwrap();
        assert!(chunk_path(&dir.path().join("r"), 1).exists());
        w.rollback(&region).unwrap();
        assert!(!chunk_path(&dir.path().join("r"), 1).exists());
        assert_eq!((w.written_len(), region.chunk_count()), (3012, 1));
        // writing continues as if the rolled-back row never happened
        w.append(&region, &record(2, 50)).unwrap();
        w.append(&region, &record(3, 3000)).unwrap();
        w.publish(&region);
        assert_eq!(read_all(&region, region.published_len()), [0, 2, 3]);
        assert_eq!(read_all(&reader(dir.path(), SMALL), region.published_len()), [0, 2, 3]);
    }

    #[test]
    fn reopening_a_writer_recovers_the_published_state() {
        let dir = tempfile::tempdir().unwrap();
        {
            let (_counters, region, mut w) = writer(dir.path());
            for number in 0..50 {
                w.append(&region, &record(number, payload_of(number))).unwrap();
            }
            w.publish(&region);
            // unpublished: a partial row in the last chunk and a new chunk, as left by a crash
            w.append(&region, &record(50, 100)).unwrap();
            w.append(&region, &record(51, 20_000)).unwrap();
            std::fs::write(tmp_path(&chunk_path(&dir.path().join("r"), region.chunk_count())), b"junk").unwrap();
        }
        let counters = Arc::new(CounterFile::open(&dir.path().join("r.ctr"), true).unwrap());
        let (region, mut w) = open_writer(&dir.path().join("r"), counters);
        let published = region.published_len();
        assert_eq!(w.written_len(), published);
        assert!(!chunk_path(&dir.path().join("r"), region.chunk_count()).exists());
        assert!(!tmp_path(&chunk_path(&dir.path().join("r"), region.chunk_count() + 1)).exists());
        assert_eq!(read_all(&region, published), (0..50).collect::<Vec<_>>());
        w.append(&region, &record(52, 10)).unwrap();
        w.publish(&region);
        let mut expected: Vec<u64> = (0..50).collect();
        expected.push(52);
        assert_eq!(read_all(&reader(dir.path(), SMALL), region.published_len()), expected);
    }

    #[test]
    fn corrupt_chunk_headers_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (_counters, region, mut w) = writer(dir.path());
        w.append(&region, &record(0, 3000)).unwrap();
        w.append(&region, &record(1, 3000)).unwrap();
        w.publish(&region);
        drop(region);
        let path = chunk_path(&dir.path().join("r"), 1);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[24..32].copy_from_slice(&0u64.to_le_bytes()); // start offset 0 for the second chunk
        std::fs::write(&path, &bytes).unwrap();
        let counters = Arc::new(CounterFile::open(&dir.path().join("r.ctr"), false).unwrap());
        assert!(matches!(Region::open(&dir.path().join("r"), counters, 0, 1, SMALL, false).map(|_| ()), Err(Error::Corrupt(_))));
    }

    /// Entry point of the child processes of the cross-process tests; does nothing in a normal test run.
    #[test]
    fn child_process_entry() {
        let Ok(spec) = std::env::var("LSQ_MAPPED_CHILD") else { return };
        let (role, dir) = spec.split_once(':').unwrap();
        let dir = Path::new(dir);
        let (counters, region, mut w) = writer(dir);
        match role {
            "write" => {
                for number in 0..3000 {
                    w.append(&region, &record(number, payload_of(number))).unwrap();
                    if number % 5 == 0 {
                        w.publish(&region);
                    }
                }
                w.publish(&region);
                counters.store(2, 1);
            }
            "abort" => {
                for number in 0..10 {
                    w.append(&region, &record(number, 1000)).unwrap();
                }
                w.publish(&region);
                counters.store(2, region.chunk_count() as u64);
                // half a row in a new chunk, then the process dies without unwinding
                w.append(&region, &record(10, 20_000)).unwrap();
                std::process::abort();
            }
            other => panic!("unknown child role {other}"),
        }
    }

    fn spawn_child(role: &str, dir: &Path) -> std::process::Child {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "io::mapped::tests::child_process_entry", "--test-threads=1", "--nocapture"])
            .env("LSQ_MAPPED_CHILD", format!("{role}:{}", dir.display()))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    fn reader_process_follows_a_writer_process() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = spawn_child("write", dir.path());
        let deadline = Instant::now() + Duration::from_secs(60);
        while !dir.path().join("r.ctr").exists() {
            assert!(Instant::now() < deadline, "the writer process did not start");
            std::thread::sleep(Duration::from_millis(1));
        }
        let counters = Arc::new(CounterFile::open(&dir.path().join("r.ctr"), false).unwrap());
        let (region, _) = Region::open(&dir.path().join("r"), counters.clone(), 0, 1, SMALL, false).unwrap();
        let (mut at, mut next, mut refreshes) = (0, 0, 0);
        loop {
            assert!(Instant::now() < deadline, "the reader did not see every record");
            let done = counters.load(2) == 1;
            let len = region.refresh().unwrap();
            refreshes += 1;
            while at < len {
                let (number, size) = parse(&region.slice_from(at, len).unwrap());
                assert_eq!(number, next, "records arrive complete and in order");
                at += size;
                next += 1;
            }
            assert_eq!(at, len, "the published length ends on a record boundary");
            if done && next == 3000 {
                break;
            }
        }
        assert!(child.wait().unwrap().success());
        assert!(refreshes > 1);
    }

    #[test]
    fn a_writer_killed_in_the_middle_of_a_row_loses_only_that_row() {
        let dir = tempfile::tempdir().unwrap();
        let status = spawn_child("abort", dir.path()).wait().unwrap();
        assert!(!status.success(), "the child aborts");
        let base = dir.path().join("r");
        let counters = Arc::new(CounterFile::open(&dir.path().join("r.ctr"), true).unwrap());
        let counted = counters.load(2) as usize;
        assert!(chunk_path(&base, counted).exists(), "the unpublished chunk was left behind");

        // a reader sees the published rows while the writer is gone
        let other = reader(dir.path(), SMALL);
        assert_eq!(read_all(&other, other.refresh().unwrap()), (0..10).collect::<Vec<_>>());

        let (region, mut w) = open_writer(&base, counters);
        assert!(!chunk_path(&base, counted).exists(), "recovery deletes the unpublished chunk");
        assert_eq!(w.written_len(), 10 * 1012);
        w.append(&region, &record(11, 20_000)).unwrap();
        w.publish(&region);
        let mut expected: Vec<u64> = (0..10).collect();
        expected.push(11);
        assert_eq!(other.refresh().unwrap(), region.published_len());
        assert_eq!(read_all(&other, region.published_len()), expected);
    }
}
