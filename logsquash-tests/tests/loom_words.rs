//! Loom models of the chain protocol of `src/text/words.rs`: a lookup with no lock against the one writer that publishes
//! words and replaces the table. Run them with `just loom` (compiled only with `--cfg logsquash_loom`).
//!
//! **This is a stand-in, not the code that ships.** `Words` keeps its texts in `OnceLock`s and its table in an
//! `arc-swap` cell, and loom can see into neither, so the structure is written again here from loom atomics, with the
//! orderings of `words.rs` copied line by line. The models therefore check the *protocol* (that these orderings, in
//! this order, let a reader never miss a published word, also over stale reads); they do not notice a change of
//! `words.rs`. The code itself is checked by its own tests, natively and under Miri (`words::tests`:
//! `a_word_reached_through_a_chain_has_its_text`, `a_lookup_races_table_rebuilds`,
//! `a_reader_of_an_old_table_races_the_rebuild_that_takes_its_links`). What each part mirrors:
//!
//! | Here | `src/text/words.rs` |
//! |---|---|
//! | `Slot::text`, an atomic stored with `Release` and loaded with `Acquire` (0: not set) | `Slot::text`, a `OnceLock` (its `set` and `get` synchronise the same way) |
//! | `Model::tables` and `Model::current` (`Release` store, `Acquire` load) | `Words::table`, a `Snapshot<Table>`: a table is built whole, then stored; a reader loads it |
//! | `Model::find` | `Words::find`: the head and the links are loaded with `Acquire`, link `seq & 1` |
//! | `Model::lookup` | `Words::lookup_from`: a miss counts only if the table that was walked is still the current one |
//! | `Model::publish` | `WordsWriter::publish`: the text, the link (`Release`), the head (`Release`), then the count (`Release`) |
//! | `Model::grow` | `Words::grow`: the links of the next table over the other link of each slot (`Release`), then the table |
//!
//! The words are numbers and their hashes are fixed: tables have 1, 2 and 4 heads, words 1 and 2 share a chain in the
//! first two tables and are split by the third, which is the case the second link per slot and the look at the
//! current table exist for.
//!
//! No model is bounded: each tries every interleaving.

#![cfg(logsquash_loom)]

use loom::sync::Arc;
use loom::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use loom::sync::atomic::{AtomicU32, AtomicUsize};
use loom::thread;

const SLOTS: usize = 3;
const TABLES: usize = 3;

/// The hash of a word: words 1 and 2 agree in the lowest bit and differ in the next.
fn hash(word: u32) -> usize {
    [0b00, 0b10, 0b01][word as usize - 1]
}

struct Slot {
    text: AtomicU32,
    next: [AtomicU32; 2],
}

struct Table {
    heads: Vec<AtomicU32>,
}

impl Table {
    fn head(&self, hash: usize) -> &AtomicU32 {
        &self.heads[hash & (self.heads.len() - 1)]
    }
}

struct Model {
    slots: [Slot; SLOTS],
    len: AtomicU32,
    /// Table `seq` has `1 << seq` heads. A table is filled by the writer before `current` names it.
    tables: [Table; TABLES],
    current: AtomicUsize,
}

impl Model {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            slots: std::array::from_fn(|_| Slot { text: AtomicU32::new(0), next: [AtomicU32::new(0), AtomicU32::new(0)] }),
            len: AtomicU32::new(0),
            tables: std::array::from_fn(|seq| Table { heads: (0..1 << seq).map(|_| AtomicU32::new(0)).collect() }),
            current: AtomicUsize::new(0),
        })
    }

    /// `Words::find`, with the two things a reader relies on checked on the way.
    fn find(&self, seq: usize, word: u32) -> Option<u32> {
        let link = seq & 1;
        let mut next = self.tables[seq].head(hash(word)).load(Acquire);
        while next != 0 {
            let ordinal = next - 1;
            let slot = &self.slots[ordinal as usize];
            let text = slot.text.load(Acquire);
            assert_ne!(text, 0, "word {ordinal} is in a chain and has no text");
            if text == word {
                return Some(ordinal);
            }
            next = slot.next[link].load(Acquire);
            assert!(next <= ordinal, "a chain goes from newer to older words");
        }
        None
    }

    /// `Words::lookup` and `Words::lookup_from`.
    fn lookup(&self, word: u32) -> Option<u32> {
        let mut seq = self.current.load(Acquire);
        loop {
            if let Some(ordinal) = self.find(seq, word) {
                return Some(ordinal);
            }
            let current = self.current.load(Acquire);
            if current == seq {
                return None;
            }
            seq = current;
        }
    }

    /// `WordsWriter::publish` of one word. `seq` is the writer's table (`WriterState::table`).
    fn publish(&self, seq: usize, word: u32) {
        let len = self.len.load(Relaxed);
        let slot = &self.slots[len as usize];
        slot.text.store(word, Release);
        let head = self.tables[seq].head(hash(word));
        slot.next[seq & 1].store(head.load(Relaxed), Release);
        head.store(len + 1, Release);
        self.len.store(len + 1, Release);
    }

    /// `Words::grow`: builds the table after `old` over the `len` published words; returns its number.
    fn grow(&self, old: usize) -> usize {
        let seq = old + 1;
        let link = seq & 1;
        let size = self.tables[seq].heads.len();
        let mut heads = vec![0u32; size];
        for ordinal in 0..self.len.load(Relaxed) {
            let slot = &self.slots[ordinal as usize];
            let head = &mut heads[hash(slot.text.load(Relaxed)) & (size - 1)];
            slot.next[link].store(*head, Release);
            *head = ordinal + 1;
        }
        // the new table is the writer's alone until it is stored
        heads.into_iter().zip(&self.tables[seq].heads).for_each(|(head, shared)| shared.store(head, Relaxed));
        self.current.store(seq, Release);
        seq
    }
}

#[test]
fn a_lookup_races_the_publish_of_its_word() {
    loom::model(|| {
        let words = Model::new();
        words.publish(0, 1);
        let reader = {
            let words = words.clone();
            thread::spawn(move || {
                // the older word of the chain is found through the new head or the old one
                let new = words.lookup(2);
                assert_eq!(words.lookup(1), Some(0));
                new
            })
        };
        words.publish(0, 2);
        assert!(matches!(reader.join().unwrap(), None | Some(1)));
        assert_eq!(words.lookup(2), Some(1));
    });
}

#[test]
fn every_word_below_a_loaded_count_has_its_text() {
    loom::model(|| {
        let words = Model::new();
        let reader = {
            let words = words.clone();
            thread::spawn(move || {
                let count = words.len.load(Acquire);
                for ordinal in 0..count {
                    assert_eq!(words.slots[ordinal as usize].text.load(Acquire), ordinal + 1, "word {ordinal} of {count}");
                }
            })
        };
        words.publish(0, 1);
        words.publish(0, 2);
        reader.join().unwrap();
    });
}

#[test]
fn a_lookup_races_a_rebuild_and_a_publish_into_the_new_table() {
    loom::model(|| {
        let words = Model::new();
        words.publish(0, 1);
        words.publish(0, 2);
        let reader = {
            let words = words.clone();
            thread::spawn(move || {
                assert_eq!(words.lookup(1), Some(0));
                let new = words.lookup(3);
                assert_eq!(words.lookup(2), Some(1));
                new
            })
        };
        let seq = words.grow(0);
        words.publish(seq, 3);
        assert!(matches!(reader.join().unwrap(), None | Some(2)));
        assert_eq!(words.lookup(3), Some(2));
    });
}

#[test]
fn a_lookup_races_the_rebuild_that_takes_the_links_of_its_table() {
    // The reader may load table 0 and walk it while table 2 is built over the links of table 0, which cuts word 1 off
    // the chain of word 2. It must still find both.
    loom::model(|| {
        let words = Model::new();
        words.publish(0, 1);
        words.publish(0, 2);
        let reader = {
            let words = words.clone();
            thread::spawn(move || {
                assert_eq!(words.lookup(1), Some(0), "a published word was missed");
                assert_eq!(words.lookup(2), Some(1));
                assert_eq!(words.lookup(3), None);
            })
        };
        let seq = words.grow(0);
        let seq = words.grow(seq);
        reader.join().unwrap();
        // the walk of table 0 alone now misses word 1: it is the look at the current table that finds it
        assert_eq!((seq, words.find(0, 1), words.lookup(1)), (2, None, Some(0)));
    });
}
