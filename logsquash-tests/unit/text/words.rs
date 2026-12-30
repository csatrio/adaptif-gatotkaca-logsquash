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
#[cfg_attr(miri, ignore = "768 words fill the first table: a minute under Miri. The rebuild scenarios below replace tables with few words")]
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
