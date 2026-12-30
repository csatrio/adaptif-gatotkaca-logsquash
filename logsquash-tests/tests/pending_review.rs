//! What a review of decisions 211 to 213 (the checksums of the pending files, the first row of a buffer, the owner of
//! the files in a shared `pending_dir`) found before they were released, 2026-12-25. Each test failed then:
//! a loss that was reported once was reported at every later open; a store that only reads showed rows under other
//! numbers; a lost link with a lost counter file was silent; a store moved with a link left at its old path was taken
//! for a copy of itself; an owner record of zeros hid the pending rows; a reader of a copy failed while the original
//! deleted an epoch (its owner record went first).
#![cfg(all(not(logsquash_loom), feature = "mmap", unix))]
use adaptif_gatotkaca_logsquash::*;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::SeqCst};

// countdown: the n-th write operation fails; 0 or below: off
#[derive(Clone, Default)]
struct BadFs(Arc<AtomicI64>);
impl BadFs {
    fn hit(&self) -> io::Result<()> {
        if self.0.load(SeqCst) > 0 && self.0.fetch_sub(1, SeqCst) == 1 { Err(io::Error::other("injected")) } else { Ok(()) }
    }
}
struct BadFile(StdFile, BadFs);
impl FsBase for BadFs {
    type File = BadFile;
}
impl FileHandle for BadFile {
    fn read_exact_at(&self, buf: Vec<u8>, offset: u64) -> io::Result<Vec<u8>> {
        self.0.read_exact_at(buf, offset)
    }
    fn write_all_at(&self, data: Vec<u8>, offset: u64) -> io::Result<Vec<u8>> {
        self.1.hit()?;
        self.0.write_all_at(data, offset)
    }
    fn stat(&self) -> io::Result<FileStat> {
        self.0.stat()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.1.hit()?;
        self.0.set_len(len)
    }
    fn sync_all(&self) -> io::Result<()> {
        self.1.hit()
    }
}
impl FileSystem for BadFs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<BadFile> {
        if !matches!(mode, OpenMode::Read) {
            self.hit()?;
        }
        Ok(BadFile(StdFs.open(path, mode)?, self.clone()))
    }
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        StdFs.read(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.hit()?;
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
    fn sync_dir(&self, _: &Path) -> io::Result<()> {
        self.hit()
    }
}

fn small() -> StoreOptions {
    StoreOptions { zstd_level: 1, pending_chunk_min_bytes: 4096, pending_chunk_max_bytes: 8192, ..Default::default() }
}

fn ids_schema() -> Schema {
    Schema::new(vec![Column::new("id", ColumnType::U64)]).unwrap()
}
fn pending_file(dir: &Path, suffix: &str) -> PathBuf {
    let mut all: Vec<PathBuf> =
        std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.to_string_lossy().ends_with(suffix)).collect();
    all.sort();
    all[0].clone()
}
fn read_ids(store: &Store) -> Result<Vec<u64>> {
    let frame = store.frame("f")?;
    (0..frame.len()?)
        .map(|n| {
            Ok(match frame.value(n, 0)? {
                OwnedValue::U64(v) => v,
                _ => u64::MAX,
            })
        })
        .collect()
}

/// One power loss (the counters come back older than the cells), reported once by the open after it. The next open,
/// after a clean run that lost nothing, reports it again.
#[test]
fn a_loss_that_was_reported_is_not_reported_again() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path(), small()).unwrap();
    let frame = store.create_frame("f", ids_schema()).unwrap();
    (0..10).for_each(|n| _ = frame.push_row(&[Value::U64(n)]).unwrap());
    let earlier = std::fs::read(pending_file(dir.path(), ".f0.ctr")).unwrap();
    (10..40).for_each(|n| _ = frame.push_row(&[Value::U64(n)]).unwrap());
    drop((frame, store));
    std::fs::write(pending_file(dir.path(), ".f0.ctr"), earlier).unwrap(); // the power loss
    let mut reports = vec![];
    for open in 0..4u64 {
        let store = Store::open(dir.path(), small()).unwrap();
        reports.push(store.recovery().pending_files_missing);
        let frame = store.frame("f").unwrap();
        let rows = 10 + open;
        assert_eq!(read_ids(&store).unwrap(), (0..rows).collect::<Vec<_>>());
        frame.push_row(&[Value::U64(rows)]).unwrap();
    }
    assert_eq!(reports, [true, false, false, false], "pending_files_missing of the opens after one power loss");
}

/// A reader after a power loss: the counter file of the frozen epoch is gone, the live epoch is whole.
#[test]
fn a_reader_does_not_show_the_rows_of_the_next_epoch_under_the_numbers_of_the_lost_ones() {
    let dir = tempfile::tempdir().unwrap();
    let fs = BadFs::default();
    let store = Store::create_in(fs.clone(), dir.path(), small()).unwrap();
    let frame = store.create_frame("f", ids_schema()).unwrap();
    (0..60).for_each(|n| _ = frame.push_row(&[Value::U64(n)]).unwrap());
    fs.0.store(1, SeqCst);
    store.commit().unwrap_err();
    (60..80).for_each(|n| _ = frame.push_row(&[Value::U64(n)]).unwrap());
    drop((frame, store));
    std::fs::remove_file(pending_file(dir.path(), ".f0.ctr")).unwrap();
    // it reports the damage, at its open or at a read: it cannot repair
    let Ok(reader) = Store::open_read_only(dir.path(), small()) else { return };
    if let Ok(ids) = read_ids(&reader) {
        assert!(ids.iter().copied().eq(0..ids.len() as u64), "{} rows, row 0 reads {}", ids.len(), ids[0]);
    }
}

/// The header of the frozen epoch from before the freeze, and the counter file of the next epoch gone too.
#[test]
fn a_lost_link_and_a_lost_counter_file_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let fs = BadFs::default();
    let store = Store::create_in(fs.clone(), dir.path(), small()).unwrap();
    let frame = store.create_frame("f", ids_schema()).unwrap();
    (0..60).for_each(|n| _ = frame.push_row(&[Value::U64(n)]).unwrap());
    let header = std::fs::read(pending_file(dir.path(), ".hdr")).unwrap();
    fs.0.store(1, SeqCst);
    store.commit().unwrap_err();
    (60..80).for_each(|n| _ = frame.push_row(&[Value::U64(n)]).unwrap());
    drop((frame, store));
    std::fs::write(pending_file(dir.path(), "-1.hdr"), header).unwrap();
    std::fs::remove_file(pending_file(dir.path(), "-2.f0.ctr")).unwrap();
    let store = Store::open(dir.path(), small()).unwrap();
    let rows = read_ids(&store).unwrap().len();
    assert!(rows == 80 || store.recovery().pending_files_missing, "{rows} rows of 80 and no report");
}

fn shared_store(tmp: &Path) -> (PathBuf, StoreOptions) {
    let a = tmp.join("a");
    let options = StoreOptions { pending_dir: Some(tmp.join("pend")), ..small() };
    let store = Store::create(&a, options.clone()).unwrap();
    let frame = store.create_frame("f", ids_schema()).unwrap();
    (0..20).for_each(|n| _ = frame.push_row(&[Value::U64(n)]).unwrap());
    (a, options)
}

/// The folder is moved and a link is left at the old path.
#[test]
fn a_reader_of_a_moved_store_with_a_link_at_the_old_path_sees_its_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, options) = shared_store(tmp.path());
    std::fs::rename(&a, tmp.path().join("b")).unwrap();
    std::os::unix::fs::symlink(tmp.path().join("b"), &a).unwrap();
    let rows = read_ids(&Store::open_read_only(&a, options.clone()).unwrap()).unwrap().len();
    assert_eq!(rows, 20, "the reader");
}

#[test]
fn a_writer_of_a_moved_store_with_a_link_at_the_old_path_keeps_its_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, options) = shared_store(tmp.path());
    std::fs::rename(&a, tmp.path().join("b")).unwrap();
    std::os::unix::fs::symlink(tmp.path().join("b"), &a).unwrap();
    let store = Store::open(&a, options).unwrap();
    assert_eq!((read_ids(&store).unwrap().len(), store.recovery().pending_files_missing), (20, false));
}

fn owner_damage(bytes: &[u8]) {
    let tmp = tempfile::tempdir().unwrap();
    let (a, options) = shared_store(tmp.path());
    let own = pending_file(&tmp.path().join("pend"), ".own");
    std::fs::write(&own, bytes).unwrap();
    let rows = read_ids(&Store::open_read_only(&a, options.clone()).unwrap()).unwrap().len();
    let store = Store::open(&a, options).unwrap();
    assert_eq!((read_ids(&store).unwrap().len(), store.recovery().pending_files_missing), (20, false), "the writer");
    assert_eq!(rows, 20, "the reader");
}

/// A file that was not synced comes back with its length and zeros.
#[test]
fn an_owner_record_of_zeros_is_no_record() {
    owner_damage(&[0; 40]);
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let _ = std::fs::copy(entry.path(), to.join(entry.file_name()));
    }
}

/// A reader of a copy polls while the original commits and deletes the epoch that the copy's manifest names.
#[test]
fn a_reader_of_a_copy_does_not_fail_while_the_original_commits() {
    // 79 of 300 rounds failed on ext4 before (the order in which a directory lists its files decides)
    let rounds = 60u64;
    let mut bad: BTreeMap<String, u64> = BTreeMap::new();
    let polls = AtomicU64::new(0);
    for round in 0..rounds {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        let options = StoreOptions { pending_dir: Some(tmp.path().join("pend")), ..small() };
        let store = Store::create(&a, options.clone()).unwrap();
        let frames: Vec<_> = (0..8).map(|i| store.create_frame(&format!("f{i}"), ids_schema()).unwrap()).collect();
        frames.iter().for_each(|f| (0..5).for_each(|n| _ = f.push_row(&[Value::U64(n)]).unwrap()));
        store.commit().unwrap();
        copy_dir(&a, &b);
        frames.iter().for_each(|f| (5..9).for_each(|n| _ = f.push_row(&[Value::U64(n)]).unwrap()));
        let stop = AtomicBool::new(false);
        let seen = std::thread::scope(|s| {
            let readers: Vec<_> = (0..2)
                .map(|t| {
                    let (b, options, stop, polls) = (&b, options.clone(), &stop, &polls);
                    s.spawn(move || {
                        let kept = Store::open_read_only(b, options.clone()).unwrap();
                        let mut seen = vec![];
                        while !stop.load(SeqCst) {
                            let fresh = if t == 0 {
                                match Store::open_read_only(b, options.clone()) {
                                    Ok(s) => Some(s),
                                    Err(e) => {
                                        seen.push(format!("open: {e:?}"));
                                        continue;
                                    }
                                }
                            } else {
                                None
                            };
                            polls.fetch_add(1, SeqCst);
                            match fresh.as_ref().unwrap_or(&kept).frame("f0").and_then(|f| f.len()) {
                                Ok(5) => {}
                                other => seen.push(format!("{} reader, len: {other:?}", ["new", "kept"][t])),
                            }
                        }
                        seen
                    })
                })
                .collect();
            std::thread::sleep(std::time::Duration::from_micros(300 + round * 37 % 1000));
            store.commit().unwrap();
            std::thread::sleep(std::time::Duration::from_micros(500));
            stop.store(true, SeqCst);
            readers.into_iter().flat_map(|r| r.join().unwrap()).collect::<std::collections::BTreeSet<_>>()
        });
        seen.into_iter().for_each(|what| *bad.entry(what).or_default() += 1);
    }
    assert!(bad.is_empty(), "in {rounds} rounds ({polls:?} polls), rounds that saw: {bad:#?}");
}
