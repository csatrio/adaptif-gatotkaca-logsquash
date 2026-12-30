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
/// ```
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

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::sync::atomic::AtomicBool;

    fn store(max_entries: usize) -> Arc<Words> {
        Words::new(max_entries * ENTRY_COST_BYTES)
    }

    /// Interns and publishes `words`, one writer for all.
    fn add(store: &Words, words: &[&str]) -> Vec<u32> {
        let mut writer = store.writer().unwrap();
        let ordinals = words.iter().map(|w| writer.intern(w).unwrap()).collect();
        writer.publish();
        ordinals
    }

    fn word(i: u32) -> String {
        format!("w{i:x}")
    }

    #[test]
    fn words_is_shared_between_threads_and_a_slot_is_32_bytes() {
        fn shared<T: Send + Sync>() {}
        shared::<Words>();
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<Slot>(), 32);
    }

    #[test]
    fn every_ordinal_has_one_slot() {
        assert_eq!((locate(0), locate(1023), locate(1024), locate(3071), locate(3072)), ((0, 0), (0, 1023), (1, 0), (1, 2047), (2, 0)));
        assert_eq!(locate(u32::MAX), (22, 1023));
        let mut next = 0u32;
        // every ordinal of the first buckets, one by one: Miri takes a minute for eight of them
        for k in 0..if cfg!(miri) { 2 } else { 8 } {
            for offset in 0..1024usize << k {
                assert_eq!(locate(next), (k, offset));
                next += 1;
            }
        }
        assert_eq!(["", "a", &"x".repeat(127), &"x".repeat(128), &"x".repeat(16_384)].map(entry_len), [1, 2, 128, 130, 16_387]);
    }

    /// `reserve` makes a table for no more words than the store takes (it made one for `u32::MAX` more words: 32 GiB).
    #[test]
    fn reserve_is_bounded_by_the_limit_of_the_store() {
        let words = Words::new(10 * ENTRY_COST_BYTES);
        let mut writer = words.writer().unwrap();
        writer.reserve(u32::MAX);
        assert!(writer.state.table.capacity() < 1 << 16, "{}", writer.state.table.capacity());
        assert_eq!(writer.intern("ab").unwrap(), 0);
    }

    #[test]
    fn interning_deduplicates() {
        let s = store(10);
        assert_eq!(add(&s, &["alpha", "beta", "alpha"]), [0, 1, 0]);
        assert_eq!((s.lookup("beta"), s.lookup("gamma"), s.get(1), s.get(2)), (Some(1), None, Some("beta"), None));
        assert_eq!((s.word_count(), s.byte_len(), s.byte_len_of(1), s.byte_len_of(0)), (2, 11, 6, 0));
        assert_eq!(add(&s, &["beta", "gamma"]), [1, 2]);
    }

    #[test]
    fn staged_words_are_seen_by_the_writer_only_until_they_are_published() {
        let s = store(100);
        add(&s, &["old"]);
        let mut writer = s.writer().unwrap();
        assert_eq!((writer.intern("new").unwrap(), writer.intern("old").unwrap(), writer.intern("new").unwrap()), (1, 0, 1));
        assert_eq!((writer.lookup("new"), writer.get(1), writer.get(0), writer.word_count()), (Some(1), Some("new"), Some("old"), 2));
        assert_eq!((s.lookup("new"), s.get(1), s.word_count(), s.byte_len()), (None, None, 1, 4));
        writer.publish();
        assert_eq!((s.lookup("new"), s.get(1), s.word_count(), s.byte_len()), (Some(1), Some("new"), 2, 8));
        assert_eq!((writer.lookup("new"), writer.get(1), writer.word_count()), (Some(1), Some("new"), 2));
    }

    #[test]
    fn a_discarded_row_leaves_no_word() {
        let s = store(1000);
        add(&s, &["keep"]);
        {
            let mut writer = s.writer().unwrap();
            // more than the scan limit, so the map of staged words is used and emptied too
            for i in 0..40 {
                assert_eq!(writer.intern(&word(i)).unwrap(), 1 + i);
            }
            writer.discard();
            assert_eq!((writer.word_count(), writer.lookup(&word(3)), writer.get(1)), (1, None, None));
            assert_eq!(writer.intern("after").unwrap(), 1);
            // dropped without a publish: discarded as well
        }
        assert_eq!((s.word_count(), s.lookup(&word(3)), s.lookup("after"), s.lookup("keep"), s.get(1)), (1, None, None, Some(0), None));
        assert_eq!(s.byte_len(), 5);
        assert_eq!(add(&s, &["new"]), [1]);
    }

    #[test]
    fn full_dictionary_rejects_new_words_but_not_known_ones() {
        let s = store(2);
        let mut writer = s.writer().unwrap();
        assert_eq!((writer.intern("aa").unwrap(), writer.intern("bb").unwrap()), (0, 1));
        // staged words count: the third word fails although nothing is published yet
        assert!(matches!(writer.intern("cc"), Err(Error::DictionaryFull)));
        assert_eq!(writer.intern("aa").unwrap(), 0);
        writer.publish();
        assert!(matches!(writer.intern("cc"), Err(Error::DictionaryFull)));
        assert_eq!((writer.intern("bb").unwrap(), writer.word_count()), (1, 2));
        drop(writer);
        assert_eq!((s.word_count(), s.lookup("cc")), (2, None));
        // a limit below one entry takes no word, and a discard frees the room of the staged words
        assert!(matches!(Words::new(ENTRY_COST_BYTES - 1).writer().unwrap().intern("aa"), Err(Error::DictionaryFull)));
        let s = store(1);
        let mut writer = s.writer().unwrap();
        writer.intern("aa").unwrap();
        writer.discard();
        assert_eq!(writer.intern("bb").unwrap(), 0);
    }

    #[test]
    fn a_full_heap_rejects_new_words_at_the_byte_limit() {
        // 10 bytes are kept free: with a limit of 30, a 5-byte word is refused once 16 bytes are held
        let s = Words::with_limits(usize::MAX, 30);
        let mut writer = s.writer().unwrap();
        assert_eq!((writer.intern("aaaaa").unwrap(), writer.intern("bbbbb").unwrap()), (0, 1)); // 6 + 6 bytes, staged
        assert_eq!(writer.intern("ccc").unwrap(), 2); // 12 + 3 + 10 <= 30
        assert!(matches!(writer.intern("ddddd"), Err(Error::HeapFull))); // 16 + 5 + 10 > 30
        writer.publish();
        assert!(matches!(writer.intern("ddddd"), Err(Error::HeapFull)));
        assert_eq!(writer.intern("dddd").unwrap(), 3); // 16 + 4 + 10 <= 30
        assert_eq!((writer.intern("ccc").unwrap(), s.byte_len()), (2, 16));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "768 words fill the first table: a minute under Miri. The rebuild scenarios below replace tables with few words"
    )]
    fn the_table_grows_and_old_snapshots_still_find_old_words() {
        let count = 20_000;
        let s = store(usize::MAX / ENTRY_COST_BYTES);
        let hash = |w: &str| xxh3(w.as_bytes(), 0);
        let first = s.table.load();
        let mut snapshots = vec![(0u32, first.clone())];
        for i in 0..count {
            let mut writer = s.writer().unwrap();
            assert_eq!(writer.intern(&word(i)).unwrap(), i);
            writer.publish();
            drop(writer);
            let table = s.table.load();
            if table.seq != snapshots.last().unwrap().1.seq {
                // the previous table, one generation old now, was not touched: it finds every word it had, by itself
                let (_, previous) = snapshots.last().unwrap();
                assert_eq!(table.seq, previous.seq + 1);
                assert!((0..i).all(|o| s.find(previous, hash(&word(o)), &word(o)) == Some(o)), "table {} at {i}", previous.seq);
                snapshots.push((i, table));
            }
        }
        assert!(snapshots.len() > 4, "{} tables", snapshots.len());
        // some chains hold more than one word
        let table = s.table.load();
        assert!(table.heads.iter().filter(|head| head.load(Relaxed) != 0).count() < count as usize);
        for o in 0..count {
            assert_eq!((s.lookup(&word(o)), s.get(o).map(str::to_owned)), (Some(o), Some(word(o))));
        }
        assert_eq!((s.lookup("missing"), s.get(count), s.word_count()), (None, None, count));
        // a reader that still holds any older table finds the old words and the new ones
        for (_, old) in &snapshots {
            for o in (0..count).step_by(7) {
                assert_eq!(s.lookup_from(old.clone(), hash(&word(o)), &word(o)), Some(o), "from table {}", old.seq);
            }
            assert_eq!(s.lookup_from(old.clone(), hash("missing"), "missing"), None);
        }
        assert_eq!(s.byte_len(), (0..count).map(|o| entry_len(&word(o))).sum::<u64>());
    }

    #[test]
    fn reserving_builds_one_table_and_keeps_the_words() {
        let s = store(usize::MAX / ENTRY_COST_BYTES);
        add(&s, &["aa", "bb"]);
        let mut writer = s.writer().unwrap();
        writer.intern("cc").unwrap();
        // under Miri a smaller table and few words: it takes seconds to build 16,384 heads and a second per hundred words
        let (count, reserve, heads) = if cfg!(miri) { (60, 2_000, 4_096) } else { (10_000, 10_000, 16_384) };
        writer.reserve(reserve);
        writer.publish();
        for i in 0..count {
            writer.intern(&word(i)).unwrap();
            writer.publish();
        }
        drop(writer);
        assert_eq!((s.table.load().seq, s.table.load().heads.len()), (1, heads));
        assert_eq!(
            (s.lookup("aa"), s.lookup("cc"), s.lookup(&word(count - 1)), s.word_count()),
            (Some(0), Some(2), Some(count + 2), count + 3)
        );
    }

    #[test]
    fn many_staged_words_with_one_hash_are_told_apart() {
        // the map of staged words holds one position per hash; a word that shares a hash is found by the scan
        let s = store(1000);
        let mut writer = s.writer().unwrap();
        for i in 0..20 {
            writer.intern(&word(i)).unwrap();
        }
        let WriterState { staged, index, .. } = &mut *writer.state;
        let shared_hash = staged[3].0;
        staged[15].0 = shared_hash;
        index.clear();
        for (i, (hash, _)) in staged.iter().enumerate() {
            index.entry(*hash).or_insert(i);
        }
        assert_eq!(writer.state.staged_position(shared_hash, &word(15)), Some(15));
        assert_eq!(writer.state.staged_position(shared_hash, &word(3)), Some(3));
        assert_eq!(writer.state.staged_position(shared_hash, "other"), None);
    }

    #[test]
    fn readers_see_only_published_words() {
        // under Miri every step is interpreted: two readers, and words just past the first group of 64, in batches
        let (threads, total, batch, samples) = if cfg!(miri) { (2u64, 66u32, 33u32, 3) } else { (4, 1_000_000, 100, 16) };
        let s = store(usize::MAX / ENTRY_COST_BYTES);
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..threads)
                .map(|reader| {
                    let (s, done) = (&s, &done);
                    scope.spawn(move || {
                        let mut seed = 0x9E37_79B9_7F4A_7C15 ^ reader;
                        let (mut rounds, mut last) = (0u64, 0u32);
                        loop {
                            let finished = done.load(Acquire);
                            let n = s.word_count();
                            assert!(n >= last, "the word count went back");
                            last = n;
                            assert_eq!(s.get(n + 1_000_000), None);
                            for sample in 0..samples {
                                if n == 0 {
                                    break;
                                }
                                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                                // the newest word, the oldest, then any
                                let i = [n - 1, 0, ((seed >> 33) % u64::from(n)) as u32][sample.min(2)];
                                let text = s.get(i).unwrap_or_else(|| panic!("word {i} of {n} is missing"));
                                assert_eq!(text, word(i));
                                assert_eq!(s.lookup(text), Some(i));
                            }
                            rounds += 1;
                            if finished {
                                return rounds;
                            }
                        }
                    })
                })
                .collect();
            let mut next = 0;
            while next < total {
                let mut writer = s.writer().unwrap();
                for _ in 0..batch {
                    assert_eq!(writer.intern(&word(next)).unwrap(), next);
                    next += 1;
                }
                // staged: no reader may see them
                assert_eq!(s.word_count(), next - batch);
                writer.publish();
            }
            done.store(true, Release);
            for reader in readers {
                assert!(reader.join().unwrap() > 0);
            }
        });
        assert_eq!(s.word_count(), total);
        assert!((0..total).step_by(997).all(|i| s.lookup(&word(i)) == Some(i)));
    }

    // One race per test from here on, sized for Miri (`just miri` tries several schedules of each) and run in full
    // natively.

    const fn sized(native: u32, miri: u32) -> u32 {
        if cfg!(miri) { miri } else { native }
    }

    fn hash(word: &str) -> u64 {
        xxh3(word.as_bytes(), 0)
    }

    /// Replaces the table by the next one (twice as large) without adding a word.
    fn rebuild(writer: &mut WordsWriter<'_>) {
        let seq = writer.state.table.seq;
        writer.reserve(writer.state.table.capacity() as u32 + 1 - writer.word_count());
        assert_eq!(writer.state.table.seq, seq + 1);
    }

    /// Words `0..` until `pairs` pairs of them share a chain of the first table and not of the third (their hashes
    /// agree in the low 10 bits and differ in the next 2). Returns how many words that took and the pairs.
    fn words_that_share_a_chain(pairs: usize) -> (u32, Vec<(u32, u32)>) {
        let mut seen: HashMap<u64, u32> = HashMap::new();
        let mut found = Vec::new();
        let mut i = 0;
        while found.len() < pairs {
            let h = hash(&word(i));
            match seen.get(&(h % FIRST_TABLE as u64)) {
                Some(&older) if hash(&word(older)) % (4 * FIRST_TABLE as u64) != h % (4 * FIRST_TABLE as u64) => found.push((older, i)),
                Some(_) => {}
                None => _ = seen.insert(h % FIRST_TABLE as u64, i),
            }
            i += 1;
        }
        (i, found)
    }

    #[test]
    fn a_lookup_races_the_publish_of_its_word() {
        for round in 0..sized(2_000, 2) {
            let s = store(1000);
            add(&s, &["old"]);
            let batch = [format!("new{round}a"), format!("new{round}b"), format!("new{round}c")];
            std::thread::scope(|scope| {
                let reader = scope.spawn(|| {
                    // not yet, or with its text: never an ordinal that `get` cannot read
                    let mut found = 0;
                    while found < batch.len() {
                        found = 0;
                        for (i, text) in batch.iter().enumerate() {
                            if let Some(ordinal) = s.lookup(text) {
                                assert_eq!((ordinal, s.get(ordinal)), (1 + i as u32, Some(text.as_str())));
                                found += 1;
                            }
                        }
                        assert_eq!(s.lookup("old"), Some(0));
                    }
                });
                let mut writer = s.writer().unwrap();
                batch.iter().for_each(|text| _ = writer.intern(text).unwrap());
                writer.publish();
                drop(writer);
                reader.join().unwrap();
            });
            assert_eq!(s.word_count(), 4);
        }
    }

    #[test]
    fn a_word_reached_through_a_chain_has_its_text() {
        // The publication order itself (module documentation): the text is set before the chain head names the word.
        // `lookup` would only miss a word whose text came late, so the heads are read here as a reader's walk does.
        for _ in 0..sized(300, 2) {
            let s = store(1000);
            let count = sized(200, 16);
            let done = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let reader = scope.spawn(|| {
                    let mut seen = 0;
                    while !done.load(Acquire) {
                        let table = s.table.load();
                        for i in 0..count {
                            let head = table.head(hash(&word(i))).load(Acquire);
                            if head != 0 {
                                let slot = s.slot(head - 1).expect("a word in a chain has its slot");
                                assert!(slot.text.get().is_some(), "word {} is in a chain and has no text", head - 1);
                                seen += 1;
                            }
                        }
                    }
                    seen
                });
                for i in 0..count {
                    let mut writer = s.writer().unwrap();
                    writer.intern(&word(i)).unwrap();
                    writer.publish();
                }
                done.store(true, Release);
                reader.join().unwrap();
            });
        }
    }

    #[test]
    fn the_count_and_the_byte_length_race_a_publish() {
        // Every word below a loaded count has its text and the byte offset of its group; batches cross the groups.
        let (total, batch) = (sized(20_000, 66), sized(7, 33));
        let s = store(usize::MAX / ENTRY_COST_BYTES);
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let (mut last, mut bytes) = (0u32, 0u64);
                loop {
                    let finished = done.load(Acquire);
                    let n = s.word_count();
                    assert!(n >= last, "the word count went back");
                    for i in last..n {
                        bytes += entry_len(s.get(i).unwrap_or_else(|| panic!("word {i} of {n} is missing")));
                    }
                    last = n;
                    assert_eq!(s.byte_len_of(n), bytes, "the bytes of the first {n} words");
                    if finished {
                        return n;
                    }
                }
            });
            let mut next = 0;
            while next < total {
                let mut writer = s.writer().unwrap();
                (next..next + batch).for_each(|i| _ = writer.intern(&word(i)).unwrap());
                next += batch;
                writer.publish();
            }
            done.store(true, Release);
            assert_eq!(reader.join().unwrap(), next);
        });
    }

    #[test]
    fn a_lookup_races_table_rebuilds() {
        // Readers of the current table while it is replaced (three times; once under Miri, where building a table of
        // thousands of heads takes seconds), with words coming in between.
        let (per_table, tables) = (sized(300, 6), sized(3, 1));
        let s = store(usize::MAX / ENTRY_COST_BYTES);
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        let mut rounds = 0u32;
                        loop {
                            let finished = done.load(Acquire);
                            let n = s.word_count();
                            for i in (0..n).rev().step_by(1 + n as usize / 16) {
                                assert_eq!(s.lookup(&word(i)), Some(i), "word {i} of {n}, table {}", s.table.load().seq);
                            }
                            assert_eq!(s.lookup("missing"), None);
                            rounds += 1;
                            if finished {
                                return rounds;
                            }
                        }
                    })
                })
                .collect();
            let mut next = 0;
            for _ in 0..=tables {
                for _ in 0..per_table {
                    let mut writer = s.writer().unwrap();
                    assert_eq!(writer.intern(&word(next)).unwrap(), next);
                    writer.publish();
                    next += 1;
                }
                if s.table.load().seq < tables {
                    rebuild(&mut s.writer().unwrap());
                }
            }
            done.store(true, Release);
            readers.into_iter().for_each(|reader| assert!(reader.join().unwrap() > 0));
        });
        assert_eq!(s.table.load().seq, tables);
    }

    #[test]
    fn a_reader_of_an_old_table_races_the_rebuild_that_takes_its_links() {
        // Table 2 is built over the links of table 0. A reader that still walks table 0 then loses the older word of a
        // chain that table 2 splits, sees that the table was replaced and looks again.
        let (count, pairs) = words_that_share_a_chain(sized(2, 1) as usize);
        for _ in 0..sized(200, 2) {
            let s = store(usize::MAX / ENTRY_COST_BYTES);
            {
                let mut writer = s.writer().unwrap();
                (0..count).for_each(|i| _ = writer.intern(&word(i)).unwrap());
                writer.publish();
            }
            let old = s.table.load();
            assert_eq!(old.seq, 0);
            let done = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let reader = scope.spawn(|| {
                    loop {
                        let finished = done.load(Acquire);
                        for &(older, newer) in &pairs {
                            for i in [older, newer] {
                                assert_eq!(s.lookup_from(old.clone(), hash(&word(i)), &word(i)), Some(i), "word {i} from table 0");
                            }
                        }
                        assert_eq!(s.lookup_from(old.clone(), hash("missing"), "missing"), None);
                        if finished {
                            return;
                        }
                    }
                });
                let mut writer = s.writer().unwrap();
                rebuild(&mut writer);
                rebuild(&mut writer);
                // a word that table 0 never had
                assert_eq!(writer.intern("late").unwrap(), count);
                writer.publish();
                drop(writer);
                done.store(true, Release);
                reader.join().unwrap();
            });
            // After the rebuilds the walk of table 0 alone misses the older word of each pair: it is the look at the
            // current table that finds it. (If this fails the scenario above tests nothing.)
            for &(older, _) in &pairs {
                assert_eq!(s.find(&old, hash(&word(older)), &word(older)), None, "word {older}");
                assert_eq!(s.lookup_from(old.clone(), hash(&word(older)), &word(older)), Some(older));
            }
            assert_eq!(s.lookup_from(old.clone(), hash("late"), "late"), Some(count));
        }
    }

    #[test]
    fn a_discard_races_readers_that_never_see_its_words() {
        let rows = sized(3_000, 20);
        let s = store(usize::MAX / ENTRY_COST_BYTES);
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut last = 0;
                loop {
                    let finished = done.load(Acquire);
                    let n = s.word_count();
                    assert!(n >= last);
                    last = n;
                    // kept words are numbered without a gap, as if the discarded rows never were
                    (0..n).rev().take(4).for_each(|i| assert_eq!(s.get(i), Some(format!("kept{i}").as_str())));
                    for row in 0..rows {
                        assert_eq!(s.lookup(&format!("gone{row}")), None, "a discarded word is visible");
                    }
                    assert_eq!(s.get(n + rows), None);
                    if finished {
                        return;
                    }
                }
            });
            for row in 0..rows {
                let mut writer = s.writer().unwrap();
                // the row that fails: a new word and a known one, then the discard (every other time by the drop). `row`
                // words were kept so far, so the next new word is numbered `row` each time.
                assert_eq!(writer.intern(&format!("gone{row}")).unwrap(), row);
                if row > 0 {
                    assert_eq!(writer.intern("kept0").unwrap(), 0);
                }
                if row % 2 == 0 {
                    writer.discard();
                } else {
                    drop(writer);
                    writer = s.writer().unwrap();
                }
                assert_eq!(writer.intern(&format!("kept{row}")).unwrap(), row);
                writer.publish();
            }
            done.store(true, Release);
            reader.join().unwrap();
        });
        assert_eq!(s.word_count(), rows);
    }

    #[test]
    fn two_writers_take_turns_through_the_writer_lock() {
        // Each row: own words and a word both threads use, staged and published under the lock. One ordinal per word.
        let rows = sized(2_000, 6);
        let s = store(usize::MAX / ENTRY_COST_BYTES);
        std::thread::scope(|scope| {
            let writers: Vec<_> = (0..2u32)
                .map(|id| {
                    let s = &s;
                    scope.spawn(move || {
                        for row in 0..rows {
                            let mut writer = s.writer().unwrap();
                            let before = writer.word_count();
                            let own = writer.intern(&format!("t{id}r{row}")).unwrap();
                            let shared = writer.intern(&format!("shared{row}")).unwrap();
                            // a new word is numbered after everything published: nobody else staged meanwhile
                            assert_eq!(own, before);
                            assert!(shared <= before + 1);
                            writer.publish();
                            assert_eq!(
                                (writer.lookup(&format!("t{id}r{row}")), s.word_count()),
                                (Some(own), before + 1 + u32::from(shared > before))
                            );
                        }
                    })
                })
                .collect();
            let reader = scope.spawn(|| {
                let mut n = 0;
                while n < 3 * rows {
                    n = s.word_count();
                    if n > 0 {
                        let text = s.get(n - 1).expect("a word below the count");
                        assert_eq!(s.lookup(text), Some(n - 1));
                    }
                }
            });
            writers.into_iter().for_each(|writer| writer.join().unwrap());
            reader.join().unwrap();
        });
        // three words per row, each once
        let mut texts: Vec<&str> = (0..s.word_count()).map(|i| s.get(i).unwrap()).collect();
        assert_eq!(texts.len() as u32, 3 * rows);
        texts.sort_unstable();
        texts.dedup();
        assert_eq!(texts.len() as u32, 3 * rows, "a word was stored twice");
        assert!((0..rows).all(|row| s.lookup(&format!("shared{row}")).is_some()));
    }

    #[test]
    fn a_panic_under_the_writer_is_an_error_afterwards() {
        let s = store(10);
        add(&s, &["kept"]);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut writer = s.writer().unwrap();
            writer.intern("lost").unwrap();
            panic!("on purpose");
        }));
        assert!(panicked.is_err());
        assert!(matches!(s.writer(), Err(Error::Corrupt(_))));
        assert_eq!((s.lookup("kept"), s.lookup("lost"), s.word_count()), (Some(0), None, 1));
    }

    #[derive(Debug, Clone)]
    enum Op {
        Intern(String),
        Publish,
        Discard,
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            // few distinct words, so repeats are common; some long ones
            12 => "[a-d]{1,3}".prop_map(Op::Intern),
            2 => "[a-z]{0,200}".prop_map(Op::Intern),
            2 => Just(Op::Publish),
            1 => Just(Op::Discard),
        ]
    }

    proptest! {
        #[test]
        #[cfg_attr(miri, ignore = "256 cases of up to 300 operations on one thread: minutes under Miri, and no race to find")]
        fn interning_matches_a_hash_map_model(ops in prop::collection::vec(op(), 0..300), limit in prop_oneof![Just(usize::MAX / ENTRY_COST_BYTES), 1usize..40]) {
            let s = store(limit);
            let mut writer = s.writer().unwrap();
            let (mut ordinals, mut published): (HashMap<String, u32>, Vec<String>) = Default::default();
            let mut staged: Vec<String> = Vec::new();
            for op in ops {
                match op {
                    Op::Intern(text) => {
                        let known = ordinals.get(&text).copied().or_else(|| {
                            staged.iter().position(|w| *w == text).map(|i| (published.len() + i) as u32)
                        });
                        match known {
                            Some(ordinal) => prop_assert_eq!(writer.intern(&text).unwrap(), ordinal),
                            None if published.len() + staged.len() >= limit => {
                                prop_assert!(matches!(writer.intern(&text), Err(Error::DictionaryFull)));
                            }
                            None => {
                                prop_assert_eq!(writer.intern(&text).unwrap(), (published.len() + staged.len()) as u32);
                                staged.push(text);
                            }
                        }
                    }
                    Op::Publish => {
                        writer.publish();
                        for text in staged.drain(..) {
                            ordinals.insert(text.clone(), published.len() as u32);
                            published.push(text);
                        }
                    }
                    Op::Discard => {
                        writer.discard();
                        staged.clear();
                    }
                }
                // the writer sees the staged words; readers only the published ones
                prop_assert_eq!(writer.word_count() as usize, published.len() + staged.len());
                prop_assert_eq!(s.word_count() as usize, published.len());
                for (i, text) in staged.iter().enumerate() {
                    let ordinal = (published.len() + i) as u32;
                    prop_assert_eq!((writer.lookup(text), writer.get(ordinal)), (Some(ordinal), Some(text.as_str())));
                    prop_assert_eq!((s.lookup(text), s.get(ordinal)), (None, None));
                }
            }
            let mut bytes = 0;
            for (i, text) in published.iter().enumerate() {
                let ordinal = i as u32;
                prop_assert_eq!(s.byte_len_of(ordinal), bytes);
                bytes += entry_len(text);
                prop_assert_eq!((s.lookup(text), s.get(ordinal)), (Some(ordinal), Some(text.as_str())));
                prop_assert_eq!((writer.lookup(text), writer.get(ordinal)), (Some(ordinal), Some(text.as_str())));
                prop_assert_eq!(ordinals[text], ordinal);
            }
            prop_assert_eq!((s.byte_len(), s.byte_len_of(u32::MAX), s.get(published.len() as u32)), (bytes, bytes, None));
        }
    }
}
