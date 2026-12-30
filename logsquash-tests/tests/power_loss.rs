//! What a power loss can leave of the pending files, which are not synced (bug hunt of 2026-12-25). The model: each
//! file (each 4096-byte page of it) comes back as it was at some earlier time, as zeros, or not at all, independently
//! of the others; the manifest, `heap.bin` and the segments are synced. Every test here builds such a folder from
//! copies taken while the writer was quiet. Before the checksums of the pending files (DESIGN.md decision 211) a
//! writable open showed rows with other values than were pushed, and committed them.
#![cfg(all(not(logsquash_loom), feature = "mmap", unix))]

use adaptif_gatotkaca_logsquash::{
    Column, ColumnType, FileStat, FileSystem, FsBase, OpenMode, OwnedValue, Schema, StdFile, StdFs, Store, StoreOptions, Value,
};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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

/// `StdFs` whose `rename` fails on demand (the manifest of a commit).
#[derive(Clone, Default)]
struct RenameFs {
    fail: Arc<AtomicBool>,
}

impl FsBase for RenameFs {
    type File = StdFile;
}

impl FileSystem for RenameFs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<StdFile> {
        StdFs.open(path, mode)
    }
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        StdFs.read(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(io::Error::other("injected"));
        }
        StdFs.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        StdFs.remove_file(path)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        StdFs.create_dir_all(path)
    }
    fn read_dir(&self, dir: &Path) -> io::Result<Vec<OsString>> {
        StdFs.read_dir(dir)
    }
    fn stat(&self, path: &Path) -> io::Result<Option<FileStat>> {
        StdFs.stat(path)
    }
    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        StdFs.sync_dir(dir)
    }
}

/// Two epochs after a commit that failed: 20 committed rows, rows 20..60 frozen in the epoch the manifest names, rows
/// 60..80 in the next one. Returns the folder and the header of the frozen epoch as it was before the commit.
fn frozen_and_live() -> (tempfile::TempDir, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let fs = RenameFs::default();
    let store = Store::create_in(fs.clone(), dir.path(), opts()).unwrap();
    let frame = store.create_frame("f", Schema::new(vec![Column::new("id", ColumnType::U64)]).unwrap()).unwrap();
    (0..20).for_each(|n| _ = frame.push_row(&[Value::U64(n)]).unwrap());
    store.commit().unwrap();
    (20..60).for_each(|n| _ = frame.push_row(&[Value::U64(n)]).unwrap());
    let header = std::fs::read(pending_file(dir.path(), ".hdr")).unwrap();
    fs.fail.store(true, Ordering::SeqCst);
    store.commit().unwrap_err();
    fs.fail.store(false, Ordering::SeqCst);
    (60..80).for_each(|n| _ = frame.push_row(&[Value::U64(n)]).unwrap());
    (dir, header)
}

/// What a writable open shows: (row number, value) of the rows that are not their own number, the count, the report.
fn ids(dir: &Path) -> (Vec<(u64, OwnedValue)>, u64, bool) {
    let store = Store::open(dir, opts()).unwrap();
    let frame = store.frame("f").unwrap();
    let rows = frame.len().unwrap();
    let wrong = (0..rows).map(|n| (n, frame.value(n, 0).unwrap())).filter(|(n, value)| *value != OwnedValue::U64(*n)).collect();
    (wrong, rows, store.recovery().pending_files_missing)
}

/// The counter file of the FROZEN epoch is gone (it never reached the directory): its 40 rows are lost. The rows of the
/// next epoch used to stay and move down to their numbers (row 20 read 60), with no report; the buffer of the next
/// epoch records the row it starts at now (DESIGN.md decision 212), and is given up with them.
#[test]
fn a_lost_counter_file_of_the_frozen_epoch_moves_the_later_rows_down_without_a_report() {
    let (dir, _) = frozen_and_live();
    std::fs::remove_file(pending_file(dir.path(), ".f0.ctr")).unwrap();
    let (wrong, rows, missing) = ids(dir.path());
    assert!(missing, "{rows} rows of 80 and no report; rows under another number: {:?}", wrong.first());
    assert!(wrong.is_empty(), "{rows} rows, {} under another number, the first: {:?}", wrong.len(), wrong.first());
}

/// The same with a damaged file of the frozen epoch (its cells chunk is gone). It was reported, but what was lost was
/// not a suffix: the 20 rows of the next epoch were shown as rows 20..40.
#[test]
fn a_damaged_buffer_of_the_frozen_epoch_moves_the_later_rows_down() {
    let (dir, _) = frozen_and_live();
    std::fs::remove_file(pending_file(dir.path(), ".f0.cells.0000")).unwrap();
    let (wrong, rows, missing) = ids(dir.path());
    assert!(missing);
    assert!(wrong.is_empty(), "{rows} rows, {} under another number, the first: {:?}", wrong.len(), wrong.first());
}

/// The header of the frozen epoch comes back as it was before the freeze stored `next` in it: the open takes the epoch
/// as the live one and deletes the files of the next epoch as leftovers. Its 20 rows are lost; that is reported now.
#[test]
fn a_frozen_header_from_before_the_freeze_loses_the_next_epoch_without_a_report() {
    let (dir, before) = frozen_and_live();
    std::fs::write(pending_file(dir.path(), ".hdr"), before).unwrap();
    let (wrong, rows, missing) = ids(dir.path());
    assert!(wrong.is_empty());
    assert!(rows == 80 || missing, "{rows} rows of 80 and no report");
}

/// The plain case: the counter file of a dataframe comes back older than its rows. A suffix is lost, which is the
/// documented price of a power loss; it is reported now, because the cells chunk holds 30 whole rows after the
/// published length (a writer that was killed leaves at most one).
#[test]
fn a_counter_file_older_than_its_rows_loses_them_without_a_report() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path(), opts()).unwrap();
    let frame = store.create_frame("f", Schema::new(vec![Column::new("id", ColumnType::U64)]).unwrap()).unwrap();
    (0..10).for_each(|n| _ = frame.push_row(&[Value::U64(n)]).unwrap());
    let counters = pending_file(dir.path(), ".f0.ctr");
    let earlier = std::fs::read(&counters).unwrap();
    (10..40).for_each(|n| _ = frame.push_row(&[Value::U64(n)]).unwrap());
    drop((frame, store));
    std::fs::write(&counters, earlier).unwrap(); // the power loss

    let (wrong, rows, missing) = ids(dir.path());
    assert!(wrong.is_empty());
    assert!(rows == 40 || missing, "{rows} rows of 40 and no report");
}
