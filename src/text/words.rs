//! The shared word store (DESIGN.md 5.4): every distinct multi-character word once, numbered in first-seen order.
//!
//! [`Words`] is read by any number of threads with no lock: [`Words::get`] is wait-free and [`Words::lookup`] is
//! lock-free. Words are added through the one [`WordsWriter`] ([`Words::writer`], a mutex guard): it *stages* the new
//! words of a row, and [`WordsWriter::publish`] makes them visible once the row is stored;
//! [`WordsWriter::discard`] (or dropping the writer) forgets them. The shared structure is only ever added to, so
//! nothing is rolled back and a reader never sees a word go away.
//!
//! # Layout
//!
//! - **Slots.** Word `i` lives in a slot of a bucket; bucket `k` has `1024 << k` slots and is allocated by the writer
//!   when its first word is published. A bucket never moves, so `get` hands out `&str` that live as long as the
//!   store.
//! - **Table.** A power-of-two array of chain heads (`ordinal + 1`, 0 for an empty chain), indexed by the low bits of
//!   `xxh3(word, 0)`. A chain goes from the newest word of its bucket to the oldest through the slots' links. The
//!   table is replaced whole by a larger one when the words pass 3/4 of its length.
//! - **Two links per slot.** A table with sequence number `s` uses link `s & 1` of every slot. The writer builds table
//!   `s + 1` over the other link, so a reader that still walks table `s` is not disturbed. Building table `s + 2`
//!   overwrites the links of table `s`; a reader of table `s` that misses a word sees that the table was replaced (see
//!   [`Words::lookup`]) and looks again in the current one.
//!
//! # Publication order (what readers may rely on)
//!
//! For word `i` the writer, which is alone (it holds the mutex), does in this order: set the slot's text; store the
//! byte offset of its group of 64 (if it starts one); store the slot's link; store the chain head with `Release`.
//! After the last word of a batch it stores the word count with `Release`. A reader loads a chain head, a link or the
//! count with `Acquire`, so everything the writer did before that store is visible to it: a word reached through a
//! chain has its text, and every word below a loaded count has its text and its group offset.

use crate::dictionary::{ENTRY_COST_BYTES, xxh3};
use crate::error::{Error, Result};
use crate::snapshot::Snapshot;
use crate::sync::Unpoison;
use std::collections::HashMap;
use std::fmt;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

/// Slots of the first bucket (as a shift); bucket `k` has `1 << (FIRST_BUCKET_BITS + k)`.
const FIRST_BUCKET_BITS: u32 = 10;
/// Buckets `0..=22` hold every `u32` ordinal: `1024 * (2^23 - 1) >= 2^32`.
const BUCKETS: usize = 23;
/// Words per group: the byte offset of every 64th word is kept, so [`Words::byte_len_of`] adds at most 64 lengths.
const GROUP: u32 = 64;
/// Chain heads of the first table.
const FIRST_TABLE: usize = 1024;
/// Up to this many staged words are searched one by one; more are found through a map.
const SCAN_LIMIT: usize = 8;
/// A staging buffer that grew past this many entries for one large row is given back when the row ends.
const KEEP_STAGING: usize = 4096;
/// The word heap of a folder holds less than 4 GiB (word offsets on disk are 32 bits wide).
const HEAP_LIMIT_BYTES: u64 = u32::MAX as u64;

/// One word. 32 bytes on 64-bit targets (checked by a test): the memory per word is this plus the text's allocation
/// plus 5 to 11 bytes of table.
#[derive(Default)]
struct Slot {
    /// Set once, when the word is published.
    text: OnceLock<Box<str>>,
    /// The next older word of the same chain (`ordinal + 1`, 0 at the end): `next[s & 1]` belongs to the table with
    /// sequence number `s`.
    next: [AtomicU32; 2],
}

struct Bucket {
    slots: Box<[Slot]>,
    /// Per group of [`GROUP`] slots: the heap bytes of all words before the group's first word.
    starts: Box<[AtomicU32]>,
}

impl Bucket {
    fn new(k: usize) -> Self {
        let slots = 1usize << (FIRST_BUCKET_BITS as usize + k);
        Self {
            slots: (0..slots).map(|_| Slot::default()).collect(),
            starts: (0..slots / GROUP as usize).map(|_| AtomicU32::new(0)).collect(),
        }
    }
}

/// The chain heads of one table generation.
struct Table {
    heads: Box<[AtomicU32]>,
    /// How many tables came before this one; selects the link of the slots (see the module documentation).
    seq: u32,
}

impl Table {
    fn head(&self, hash: u64) -> &AtomicU32 {
        // the length is a power of two; truncating the hash keeps its low bits
        &self.heads[hash as usize & (self.heads.len() - 1)]
    }

    /// Words this table takes before a larger one is built.
    fn capacity(&self) -> usize {
        capacity_of(self.heads.len())
    }
}

fn capacity_of(heads: usize) -> usize {
    heads / 4 * 3
}

/// The bucket of `ordinal` and its position there.
fn locate(ordinal: u32) -> (usize, usize) {
    let q = (ordinal >> FIRST_BUCKET_BITS) + 1;
    let k = 31 - q.leading_zeros();
    // bucket k starts at 1024 * (2^k - 1); at most 2^32 - 1024 for k = 22
    (k as usize, (ordinal - (((1u32 << k) - 1) << FIRST_BUCKET_BITS)) as usize)
}

/// Bytes of `word` in the word heap of a folder: `[varint length][bytes]`.
fn entry_len(word: &str) -> u64 {
    let len = word.len() as u64;
    u64::from((64 - (len | 1).leading_zeros()).div_ceil(7)) + len
}

/// The words of a store, shared as `Arc<Words>` between its dataframes, tokenizers and readers.
///
/// A word's *ordinal* is its position in first-seen order; ordinals are what rows hold on disk. Reading takes no lock;
/// adding goes through [`Words::writer`].
///
/// ```rust,ignore
/// use adaptif_gatotkaca_logsquash::Words;
///
/// # fn main() -> Result<(), adaptif_gatotkaca_logsquash::Error> {
/// let words = Words::new(64 << 20); // the dictionary limit in bytes, as `StoreOptions::dictionary_bytes`
/// let mut writer = words.writer()?;
/// let ordinal = writer.intern("timeout")?; // staged: only this writer sees it
/// assert_eq!(words.lookup("timeout"), None);
/// writer.publish(); // now every reader does
/// drop(writer);
/// assert_eq!(words.lookup("timeout"), Some(ordinal));
/// assert_eq!(words.get(ordinal), Some("timeout"));
/// assert_eq!(words.word_count(), 1);
/// # Ok(())
/// # }
/// ```
pub struct Words {
    buckets: [OnceLock<Bucket>; BUCKETS],
    /// Published words. Stored by the writer with `Release` after a batch; see the module documentation.
    len: AtomicU32,
    /// The current table. Stored only by the holder of `writer` (rule S1 of [`crate::snapshot`]).
    table: Snapshot<Table>,
    /// New words are refused with [`Error::DictionaryFull`] from this many on.
    max_entries: usize,
    /// New words are refused with [`Error::HeapFull`] when the heap bytes would pass this.
    heap_limit: u64,
    /// The one writer. A leaf lock: nothing is acquired under it, and no reader takes it.
    writer: Mutex<WriterState>,
}

struct WriterState {
    /// The current table (the same one as `Words::table`), kept here so that interning does not count references.
    table: Arc<Table>,
    /// The new words of the row being encoded, with their hashes, in first-seen order: word `i` here gets ordinal
    /// `len + i` when it is published.
    staged: Vec<(u64, Box<str>)>,
    /// Hash to position in `staged`, filled only while there are more than [`SCAN_LIMIT`] staged words.
    index: HashMap<u64, usize, BuildHasherDefault<IdentityHasher>>,
    /// Heap bytes of the published words.
    bytes: u64,
    /// Heap bytes of the staged words.
    staged_bytes: u64,
}

/// Passes an already computed 64-bit hash through unchanged.
#[derive(Default)]
struct IdentityHasher(u64);

impl Hasher for IdentityHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(b);
        }
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

impl Words {
    /// An empty store that takes `max_bytes / ENTRY_COST_BYTES` words (the dictionary limit of a store,
    /// `StoreOptions::dictionary_bytes`); `usize::MAX` for no limit.
    pub fn new(max_bytes: usize) -> Arc<Self> {
        Self::with_limits(max_bytes / ENTRY_COST_BYTES, HEAP_LIMIT_BYTES)
    }

    fn with_limits(max_entries: usize, heap_limit: u64) -> Arc<Self> {
        let table = Snapshot::new(Table { heads: (0..FIRST_TABLE).map(|_| AtomicU32::new(0)).collect(), seq: 0 });
        let state = WriterState { table: table.load(), staged: Vec::new(), index: HashMap::default(), bytes: 0, staged_bytes: 0 };
        Arc::new(Self {
            buckets: [const { OnceLock::new() }; BUCKETS],
            len: AtomicU32::new(0),
            table,
            max_entries,
            heap_limit,
            writer: Mutex::new(state),
        })
    }

    fn slot(&self, ordinal: u32) -> Option<&Slot> {
        let (k, offset) = locate(ordinal);
        self.buckets[k].get()?.slots.get(offset)
    }

    /// The word with the given ordinal, or `None` if no such word was published. Wait-free: a few atomic loads, never
    /// a lock or a loop. The text lives as long as the store.
    pub fn get(&self, ordinal: u32) -> Option<&str> {
        self.slot(ordinal)?.text.get().map(|text| &**text)
    }

    /// The ordinal of `word`, if it was published before the call. Lock-free: it never waits for the writer, and
    /// looks again only when the writer replaced the table meanwhile.
    pub fn lookup(&self, word: &str) -> Option<u32> {
        self.lookup_from(self.table.load(), xxh3(word.as_bytes(), 0), word)
    }

    /// [`Words::lookup`] starting with `table`, which may be an old one.
    fn lookup_from(&self, mut table: Arc<Table>, hash: u64, word: &str) -> Option<u32> {
        loop {
            if let Some(ordinal) = self.find(&table, hash, word) {
                return Some(ordinal);
            }
            // A miss counts only if the table that was walked (sequence number s) is still the current one. The links
            // of table s are overwritten only while table s + 2 is built, which is after table s + 1 was stored. Had
            // the walk read an overwritten link (an Acquire load of a Release store), the store of table s + 1 would
            // have happened before this load, and this load would return a newer table. It returns table s: every
            // link read was its own, and its chains hold each word published before the walk began, so the word was
            // not stored then.
            let current = self.table.load();
            if current.seq == table.seq {
                return None;
            }
            // A newer table: the writer finished at least one since the last round, so the loop cannot spin.
            table = current;
        }
    }

    /// Walks the chain of `hash` in `table`. A hit is always right (the text is compared, and a word is stored once).
    /// A miss is right if no link of the walk was overwritten meanwhile; [`Words::lookup_from`] checks that, and the
    /// writer, which is the only one to overwrite links, needs no check.
    fn find(&self, table: &Table, hash: u64, word: &str) -> Option<u32> {
        let link = (table.seq & 1) as usize;
        // Acquire: the writer stored this head (Release) after the text and the link of its word, and after every
        // older word of the chain was complete.
        let mut next = table.head(hash).load(Acquire);
        while next != 0 {
            let ordinal = next - 1;
            // a word in a chain has its slot: this never returns here
            let slot = self.slot(ordinal)?;
            if slot.text.get().is_some_and(|text| **text == *word) {
                return Some(ordinal);
            }
            // In every table a link names an older word, so the walk ends even over links of two tables.
            next = slot.next[link].load(Acquire);
            debug_assert!(next <= ordinal, "a chain goes from newer to older words");
        }
        None
    }

    /// Number of published words. Every ordinal below it can be read with [`Words::get`].
    pub fn word_count(&self) -> u32 {
        self.len.load(Acquire)
    }

    /// Bytes the published words take in the word heap of a folder (`[varint length][bytes]` per word).
    pub fn byte_len(&self) -> u64 {
        self.byte_len_of(u32::MAX)
    }

    /// Heap bytes of the first `words` words (of all of them if there are fewer).
    pub fn byte_len_of(&self, words: u32) -> u64 {
        // Acquire: the texts and the group offsets of all words below the count are visible after this load.
        let n = words.min(self.len.load(Acquire));
        if n == 0 {
            return 0;
        }
        let first = (n - 1) / GROUP * GROUP;
        let (k, offset) = locate(first);
        // words below the count have their bucket and their text, so neither `map_or` takes its default
        let start = self.buckets[k].get().map_or(0, |bucket| bucket.starts[offset / GROUP as usize].load(Relaxed));
        u64::from(start) + (first..n).map(|ordinal| self.get(ordinal).map_or(0, entry_len)).sum::<u64>()
    }

    /// The writer: waits for the thread that has it now. [`Error::Corrupt`] if a thread panicked while it had it.
    ///
    /// A writable store takes it under its writer token, for one row; a read-only store takes it to load the words
    /// that its writer process published. Reading words never takes it. It is not re-entrant: a thread that holds
    /// the writer and asks for it again (for example through `Tokenizer::encode` or `DataFrame::push_row` on the
    /// same store) waits for itself.
    pub fn writer(&self) -> Result<WordsWriter<'_>> {
        Ok(WordsWriter { words: self, state: self.writer.lock().or_poisoned()? })
    }

    /// Builds the table that follows `old`, with room for `need` words, over the `len` published words, and makes it
    /// the current one. The caller is the writer.
    fn grow(&self, old: &Table, len: u32, need: usize) -> Arc<Table> {
        let mut size = old.heads.len() * 2;
        while capacity_of(size) < need {
            size *= 2;
        }
        let seq = old.seq + 1;
        let link = (seq & 1) as usize;
        // These links were those of table `seq - 2`. A reader that still walks it is not harmed: a hit compares the
        // text, a miss is checked against the current table (lookup_from), and every link names an older word.
        // Built as atomics at once (not as `u32`s that are converted): one allocation, not two live together while the table
        // doubles. Nobody sees this table before `self.table.store` below, so its stores need no ordering of their own.
        let heads: Box<[AtomicU32]> = (0..size).map(|_| AtomicU32::new(0)).collect();
        let mut ordinal = 0u32;
        'buckets: for bucket in &self.buckets {
            let Some(bucket) = bucket.get() else { break };
            for slot in &bucket.slots {
                if ordinal == len {
                    break 'buckets;
                }
                let Some(text) = slot.text.get() else { break 'buckets };
                // oldest first, so each chain goes from newer to older words, as the chains of inserts do
                let head = &heads[xxh3(text.as_bytes(), 0) as usize & (size - 1)];
                slot.next[link].store(head.load(Relaxed), Release);
                ordinal += 1;
                head.store(ordinal, Relaxed);
            }
        }
        self.table.store(Table { heads, seq });
        // only the writer stores the table, so this is the one just stored
        self.table.load()
    }
}

impl fmt::Debug for Words {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Words").field("word_count", &self.word_count()).field("max_entries", &self.max_entries).finish_non_exhaustive()
    }
}

/// The one writer of a [`Words`] store (from [`Words::writer`]); it is the lock, released when it is dropped.
///
/// Words added with [`WordsWriter::intern`] are *staged*: they have their final ordinals, the writer sees them, but no
/// reader does until [`WordsWriter::publish`]. This makes a row atomic: encode it, store its bytes, then `publish`
/// before the row itself becomes visible; on a failure `discard` (dropping the writer does it too).
pub struct WordsWriter<'a> {
    words: &'a Words,
    state: MutexGuard<'a, WriterState>,
}

impl WordsWriter<'_> {
    /// The ordinal of `word`, staging it first if it is new.
    ///
    /// A new word fails with [`Error::DictionaryFull`] once the store holds its limit of words (published and staged),
    /// and with [`Error::HeapFull`] when the word heap would pass 4 GiB. A known word never fails.
    pub fn intern(&mut self, word: &str) -> Result<u32> {
        let hash = xxh3(word.as_bytes(), 0);
        let words = self.words;
        if let Some(ordinal) = words.find(&self.state.table, hash, word) {
            return Ok(ordinal);
        }
        // only this writer stores the count
        let len = words.len.load(Relaxed);
        let state = &mut *self.state;
        if let Some(position) = state.staged_position(hash, word) {
            return Ok(len + position as u32);
        }
        let count = len as usize + state.staged.len();
        if count >= words.max_entries {
            return Err(Error::DictionaryFull);
        }
        // the last ordinal is not used, and 10 bytes are kept free for the length prefix
        if count >= u32::MAX as usize || state.bytes + state.staged_bytes + word.len() as u64 + 10 > words.heap_limit {
            return Err(Error::HeapFull);
        }
        state.staged_bytes += entry_len(word);
        state.staged.push((hash, word.into()));
        let position = state.staged.len() - 1;
        if position >= SCAN_LIMIT {
            if state.index.is_empty() {
                for (i, (hash, _)) in state.staged.iter().enumerate() {
                    state.index.entry(*hash).or_insert(i);
                }
            } else {
                // a second word with the same 64-bit hash stays out of the map and is found by the scan
                state.index.entry(hash).or_insert(position);
            }
        }
        Ok(len + position as u32)
    }

    /// The ordinal of `word` if it is published or staged.
    pub fn lookup(&self, word: &str) -> Option<u32> {
        let hash = xxh3(word.as_bytes(), 0);
        let published = self.words.find(&self.state.table, hash, word);
        published.or_else(|| self.state.staged_position(hash, word).map(|position| self.words.len.load(Relaxed) + position as u32))
    }

    /// The word with the given ordinal, published or staged.
    pub fn get(&self, ordinal: u32) -> Option<&str> {
        match ordinal.checked_sub(self.words.len.load(Relaxed)) {
            Some(position) => self.state.staged.get(position as usize).map(|(_, text)| &**text),
            None => self.words.get(ordinal),
        }
    }

    /// Number of words, published and staged.
    pub fn word_count(&self) -> u32 {
        self.words.len.load(Relaxed) + self.state.staged.len() as u32
    }

    /// Whether this is the writer of `words`.
    pub(crate) fn belongs_to(&self, words: &Words) -> bool {
        std::ptr::eq(self.words, words)
    }

    /// Makes room for `additional` more words at once (before loading many), so the table is not rebuilt on the way.
    pub fn reserve(&mut self, additional: u32) {
        let len = self.words.len.load(Relaxed);
        // no more than the store takes: a table for words that `intern` refuses is memory for nothing (32 GiB for
        // `u32::MAX` more words)
        let need = (len as usize + self.state.staged.len() + additional as usize).min(self.words.max_entries).min(u32::MAX as usize);
        if need > self.state.table.capacity() {
            self.state.table = self.words.grow(&self.state.table, len, need);
        }
    }

    /// Makes the staged words visible to readers, in ordinal order. It cannot fail.
    pub fn publish(&mut self) {
        let words = self.words;
        let WriterState { table, staged, bytes, .. } = &mut *self.state;
        if staged.is_empty() {
            return;
        }
        let mut len = words.len.load(Relaxed);
        for (hash, text) in staged.drain(..) {
            if len as usize >= table.capacity() {
                *table = words.grow(table, len, len as usize + 1);
            }
            let (k, offset) = locate(len);
            let bucket = words.buckets[k].get_or_init(|| Bucket::new(k));
            if offset % GROUP as usize == 0 {
                // Relaxed: read only for words below a count loaded with Acquire, and the count is stored after this.
                // The heap limit keeps the sum below 4 GiB.
                bucket.starts[offset / GROUP as usize].store(*bytes as u32, Relaxed);
            }
            *bytes += entry_len(&text);
            let slot = &bucket.slots[offset];
            // the slot is new: only this writer sets texts, and it sets each ordinal once
            let fresh = slot.text.set(text).is_ok();
            debug_assert!(fresh, "a word was published twice");
            // The text, then the link, then the head (Release): a reader that loads this head (Acquire) finds a
            // complete word and a complete chain behind it.
            let head = table.head(hash);
            slot.next[(table.seq & 1) as usize].store(head.load(Relaxed), Release);
            len += 1;
            head.store(len, Release);
        }
        // Release: a reader that loads the count (Acquire) can read every word below it.
        words.len.store(len, Release);
        self.state.end_row();
    }

    /// Forgets the staged words: the store is as it was before they were interned.
    pub fn discard(&mut self) {
        self.state.staged.clear();
        self.state.end_row();
    }
}

impl WriterState {
    fn staged_position(&self, hash: u64, word: &str) -> Option<usize> {
        if self.staged.len() > SCAN_LIMIT {
            match self.index.get(&hash) {
                None => return None,
                Some(&position) if *self.staged[position].1 == *word => return Some(position),
                // another word with the same hash: it may still be staged after that one
                Some(_) => {}
            }
        }
        self.staged.iter().position(|(staged_hash, text)| *staged_hash == hash && **text == *word)
    }

    /// After a publish or a discard: nothing is staged.
    fn end_row(&mut self) {
        self.staged_bytes = 0;
        if self.staged.capacity() > KEEP_STAGING {
            self.staged = Vec::new();
        }
        if self.index.capacity() > KEEP_STAGING {
            self.index = HashMap::default();
        } else if !self.index.is_empty() {
            self.index.clear();
        }
    }
}

impl Drop for WordsWriter<'_> {
    fn drop(&mut self) {
        self.discard();
    }
}

impl fmt::Debug for WordsWriter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WordsWriter").field("staged", &self.state.staged.len()).finish_non_exhaustive()
    }
}
