//! A word interned through `Store::words` (not by a `push_row`) before a commit: the freeze of the commit used to count
//! it as a word of the epoch that ends while the files of that epoch did not hold it, so a reader and the next writer,
//! who count the words from the files, gave the words of the next epoch ordinals one too low (bug hunt of 2026-12-24).
//! The freeze now writes such words into the epoch first (`Epoch::sync_words`).
// mapped pending rows: what a reader of the commit and the next writer see
#![cfg(all(not(logsquash_loom), feature = "mmap"))]

use adaptif_gatotkaca_logsquash::{
    Column, ColumnType, Error, FileStat, FileSystem, FsBase, OpenMode, OwnedValue, RecoveryReport, Schema, StdFile, StdFs, Store,
    StoreOptions, Value,
};
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

fn opts() -> StoreOptions {
    StoreOptions { zstd_level: 3, ..Default::default() }
}

fn two_columns() -> Schema {
    Schema::new(vec![Column::new("id", ColumnType::U64), Column::new("msg", ColumnType::String).index_words()]).unwrap()
}

fn line(n: u64) -> String {
    format!("row {n} neww{n}")
}

/// `StdFs` whose `rename` (the manifest of a commit) fails in mode 1, and in mode 4 waits (it says so with mode 5)
/// until the mode is changed.
#[derive(Clone, Default)]
struct RenameFs {
    mode: Arc<AtomicU32>,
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
        if self.mode.compare_exchange(4, 5, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            while self.mode.load(Ordering::SeqCst) == 5 {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        if self.mode.load(Ordering::SeqCst) == 1 {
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

/// A reader that opens during the commit used to show the rows pushed during it with the words of other rows, and to
/// fail for good after it (`Corrupt("heap word ordinal")`). Nothing fails here and no process is killed: the commit
/// only takes its time.
#[test]
fn a_reader_during_a_commit_after_a_word_was_interned_outside_a_push() {
    let dir = tempfile::tempdir().unwrap();
    let fs = RenameFs::default();
    let store = Arc::new(Store::create_in(fs.clone(), dir.path(), opts()).unwrap());
    let frame = store.create_frame("f0", two_columns()).unwrap();
    (0..5).for_each(|n| _ = frame.push_row(&[Value::U64(n), Value::Str(&line(n))]).unwrap());
    {
        let mut words = store.words().writer().unwrap();
        words.intern("foreignword").unwrap();
        words.publish();
    }
    // the commit waits at the rename of its manifest
    fs.mode.store(4, Ordering::SeqCst);
    let committer = std::thread::spawn({
        let store = store.clone();
        move || store.commit()
    });
    while fs.mode.load(Ordering::SeqCst) != 5 {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    (5..10).for_each(|n| _ = frame.push_row(&[Value::U64(n), Value::Str(&line(n))]).unwrap());
    for n in 0..10 {
        assert_eq!(frame.row(n).unwrap()[1], OwnedValue::Str(line(n)), "the writer, row {n}");
    }
    let reader = Store::open_read_only(dir.path(), opts()).unwrap();
    let read = reader.frame("f0").unwrap();
    let rows = || (0..10).map(|n| format!("{:?}", read.row(n).map(|row| row[1].clone()))).collect::<Vec<String>>();
    let during = rows();
    fs.mode.store(0, Ordering::SeqCst);
    committer.join().unwrap().unwrap();
    store.commit().unwrap();
    store.verify().unwrap();
    let after = rows();
    let expected: Vec<String> = (0..10).map(|n| format!("{:?}", Ok::<_, Error>(OwnedValue::Str(line(n))))).collect();
    println!("during: {during:?}\nafter: {after:?}");
    assert_eq!(during, expected, "the reader during the commit");
    assert_eq!(after, expected, "the reader after the commits");
}

/// The same cause seen by the next writer: the commit fails (or its process is killed in it), and the open that follows
/// used to number the words of the live epoch one too low and read rows 5 to 9 as other text (`"row 5 neww6"`).
#[test]
fn a_word_interned_outside_a_push_and_a_failed_commit_keep_the_rows_pushed_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let fs = RenameFs::default();
    let store = Store::create_in(fs.clone(), dir.path(), opts()).unwrap();
    let frame = store.create_frame("f0", two_columns()).unwrap();
    (0..5).for_each(|n| _ = frame.push_row(&[Value::U64(n), Value::Str(&line(n))]).unwrap());
    {
        let mut words = store.words().writer().unwrap();
        words.intern("foreignword").unwrap();
        words.publish();
    }
    fs.mode.store(1, Ordering::SeqCst);
    assert!(store.commit().is_err());
    fs.mode.store(0, Ordering::SeqCst);
    (5..10).for_each(|n| _ = frame.push_row(&[Value::U64(n), Value::Str(&line(n))]).unwrap());
    drop((frame, store));
    let store = Store::open_in(fs.clone(), dir.path(), opts()).unwrap();
    let frame = store.frame("f0").unwrap();
    let rows: Vec<String> = (0..frame.len().unwrap()).map(|n| format!("{:?}", frame.row(n).map(|row| row[1].clone()))).collect();
    println!("{rows:?}");
    assert_eq!(store.recovery(), RecoveryReport { pending_rows: 10, pending_files_missing: false });
    assert_eq!(rows, (0..10).map(|n| format!("{:?}", Ok::<_, Error>(OwnedValue::Str(line(n))))).collect::<Vec<_>>());
}
