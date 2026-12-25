//! The mapped pending buffer of a store (DESIGN.md 14): the rows of every frame since the last commit, kept in
//! memory-mapped files that outlive a crash of the writer process and that readers in other processes can search.
//!
//! One **epoch** is the buffered state between two commits. Its files, in the pending directory (by default the store
//! folder), are named after the store id and the epoch number:
//!
//! ```text
//! p-<store id>-<epoch>.hdr               counters: superseded_by, words region, next epoch
//! p-<store id>-<epoch>.words.<nnnn>      words added to the heap since the last commit
//! p-<store id>-<epoch>.f<id>.ctr         counters of frame <id>: cells and row-heap regions, first push time
//! p-<store id>-<epoch>.f<id>.cells.<nnnn> row-major cells and null bits
//! p-<store id>-<epoch>.f<id>.rheap.<nnnn> row heap (symbol streams and blobs)
//! ```
//!
//! A row is published by storing the words length, then the row-heap length, then the cells length (14.4).

use crate::dataframe::{DataFrameOptions, Prepared, RowEncoder};
use crate::dictionary::xxh3;
use crate::error::{Error, Result};
pub(crate) use crate::mapped::ChunkSizes;
use crate::mapped::{CounterFile, Region, RegionView, RegionWriter};
use crate::query::RowSource;
use crate::schema::Schema;
use crate::segment::SegmentInput;
use crate::snapshot::SnapshotOption;
use crate::types::Value;
use crate::varint;
use crate::words::{Words, WordsWriter};
use bytes::BytesMut;
use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

// Slots of the epoch header.
const SUPERSEDED: usize = 0;
const WORDS_LEN: usize = 1;
const WORDS_CHUNKS: usize = 2;
/// The epoch that receives the new rows while this one is being committed (DESIGN.md 14.17), or 0.
const NEXT: usize = 3;
/// The checksum of the words region and the one before it (`Region::open_with_sum`), in a header of format 2.
const WORDS_SUM: usize = 4;
const HEADER_SLOTS: usize = 8;
/// `superseded_by` of an epoch that ended because the store was sealed.
pub(crate) const SEALED: u64 = u64::MAX;

// Slots of a frame counter file.
const CELLS_LEN: usize = 0;
const CELLS_CHUNKS: usize = 1;
const RHEAP_LEN: usize = 2;
const RHEAP_CHUNKS: usize = 3;
const FIRST_PUSH: usize = 4;
/// The words of the word store when the last row was published: the rows name no ordinal from this count on. 0 in a
/// buffer that a writer of 0.8.1 or older wrote alone. It is in the page of the row count, so the two come back from a power
/// loss together, where the count of the words (the header of the epoch, another file) can come back older: recovery
/// then knows that rows name words that were lost.
const WORDS_NEEDED: usize = 5;
/// The checksums of the cells and of the row heap, each with the one before it, in a counter file of format 2.
const CELLS_SUM: usize = 6;
const RHEAP_SUM: usize = 8;
/// The number of the dataframe's row that is the first of this buffer, plus one: the rows committed and those frozen by a
/// commit when the buffer was made. 0: not known (a file of format 1). If the rows before it are fewer when a writer
/// opens (their buffer was lost or came back older), the rows of this buffer would be shown under other numbers.
const FIRST_ROW: usize = 10;
/// Slots of a frame counter file that a writer before the checksums made, and the least a file must have.
const FRAME_SLOTS: usize = 8;
/// Slots of a frame counter file made now.
const FRAME_SLOTS_SUMS: usize = 16;

/// The common start of the file names of one epoch.
pub(crate) fn epoch_prefix(store_id: u128, epoch: u64) -> String {
    format!("p-{store_id:032x}-{epoch}")
}

fn store_prefix(store_id: u128) -> String {
    format!("p-{store_id:032x}-")
}

/// Milliseconds since the Unix epoch (0 if the clock is before it).
pub(crate) fn now_unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Bytes of one row in the cells region: the cells, then the null bits, padded to a multiple of 8.
fn stride(columns: usize) -> u64 {
    ((columns * 8 + columns.div_ceil(8)).div_ceil(8) * 8) as u64
}

/// The epochs of `store_id` that have files in `dir` (from the header files and every other file name).
fn epochs_in(dir: &Path, store_id: u128) -> Result<Vec<u64>> {
    let prefix = store_prefix(store_id);
    let mut epochs = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(epochs),
        Err(e) => return Err(e.into()),
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(rest) = name.strip_prefix(&prefix)
            && let Some(Ok(epoch)) = rest.split('.').next().map(str::parse::<u64>)
            && !epochs.contains(&epoch)
        {
            epochs.push(epoch);
        }
    }
    epochs.sort_unstable();
    Ok(epochs)
}

/// Deletes the pending files of `store_id` in `dir`, except those of the epochs in `keep`. Before an epoch older than all
/// of `keep` is deleted, its header gets `superseded_by = superseded` if it has none yet (a commit interrupted after the
/// manifest was written), so readers still on it move on. Files that cannot be deleted (on Windows, while a reader maps
/// them) stay and are retried at the next call. Returns whether every file was deleted.
pub(crate) fn remove_other_epochs(dir: &Path, store_id: u128, keep: &[u64], superseded: u64) -> Result<bool> {
    let mut complete = true;
    // with nothing to keep (a sealed folder), every epoch is older than all of `keep`
    let oldest_kept = keep.iter().copied().min().unwrap_or(u64::MAX);
    for epoch in epochs_in(dir, store_id)? {
        if keep.contains(&epoch) {
            continue;
        }
        let prefix = epoch_prefix(store_id, epoch);
        if epoch < oldest_kept {
            match CounterFile::open(&dir.join(format!("{prefix}.hdr")), true) {
                // a header whose slot count is damaged cannot be read (and `load` panics on a slot it does not have)
                Ok(header) if header.slots() < HEADER_SLOTS => {}
                Ok(header) => {
                    if header.load(SUPERSEDED) == 0 {
                        header.store(SUPERSEDED, superseded);
                    }
                }
                // No header, or one nobody can read: no reader follows it, so there is nobody to move on.
                Err(Error::Io(e)) if e.kind() == ErrorKind::NotFound => {}
                Err(Error::Corrupt(_) | Error::UnsupportedVersion) => {}
                // A header that could not be opened now (no file handle left, permissions): a reader on the epoch
                // would not be moved on if its files went. They stay, and the next call tries again.
                Err(_) => {
                    complete = false;
                    continue;
                }
            }
        }
        // The record of the owner goes last: a reader of a copy of this store's folder that finds the other files
        // without it would take them for its own (`read_owner`).
        let mut ours: Vec<PathBuf> = Vec::new();
        for entry in std::fs::read_dir(dir)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.strip_prefix(&prefix).is_some_and(|rest| rest.starts_with('.')) {
                ours.push(entry.path());
            }
        }
        ours.sort_by_key(|path| path.extension().is_some_and(|ext| ext == "own"));
        for path in ours {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(_) => complete = false,
            }
        }
    }
    Ok(complete)
}

/// Whether an epoch of `store_id` with a number above `after` has a dataframe with published rows. A writer that opens
/// deletes such epochs as leftovers of a commit that never linked them (`next` is not set); with rows in them, the link
/// was lost instead (the header came back from a power loss as it was before), and so are the rows.
pub(crate) fn later_epoch_has_rows(dir: &Path, store_id: u128, after: u64) -> bool {
    let Ok(epochs) = epochs_in(dir, store_id) else { return false };
    let Ok(entries) = std::fs::read_dir(dir) else { return false };
    let names: Vec<String> = entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
    epochs.into_iter().filter(|&epoch| epoch > after).any(|epoch| {
        let prefix = format!("{}.f", epoch_prefix(store_id, epoch));
        // A counter file that counts rows, one that cannot be read, or a chunk of cells: chunks are made by the first
        // row, so an epoch that never got one has none.
        names.iter().filter(|name| name.starts_with(&prefix)).any(|name| {
            let counted =
                || CounterFile::open(&dir.join(name), false).map_or(true, |counters| counters.slots() == 0 || counters.load(CELLS_LEN) > 0);
            name.contains(".cells.") || (name.ends_with(".ctr") && counted())
        })
    })
}

/// The store that the pending files of an epoch in a shared `pending_dir` belong to: the canonical path of its folder,
/// from `<epoch>.own` (see [`Epoch::record_owner`]). `None` if the epoch has no such file: it is in the folder of its
/// store, or a writer of 0.8.1 or older made it.
pub(crate) fn read_owner(dir: &Path, store_id: u128, number: u64) -> Option<String> {
    let owner = std::fs::read_to_string(dir.join(format!("{}.own", epoch_prefix(store_id, number)))).ok()?;
    // The file is not synced: after a power loss it can be empty or zeros. What is not an absolute path is no record.
    (Path::new(&owner).is_absolute() && !owner.contains('\0')).then_some(owner)
}

/// Whether the header of an epoch exists (a read-only store whose pending files were missing checks for it).
pub(crate) fn epoch_exists(dir: &Path, store_id: u128, number: u64) -> bool {
    dir.join(format!("{}.hdr", epoch_prefix(store_id, number))).exists()
}

/// Deletes the files of one epoch, as far as possible (after a commit that failed before its manifest was written).
pub(crate) fn remove_epoch(dir: &Path, store_id: u128, number: u64) {
    let prefix = epoch_prefix(store_id, number);
    if let Ok(entries) = std::fs::read_dir(dir) {
        let ours =
            |entry: &std::fs::DirEntry| entry.file_name().to_string_lossy().strip_prefix(&prefix).is_some_and(|rest| rest.starts_with('.'));
        let mut paths: Vec<PathBuf> = entries.flatten().filter(ours).map(|entry| entry.path()).collect();
        // the record of the owner last, as in `remove_other_epochs`
        paths.sort_by_key(|path| path.extension().is_some_and(|ext| ext == "own"));
        for path in paths {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The files of one epoch that are shared by all its frames: the header and the words region.
///
/// This is the part that readers share. The writer's side of the words region is the [`EpochWriter`] that
/// [`Epoch::create`] and a writable [`Epoch::open`] return.
pub(crate) struct Epoch {
    number: u64,
    dir: PathBuf,
    prefix: String,
    header: Arc<CounterFile>,
    words: Region,
    /// Words in the heap when the epoch started; the words region holds the ordinals from here on.
    base_words: u32,
    sizes: ChunkSizes,
    writable: bool,
    /// Words of the region that are in the word store: published by the writer, or loaded by a reader or by recovery.
    /// With `loaded_bytes`, it is stored only by a thread that holds the writer of the word store (`publish_words` in
    /// a push, `load_words`) or, in a writer, the writer token (`sync_words` at a freeze, when no push runs), so the two
    /// change together for everyone who holds it; `has_new_words` reads one of them
    /// without it, as a hint.
    loaded_words: AtomicU32,
    /// Bytes of the region that hold those words.
    loaded_bytes: AtomicU64,
}

/// The writer of the words region of one epoch. One exists per writable epoch; the store keeps it in its writer state,
/// behind the writer token.
pub(crate) struct EpochWriter {
    region: RegionWriter,
}

impl Epoch {
    /// Creates the empty epoch `number` (its header; regions get chunk files on first use). Leftover files of the same
    /// epoch (from a commit that failed before its manifest) are deleted first.
    pub(crate) fn create(dir: &Path, store_id: u128, number: u64, base_words: u32, sizes: ChunkSizes) -> Result<(Arc<Self>, EpochWriter)> {
        std::fs::create_dir_all(dir)?;
        let prefix = epoch_prefix(store_id, number);
        for entry in std::fs::read_dir(dir)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.strip_prefix(&prefix).is_some_and(|rest| rest.starts_with('.')) {
                std::fs::remove_file(entry.path())?;
            }
        }
        let header = Arc::new(CounterFile::create(&dir.join(format!("{prefix}.hdr")), HEADER_SLOTS)?);
        let (epoch, writer) = Self::with_header(dir, prefix, number, header, base_words, sizes, true)?;
        Ok((epoch, writer.ok_or_else(|| Error::ReadOnly)?))
    }

    /// Opens epoch `number`; `None` if its header does not exist (never created, or lost with a tmpfs directory), or
    /// if its header or its words are damaged. A writable open returns the epoch's writer too.
    ///
    /// The files of an epoch appear whole (each by a rename), so a process that is killed never leaves them damaged. A
    /// power loss can: they are not synced, while the manifest that names them is. Such an epoch is taken as missing,
    /// as after a reboot with a tmpfs `pending_dir` (its rows are lost, `RecoveryReport::pending_files_missing`), rather
    /// than leave a folder that no store can open. A writable open then starts the epoch again, which deletes its files.
    pub(crate) fn open(
        dir: &Path,
        store_id: u128,
        number: u64,
        base_words: u32,
        sizes: ChunkSizes,
        writable: bool,
    ) -> Result<Option<(Arc<Self>, Option<EpochWriter>)>> {
        let prefix = epoch_prefix(store_id, number);
        let header = match CounterFile::open(&dir.join(format!("{prefix}.hdr")), writable) {
            Ok(header) => Arc::new(header),
            Err(Error::Io(e)) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(Error::Corrupt(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        if header.slots() < HEADER_SLOTS {
            return Ok(None);
        }
        match Self::with_header(dir, prefix, number, header, base_words, sizes, writable) {
            Ok(opened) => Ok(Some(opened)),
            // damaged, or a chunk of the words that its counter names is gone (the counter was made durable and the
            // chunk was not): for a writer the epoch is missing, as with a damaged header. A store that only reads
            // reports words that do not match their checksum: it cannot repair, and it would check them at every read.
            Err(Error::Corrupt(_)) if writable => Ok(None),
            Err(Error::Io(e)) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn with_header(
        dir: &Path,
        prefix: String,
        number: u64,
        header: Arc<CounterFile>,
        base_words: u32,
        sizes: ChunkSizes,
        writable: bool,
    ) -> Result<(Arc<Self>, Option<EpochWriter>)> {
        let sum = header.has_sums().then_some(WORDS_SUM);
        let slots = (WORDS_LEN, WORDS_CHUNKS, sum);
        let (words, writer) = Region::open_with_sum(&dir.join(format!("{prefix}.words")), header.clone(), slots, sizes, writable)?;
        let epoch = Self {
            number,
            dir: dir.to_path_buf(),
            prefix,
            header,
            words,
            base_words,
            sizes,
            writable,
            loaded_words: AtomicU32::new(0),
            loaded_bytes: AtomicU64::new(0),
        };
        Ok((Arc::new(epoch), writer.map(|region| EpochWriter { region })))
    }

    /// Writer: records `owner`, the canonical path of the store's folder, beside the files of the epoch (`<epoch>.own`,
    /// whole by a rename). A copy of the folder has the same store id, and in a shared `pending_dir` that is the same
    /// file names: a writer tells its files from the original's by the lock of the directory, which a store that only
    /// reads must not open (closing a handle of a lock file releases the lock of the process). It reads this instead.
    pub(crate) fn record_owner(&self, owner: &str) -> Result<()> {
        let path = self.dir.join(format!("{}.own", self.prefix));
        if std::fs::read_to_string(&path).is_ok_and(|recorded| recorded == owner) {
            return Ok(());
        }
        let tmp = self.dir.join(format!("{}.own.tmp", self.prefix));
        std::fs::write(&tmp, owner)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// The epoch number.
    pub(crate) fn number(&self) -> u64 {
        self.number
    }

    /// The directory of the epoch's files.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// 0 while this is the current epoch; the next epoch's number after a commit; [`SEALED`] after a seal.
    pub(crate) fn superseded_by(&self) -> u64 {
        self.header.load(SUPERSEDED)
    }

    /// Marks the epoch as ended (after the manifest that ends it was written).
    pub(crate) fn set_superseded_by(&self, next: u64) {
        self.header.store(SUPERSEDED, next);
    }

    /// The epoch that takes the new rows while this one is committed, or 0 (DESIGN.md 14.17). Once it is set, this
    /// epoch gets no more rows or words.
    pub(crate) fn next(&self) -> u64 {
        self.header.load(NEXT)
    }

    /// Writer: links the next epoch (created before), after the last row of this one.
    pub(crate) fn set_next(&self, next: u64) {
        self.header.store(NEXT, next);
    }

    /// Writer: appends the words of `words`, staged ones included, that are not in the region yet (unpublished until
    /// [`Epoch::publish_words`]). Returns how many words of the region `words` then holds.
    fn mirror_words(&self, writer: &mut EpochWriter, words: &WordsWriter<'_>) -> Result<u32> {
        let mut written = self.loaded_words.load(Ordering::Relaxed);
        let mut buf = BytesMut::new();
        while self.base_words + written < words.word_count() {
            let word = words.get(self.base_words + written).ok_or_else(|| Error::Corrupt("missing word"))?;
            buf.clear();
            varint::put(&mut buf, word.len() as u64);
            buf.extend_from_slice(word.as_bytes());
            writer.region.append(&self.words, &buf)?;
            written += 1;
        }
        Ok(written)
    }

    /// Writer: publishes the words appended by [`Epoch::mirror_words`], which returned `written`. The caller holds the
    /// writer of the word store (see `loaded_words`).
    fn publish_words(&self, writer: &mut EpochWriter, written: u32) {
        // a row with no new word: nothing was appended, so nothing is published (and the counters that readers poll are
        // not written again)
        if written == self.loaded_words.load(Ordering::Relaxed) && writer.region.written_len() == self.loaded_bytes.load(Ordering::Relaxed)
        {
            return;
        }
        writer.region.publish(&self.words);
        self.loaded_words.store(written, Ordering::Relaxed);
        self.loaded_bytes.store(writer.region.written_len(), Ordering::Release);
    }

    /// Writer: appends and publishes the words of the word store below `count` that the region does not hold yet. A push
    /// does this for the words of its row and of the rows before; this is for the freeze of a commit, which takes
    /// `count` as the words of the epoch: a word interned through the store's public [`Words`] since the last push is in
    /// the word store and would be missing from the region, so that everyone who counts the words from the files (a
    /// reader, the next writer) would give the words of the next epoch the wrong ordinals. The caller holds the writer
    /// token (no push runs) and not the writer of the words: the words below a published count are read without it,
    /// so a thread that holds a [`WordsWriter`] of its own can commit.
    pub(crate) fn sync_words(&self, writer: &mut EpochWriter, words: &Words, count: u32) -> Result<()> {
        let mut written = self.loaded_words.load(Ordering::Relaxed);
        let mut buf = BytesMut::new();
        let mut append = || -> Result<()> {
            while self.base_words + written < count {
                let word = words.get(self.base_words + written).ok_or_else(|| Error::Corrupt("missing word"))?;
                buf.clear();
                varint::put(&mut buf, word.len() as u64);
                buf.extend_from_slice(word.as_bytes());
                writer.region.append(&self.words, &buf)?;
                written += 1;
            }
            Ok(())
        };
        match append() {
            Ok(()) => {
                self.publish_words(writer, written);
                Ok(())
            }
            Err(e) => {
                let _ = self.rollback_words(writer);
                Err(e)
            }
        }
    }

    fn rollback_words(&self, writer: &mut EpochWriter) -> Result<()> {
        writer.region.rollback(&self.words)
    }

    /// Whether the region has published words that were not loaded yet (a cheap check before taking the word store).
    pub(crate) fn has_new_words(&self) -> bool {
        self.words.published_len() > self.loaded_bytes.load(Ordering::Acquire)
    }

    /// Adds the published words that are not in the word store yet, with the ordinals the writer gave them, and
    /// publishes them there (readers, and the writer when it recovers). The store must hold exactly the words before
    /// them, and `words` nothing staged. The `&mut WordsWriter` is the lock of the word store, which is what
    /// serializes the callers (see `loaded_words`).
    pub(crate) fn load_words(&self, words: &mut WordsWriter<'_>) -> Result<()> {
        self.load_words_with(words, true)
    }

    /// [`Epoch::load_words`] for the recovery of a writable open: all the published words, or none. `false` if the words
    /// are damaged (a power loss can leave pages of the region as zeros while the counter that names them was made
    /// durable); the word store is then as it was, so the caller can take the epoch as missing and start it again,
    /// as [`Epoch::open`] does for a damaged header.
    pub(crate) fn recover_words(&self, words: &mut WordsWriter<'_>) -> Result<bool> {
        match self.load_words_with(words, false) {
            Ok(()) => Ok(true),
            Err(Error::Corrupt(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn load_words_with(&self, words: &mut WordsWriter<'_>, keep_partial: bool) -> Result<()> {
        let len = self.words.refresh()?;
        let mut loaded_bytes = self.loaded_bytes.load(Ordering::Relaxed);
        if loaded_bytes >= len {
            return Ok(());
        }
        let mut loaded_words = self.loaded_words.load(Ordering::Relaxed);
        if words.word_count() != self.base_words + loaded_words {
            return Err(Error::Corrupt("the word store and the pending words disagree"));
        }
        let view = self.words.view(len);
        let mut load = || -> Result<()> {
            while loaded_bytes < view.len() {
                let slice = view.slice_from(loaded_bytes)?;
                let mut pos = 0;
                let n = varint::get(slice, &mut pos)? as usize;
                let bytes = pos.checked_add(n).and_then(|end| slice.get(pos..end)).ok_or_else(|| Error::Corrupt("pending word length"))?;
                let word = crate::utf8::word_of(bytes, "pending word is too long or not UTF-8")?;
                if words.intern(word)? != self.base_words + loaded_words {
                    return Err(Error::Corrupt("pending word ordinal"));
                }
                loaded_bytes += (pos + n) as u64;
                loaded_words += 1;
            }
            Ok(())
        };
        let loaded = load();
        if loaded.is_err() && !keep_partial {
            words.discard();
            return loaded;
        }
        // Also after an error: the words before it are right, and the counts must say what the store holds. The words
        // first, so that a reader that sees the count finds them.
        words.publish();
        self.loaded_words.store(loaded_words, Ordering::Relaxed);
        self.loaded_bytes.store(loaded_bytes, Ordering::Release);
        loaded
    }

    fn frame_paths(&self, id: usize) -> (PathBuf, PathBuf, PathBuf) {
        let base = self.dir.join(format!("{}.f{id}", self.prefix));
        let with = |ext: &str| {
            let mut name = base.as_os_str().to_owned();
            name.push(ext);
            PathBuf::from(name)
        };
        (with(".ctr"), with(".cells"), with(".rheap"))
    }

    /// Whether the counter file of frame `id`'s buffer exists in this epoch. A writable open creates it when it does not, so a
    /// store asks before it opens: a missing one is a buffer that was lost.
    pub(crate) fn has_frame_counters(&self, id: usize) -> bool {
        self.frame_paths(id).0.exists()
    }

    /// Deletes every file of the buffer of frame `id` in this epoch (its counters and the chunks of its two regions). For a
    /// writer that found them damaged or incomplete: the buffer then starts again, empty.
    pub(crate) fn remove_frame_files(&self, id: usize) -> Result<()> {
        let prefix = format!("{}.f{id}.", self.prefix);
        for entry in std::fs::read_dir(&self.dir)?.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                match std::fs::remove_file(entry.path()) {
                    Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Opens the buffer of frame `id` in this epoch. A writer creates its files if they are missing, recovers the
    /// published rows (14.8) and gets the buffer's [`FrameWriter`]; a reader gets `None` when the files do not exist
    /// (yet).
    pub(crate) fn open_frame(
        self: &Arc<Self>,
        id: usize,
        schema: Arc<Schema>,
        words: &Arc<Words>,
        options: &DataFrameOptions,
    ) -> Result<Option<(MappedFrame, Option<FrameWriter>)>> {
        let (ctr, cells_base, rheap_base) = self.frame_paths(id);
        let counters = match CounterFile::open(&ctr, self.writable) {
            Ok(counters) => Arc::new(counters),
            Err(Error::Io(e)) if e.kind() == ErrorKind::NotFound => {
                if !self.writable {
                    return Ok(None);
                }
                Arc::new(CounterFile::create(&ctr, FRAME_SLOTS_SUMS)?)
            }
            Err(e) => return Err(e),
        };
        if counters.slots() < FRAME_SLOTS {
            return Err(Error::Corrupt("frame counter slot count"));
        }
        // a file of an older writer has neither the format nor the slots
        let sums = counters.has_sums() && counters.slots() >= FRAME_SLOTS_SUMS;
        let slots = |len, chunks, sum| (len, chunks, sums.then_some(sum));
        let cells = slots(CELLS_LEN, CELLS_CHUNKS, CELLS_SUM);
        let rheap = slots(RHEAP_LEN, RHEAP_CHUNKS, RHEAP_SUM);
        let (cells, cells_writer) = Region::open_with_sum(&cells_base, counters.clone(), cells, self.sizes, self.writable)?;
        let (rheap, rheap_writer) = Region::open_with_sum(&rheap_base, counters.clone(), rheap, self.sizes, self.writable)?;
        let columns = schema.len();
        // A writer that was killed leaves at most the one row it was writing after the published ones (a row that
        // failed too, and the next row overwrites it). More than that: the counters are older than the cells.
        let unpublished_rows =
            cells_writer.as_ref().is_some_and(|writer| writer.has_data_from(&cells, cells.published_len() + stride(columns)));
        let mut cells_writer = cells_writer;
        if let (true, Some(writer)) = (unpublished_rows, cells_writer.as_mut()) {
            // reported by this open, and not again by the next
            writer.clear_unpublished(&cells);
        }
        let frame = MappedFrame {
            epoch: self.clone(),
            columns,
            stride: stride(columns),
            counters,
            cells,
            rheap,
            frozen_blocks: SnapshotOption::empty(),
            unpublished_rows,
        };
        let writer = match (cells_writer, rheap_writer) {
            (Some(cells), Some(rheap)) => {
                // The words of the epoch are loaded (`Epoch::recover_words`). Rows that name more words than there are
                // would be read with the words that the next rows add under those ordinals: the buffer is damaged.
                if frame.counters.load(WORDS_NEEDED) > u64::from(words.word_count()) {
                    return Err(Error::Corrupt("pending rows name words that were lost"));
                }
                let encoder = RowEncoder::new(schema, words.clone(), options.tokenizer.clone());
                let state = frame.recover(encoder.schema(), options)?;
                Some(FrameWriter { encoder, state, entries: BytesMut::new(), prepared: Vec::new(), row: Vec::new(), cells, rheap })
            }
            _ => None,
        };
        Ok(Some((frame, writer)))
    }
}

/// The state of the whole-string dedup and of the row-heap blocks while writing (rebuilt by recovery).
struct EntryState {
    dedup: HashMap<u64, (u64, u32)>,
    dedup_entries: usize,
    block_starts: Vec<u64>,
    block_bytes: u64,
    /// Dedup keys added by the row being written (removed again if it fails).
    added: Vec<u64>,
}

/// The writer of the buffer of one frame in one epoch: the row encoder, the dedup and block state, and the writers of
/// the two regions. One exists per writable buffer ([`Epoch::open_frame`]); the store keeps it in its writer state,
/// behind the writer token, and hands it to [`MappedFrame::push_row`].
pub(crate) struct FrameWriter {
    encoder: RowEncoder,
    state: EntryState,
    entries: BytesMut,
    prepared: Vec<Prepared>,
    row: Vec<u8>,
    cells: RegionWriter,
    rheap: RegionWriter,
}

/// The pending rows of one frame in one epoch: the part that readers share. A writable buffer is written through its
/// [`FrameWriter`].
pub(crate) struct MappedFrame {
    epoch: Arc<Epoch>,
    columns: usize,
    stride: u64,
    counters: Arc<CounterFile>,
    cells: Region,
    rheap: Region,
    /// The row-heap block starts of the whole buffer, from which its segment is written. Stored by
    /// [`MappedFrame::freeze`], under the writer token, when a commit takes the buffer over: it gets no more rows
    /// after that (a seal that fails gives it rows again; the next freeze stores the starts again).
    frozen_blocks: SnapshotOption<Vec<u64>>,
    /// A writable open found whole rows in the cells after the published ones: the counters are older than the bytes.
    unpublished_rows: bool,
}

impl MappedFrame {
    /// The number of the dataframe's row that is the first of this buffer, if the buffer records it.
    pub(crate) fn first_row(&self) -> Option<u64> {
        if self.counters.slots() <= FIRST_ROW { None } else { self.counters.load(FIRST_ROW).checked_sub(1) }
    }

    /// Writer: records the first row (see [`MappedFrame::first_row`]); nothing in a file of an older writer.
    pub(crate) fn set_first_row(&self, row: u64) {
        if self.counters.slots() > FIRST_ROW {
            self.counters.store(FIRST_ROW, row.saturating_add(1));
        }
    }

    /// Whether the writable open of this buffer found rows that its counters do not publish: after a power loss the
    /// counters came back older than the cells, and those rows are lost.
    pub(crate) fn had_unpublished_rows(&self) -> bool {
        self.unpublished_rows
    }

    /// Rebuilds the dedup map and the row-heap block starts from the published rows (DESIGN.md 14.8): the distinct
    /// row-heap offsets of all cells, in ascending order, are exactly the entry starts, because entries are appended back
    /// to back and every published entry belongs to a published row. One exception: a writer killed between the row-heap and
    /// the cells publish of a row leaves that absent row's entries published, and they count as the end of the last
    /// published entry (its length is read as the distance to the heap length). That costs a few dead bytes in the
    /// buffer and in the segment, and a dedup entry that never matches; reads go by entry start and are unaffected.
    fn recover(&self, schema: &Schema, options: &DataFrameOptions) -> Result<EntryState> {
        let mut state = EntryState {
            dedup: HashMap::new(),
            dedup_entries: options.dedup_entries,
            block_starts: Vec::new(),
            block_bytes: options.row_heap_block_bytes.clamp(1, crate::codec::MAX_ENTRY_BYTES) as u64,
            added: Vec::new(),
        };
        let rows = self.published_rows()?;
        if rows > 0 {
            let source = self.source(rows)?;
            let mut starts: Vec<(u64, bool)> = Vec::new();
            for row in 0..rows {
                for (column, col) in schema.columns().iter().enumerate() {
                    if !col.ty.is_variable() {
                        continue;
                    }
                    let (cell, null) = RowSource::cell(&source, row, column)?;
                    if !null {
                        let offset = cell.checked_sub(1).ok_or_else(|| Error::Corrupt("row heap offset"))?;
                        starts.push((offset, col.ty == crate::types::ColumnType::String));
                    }
                }
            }
            starts.sort_unstable();
            starts.dedup_by_key(|(offset, _)| *offset);
            let heap_len = source.rheap.len();
            for (i, &(start, string)) in starts.iter().enumerate() {
                let end = starts.get(i + 1).map_or(heap_len, |(next, _)| *next);
                if end > heap_len || start >= end {
                    return Err(Error::Corrupt("row heap offset past the published bytes"));
                }
                if state.block_starts.last().is_none_or(|&last| start - last >= state.block_bytes) {
                    state.block_starts.push(start);
                }
                if string && state.dedup.len() < state.dedup_entries {
                    let bytes = source.rheap.range(start, end)?;
                    state.dedup.entry(xxh3(&bytes, 0)).or_insert((start, (end - start) as u32));
                }
            }
        }
        Ok(state)
    }

    /// Published rows, after mapping any new chunks of the cells and then of the row heap (readers). Every file a read
    /// of those rows needs is mapped when this returns: [`MappedFrame::source`] opens none, so a writer that commits and
    /// deletes the epoch's files after this call cannot make a read fail (a mapped chunk outlives its file). The row
    /// heap is refreshed after the cells, so it covers the rows that the cells say are published.
    pub(crate) fn published_rows(&self) -> Result<u64> {
        let len = self.cells.refresh()?;
        self.rheap.refresh()?;
        if len % self.stride != 0 {
            return Err(Error::Corrupt("pending cells length"));
        }
        Ok(len / self.stride)
    }

    /// Published bytes of the cells and the row heap.
    pub(crate) fn pending_bytes(&self) -> u64 {
        self.cells.published_len() + self.rheap.published_len()
    }

    /// When the first row of this epoch was pushed (Unix milliseconds), or 0.
    pub(crate) fn first_push_ms(&self) -> u64 {
        self.counters.load(FIRST_PUSH)
    }

    /// A source over the first `rows` published rows (call [`MappedFrame::published_rows`] first, which loads the cells
    /// length and then maps the row heap, so that the row heap covers those rows). It opens no file: a read of a
    /// reader's snapshot never meets a pending file that a commit of the writer has deleted since.
    pub(crate) fn source(&self, rows: u64) -> Result<MappedSource> {
        let cells = self.cells.view(rows * self.stride);
        let rheap = self.rheap.view(u64::MAX);
        let rows = cells.len() / self.stride;
        Ok(MappedSource { cells, rheap, rows, columns: self.columns, stride: self.stride, block_starts: None })
    }

    /// Writer: a commit takes this buffer over. Keeps the row-heap block starts of `writer` (this buffer's), which
    /// [`MappedFrame::segment_source`] needs; the caller holds the writer token, so no row is being pushed.
    pub(crate) fn freeze(&self, writer: &FrameWriter) {
        debug_assert!(writer.rheap.belongs_to(&self.rheap), "the writer of another buffer");
        self.frozen_blocks.store(writer.state.block_starts.clone());
    }

    /// Writer: a source over every row with the row-heap block starts, to write a segment from. The buffer must have
    /// been frozen ([`MappedFrame::freeze`]); a buffer without a writer (of a read-only store) never is.
    pub(crate) fn segment_source(&self) -> Result<MappedSource> {
        let blocks = self.frozen_blocks.load().ok_or_else(|| Error::ReadOnly)?;
        let rows = self.published_rows()?;
        let mut source = self.source(rows)?;
        source.block_starts = Some(blocks);
        Ok(source)
    }

    /// Appends a row and publishes it; returns its number in this buffer. On an error nothing is published and every
    /// in-memory structure is as before (the row is atomic, as in [`crate::DataFrame::push_row`]). `writer` and `epoch`
    /// are the writers of this buffer and of its epoch (a writer of another buffer is refused by its regions).
    pub(crate) fn push_row(&self, writer: &mut FrameWriter, epoch: &mut EpochWriter, row: &[Value<'_>]) -> Result<u64> {
        let FrameWriter { encoder, state, entries, prepared, row: bytes, cells, rheap } = writer;
        // The new words of the row are staged in the writer of the word store and mirrored into the words region; both
        // are published below, before the row. Any failure discards them.
        let mut words = encoder.words().writer()?;
        encoder.prepare_row(&mut words, row, entries, prepared)?;
        let blocks = state.block_starts.len();
        state.added.clear();
        let written = self.write_row(state, (cells, rheap), entries, prepared, bytes).and_then(|()| self.epoch.mirror_words(epoch, &words));
        let mirrored = match written {
            Ok(mirrored) => mirrored,
            Err(e) => {
                let _ = cells.rollback(&self.cells);
                let _ = rheap.rollback(&self.rheap);
                let _ = self.epoch.rollback_words(epoch);
                for key in state.added.drain(..) {
                    state.dedup.remove(&key);
                }
                state.block_starts.truncate(blocks);
                words.discard();
                return Err(e);
            }
        };
        let number = self.cells.published_len() / self.stride;
        if number == 0 && self.counters.load(FIRST_PUSH) == 0 {
            self.counters.store(FIRST_PUSH, now_unix_ms().max(1));
        }
        // The words first (in this process, then in the region for the others): a reader that sees the row finds its
        // words. The commit point of the row is the cells length, stored last.
        words.publish();
        self.epoch.publish_words(epoch, mirrored);
        // before the row: the words it may name (stored only when it changes, as the counters of the words are)
        let words_needed = u64::from(self.epoch.base_words + mirrored);
        if self.counters.load(WORDS_NEEDED) != words_needed {
            self.counters.store(WORDS_NEEDED, words_needed);
        }
        rheap.publish(&self.rheap);
        cells.publish(&self.cells);
        Ok(number)
    }

    fn write_row(
        &self,
        state: &mut EntryState,
        (cells, rheap): (&mut RegionWriter, &mut RegionWriter),
        entries: &[u8],
        prepared: &[Prepared],
        row: &mut Vec<u8>,
    ) -> Result<()> {
        row.clear();
        row.resize(self.stride as usize, 0);
        let bits = self.columns * 8;
        for (column, p) in prepared.iter().enumerate() {
            let (cell, null) = match *p {
                Prepared::Cell(Some(cell)) => (cell, false),
                Prepared::Cell(None) => (0, true),
                Prepared::Entry { start, end, dedup } => (self.store_entry(state, rheap, &entries[start..end], dedup)? + 1, false),
            };
            row[column * 8..column * 8 + 8].copy_from_slice(&cell.to_le_bytes());
            if null {
                row[bits + column / 8] |= 1 << (column % 8);
            }
        }
        cells.append(&self.cells, row)?;
        Ok(())
    }

    /// Appends an entry to the row heap (or reuses an identical earlier one when `remember` is set), with the same rules
    /// as the in-memory buffer, so the segment is the same.
    fn store_entry(&self, state: &mut EntryState, rheap: &mut RegionWriter, bytes: &[u8], remember: bool) -> Result<u64> {
        let key = remember.then(|| xxh3(bytes, 0));
        if let Some(key) = key
            && let Some(&(offset, len)) = state.dedup.get(&key)
            && len as usize == bytes.len()
            && rheap.written_eq(&self.rheap, offset, bytes)
        {
            return Ok(offset);
        }
        let offset = rheap.written_len();
        if state.block_starts.last().is_none_or(|&last| offset - last >= state.block_bytes) {
            state.block_starts.push(offset);
        }
        rheap.append(&self.rheap, bytes)?;
        if let Some(key) = key
            && state.dedup.len() < state.dedup_entries
            && let Entry::Vacant(slot) = state.dedup.entry(key)
        {
            slot.insert((offset, bytes.len() as u32));
            state.added.push(key);
        }
        Ok(offset)
    }
}

/// The published rows of a [`MappedFrame`] (a snapshot): row-major cells and the row heap.
pub(crate) struct MappedSource {
    cells: RegionView,
    rheap: RegionView,
    rows: u64,
    columns: usize,
    stride: u64,
    /// Row-heap block starts (only for writing a segment).
    block_starts: Option<Arc<Vec<u64>>>,
}

impl RowSource for MappedSource {
    fn row_count(&self) -> u64 {
        self.rows
    }

    fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)> {
        if column >= self.columns {
            return Err(Error::ColumnOutOfRange);
        }
        if row >= self.rows {
            return Err(Error::RowOutOfRange);
        }
        let bytes = self.cells.read(row * self.stride, self.stride)?;
        let cell = u64::from_le_bytes(bytes[column * 8..column * 8 + 8].try_into().expect("8 bytes"));
        let null = (bytes[self.columns * 8 + column / 8] >> (column % 8)) & 1 == 1;
        Ok((cell, null))
    }

    fn with_entry(&self, cell: u64, mut f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        f(self.rheap.slice_from(cell.checked_sub(1).ok_or_else(|| Error::Corrupt("row heap offset"))?)?)
    }

    fn range(&self, column: usize, lo: u64, hi: u64) -> Result<Vec<u32>> {
        let mut rows = Vec::new();
        for row in 0..self.rows {
            let (cell, null) = RowSource::cell(self, row, column)?;
            if !null && (lo..=hi).contains(&cell) {
                rows.push(row as u32);
            }
        }
        Ok(rows)
    }
}

impl SegmentInput for MappedSource {
    fn rows(&self) -> u64 {
        self.rows
    }

    fn columns(&self) -> usize {
        self.columns
    }

    fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)> {
        RowSource::cell(self, row, column)
    }

    fn heap_blocks(&self) -> usize {
        self.block_starts.as_ref().map_or(0, |starts| starts.len())
    }

    fn heap_block(&self, index: usize) -> Result<(u64, Cow<'_, [u8]>)> {
        let starts = self.block_starts.as_deref().ok_or_else(|| Error::Corrupt("row heap block of a buffer that is not frozen"))?;
        let start = *starts.get(index).ok_or_else(|| Error::Corrupt("row heap block index"))?;
        let end = starts.get(index + 1).copied().unwrap_or(self.rheap.len());
        Ok((start, self.rheap.range(start, end)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::Column;
    use crate::types::ColumnType;

    /// A read-only open takes no published length on trust: a counter page whose magic survives but whose cells length is
    /// past the chunks (a torn page after a power loss) is `Corrupt`, as it is for a writable open, not a huge count of
    /// rows that were never written and read as zeros.
    #[test]
    #[cfg_attr(miri, ignore = "real files and memory maps")]
    fn a_read_only_buffer_rejects_a_published_length_past_its_chunks() {
        let words = Words::new(usize::MAX);
        let options = DataFrameOptions::default();
        let sizes = ChunkSizes { min: 4096, max: 16384 };
        let numeric = Arc::new(Schema::new(vec![Column::new("n", ColumnType::U64)]).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let (epoch, mut epoch_writer) = Epoch::create(dir.path(), 9, 1, 0, sizes).unwrap();
        let (frame, mut writer) = epoch.open_frame(0, numeric.clone(), &words, &options).unwrap().unwrap();
        frame.push_row(writer.as_mut().unwrap(), &mut epoch_writer, &[Value::U64(7)]).unwrap();
        drop((frame, writer, epoch, epoch_writer));
        let ctr = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.to_string_lossy().ends_with(".f0.ctr"))
            .unwrap();
        let mut bytes = std::fs::read(&ctr).unwrap();
        bytes[64..72].copy_from_slice(&(1u64 << 40).to_le_bytes()); // the cells length: 2^36 rows of 16 bytes
        std::fs::write(&ctr, &bytes).unwrap();

        let (epoch, _) = Epoch::open(dir.path(), 9, 1, 0, sizes, false).unwrap().unwrap();
        let opened = epoch.open_frame(0, numeric, &words, &options);
        assert!(matches!(
            opened.map(|o| o.map(|(frame, _)| frame.published_rows())),
            Err(Error::Corrupt(_)) | Ok(Some(Err(Error::Corrupt(_))))
        ));
    }
}
