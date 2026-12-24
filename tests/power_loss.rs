//! What a power loss can leave of the pending files, which are not synced (bug hunt of 2026-12-25). The model: each
//! file (each 4096-byte page of it) comes back as it was at some earlier time, as zeros, or not at all, independently
//! of the others; the manifest, `heap.bin` and the segments are synced. Every test here builds such a folder from
//! copies taken while the writer was quiet. Before the checksums of the pending files (DESIGN.md decision 211) a
//! writable open showed rows with other values than were pushed, and committed them.
#![cfg(all(not(gk_loom), feature = "mmap", unix))]

use adaptif_gatotkaca_logsquash::{Column, ColumnType, OwnedValue, Schema, Store, StoreOptions, Value};
use std::path::{Path, PathBuf};

const PAGE: usize = 4096;

fn opts() -> StoreOptions {
    StoreOptions { zstd_level: 3, ..Default::default() }
}

/// The pending file of `dir` whose name ends with `suffix` (of the lowest epoch, if several have one).
fn pending_file(dir: &Path, suffix: &str) -> PathBuf {
    let mut found: Vec<(u64, PathBuf)> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rest = name.strip_prefix("p-")?.strip_suffix(suffix)?;
            let epoch = rest.split_once('-')?.1.parse().ok()?;
            Some((epoch, entry.path()))
        })
        .collect();
    found.sort();
    found.first().unwrap_or_else(|| panic!("no pending file {suffix}")).1.clone()
}

fn text(n: u64) -> String {
    let mut text = format!("row {n}");
    (0..30).for_each(|i| text.push_str([" error", " timeout", " retry", " connect"][((n + i) % 4) as usize]));
    text
}

/// The row heap of a dataframe comes back older than its counters (the counter page was written back after row 209, the
/// row-heap pages after row 9): the rows from 10 on read as an empty string or as the first word of the store repeated,
/// with no error and no report, and a commit stores them so.
#[test]
fn a_row_heap_older_than_the_row_count_gives_other_text() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path(), opts()).unwrap();
    let schema = Schema::new(vec![Column::new("id", ColumnType::U64), Column::new("msg", ColumnType::String).index_words()]).unwrap();
    let frame = store.create_frame("f", schema).unwrap();
    (0..10).for_each(|n| _ = frame.push_row(&[Value::U64(n), Value::Str(&text(n))]).unwrap());
    let rheap = pending_file(dir.path(), ".f0.rheap.0000");
    let earlier = std::fs::read(&rheap).unwrap();
    (10..210).for_each(|n| _ = frame.push_row(&[Value::U64(n), Value::Str(&text(n))]).unwrap());
    drop((frame, store));
    std::fs::write(&rheap, earlier).unwrap(); // the power loss

    let store = Store::open(dir.path(), opts()).unwrap();
    let frame = store.frame("f").unwrap();
    let rows = frame.len().unwrap();
    let wrong: Vec<(u64, OwnedValue)> = (0..rows)
        .filter_map(|n| {
            let value = frame.value(n, 1).unwrap();
            (value != OwnedValue::Str(text(n))).then_some((n, value))
        })
        .collect();
    let report = store.recovery();
    let committed = store.commit().and_then(|()| store.verify());
    assert!(
        wrong.is_empty(),
        "{} of {rows} rows read with other text, {report:?}, commit and verify: {committed:?}; the first: {:.120?}, the last: {:.120?}",
        wrong.len(),
        wrong.first(),
        wrong.last()
    );
    assert!(rows == 210 || report.pending_files_missing, "{rows} rows, {report:?}");
}

/// The same for the cells: they come back older than their counter, and the rows after read as zeros (not as nulls, not
/// as an error). A dataframe with a text column is saved by chance (a cell of 0 is no row-heap offset: its buffer is
/// dropped and reported); a dataframe of numbers has nothing that tells.
#[test]
fn cells_older_than_the_row_count_give_zeros() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path(), opts()).unwrap();
    let schema = Schema::new(vec![Column::new("a", ColumnType::U64), Column::new("b", ColumnType::I64)]).unwrap();
    let frame = store.create_frame("f", schema).unwrap();
    let row = |n: u64| [Value::U64(n + 1), Value::I64(-(n as i64) - 1)];
    (0..10).for_each(|n| _ = frame.push_row(&row(n)).unwrap());
    let cells = pending_file(dir.path(), ".f0.cells.0000");
    let earlier = std::fs::read(&cells).unwrap();
    (10..500).for_each(|n| _ = frame.push_row(&row(n)).unwrap());
    drop((frame, store));
    std::fs::write(&cells, earlier).unwrap(); // the power loss

    let store = Store::open(dir.path(), opts()).unwrap();
    let frame = store.frame("f").unwrap();
    let rows = frame.len().unwrap();
    let wrong: Vec<(u64, Vec<OwnedValue>)> = (0..rows)
        .filter_map(|n| {
            let got = frame.row(n).unwrap();
            (got != [OwnedValue::U64(n + 1), OwnedValue::I64(-(n as i64) - 1)]).then_some((n, got))
        })
        .collect();
    let report = store.recovery();
    let committed = store.commit().and_then(|()| store.verify());
    assert!(
        wrong.is_empty(),
        "{} of {rows} rows read with other values, {report:?}, commit and verify: {committed:?}; the first: {:?}",
        wrong.len(),
        wrong.first()
    );
    assert!(rows == 500 || report.pending_files_missing, "{rows} rows, {report:?}");
}

/// A 40-letter word that the tokenizer keeps as a heap word (no hex digit in it, little entropy).
fn long_word(n: u64) -> String {
    let mut word = "z".repeat(34);
    (0..6).for_each(|i| word.push((b'g' + ((n >> (4 * i)) & 15) as u8) as char));
    word
}

/// The last word of the words region lies across a page boundary, and the page after it never reached the disk while
/// the header that counts the word did. `Epoch::recover_words` takes the zeros as the end of the word (NUL is UTF-8),
/// and the row reads with a word that ends in NUL bytes. (Zeros after the word are caught, as the second empty word.)
#[test]
fn the_last_pending_word_across_a_page_that_was_lost_reads_with_nul_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path(), opts()).unwrap();
    let frame = store.create_frame("f", Schema::new(vec![Column::new("msg", ColumnType::String).index_words()]).unwrap()).unwrap();
    // 100 entries of 41 bytes (a length byte and 40 letters): the last one is at 4059..4100
    (0..100).for_each(|n| _ = frame.push_row(&[Value::Str(&long_word(n))]).unwrap());
    let header = std::fs::read(pending_file(dir.path(), ".hdr")).unwrap();
    assert_eq!(u64::from_ne_bytes(header[72..80].try_into().unwrap()), 4100, "the published length of the words");
    drop((frame, store));
    let words = pending_file(dir.path(), ".words.0000");
    let mut bytes = std::fs::read(&words).unwrap();
    bytes[2 * PAGE..].fill(0); // the page after the chunk header and the first page of words
    std::fs::write(&words, bytes).unwrap();

    let store = Store::open(dir.path(), opts()).unwrap();
    let frame = store.frame("f").unwrap();
    let rows = frame.len().unwrap();
    let report = store.recovery();
    for n in 0..rows {
        assert_eq!(frame.value(n, 0).unwrap(), OwnedValue::Str(long_word(n)), "row {n} of {rows}, {report:?}");
    }
    assert!(rows == 100 || report.pending_files_missing, "{rows} rows, {report:?}");
}
