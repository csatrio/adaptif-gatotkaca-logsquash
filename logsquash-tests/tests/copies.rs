//! A copy of a folder (`cp -r`, a restored backup) whose `pending_dir` is shared with its original has the original's
//! store id, and so the names of its pending files. A writable open of the copy finds that out by the lock of the
//! directory and takes none of the original's pending rows (README, "Limits and semantics"). A store that only reads
//! takes no lock: it used to map the original's files, show rows pushed into the original after the copy was taken,
//! and go on following the original when the copy got a writer of its own (bug hunt of 2026-12-24). The epochs record
//! their owner now (`Epoch::record_owner`).
// a reader sees pending rows only when the writer keeps them in mapped files
#![cfg(all(not(logsquash_loom), feature = "mmap"))]

use adaptif_gatotkaca_logsquash::{Column, ColumnType, Frame, OwnedValue, Schema, Store, StoreOptions, Value};
use std::path::Path;

fn options() -> StoreOptions {
    StoreOptions { zstd_level: 3, ..Default::default() }
}

fn line(n: u64) -> String {
    format!("row {n} with the word only{n}")
}

fn push(frame: &Frame, rows: std::ops::Range<u64>) {
    for n in rows {
        assert_eq!(frame.push_row(&[Value::U64(n), Value::Str(&line(n))]).unwrap(), n);
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
    }
}

fn assert_rows(frame: &Frame, rows: u64, what: &str) {
    assert_eq!(frame.len().unwrap(), rows, "{what}");
    for n in 0..rows {
        assert_eq!(frame.row(n).unwrap(), [OwnedValue::U64(n), OwnedValue::Str(line(n))], "{what}");
    }
}

#[test]
fn the_reader_of_a_copy_with_a_shared_pending_dir_follows_the_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b, shared) = (tmp.path().join("a"), tmp.path().join("b"), tmp.path().join("pending"));
    let options = StoreOptions { pending_dir: Some(shared), ..options() };
    let schema = Schema::new(vec![Column::new("id", ColumnType::U64), Column::new("msg", ColumnType::String).index_words()]).unwrap();
    let original = Store::create(&a, options.clone()).unwrap();
    let original_logs = original.create_frame("logs", schema).unwrap();
    push(&original_logs, 0..10);
    original.commit().unwrap();
    copy_dir(&a, &b); // 10 committed rows, none pending
    push(&original_logs, 10..25); // the original goes on

    // readers of both, opened before the copy has a writer
    let reader_of_original = Store::open_read_only(&a, options.clone()).unwrap();
    assert_rows(&reader_of_original.frame("logs").unwrap(), 25, "the reader of the original");
    let reader_of_copy = Store::open_read_only(&b, options.clone()).unwrap();
    let copy_logs = reader_of_copy.frame("logs").unwrap();
    assert_rows(&copy_logs, 10, "the reader of the copy, before the copy has a writer");
    push(&original_logs, 25..28);
    assert_rows(&copy_logs, 10, "the reader of the copy, after more rows of the original");

    // the copy gets a writer: it has the 10 rows and none of the original's pending rows
    let copy = Store::open(&b, options.clone()).unwrap();
    assert!(copy.recovery().pending_files_missing);
    let writer_logs = copy.frame("logs").unwrap();
    assert_eq!(writer_logs.len().unwrap(), 10);
    push(&writer_logs, 10..13);
    copy.commit().unwrap();
    push(&writer_logs, 13..15);
    original.commit().unwrap();
    push(&original_logs, 28..31);
    assert_rows(&copy_logs, 15, "the reader of the copy follows the writer of the copy");
    assert_rows(&reader_of_original.frame("logs").unwrap(), 31, "the reader of the original follows the original");
    assert_rows(&Store::open_read_only(&b, options.clone()).unwrap().frame("logs").unwrap(), 15, "a new reader of the copy");
}

/// A folder that was moved keeps its pending rows for a reader too: the owner its epoch records is a path where no
/// store is any more (the rule of the writer, `claim_pending`).
#[test]
fn the_reader_of_a_moved_folder_with_a_shared_pending_dir_sees_its_pending_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b, shared) = (tmp.path().join("a"), tmp.path().join("b"), tmp.path().join("pending"));
    let options = StoreOptions { pending_dir: Some(shared), ..options() };
    let schema = Schema::new(vec![Column::new("id", ColumnType::U64), Column::new("msg", ColumnType::String).index_words()]).unwrap();
    let store = Store::create(&a, options.clone()).unwrap();
    let frame = store.create_frame("logs", schema).unwrap();
    push(&frame, 0..10);
    store.commit().unwrap();
    push(&frame, 10..14);
    drop((frame, store));
    std::fs::rename(&a, &b).unwrap();
    assert_rows(&Store::open_read_only(&b, options.clone()).unwrap().frame("logs").unwrap(), 14, "a reader of the moved folder");
    let store = Store::open(&b, options.clone()).unwrap();
    assert!(!store.recovery().pending_files_missing);
    let frame = store.frame("logs").unwrap();
    push(&frame, 14..16);
    assert_rows(&Store::open_read_only(&b, options).unwrap().frame("logs").unwrap(), 16, "a reader after the writer took the files over");
}
