//! Two regressions that a review found in fixes of the bug hunt of 2026-12-25, before they were released: a commit by
//! a thread that holds a `WordsWriter` of the store waited for itself (the freeze took the writer of the words), and a
//! read of a follower read the manifest 65 times when the epoch it is on names a next epoch that is not there.
#![cfg(all(not(logsquash_loom), feature = "mmap"))]

use adaptif_gatotkaca_logsquash::{
    Column, ColumnType, Error, FileStat, FileSystem, FsBase, OpenMode, OwnedValue, Schema, StdFile, StdFs, Store, StoreOptions, Value,
};
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

fn opts() -> StoreOptions {
    StoreOptions { zstd_level: 3, ..Default::default() }
}

fn two_columns() -> Schema {
    Schema::new(vec![Column::new("id", ColumnType::U64), Column::new("msg", ColumnType::String).index_words()]).unwrap()
}

fn line(n: u64) -> String {
    format!("row {n} neww{n}")
}

fn push(frame: &adaptif_gatotkaca_logsquash::Frame<impl FileSystem>, n: u64) {
    assert_eq!(frame.push_row(&[Value::U64(n), Value::Str(&line(n))]).unwrap(), n);
}

/// `StdFs` that counts the reads of `manifest`, and whose `rename` fails while `fail` is 1.
#[derive(Clone, Default)]
struct CountFs {
    manifest_reads: Arc<AtomicU64>,
    fail: Arc<AtomicU32>,
}

impl FsBase for CountFs {
    type File = StdFile;
}

impl FileSystem for CountFs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<StdFile> {
        StdFs.open(path, mode)
    }
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        if path.file_name().is_some_and(|name| name == "manifest") {
            self.manifest_reads.fetch_add(1, Ordering::SeqCst);
        }
        StdFs.read(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        if self.fail.load(Ordering::SeqCst) == 1 {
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

fn names(dir: &Path) -> Vec<OsString> {
    let mut names: Vec<OsString> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name()).collect();
    names.sort();
    names
}

fn watchdog(name: &'static str, secs: u64, f: impl FnOnce() + Send + 'static) {
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        f();
        let _ = tx.send(());
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(()) => thread.join().unwrap(),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => std::panic::resume_unwind(thread.join().unwrap_err()),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("{name}: still running after {secs} s (a hang)"),
    }
}

/// A folder whose epoch has `next` set (its writer froze it for a commit) while the files of the next epoch are not
/// there: a copy taken while the commit ran (the directory was listed before the freeze), or a power loss that kept
/// the header of the old epoch and lost the new, unsynced files. Nothing changes in the folder, and every read of a
/// read-only store runs all the rounds of `Shared::refresh`: `advance` finds no next epoch, reads the manifest, finds
/// the same epoch, changes nothing, and `starts_next` is true again.
#[test]
fn a_read_of_a_folder_whose_next_epoch_is_missing_reads_the_manifest_once() {
    let tmp = tempfile::tempdir().unwrap();
    let (original, copy) = (tmp.path().join("original"), tmp.path().join("copy"));
    let fs = CountFs::default();
    let store = Store::create_in(fs.clone(), &original, opts()).unwrap();
    let frame = store.create_frame("logs", two_columns()).unwrap();
    (0..5).for_each(|n| push(&frame, n));
    store.commit().unwrap();
    (5..10).for_each(|n| push(&frame, n));
    let before = names(&original);
    // the commit freezes (the epoch gets its `next`) and fails at its manifest
    fs.fail.store(1, Ordering::SeqCst);
    assert!(matches!(store.commit(), Err(Error::Io(_))));
    // the copy: every file that was there before the freeze, as it is now
    std::fs::create_dir(&copy).unwrap();
    for name in &before {
        if name != "lock" {
            std::fs::copy(original.join(name), copy.join(name)).unwrap();
        }
    }

    let reads = CountFs::default();
    let reader = Store::open_read_only_in(reads.clone(), &copy, opts()).unwrap();
    let logs = reader.frame("logs").unwrap();
    assert_eq!(logs.len().unwrap(), 10);
    assert_eq!(logs.row(9).unwrap(), [OwnedValue::U64(9), OwnedValue::Str(line(9))]);
    let at = reads.manifest_reads.load(Ordering::SeqCst);
    let calls = 200;
    let started = std::time::Instant::now();
    for _ in 0..calls {
        assert_eq!(logs.len().unwrap(), 10);
    }
    let micros = started.elapsed().as_micros() as f64 / calls as f64;
    let per_call = (reads.manifest_reads.load(Ordering::SeqCst) - at) as f64 / calls as f64;
    eprintln!("{per_call} reads of the manifest and {micros:.1} us for each `len`");
    assert!(per_call <= 2.0, "{per_call} reads of the manifest ({micros:.1} us) for each `len` of a folder in which nothing changes");
}

/// A thread that holds the writer of the words (`store.words().writer()`, to intern words of its own) and commits.
#[test]
fn a_commit_by_the_holder_of_the_words_writer_ends() {
    watchdog("a_commit_by_the_holder_of_the_words_writer_ends", 10, || {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::create(tmp.path().join("s"), opts()).unwrap();
        let frame = store.create_frame("logs", two_columns()).unwrap();
        (0..5).for_each(|n| push(&frame, n));
        let mut words = store.words().writer().unwrap();
        words.intern("outside").unwrap();
        words.publish();
        store.commit().unwrap();
        drop(words);
        assert_eq!(frame.len().unwrap(), 5);
    });
}
